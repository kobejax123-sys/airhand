//! 直连：在中转之外再打通一条两端之间的路（协议见 `airhand_proto` 的"直连"）。
//!
//! * [`Punch`]（`socket`）：连中转的那个 UDP socket 也用来打洞（同一个本地端口，NAT 映射可能不同）；
//! * `tls`：直连的 QUIC 配置和证书。两端各有一张临时生成的自签名证书，指纹在加密的控制通道上交换
//!   （`DirectOffer::cert`），TLS 双向认证只认它：握手完成时就知道对面是谁，中间人冒充不了任何一边
//!   （和 WebRTC 把 DTLS 证书的指纹放进信令里一样）；
//! * 直连上对方的流和数据报由 [`crate::lanes::accept_direct`] 交给会话，和中转上来的放在一起合并（`crate::merge`）；
//! * 本端往哪条路发由会话的 [`Paths`] 决定：直连通了接上去（控制通道每一帧、Ping / Pong / 确认两条路都发），
//!   断了拿下来；
//! * 候选地址两种地址族都给（[`candidates`]）：同一 socket 可以通过同一中转的 A、AAAA 两个地址分别观察映射。中转走 IPv4 时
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
pub(crate) use socket::{bind, bind_aux};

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
    punch: &Punch,
    relay: &Connection,
    observed: SocketAddr,
    round: u32,
) -> (Vec<SocketAddr>, u8) {
    let mut out = vec![canonical(observed)];
    let mut families = if out[0].is_ipv4() { 1 } else { 2 };
    let Ok(local) = endpoint.local_addr() else {
        return (out, families);
    };
    // 两个映射都保留中转看到的端口，不让虚拟网卡或同 IP 的本地端口挤掉它们。
    if let Some(other) = punch.mapped(endpoint).await
        && other.is_ipv4() != out[0].is_ipv4()
    {
        out.push(other);
        families = 3;
    }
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
    (out, families)
}

/// 第 2 轮起额外开的打洞 socket：每个打 [`AUX_PUNCHES`] 次洞、间隔 [`AUX_PUNCH_EVERY`]；
/// 按序号每 [`AUX_BATCH`] 个错开 [`AUX_BATCH_EVERY`]，上百个 socket 不在同一刻群发，免得路由器丢包或限流
pub(crate) const AUX_CTRL_SOCKETS: usize = 160;
pub(crate) const AUX_HOST_SOCKETS: usize = 96;
const AUX_PUNCHES: usize = 5;
const AUX_PUNCH_EVERY: Duration = Duration::from_millis(600);
const AUX_BATCH: usize = 24;
const AUX_BATCH_EVERY: Duration = Duration::from_millis(25);

/// 第 `idx` 个辅助 socket 往 `target` 打洞（见 [`AUX_PUNCHES`]）
pub(crate) async fn aux_punch(
    punch: &Punch,
    target: SocketAddr,
    token: Option<[u8; 16]>,
    idx: usize,
) {
    tokio::time::sleep(AUX_BATCH_EVERY * (idx / AUX_BATCH) as u32).await;
    let mut tick = tokio::time::interval(AUX_PUNCH_EVERY);
    for _ in 0..AUX_PUNCHES {
        tick.tick().await;
        punch.send(target, token);
    }
}

/// 向对端公网 IPv4 扫描的端口数：第 1 轮只扫前后各 16 个（NAT 常把新端口分在原端口附近），
/// 第 2 轮 1024 个，第 3 轮起 1536 个
const SPRAY_PORTS_ROUND_1: usize = 32;
const SPRAY_PORTS_ROUND_2: usize = 1024;
const SPRAY_PORTS_ROUND_3: usize = 1536;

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

/// 端口扫描目标：对端 NAT 给直连分的端口和中转看到的不同（对称 NAT）时，
/// 猜它附近的端口，对方的打洞包一旦打进来，就由 [`Punch`] 学到真实端口
pub(crate) fn spray_targets(addrs: &[SocketAddr], round: u32) -> Vec<SocketAddr> {
    let count = match round {
        0 | 1 => SPRAY_PORTS_ROUND_1,
        2 => SPRAY_PORTS_ROUND_2,
        _ => SPRAY_PORTS_ROUND_3,
    };
    primary_public_v4(addrs)
        .map(|a| {
            spray_ports(a.port(), round, count)
                .into_iter()
                .map(|p| SocketAddr::new(a.ip(), p))
                .collect()
        })
        .unwrap_or_default()
}

/// 先扫 `base` 前后各 16 个端口，再在 `±4096` 内随机，最后撒向全端口段；随机序列随轮次变化
fn spray_ports(base: u16, round: u32, count: usize) -> Vec<u16> {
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
pub(crate) fn usable_ip(ip: IpAddr) -> bool {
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
    let mut out = Vec::new();
    for &addr in theirs.iter().take(MAX_DIRECT_ADDRS) {
        let a = canonical(addr);
        if (a.is_ipv4() || local.is_ipv6())
            && a.port() != 0
            && usable_ip(a.ip())
            && !out.contains(&a)
        {
            out.push(a);
        }
    }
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
        let r1: Vec<u16> = spray_targets(&addrs, 1).iter().map(|a| a.port()).collect();
        assert_eq!(r1.len(), SPRAY_PORTS_ROUND_1);
        assert!(r1.iter().all(|p| p.abs_diff(29355) <= 16));
        assert_eq!(spray_targets(&addrs, 2).len(), SPRAY_PORTS_ROUND_2);
        assert_eq!(spray_targets(&addrs, 3).len(), SPRAY_PORTS_ROUND_3);
    }
}
