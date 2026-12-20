//! Windows 的远程终端：ConPTY 里以登录用户的身份启动 PowerShell（普通权限，不提权）。
//!
//! * 服务里的被控端（SYSTEM，见 `crate::winsvc::is_agent`）：以屏幕前登录用户的令牌、环境变量和主目录启动辅助进程
//!   `airhand.exe --terminal-host`（[`run_helper`]），由它建伪控制台、启动 PowerShell。`CreatePseudoConsole`
//!   以调用者的身份启动 conhost，在 SYSTEM 里直接建的话 conhost 是 SYSTEM，用户的程序能和它打交道。
//!   辅助进程的标准输入、输出就是终端的输入、输出，改大小走另一条管道；
//! * 仅当前用户安装时被控端本来就是这个用户，直接建伪控制台、启动 PowerShell；
//! * 进程先挂起，放进 Job 对象（`KILL_ON_JOB_CLOSE`）再恢复：它起的子进程（辅助进程、conhost、shell 和 shell 起的）
//!   也都在里面，会话结束（丢掉 `Pty`）时一起结束；
//! * ConPTY 的三个函数用 `GetProcAddress` 取：Windows 10 1809 之前没有，静态导入的话整个程序都起不来；
//! * 三个线程：读输出、写输入、等进程退出。shell 退出后关掉伪控制台（辅助进程退出），读线程随后读到 EOF、关闭输出队列。

use std::ffi::{OsString, c_void};
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use airhand_link::host::terminal::{INPUT_QUEUE, OUTPUT_QUEUE};
use airhand_link::host::{Pty, PtyControl, TerminalError};
use airhand_proto::session::{MAX_TERMINAL_CHUNK, TermSize};
use anyhow::{Context, Result};
use bytes::Bytes;
use tokio::sync::{mpsc, oneshot};
use tracing::{info, warn};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_NO_TOKEN, HANDLE, HANDLE_FLAG_INHERIT, HANDLE_FLAGS, INVALID_HANDLE_VALUE,
    SetHandleInformation,
};
use windows::Win32::Security::{
    DuplicateTokenEx, SECURITY_ATTRIBUTES, SecurityImpersonation, TOKEN_ALL_ACCESS, TokenPrimary,
};
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile};
use windows::Win32::System::Console::{
    COORD, GetStdHandle, HPCON, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Pipes::CreatePipe;
use windows::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW,
    CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
    GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, LPPROC_THREAD_ATTRIBUTE_LIST,
    PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE, PROCESS_INFORMATION,
    ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
    UpdateProcThreadAttribute, WaitForSingleObject,
};
use windows::Win32::UI::Shell::GetUserProfileDirectoryW;
use windows::core::{HRESULT, PCWSTR, PWSTR, s, w};

/// 关闭时 `CloseHandle` 的句柄。只在本模块的线程之间转交，不会同时在两处用
struct Handle(HANDLE);

// SAFETY: 内核句柄可以在任何线程上使用和关闭；每个 Handle 只有一个所有者
unsafe impl Send for Handle {}
unsafe impl Sync for Handle {}

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

type CreateFn = unsafe extern "system" fn(COORD, HANDLE, HANDLE, u32, *mut HPCON) -> HRESULT;
type ResizeFn = unsafe extern "system" fn(HPCON, COORD) -> HRESULT;
type CloseFn = unsafe extern "system" fn(HPCON);

struct ConPtyApi {
    create: CreateFn,
    resize: ResizeFn,
    close: CloseFn,
}

/// ConPTY 的函数（Windows 10 1809 之前没有：`None`）
fn api() -> Option<&'static ConPtyApi> {
    static API: OnceLock<Option<ConPtyApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let kernel32 = GetModuleHandleW(w!("kernel32.dll")).ok()?;
        let create = GetProcAddress(kernel32, s!("CreatePseudoConsole"))?;
        let resize = GetProcAddress(kernel32, s!("ResizePseudoConsole"))?;
        let close = GetProcAddress(kernel32, s!("ClosePseudoConsole"))?;
        Some(ConPtyApi {
            create: std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateFn>(create),
            resize: std::mem::transmute::<unsafe extern "system" fn() -> isize, ResizeFn>(resize),
            close: std::mem::transmute::<unsafe extern "system" fn() -> isize, CloseFn>(close),
        })
    })
    .as_ref()
}

