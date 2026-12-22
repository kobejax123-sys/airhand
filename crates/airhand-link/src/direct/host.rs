//! 被控端的直连（见 [`super`] 的模块说明）。
//!
//! * [`DirectHub`]：被控端和服务器的一条连接上一个。在连中转的 endpoint 上接受控制端连过来的直连，按控制端证书的指纹
//!   交给那个会话（有会话在发候选地址时才接受：被控端不是一台随便能连的服务器）；
//! * [`run`]：每个会话一个任务。会话开始之后发一轮候选地址（[`HostMsg::Direct`]，带着本端证书的指纹），等控制端回答
//!   （带着它的指纹）、打洞、等它连过来（它可能从好几个地址都连上了：用它开了流的那一条，见 [`chosen`]）；
//!   通了之后接到会话的 [`Paths`] 上，每 [`PROBE_EVERY`] 在两条路上各探测一次（`HostDatagram::Probe`），
//!   按 [`Selector`] 换路；断了过一会儿再来一轮。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use airhand_proto::SessionLane;
use airhand_proto::handshake::RoutePolicy;
use airhand_proto::session::{DirectOffer, HostDatagram, HostMsg, PathReport, PathState};
use anyhow::{Context, Result};
use quinn::{Connection, Endpoint, RecvStream};
use tokio::sync::{Notify, Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use super::select::{PROBE_EVERY, Selector, Switch};
use super::tls::{self, Cert};
use super::{
    AUX_HOST_SOCKETS, Punch, Via, aux_punch, bind_aux, candidates, primary_public_v4, usable,
};
use crate::clock::now_us;
use crate::host::{Acks, Outbox, Request};
use crate::lanes::{Feed, accept_direct, open_lane};
use crate::paths::{DatagramSender, Paths};
use crate::tasks::OwnedTask;

/// 同时最多这么多条还没交给会话的直连（握手中、等控制端的回答到）
const MAX_ARRIVING: usize = 8;
/// 发了候选地址之后最多等控制端的回答这么久
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// 收到控制端的回答之后最多等它连过来这么久；连过来的连接最多等它的回答这么久（回答和连接谁先到都可能）
const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
/// 第 1、2 轮等控制端连过来的时间，之后按 [`CONNECT_TIMEOUT`]。第 1 轮只有常规打洞，正常的 NAT 一秒内就通，
/// 打不通尽快进入第 2 轮的扫端口和辅助 socket；第 2 轮扫端口两遍约 3.4 秒，辅助 socket 打洞约 3 秒
const ROUND_TIMEOUT: [Duration; 2] = [Duration::from_millis(1500), Duration::from_millis(4500)];
/// 直连断了之后过这么久再来一轮
const RETRY_AFTER_LOSS: Duration = Duration::from_secs(2);
/// 打不通（例如对称 NAT）：尽快进入第 2、3 轮扩大扫端口（见 [`super::spray_targets`]），20 秒后再试最后一轮，之后这个会话不再试
const RETRY_AFTER_FAILURE: [Duration; 3] = [
    Duration::from_millis(150),
    Duration::from_millis(300),
    Duration::from_secs(20),
];

#[derive(Default)]
struct HubState {
    /// 正在发候选地址的会话有几个：只有这时才接受直连
    offering: usize,
    /// 控制端的证书指纹 → 等它连过来的会话
    expecting: HashMap<[u8; 32], mpsc::Sender<Connection>>,
}

/// 被控端和服务器的一条连接上的直连（见模块说明）
pub struct DirectHub {
    endpoint: Endpoint,
    punch: Punch,
    relay: Connection,
    cert: Cert,
    state: Mutex<HubState>,
    /// 有会话开始等控制端了
    expected: Notify,
}

/// 交给每个会话的直连（[`crate::host::Incoming::direct`]）
#[derive(Clone)]
pub struct HostLink {
    pub hub: Arc<DirectHub>,
    /// 服务器看到的本机地址（`ServerMsg::Incoming::observed`）
    pub observed: SocketAddr,
}

/// 一个会话在发候选地址（[`DirectHub::offering`]），丢掉时不再算
struct Offering(Arc<DirectHub>);

impl Drop for Offering {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().offering -= 1;
    }
}

/// 一个会话在等证书指纹是这个的控制端连过来（[`DirectHub::expect`]），丢掉时不再等
struct Expecting(Arc<DirectHub>, [u8; 32]);

impl Drop for Expecting {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().expecting.remove(&self.1);
    }
}

