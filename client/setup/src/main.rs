#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod win;

use serde::Deserialize;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tao::dpi::{LogicalSize, PhysicalPosition};
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::windows::WindowExtWindows;
use tao::window::WindowBuilder;
use wry::WebViewBuilder;

const HTML: &str = include_str!("ui.html");

#[cfg(feature = "embed-installer")]
const CORE_INSTALLER: &[u8] = include_bytes!(env!("AIRHAND_CORE_SETUP_PATH"));

#[derive(Debug)]
enum AppEvent {
    DragWindow,
    MinimizeWindow,
    CloseWindow,
    OpenFolderPicker(String),
    LaunchAndClose,
    JobDone {
        ok: bool,
        kind: &'static str,
        message: Option<String>,
        deleted_data: bool,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "camelCase")]
enum UiCommand {
    Drag,
    Minimize,
    Close,
    PickFolder {
        initial: String,
    },
    StartInstall {
        #[serde(rename = "allUsers")]
        all_users: bool,
        #[serde(rename = "installDir")]
        install_dir: String,
        #[serde(rename = "desktopShortcut")]
        desktop_shortcut: bool,
        #[serde(rename = "installVdd")]
        install_vdd: bool,
    },
    StartUninstall {
        #[serde(rename = "deleteData")]
        delete_data: bool,
        #[serde(rename = "removeVdd")]
        remove_vdd: bool,
    },
    LaunchAndClose,
}

fn find_arg_value(args: &[String], flag: &str) -> Option<String> {
    let mut i = 0;
    while i < args.len() {
        if args[i] == flag {
            return args.get(i + 1).cloned();
        }
        i += 1;
    }
    None
}

/// 卸载器位于安装目录内部时，先复制到临时目录再以 `--uninstall-from <目录>` 启动，避免锁住自身无法删除
fn maybe_relocate_uninstaller(args: &[String]) -> Option<i32> {
    #[cfg(feature = "embed-installer")]
    {
        let _ = args;
        return None;
    }

    #[cfg(not(feature = "embed-installer"))]
    {
        if find_arg_value(args, "--uninstall-from").is_some()
            || find_arg_value(args, "--do-uninstall").is_some()
        {
            return None;
        }
        let exe = std::env::current_exe().ok()?;
        let dir = exe.parent()?.to_path_buf();

        // 若通过命令行带 /S 静默卸载（例如脚本或旧包回调），直接复制到临时目录静默卸载
        let is_silent = args.iter().skip(1).any(|a| a.eq_ignore_ascii_case("/S"));
        let tmp = std::env::temp_dir().join(format!("airhand-uninst-{}.exe", std::process::id()));
        if std::fs::copy(&exe, &tmp).is_ok() {
            let flag = if is_silent { "--do-uninstall" } else { "--uninstall-from" };
            let param = format!("{flag} \"{}\"", dir.to_string_lossy());
            if is_silent {
                let code = win::run_and_wait(&tmp, &param, false, true).unwrap_or(1);
                let _ = std::fs::remove_file(&tmp);
                return Some(code);
            }
            if win::spawn_detached(&tmp, &param).is_ok() {
                return Some(0);
            }
        }
        None
    }
}

fn run_install_job(
    proxy: EventLoopProxy<AppEvent>,
    all_users: bool,
    install_dir: String,
    desktop_shortcut: bool,
    install_vdd: bool,
) {
    let valid_dir = match win::validate_install_dir(all_users, &install_dir) {
        Ok(d) => d,
        Err(msg) => {
            let _ = proxy.send_event(AppEvent::JobDone {
                ok: false,
                kind: "install",
                message: Some(msg),
                deleted_data: false,
            });
            return;
        }
    };

    #[cfg(not(feature = "embed-installer"))]
    {
        let _ = (desktop_shortcut, install_vdd, valid_dir);
        let _ = proxy.send_event(AppEvent::JobDone {
            ok: false,
            kind: "install",
            message: Some("当前为独立卸载程序，不包含安装载荷".into()),
            deleted_data: false,
        });
        return;
    }

    #[cfg(feature = "embed-installer")]
    {
        let temp_core =
            std::env::temp_dir().join(format!("airhand-core-{}.exe", std::process::id()));
        if let Err(e) = std::fs::write(&temp_core, CORE_INSTALLER) {
            let _ = proxy.send_event(AppEvent::JobDone {
                ok: false,
                kind: "install",
                message: Some(format!("释放安装文件失败：{e}")),
                deleted_data: false,
            });
            return;
        }

        let mode_flag = if all_users { "/AllUsers" } else { "/CurrentUser" };
        let desk_flag = if desktop_shortcut { "1" } else { "0" };
        let vdd_flag = if all_users && install_vdd { "1" } else { "0" };
        // NSIS 规定 /D= 必须是最后一个参数且不带引号
        let args = format!(
            "/S {mode_flag} /AIRHAND_DESKTOP={desk_flag} /AIRHAND_VDD={vdd_flag} /D={valid_dir}"
        );

        let need_admin = all_users && !win::is_elevated();
        let res = win::run_and_wait(&temp_core, &args, need_admin, true);
        let _ = std::fs::remove_file(&temp_core);

        let (ok, message) = match res {
            Ok(0) => (true, None),
            Ok(740) => (false, Some("需要管理员权限才能为所有用户安装".into())),
            Ok(267) => (false, Some("所选安装路径无效，请重新选择目录".into())),
            Ok(code) => (false, Some(format!("安装未完成（退出码 {code}）"))),
            Err(msg) => (false, Some(msg)),
        };
        let _ = proxy.send_event(AppEvent::JobDone {
            ok,
            kind: "install",
            message,
            deleted_data: false,
        });
    }
}

