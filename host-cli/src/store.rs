//! `~/.config/airhand-host/`：`config.json`（中转服务器）和 `state.json`（身份、配对、控制码，只有本人可读）。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use airhand_link::ServerState;
use airhand_link::host::{PairingState, PairingStore};
use airhand_link::secure::{hex, unhex32};
use airhand_proto::signal::Reclaim;
use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::warn;

pub fn dir() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .context("HOME is not set")?;
    let dir = base.join("airhand-host");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .with_context(|| format!("can't create {}", dir.display()))?;
    Ok(dir)
}

/// 同一份身份和控制码只能有一个进程在用。返回的文件关掉时放开
pub fn lock(dir: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(dir.join("lock"))?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        bail!("airhand-host is already running (stop it first)");
    }
    Ok(file)
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(b) => serde_json::from_slice(&b)
            .map(Some)
            .with_context(|| format!("{} is damaged", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("can't read {}", path.display())),
    }
}

/// 先写临时文件再改名：读的一方不会看到半个文件
fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec_pretty(value)?)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub server: String,
    pub fingerprint: String,
}

impl Config {
    pub fn load(dir: &Path) -> Result<Option<Self>> {
        load(&dir.join("config.json"))
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        save(&dir.join("config.json"), self)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    identity: Option<String>,
    pairing: Option<PairingState>,
    reclaim: Option<Reclaim>,
}

pub struct Store {
    path: PathBuf,
    state: Mutex<State>,
}

impl Store {
    pub fn open(dir: &Path) -> Result<Arc<Self>> {
        let path = dir.join("state.json");
        let state = load(&path)?.unwrap_or_default();
        Ok(Arc::new(Self {
            path,
            state: Mutex::new(state),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn update(&self, f: impl FnOnce(&mut State)) -> Result<()> {
        let mut state = self.state();
        f(&mut state);
        save(&self.path, &*state)
    }

    pub fn identity(&self) -> Option<[u8; 32]> {
        self.state().identity.as_deref().and_then(unhex32)
    }

    pub fn set_identity(&self, key: &[u8; 32]) -> Result<()> {
        self.update(|s| s.identity = Some(hex(key)))
    }

    pub fn pairing(&self) -> Option<PairingState> {
        self.state().pairing.clone()
    }

    pub fn reclaim(&self) -> Option<Reclaim> {
        self.state().reclaim
    }

    pub fn set_reclaim(&self, reclaim: Option<Reclaim>) -> Result<()> {
        self.update(|s| s.reclaim = reclaim)
    }

    pub fn remove_paired(&self, key: &str) -> Result<()> {
        self.update(|s| {
            if let Some(p) = &mut s.pairing {
                p.paired.retain(|d| d.key != key);
            }
        })
    }

    /// 只给管理界面看：`run` 和中转服务器的连接状态
    pub fn set_link_state(&self, state: &ServerState) -> Result<()> {
        save(&self.path.with_file_name("status.json"), state)
    }

    pub fn link_state(&self) -> Option<ServerState> {
        load(&self.path.with_file_name("status.json"))
            .ok()
            .flatten()
    }
}

/// 配对状态存进 state.json
pub struct SavedPairing(pub Arc<Store>);

impl PairingStore for SavedPairing {
    fn changed(&self, state: &PairingState) {
        if let Err(e) = self.0.update(|s| s.pairing = Some(state.clone())) {
            warn!("can't save the pairing state: {e:#}");
        }
    }
}