fn coord(size: TermSize) -> COORD {
    // 已经截到 1..=1000，放得进 i16
    COORD {
        X: size.cols as i16,
        Y: size.rows as i16,
    }
}

/// 伪控制台，只关一次：shell 自己退出时由等待线程关，会话结束时由 [`Shell`] 的 `Drop` 关（谁先谁关）
#[derive(Clone)]
struct Console {
    api: &'static ConPtyApi,
    hpc: Arc<Mutex<Option<HPCON>>>,
}

impl Console {
    fn resize(&self, size: TermSize) -> Result<()> {
        if let Some(hpc) = *self.hpc.lock().unwrap() {
            unsafe { (self.api.resize)(hpc, coord(size)) }
                .ok()
                .context("ResizePseudoConsole")?;
        }
        Ok(())
    }

    /// 部分 Windows 版本上要等输出读完才返回：不在会话任务里调用（读线程一直在读）
    fn close(&self) {
        let hpc = self.hpc.lock().unwrap().take();
        if let Some(hpc) = hpc {
            unsafe { (self.api.close)(hpc) };
        }
    }
}

/// 怎么改大小：直接改伪控制台，或者告诉辅助进程（每次 4 字节：列数、行数，各 u16 LE）
enum Resize {
    Console(Console),
    Helper(Mutex<Handle>),
}

/// 一个运行中的 shell（[`Pty::control`]）：丢掉时先关 Job 对象（结束 shell 和它起的所有进程），再关伪控制台
struct Shell {
    job: Option<Handle>,
    resize: Resize,
}

impl PtyControl for Shell {
    fn resize(&self, size: TermSize) -> anyhow::Result<()> {
        match &self.resize {
            Resize::Console(c) => c.resize(size),
            Resize::Helper(pipe) => {
                let mut msg = [0u8; 4];
                msg[..2].copy_from_slice(&size.cols.to_le_bytes());
                msg[2..].copy_from_slice(&size.rows.to_le_bytes());
                write_all(pipe.lock().unwrap().0, &msg).context("resize the terminal helper")
            }
        }
    }
}

impl Drop for Shell {
    fn drop(&mut self) {
        drop(self.job.take());
        if let Resize::Console(c) = &self.resize {
            let console = c.clone();
            std::thread::spawn(move || console.close());
        }
    }
}

/// 登录用户的令牌、环境变量和主目录（服务里的被控端以他的身份启动 shell）
struct User {
    token: Handle,
    env: Environment,
    dir: Vec<u16>,
}

struct Environment(*mut c_void);

impl Drop for Environment {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                let _ = DestroyEnvironmentBlock(self.0);
            }
        }
    }
}

/// `PROC_THREAD_ATTRIBUTE_LIST`（按指针对齐的缓冲区），丢掉时 `DeleteProcThreadAttributeList`
struct Attributes {
    _buf: Vec<usize>,
    list: LPPROC_THREAD_ATTRIBUTE_LIST,
}

impl Attributes {
    /// 能放一个属性的表
    fn new() -> Result<Self> {
        unsafe {
            let mut bytes = 0usize;
            // 第一次只问要多大（返回"缓冲区不够"）
            let _ = InitializeProcThreadAttributeList(None, 1, None, &mut bytes);
            let mut buf = vec![0usize; bytes.div_ceil(std::mem::size_of::<usize>())];
            let list = LPPROC_THREAD_ATTRIBUTE_LIST(buf.as_mut_ptr().cast());
            InitializeProcThreadAttributeList(Some(list), 1, None, &mut bytes)
                .context("InitializeProcThreadAttributeList")?;
            Ok(Attributes { _buf: buf, list })
        }
    }
}

impl Drop for Attributes {
    fn drop(&mut self) {
        unsafe { DeleteProcThreadAttributeList(self.list) };
    }
}

pub(super) fn open(size: TermSize) -> Result<Pty, TerminalError> {
    let api = api().ok_or(TerminalError::Unsupported)?;
    if crate::winsvc::is_agent() {
        let user = user()?;
        return unsafe { spawn_helper(size, &user) }.map_err(TerminalError::Failed);
    }
    unsafe { spawn_direct(api, size) }.map_err(TerminalError::Failed)
}