impl DirectHub {
    /// 在被控端和服务器的连接上开始接受直连（`endpoint`、`punch`、`relay` 是 [`crate::net::Signal`] 里的）。
    /// 返回的任务丢掉时停止
    pub fn start(
        endpoint: &Endpoint,
        punch: &Punch,
        relay: &Connection,
    ) -> Result<(Arc<Self>, OwnedTask<()>)> {
        let cert = Cert::generate()?;
        endpoint.set_server_config(Some(tls::server_config(&cert)?));
        let hub = Arc::new(Self {
            endpoint: endpoint.clone(),
            punch: punch.clone(),
            relay: relay.clone(),
            cert,
            state: Mutex::default(),
            expected: Notify::new(),
        });
        let task = OwnedTask(tokio::spawn(hub.clone().accept()));
        Ok((hub, task))
    }

    fn offering(self: &Arc<Self>) -> Offering {
        self.state.lock().unwrap().offering += 1;
        Offering(self.clone())
    }

    fn expect(self: &Arc<Self>, controller: [u8; 32]) -> (mpsc::Receiver<Connection>, Expecting) {
        let (tx, rx) = mpsc::channel(1);
        self.state.lock().unwrap().expecting.insert(controller, tx);
        self.expected.notify_waiters();
        (rx, Expecting(self.clone(), controller))
    }

    async fn accept(self: Arc<Self>) {
        let arriving = Arc::new(Semaphore::new(MAX_ARRIVING));
        while let Some(incoming) = self.endpoint.accept().await {
            let wanted = self.state.lock().unwrap().offering > 0;
            let permit = arriving.clone().try_acquire_owned();
            let (true, Ok(permit)) = (wanted, permit) else {
                incoming.refuse();
                continue;
            };
            let hub = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let from = incoming.remote_address();
                match tokio::time::timeout(CONNECT_TIMEOUT, hub.arrive(incoming)).await {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => debug!(%from, "refused a direct connection: {e:#}"),
                    Err(_) => debug!(%from, "a direct connection isn't expected by any session"),
                }
            });
        }
    }

    /// 控制端连过来：握手，按它证书的指纹交给在等它的会话（会话可能还没收到它的回答：等一会儿）
    async fn arrive(&self, incoming: quinn::Incoming) -> Result<()> {
        let conn = incoming.accept()?.await?;
        let fp = tls::peer_fingerprint(&conn).context("no client certificate")?;
        loop {
            let expected = self.expected.notified();
            let to = self.state.lock().unwrap().expecting.get(&fp).cloned();
            if let Some(to) = to {
                return to.send(conn).await.ok().context("the session ended");
            }
            expected.await;
        }
    }
}

/// 会话的直连任务要的东西（[`crate::host::HostStreams`] 给）
pub(crate) struct Session {
    pub policy: RoutePolicy,
    pub link: HostLink,
    pub session_id: u64,
    /// 会话的两条路：直连通了接上去、断了拿下来，画面、声音走哪条由这里决定
    pub paths: Paths,
    /// 发探测（控制数据报，每条路各一个）
    pub datagrams: DatagramSender,
    /// 弹回来的探测：从哪条路来、发出的时刻（`ControllerDatagram::Echo`，读任务转过来的）
    pub echoes: mpsc::Receiver<(Via, u64)>,
    /// 直连上来的流、数据报交给会话
    pub feed: Feed,
    /// 发 [`HostMsg::Direct`]
    pub out: Outbox,
    /// 控制端的回答（[`airhand_proto::session::ControllerMsg::Direct`]，读任务转过来的）
    pub answers: mpsc::Receiver<DirectOffer>,
    /// 画面的确认交给谁（平台的，会话开始时才有）：换路时告诉它
    pub acks: Arc<OnceLock<Arc<dyn Acks>>>,
    /// 直连断了要一个关键帧：交给会话
    pub keyframe: mpsc::WeakSender<Request>,
    /// 会话开始了（发了 Hello）才开始：之前不把本机的地址告诉控制端
    pub started: Arc<Notify>,
}

