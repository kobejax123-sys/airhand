//! 控制端的直连（见 [`super`] 的模块说明）：被控端发来一轮候选地址和它的证书指纹（`HostMsg::Direct`），回答本端的
//! 地址和本端证书的指纹，先短暂错峰等被控端打开自己的 NAT 映射，再互发 48 字节探测包确认双向打通（并识别对端
//! 真实来源端口），确认可达后从连中转的 endpoint 发起 QUIC 连接（若对方是旧版不回探测，短暂等待后兜底尝试全部候选，
//! 先连上的胜出，TLS 只认被控端给的指纹）；通了之后接到会话的 [`Paths`] 上（控制通道、Ping / 确认也从直连发一份），
//! 直连上被控端发来的流、数据报交给会话。被控端的探测由会话的接收端从同一条路弹回去（[`crate::controller::HostReceiver`]）。
//!
//! 好几个地址可能通到同一个被控端（同一台电脑的不同地址、局域网的 IPv4 和 IPv6……），两边都会连上好几条：
//! 用哪一条由这边决定，选中之后马上在上面开控制通道、其余的关掉，被控端认的是先开了流的那一条（见 [`super::host`]）。

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use airhand_proto::SessionLane;
use airhand_proto::session::DirectOffer;
use anyhow::Result;
use quinn::{ClientConfig, Connection, Endpoint};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::tls::{Cert, SERVER_NAME, client_config};
use super::{
    AuxKeep, LEAD_MAX, LEAD_MIN, PROBE_TICK, Paths, ProbeEvent, ProbeKind, Punch, SPRAY_BATCH,
    bind_aux, candidates, primary_public_v4, probe_token, run_aux_punches, spray_targets, usable,
};
use crate::lanes::{Feed, accept_direct, open_lane};

/// 最多花这么久连被控端的直连（含错峰等待，被控端那边在收到回答后再等 8 秒）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 错峰等待超过估算的中转往返时间的余量
const LEAD_MARGIN: Duration = Duration::from_millis(100);
/// 控制端发主候选探测包的次数（每 2 拍即 80ms 发一轮）
const MAX_PROBES: usize = 40;
/// 探测发出后这么久仍未收到回包，则兜底并发起所有候选地址的 QUIC 握手（兼容不回 Pong 的旧版被控端）
const FALLBACK_CONNECT_AFTER: Duration = Duration::from_millis(600);
/// 第 2 轮起针对对称 NAT / CGNAT 的辅助多端口数
const AUX_CTRL_SOCKETS: usize = 160;

/// 控制端会话的直连任务要的东西
pub(crate) struct Session {
    pub endpoint: Endpoint,
    pub punch: Punch,
    pub session_id: u64,
    /// 服务器看到的本机地址（`SessionGrant::observed`）
    pub observed: SocketAddr,
    /// 会话的两条路：直连通了接上去、断了拿下来
    pub paths: Paths,
    /// 最近量到的端到端往返时延（毫秒，0 表示尚未量到）
    pub relay_rtt_ms: Arc<AtomicU32>,
    /// 直连上来的流、数据报交给这个会话
    pub feed: Feed,
    /// 被控端发来的候选地址（会话的读任务转过来的）
    pub offers: mpsc::Receiver<DirectOffer>,
    /// 回答被控端（`ControllerMsg::Direct`，排进命令队列）
    pub answer: Box<dyn Fn(DirectOffer) + Send + Sync>,
}