/// 屏幕前登录的用户（服务里的被控端是 SYSTEM）。没有人登录时是 `NoUserSession`
fn user() -> Result<User, TerminalError> {
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            return Err(TerminalError::NoUserSession);
        }
        let mut token = HANDLE::default();
        if let Err(e) = WTSQueryUserToken(session, &mut token) {
            if e.code() == HRESULT::from_win32(ERROR_NO_TOKEN.0) {
                return Err(TerminalError::NoUserSession);
            }
            return Err(TerminalError::Failed(
                anyhow::Error::new(e).context("WTSQueryUserToken"),
            ));
        }
        let token = Handle(token);
        let failed = |e: windows::core::Error, what: &'static str| {
            TerminalError::Failed(anyhow::Error::new(e).context(what))
        };
        let mut primary = HANDLE::default();
        DuplicateTokenEx(
            token.0,
            TOKEN_ALL_ACCESS,
            None,
            SecurityImpersonation,
            TokenPrimary,
            &mut primary,
        )
        .map_err(|e| failed(e, "DuplicateTokenEx"))?;
        let primary = Handle(primary);
        let mut env: *mut c_void = std::ptr::null_mut();
        CreateEnvironmentBlock(&mut env, Some(primary.0), false)
            .map_err(|e| failed(e, "CreateEnvironmentBlock"))?;
        let env = Environment(env);
        let mut len = 0u32;
        // 第一次只问要多长（返回"缓冲区不够"）
        let _ = GetUserProfileDirectoryW(primary.0, None, &mut len);
        let mut dir = vec![0u16; len.max(1) as usize];
        GetUserProfileDirectoryW(primary.0, Some(PWSTR(dir.as_mut_ptr())), &mut len)
            .map_err(|e| failed(e, "GetUserProfileDirectoryW"))?;
        Ok(User {
            token: primary,
            env,
            dir,
        })
    }
}

/// 伪控制台和在里面启动的（挂起着的）PowerShell，以本进程的身份
struct Started {
    /// 还没有 Job 对象：调用的一方决定
    shell: Shell,
    console: Console,
    process: Handle,
    thread: Handle,
    pid: u32,
    /// 写进 shell
    input: Handle,
    /// shell 的输出
    output: Handle,
}

unsafe fn start(api: &'static ConPtyApi, size: TermSize) -> Result<Started> {
    unsafe {
        // 输入：我们写 in_write，伪控制台读 in_read；输出：伪控制台写 out_write，我们读 out_read
        let (mut in_read, mut in_write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut in_read, &mut in_write, None, 0).context("CreatePipe")?;
        let (in_read, in_write) = (Handle(in_read), Handle(in_write));
        let (mut out_read, mut out_write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut out_read, &mut out_write, None, 0).context("CreatePipe")?;
        let (out_read, out_write) = (Handle(out_read), Handle(out_write));

        let mut hpc = HPCON::default();
        (api.create)(coord(size), in_read.0, out_write.0, 0, &mut hpc)
            .ok()
            .context("CreatePseudoConsole")?;
        let console = Console {
            api,
            hpc: Arc::new(Mutex::new(Some(hpc))),
        };
        // 出错返回时也关掉伪控制台
        let shell = Shell {
            job: None,
            resize: Resize::Console(console.clone()),
        };
        // 伪控制台复制了这两端：我们这边关掉，伪控制台关闭时读端才会读到 EOF
        drop(in_read);
        drop(out_write);

        let attributes = Attributes::new()?;
        UpdateProcThreadAttribute(
            attributes.list,
            0,
            PROC_THREAD_ATTRIBUTE_PSEUDOCONSOLE as usize,
            Some(hpc.0 as *const c_void),
            std::mem::size_of::<HPCON>(),
            None,
            None,
        )
        .context("UpdateProcThreadAttribute")?;
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = attributes.list;
        // 标准句柄明确设成无效：不然本进程的标准输入输出被重定向时（辅助进程），shell 会接上它们而不是伪控制台
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdOutput = INVALID_HANDLE_VALUE;
        si.StartupInfo.hStdError = INVALID_HANDLE_VALUE;

        let dir = std::env::var_os("USERPROFILE").map(|d| wide(&d.to_string_lossy()));
        let create_shell = |exe: &Path| -> windows::core::Result<PROCESS_INFORMATION> {
            let mut command = OsString::from("\"");
            command.push(exe);
            command.push("\" -NoLogo");
            let exe: Vec<_> = exe.as_os_str().encode_wide().chain([0]).collect();
            let mut command: Vec<_> = command.encode_wide().chain([0]).collect();
            let mut pi = PROCESS_INFORMATION::default();
            CreateProcessW(
                PCWSTR(exe.as_ptr()),
                Some(PWSTR(command.as_mut_ptr())),
                None,
                None,
                false,
                EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED,
                None,
                dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
                &si.StartupInfo,
                &mut pi,
            )?;
            Ok(pi)
        };
        // 在登录用户的环境里查找。应用执行别名也可能存在但无法启动，继续试下一个。
        let modern_shell = crate::powershell::pwsh_candidates()
            .find_map(|exe| match create_shell(&exe) {
                Ok(pi) => Some(pi),
                Err(e) => {
                    warn!(path = %exe.display(), "could not start pwsh: {e}");
                    None
                }
            });
        let pi = match modern_shell {
            Some(pi) => pi,
            None => {
                let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
                let exe = PathBuf::from(root).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
                create_shell(&exe).context("CreateProcessW")?
            }
        };
        Ok(Started {
            shell,
            console,
            process: Handle(pi.hProcess),
            thread: Handle(pi.hThread),
            pid: pi.dwProcessId,
            input: in_write,
            output: out_read,
        })
    }
}

