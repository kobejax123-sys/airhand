//! 连中转用的 UDP socket：quinn 照常用它收发；打洞时从**同一个** socket 互发探测包（同一个本地端口，
//! 也就是服务器看到的那个 NAT 映射），确认两边 NAT 都放行并识别对端真实来源端口后，再发起直连。
//!
//! socket 是双栈的（IPv6，同时收发 IPv4）：中转走哪种地址都行，直连也能两种地址都试（见 [`super::candidates`]）。
//! 系统不让开双栈的（关掉了 IPv6）退回按中转的地址族开。收发缓冲区调大了（见 [`crate::udp`]）。

use std::collections::HashMap;
use std::io::{self, IoSliceMut};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, Runtime, UdpPoller};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tracing::debug;

/// 探测包长度（48 字节）：避免网关丢弃极短 UDP 包；首字节 0x00 按 RFC 9443 属于非 QUIC 复用区间，
/// 旧版 quinn 收到也会直接丢掉、不回无状态重置
const PROBE_LEN: usize = 48;
/// 探测包魔数（首字节 0x00，与 QUIC 包头永不冲突）
const PROBE_MAGIC: [u8; 8] = *b"\x00\x01AHP2P!";
/// 探测包类型：1 = 敲门请求（Ping），2 = 敲门回显（Pong）
const KIND_PING: u8 = 1;
const KIND_PONG: u8 = 2;
/// 单个会话最多排队这么多条探测事件
const PROBE_QUEUE: usize = 32;

/// 探测包事件类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProbeKind {
    Ping,
    Pong,
}

/// 收到一条匹配本轮令牌的探测包
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeEvent {
    pub kind: ProbeKind,
    /// 对端发来探测包的真实来源地址（已规范化，IPv4 映射地址转为 IPv4）
    pub from: SocketAddr,
}

