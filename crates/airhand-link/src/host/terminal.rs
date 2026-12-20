//! 远程终端会话（握手里带 `terminal` 的会话，见 `airhand_proto::session::TermIn` / `TermOut`）：
//! 不采集画面和声音，等控制端确认之后向平台要一个 shell（[`TerminalHost::open`]），把输入输出转过去。
//!
//! * 不登记 [`super::ActiveSessions`]：它防的是同一控制端的新旧会话争抢编码器，终端会话不用编码器，
//!   登记反而会顶掉同一控制端正在看的桌面会话；
//! * 终端消息全走控制通道：输出、退出、`Bye` 按发出的顺序到达。控制通道排满时（[`SendError::Full`]）
//!   每 [`FULL_RETRY`] 重试一次，期间不再取输出，背压一路传到平台的读线程和 shell。

use std::time::Duration;

use airhand_proto::session::{ByeReason, HostMsg, TermOut, TermSize};
use anyhow::{Result, bail};
use bytes::Bytes;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;
use tracing::{info, warn};

use super::queue::{Outbox, SendError};
use super::session::{CONFIRM_TIMEOUT, PEER_TIMEOUT, Request};
use super::streams::{Admitted, ControllerReceiver, Writer};

/// [`Pty::output`] 的容量（块）：平台的读线程塞满时阻塞，shell 随之停下等待
pub const OUTPUT_QUEUE: usize = 64;
/// [`Pty::input`] 的容量（块）
pub const INPUT_QUEUE: usize = 256;
/// shell 退出后最多等这么久，让剩下的输出发完（[`Pty::output`] 关闭）再发 `Exited`
pub const EXIT_DRAIN: Duration = Duration::from_secs(2);
/// 控制通道排满时隔这么久重试一次
pub const FULL_RETRY: Duration = Duration::from_millis(5);
/// 多久检查一次控制端是否失联、本机是否关掉了开关
const WATCHDOG: Duration = Duration::from_secs(1);

/// shell 启动后告诉控制端的本机信息
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostIdentity {
    pub hostname: String,
    pub os: String,
    pub version: String,
}

/// 开不了 shell 的原因
#[derive(Debug)]
pub enum TerminalError {
    /// 这个平台（或系统版本）不支持
    Unsupported,
    /// 没有用户登录
    NoUserSession,
    /// 启动失败，详情只写本机日志
    Failed(anyhow::Error),
}

impl TerminalError {
    pub fn bye(&self) -> ByeReason {
        match self {
            TerminalError::Unsupported => ByeReason::TerminalUnsupported,
            TerminalError::NoUserSession => ByeReason::NoUserSession,
            TerminalError::Failed(_) => ByeReason::TerminalFailed,
        }
    }
}

/// 平台提供 shell。每个会话一个，传给 [`super::serve`]
pub trait TerminalHost: Send + Sync {
    /// 本机是否允许远程终端（托盘开关）。会话期间也定时查：关掉后已开着的终端随之断开
    fn allowed(&self) -> bool;
    /// shell 启动后告诉控制端的本机信息
    fn identity(&self) -> HostIdentity;
    /// 控制端确认握手之后调用：启动 shell（平台需要时登记到托盘）
    fn open(&self, admitted: &Admitted, size: TermSize) -> Result<Pty, TerminalError>;
}

/// 一个运行中的 shell。全部用通道交互，会话任务不直接碰平台句柄；丢掉它就结束 shell 及其子进程
pub struct Pty {
    /// 输出（有界，[`OUTPUT_QUEUE`] 块，每块不超过 `MAX_TERMINAL_CHUNK`）。shell 退出后平台读完剩下的再关闭它
    pub output: mpsc::Receiver<Bytes>,
    /// 输入（有界，[`INPUT_QUEUE`] 块）：平台的写线程取出后写进 shell
    pub input: mpsc::Sender<Bytes>,
    /// shell 退出时收到退出码
    pub exited: oneshot::Receiver<u32>,
    /// 改大小；它的 `Drop` 结束 shell 及其子进程
    pub control: Box<dyn PtyControl>,
}