/// 结束时连同子进程一起结束的 Job 对象
unsafe fn job() -> Result<Handle> {
    unsafe {
        let job = Handle(CreateJobObjectW(None, PCWSTR::null()).context("CreateJobObjectW")?);
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(
            job.0,
            JobObjectExtendedLimitInformation,
            &limits as *const _ as *const c_void,
            std::mem::size_of_val(&limits) as u32,
        )
        .context("SetInformationJobObject")?;
        Ok(job)
    }
}

/// 放进 Job 对象再恢复（它起的第一个子进程也在里面）；失败时结束它
unsafe fn resume_in(job: &Handle, process: &Handle, thread: Handle) -> Result<()> {
    unsafe {
        if let Err(e) = AssignProcessToJobObject(job.0, process.0) {
            let _ = TerminateProcess(process.0, 1);
            return Err(anyhow::Error::new(e).context("AssignProcessToJobObject"));
        }
        if ResumeThread(thread.0) == u32::MAX {
            let _ = TerminateProcess(process.0, 1);
            return Err(
                anyhow::Error::new(windows::core::Error::from_thread()).context("ResumeThread")
            );
        }
        Ok(())
    }
}

/// 仅当前用户安装：被控端就是登录的用户，直接建伪控制台、启动 PowerShell
unsafe fn spawn_direct(api: &'static ConPtyApi, size: TermSize) -> Result<Pty> {
    unsafe {
        let job = job()?;
        let mut st = start(api, size)?;
        resume_in(&job, &st.process, st.thread)?;
        st.shell.job = Some(job);
        info!(pid = st.pid, "remote terminal shell started");
        pty(st.output, st.input, st.process, Some(st.console), st.shell)
    }
}

/// 管道：我们这一端不能继承，另一端给辅助进程继承
unsafe fn child_pipe(child_reads: bool) -> Result<(Handle, Handle)> {
    unsafe {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: true.into(),
        };
        let (mut read, mut write) = (HANDLE::default(), HANDLE::default());
        CreatePipe(&mut read, &mut write, Some(&sa), 0).context("CreatePipe")?;
        let (read, write) = (Handle(read), Handle(write));
        let (ours, child) = if child_reads {
            (write, read)
        } else {
            (read, write)
        };
        SetHandleInformation(ours.0, HANDLE_FLAG_INHERIT.0, HANDLE_FLAGS(0))
            .context("SetHandleInformation")?;
        Ok((ours, child))
    }
}