fn run_uninstall_job(
    proxy: EventLoopProxy<AppEvent>,
    target_dir: String,
    existing_mode: Option<String>,
    delete_data: bool,
    remove_vdd: bool,
) {
    let all_users = existing_mode.as_deref() != Some("currentUser");
    let need_admin = all_users && !win::is_elevated();

    let res = if need_admin {
        match std::env::current_exe() {
            Ok(me) => {
                let del_flag = if delete_data { "1" } else { "0" };
                let vdd_flag = if remove_vdd { "1" } else { "0" };
                let mode_flag = if all_users { "1" } else { "0" };
                let args = format!(
                    "--do-uninstall \"{target_dir}\" --all-users {mode_flag} --delete-data {del_flag} --remove-vdd {vdd_flag}"
                );
                match win::run_and_wait(&me, &args, true, true) {
                    Ok(0) => Ok(()),
                    Ok(code) => Err(format!("卸载未完成（退出码 {code}）")),
                    Err(e) => Err(e),
                }
            }
            Err(e) => Err(format!("无法获取自身路径：{e}")),
        }
    } else {
        win::perform_uninstall(&target_dir, all_users, delete_data, remove_vdd)
    };

    let (ok, message) = match res {
        Ok(()) => (true, None),
        Err(msg) => (false, Some(msg)),
    };
    let _ = proxy.send_event(AppEvent::JobDone {
        ok,
        kind: "uninstall",
        message,
        deleted_data: delete_data,
    });
}