/// 会话的直连任务（见模块说明）。被控端不再发候选地址（会话结束）时返回
pub(crate) async fn run(s: Session) {
    let Session {
        endpoint,
        punch,
        session_id,
        observed,
        paths,
        relay_rtt_ms,
        feed,
        mut offers,
        answer,
    } = s;
    let cert = match Cert::generate() {
        Ok(c) => c,
        Err(e) => {
            warn!(session_id, "direct paths are unavailable: {e:#}");
            return;
        }
    };
    let mut next: Option<DirectOffer> = None;
    loop {
        let offer = match next.take() {
            Some(o) => o,
            None => match offers.recv().await {
                Some(o) => o,
                None => return,
            },
        };
        let ours = candidates(&endpoint, paths.relay(), observed, offer.round).await;
        debug!(session_id, round = offer.round, ?ours, theirs = ?offer.addrs, "the host offers a direct path");
        // 先注册探测监听再发回答：局域网或本机回环时被控端的第一个敲门包几毫秒就到
        let token = probe_token(&offer.cert, &cert.fingerprint, offer.round);
        let (mut probes, _probe_guard) = punch.listen(token);
        let addrs = usable(&offer.addrs, &endpoint);
        // 优先取实测端到端中转延迟（含本端到中转与中转到被控端两段）；还没量到时按本端到中转 RTT 的两倍估算
        let e2e_ms = u64::from(relay_rtt_ms.load(Ordering::Relaxed));
        let hop_rtt = paths.relay().rtt();
        let est = if e2e_ms > 0 {
            Duration::from_millis(e2e_ms)
        } else {
            hop_rtt.saturating_mul(2)
        };
        let lead = est.saturating_add(LEAD_MARGIN).clamp(LEAD_MIN, LEAD_MAX);
        let lead_until = Instant::now() + lead;
        answer(DirectOffer {
            round: offer.round,
            addrs: ours,
            cert: cert.fingerprint,
            lead_ms: Some(lead.as_millis() as u16),
        });
        debug!(
            session_id,
            round = offer.round,
            e2e_ms,
            relay_hop_ms = hop_rtt.as_millis() as u64,
            lead_ms = lead.as_millis() as u64,
            "calculated direct probe lead wait"
        );
        let conn = tokio::select! {
            c = connect(
                session_id,
                offer.round,
                &endpoint,
                &punch,
                &cert,
                offer.cert,
                &addrs,
                token,
                &mut probes,
                lead_until,
            ) => c,
            // 被控端已经开始下一轮了
            o = offers.recv() => {
                next = o;
                if next.is_none() { return; }
                continue;
            }
        };
        drop(_probe_guard);
        let (conn, _aux_keep) = match conn {
            Ok(c) => c,
            Err(e) => {
                debug!(session_id, round = offer.round, "no direct path this round: {e:#}");
                continue;
            }
        };
        let via = if _aux_keep.is_some() { "aux" } else { "primary" };
        // 被控端用的是这边开了控制通道的那一条：开不了就用不上；大块通道打开失败时仅控制与媒体走直连
        let send = match open_lane(&conn, session_id, SessionLane::Control).await {
            Ok(s) => s,
            Err(e) => {
                debug!(session_id, round = offer.round, via, "can't open the direct lanes: {e:#}");
                conn.close(0u32.into(), b"lanes");
                continue;
            }
        };
        let bulk = open_lane(&conn, session_id, SessionLane::Bulk).await.ok();
        info!(
            session_id,
            round = offer.round,
            via,
            peer = %conn.remote_address(),
            "direct path established"
        );
        let mut tasks = JoinSet::new();
        tasks.spawn(accept_direct(conn.clone(), session_id, feed.clone(), None));
        tasks.spawn(paths.attach(conn.clone(), send, bulk));
        tokio::select! {
            e = conn.closed() => info!(session_id, "direct path closed: {e}"),
            o = offers.recv() => next = o,
        }
        paths.detach();
        drop(tasks);
        conn.close(0u32.into(), b"closed");
        drop(_aux_keep);
        if next.is_none() && offers.is_closed() {
            return;
        }
    }
}

/// 尝试从 `ep_idx`（`None` 为主 endpoint）对 `addr` 发起一条 QUIC 直连；已试过则跳过
#[allow(clippy::too_many_arguments)]
fn start_attempt(
    ep_idx: Option<usize>,
    endpoint: &Endpoint,
    config: &ClientConfig,
    addr: SocketAddr,
    tried: &mut Vec<(Option<usize>, SocketAddr)>,
    attempts: &mut JoinSet<(
        Option<usize>,
        SocketAddr,
        std::result::Result<Connection, quinn::ConnectionError>,
    )>,
    last: &mut anyhow::Error,
) {
    if tried.contains(&(ep_idx, addr)) {
        return;
    }
    tried.push((ep_idx, addr));
    debug!(?ep_idx, peer = %addr, "starting direct QUIC handshake");
    match endpoint.connect_with(config.clone(), addr, SERVER_NAME) {
        Ok(connecting) => {
            attempts.spawn(async move { (ep_idx, addr, connecting.await) });
        }
        Err(e) => {
            debug!(?ep_idx, peer = %addr, "direct QUIC connect_with failed immediately: {e}");
            *last = e.into();
        }
    }
}

