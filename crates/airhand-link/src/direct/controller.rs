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
use tracing::{debug, info, warn};

use super::tls::{Cert, SERVER_NAME, client_config};
use super::{Paths, ProbeEvent, Punch, candidates, probe_token, usable};
use crate::lanes::{Feed, accept_direct, open_lane};

/// 最多花这么久连被控端的直连（含错峰等待，被控端那边在收到回答后再等 8 秒）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// 回复候选地址后，等被控端先发出第一批敲门包的错峰时间范围与余量
/// （按端到端中转 RTT 估算，确保中转晚高峰抖动到 1～2 秒时也不会提前撞死被控端的多层 NAT）
const LEAD_MIN: Duration = Duration::from_millis(80);
const LEAD_MAX: Duration = Duration::from_millis(2500);
const LEAD_MARGIN: Duration = Duration::from_millis(100);
/// 控制端发打洞探测包的间隔与最大轮数
const PROBE_EVERY: Duration = Duration::from_millis(80);
const MAX_PROBES: usize = 30;
/// 探测发出后这么久仍未收到回包，则兜底并发起所有候选地址的 QUIC 握手（兼容不回 Pong 的旧版被控端）
const FALLBACK_CONNECT_AFTER: Duration = Duration::from_millis(600);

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
        answer(DirectOffer {
            round: offer.round,
            addrs: ours,
            cert: cert.fingerprint,
        });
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
                &endpoint,
                &punch,
                &cert,
                offer.cert,
                &addrs,
                token,
                &mut probes,
                lead,
            ) => c,
            // 被控端已经开始下一轮了
            o = offers.recv() => {
                next = o;
                if next.is_none() { return; }
                continue;
            }
        };
        drop(_probe_guard);
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                debug!(session_id, "no direct path this round: {e:#}");
                continue;
            }
        };
        // 被控端用的是这边开了控制通道的那一条：开不了就用不上
        let send = match open_lane(&conn, session_id, SessionLane::Control).await {
            Ok(s) => s,
            Err(e) => {
                debug!(session_id, "can't open the direct lanes: {e:#}");
                conn.close(0u32.into(), b"lanes");
                continue;
            }
        };
        info!(session_id, peer = %conn.remote_address(), "direct path established");
        let mut tasks = JoinSet::new();
        tasks.spawn(accept_direct(conn.clone(), session_id, feed.clone(), None));
        tasks.spawn(paths.attach(conn.clone(), send));
        tokio::select! {
            e = conn.closed() => info!(session_id, "direct path closed: {e}"),
            o = offers.recv() => next = o,
        }
        paths.detach();
        drop(tasks);
        conn.close(0u32.into(), b"closed");
        if next.is_none() && offers.is_closed() {
            return;
        }
    }
}

/// 尝试对 `addr` 发起一条 QUIC 直连（已试过则跳过；单个地址同步失败不影响其余候选）
fn start_attempt(
    session_id: u64,
    endpoint: &Endpoint,
    config: &ClientConfig,
    addr: SocketAddr,
    tried: &mut Vec<SocketAddr>,
    attempts: &mut JoinSet<(SocketAddr, std::result::Result<Connection, quinn::ConnectionError>)>,
    last: &mut anyhow::Error,
) {
    if tried.contains(&addr) {
        return;
    }
    tried.push(addr);
    debug!(session_id, peer = %addr, "starting direct QUIC handshake");
    match endpoint.connect_with(config.clone(), addr, SERVER_NAME) {
        Ok(connecting) => {
            attempts.spawn(async move { (addr, connecting.await) });
        }
        Err(e) => {
            debug!(session_id, peer = %addr, "direct QUIC connect_with failed immediately: {e}");
            *last = e.into();
        }
    }
}

/// 先错峰等被控端发出第一批敲门包、再用 48 字节探测包确认双方 NAT 已放行，
/// 收到对端探测包/回显后立刻往实测可达的地址发起 QUIC 握手；超时未收到探测回包则兜底尝试全部候选。
/// 先连上的胜出：其余的随之取消，已经连上的随之关掉（它们上面一条流也没开过，被控端不会选它们）。
#[allow(clippy::too_many_arguments)]
async fn connect(
    session_id: u64,
    endpoint: &Endpoint,
    punch: &Punch,
    cert: &Cert,
    host: [u8; 32],
    addrs: &[SocketAddr],
    token: [u8; 16],
    probes: &mut mpsc::Receiver<ProbeEvent>,
    lead: Duration,
) -> Result<Connection> {
    if addrs.is_empty() {
        return Err(anyhow::anyhow!("the host has no usable address"));
    }
    let config = client_config(cert, host)?;
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        let mut attempts: JoinSet<(
            SocketAddr,
            std::result::Result<Connection, quinn::ConnectionError>,
        )> = JoinSet::new();
        let mut tried: Vec<SocketAddr> = Vec::new();
        let mut last = anyhow::anyhow!("the host has no usable address");

        // 错峰等待：让回复先经中转到达被控端、被控端先发出敲门包打开它的 NAT；
        // 若期间就已经收到被控端的敲门包，立刻提前唤醒并开始建连
        debug!(
            session_id,
            lead_ms = lead.as_millis() as u64,
            ?addrs,
            "waiting briefly before direct probing so the host punches first"
        );
        let early = tokio::select! {
            _ = tokio::time::sleep(lead) => None,
            ev = probes.recv() => ev,
        };
        if let Some(ev) = early {
            debug!(
                session_id,
                peer = %ev.from,
                kind = ?ev.kind,
                "direct probe arrived early during lead wait"
            );
            start_attempt(
                session_id,
                endpoint,
                &config,
                ev.from,
                &mut tried,
                &mut attempts,
                &mut last,
            );
        }

        let mut sent = 0usize;
        let mut tick = tokio::time::interval(PROBE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let fallback = tokio::time::sleep(FALLBACK_CONNECT_AFTER);
        tokio::pin!(fallback);
        let mut fallback_done = false;

        loop {
            tokio::select! {
                _ = tick.tick(), if sent < MAX_PROBES => {
                    if sent == 0 {
                        debug!(session_id, ?addrs, "sending direct probe pings");
                    }
                    for &addr in addrs {
                        punch.send_ping(addr, &token);
                    }
                    sent += 1;
                }
                Some(ev) = probes.recv() => {
                    if !tried.contains(&ev.from) {
                        debug!(
                            session_id,
                            peer = %ev.from,
                            kind = ?ev.kind,
                            "direct probe confirmed"
                        );
                    }
                    start_attempt(
                        session_id,
                        endpoint,
                        &config,
                        ev.from,
                        &mut tried,
                        &mut attempts,
                        &mut last,
                    );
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
                            session_id,
                            endpoint,
                            &config,
                            addr,
                            &mut tried,
                            &mut attempts,
                            &mut last,
                        );
                    }
                    if attempts.is_empty() {
                        return Err(last);
                    }
                }
                Some(done) = attempts.join_next(), if !attempts.is_empty() => {
                    match done {
                        Ok((_addr, Ok(conn))) => return Ok(conn),
                        Ok((addr, Err(e))) => {
                            debug!(session_id, peer = %addr, "direct QUIC handshake failed: {e}");
                            last = e.into();
                        }
                        Err(e) => last = e.into(),
                    }
                    if fallback_done && attempts.is_empty() && sent >= MAX_PROBES {
                        return Err(last);
                    }
                }
                else => return Err(last),
            }
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("timed out connecting the direct path"))?
}
