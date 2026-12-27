//! 独立的控制端窗口：WebView 走本机 WebSocket，PowerShell 里的助手走本次窗口专用的命名管道。

use std::fs::File;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::Duration;

use airhand_proto::terminal::TermSize;
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use windows::Win32::Foundation::{HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, CONSOLE_MODE, CONSOLE_SCREEN_BUFFER_INFO,
    DISABLE_NEWLINE_AUTO_RETURN, ENABLE_EXTENDED_FLAGS, ENABLE_PROCESSED_OUTPUT,
    ENABLE_VIRTUAL_TERMINAL_INPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING, ENABLE_WRAP_AT_EOL_OUTPUT,
    GetConsoleMode, GetConsoleScreenBufferInfo, ReadConsoleW, SetConsoleMode, SetConsoleTitleW,
    WriteConsoleW,
};
use windows::Win32::System::Threading::CREATE_NEW_CONSOLE;
use windows::core::w;

const PIPE_ENV: &str = "AIRHAND_TERMINAL_PIPE";
const EXE_ENV: &str = "AIRHAND_TERMINAL_EXE";
/// 放远程终端的 Windows Terminal 窗口名：`-w` 在同名窗口里开新标签，窗口被关了才新建
const WT_WINDOW: &str = "airhand-terminal";

/// PowerShell 单引号字符串里单引号写两遍表示自身
fn ps_quote(text: &str) -> String {
    text.replace('\'', "''")
}

/// 每个标签页里跑的脚本：先把管道名和本程序路径写进环境（复用已存在的窗口时不一定继承本次
/// 进程的环境），再启动助手并等它退出，确保转发期间窗口一直在
fn encoded_script(pipe: &str, exe: &Path) -> String {
    let script = format!(
        "$env:{PIPE_ENV}='{}'; $env:{EXE_ENV}='{}'; $process = Start-Process -FilePath $env:{EXE_ENV} \
         -ArgumentList '--terminal-window' -NoNewWindow -Wait -PassThru; exit $process.ExitCode",
        ps_quote(pipe),
        ps_quote(&exe.to_string_lossy())
    );
    // Windows Terminal 会重新拼接命令行，用 EncodedCommand 保留脚本内容。
    let utf16: Vec<u8> = script.encode_utf16().flat_map(u16::to_le_bytes).collect();
    STANDARD.encode(utf16)
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum FromWindow {
    Ready { size: TermSize },
    Resize { size: TermSize },
    Input { data: String },
    Written { offset: u64 },
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ToWindow {
    Write { data: String, offset: u64 },
    Finish { data: String },
}

fn private_pipe() -> Result<(String, NamedPipeServer)> {
    let name = format!(r"\\.\pipe\airhand-terminal-{:032x}", rand::random::<u128>());
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // 只允许所有者访问，拒绝远程连接；在启动助手前占用这个随机管道名。
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            w!("D:P(A;;GA;;;OW)"),
            SDDL_REVISION_1,
            &mut descriptor,
            None,
        )?;
        let mut attrs = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let pipe = ServerOptions::new()
            .first_pipe_instance(true)
            .reject_remote_clients(true)
            .create_with_security_attributes_raw(
                &name,
                (&mut attrs as *mut SECURITY_ATTRIBUTES).cast(),
            );
        let _ = LocalFree(Some(HLOCAL(descriptor.0)));
        Ok((name, pipe?))
    }
}