#[derive(Default)]
struct ProbeStats {
    primary_pings: usize,
    primary_pongs: usize,
    aux_pings: usize,
    aux_pongs: usize,
    attempted: usize,
    handshake_failed: usize,
}

/// 先错峰等被控端发出第一批敲门包、再用 48 字节探测包确认双方 NAT 已放行，
/// 收到对端探测包/回显后立刻往实测可达的地址发起 QUIC 握手；超时未收到探测回包则兜底尝试全部候选。
/// 第 2 轮起同时启用辅助多端口与端口喷洒以穿透对称 NAT / CGNAT。
#[allow(clippy::too_many_arguments)]
async fn connect(
    session_id: u64,
    round: u32,
    endpoint: &Endpoint,
    punch: &Punch,
    cert: &Cert,
    host: [u8; 32],
    addrs: &[SocketAddr],
    token: [u8; 16],
    probes: &mut mpsc::Receiver<ProbeEvent>,
    lead_until: Instant,
) -> Result<(Connection, Option<AuxKeep>)> {
    if addrs.is_empty() {
        return Err(anyhow::anyhow!("the host has no usable address"));
    }
    let config = client_config(cert, host)?;
    let spray_targets = spray_targets(addrs, round);

    let (aux_tx, mut aux_probes) = mpsc::channel::<(usize, ProbeEvent)>(256);
    let mut aux_pool: Vec<Option<(Endpoint, std::net::UdpSocket)>> = Vec::new();
    let mut aux_punches: Vec<(Punch, SocketAddr)> = Vec::new();
    let mut _aux_guards = Vec::new();
    let mut aux_tasks = JoinSet::new();
    if round >= 2
        && let Some(target) = primary_public_v4(addrs).or_else(|| addrs.first().copied())
    {
        for idx in 0..AUX_CTRL_SOCKETS {
            let Ok(((sock, aux_punch, runtime), raw)) = bind_aux(target) else {
                break;
            };
            let Ok(ep) = Endpoint::new_with_abstract_socket(
                quinn::EndpointConfig::default(),
                None,
                sock,
                runtime,
            ) else {
                continue;
            };
            let (mut rx, guard) = aux_punch.listen(token);
            _aux_guards.push(guard);
            let tx = aux_tx.clone();
            aux_tasks.spawn(async move {
                while let Some(ev) = rx.recv().await {
                    if tx.send((idx, ev)).await.is_err() {
                        break;
                    }
                }
            });
            aux_pool.push(Some((ep, raw)));
            aux_punches.push((aux_punch, target));
        }
        if !aux_pool.is_empty() {
            debug!(
                session_id,
                round,
                aux_sockets = aux_pool.len(),
                spray_ports = spray_targets.len(),
                "enhanced direct probing active (auxiliary sockets + port spray)"
            );
        }
    }
    drop(aux_tx);

    let mut stats = ProbeStats::default();
    let outcome = tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut attempts: JoinSet<(
            Option<usize>,
            SocketAddr,
            std::result::Result<Connection, quinn::ConnectionError>,
        )> = JoinSet::new();
        let mut tried: Vec<(Option<usize>, SocketAddr)> = Vec::new();
        let mut last = anyhow::anyhow!("the host has no usable address");

        // 错峰等待：让回复先经中转到达被控端、被控端先发出敲门包打开它的 NAT；
        // 若期间就已经收到被控端的敲门包，立刻提前唤醒并开始建连
        debug!(
            session_id,
            lead_ms = lead_until
                .saturating_duration_since(Instant::now())
                .as_millis() as u64,
            ?addrs,
            "waiting briefly before direct probing so the host punches first"
        );
        enum Early {
            Primary(ProbeEvent),
            Aux(usize, ProbeEvent),
        }
        let early = tokio::select! {
            _ = tokio::time::sleep_until(lead_until) => None,
            ev = probes.recv() => ev.map(Early::Primary),
            Some((idx, ev)) = aux_probes.recv() => Some(Early::Aux(idx, ev)),
        };
        let mut stop_spray = false;
        let (aux_stop_tx, aux_stop_rx) = tokio::sync::watch::channel(false);
        match early {
            Some(Early::Primary(ev)) => {
                debug!(
                    session_id,
                    peer = %ev.from,
                    kind = ?ev.kind,
                    "direct probe arrived early during lead wait"
                );
                match ev.kind {
                    ProbeKind::Ping => stats.primary_pings += 1,
                    ProbeKind::Pong => {
                        stats.primary_pongs += 1;
                        stop_spray = true;
                        let _ = aux_stop_tx.send_replace(true);
                    }
                }
                start_attempt(
                    None,
                    endpoint,
                    &config,
                    ev.from,
                    &mut tried,
                    &mut attempts,
                    &mut last,
                );
                stats.attempted = tried.len();
            }
            Some(Early::Aux(idx, ev)) => {
                debug!(
                    session_id,
                    aux_idx = idx,
                    peer = %ev.from,
                    kind = ?ev.kind,
                    "auxiliary direct probe arrived early during lead wait"
                );
                match ev.kind {
                    ProbeKind::Ping => stats.aux_pings += 1,
                    ProbeKind::Pong => {
                        stats.aux_pongs += 1;
                        stop_spray = true;
                        let _ = aux_stop_tx.send_replace(true);
                    }
                }
                if let Some((ep, _)) = &aux_pool[idx] {
                    start_attempt(
                        Some(idx),
                        ep,
                        &config,
                        ev.from,
                        &mut tried,
                        &mut attempts,
                        &mut last,
                    );
                    stats.attempted = tried.len();
                }
            }
            None => {}
        }

        // 错峰等待结束后再启动辅助端口发送，避免提前撞死被控端的多层 NAT
        if !aux_punches.is_empty() && !*aux_stop_rx.borrow() {
            let punches = std::mem::take(&mut aux_punches);
            aux_tasks.spawn(run_aux_punches(punches, token, aux_stop_rx));
        }

        let mut sent = 0usize;
        let mut tick_idx = 0usize;
        let mut spray_cursor = 0usize;
        let spray_total = spray_targets.len() * 2;
        let mut tick = tokio::time::interval(PROBE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let fallback = tokio::time::sleep(FALLBACK_CONNECT_AFTER);
        tokio::pin!(fallback);
        let mut fallback_done = false;

        loop {
            let need_spray = !stop_spray && !spray_targets.is_empty() && spray_cursor < spray_total;
            tokio::select! {
                _ = tick.tick(), if sent < MAX_PROBES || need_spray => {
                    if tick_idx.is_multiple_of(2) && sent < MAX_PROBES {
                        if sent == 0 {
                            debug!(session_id, ?addrs, "sending direct probe pings");
                        }
                        for &addr in addrs {
                            punch.send_ping(addr, &token);
                        }
                        sent += 1;
                    }
                    if need_spray {
                        for _ in 0..SPRAY_BATCH {
                            let target = spray_targets[spray_cursor % spray_targets.len()];
                            punch.send_ping(target, &token);
                            spray_cursor += 1;
                            if spray_cursor >= spray_total {
                                break;
                            }
                        }
                    }
                    tick_idx += 1;
                }
                Some(ev) = probes.recv() => {
                    match ev.kind {
                        ProbeKind::Ping => stats.primary_pings += 1,
                        ProbeKind::Pong => {
                            stats.primary_pongs += 1;
                            stop_spray = true;
                            let _ = aux_stop_tx.send_replace(true);
                        }
                    }
                    if !tried.contains(&(None, ev.from)) {
                        debug!(
                            session_id,
                            peer = %ev.from,
                            kind = ?ev.kind,
                            "direct probe confirmed"
                        );
                    }
                    start_attempt(
                        None,
                        endpoint,
                        &config,
                        ev.from,
                        &mut tried,
                        &mut attempts,
                        &mut last,
                    );
                    stats.attempted = tried.len();
                }
                Some((idx, ev)) = aux_probes.recv() => {
                    match ev.kind {
                        ProbeKind::Ping => stats.aux_pings += 1,
                        ProbeKind::Pong => {
                            stats.aux_pongs += 1;
                            stop_spray = true;
                            let _ = aux_stop_tx.send_replace(true);
                        }
                    }
                    if !tried.contains(&(Some(idx), ev.from)) {
                        debug!(
                            session_id,
                            aux_idx = idx,
                            peer = %ev.from,
                            kind = ?ev.kind,
                            "auxiliary direct probe confirmed"
                        );
                    }
                    if let Some((ep, _)) = &aux_pool[idx] {
                        start_attempt(
                            Some(idx),
                            ep,
                            &config,
                            ev.from,
                            &mut tried,
                            &mut attempts,
                            &mut last,
                        );
                        stats.attempted = tried.len();
                    }
                }
                _ = &mut fallback, if !fallback_done => {
                    fallback_done = true;
                    debug!(
                        session_id,
                        already_tried = tried.len(),
                        total = addrs.len(),
                        "direct probe fallback: attempting remaining candidate addresses"
                    );
                    for &addr in addrs {
                        start_attempt(
                            None,
                            endpoint,
                            &config,
                            addr,
                            &mut tried,
                            &mut attempts,
                            &mut last,
                        );
                    }
                    stats.attempted = tried.len();
                    if attempts.is_empty() {
                        return Err(last);
                    }
                }
                Some(done) = attempts.join_next(), if !attempts.is_empty() => {
                    match done {
                        Ok((maybe_idx, _addr, Ok(conn))) => {
                            let aux_keep = maybe_idx
                                .and_then(|idx| aux_pool.get_mut(idx).and_then(Option::take))
                                .map(|(ep, raw)| AuxKeep::new(ep, raw));
                            return Ok((conn, aux_keep));
                        }
                        Ok((_maybe_idx, addr, Err(e))) => {
                            stats.handshake_failed += 1;
                            debug!(session_id, peer = %addr, "direct QUIC handshake failed: {e}");
                            last = e.into();
                        }
                        Err(e) => last = e.into(),
                    }
                    let spray_done = stop_spray || spray_targets.is_empty() || spray_cursor >= spray_total;
                    if fallback_done && attempts.is_empty() && sent >= MAX_PROBES && spray_done {
                        return Err(last);
                    }
                }
                else => return Err(last),
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out connecting the direct path"));

    aux_tasks.abort_all();
    for (ep, _) in aux_pool.into_iter().flatten() {
        ep.close(0u32.into(), b"unused");
    }
    let outcome = outcome.and_then(|r| r);
    if outcome.is_err() {
        debug!(
            session_id,
            round,
            primary_pings = stats.primary_pings,
            primary_pongs = stats.primary_pongs,
            aux_pings = stats.aux_pings,
            aux_pongs = stats.aux_pongs,
            attempted = stats.attempted,
            handshake_failed = stats.handshake_failed,
            "direct round probe summary"
        );
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct::tls;
    use std::net::Ipv4Addr;

    #[tokio::test]
    async fn controller_connects_via_auxiliary_socket_on_round_2() {
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let ((h_sock, h_punch, h_rt), _) = bind_aux(loopback).unwrap();
        let host_cert = Cert::generate().unwrap();
        let host_ep = Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(tls::server_config(&host_cert).unwrap()),
            h_sock,
            h_rt,
        )
        .unwrap();
        let host_real_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, host_ep.local_addr().unwrap().port()));

        let ((c_sock, c_punch, c_rt), _) = bind_aux(loopback).unwrap();
        let ctrl_ep = Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            None,
            c_sock,
            c_rt,
        )
        .unwrap();
        let ctrl_primary_port = ctrl_ep.local_addr().unwrap().port();
        let ctrl_cert = Cert::generate().unwrap();

        // 模拟被对称 NAT / 防火墙挡住的主路径：丢掉控制端主端口的包，只放行辅助端口并经此转发给被控端
        let nat_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let nat_addr = nat_sock.local_addr().unwrap();
        let nat_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut mapped_ctrl: Option<SocketAddr> = None;
            loop {
                let Ok((n, from)) = nat_sock.recv_from(&mut buf).await else {
                    break;
                };
                if from == host_real_addr {
                    if let Some(target) = mapped_ctrl {
                        let _ = nat_sock.send_to(&buf[..n], target).await;
                    }
                } else if from.port() != ctrl_primary_port {
                    mapped_ctrl = Some(from);
                    let _ = nat_sock.send_to(&buf[..n], host_real_addr).await;
                }
            }
        });

        let round = 2;
        let token = probe_token(&host_cert.fingerprint, &ctrl_cert.fingerprint, round);
        let (_h_rx, _h_guard) = h_punch.listen(token);
        let accept_task = tokio::spawn(async move {
            let incoming = host_ep.accept().await.unwrap();
            let conn = incoming.await.unwrap();
            assert_eq!(tls::peer_fingerprint(&conn), Some(ctrl_cert.fingerprint));
            conn
        });

        let (mut probes, _c_guard) = c_punch.listen(token);
        let (conn, aux_keep) = connect(
            1,
            round,
            &ctrl_ep,
            &c_punch,
            &ctrl_cert,
            host_cert.fingerprint,
            &[nat_addr],
            token,
            &mut probes,
            Instant::now() + Duration::from_millis(80),
        )
        .await
        .unwrap();
        assert!(aux_keep.is_some());
        let host_conn = accept_task.await.unwrap();
        assert_eq!(
            conn.remote_address().port(),
            nat_addr.port(),
            "connected through the simulated symmetric NAT"
        );
        drop(host_conn);
        nat_task.abort();
    }

    #[tokio::test]
    async fn one_way_ping_does_not_stop_auxiliary_punching() {
        let loopback = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        let ((h_sock, h_punch, h_rt), _) = bind_aux(loopback).unwrap();
        let host_cert = Cert::generate().unwrap();
        let host_ep = Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            Some(tls::server_config(&host_cert).unwrap()),
            h_sock,
            h_rt,
        )
        .unwrap();
        let host_real_addr =
            SocketAddr::from((Ipv4Addr::LOCALHOST, host_ep.local_addr().unwrap().port()));

        let ((c_sock, c_punch, c_rt), _) = bind_aux(loopback).unwrap();
        let ctrl_ep = Endpoint::new_with_abstract_socket(
            quinn::EndpointConfig::default(),
            None,
            c_sock,
            c_rt,
        )
        .unwrap();
        let ctrl_primary_port = ctrl_ep.local_addr().unwrap().port();
        let ctrl_primary_addr = SocketAddr::from((Ipv4Addr::LOCALHOST, ctrl_primary_port));
        let ctrl_cert = Cert::generate().unwrap();

        // 模拟双端对称 NAT：只放行辅助端口转发到被控端，主端口无法直通
        let nat_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let nat_addr = nat_sock.local_addr().unwrap();
        let nat_task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut mapped_ctrl: Option<SocketAddr> = None;
            loop {
                let Ok((n, from)) = nat_sock.recv_from(&mut buf).await else {
                    break;
                };
                if from == host_real_addr {
                    if let Some(target) = mapped_ctrl {
                        let _ = nat_sock.send_to(&buf[..n], target).await;
                    }
                } else if from.port() != ctrl_primary_port {
                    mapped_ctrl = Some(from);
                    let _ = nat_sock.send_to(&buf[..n], host_real_addr).await;
                }
            }
        });

        let round = 2;
        let token = probe_token(&host_cert.fingerprint, &ctrl_cert.fingerprint, round);
        let (_h_rx, _h_guard) = h_punch.listen(token);
        let accept_task = tokio::spawn(async move {
            let incoming = host_ep.accept().await.unwrap();
            incoming.await.unwrap()
        });

        let (mut probes, _c_guard) = c_punch.listen(token);
        // 在错峰期间往控制端主端口发一个“黑洞地址”的单向 Ping，验证不会被提前关停辅助打洞
        let ((_b_sock, b_punch, _b_rt), _) = bind_aux(loopback).unwrap();
        b_punch.send_ping(ctrl_primary_addr, &token);

        let (conn, aux_keep) = tokio::time::timeout(
            Duration::from_secs(3),
            connect(
                1,
                round,
                &ctrl_ep,
                &c_punch,
                &ctrl_cert,
                host_cert.fingerprint,
                &[nat_addr],
                token,
                &mut probes,
                Instant::now() + Duration::from_millis(80),
            ),
        )
        .await
        .expect("timed out: one-way ping likely stopped auxiliary punching")
        .unwrap();
        assert!(aux_keep.is_some());
        let host_conn = accept_task.await.unwrap();
        assert_eq!(conn.remote_address().port(), nat_addr.port());
        drop(host_conn);
        nat_task.abort();
    }
}
