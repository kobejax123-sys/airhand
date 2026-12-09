//! 直连：在中转之外再打通一条两端之间的路（协议见 `airhand_proto` 的"直连"）。
//!
//! * [`Punch`]（`socket`）：连中转的那个 UDP socket 也用来打洞（同一个端口、同一个 NAT 映射）；
//! * `tls`：直连的 QUIC 配置和证书。两端各有一张临时生成的自签名证书，指纹在加密的控制通道上交换
//!   （`DirectOffer::cert`），TLS 双向认证只认它：握手完成时就知道对面是谁，中间人冒充不了任何一边
//!   （和 WebRTC 把 DTLS 证书的指纹放进信令里一样）；
//! * 直连上对方的流和数据报由 [`crate::lanes::accept_direct`] 交给会话，和中转上来的放在一起合并（`crate::merge`）；
//! * 本端往哪条路发由会话的 [`Paths`] 决定：直连通了接上去（控制通道每一帧、Ping / Pong / 确认两条路都发），
//!   断了拿下来；
//! * 候选地址两种地址族都给（[`candidates`]）：连中转的 socket 是双栈的（`socket::bind`），中转走 IPv4 时
//!   两端也能用公网 IPv6 直连：IPv6 一般没有 NAT，打洞只是让两边的防火墙放行，IPv4 打不通（对称 NAT、运营商级 NAT）时往往通；
//! * 画面、声音走哪条路由被控端决定（[`Paths::media`]，`select` 里的规则）：它在两条路上各发探测
//!   （`HostDatagram::Probe`），控制端从同一条路弹回来（见 [`crate::controller::HostReceiver`]）；
//! * [`host`]：被控端这边（[`DirectHub`]：一条服务器连接上接受直连；每个会话一个任务：发候选地址、打洞、换路）；
//!   [`controller`]：控制端这边（回答候选地址、发起连接、弹回探测）。
//!
//! 直连断了（换了网络、NAT 的映射变了）会话照常在中转上继续：控制通道中转上本来就有完整的一份，
//! 画面由被控端改回中转、编一个关键帧。之后被控端再发一轮候选地址，通了就接着用。

pub mod controller;
pub mod host;
mod interfaces;
pub mod select;
mod socket;
pub(crate) mod tls;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use airhand_proto::session::MAX_DIRECT_ADDRS;
use quinn::{Connection, Endpoint};

pub use crate::lanes::Via;
pub use crate::paths::Paths;
pub use host::{DirectHub, HostLink};
pub use socket::Punch;
pub(crate) use socket::{AuxKeep, ProbeEvent, ProbeKind, bind, bind_aux, probe_token};

/// 控制端等被控端先发探测包的时间范围
pub(crate) const LEAD_MIN: Duration = Duration::from_millis(80);
pub(crate) const LEAD_MAX: Duration = Duration::from_millis(2500);
/// 打洞主循环节拍（40ms）：主候选地址每两拍（80ms）发一次，端口喷洒每拍小批量发出以减轻突发丢包
pub(crate) const PROBE_TICK: Duration = Duration::from_millis(40);
/// 每拍喷洒的端口数量
pub(crate) const SPRAY_BATCH: usize = 24;
/// 第 2 轮起针对对称 NAT / CGNAT 的喷洒端口数与辅助打洞节奏
const SPRAY_PORTS_ROUND_2: usize = 1024;
const SPRAY_PORTS_ROUND_3: usize = 1536;
const AUX_PUNCH_BATCH: usize = 24;
const AUX_CHUNK_EVERY: Duration = Duration::from_millis(25);
const AUX_PUNCH_EVERY: Duration = Duration::from_millis(600);
const AUX_PUNCHES: usize = 5;

/// 问路由用的公网地址（[`route_ip`]：UDP 的 connect 不发包，哪个公网地址都行）
const PUBLIC_V4: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53);
const PUBLIC_V6: SocketAddr = SocketAddr::new(
    IpAddr::V6(Ipv6Addr::new(0x2606, 0x4700, 0x4700, 0, 0, 0, 0, 0x1111)),
    53,
);

/// 每轮交换的候选地址包含中转看到的地址、系统选出的出口地址，以及其他活动网卡上的地址。
/// 中转观察到的保留 NAT 映射端口，所有本地地址用同一个 QUIC socket 的端口。
pub(crate) async fn candidates(
    endpoint: &Endpoint,
    relay: &Connection,
    observed: SocketAddr,
    round: u32,
) -> Vec<SocketAddr> {
    let mut out = vec![canonical(observed)];
    let Ok(local) = endpoint.local_addr() else {
        return out;
    };
    for to in [canonical(relay.remote_address()), PUBLIC_V4, PUBLIC_V6] {
        if to.is_ipv6() && local.is_ipv4() {
            continue;
        }
        if let Some(ip) = route_ip(to) {
            let a = SocketAddr::new(ip, local.port());
            if !out.contains(&a) {
                out.push(a);
            }
        }
    }
    out.truncate(MAX_DIRECT_ADDRS);
    interfaces::add(&mut out, local, round).await;
    out
}

