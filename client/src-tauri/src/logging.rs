//! 运行日志：同时输出到原有目标（`stderr` 或 Windows 的 `OutputDebugString`）和本地文件。
//!
//! * 文件位置：
//!   * Windows：所有进程统一放在 `%ProgramData%\Airhand\logs\`（安装时授予标准用户写权限），
//!     按进程角色分为 `service.log`（系统服务）、`host.log`（服务拉起的被控端）、`client.log`（托盘与控制台）；
//!   * macOS / Linux：放在配置目录下的 `logs/client.log`；
//! * 轮转策略：单个文件写满 5 MiB 自动切换为 `*.log.1`（覆盖更早备份），每个角色最多保留当前 + 1 份备份；
//! * 总开关：由 `config.toml` 的 `logging` 字段和界面开关控制，默认开启，切换后实时生效且关闭空闲句柄。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Registry, reload};

use crate::config::LogLevel;

/// 单个日志文件上限（5 MiB）；超过后轮转为 `*.log.1`
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;

static ENABLED: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(true)));
static LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Info as u8);
static ACTIVE: OnceLock<Arc<RotatingState>> = OnceLock::new();
static RELOAD: OnceLock<reload::Handle<EnvFilter, Registry>> = OnceLock::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Client,
    #[cfg_attr(not(windows), allow(dead_code))]
    Host,
    #[cfg_attr(not(windows), allow(dead_code))]
    Service,
}

impl Role {
    fn file_name(self) -> &'static str {
        match self {
            Role::Client => "client.log",
            Role::Host => "host.log",
            Role::Service => "service.log",
        }
    }
}

/// 把当前进程缓冲区里还没写入磁盘的日志刷到文件
pub fn flush_own() {
    if let Some(state) = ACTIVE.get() {
        let _ = state.flush();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportOutcome {
    /// 已将本地日志目录复制为 `<dest_parent>/logs`
    Exported { dest_dir: PathBuf, files: usize },
    /// 本地日志目录不存在或还没有任何日志文件
    Empty,
    /// 目标位置与源日志目录冲突（选了源日志目录的父目录或源日志目录本身）
    SameDir,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestCheck {
    Ok,
    /// `<dest_parent>/logs` 已存在，覆盖前需用户确认
    Exists,
    /// 目标位置与源日志目录冲突
    SameDir,
}

/// 当前本地日志目录里是否存在非空日志文件
pub fn has_logs() -> bool {
    flush_own();
    let Some(src_dir) = dir() else {
        return false;
    };
    collect_export_files(&src_dir).is_ok_and(|files| !files.is_empty())
}

/// 导出前检查目标目录下是否已存在 `logs` 或与源目录冲突
pub fn inspect_dest(dest_parent: &Path) -> io::Result<DestCheck> {
    let Some(src_dir) = dir() else {
        return Ok(DestCheck::Ok);
    };
    check_dest(&src_dir, dest_parent)
}

fn check_dest(src_dir: &Path, dest_parent: &Path) -> io::Result<DestCheck> {
    let dest_dir = dest_parent.join("logs");
    if same_path(src_dir, dest_parent) || same_path(src_dir, &dest_dir) {
        return Ok(DestCheck::SameDir);
    }
    if dest_dir.exists() {
        if !dest_dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "destination 'logs' exists and is not a directory",
            ));
        }
        return Ok(DestCheck::Exists);
    }
    Ok(DestCheck::Ok)
}

