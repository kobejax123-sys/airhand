//! 远程终端（被控端，见 `airhand_link::host::terminal`）：托盘里的"允许远程终端"开关，和平台的 shell。
//! 只有 Windows 能开（ConPTY，见 `windows`）；其它平台回"不支持"

use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock};

use airhand_link::host::{Admitted, HostIdentity, Pty, TerminalError, TerminalHost};
use airhand_proto::session::TermSize;

use super::gate::DesktopGate;
use crate::config;

#[cfg(windows)]
pub(crate) mod windows;

/// 允许远程终端：启动时按 config.toml 的 `terminal`（默认关），托盘菜单里切换的马上生效（[`set_allowed`]）
static ALLOWED: LazyLock<AtomicBool> =
    LazyLock::new(|| AtomicBool::new(config::settings().terminal));

pub fn allowed() -> bool {
    ALLOWED.load(Ordering::Relaxed)
}

/// 改成允许 / 不允许（保存进 config.toml 的是调用的一方，见 `host::set_terminal`）。马上生效：新的终端会话被拒绝，已开着的在 1 秒内断开（见 `drive_terminal`）
pub fn set_allowed(on: bool) {
    ALLOWED.store(on, Ordering::Relaxed);
}

/// 一个会话的终端：shell 启动了才在托盘的控制端列表里登记（会话结束时由 `HostEvents::ended` 移除）
#[cfg_attr(not(windows), allow(dead_code))]
pub struct DesktopTerminal {
    pub gate: Arc<DesktopGate>,
    pub ip: IpAddr,
    pub session_id: u64,
}

impl TerminalHost for DesktopTerminal {
    fn allowed(&self) -> bool {
        // 只有 Windows 有开关；其它平台让控制端看到"不支持"而不是"未开启"
        !cfg!(windows) || allowed()
    }

    fn identity(&self) -> HostIdentity {
        let (hostname, os) = crate::sysinfo::host_identity();
        HostIdentity {
            hostname,
            os,
            version: config::VERSION.to_string(),
        }
    }

    fn open(&self, admitted: &Admitted, size: TermSize) -> Result<Pty, TerminalError> {
        #[cfg(windows)]
        {
            let pty = windows::open(size)?;
            self.gate.admitted(self.session_id, self.ip, admitted, true);
            Ok(pty)
        }
        #[cfg(not(windows))]
        {
            let _ = (admitted, size);
            Err(TerminalError::Unsupported)
        }
    }
}