/// 候选列表里第一个非私网、非链路本地的 IPv4 地址（通常是中转观察到的对端公网地址）
pub(crate) fn primary_public_v4(addrs: &[SocketAddr]) -> Option<SocketAddr> {
    addrs.iter().copied().find(|a| match a.ip() {
        IpAddr::V4(v4) => {
            !v4.is_private()
                && !v4.is_loopback()
                && !v4.is_link_local()
                && usable_ip(IpAddr::V4(v4))
        }
        IpAddr::V6(_) => false,
    })
}

/// 第 2 轮覆盖 1024 个端口，第 3 轮起扩大到 1536 个端口以提升跨段命中率
pub(crate) fn spray_count(round: u32) -> usize {
    if round >= 3 {
        SPRAY_PORTS_ROUND_3
    } else {
        SPRAY_PORTS_ROUND_2
    }
}

/// 生成第 2 轮起的端口喷洒目标列表（基于对端主公网 IPv4 地址）
pub(crate) fn spray_targets(addrs: &[SocketAddr], round: u32) -> Vec<SocketAddr> {
    if round < 2 {
        return Vec::new();
    }
    primary_public_v4(addrs)
        .map(|pub_v4| {
            spray_ports(pub_v4.port(), round, spray_count(round))
                .into_iter()
                .map(|p| SocketAddr::new(pub_v4.ip(), p))
                .collect()
        })
        .unwrap_or_default()
}

/// 分批平滑发送辅助打洞包，避免百余个 socket 同步群发拥塞路由或触发 UDP 限流；收到停止信号立即退出
pub(crate) async fn run_aux_punches(
    punches: Vec<(Punch, SocketAddr)>,
    token: [u8; 16],
    mut stop_rx: tokio::sync::watch::Receiver<bool>,
) {
    for round in 0..AUX_PUNCHES {
        let round_start = tokio::time::Instant::now();
        let mut chunks = punches.chunks(AUX_PUNCH_BATCH).peekable();
        while let Some(chunk) = chunks.next() {
            if *stop_rx.borrow_and_update() {
                return;
            }
            for (p, target) in chunk {
                p.send_ping(*target, &token);
            }
            if chunks.peek().is_some() {
                tokio::select! {
                    _ = tokio::time::sleep(AUX_CHUNK_EVERY) => {}
                    changed = stop_rx.changed() => {
                        if changed.is_err() || *stop_rx.borrow_and_update() {
                            return;
                        }
                    }
                }
            }
        }
        if round + 1 < AUX_PUNCHES {
            let next_at = round_start + AUX_PUNCH_EVERY;
            tokio::select! {
                _ = tokio::time::sleep_until(next_at) => {}
                changed = stop_rx.changed() => {
                    if changed.is_err() || *stop_rx.borrow_and_update() {
                        return;
                    }
                }
            }
        }
    }
}

/// 第 2 轮起针对对称 NAT / 端口漂移的探测端口列表：先扫 `base` 邻近 `±16`，再撒向 `±4096` 与全端口段。
pub(crate) fn spray_ports(base: u16, round: u32, count: usize) -> Vec<u16> {
    let mut ports = Vec::with_capacity(count);
    let mut seen = [0u64; 1024];
    let mut push = |ports: &mut Vec<u16>, p: u16| {
        if p < 1024 || p == base || ports.len() >= count {
            return;
        }
        let word = (p >> 6) as usize;
        let bit = 1u64 << (p & 63);
        if seen[word] & bit == 0 {
            seen[word] |= bit;
            ports.push(p);
        }
    };

    for d in 1u16..=16 {
        if let Some(p) = base.checked_add(d) {
            push(&mut ports, p);
        }
        if let Some(p) = base.checked_sub(d) {
            push(&mut ports, p);
        }
    }

    let mut state = ((u64::from(base) << 32) | u64::from(round)) ^ 0x9E37_79B9_7F4A_7C15;
    let mut next_u32 = || -> u32 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) as u32
    };

    let band_target = (count * 5 / 8).max(ports.len());
    let mut guard = 0;
    while ports.len() < band_target && guard < count * 8 {
        guard += 1;
        let offset = (next_u32() % 8192) as i32 - 4096;
        let cand = i32::from(base) + offset;
        if (1024..=65535).contains(&cand) {
            push(&mut ports, cand as u16);
        }
    }

    while ports.len() < count && guard < count * 16 {
        guard += 1;
        let p = 1024 + (next_u32() % (65535 - 1024 + 1)) as u16;
        push(&mut ports, p);
    }

    ports
}

