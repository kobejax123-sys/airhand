#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod win;

use serde::Deserialize;
use std::borrow::Cow;
use std::io::{self, Read};
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::platform::run_return::EventLoopExtRunReturn;
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use wry::http::Response;
use wry::{NewWindowResponse, WebContext, WebViewBuilder};

const UI_UNAVAILABLE: i32 = 20;
const UI_CANCELLED: i32 = 2;
const SETUP_PROTOCOL: &str = "airhand-setup";
const SETUP_URL: &str = "http://airhand-setup.localhost/";

fn core_installer() -> Option<&'static [u8]> {
    #[cfg(feature = "embed-installer")]
    return Some(include_bytes!(env!("AIRHAND_CORE_SETUP_PATH")));
    #[cfg(not(feature = "embed-installer"))]
    return None;
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase", rename_all_fields = "camelCase")]
enum UiCommand {
    Ready,
    Drag,
    Minimize,
    Close,
    PickFolder {
        initial: String,
    },
    StartInstall {
        all_users: bool,
        install_dir: String,
        desktop_shortcut: bool,
        install_vdd: bool,
        install_usbip: bool,
    },
    ConfirmUninstall {
        delete_data: bool,
        remove_vdd: bool,
    },
    OpenUninstaller,
    LaunchAndClose,
}

enum AppEvent {
    Ui(UiCommand),
    Installed(Result<PathBuf, String>),
}

fn run_core(args: &str, elevate: bool, hidden: bool) -> Result<i32, String> {
    fn stage(dir: &Path, bytes: &[u8]) -> io::Result<(PathBuf, std::fs::File)> {
        let path = dir.join("Airhand-core-setup.exe");
        std::fs::write(&path, bytes)?;
        // 保持文件可执行，同时阻止其在管理员确认期间被覆盖或替换。
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)?;
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        if contents != bytes {
            return Err(io::Error::other("installer changed while being staged"));
        }
        Ok((path, file))
    }

    let bytes = core_installer().ok_or("安装载荷不可用")?;
    let dir = tempfile::Builder::new()
        .prefix("airhand-setup-")
        .tempdir()
        .map_err(|error| format!("无法创建安装临时目录（{error}）"))?;
    let (path, _file) =
        stage(dir.path(), bytes).map_err(|error| format!("无法释放安装文件（{error}）"))?;
    win::run_and_wait(&path, args, elevate, hidden)
}

fn install(
    all_users: bool,
    install_dir: &str,
    desktop_shortcut: bool,
    install_vdd: bool,
    install_usbip: bool,
) -> Result<PathBuf, String> {
    let dir = win::validate_install_dir(all_users, install_dir)?;
    let mode = if all_users {
        "/AllUsers"
    } else {
        "/CurrentUser"
    };
    let desktop = u8::from(desktop_shortcut);
    let vdd = u8::from(all_users && install_vdd);
    let usbip = if install_usbip { " /USBIP" } else { "" };
    // NSIS 要求 /D= 放在最后且不带引号。
    let args = format!("/S {mode} /AIRHAND_DESKTOP={desktop} /AIRHAND_VDD={vdd}{usbip} /D={dir}");
    match run_core(&args, all_users && !win::is_elevated(), true)? {
        0 => Ok(PathBuf::from(dir)),
        740 => Err("需要管理员权限才能为所有用户安装".into()),
        267 => Err("所选安装路径无效，请重新选择目录".into()),
        code => Err(format!("安装未完成（退出码 {code}）")),
    }
}

fn main() {
    let mut args = std::env::args().skip(1);
    let first = args.next();
    let uninstall_dir = if core_installer().is_none() {
        match (first.as_deref(), args.next()) {
            (Some("--uninstall-options"), Some(dir)) => Some(dir),
            _ => std::process::exit(UI_UNAVAILABLE),
        }
    } else {
        // 保留当前更新器的 /P 入口以及 NSIS 的其他命令行选项。
        if first.is_some() {
            let raw = win::command_tail();
            std::process::exit(run_core(&raw, false, false).unwrap_or(1));
        }
        None
    };

    let code = run_ui(uninstall_dir.as_deref());
    if code == UI_UNAVAILABLE && core_installer().is_some() {
        // WebView2 缺失或页面初始化失败时，打开原生安装界面。
        std::process::exit(run_core("", false, false).unwrap_or(1));
    }
    std::process::exit(code);
}