async fn launch(
    ws: &mut WebSocketStream<TcpStream>,
) -> Result<Option<(NamedPipeServer, Option<Child>)>> {
    let exe = std::env::current_exe()?;
    let mut shells = crate::powershell::candidates().peekable();
    if let Some((shell, profile)) = shells.peek()
        && !shell.to_string_lossy().contains(';')
        && let Some(app_data) = std::env::var_os("LOCALAPPDATA")
    {
        let terminal = PathBuf::from(app_data).join(r"Microsoft\WindowsApps\wt.exe");
        if terminal.is_file() {
            let (name, pipe) = private_pipe()?;
            let script = encoded_script(&name, &exe);
            let args = ["-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", &script];
            // 和 develop_Jax 一样，沿用控制端 Windows Terminal 的 PowerShell 配置文件。
            let started = Command::new(terminal)
                .args(["-w", WT_WINDOW, "new-tab", "--profile", *profile, "--inheritEnvironment"])
                .arg(shell)
                .args(args)
                .spawn();
            match started {
                Ok(_) => tokio::select! {
                    result = tokio::time::timeout(Duration::from_secs(10), pipe.connect()) => {
                        if let Ok(Ok(())) = result {
                            return Ok(Some((pipe, None)));
                        }
                        tracing::warn!("Windows Terminal did not connect");
                    }
                    _ = ws.next() => return Ok(None),
                },
                Err(e) => tracing::warn!("can't launch Windows Terminal: {e}"),
            }
        }
    }

    // 上一个窗口使用独立管道，迟到时也不会接到这里。
    let (name, pipe) = private_pipe()?;
    let script = encoded_script(&name, &exe);
    let args = ["-NoLogo", "-NoProfile", "-NonInteractive", "-EncodedCommand", &script];
    for (shell, _) in shells {
        let child = Command::new(&shell)
            .args(args)
            .creation_flags(CREATE_NEW_CONSOLE.0)
            .kill_on_drop(true)
            .spawn();
        let mut child = match child {
            Ok(child) => child,
            Err(e) => {
                tracing::warn!(path = %shell.display(), "can't launch PowerShell: {e}");
                continue;
            }
        };
        tokio::select! {
            result = tokio::time::timeout(Duration::from_secs(10), pipe.connect()) => {
                result??;
                return Ok(Some((pipe, Some(child))));
            }
            status = child.wait() => bail!("PowerShell exited before opening the terminal: {}", status?),
            _ = ws.next() => return Ok(None),
        }
    }
    bail!("no usable PowerShell executable")
}

pub async fn serve(mut ws: WebSocketStream<TcpStream>) -> Result<()> {
    let Some((pipe, _child)) = launch(&mut ws).await? else {
        return Ok(());
    };
    let (read, mut write) = tokio::io::split(pipe);
    let mut lines = BufReader::new(read).lines();
    let (mut send, mut recv) = ws.split();
    let from_window = async {
        while let Some(line) = lines.next_line().await? {
            send.send(Message::Text(line.into())).await?;
        }
        Ok(())
    };
    let to_window = async {
        while let Some(message) = recv.next().await {
            match message? {
                Message::Text(text) => {
                    // 只把本机窗口协议交给助手，每条消息占一行。
                    let _: ToWindow = serde_json::from_str(&text)?;
                    if text.as_bytes().contains(&b'\n') {
                        bail!("multiline terminal window message");
                    }
                    write.write_all(text.as_bytes()).await?;
                    write.write_all(b"\n").await?;
                }
                Message::Ping(_) | Message::Pong(_) => {}
                _ => break,
            }
        }
        Ok(())
    };
    tokio::select! {
        result = from_window => result,
        result = to_window => result,
    }
}

struct ConsoleMode(File, CONSOLE_MODE);

impl ConsoleMode {
    fn open(name: &str, mode: CONSOLE_MODE) -> Result<Self> {
        let file = File::options().read(true).write(true).open(name)?;
        let handle = HANDLE(file.as_raw_handle());
        let mut original = CONSOLE_MODE::default();
        unsafe {
            GetConsoleMode(handle, &mut original)?;
            SetConsoleMode(handle, mode)?;
        }
        Ok(Self(file, original))
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }
}

impl Drop for ConsoleMode {
    fn drop(&mut self) {
        let _ = unsafe { SetConsoleMode(self.handle(), self.1) };
    }
}

fn read_console(file: File, tx: mpsc::Sender<String>) -> Result<()> {
    let handle = HANDLE(file.as_raw_handle());
    let mut buf = [0u16; 257];
    let mut pending = 0;
    loop {
        let mut read = 0;
        unsafe { ReadConsoleW(handle, buf[pending..].as_mut_ptr().cast(), 256, &mut read, None)? };
        if read == 0 {
            break;
        }
        let end = pending + read as usize;
        // 补齐跨两次读取的 UTF-16 代理项。
        pending = usize::from((0xd800..=0xdbff).contains(&buf[end - 1]));
        let text = String::from_utf16_lossy(&buf[..end - pending]);
        buf[0] = buf[end - 1];
        if !text.is_empty() && tx.blocking_send(text).is_err() {
            break;
        }
    }
    Ok(())
}