/// 往 `to` 去时本机用哪个地址：UDP 的 connect 不发包，只是选好路由。没有路由、只有链路本地地址时为 `None`
fn route_ip(to: SocketAddr) -> Option<IpAddr> {
    let bind: SocketAddr = if to.is_ipv4() {
        (Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let s = std::net::UdpSocket::bind(bind).ok()?;
    s.connect(to).ok()?;
    let ip = s.local_addr().ok()?.ip();
    usable_ip(ip).then_some(ip)
}

/// 可用的单播地址。IPv6 链路本地地址需要接收端自己的网卡作用域，不能直接交换。
fn usable_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => !(ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast()),
        IpAddr::V6(ip) => !(ip.is_unspecified() || ip.is_multicast() || ip.is_unicast_link_local()),
    }
}

/// IPv4 映射的 IPv6 地址（双栈的 socket 看到的 IPv4 对端）写成 IPv4
pub(crate) fn canonical(a: SocketAddr) -> SocketAddr {
    SocketAddr::new(a.ip().to_canonical(), a.port())
}

/// 对方的候选地址里本端用得上的：本端的 socket 说得了的地址族（双栈的两种都行，只有 IPv4 的只要 IPv4），
/// 不是 0.0.0.0、组播、广播，最多 [`MAX_DIRECT_ADDRS`] 个
pub(crate) fn usable(theirs: &[SocketAddr], endpoint: &Endpoint) -> Vec<SocketAddr> {
    let Ok(local) = endpoint.local_addr() else {
        return Vec::new();
    };
    let mut out: Vec<SocketAddr> = theirs
        .iter()
        .take(MAX_DIRECT_ADDRS)
        .map(|a| canonical(*a))
        .filter(|a| (a.is_ipv4() || local.is_ipv6()) && a.port() != 0)
        .filter(|a| usable_ip(a.ip()))
        .collect();
    out.dedup();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapped_addresses_are_canonical() {
        let mapped: SocketAddr = "[::ffff:203.0.113.9]:5000".parse().unwrap();
        assert_eq!(canonical(mapped), "203.0.113.9:5000".parse().unwrap());
        let v6: SocketAddr = "[2001:db8::1]:5000".parse().unwrap();
        assert_eq!(canonical(v6), v6);
    }

    #[test]
    fn primary_public_v4_skips_private_and_link_local() {
        let addrs: Vec<SocketAddr> = vec![
            "192.168.1.2:5000".parse().unwrap(),
            "169.254.1.2:5000".parse().unwrap(),
            "[2001:db8::1]:5000".parse().unwrap(),
            "183.253.42.80:29355".parse().unwrap(),
        ];
        assert_eq!(
            primary_public_v4(&addrs),
            Some("183.253.42.80:29355".parse().unwrap())
        );
    }

    #[test]
    fn spray_ports_prioritizes_nearby_and_rotates_by_round() {
        let r2 = spray_ports(29355, 2, 128);
        let r3 = spray_ports(29355, 3, 128);
        assert_eq!(r2.len(), 128);
        assert!(r2.contains(&29356));
        assert!(r2.contains(&29354));
        assert!(!r2.contains(&29355));
        assert!(r2.iter().all(|&p| p >= 1024));
        assert_ne!(r2[40..], r3[40..]);
    }

    #[test]
    fn spray_targets_scale_up_on_round_3() {
        let addrs: Vec<SocketAddr> = vec![
            "192.168.1.2:5000".parse().unwrap(),
            "183.253.42.80:29355".parse().unwrap(),
        ];
        assert!(spray_targets(&addrs, 1).is_empty());
        assert_eq!(spray_targets(&addrs, 2).len(), SPRAY_PORTS_ROUND_2);
        assert_eq!(spray_targets(&addrs, 3).len(), SPRAY_PORTS_ROUND_3);
    }

    #[tokio::test]
    async fn run_aux_punches_chunks_and_stops_on_signal() {
        let loopback: SocketAddr = (Ipv4Addr::LOCALHOST, 0).into();
        let ((rx_sock, rx_punch, rx_rt), _) = bind_aux(loopback).unwrap();
        let rx_ep = Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            None,
            rx_sock,
            rx_rt,
        )
        .unwrap();
        let target: SocketAddr = (Ipv4Addr::LOCALHOST, rx_ep.local_addr().unwrap().port()).into();
        let token = probe_token(&[1u8; 32], &[2u8; 32], 2);
        let (mut probes, _guard) = rx_punch.listen(token);

        let mut punches = Vec::new();
        let mut keep_eps = Vec::new();
        for _ in 0..(AUX_PUNCH_BATCH + 4) {
            let ((sock, punch, rt), _) = bind_aux(loopback).unwrap();
            let ep =
                Endpoint::new_with_abstract_socket(quinn::EndpointConfig::default(), None, sock, rt)
                    .unwrap();
            keep_eps.push(ep);
            punches.push((punch, target));
        }

        let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(run_aux_punches(punches, token, stop_rx));
        let first = tokio::time::timeout(Duration::from_secs(2), probes.recv())
            .await
            .unwrap();
        assert!(first.is_some());
        let _ = stop_tx.send_replace(true);
        tokio::time::timeout(Duration::from_millis(200), task)
            .await
            .expect("aux punch loop did not stop promptly")
            .unwrap();
        drop(keep_eps);
        drop(rx_ep);
    }
}