fn collect_export_files(src_dir: &Path) -> io::Result<Vec<(std::ffi::OsString, PathBuf)>> {
    let entries = match fs::read_dir(src_dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type().is_ok_and(|t| t.is_file()) {
            continue;
        }
        // Windows 上清空日志时仍被进程占用的文件会被截断为 0 字节，空文件不视为可导出日志
        if entry.metadata().is_ok_and(|m| m.len() > 0) {
            files.push((entry.file_name(), entry.path()));
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(files)
}

/// 将本地日志目录整体导出到 `dest_parent` 下（生成/更新 `<dest_parent>/logs/`）
pub fn export_all(dest_parent: &Path) -> io::Result<ExportOutcome> {
    flush_own();
    let Some(src_dir) = dir() else {
        return Ok(ExportOutcome::Empty);
    };
    export_from(&src_dir, dest_parent)
}

fn export_from(src_dir: &Path, dest_parent: &Path) -> io::Result<ExportOutcome> {
    let files = collect_export_files(src_dir)?;
    if files.is_empty() {
        return Ok(ExportOutcome::Empty);
    }
    if check_dest(src_dir, dest_parent)? == DestCheck::SameDir {
        return Ok(ExportOutcome::SameDir);
    }

    let dest_dir = dest_parent.join("logs");
    let existed = dest_dir.exists();
    fs::create_dir_all(&dest_dir)?;
    let mut copied = 0usize;
    for (name, src_path) in files {
        let dst_path = dest_dir.join(&name);
        match copy_file_shared(&src_path, &dst_path) {
            Ok(()) => copied += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        }
    }
    if copied == 0 {
        if !existed {
            let _ = fs::remove_dir(&dest_dir);
        }
        return Ok(ExportOutcome::Empty);
    }
    Ok(ExportOutcome::Exported {
        dest_dir,
        files: copied,
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn copy_file_shared(src: &Path, dst: &Path) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    // Windows 上被控端与系统服务可能正持有写句柄，以共享读写删模式打开才能并发复制
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{
            FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        };
        opts.share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0);
    }
    let mut reader = opts.open(src)?;
    let mut writer = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(dst)?;
    io::copy(&mut reader, &mut writer)?;
    writer.flush()
}

/// 仅清空本进程自己的日志文件（关闭句柄并删除主文件与 `.1` 备份）
pub fn clear_own() {
    if let Some(state) = ACTIVE.get() {
        state.clear();
    }
}

/// 清空本地日志目录下的日志文件：`client` 进程清空自己的，同时清理或置空其他角色的日志与备份
pub fn clear_all(agent_connected: bool) {
    clear_own();
    let Some(dir) = dir() else { return };
    let _ = fs::remove_file(dir.join(format!("{}.1", Role::Service.file_name())));
    let svc_log = dir.join(Role::Service.file_name());
    if svc_log.exists() {
        // `--service` 进程可能持有句柄：优先截断清空，避免删除挂起；未占用时再直接删文件
        truncate_or_remove(&svc_log);
    }
    if !agent_connected {
        let _ = fs::remove_file(dir.join(format!("{}.1", Role::Host.file_name())));
        let host_log = dir.join(Role::Host.file_name());
        if host_log.exists() {
            truncate_or_remove(&host_log);
        }
    }
}

fn truncate_or_remove(path: &Path) {
    if fs::remove_file(path).is_err()
        && let Ok(f) = OpenOptions::new().write(true).open(path)
    {
        let _ = f.set_len(0);
    }
}

/// 当前是否允许把运行日志写入本地文件
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// 运行时切换是否写本地日志文件（立即生效；关闭时释放已打开的文件句柄）
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Release);
    if !on && let Some(state) = ACTIVE.get() {
        state.close();
    }
}

/// 当前生效的运行日志等级
pub fn level() -> LogLevel {
    LogLevel::from_u8(LEVEL.load(Ordering::Acquire))
}

/// 运行时热切换日志等级（立即更新所有日志输出层，无需重启）
pub fn set_level(level: LogLevel) {
    LEVEL.store(level as u8, Ordering::Release);
    if let Some(handle) = RELOAD.get() {
        let _ = handle.reload(EnvFilter::new(level.filter_spec()));
    }
}

/// 本地日志目录：Windows 统一在 `%ProgramData%\Airhand\logs`，其余平台在配置目录的 `logs/` 下
pub fn dir() -> Option<PathBuf> {
    #[cfg(all(windows, not(test)))]
    {
        let data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
        Some(PathBuf::from(data).join("Airhand").join("logs"))
    }
    #[cfg(all(not(windows), not(test)))]
    {
        crate::config::path().and_then(|p| Some(p.parent()?.join("logs")))
    }
    #[cfg(test)]
    {
        None
    }
}

/// 安装时提前建好共享日志目录并授予普通用户写权限，确保托盘/控制台与系统服务都能写进同一个目录
#[cfg(windows)]
pub fn ensure_shared_dir() {
    if let Some(d) = dir() {
        let _ = ensure_dir(&d);
    }
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(windows)]
    set_shared_acl(dir);
    Ok(())
}