/// 会话的直连任务（见模块说明）。会话结束时被丢掉
pub(crate) async fn run(mut s: Session) {
    s.started.notified().await;
    let mut round = 0;
    let mut failures = 0;
    loop {
        round += 1;
        let hub = s.link.hub.clone();
        let (ours, families) = candidates(
            &hub.endpoint,
            &hub.punch,
            &hub.relay,
            s.link.observed,
            round,
        )
        .await;
        debug!(
            session_id = s.session_id,
            round,
            ?ours,
            "offering a direct path"
        );
        // 先开始接受再发：控制端一收到就会连过来
        let offering = hub.offering();
        let token = rand::random();
        let offer = DirectOffer {
            round,
            addrs: ours,
            cert: hub.cert.fingerprint,
            punch: Some(token),
            observed: Some(families),
        };
        if s.out.send(&HostMsg::Direct(offer)).is_err() {
            return;
        }
        let conn = establish(&mut s, round, token).await;
        drop(offering);
        let used = match conn {
            Ok((conn, first, _aux)) => {
                info!(
                    session_id = s.session_id,
                    peer = %conn.remote_address(),
                    "direct connection established, media path not yet selected"
                );
                serve(&mut s, round, conn, first).await
            }
            Err(state) => {
                info!(
                    session_id = s.session_id,
                    round,
                    ?state,
                    "direct path attempt failed"
                );
                let _ = s.out.send(&HostMsg::PathReport(PathReport {
                    round,
                    state,
                    relay_us: None,
                    direct_us: None,
                }));
                false
            }
        };
        if used {
            failures = 0;
            tokio::time::sleep(RETRY_AFTER_LOSS).await;
            continue;
        }
        // 没连上，或者连上了却用不了：都算没打通，间隔越来越长（不能每轮都当成"通过又断了"，那样会一直重来）
        let Some(wait) = RETRY_AFTER_FAILURE.get(failures) else {
            info!(
                session_id = s.session_id,
                "no direct path, staying on the relay"
            );
            return;
        };
        failures += 1;
        debug!(
            session_id = s.session_id,
            round, "no direct path this round"
        );
        tokio::time::sleep(*wait).await;
    }
}

/// 等控制端回答这一轮、打洞、等它连过来。返回它用的那条连接和它在上面开的第一条流（见 [`chosen`]）
async fn establish(
    s: &mut Session,
    round: u32,
    token: [u8; 16],
) -> Result<(Connection, RecvStream, Option<Endpoint>), PathState> {
    let answer = tokio::time::timeout(ANSWER_TIMEOUT, async {
        loop {
            let a = s.answers.recv().await?;
            if a.round == round {
                return Some(a);
            }
        }
    })
    .await
    .ok()
    .flatten()
    .ok_or(PathState::NoAnswer)?;
    let hub = s.link.hub.clone();
    let (mut arrived, _expecting) = hub.expect(answer.cert);
    let addrs = usable(&answer.addrs, &hub.endpoint);
    if addrs.is_empty() {
        return Err(PathState::Unavailable);
    }
    debug!(session_id = s.session_id, ?addrs, "punching");
    let mut listening = hub.punch.listen_with(token, &addrs);
    let mut shots = hub
        .punch
        .shots(&addrs, answer.punch, super::spray_targets(&addrs, round));
    // 第 2 轮起另开一批 socket 往控制端打洞：对称 NAT 给每个 socket 分一个不同的端口，
    // 控制端扫端口扫中其中一个时会从那里连过来，在这个 socket 上直接接受（只认控制端的证书）
    let mut aux = Vec::new();
    let mut aux_tasks = JoinSet::new();
    let (aux_tx, mut aux_arrived) = mpsc::channel(AUX_HOST_SOCKETS);
    if round >= 2
        && let Some(target) = primary_public_v4(&addrs)
        && let Ok(server) = tls::server_config(&hub.cert)
    {
        for idx in 0..AUX_HOST_SOCKETS {
            let Ok((ep, p, raw)) = bind_aux(target, Some(server.clone())) else {
                break;
            };
            let peer = answer.punch;
            aux_tasks.spawn(async move { aux_punch(&p, target, peer, idx).await });
            let (tx, accepting, expected) = (aux_tx.clone(), ep.clone(), answer.cert);
            aux_tasks.spawn(async move {
                while let Some(incoming) = accepting.accept().await {
                    let Ok(connecting) = incoming.accept() else {
                        continue;
                    };
                    if let Ok(conn) = connecting.await
                        && tls::peer_fingerprint(&conn) == Some(expected)
                        && tx.send((conn, idx)).await.is_err()
                    {
                        return;
                    }
                }
            });
            aux.push((ep, raw));
        }
        debug!(
            session_id = s.session_id,
            round,
            aux = aux.len(),
            "punching from auxiliary sockets"
        );
    }
    drop(aux_tx);
    let pick = chosen(&mut arrived, &mut aux_arrived);
    tokio::pin!(pick);
    let wait = ROUND_TIMEOUT
        .get(round as usize - 1)
        .copied()
        .unwrap_or(CONNECT_TIMEOUT);
    let result = tokio::time::timeout(wait, async {
        loop {
            tokio::select! {
                addr = shots.next(&mut listening.learned) => debug!(%addr, "punching the observed controller port"),
                c = &mut pick => return c,
            }
        }
    }).await.ok().flatten();
    let result = result.map(|(conn, first, idx)| {
        let ep = idx.map(|i| {
            let (ep, raw) = aux.swap_remove(i);
            crate::udp::enlarge_buffers(&raw);
            ep
        });
        (conn, first, ep)
    });
    result.ok_or_else(|| {
        if listening.heard() {
            PathState::HandshakeFailed
        } else {
            PathState::PunchFailed
        }
    })
}

