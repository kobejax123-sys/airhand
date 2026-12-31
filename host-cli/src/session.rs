//! 认证和单个会话：只接受终端会话，别的会话连上就结束。

// 伪终端直接用桌面版的实现（它只依赖 libc 和 airhand-link）
#[path = "../../client/src-tauri/src/host/terminal/unix.rs"]
mod unix;

use std::net::IpAddr;
use std::sync::{Arc, OnceLock};

use airhand_link::host::{
    Acks, Admitted, Gate, Incoming, Outbox, Pairing, Platform, Pty, Request, Shells, SpawnError,
    Start, TermHost, serve,
};
use airhand_link::secure::{Identity, PairingAttempt};
use airhand_proto::handshake::{PublicKey, SessionMode};
use airhand_proto::session::{self, ByeReason, DeviceActionStatus, HostHello, HostMsg};
use airhand_proto::terminal::TermSize;
use anyhow::Result;
use tracing::info;

use crate::store::Store;

/// unix.rs 里的 `super::TERM`
const TERM: &str = "xterm-256color";

pub const OS: &str = "Linux";

pub fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub struct TerminalHost(pub Arc<Store>);

pub struct HostGate {
    identity: Identity,
    pairing: Pairing,
}

impl HostGate {
    pub fn new(identity: Identity, pairing: Pairing) -> Self {
        Self { identity, pairing }
    }
}

impl Gate for HostGate {
    fn identity(&self) -> Identity {
        self.identity.clone()
    }

    fn begin_pairing(&self) -> Option<Box<dyn PairingAttempt + '_>> {
        self.pairing.begin()
    }

    fn is_known(&self, key: &PublicKey) -> bool {
        self.pairing.is_known(key)
    }

    fn terminal(&self) -> bool {
        true
    }
}

struct LoginShell;

impl Shells for LoginShell {
    fn spawn(&self, size: TermSize) -> Result<Pty, SpawnError> {
        unix::spawn(size, None)
    }
}

/// 整个进程一份：会话断开后终端留在这里等接回
fn terminals() -> Arc<TermHost> {
    static HOST: OnceLock<Arc<TermHost>> = OnceLock::new();
    HOST.get_or_init(|| TermHost::new(Arc::new(LoginShell)))
        .clone()
}

struct NoVideo;

impl Acks for NoVideo {
    fn ack(&self, _stream: u8, _seq: u32, _arrived: u64) {}
}

struct Session {
    out: Outbox,
    terminal: bool,
    peer: (String, IpAddr, String),
}

impl Platform for Session {
    type Event = ();

    fn acks(&self) -> Arc<dyn Acks> {
        Arc::new(NoVideo)
    }

    fn confirmed(&mut self) {
        let (name, ip, safety) = &self.peer;
        info!(%name, %ip, %safety, "controller connected");
    }

    async fn start(&mut self, _start: Start) -> Result<()> {
        if self.terminal {
            self.out.send(&HostMsg::Hello(HostHello {
                hostname: hostname(),
                os: OS.into(),
                version: env!("CARGO_PKG_VERSION").into(),
                displays: Vec::new(),
                current_display: 0,
                codecs: Vec::new(),
                platform: session::Platform::Linux,
                touch: false,
                actions: Vec::new(),
                shown: Vec::new(),
                streams: 0,
            }))?;
        }
        Ok(())
    }

    async fn request(&mut self, req: Request) -> Result<()> {
        // 没有图形剪贴板：贴图直接回"好了"，控制端不用干等
        if let Request::ClipboardFiles(offer) = req {
            offer.ready();
        }
        Ok(())
    }

    async fn next_event(&mut self) {
        if self.terminal {
            std::future::pending::<()>().await;
        }
    }

    /// 只有非终端会话会走到这里
    async fn event(&mut self, _event: ()) -> Result<Option<ByeReason>> {
        info!("this computer only offers a remote terminal, ending the session");
        Ok(Some(ByeReason::Kicked))
    }

    fn terminals(&self) -> Option<Arc<TermHost>> {
        self.terminal.then(terminals)
    }

    async fn stop(self) {}
}

pub async fn run(inc: Incoming, gate: Arc<HostGate>) -> Result<()> {
    let ip = inc.peer.ip;
    serve(
        inc,
        &*gate,
        1,
        1,
        |_, _| async { DeviceActionStatus::Unavailable },
        |admitted: &Admitted, senders| Session {
            out: senders.out,
            terminal: admitted.mode == SessionMode::Terminal,
            peer: (admitted.name.clone(), ip, admitted.safety.clone()),
        },
    )
    .await
}