/// 给 Windows 共享日志目录设置可继承的读写权限（SYSTEM、管理员和普通用户 Users 均可读写、轮转日志文件）
#[cfg(windows)]
fn set_shared_acl(dir: &Path) {
    use windows::Win32::Foundation::{ERROR_SUCCESS, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, PSECURITY_DESCRIPTOR,
    };
    use windows::core::HSTRING;

    const LOGS_SDDL: &str = "D:(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;BU)";
    unsafe {
        let mut sd = PSECURITY_DESCRIPTOR::default();
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            &HSTRING::from(LOGS_SDDL),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .is_err()
        {
            return;
        }
        let mut present = false.into();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut defaulted = false.into();
        if GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted).is_ok()
            && present.as_bool()
        {
            let res = SetNamedSecurityInfoW(
                &HSTRING::from(dir.as_os_str()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            );
            let _ = res == ERROR_SUCCESS;
        }
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
}

/// 初始化桌面进程日志：同时保留原有的终端 / DebugView 输出与本地轮转文件写入，并支持热切换日志等级
pub fn init(role: Role, file_enabled: bool, initial_level: LogLevel) {
    ENABLED.store(file_enabled, Ordering::Release);
    LEVEL.store(initial_level as u8, Ordering::Release);
    let filter = EnvFilter::try_from_env("AIRHAND_LOG")
        .unwrap_or_else(|_| EnvFilter::new(initial_level.filter_spec()));
    let (filter_layer, reload_handle) = reload::Layer::new(filter);
    let _ = RELOAD.set(reload_handle);
    let file_layer = dir().map(|d| {
        let state = Arc::new(RotatingState::new(d, role.file_name(), MAX_FILE_BYTES));
        let _ = ACTIVE.set(state.clone());
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(RotatingMakeWriter {
                state,
                enabled: ENABLED.clone(),
            })
    });
    let base = tracing_subscriber::registry()
        .with(filter_layer)
        .with(file_layer);

    match role {
        Role::Client => {
            let _ = base
                .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
                .try_init();
        }
        Role::Host | Role::Service => {
            #[cfg(windows)]
            let debug_layer = tracing_subscriber::fmt::layer()
                .with_ansi(false)
                .without_time()
                .with_writer(DebugOutMakeWriter);
            #[cfg(not(windows))]
            let debug_layer = tracing_subscriber::fmt::layer().with_writer(std::io::stderr);
            let _ = base.with(debug_layer).try_init();
        }
    }
}

#[cfg(windows)]
struct DebugOutMakeWriter;

#[cfg(windows)]
impl<'a> MakeWriter<'a> for DebugOutMakeWriter {
    type Writer = DebugOut;

    fn make_writer(&'a self) -> Self::Writer {
        DebugOut(Vec::new())
    }
}

#[cfg(windows)]
struct DebugOut(Vec<u8>);

#[cfg(windows)]
impl Write for DebugOut {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for DebugOut {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let text = format!("Airhand: {}", String::from_utf8_lossy(&self.0));
        unsafe {
            windows::Win32::System::Diagnostics::Debug::OutputDebugStringW(
                &windows::core::HSTRING::from(text),
            )
        };
    }
}

struct FileSlot {
    file: Option<File>,
    size: u64,
}

struct RotatingState {
    dir: PathBuf,
    file_name: &'static str,
    max_bytes: u64,
    slot: Mutex<FileSlot>,
}

impl RotatingState {
    fn new(dir: PathBuf, file_name: &'static str, max_bytes: u64) -> Self {
        Self {
            dir,
            file_name,
            max_bytes,
            slot: Mutex::new(FileSlot {
                file: None,
                size: 0,
            }),
        }
    }

    fn close(&self) {
        if let Ok(mut g) = self.slot.lock() {
            g.file = None;
            g.size = 0;
        }
    }

    fn clear(&self) {
        let Ok(mut g) = self.slot.lock() else {
            return;
        };
        g.file = None;
        g.size = 0;
        let _ = fs::remove_file(self.path());
        let _ = fs::remove_file(self.backup_path());
    }

    fn path(&self) -> PathBuf {
        self.dir.join(self.file_name)
    }

    fn backup_path(&self) -> PathBuf {
        self.dir.join(format!("{}.1", self.file_name))
    }

    fn write_bytes(&self, buf: &[u8]) -> io::Result<usize> {
        let mut g = self
            .slot
            .lock()
            .map_err(|_| io::Error::other("log mutex poisoned"))?;
        if g.file.is_none() {
            ensure_dir(&self.dir)?;
            let path = self.path();
            let mut opts = OpenOptions::new();
            opts.create(true).append(true);
            // Windows 上允许外部截断或清理（如清日志时截断 service.log）
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows::Win32::Storage::FileSystem::{
                    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
                };
                opts.share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE).0);
            }
            let file = opts.open(&path)?;
            g.size = file.metadata().map(|m| m.len()).unwrap_or(0);
            g.file = Some(file);
        }
        if let Some(f) = g.file.as_mut() {
            f.write_all(buf)?;
            g.size = f
                .metadata()
                .map(|m| m.len())
                .unwrap_or_else(|_| g.size.saturating_add(buf.len() as u64));
        }
        Ok(buf.len())
    }

    /// 每条完整日志开始前检查是否已达上限：不把单行日志拆成两半
    fn rotate_if_full(&self) {
        let Ok(mut g) = self.slot.lock() else {
            return;
        };
        let needs_rotate = if g.file.is_some() {
            g.size >= self.max_bytes
        } else {
            self.path()
                .metadata()
                .is_ok_and(|m| m.len() >= self.max_bytes)
        };
        if !needs_rotate {
            return;
        }
        g.file = None;
        g.size = 0;
        let path = self.path();
        let backup = self.backup_path();
        let _ = fs::remove_file(&backup);
        let _ = fs::rename(&path, &backup);
    }

    fn flush(&self) -> io::Result<()> {
        if let Ok(mut g) = self.slot.lock()
            && let Some(f) = g.file.as_mut()
        {
            f.flush()?;
        }
        Ok(())
    }
}