pub trait PtyControl: Send {
    fn resize(&self, size: TermSize) -> anyhow::Result<()>;
}

/// 不支持远程终端的平台：`allowed()` 为 true（让控制端看到"不支持"而不是"未开启"），`open()` 总是 `Unsupported`
pub struct NoTerminal;

impl TerminalHost for NoTerminal {
    fn allowed(&self) -> bool {
        true
    }
    fn identity(&self) -> HostIdentity {
        HostIdentity::default()
    }
    fn open(&self, _: &Admitted, _: TermSize) -> Result<Pty, TerminalError> {
        Err(TerminalError::Unsupported)
    }
}

/// 往控制通道里发终端会话的消息：排满时重试，等的时候也留意本机断开和写任务出错
struct Link<'a> {
    out: &'a Outbox,
    kick: &'a mut watch::Receiver<ByeReason>,
    /// 被控端服务还在（踢人的发送端还在）
    kickable: bool,
    writer: &'a mut Writer,
}

impl Link<'_> {
    /// 发出去了是 `None`；排满等待的时候本机断开了是 `Some(原因)`（这条没发）
    async fn send(&mut self, msg: &HostMsg) -> Result<Option<ByeReason>> {
        loop {
            match self.out.send(msg) {
                Ok(()) => return Ok(None),
                Err(SendError::Full) => {}
                Err(e) => return Err(e.into()),
            }
            tokio::select! {
                () = tokio::time::sleep(FULL_RETRY) => {}
                changed = self.kick.changed(), if self.kickable => {
                    if changed.is_err() {
                        self.kickable = false;
                        continue;
                    }
                    return Ok(Some(*self.kick.borrow_and_update()));
                }
                e = self.writer.failed() => return Err(e),
            }
        }
    }

    /// 发 `Bye` 结束会话（排满时同样重试）
    async fn bye(&mut self, reason: ByeReason) -> Result<()> {
        self.kickable = false;
        self.send(&HostMsg::Bye(reason)).await.map(|_| ())
    }

    /// 发一条消息；等的时候本机断开了就改发 `Bye`。返回 true 表示会话该结束了
    async fn send_or_bye(&mut self, msg: &HostMsg) -> Result<bool> {
        match self.send(msg).await? {
            None => Ok(false),
            Some(reason) => {
                info!(?reason, "the local user disconnected the terminal");
                self.bye(reason).await?;
                Ok(true)
            }
        }
    }
}