/// 派生本轮打洞共用的 16 字节校验令牌：双方已在加密控制通道交换过临时证书指纹，
/// 无需改动线上协议即可互相验证探测包身份，防止陌生扫描触发回包
pub(crate) fn probe_token(
    host_cert: &[u8; 32],
    controller_cert: &[u8; 32],
    round: u32,
) -> [u8; 16] {
    let mut h = Sha256::new();
    h.update(PROBE_MAGIC);
    h.update(host_cert);
    h.update(controller_cert);
    h.update(round.to_le_bytes());
    let digest = h.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

fn encode_probe(kind: ProbeKind, token: &[u8; 16], nonce: &[u8; 8]) -> [u8; PROBE_LEN] {
    let mut buf = [0u8; PROBE_LEN];
    buf[..8].copy_from_slice(&PROBE_MAGIC);
    buf[8] = match kind {
        ProbeKind::Ping => KIND_PING,
        ProbeKind::Pong => KIND_PONG,
    };
    buf[12..28].copy_from_slice(token);
    buf[28..36].copy_from_slice(nonce);
    buf
}

fn decode_probe(pkt: &[u8]) -> Option<(ProbeKind, [u8; 16], [u8; 8])> {
    if pkt.len() != PROBE_LEN || pkt[..8] != PROBE_MAGIC {
        return None;
    }
    let kind = match pkt[8] {
        KIND_PING => ProbeKind::Ping,
        KIND_PONG => ProbeKind::Pong,
        _ => return None,
    };
    let mut token = [0u8; 16];
    token.copy_from_slice(&pkt[12..28]);
    let mut nonce = [0u8; 8];
    nonce.copy_from_slice(&pkt[28..36]);
    Some((kind, token, nonce))
}

/// 注册的探测监听守卫：丢掉时自动注销
pub(crate) struct ProbeGuard {
    socket: Arc<PunchSocket>,
    token: [u8; 16],
}

impl Drop for ProbeGuard {
    fn drop(&mut self) {
        let mut probes = self.socket.probes.lock().unwrap();
        probes.remove(&self.token);
        self.socket
            .has_probes
            .store(!probes.is_empty(), Ordering::Release);
    }
}

/// 包了一层的 socket：平时原样交给 quinn，打洞期间拦截并回显 48 字节探测包
#[derive(Debug)]
struct PunchSocket {
    inner: Arc<dyn AsyncUdpSocket>,
    is_ipv6: bool,
    /// 正在打洞的会话：本轮令牌 → 探测事件通道
    probes: Mutex<HashMap<[u8; 16], mpsc::Sender<ProbeEvent>>>,
    /// 快速路径开关：没有会话在打洞时 `poll_recv` 不加锁直接返回
    has_probes: AtomicBool,
    /// 测试用：只往这个地址发，发给别处的悄悄丢掉（模拟直连断了）
    #[cfg(feature = "test-hooks")]
    only_to: Mutex<Option<SocketAddr>>,
}

impl PunchSocket {
    fn send_raw(&self, to: SocketAddr, contents: &[u8]) {
        // 双栈的 socket 只认 IPv6 的地址（IPv4 写成映射地址），quinn 自己发的包也是这样
        let dest = match (to, self.is_ipv6) {
            (SocketAddr::V4(v4), true) => {
                SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
            }
            _ => to,
        };
        if let Err(e) = self.try_send(&Transmit {
            destination: dest,
            ecn: None,
            contents,
            segment_size: None,
            src_ip: None,
        }) && e.kind() != io::ErrorKind::WouldBlock
        {
            debug!(%to, "direct probe send failed: {e}");
        }
    }

    /// 检查一个包是不是我们的探测包；是的话在内部消费（不再交给 quinn）
    fn handle_probe(&self, from: SocketAddr, pkt: &[u8]) -> bool {
        let Some((kind, token, nonce)) = decode_probe(pkt) else {
            return false;
        };
        let tx = self.probes.lock().unwrap().get(&token).cloned();
        let Some(tx) = tx else {
            // 魔数匹配的过期探测包直接吞掉，不交给 quinn
            return true;
        };
        let from = super::canonical(from);
        // 收到对端 Ping：立刻原路往真实来源地址回 Pong（NAT 改写过端口也能原路送回）
        if kind == ProbeKind::Ping {
            let pong = encode_probe(ProbeKind::Pong, &token, &nonce);
            self.send_raw(from, &pong);
        }
        let _ = tx.try_send(ProbeEvent { kind, from });
        true
    }
}

impl AsyncUdpSocket for PunchSocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        self.inner.clone().create_io_poller()
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        #[cfg(feature = "test-hooks")]
        if self
            .only_to
            .lock()
            .unwrap()
            .is_some_and(|a| super::canonical(a) != super::canonical(transmit.destination))
        {
            return Ok(());
        }
        self.inner.try_send(transmit)
    }

    fn poll_recv(
        &self,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        loop {
            let n = match self.inner.poll_recv(cx, bufs, meta) {
                Poll::Ready(Ok(n)) => n,
                other => return other,
            };
            if n == 0 || !self.has_probes.load(Ordering::Acquire) {
                return Poll::Ready(Ok(n));
            }
            let mut kept = 0;
            for i in 0..n {
                let len = meta[i].len;
                let stride = meta[i].stride;
                let from = meta[i].addr;
                // 只拦截单包正好为 PROBE_LEN 的探测包，不影响 GRO 合并的大包
                let is_probe = len == PROBE_LEN
                    && stride >= PROBE_LEN
                    && bufs[i].len() >= PROBE_LEN
                    && self.handle_probe(from, &bufs[i][..PROBE_LEN]);
                if is_probe {
                    continue;
                }
                if kept != i {
                    let (left, right) = bufs.split_at_mut(i);
                    left[kept][..len].copy_from_slice(&right[0][..len]);
                    meta.swap(kept, i);
                }
                kept += 1;
            }
            if kept > 0 {
                return Poll::Ready(Ok(kept));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        self.inner.max_transmit_segments()
    }

    fn max_receive_segments(&self) -> usize {
        self.inner.max_receive_segments()
    }

    fn may_fragment(&self) -> bool {
        self.inner.may_fragment()
    }
}

/// 从连中转的那个 socket 收发打洞探测包
#[derive(Clone, Debug)]
pub struct Punch(Arc<PunchSocket>);

impl Punch {
    /// 注册本轮打洞令牌：收到匹配令牌的 Ping 时自动原路回 Pong，并把事件送到返回的通道
    pub(crate) fn listen(&self, token: [u8; 16]) -> (mpsc::Receiver<ProbeEvent>, ProbeGuard) {
        let (tx, rx) = mpsc::channel(PROBE_QUEUE);
        {
            let mut probes = self.0.probes.lock().unwrap();
            probes.insert(token, tx);
            self.0.has_probes.store(true, Ordering::Release);
        }
        (
            rx,
            ProbeGuard {
                socket: self.0.clone(),
                token,
            },
        )
    }

    /// 往 `to` 发一个 48 字节打洞探测包（Ping），打开本端 NAT 映射并触发对端回显 Pong
    pub(crate) fn send_ping(&self, to: SocketAddr, token: &[u8; 16]) {
        let nonce = rand::random::<u64>().to_le_bytes();
        let pkt = encode_probe(ProbeKind::Ping, token, &nonce);
        self.0.send_raw(to, &pkt);
    }

    /// 测试用：这个 socket 只往 `addr` 发包（`None`：恢复正常），发给别处的悄悄丢掉。
    /// 让被控端只能和中转说话，就模拟出直连突然断了
    #[cfg(feature = "test-hooks")]
    pub fn only_to(&self, addr: Option<SocketAddr>) {
        *self.0.only_to.lock().unwrap() = addr;
    }
}

/// 胜出的辅助打洞 socket：保活对应 [`quinn::Endpoint`] 直到直连结束
pub(crate) struct AuxKeep {
    _endpoint: quinn::Endpoint,
}

impl AuxKeep {
    pub(crate) fn new(endpoint: quinn::Endpoint, raw: std::net::UdpSocket) -> Self {
        crate::udp::enlarge_udp(&raw);
        Self {
            _endpoint: endpoint,
        }
    }
}

/// [`bind`] 的结果：交给 quinn 的 socket、打洞用的句柄、quinn 的运行时
pub(crate) type Bound = (Arc<dyn AsyncUdpSocket>, Punch, Arc<dyn Runtime>);

/// 绑定一个给 quinn 用、也能打洞的 UDP socket：连 IPv6 或本机有公网 IPv6 时开双栈 `[::]:0`，纯 IPv4 环境直接绑 `0.0.0.0:0`
pub(crate) fn bind(peer: SocketAddr) -> io::Result<Bound> {
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let socket = bind_udp(peer, true)?;
    wrap_socket(socket, runtime)
}

/// 绑定一个轻量辅助打洞 socket，同时返回克隆句柄，仅在胜出后调大缓冲区
pub(crate) fn bind_aux(peer: SocketAddr) -> io::Result<(Bound, std::net::UdpSocket)> {
    let runtime =
        quinn::default_runtime().ok_or_else(|| io::Error::other("no async runtime found"))?;
    let socket = bind_udp(peer, false)?;
    let raw = socket.try_clone()?;
    let bound = wrap_socket(socket, runtime)?;
    Ok((bound, raw))
}

fn has_global_ipv6() -> bool {
    if_addrs::get_if_addrs().is_ok_and(|ifs| {
        ifs.into_iter().any(|i| {
            i.is_oper_up()
                && matches!(
                    i.ip().to_canonical(),
                    std::net::IpAddr::V6(v6)
                        if super::usable_ip(std::net::IpAddr::V6(v6))
                            && (v6.segments()[0] & 0xe000) == 0x2000
                )
        })
    })
}

fn bind_udp(peer: SocketAddr, large: bool) -> io::Result<std::net::UdpSocket> {
    let bind_fn = if large {
        crate::udp::bind
    } else {
        crate::udp::bind_small
    };
    let single_family: SocketAddr = if peer.is_ipv6() {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    };
    // 只有连向 IPv6 节点或主 socket 且本机有公网 IPv6 时才开双栈 [::]:0；
    // Windows 等环境下双栈 socket 走 ::ffff:IPv4 主动打洞会被状态追踪拦截，纯 IPv4 直接用 0.0.0.0:0
    let want_dual = large && (peer.is_ipv6() || has_global_ipv6());
    if want_dual {
        let dual: SocketAddr = (Ipv6Addr::UNSPECIFIED, 0).into();
        bind_fn(dual, true).or_else(|_| bind_fn(single_family, false))
    } else {
        bind_fn(single_family, false)
    }
}

fn wrap_socket(socket: std::net::UdpSocket, runtime: Arc<dyn Runtime>) -> io::Result<Bound> {
    let inner = runtime.wrap_udp_socket(socket)?;
    let is_ipv6 = inner.local_addr().is_ok_and(|a| a.is_ipv6());
    let socket = Arc::new(PunchSocket {
        inner,
        is_ipv6,
        probes: Mutex::default(),
        has_probes: AtomicBool::new(false),
        #[cfg(feature = "test-hooks")]
        only_to: Default::default(),
    });
    Ok((socket.clone(), Punch(socket), runtime))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_round_trip_and_non_quic_first_byte() {
        let token = probe_token(&[1u8; 32], &[2u8; 32], 1);
        let nonce = [9u8; 8];
        let ping = encode_probe(ProbeKind::Ping, &token, &nonce);
        assert_eq!(ping.len(), PROBE_LEN);
        // RFC 9443：首字节高两位为 0，与 QUIC 长/短包头不冲突
        assert_eq!(ping[0] & 0xC0, 0);
        assert_eq!(decode_probe(&ping), Some((ProbeKind::Ping, token, nonce)));

        let pong = encode_probe(ProbeKind::Pong, &token, &nonce);
        assert_eq!(decode_probe(&pong), Some((ProbeKind::Pong, token, nonce)));

        // 非法长度或魔数不会误判为探测包
        assert_eq!(decode_probe(&ping[..47]), None);
        let mut quic_like = ping;
        quic_like[0] = 0xC0;
        assert_eq!(decode_probe(&quic_like), None);
    }

    #[test]
    fn probe_token_varies_with_round_and_direction() {
        let h = [0x11u8; 32];
        let c = [0x22u8; 32];
        assert_eq!(probe_token(&h, &c, 1), probe_token(&h, &c, 1));
        assert_ne!(probe_token(&h, &c, 1), probe_token(&h, &c, 2));
        assert_ne!(probe_token(&h, &c, 1), probe_token(&c, &h, 1));
    }

    #[test]
    fn bind_aux_matches_ipv4_target_family() {
        let target: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        let sock = bind_udp(target, false).unwrap();
        assert!(sock.local_addr().unwrap().is_ipv4());
    }
}