fn center_window(window: &tao::window::Window) {
    if let Some(monitor) = window.current_monitor() {
        let m_pos = monitor.position();
        let m_size = monitor.size();
        let w_size = window.outer_size();
        let x = m_pos.x + (m_size.width as i32 - w_size.width as i32) / 2;
        let y = m_pos.y + (m_size.height as i32 - w_size.height as i32) / 2;
        window.set_outer_position(PhysicalPosition::new(x, y));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(target_dir) = find_arg_value(&args, "--do-uninstall") {
        let detected = win::detect_state(Some(&target_dir));
        let all_users = find_arg_value(&args, "--all-users")
            .map(|v| v != "0")
            .unwrap_or_else(|| detected.existing_mode.as_deref() != Some("currentUser"));
        let delete_data = find_arg_value(&args, "--delete-data").as_deref() == Some("1");
        let remove_vdd = find_arg_value(&args, "--remove-vdd").as_deref() == Some("1");
        let code = match win::perform_uninstall(&target_dir, all_users, delete_data, remove_vdd) {
            Ok(()) => 0,
            Err(_) => 1,
        };
        std::process::exit(code);
    }
    if let Some(code) = maybe_relocate_uninstaller(&args) {
        std::process::exit(code);
    }

    win::prepare_webview2_env();
    let forced_uninstall_dir = find_arg_value(&args, "--uninstall-from");
    let is_temp_uninst = forced_uninstall_dir.is_some();
    let state = win::detect_state(forced_uninstall_dir.as_deref());
    let state_json = serde_json::to_string(&state).unwrap_or_else(|_| "{}".into());

    let event_loop = EventLoopBuilder::<AppEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let window = WindowBuilder::new()
        .with_title("Airhand")
        .with_inner_size(LogicalSize::new(560.0, 420.0))
        .with_decorations(false)
        .with_resizable(false)
        .with_visible(false)
        .build(&event_loop)
        .expect("create setup window");

    let hwnd = window.hwnd();
    win::enable_rounded_corners(hwnd);
    center_window(&window);

    let active_dir = Arc::new(Mutex::new(
        state
            .existing_dir
            .clone()
            .unwrap_or_else(|| state.default_all_users_dir.clone()),
    ));
    let existing_mode = state.existing_mode.clone();

    let ipc_proxy = proxy.clone();
    let ipc_dir = active_dir.clone();
    let init_script = format!(
        "window.addEventListener('DOMContentLoaded', () => window.__INIT_STATE__({state_json}));"
    );

    let webview = WebViewBuilder::new()
        .with_html(HTML)
        .with_background_color((10, 15, 29, 255))
        .with_initialization_script(&init_script)
        .with_ipc_handler(move |req| {
            let Ok(cmd) = serde_json::from_str::<UiCommand>(req.body()) else {
                return;
            };
            match cmd {
                UiCommand::Drag => {
                    let _ = ipc_proxy.send_event(AppEvent::DragWindow);
                }
                UiCommand::Minimize => {
                    let _ = ipc_proxy.send_event(AppEvent::MinimizeWindow);
                }
                UiCommand::Close => {
                    let _ = ipc_proxy.send_event(AppEvent::CloseWindow);
                }
                UiCommand::PickFolder { initial } => {
                    let _ = ipc_proxy.send_event(AppEvent::OpenFolderPicker(initial));
                }
                UiCommand::StartInstall {
                    all_users,
                    install_dir,
                    desktop_shortcut,
                    install_vdd,
                } => {
                    if let Ok(mut g) = ipc_dir.lock() {
                        *g = install_dir.clone();
                    }
                    let p = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        run_install_job(p, all_users, install_dir, desktop_shortcut, install_vdd);
                    });
                }
                UiCommand::StartUninstall {
                    delete_data,
                    remove_vdd,
                } => {
                    let dir = ipc_dir.lock().map(|g| g.clone()).unwrap_or_default();
                    let mode = existing_mode.clone();
                    let p = ipc_proxy.clone();
                    std::thread::spawn(move || {
                        run_uninstall_job(p, dir, mode, delete_data, remove_vdd);
                    });
                }
                UiCommand::LaunchAndClose => {
                    let _ = ipc_proxy.send_event(AppEvent::LaunchAndClose);
                }
            }
        })
        .build(&window)
        .expect("build webview");

    window.set_visible(true);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        match event {
            Event::WindowEvent {
                event: WindowEvent::CloseRequested,
                ..
            } => {
                *control_flow = ControlFlow::Exit;
            }
            Event::UserEvent(ev) => match ev {
                AppEvent::DragWindow => {
                    let _ = window.drag_window();
                }
                AppEvent::MinimizeWindow => {
                    window.set_minimized(true);
                }
                AppEvent::CloseWindow => {
                    *control_flow = ControlFlow::Exit;
                }
                AppEvent::OpenFolderPicker(initial) => {
                    let picked = win::pick_folder(hwnd, &initial);
                    let json = serde_json::to_string(&picked).unwrap_or_else(|_| "null".into());
                    let _ = webview.evaluate_script(&format!("window.__ON_FOLDER_PICKED__({json});"));
                }
                AppEvent::LaunchAndClose => {
                    let dir = active_dir.lock().map(|g| g.clone()).unwrap_or_default();
                    let exe = Path::new(&dir).join("airhand.exe");
                    if exe.exists() {
                        let _ = win::spawn_detached(&exe, "");
                    }
                    *control_flow = ControlFlow::Exit;
                }
                AppEvent::JobDone {
                    ok,
                    kind,
                    message,
                    deleted_data,
                } => {
                    let payload = serde_json::json!({
                        "ok": ok,
                        "kind": kind,
                        "message": message,
                        "deletedData": deleted_data,
                    });
                    let _ = webview.evaluate_script(&format!("window.__ON_JOB_DONE__({payload});"));
                }
            },
            Event::LoopDestroyed if is_temp_uninst => {
                if let Ok(me) = std::env::current_exe() {
                    let cmd = format!(
                        "/c ping -n 2 127.0.0.1 >nul & del /f /q \"{}\"",
                        me.to_string_lossy()
                    );
                    let _ = std::process::Command::new("cmd.exe")
                        .raw_arg(&cmd)
                        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
                        .spawn();
                }
            }
            _ => {}
        }
    });
}