/// 终端会话的主循环（见模块说明）。正常结束（shell 退出、控制端断开、发了 Bye）时为 `Ok`。
/// `started`：shell 启动了（发了 `Opened`）之后调用：这时才开始建直连
#[allow(clippy::too_many_arguments)]
pub(crate) async fn drive_terminal(
    session_id: u64,
    admitted: &Admitted,
    size: TermSize,
    host: &dyn TerminalHost,
    out: &Outbox,
    incoming: &mut ControllerReceiver,
    kick: &mut watch::Receiver<ByeReason>,
    writer: &mut Writer,
    started: &(dyn Fn() + Sync),
) -> Result<()> {
    let mut link = Link {
        out,
        kick,
        kickable: true,
        writer,
    };
    // 本机用户可能在端到端握手期间已经点了断开
    if link.kick.has_changed().unwrap_or(false) {
        let reason = *link.kick.borrow_and_update();
        return link.bye(reason).await;
    }
    // 确认之后才启动 shell：重放的握手消息开不出进程
    let confirm = incoming.confirmation();
    let confirm_by = Instant::now() + CONFIRM_TIMEOUT;
    tokio::pin!(confirm);
    loop {
        tokio::select! {
            c = &mut confirm => {
                if c.is_err() {
                    return Ok(());
                }
                info!(session_id, "the controller confirmed the terminal handshake");
                break;
            }
            () = tokio::time::sleep_until(confirm_by) => {
                bail!("the controller didn't confirm the handshake");
            }
            changed = link.kick.changed(), if link.kickable => {
                if changed.is_err() {
                    link.kickable = false;
                    continue;
                }
                let reason = *link.kick.borrow_and_update();
                info!(session_id, ?reason, "the local user disconnected the controller");
                return link.bye(reason).await;
            }
            e = link.writer.failed() => return Err(e),
        }
    }
    if !host.allowed() {
        info!(session_id, "remote terminal is turned off, refusing");
        return link.bye(ByeReason::TerminalDisabled).await;
    }
    let mut pty = match host.open(admitted, size) {
        Ok(pty) => pty,
        Err(e) => {
            match &e {
                TerminalError::Failed(err) => {
                    warn!(session_id, "couldn't start the terminal: {err:#}")
                }
                other => info!(session_id, reason = ?other, "couldn't start the terminal"),
            }
            return link.bye(e.bye()).await;
        }
    };
    let id = host.identity();
    let opened = HostMsg::Terminal(TermOut::Opened {
        hostname: id.hostname,
        os: id.os,
        version: id.version,
    });
    if link.send_or_bye(&opened).await? {
        return Ok(());
    }
    info!(
        session_id,
        cols = size.cols,
        rows = size.rows,
        "terminal started"
    );
    started();

    let mut watchdog = tokio::time::interval(WATCHDOG);
    watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut output_open = true;
    let code = loop {
        tokio::select! {
            req = incoming.recv() => match req {
                None => return Ok(()),
                Some(Request::TerminalInput(b)) => {
                    // 写线程不在了（shell 刚退出）：丢掉，接下来会收到退出码
                    let _ = pty.input.send(b).await;
                }
                Some(Request::TerminalResize(s)) => {
                    if let Err(e) = pty.control.resize(s) {
                        warn!(session_id, "couldn't resize the terminal: {e:#}");
                    }
                }
                Some(_) => {}
            },
            chunk = pty.output.recv(), if output_open => match chunk {
                Some(b) => {
                    if link.send_or_bye(&HostMsg::Terminal(TermOut::Output(b.to_vec()))).await? {
                        return Ok(());
                    }
                }
                None => output_open = false,
            },
            code = &mut pty.exited => match code {
                Ok(code) => break code,
                Err(_) => bail!("the terminal ended without an exit code"),
            },
            changed = link.kick.changed(), if link.kickable => {
                if changed.is_err() {
                    link.kickable = false;
                    continue;
                }
                let reason = *link.kick.borrow_and_update();
                info!(session_id, ?reason, "the local user disconnected the controller");
                return link.bye(reason).await;
            }
            e = link.writer.failed() => return Err(e),
            _ = watchdog.tick() => {
                if incoming.silent_for() > PEER_TIMEOUT {
                    bail!("the controller stopped responding");
                }
                if !host.allowed() {
                    info!(session_id, "remote terminal was turned off, disconnecting");
                    return link.bye(ByeReason::TerminalDisabled).await;
                }
            }
        }
    };
    // shell 退出了：把剩下的输出发完（平台关闭输出队列），最多等 EXIT_DRAIN
    let drain_by = Instant::now() + EXIT_DRAIN;
    while output_open {
        tokio::select! {
            chunk = pty.output.recv() => match chunk {
                Some(b) => {
                    if link.send_or_bye(&HostMsg::Terminal(TermOut::Output(b.to_vec()))).await? {
                        return Ok(());
                    }
                }
                None => output_open = false,
            },
            () = tokio::time::sleep_until(drain_by) => {
                warn!(session_id, "the terminal's output didn't close after it exited");
                break;
            }
        }
    }
    info!(session_id, code, "terminal exited");
    link.send_or_bye(&HostMsg::Terminal(TermOut::Exited { code }))
        .await?;
    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::host::queue::{self, LaneReceiver};
    use crate::host::streams::{Express, request};
    use crate::secure::Admission;
    use crate::tasks::OwnedTask;
    use airhand_proto::framing;
    use airhand_proto::session::{ControllerMsg, QualitySettings, TermIn};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    struct FakeHost {
        allowed: AtomicBool,
        result: Mutex<Option<Result<Pty, TerminalError>>>,
        opens: AtomicUsize,
    }

    impl TerminalHost for FakeHost {
        fn allowed(&self) -> bool {
            self.allowed.load(Ordering::SeqCst)
        }
        fn identity(&self) -> HostIdentity {
            HostIdentity {
                hostname: "PC".into(),
                os: "Windows 11".into(),
                version: "0.4.6".into(),
            }
        }
        fn open(&self, _: &Admitted, _: TermSize) -> Result<Pty, TerminalError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            self.result
                .lock()
                .unwrap()
                .take()
                .unwrap_or(Err(TerminalError::Unsupported))
        }
    }

    struct Resizes(Arc<Mutex<Vec<TermSize>>>);

    impl PtyControl for Resizes {
        fn resize(&self, size: TermSize) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(size);
            Ok(())
        }
    }

    /// 测试拿着的 shell 那一端
    struct Shell {
        output: mpsc::Sender<Bytes>,
        input: mpsc::Receiver<Bytes>,
        exited: Option<oneshot::Sender<u32>>,
        resized: Arc<Mutex<Vec<TermSize>>>,
    }

    fn fake_pty() -> (Pty, Shell) {
        let (output_tx, output) = mpsc::channel(OUTPUT_QUEUE);
        let (input, input_rx) = mpsc::channel(INPUT_QUEUE);
        let (exited_tx, exited) = oneshot::channel();
        let resized = Arc::new(Mutex::new(Vec::new()));
        (
            Pty {
                output,
                input,
                exited,
                control: Box::new(Resizes(resized.clone())),
            },
            Shell {
                output: output_tx,
                input: input_rx,
                exited: Some(exited_tx),
                resized,
            },
        )
    }

    fn host(allowed: bool, result: Option<Result<Pty, TerminalError>>) -> Arc<FakeHost> {
        Arc::new(FakeHost {
            allowed: AtomicBool::new(allowed),
            result: Mutex::new(result),
            opens: AtomicUsize::new(0),
        })
    }

    pub(in crate::host) fn admitted() -> Admitted {
        Admitted {
            key: [1; 32],
            name: "ctl".into(),
            os: "test".into(),
            safety: "000-000".into(),
            admission: Admission::Known,
            settings: QualitySettings::default(),
            audio: false,
            view: Vec::new(),
            privacy: false,
            terminal: Some(TermSize { cols: 80, rows: 24 }),
        }
    }

    struct Harness {
        to_host: mpsc::Sender<Request>,
        express: Express,
        confirm: Option<oneshot::Sender<()>>,
        kick: watch::Sender<ByeReason>,
        control: LaneReceiver,
        task: tokio::task::JoinHandle<Result<()>>,
    }

    fn spawn(host: Arc<FakeHost>) -> Harness {
        let (to_host, control_in) = mpsc::channel(16);
        let (kick, mut kick_rx) = watch::channel(ByeReason::Kicked);
        let (confirm_tx, confirm_rx) = oneshot::channel();
        let (out, control, bulk) = queue::channel();
        let express = Express::new(|_| {});
        let mut incoming =
            ControllerReceiver::new(control_in, mpsc::channel(1).1, confirm_rx, express.clone());
        let task = tokio::spawn(async move {
            let _bulk = bulk;
            let mut writer = Writer(OwnedTask(tokio::spawn(std::future::pending())));
            let adm = admitted();
            drive_terminal(
                7,
                &adm,
                adm.terminal.unwrap(),
                &*host,
                &out,
                &mut incoming,
                &mut kick_rx,
                &mut writer,
                &|| {},
            )
            .await
        });
        Harness {
            to_host,
            express,
            confirm: Some(confirm_tx),
            kick,
            control,
            task,
        }
    }

    impl Harness {
        fn confirm(&mut self) {
            let _ = self.confirm.take().unwrap().send(());
        }

        async fn send(&self, m: ControllerMsg) {
            self.express.heard();
            if let Some(r) = request(m) {
                self.to_host.send(r).await.unwrap();
            }
        }

        async fn settle(&self) {
            for _ in 0..20 {
                tokio::task::yield_now().await;
            }
        }

        async fn received(&mut self) -> Vec<HostMsg> {
            self.settle().await;
            std::iter::from_fn(|| self.control.try_recv())
                .map(|b| framing::decode_known(&b[framing::PREFIX..]).unwrap())
                .collect()
        }
    }

    fn opened(m: &HostMsg) -> bool {
        matches!(m, HostMsg::Terminal(TermOut::Opened { hostname, .. }) if hostname == "PC")
    }

    fn output(m: &HostMsg) -> Option<&[u8]> {
        match m {
            HostMsg::Terminal(TermOut::Output(b)) => Some(b),
            _ => None,
        }
    }

    #[tokio::test]
    async fn disabled_terminal_says_so() {
        let host = host(false, None);
        let mut h = spawn(host.clone());
        h.confirm();
        assert!(matches!(
            h.received().await[..],
            [HostMsg::Bye(ByeReason::TerminalDisabled)]
        ));
        assert_eq!(host.opens.load(Ordering::SeqCst), 0);
        assert!(h.task.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn shell_is_not_opened_before_confirmation() {
        let (pty, _shell) = fake_pty();
        let host = host(true, Some(Ok(pty)));
        let mut h = spawn(host.clone());
        h.settle().await;
        assert_eq!(host.opens.load(Ordering::SeqCst), 0);
        assert!(h.received().await.is_empty());
        h.confirm();
        let got = h.received().await;
        assert_eq!(host.opens.load(Ordering::SeqCst), 1);
        assert!(opened(&got[0]), "{got:?}");
    }

    #[tokio::test]
    async fn open_errors_map_to_bye_reasons() {
        let cases = [
            (TerminalError::Unsupported, ByeReason::TerminalUnsupported),
            (TerminalError::NoUserSession, ByeReason::NoUserSession),
            (
                TerminalError::Failed(anyhow::anyhow!("x")),
                ByeReason::TerminalFailed,
            ),
        ];
        for (error, reason) in cases {
            let mut h = spawn(host(true, Some(Err(error))));
            h.confirm();
            let got = h.received().await;
            assert!(
                matches!(got[..], [HostMsg::Bye(r)] if r == reason),
                "{got:?}"
            );
            assert!(h.task.await.unwrap().is_ok());
        }
    }

    #[tokio::test]
    async fn input_resize_and_output_are_forwarded() {
        let (pty, mut shell) = fake_pty();
        let mut h = spawn(host(true, Some(Ok(pty))));
        h.confirm();
        h.settle().await;
        h.send(ControllerMsg::Terminal(TermIn::Input(b"dir\r".to_vec())))
            .await;
        assert_eq!(&shell.input.recv().await.unwrap()[..], b"dir\r");
        h.send(ControllerMsg::Terminal(TermIn::Resize(TermSize {
            cols: 5000,
            rows: 0,
        })))
        .await;
        h.settle().await;
        assert_eq!(
            *shell.resized.lock().unwrap(),
            [TermSize {
                cols: 1000,
                rows: 1
            }]
        );
        shell.output.send(Bytes::from_static(b"ok")).await.unwrap();
        let got = h.received().await;
        assert!(opened(&got[0]));
        assert_eq!(output(&got[1]), Some(&b"ok"[..]));
    }

    #[tokio::test]
    async fn exit_waits_for_remaining_output() {
        let (pty, mut shell) = fake_pty();
        let mut h = spawn(host(true, Some(Ok(pty))));
        h.confirm();
        h.settle().await;
        shell.exited.take().unwrap().send(0).unwrap();
        h.settle().await;
        shell
            .output
            .send(Bytes::from_static(b"tail"))
            .await
            .unwrap();
        drop(shell.output);
        assert!(h.task.await.unwrap().is_ok());
        let got: Vec<HostMsg> = std::iter::from_fn(|| h.control.try_recv())
            .map(|b| framing::decode_known(&b[framing::PREFIX..]).unwrap())
            .collect();
        assert!(opened(&got[0]));
        assert_eq!(output(&got[1]), Some(&b"tail"[..]));
        assert!(matches!(
            got[2..],
            [HostMsg::Terminal(TermOut::Exited { code: 0 })]
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn exit_gives_up_waiting_after_two_seconds() {
        let (pty, mut shell) = fake_pty();
        let mut h = spawn(host(true, Some(Ok(pty))));
        h.confirm();
        h.settle().await;
        let started = tokio::time::Instant::now();
        shell.exited.take().unwrap().send(3).unwrap();
        assert!(h.task.await.unwrap().is_ok());
        assert!(started.elapsed() >= EXIT_DRAIN);
        let got: Vec<HostMsg> = std::iter::from_fn(|| h.control.try_recv())
            .map(|b| framing::decode_known(&b[framing::PREFIX..]).unwrap())
            .collect();
        assert!(matches!(
            got.last(),
            Some(HostMsg::Terminal(TermOut::Exited { code: 3 }))
        ));
        drop(shell.output);
    }

    #[tokio::test]
    async fn a_local_disconnect_says_bye_and_closes_the_shell() {
        let (pty, mut shell) = fake_pty();
        let mut h = spawn(host(true, Some(Ok(pty))));
        h.confirm();
        h.settle().await;
        h.kick.send_replace(ByeReason::CodeChanged);
        assert!(h.task.await.unwrap().is_ok());
        let got: Vec<HostMsg> = std::iter::from_fn(|| h.control.try_recv())
            .map(|b| framing::decode_known(&b[framing::PREFIX..]).unwrap())
            .collect();
        assert!(matches!(
            got.last(),
            Some(HostMsg::Bye(ByeReason::CodeChanged))
        ));
        // Pty 丢掉了：输入的发送端不在了
        assert!(shell.input.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn turning_the_switch_off_ends_an_open_terminal() {
        let (pty, mut shell) = fake_pty();
        let host = host(true, Some(Ok(pty)));
        let mut h = spawn(host.clone());
        h.confirm();
        h.settle().await;
        host.allowed.store(false, Ordering::SeqCst);
        let started = tokio::time::Instant::now();
        // 控制端一直有回应：只有开关能结束它
        let alive = h.express.clone();
        let _beat = OwnedTask(tokio::spawn(async move {
            loop {
                alive.heard();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }));
        let ended = tokio::time::timeout(WATCHDOG * 3, &mut h.task).await;
        assert!(ended.expect("still running after the switch was turned off").unwrap().is_ok());
        assert!(started.elapsed() <= WATCHDOG * 2);
        let got: Vec<HostMsg> = std::iter::from_fn(|| h.control.try_recv())
            .map(|b| framing::decode_known(&b[framing::PREFIX..]).unwrap())
            .collect();
        assert!(matches!(
            got.last(),
            Some(HostMsg::Bye(ByeReason::TerminalDisabled))
        ));
        assert!(shell.input.recv().await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn full_control_lane_pauses_output_without_ending() {
        let (pty, shell) = fake_pty();
        let mut h = spawn(host(true, Some(Ok(pty))));
        h.confirm();
        h.settle().await;
        for i in 0..40u8 {
            shell.output.send(Bytes::from(vec![i])).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!h.task.is_finished());
        let mut chunks = Vec::new();
        while chunks.len() < 40 {
            while let Some(b) = h.control.try_recv() {
                let m: HostMsg = framing::decode_known(&b[framing::PREFIX..]).unwrap();
                if let Some(o) = output(&m) {
                    chunks.push(o.to_vec());
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(chunks, (0..40u8).map(|i| vec![i]).collect::<Vec<_>>());
        assert!(!h.task.is_finished());
    }
}
