//! Windows 控制台窗口与桌面控制端之间的本机通道。PowerShell 启动窗口，子进程只转发终端输入输出。

use airhand_link::Problem;
use serde::{Deserialize, Serialize};
use tauri::ipc::Channel;

#[derive(Default)]
pub struct Windows {
    #[cfg(windows)]
    sessions: std::sync::Mutex<std::collections::HashMap<String, windows::WindowOutput>>,
}

impl Windows {
    pub fn close_all(&self) {
        #[cfg(windows)]
        self.sessions.lock().unwrap().clear();
    }
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Display {
    Output { data: String },
    Finish { message: Option<String> },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Event {
    Ready { cols: u16, rows: u16 },
    Resize { cols: u16, rows: u16 },
    Input { data: String },
}

#[tauri::command]
pub async fn open_terminal_window(
    state: tauri::State<'_, Windows>,
    id: String,
    title: String,
    connecting: String,
    events: Channel<Event>,
) -> Result<(), Problem> {
    #[cfg(windows)]
    return windows::open(&state, id, title, connecting, events)
        .await
        .map_err(Problem::failed);
    #[cfg(not(windows))]
    {
        let _ = (state, id, title, connecting, events);
        Err(Problem::failed("native terminal requires Windows"))
    }
}

#[tauri::command]
pub fn write_terminal_window(
    state: tauri::State<'_, Windows>,
    id: String,
    display: Display,
) {
    #[cfg(windows)]
    {
        let mut sessions = state.sessions.lock().unwrap();
        if let Some(window) = sessions.get(&id)
            && window.tx.try_send(display).is_err()
        {
            // 窗口接收不动，断开会话，避免继续积压输出。
            sessions.remove(&id);
        }
    }
    #[cfg(not(windows))]
    let _ = (state, id, display);
}

#[cfg(windows)]
pub use windows::run_console;

#[cfg(windows)]
mod windows {
    use super::*;
    use ::windows::Win32::Foundation::HANDLE;
    use ::windows::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO,
        DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS, ENABLE_PROCESSED_OUTPUT,
        ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode,
        GetConsoleScreenBufferInfo, ReadConsoleW, SetConsoleMode, WriteConsoleW,
    };
    use ::windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use ::windows::Win32::System::Threading::CREATE_NEW_CONSOLE;
    use anyhow::{Context, Result, bail};
    use base64::{Engine, engine::general_purpose::STANDARD};
    use std::ffi::OsString;
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::net::{Ipv4Addr, SocketAddrV4};
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle, process::CommandExt};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::{mpsc, oneshot};
    use tracing::warn;

    const START_TIMEOUT: Duration = Duration::from_secs(10);
    const BRIDGE_ENV: &str = "AIRHAND_TERMINAL_BRIDGE";
    const POWERSHELL_PROFILE: &str = "{574e775e-4f2a-5b96-ac1e-a2962a402336}";
    const LAUNCHER: &str = r#"
        $exe = $env:AIRHAND_TERMINAL_EXE
        Remove-Item Env:AIRHAND_TERMINAL_EXE
        $Host.UI.RawUI.WindowTitle = $env:AIRHAND_TERMINAL_TITLE
        Remove-Item Env:AIRHAND_TERMINAL_TITLE
        $p = Start-Process -FilePath $exe -ArgumentList '--terminal-console' -NoNewWindow -Wait -PassThru
        exit $p.ExitCode
    "#;

    pub(super) struct WindowOutput {
        pub tx: mpsc::Sender<Display>,
        // 移除窗口记录时取消转发，包括窗口刚启动、还没接上时。
        _cancel: oneshot::Sender<()>,
    }