/// 服务里的被控端（SYSTEM）：以登录用户的身份启动辅助进程，由它建伪控制台、启动 PowerShell（见 [`run_helper`]）
unsafe fn spawn_helper(size: TermSize, user: &User) -> Result<Pty> {
    unsafe {
        let (input, child_in) = child_pipe(true)?;
        let (output, child_out) = child_pipe(false)?;
        let (resize, child_resize) = child_pipe(true)?;
        // 只让它继承这三个句柄（服务里的其他句柄不给用户的进程）
        let inherit = [child_in.0, child_out.0, child_resize.0];
        let attributes = Attributes::new()?;
        UpdateProcThreadAttribute(
            attributes.list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            Some(inherit.as_ptr().cast()),
            std::mem::size_of_val(&inherit),
            None,
            None,
        )
        .context("UpdateProcThreadAttribute")?;
        let mut desktop = wide("winsta0\\default");
        let mut si = STARTUPINFOEXW::default();
        si.StartupInfo.cb = std::mem::size_of::<STARTUPINFOEXW>() as u32;
        si.lpAttributeList = attributes.list;
        si.StartupInfo.lpDesktop = PWSTR(desktop.as_mut_ptr());
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = child_in.0;
        si.StartupInfo.hStdOutput = child_out.0;

        let exe = std::env::current_exe().context("current_exe")?;
        let mut cmd = wide(&format!(
            "\"{}\" --terminal-host {} {} {}",
            exe.display(),
            size.cols,
            size.rows,
            child_resize.0.0 as usize
        ));
        let job = job()?;
        let mut pi = PROCESS_INFORMATION::default();
        CreateProcessAsUserW(
            Some(user.token.0),
            PCWSTR::null(),
            Some(PWSTR(cmd.as_mut_ptr())),
            None,
            None,
            true,
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_UNICODE_ENVIRONMENT
                | CREATE_SUSPENDED
                | CREATE_NO_WINDOW,
            Some(user.env.0 as *const c_void),
            PCWSTR(user.dir.as_ptr()),
            &si.StartupInfo,
            &mut pi,
        )
        .context("CreateProcessAsUserW")?;
        drop(attributes);
        // 它那一端只留在它那里：它退出时我们读到 EOF
        drop((child_in, child_out, child_resize));
        let process = Handle(pi.hProcess);
        resume_in(&job, &process, Handle(pi.hThread))?;
        let shell = Shell {
            job: Some(job),
            resize: Resize::Helper(Mutex::new(resize)),
        };
        // 它先报告 shell 起没起来：1 字节，0 = 起来了，1 = 失败（后面是原因，直到它退出）
        let mut status = [0u8; 1];
        let mut n = 0u32;
        if ReadFile(output.0, Some(&mut status), Some(&mut n), None).is_err() || n == 0 {
            anyhow::bail!("the terminal helper exited before starting the shell");
        }
        if status[0] != 0 {
            let mut why = Vec::new();
            let mut buf = [0u8; 1024];
            while why.len() < 4096
                && ReadFile(output.0, Some(&mut buf), Some(&mut n), None).is_ok()
                && n > 0
            {
                why.extend_from_slice(&buf[..n as usize]);
            }
            anyhow::bail!(
                "the terminal helper failed: {}",
                String::from_utf8_lossy(&why)
            );
        }
        info!(
            helper = pi.dwProcessId,
            "remote terminal shell started as the signed-in user"
        );
        pty(output, input, process, None, shell)
    }
}

/// 读写线程、等待线程，组成 [`Pty`]。`console`：shell 退出后由等待线程关掉（辅助进程自己关）
fn pty(
    output: Handle,
    input: Handle,
    process: Handle,
    console: Option<Console>,
    shell: Shell,
) -> Result<Pty> {
    let (output_tx, rx) = mpsc::channel(OUTPUT_QUEUE);
    let (tx, input_rx) = mpsc::channel(INPUT_QUEUE);
    let (exited_tx, exited) = oneshot::channel();
    std::thread::Builder::new()
        .name("terminal-read".into())
        .spawn(move || read_output(output, output_tx))
        .context("spawn terminal-read")?;
    std::thread::Builder::new()
        .name("terminal-write".into())
        .spawn(move || write_input(input, input_rx))
        .context("spawn terminal-write")?;
    std::thread::Builder::new()
        .name("terminal-wait".into())
        .spawn(move || wait_exit(process, exited_tx, console))
        .context("spawn terminal-wait")?;
    Ok(Pty {
        output: rx,
        input: tx,
        exited,
        control: Box::new(shell),
    })
}