/// 控制端连过来的直连里它用的那一条，和它在上面开的第一条流。
///
/// 它往本端的每个地址都发起连接，好几个地址通到这里时（同一台电脑的不同地址、局域网的 IPv4 和 IPv6……）会连上好几条。
/// 它用它那边先连上的那条，马上在上面开控制通道，其余的关掉；这边要是也拿先连上的那条，两边的"先"不一定是同一条：
/// 这边用着它已经关掉的那条，它用着这边不要的那条，直连通了却用不上。所以这边等的是第一条开了流的连接。
/// 其余的连接随之丢掉（关掉）。`arrived` 没有连接要来了时返回 `None`
async fn chosen(
    arrived: &mut mpsc::Receiver<Connection>,
    aux_arrived: &mut mpsc::Receiver<(Connection, usize)>,
) -> Option<(Connection, RecvStream, Option<usize>)> {
    let mut opened = JoinSet::new();
    loop {
        tokio::select! {
            Some(conn) = arrived.recv() => {
                opened.spawn(async move {
                    let first = conn.accept_uni().await;
                    (conn, first, None)
                });
            }
            Some((conn, idx)) = aux_arrived.recv() => {
                opened.spawn(async move {
                    let first = conn.accept_uni().await;
                    (conn, first, Some(idx))
                });
            }
            // 只匹配 `Some(_)`：没被选中、被关掉的连接不能让这个分支在这一轮 select 里停用（见 lanes 的 Router::run）
            Some(r) = opened.join_next() => {
                if let Ok((conn, Ok(first), idx)) = r {
                    return Some((conn, first, idx));
                }
            }
            else => return None,
        }
    }
}