struct RotatingMakeWriter {
    state: Arc<RotatingState>,
    enabled: Arc<AtomicBool>,
}

impl<'a> MakeWriter<'a> for RotatingMakeWriter {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        if !self.enabled.load(Ordering::Acquire) {
            return LogWriter::Off;
        }
        self.state.rotate_if_full();
        LogWriter::On(self.state.clone())
    }
}

enum LogWriter {
    Off,
    On(Arc<RotatingState>),
}

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            LogWriter::Off => Ok(buf.len()),
            // 即使写入失败也吞掉 I/O 错误，避免无权限或磁盘异常影响主程序运行
            LogWriter::On(state) => {
                let _ = state.write_bytes(buf);
                Ok(buf.len())
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let LogWriter::On(state) = self {
            let _ = state.flush();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let n: u64 = rand::random();
        let d = std::env::temp_dir().join(format!("airhand-log-test-{name}-{n:x}"));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rotates_at_limit_and_keeps_one_backup() {
        let dir = temp_dir("rotate");
        let state = Arc::new(RotatingState::new(dir.clone(), "client.log", 20));
        let toggle = Arc::new(AtomicBool::new(true));
        let maker = RotatingMakeWriter {
            state: state.clone(),
            enabled: toggle,
        };

        // 第 1 次写入 12 字节：只写主文件
        maker.make_writer().write_all(b"0123456789\n\n").unwrap();
        // 第 2 次写入 12 字节：总计 24 >= 20，但不会在行中间拆开
        maker.make_writer().write_all(b"abcdefghij\n\n").unwrap();
        assert!(!dir.join("client.log.1").exists());

        // 第 3 条事件开始时触发轮转，旧文件退为 .1，新内容写入主文件
        maker.make_writer().write_all(b"third\n").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("client.log.1")).unwrap(),
            "0123456789\n\nabcdefghij\n\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("client.log")).unwrap(),
            "third\n"
        );

        // 写满新文件后再轮转一次，只保留最近 1 份备份
        maker
            .make_writer()
            .write_all(b"01234567890123456789\n")
            .unwrap();
        maker.make_writer().write_all(b"fourth\n").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("client.log.1")).unwrap(),
            "third\n01234567890123456789\n"
        );
        assert_eq!(
            fs::read_to_string(dir.join("client.log")).unwrap(),
            "fourth\n"
        );

        state.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disabled_skips_file_creation_and_writes() {
        let dir = temp_dir("disabled");
        let sub = dir.join("nested");
        let state = Arc::new(RotatingState::new(sub.clone(), "host.log", 1024));
        let toggle = Arc::new(AtomicBool::new(false));
        let maker = RotatingMakeWriter {
            state: state.clone(),
            enabled: toggle.clone(),
        };

        maker
            .make_writer()
            .write_all(b"should not appear\n")
            .unwrap();
        assert!(!sub.exists());

        toggle.store(true, Ordering::Release);
        maker.make_writer().write_all(b"now enabled\n").unwrap();
        assert_eq!(
            fs::read_to_string(sub.join("host.log")).unwrap(),
            "now enabled\n"
        );

        toggle.store(false, Ordering::Release);
        state.close();
        maker.make_writer().write_all(b"stopped again\n").unwrap();
        assert_eq!(
            fs::read_to_string(sub.join("host.log")).unwrap(),
            "now enabled\n"
        );

        state.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_removes_active_and_backup_files() {
        let dir = temp_dir("clear");
        let state = Arc::new(RotatingState::new(dir.clone(), "client.log", 20));
        let toggle = Arc::new(AtomicBool::new(true));
        let maker = RotatingMakeWriter {
            state: state.clone(),
            enabled: toggle,
        };

        maker
            .make_writer()
            .write_all(b"01234567890123456789\n")
            .unwrap();
        maker.make_writer().write_all(b"second\n").unwrap();
        assert!(dir.join("client.log").exists());
        assert!(dir.join("client.log.1").exists());

        state.clear();
        assert!(!dir.join("client.log").exists());
        assert!(!dir.join("client.log.1").exists());

        maker.make_writer().write_all(b"fresh\n").unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("client.log")).unwrap(),
            "fresh\n"
        );

        state.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn export_copies_logs_dir_and_overwrites_existing() {
        let root = temp_dir("export");
        let src_parent = root.join("src");
        let src_logs = src_parent.join("logs");
        let dest_parent = root.join("dest");
        fs::create_dir_all(&src_logs).unwrap();
        fs::create_dir_all(&dest_parent).unwrap();

        assert_eq!(
            export_from(&src_logs, &dest_parent).unwrap(),
            ExportOutcome::Empty
        );
        assert!(!dest_parent.join("logs").exists());

        // 清空日志后留下的 0 字节占位文件也应视为“日志为空”
        fs::write(src_logs.join("service.log"), b"").unwrap();
        assert_eq!(
            export_from(&src_logs, &dest_parent).unwrap(),
            ExportOutcome::Empty
        );
        assert!(!dest_parent.join("logs").exists());
        assert_eq!(check_dest(&src_logs, &dest_parent).unwrap(), DestCheck::Ok);

        // 放入多角色日志、备份和子目录（子目录不应被递归复制）
        fs::write(src_logs.join("client.log"), "client new\n").unwrap();
        fs::write(src_logs.join("client.log.1"), "client old\n").unwrap();
        fs::write(src_logs.join("host.log"), "host line\n").unwrap();
        fs::write(src_logs.join("service.log"), "svc line\n").unwrap();
        fs::create_dir_all(src_logs.join("ignored")).unwrap();

        // 目标已有同名目录时应检出 Exists，确认后执行覆盖
        fs::create_dir_all(dest_parent.join("logs")).unwrap();
        fs::write(dest_parent.join("logs").join("client.log"), "stale\n").unwrap();
        assert_eq!(
            check_dest(&src_logs, &dest_parent).unwrap(),
            DestCheck::Exists
        );

        let out = export_from(&src_logs, &dest_parent).unwrap();
        assert_eq!(
            out,
            ExportOutcome::Exported {
                dest_dir: dest_parent.join("logs"),
                files: 4,
            }
        );
        assert_eq!(
            fs::read_to_string(dest_parent.join("logs/client.log")).unwrap(),
            "client new\n"
        );
        assert_eq!(
            fs::read_to_string(dest_parent.join("logs/client.log.1")).unwrap(),
            "client old\n"
        );
        assert_eq!(
            fs::read_to_string(dest_parent.join("logs/host.log")).unwrap(),
            "host line\n"
        );
        assert_eq!(
            fs::read_to_string(dest_parent.join("logs/service.log")).unwrap(),
            "svc line\n"
        );
        assert!(!dest_parent.join("logs/ignored").exists());

        // 拒绝导出到源日志目录自身或它的父目录
        assert_eq!(
            check_dest(&src_logs, &src_parent).unwrap(),
            DestCheck::SameDir
        );
        assert_eq!(
            check_dest(&src_logs, &src_logs).unwrap(),
            DestCheck::SameDir
        );
        assert_eq!(
            export_from(&src_logs, &src_parent).unwrap(),
            ExportOutcome::SameDir
        );
        assert_eq!(
            export_from(&src_logs, &src_logs).unwrap(),
            ExportOutcome::SameDir
        );

        let _ = fs::remove_dir_all(&root);
    }
}