/// `airhand.exe --terminal-host <列数> <行数> <改大小管道的句柄>`：服务里的被控端以登录用户的身份启动它（见
/// [`spawn_helper`]）。建伪控制台、启动 PowerShell，标准输入写进 shell，shell 的输出写到标准输出，
/// 改大小的管道里每 4 字节一次。先在标准输出写 1 字节报告 shell 起没起来。退出码是 shell 的
pub(crate) fn run_helper(args: &[String]) -> i32 {
    let stdout = match unsafe { GetStdHandle(STD_OUTPUT_HANDLE) } {
        Ok(h) => h,
        Err(_) => return 1,
    };
    match unsafe { helper(args, stdout) } {
        Ok(code) => code as i32,
        Err(e) => {
            let mut msg = vec![1u8];
            msg.extend_from_slice(format!("{e:#}").as_bytes());
            let _ = write_all(stdout, &msg);
            1
        }
    }
}

/// 出错只在报告"起来了"之前返回 `Err`（之后标准输出就是终端的输出了）
unsafe fn helper(args: &[String], stdout: HANDLE) -> Result<u32> {
    unsafe {
        let num = |i: usize| -> Result<usize> {
            args.get(i)
                .and_then(|a| a.parse().ok())
                .context("usage: --terminal-host <cols> <rows> <resize-handle>")
        };
        let size = TermSize {
            cols: num(0)? as u16,
            rows: num(1)? as u16,
        }
        .clamped();
        let resize = Handle(HANDLE(num(2)? as *mut c_void));
        let stdin = Handle(GetStdHandle(STD_INPUT_HANDLE).context("GetStdHandle")?);
        let api = api().context("ConPTY is not available")?;
        let st = start(api, size)?;
        if ResumeThread(st.thread.0) == u32::MAX {
            let _ = TerminateProcess(st.process.0, 1);
            return Err(
                anyhow::Error::new(windows::core::Error::from_thread()).context("ResumeThread")
            );
        }
        drop(st.thread);
        write_all(stdout, &[0]).context("report the shell started")?;
        // 从这里起标准输出归输出线程（出错的报告用不上了）
        let stdout = Handle(stdout);

        let console = st.console.clone();
        std::thread::spawn(move || {
            let mut msg = [0u8; 4];
            while read_exact(&resize, &mut msg) {
                let cols = u16::from_le_bytes([msg[0], msg[1]]);
                let rows = u16::from_le_bytes([msg[2], msg[3]]);
                let _ = console.resize(TermSize { cols, rows }.clamped());
            }
        });
        let shell_input = st.input;
        std::thread::spawn(move || copy(&stdin, &shell_input));
        let shell_output = st.output;
        let out = std::thread::spawn(move || copy(&shell_output, &stdout));

        WaitForSingleObject(st.process.0, INFINITE);
        let mut code = 0u32;
        let _ = GetExitCodeProcess(st.process.0, &mut code);
        // 关掉伪控制台：输出读完后读到 EOF，输出线程随之结束
        st.console.close();
        let _ = out.join();
        drop(st.shell);
        Ok(code)
    }
}

/// 从一个句柄抄到另一个，直到读完或者写不进去
fn copy(from: &Handle, to: &Handle) {
    let mut buf = vec![0u8; MAX_TERMINAL_CHUNK];
    loop {
        let mut n = 0u32;
        match unsafe { ReadFile(from.0, Some(&mut buf[..]), Some(&mut n), None) } {
            Ok(()) if n > 0 => {
                if write_all(to.0, &buf[..n as usize]).is_err() {
                    return;
                }
            }
            _ => return,
        }
    }
}

fn write_all(to: HANDLE, mut data: &[u8]) -> windows::core::Result<()> {
    while !data.is_empty() {
        let mut n = 0u32;
        unsafe { WriteFile(to, Some(data), Some(&mut n), None) }?;
        data = &data[n as usize..];
    }
    Ok(())
}