/// 直连通着的时候：两条路上探测，按 [`Selector`] 换路，直到直连断了。`first`：控制端在它上面开的第一条流。
/// 本端的通道开不了（直连没用上）时返回 false
async fn serve(s: &mut Session, round: u32, conn: Connection, first: RecvStream) -> bool {
    let mut tasks = JoinSet::new();
    tasks.spawn(accept_direct(
        conn.clone(),
        s.session_id,
        s.feed.clone(),
        Some(first),
    ));
    match open_lane(&conn, s.session_id, SessionLane::Control).await {
        Ok(send) => {
            // 大块通道开不了不影响直连：大块消息只走中转
            let bulk = open_lane(&conn, s.session_id, SessionLane::Bulk).await.ok();
            tasks.spawn(s.paths.attach(conn.clone(), send, bulk));
        }
        Err(e) => {
            warn!(
                session_id = s.session_id,
                "can't open the direct lanes: {e:#}"
            );
            conn.close(0u32.into(), b"lanes");
            return false;
        }
    }
    // 直连已接上，但还没有量过往返时延，媒体仍走中转。
    select_media(s, Via::Relay);
    let mut sel = Selector::new(s.policy);
    let connected = Instant::now();
    let mut last_report: Option<(PathReport, Instant)> = None;
    // 往这条直连上写画面失败了（之前报告的都是别的直连的）
    let mut broken = s.paths.broken();
    let mut rtt = conn.rtt();
    let mut tick = tokio::time::interval(PROBE_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let switch = tokio::select! {
            _ = tick.tick() => {
                // 两条路上各发一个探测，控制端从同一条路弹回来
                let probe = HostDatagram::Probe { t: now_us() };
                s.datagrams.send_on(Via::Relay, &probe);
                s.datagrams.send_on(Via::Direct, &probe);
                let now = Instant::now();
                // quinn 只在新发的包得到确认时更新 RTT。收到的包数不能用：只断了去的方向时它照样在涨
                let latest = conn.rtt();
                if latest != rtt {
                    rtt = latest;
                    sel.acked(now);
                }
                sel.decide(now)
            }
            e = s.echoes.recv() => {
                let Some((via, t)) = e else { break };
                let rtt = now_us().saturating_sub(t) as f64 / 1000.0;
                sel.sample(via, rtt, Instant::now());
                continue;
            }
            r = broken.changed() => {
                if r.is_err() {
                    break;
                }
                Some(sel.broken(Instant::now()))
            }
            e = conn.closed() => {
                info!(session_id = s.session_id, "direct path closed: {e}");
                break;
            }
        };
        if let Some(sw) = switch {
            info!(
                session_id = s.session_id,
                to = ?sw.to,
                lost = sw.lost,
                relay_ms = ?sel.rtt(Via::Relay),
                direct_ms = ?sel.rtt(Via::Direct),
                "video and audio switch paths"
            );
            apply(s, sw);
        }
        let now = Instant::now();
        let mut report = sel.report(round, now);
        if report.state == PathState::Measuring
            && now.duration_since(connected) >= Duration::from_secs(3)
        {
            report.state = PathState::Standby;
        }
        if last_report.is_none_or(|(old, sent)| {
            old.state != report.state
                || (old != report && now.duration_since(sent) >= Duration::from_secs(2))
        }) {
            if last_report.is_none_or(|(old, _)| old.state != report.state) {
                info!(session_id = s.session_id, ?report, "direct path status");
            }
            let _ = s.out.send(&HostMsg::PathReport(report));
            last_report = Some((report, now));
        }
    }
    if sel.media() == Via::Direct {
        apply(
            s,
            Switch {
                to: Via::Relay,
                lost: true,
            },
        );
    }
    s.paths.detach();
    conn.close(0u32.into(), b"closed");
    true
}

/// 控制通道可靠有序，且中转上始终有一份。即使直连刚断、画面不动，控制端也能跟上选路。
fn select_media(s: &Session, via: Via) {
    let direct = s.paths.set_media(via);
    let _ = s.out.send(&HostMsg::MediaPath { direct });
}

/// 换路：画面、声音的写任务下一帧走新的路，告诉平台的码率控制（新的路时延不一样；断了的话在途的帧不会确认了），
/// 断了的话要一个关键帧（接收端不再等断在直连上的帧）
fn apply(s: &Session, sw: Switch) {
    select_media(s, sw.to);
    if let Some(acks) = s.acks.get() {
        acks.path_changed(sw.lost);
    }
    if sw.lost
        && let Some(tx) = s.keyframe.upgrade()
    {
        let _ = tx.try_send(Request::Keyframe(None));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::quic_pair;

    /// 控制端从两个地址都连上了：先到这边的那条它没选（还没来得及关），它在后到的那条上开了控制通道。
    /// 这边要用后那条，而不是先连上的那条（那样两边用的不是同一条，直连通了却用不上）
    #[tokio::test]
    async fn the_host_uses_the_connection_the_controller_chose() {
        let (_ignored, first) = quic_pair().await;
        let (picked, second) = quic_pair().await;
        let want = second.stable_id();
        let (tx, mut arrived) = mpsc::channel(1);
        tokio::spawn(async move {
            tx.send(first).await.unwrap();
            tx.send(second).await.unwrap();
        });
        let (_, mut no_aux) = mpsc::channel(1);
        let controller = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let mut lane = picked.open_uni().await.unwrap();
            lane.write_all(b"lane").await.unwrap();
            lane
        };
        let (got, _lane) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(5), chosen(&mut arrived, &mut no_aux)),
            controller
        );
        let (conn, mut stream, _) = got.unwrap().unwrap();
        assert_eq!(conn.stable_id(), want);
        let mut b = [0u8; 4];
        stream.read_exact(&mut b).await.unwrap();
        assert_eq!(&b, b"lane");
    }

    /// 一条连接也没来、也不会再来了：不等
    #[tokio::test]
    async fn no_connection_no_choice() {
        let (tx, mut arrived) = mpsc::channel::<Connection>(1);
        drop(tx);
        let (_, mut no_aux) = mpsc::channel(1);
        assert!(chosen(&mut arrived, &mut no_aux).await.is_none());
    }
}