fn write_console(handle: HANDLE, data: &str) -> Result<()> {
    let wide: Vec<_> = data.encode_utf16().collect();
    let mut remaining = wide.as_slice();
    while !remaining.is_empty() {
        let mut written = 0;
        unsafe { WriteConsoleW(handle, remaining, Some(&mut written), None)? };
        anyhow::ensure!(written != 0, "console wrote no output");
        remaining = &remaining[written as usize..];
    }
    Ok(())
}

fn size(output: HANDLE) -> Result<TermSize> {
    let mut info = CONSOLE_SCREEN_BUFFER_INFO::default();
    unsafe { GetConsoleScreenBufferInfo(output, &mut info)? };
    let rect = info.srWindow;
    Ok(TermSize {
        cols: (rect.Right - rect.Left + 1) as u16,
        rows: (rect.Bottom - rect.Top + 1) as u16,
    }.sanitized())
}

async fn send(write: &mut (impl AsyncWrite + Unpin), event: FromWindow) -> Result<()> {
    let mut line = serde_json::to_vec(&event)?;
    line.push(b'\n');
    write.write_all(&line).await?;
    Ok(())
}

async fn run_window() -> Result<()> {
    let name = std::env::var_os(PIPE_ENV).context("missing terminal pipe")?;
    let pipe = ClientOptions::new().open(name)?;
    // 发布版使用 Windows 子系统，要先加入 PowerShell 的控制台。
    let _ = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    let input = ConsoleMode::open("CONIN$", ENABLE_EXTENDED_FLAGS | ENABLE_VIRTUAL_TERMINAL_INPUT)?;
    let output = ConsoleMode::open(
        "CONOUT$",
        ENABLE_PROCESSED_OUTPUT | ENABLE_WRAP_AT_EOL_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING
            | DISABLE_NEWLINE_AUTO_RETURN,
    )?;
    let _ = unsafe { SetConsoleTitleW(w!("Airhand")) };
    let (read, mut write) = tokio::io::split(pipe);
    let mut lines = BufReader::new(read).lines();
    let mut last_size = size(output.handle())?;
    send(&mut write, FromWindow::Ready { size: last_size }).await?;
    let (tx, mut rx) = mpsc::channel(32);
    let reader = input.0.try_clone()?;
    std::thread::Builder::new().name("terminal-input".into()).spawn(move || {
        if let Err(e) = read_console(reader, tx) {
            tracing::debug!("reading console input ended: {e:#}");
        }
    })?;
    let mut resize = tokio::time::interval(Duration::from_millis(100));
    resize.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut finished = false;
    loop {
        tokio::select! {
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                match serde_json::from_str(&line)? {
                    ToWindow::Write { data, offset } => {
                        write_console(output.handle(), &data)?;
                        send(&mut write, FromWindow::Written { offset }).await?;
                    }
                    ToWindow::Finish { data } => {
                        write_console(output.handle(), "\x1b[?1049l\x1b[0m\x1b[?25h")?;
                        write_console(output.handle(), &data)?;
                        finished = true;
                    }
                }
            }
            data = rx.recv() => {
                let Some(data) = data else { break };
                if finished { break; }
                send(&mut write, FromWindow::Input { data }).await?;
            }
            _ = resize.tick(), if !finished => {
                let size = size(output.handle())?;
                if last_size != size {
                    last_size = size;
                    send(&mut write, FromWindow::Resize { size }).await?;
                }
            }
        }
    }
    Ok(())
}

pub fn helper_main() -> i32 {
    match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("creating terminal window runtime")
        .and_then(|runtime| runtime.block_on(run_window()))
    {
        Ok(()) => 0,
        Err(e) => {
            tracing::warn!("terminal window failed: {e:#}");
            1
        }
    }
}