/// 读满 `buf`；读到 EOF 或出错时返回 false
fn read_exact(from: &Handle, buf: &mut [u8]) -> bool {
    let mut got = 0;
    while got < buf.len() {
        let mut n = 0u32;
        match unsafe { ReadFile(from.0, Some(&mut buf[got..]), Some(&mut n), None) } {
            Ok(()) if n > 0 => got += n as usize,
            _ => return false,
        }
    }
    true
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// 读输出，切成不超过 `MAX_TERMINAL_CHUNK` 的块放进队列（满了就等：背压传到 shell）。
/// 会话不要了（队列的接收端不在了）也接着读、丢掉，直到 EOF：关闭伪控制台时它要等输出读完
fn read_output(pipe: Handle, tx: mpsc::Sender<Bytes>) {
    let mut buf = vec![0u8; MAX_TERMINAL_CHUNK];
    let mut tx = Some(tx);
    loop {
        let mut n = 0u32;
        match unsafe { ReadFile(pipe.0, Some(&mut buf[..]), Some(&mut n), None) } {
            Ok(()) if n > 0 => {
                if let Some(t) = &tx
                    && t.blocking_send(Bytes::copy_from_slice(&buf[..n as usize]))
                        .is_err()
                {
                    tx = None;
                }
            }
            // 伪控制台关了（EOF）
            _ => break,
        }
    }
}

/// 把输入原样写进 shell。会话结束（发送端不在了）或写不进去（shell 已经退出）时结束
fn write_input(pipe: Handle, mut rx: mpsc::Receiver<Bytes>) {
    while let Some(b) = rx.blocking_recv() {
        if write_all(pipe.0, &b).is_err() {
            return;
        }
    }
}

/// 等 shell（或辅助进程）退出（自己退出，或者会话结束时被 Job 结束），报告退出码，
/// 然后关掉伪控制台（读线程随之读到 EOF；辅助进程退出前自己关了）
fn wait_exit(process: Handle, exited: oneshot::Sender<u32>, console: Option<Console>) {
    unsafe {
        WaitForSingleObject(process.0, INFINITE);
        let mut code = 0u32;
        if let Err(e) = GetExitCodeProcess(process.0, &mut code) {
            warn!("can't get the terminal's exit code: {e}");
        }
        let _ = exited.send(code);
    }
    if let Some(console) = console {
        console.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::time::Duration;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    const SIZE: TermSize = TermSize { cols: 80, rows: 24 };

    #[tokio::test]
    #[ignore]
    async fn conpty_runs_a_command_and_reports_exit() {
        let mut pty = open(SIZE).unwrap();
        pty.input
            .send(Bytes::from_static(b"echo airhand-ok\r\nexit 7\r\n"))
            .await
            .unwrap();
        let output = &mut pty.output;
        let collect = async move {
            let mut out = Vec::new();
            while let Some(b) = output.recv().await {
                out.extend_from_slice(&b);
            }
            out
        };
        let out = tokio::time::timeout(Duration::from_secs(30), collect)
            .await
            .unwrap();
        assert!(String::from_utf8_lossy(&out).contains("airhand-ok"));
        assert_eq!(pty.exited.await.unwrap(), 7);
    }

    /// 现在在运行的 ping.exe
    fn pings() -> HashSet<u32> {
        let mut found = HashSet::new();
        unsafe {
            let snap = Handle(CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).unwrap());
            let mut e = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };
            let mut ok = Process32FirstW(snap.0, &mut e).is_ok();
            while ok {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(260);
                let name = String::from_utf16_lossy(&e.szExeFile[..len]);
                if name.eq_ignore_ascii_case("ping.exe") {
                    found.insert(e.th32ProcessID);
                }
                ok = Process32NextW(snap.0, &mut e).is_ok();
            }
        }
        found
    }

    #[tokio::test]
    #[ignore]
    async fn dropping_the_pty_kills_child_processes() {
        let before = pings();
        let pty = open(SIZE).unwrap();
        pty.input
            .send(Bytes::from_static(b"ping -t 127.0.0.1\r\n"))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(3)).await;
        let started: HashSet<u32> = pings().difference(&before).copied().collect();
        assert!(!started.is_empty(), "ping.exe didn't start");
        drop(pty);
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(pings().is_disjoint(&started));
    }
}
