//! 无图形界面的 Linux 被控端：只提供远程终端。连接、加密、配对、终端保留和接回都在 `airhand-link`。

mod session;
mod store;
mod tui;

use std::io::IsTerminal;
use std::sync::Arc;

use airhand_link::ServerState;
use airhand_link::host::{HostEvents, Pairing};
use airhand_link::net::{LinkConfig, Trust, parse_fingerprint};
use airhand_link::secure::Identity;
use airhand_proto::signal::Reclaim;
use anyhow::{Context, Result, bail};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tracing::{info, warn};

use crate::session::{HostGate, TerminalHost};
use crate::store::{Config, SavedPairing, Store};

const USAGE: &str = "用法:
  airhand-host                                               打开管理界面
  airhand-host run [--server host:port --fingerprint 指纹]   启动被控端（地址和指纹只需给一次）
  airhand-host show                                          查看控制码和配对码
  airhand-host new-pairing                                   换配对码并解除锁定（先停掉 run）";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let dir = store::dir()?;
    match args.first().map(String::as_str) {
        None if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() => tui::run(&dir),
        Some("run") => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "info".into()),
                )
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal())
                .init();
            let _lock = store::lock(&dir)?;
            let config = configure(&dir, &args[1..])?;
            tokio::runtime::Runtime::new()?.block_on(run(Store::open(&dir)?, config))
        }
        Some("show") if args.len() == 1 => {
            show(Store::open(&dir)?.as_ref());
            Ok(())
        }
        Some("new-pairing") if args.len() == 1 => {
            let _lock = store::lock(&dir)?;
            let store = Store::open(&dir)?;
            Pairing::new(store.pairing(), SavedPairing(store.clone())).new_code();
            show(&store);
            Ok(())
        }
        _ => bail!("{USAGE}"),
    }
}

/// 命令行给了地址和指纹就保存下来，没给就用保存过的
fn configure(dir: &std::path::Path, args: &[String]) -> Result<Config> {
    let (mut server, mut fingerprint) = (None, None);
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it.next().with_context(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--server" => server = Some(value.trim().to_string()),
            "--fingerprint" => fingerprint = Some(value.trim().to_string()),
            _ => bail!("{USAGE}"),
        }
    }
    let saved = Config::load(dir)?;
    let changed = server.is_some() || fingerprint.is_some();
    let config = Config {
        server: server
            .or_else(|| saved.as_ref().map(|c| c.server.clone()))
            .context("no relay server configured: pass --server host:port")?,
        fingerprint: fingerprint
            .or_else(|| saved.map(|c| c.fingerprint))
            .context("no certificate fingerprint configured: pass --fingerprint")?,
    };
    parse_fingerprint(&config.fingerprint)?.context("the certificate fingerprint is empty")?;
    if changed {
        config.save(dir)?;
    }
    Ok(config)
}

async fn run(store: Arc<Store>, config: Config) -> Result<()> {
    let pin = parse_fingerprint(&config.fingerprint)?.context("the fingerprint is empty")?;
    let link = Arc::new(LinkConfig {
        server: config.server,
        trust: Trust::Pinned(pin),
        name: session::hostname(),
        os: session::OS.into(),
    });
    let identity = match store.identity() {
        Some(key) => Identity::from_private(key),
        None => {
            let id = Identity::generate();
            store.set_identity(id.private())?;
            id
        }
    };
    let gate = Arc::new(HostGate::new(
        identity,
        Pairing::new(store.pairing(), SavedPairing(store.clone())),
    ));
    let events = Arc::new(TerminalHost(store.clone()));
    // 本机没有踢人的命令；发送端要活着
    let (_cmds, cmds) = mpsc::unbounded_channel();
    let host = airhand_link::host::run(
        link,
        true,
        store.reclaim(),
        events,
        move |inc| {
            let gate = gate.clone();
            async move {
                if let Err(e) = session::run(inc, gate).await {
                    warn!("session failed: {e:#}");
                }
            }
        },
        cmds,
    );
    info!("run `airhand-host show` to see the control code and pairing code");
    let mut term = signal(SignalKind::terminate())?;
    let mut int = signal(SignalKind::interrupt())?;
    tokio::select! {
        () = host => {}
        _ = term.recv() => {}
        _ = int.recv() => {}
    }
    info!("stopping");
    Ok(())
}

fn show(store: &Store) {
    match store.reclaim() {
        Some(r) => println!("控制码: {:06}", r.code),
        None => println!("控制码: 还没有（run 连上服务器后生成）"),
    }
    match store.pairing() {
        Some(p) => {
            println!("配对码: {}", p.code);
            println!("已配对: {} 台", p.paired.len());
            if p.locked {
                println!("配对已锁定: 停掉 run 后执行 `airhand-host new-pairing`");
            }
        }
        None => println!("配对码: 还没有（先执行 run）"),
    }
}

impl HostEvents for TerminalHost {
    fn server(&self, state: ServerState) {
        info!(?state, "relay server");
        if let Err(e) = self.0.set_link_state(&state) {
            warn!("can't save the server state: {e:#}");
        }
    }

    async fn registered(&self, code: Reclaim, changed: bool) {
        if changed && let Err(e) = self.0.set_reclaim(Some(code)) {
            warn!("can't save the control code: {e:#}");
        }
    }

    async fn released(&self) {
        if let Err(e) = self.0.set_reclaim(None) {
            warn!("can't forget the control code: {e:#}");
        }
    }

    fn ended(&self, session_id: u64) {
        info!(session_id, "session ended");
    }

    fn offline(&self) {}
}