fn run_ui(uninstall_dir: Option<&str>) -> i32 {
    let state = win::detect_state(uninstall_dir);
    let state_json = serde_json::to_string(&state)
        .expect("serialize setup state")
        .replace('<', "\\u003c");
    let html = include_str!("ui.html")
        .replacen("/* AIRHAND_SETUP_STATE */ null", &state_json, 1)
        .into_bytes();
    let mut event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let Ok(window) = WindowBuilder::new()
        .with_title("Airhand")
        .with_inner_size(LogicalSize::new(560.0, 460.0))
        .with_decorations(false)
        .with_resizable(false)
        .with_visible(false)
        .build(&event_loop)
    else {
        return UI_UNAVAILABLE;
    };

    let hwnd = window.hwnd();
    win::enable_rounded_corners(hwnd);
    if let Some(monitor) = window.current_monitor() {
        let pos = monitor.position();
        let screen = monitor.size();
        let size = window.outer_size();
        window.set_outer_position(PhysicalPosition::new(
            pos.x + (screen.width as i32 - size.width as i32) / 2,
            pos.y + (screen.height as i32 - size.height as i32) / 2,
        ));
    }

    let ipc = proxy.clone();
    let Ok(profile) = tempfile::Builder::new()
        .prefix("airhand-setup-webview-")
        .tempdir()
    else {
        return UI_UNAVAILABLE;
    };
    let mut context = WebContext::new(Some(profile.path().to_path_buf()));
    let Ok(webview) = WebViewBuilder::new_with_web_context(&mut context)
        .with_custom_protocol(SETUP_PROTOCOL.into(), move |_, request| {
            if request.uri().path() == "/" {
                Response::builder()
                    .header("Content-Type", "text/html; charset=utf-8")
                    .body(Cow::Owned(html.clone()))
                    .expect("build setup page response")
            } else {
                Response::builder()
                    .status(404)
                    .body(Cow::Borrowed(&[][..]))
                    .expect("build not-found response")
            }
        })
        .with_url(SETUP_URL)
        .with_background_color((10, 15, 29, 255))
        .with_devtools(false)
        .with_navigation_handler(|url| url == SETUP_URL)
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .with_ipc_handler(move |request| {
            if let Ok(command) = serde_json::from_str(request.body()) {
                let _ = ipc.send_event(AppEvent::Ui(command));
            }
        })
        .build(&window)
    else {
        return UI_UNAVAILABLE;
    };

    let uninstall_options = uninstall_dir.is_some();
    let existing_dir = state.existing_dir.map(PathBuf::from);
    let mut installed_dir = None::<PathBuf>;
    let mut working = false;
    let mut ui_deadline = Some(Instant::now() + Duration::from_secs(8));
    event_loop.run_return(|event, _, control_flow| {
        *control_flow = ui_deadline.map_or(ControlFlow::Wait, ControlFlow::WaitUntil);
        match event {
            Event::UserEvent(AppEvent::Ui(UiCommand::Ready)) => {
                ui_deadline = None;
                window.set_visible(true);
                *control_flow = ControlFlow::Wait;
            }
            Event::NewEvents(_)
                if ui_deadline.is_some_and(|deadline| Instant::now() >= deadline) =>
            {
                *control_flow = ControlFlow::ExitWithCode(UI_UNAVAILABLE);
            }
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            }
            | Event::UserEvent(AppEvent::Ui(UiCommand::Close))
                if !working =>
            {
                *control_flow =
                    ControlFlow::ExitWithCode(if uninstall_options { UI_CANCELLED } else { 0 });
            }
            Event::UserEvent(AppEvent::Ui(UiCommand::Drag)) => {
                let _ = window.drag_window();
            }
            Event::UserEvent(AppEvent::Ui(UiCommand::Minimize)) => window.set_minimized(true),
            Event::UserEvent(AppEvent::Ui(UiCommand::PickFolder { initial })) => {
                let picked = win::pick_folder(hwnd, &initial);
                let json = serde_json::to_string(&picked).expect("serialize folder selection");
                let _ = webview.evaluate_script(&format!("window.__ON_FOLDER_PICKED__({json});"));
            }
            Event::UserEvent(AppEvent::Ui(UiCommand::StartInstall {
                all_users,
                install_dir,
                desktop_shortcut,
                install_vdd,
                install_usbip,
            })) if !working && !uninstall_options => {
                working = true;
                let proxy = proxy.clone();
                std::thread::spawn(move || {
                    let result = install(
                        all_users,
                        &install_dir,
                        desktop_shortcut,
                        install_vdd,
                        install_usbip,
                    );
                    let _ = proxy.send_event(AppEvent::Installed(result));
                });
            }
            Event::UserEvent(AppEvent::Installed(result)) => {
                working = false;
                let payload = match result {
                    Ok(dir) => {
                        installed_dir = Some(dir);
                        serde_json::json!({ "ok": true })
                    }
                    Err(message) => serde_json::json!({ "ok": false, "message": message }),
                };
                let _ = webview.evaluate_script(&format!("window.__ON_JOB_DONE__({payload});"));
            }
            Event::UserEvent(AppEvent::Ui(UiCommand::ConfirmUninstall {
                delete_data,
                remove_vdd,
            })) if uninstall_options => {
                // 10–13 交给 NSIS，退出后 NSIS 才能删除这个界面程序。
                *control_flow = ControlFlow::ExitWithCode(
                    10 + i32::from(delete_data) + 2 * i32::from(remove_vdd),
                );
            }
            Event::UserEvent(AppEvent::Ui(UiCommand::OpenUninstaller)) if !working => {
                if let Some(dir) = &existing_dir {
                    let _ = std::process::Command::new(dir.join("uninstall.exe")).spawn();
                    *control_flow = ControlFlow::Exit;
                }
            }
            Event::UserEvent(AppEvent::Ui(UiCommand::LaunchAndClose)) => {
                if let Some(dir) = &installed_dir {
                    let _ = win::launch_app(&dir.join("airhand.exe"));
                    *control_flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    })
}