    pub async fn open(
        state: &Windows,
        id: String,
        title: String,
        connecting: String,
        events: Channel<Event>,
    ) -> Result<()> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let (tx, rx) = mpsc::channel(128);
        let (cancel, cancelled) = oneshot::channel();
        {
            let mut sessions = state.sessions.lock().unwrap();
            if sessions.contains_key(&id) {
                bail!("terminal window is already open");
            }
            sessions.insert(id.clone(), WindowOutput { tx: tx.clone(), _cancel: cancel });
        }
        let result = tokio::select! {
            result = serve(listener, title, connecting, events, rx) => result,
            _ = cancelled => Ok(()),
        };
        let mut sessions = state.sessions.lock().unwrap();
        if sessions.get(&id).is_some_and(|window| window.tx.same_channel(&tx)) {
            sessions.remove(&id);
        }
        result
    }

    async fn serve(
        listener: TcpListener,
        title: String,
        connecting: String,
        events: Channel<Event>,
        mut display: mpsc::Receiver<Display>,
    ) -> Result<()> {
        let socket = launch_window(&listener, &title).await?;
        drop(listener);
        socket.set_nodelay(true)?;
        let (read, mut write) = socket.into_split();
        let mut incoming = BufReader::new(read).lines();
        send(&mut write, &Display::Output { data: format!("{connecting}\r\n") }).await?;
        loop {
            tokio::select! {
                result = incoming.next_line() => {
                    let Some(line) = result? else { return Ok(()) };
                    events.send(serde_json::from_str(&line)?)?;
                }
                message = display.recv() => {
                    let Some(message) = message else { return Ok(()) };
                    send(&mut write, &message).await?;
                    if matches!(message, Display::Finish { .. }) {
                        return Ok(());
                    }
                }
            }
        }
    }

    async fn launch_window(listener: &TcpListener, title: &str) -> Result<TcpStream> {
        let port = listener.local_addr()?.port();
        let exe = std::env::current_exe()?;
        let command = |path: &Path, token: [u8; 16]| {
            let mut command = Command::new(path);
            command
                .env("AIRHAND_TERMINAL_EXE", &exe)
                .env("AIRHAND_TERMINAL_TITLE", title)
                .env(BRIDGE_ENV, format!("{port}:{}", STANDARD.encode(token)));
            command
        };
        let pwsh: Vec<_> = crate::powershell::pwsh_candidates().collect();
        if let Some(shell) = pwsh.first()
            && !shell.to_string_lossy().contains(';')
            && let Some(app_data) = std::env::var_os("LOCALAPPDATA")
        {
            let terminal = PathBuf::from(app_data).join(r"Microsoft\WindowsApps\wt.exe");
            if terminal.is_file() {
                let token = rand::random();
                // wt 会重新拼接 shell 的参数，用 EncodedCommand 保留脚本里的引号与换行。
                let script: Vec<_> = LAUNCHER.encode_utf16().flat_map(u16::to_le_bytes).collect();
                let launched = command(&terminal, token)
                    .args([
                        "-w", "new", "new-tab", "--profile", POWERSHELL_PROFILE, "--inheritEnvironment",
                    ])
                    .arg(shell)
                    .args(["-NoLogo", "-NoProfile", "-EncodedCommand"])
                    .arg(STANDARD.encode(script))
                    .spawn();
                match launched {
                    Ok(_) => {
                        match tokio::time::timeout(START_TIMEOUT, accept_bridge(listener, token)).await {
                            Ok(socket) => return Ok(socket?),
                            Err(_) => warn!("the Windows Terminal window did not connect"),
                        }
                    }
                    Err(e) => warn!("could not start Windows Terminal: {e}"),
                }
            }
        }

        // 每次启动使用新的令牌，防止上次超时的窗口迟到后接入这次会话。
        let token = rand::random();
        let launch = |shell: &Path| {
            command(shell, token)
                .args(["-NoLogo", "-NoProfile", "-Command", LAUNCHER])
                .creation_flags(CREATE_NEW_CONSOLE.0)
                .spawn()
        };
        let mut process = match pwsh.iter().find_map(|shell| {
            match launch(shell) {
                Ok(process) => Some(process),
                Err(e) => {
                    warn!(path = %shell.display(), "could not open a pwsh window: {e}");
                    None
                }
            }
        }) {
            Some(process) => process,
            None => launch(&windows_powershell()?).context("could not start a PowerShell window")?,
        };
        match tokio::time::timeout(START_TIMEOUT, accept_bridge(listener, token)).await {
            Ok(Ok(socket)) => Ok(socket),
            result => {
                let _ = process.kill();
                Ok(result.context("PowerShell window did not connect")??)
            }
        }
    }

    async fn accept_bridge(listener: &TcpListener, token: [u8; 16]) -> io::Result<TcpStream> {
        loop {
            let (mut socket, _) = listener.accept().await?;
            let mut received = [0; 16];
            if matches!(
                tokio::time::timeout(Duration::from_secs(1), socket.read_exact(&mut received)).await,
                Ok(Ok(_))
            ) && received == token
            {
                return Ok(socket);
            }
        }
    }

    fn windows_powershell() -> Result<PathBuf> {
        let mut directory = [0; 260];
        let len = unsafe { GetSystemDirectoryW(Some(&mut directory)) } as usize;
        if len == 0 || len >= directory.len() {
            bail!("could not locate the Windows system directory");
        }
        Ok(PathBuf::from(OsString::from_wide(&directory[..len]))
            .join("WindowsPowerShell/v1.0/powershell.exe"))
    }

    pub fn run_console() -> i32 {
        // 发布版是 GUI 子系统，调试版通常已经继承了 PowerShell 的控制台。
        let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        match tauri::async_runtime::block_on(console()) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("Airhand terminal: {e:#}");
                1
            }
        }
    }

    async fn console() -> Result<()> {
        let bridge = std::env::var(BRIDGE_ENV)?;
        let (port, token) = bridge.split_once(':').context("invalid terminal bridge")?;
        let token = STANDARD.decode(token)?;
        let output = open_console("CONOUT$")?;
        let input = open_console("CONIN$")?;
        let input_handle = HANDLE(input.as_raw_handle());
        let output_handle = HANDLE(output.as_raw_handle());
        let mut input_mode = CONSOLE_MODE::default();
        let mut output_mode = CONSOLE_MODE::default();
        unsafe {
            GetConsoleMode(input_handle, &mut input_mode)?;
            GetConsoleMode(output_handle, &mut output_mode)?;
            SetConsoleMode(
                output_handle,
                output_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
                    | DISABLE_NEWLINE_AUTO_RETURN,
            )?;
        }
        let result = async {
            unsafe {
                SetConsoleMode(input_handle, ENABLE_EXTENDED_FLAGS | ENABLE_VIRTUAL_TERMINAL_INPUT)?;
            }
            let mut socket =
                TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port.parse()?)).await?;
            socket.set_nodelay(true)?;
            socket.write_all(&token).await?;
            interact(socket, &input, &output).await
        }
        .await;
        unsafe {
            let _ = SetConsoleMode(input_handle, input_mode);
            let _ = SetConsoleMode(output_handle, output_mode);
        }
        result
    }

    fn open_console(name: &str) -> io::Result<File> {
        OpenOptions::new().read(true).write(true).open(name)
    }

    async fn interact(socket: TcpStream, input: &File, output: &File) -> Result<()> {
        let (read, mut write) = socket.into_split();
        let mut display = BufReader::new(read).lines();
        let (mut cols, mut rows) = size(output)?;
        send(&mut write, &Event::Ready { cols, rows }).await?;
        let reader = input.try_clone()?;
        let (tx, mut keystrokes) = mpsc::channel(32);
        std::thread::spawn(move || read_input(&reader, tx));
        let mut resize = tokio::time::interval(Duration::from_millis(100));
        loop {
            tokio::select! {
                result = display.next_line() => {
                    let Some(line) = result? else { return Ok(()) };
                    match serde_json::from_str(&line)? {
                        Display::Output { data } => print(output, &data)?,
                        Display::Finish { message } => {
                            if let Some(message) = message {
                                print(output, "\x1b[?1049l\x1b[0m\x1b[?25h")?;
                                print(output, &message)?;
                                while let Some(data) = keystrokes.recv().await {
                                    if data.contains('\r') { break; }
                                }
                            }
                            return Ok(());
                        }
                    }
                }
                data = keystrokes.recv() => {
                    let Some(data) = data else { return Ok(()) };
                    send(&mut write, &Event::Input { data }).await?;
                }
                _ = resize.tick() => {
                    let current = size(output)?;
                    if current != (cols, rows) {
                        (cols, rows) = current;
                        send(&mut write, &Event::Resize { cols, rows }).await?;
                    }
                }
            }
        }
    }

    fn size(output: &File) -> Result<(u16, u16)> {
        let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
        unsafe { GetConsoleScreenBufferInfo(HANDLE(output.as_raw_handle()), &mut info)? };
        let w = info.srWindow;
        Ok(((w.Right - w.Left + 1) as u16, (w.Bottom - w.Top + 1) as u16))
    }

    fn print(output: &File, text: &str) -> Result<()> {
        let units: Vec<_> = text.encode_utf16().collect();
        unsafe { WriteConsoleW(HANDLE(output.as_raw_handle()), &units, None, None)? };
        Ok(())
    }

    fn read_input(input: &File, tx: mpsc::Sender<String>) {
        let mut units = [0u16; 1024];
        let mut start = 0;
        loop {
            let mut read = 0;
            let result = unsafe {
                ReadConsoleW(
                    HANDLE(input.as_raw_handle()),
                    units[start..].as_mut_ptr().cast(),
                    (units.len() - start) as u32,
                    &mut read,
                    None,
                )
            };
            if result.is_err() || read == 0 {
                break;
            }
            let len = read as usize + start;
            // UTF-16 的一个字符可能分在两次读取里。
            start = usize::from((0xd800..=0xdbff).contains(&units[len - 1]));
            let text = String::from_utf16_lossy(&units[..len - start]);
            if start != 0 {
                units[0] = units[len - 1];
            }
            if !text.is_empty() && tx.blocking_send(text).is_err() {
                break;
            }
        }
    }

    async fn send(
        write: &mut (impl AsyncWriteExt + Unpin),
        message: &impl Serialize,
    ) -> Result<()> {
        let mut line = serde_json::to_vec(message)?;
        line.push(b'\n');
        write.write_all(&line).await?;
        Ok(())
    }
}
