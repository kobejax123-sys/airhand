//! 导出运行日志：弹出系统文件夹选择框，将本地 `logs` 目录整体复制到用户选择的目录下。

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use airhand_link::Problem;
use serde::Serialize;
use tauri::{AppHandle, Manager};
use tokio::sync::oneshot;
use tracing::info;

use crate::logging::{self, DestCheck, ExportOutcome};

/// 避免连续点击同时弹出多个系统文件夹选择窗口
static BUSY: AtomicBool = AtomicBool::new(false);

struct BusyGuard;

impl Drop for BusyGuard {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::Release);
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ExportLogsResult {
    Exported {
        path: String,
    },
    Cancelled,
    Empty,
    SameDir,
    #[serde(rename_all = "camelCase")]
    Exists {
        dest_parent: String,
        dest_dir: String,
    },
}

/// 从控制台触发：先检查是否有日志，再选目录并在存在同名 `logs` 目录时返回 `Exists` 交由界面弹窗确认
pub async fn from_console(app: AppHandle) -> Result<ExportLogsResult, Problem> {
    run_pick_and_export(&app).await.map_err(Problem::failed)
}

/// 用户在确认弹窗里同意覆盖后，直接导出到已选目录
pub async fn export_to(dest_parent: PathBuf) -> Result<ExportLogsResult, Problem> {
    if BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(ExportLogsResult::Cancelled);
    }
    let _guard = BusyGuard;

    finish_export(dest_parent).await.map_err(Problem::failed)
}

async fn run_pick_and_export(app: &AppHandle) -> anyhow::Result<ExportLogsResult> {
    if BUSY
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(ExportLogsResult::Cancelled);
    }
    let _guard = BusyGuard;

    if !tokio::task::spawn_blocking(logging::has_logs).await? {
        return Ok(ExportLogsResult::Empty);
    }

    let Some(dest_parent) = pick_folder(app).await? else {
        return Ok(ExportLogsResult::Cancelled);
    };

    let check_parent = dest_parent.clone();
    match tokio::task::spawn_blocking(move || logging::inspect_dest(&check_parent)).await?? {
        DestCheck::SameDir => return Ok(ExportLogsResult::SameDir),
        DestCheck::Exists => {
            let dest_dir = dest_parent.join("logs");
            return Ok(ExportLogsResult::Exists {
                dest_parent: dest_parent.to_string_lossy().into_owned(),
                dest_dir: dest_dir.to_string_lossy().into_owned(),
            });
        }
        DestCheck::Ok => {}
    }

    finish_export(dest_parent).await
}

async fn finish_export(dest_parent: PathBuf) -> anyhow::Result<ExportLogsResult> {
    let outcome = tokio::task::spawn_blocking(move || logging::export_all(&dest_parent)).await??;
    Ok(match outcome {
        ExportOutcome::Exported { dest_dir, files } => {
            info!(path = %dest_dir.display(), files, "logs exported");
            ExportLogsResult::Exported {
                path: dest_dir.to_string_lossy().into_owned(),
            }
        }
        ExportOutcome::Empty => ExportLogsResult::Empty,
        ExportOutcome::SameDir => ExportLogsResult::SameDir,
    })
}

async fn pick_folder(app: &AppHandle) -> anyhow::Result<Option<PathBuf>> {
    let (tx, rx) = oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = tx.send(pick_folder_on_main(&handle));
    })
    .map_err(|e| anyhow::anyhow!("{e}"))?;
    rx.await
        .map_err(|_| anyhow::anyhow!("folder picker cancelled"))?
}

#[cfg(windows)]
fn pick_folder_on_main(app: &AppHandle) -> anyhow::Result<Option<PathBuf>> {
    use windows::Win32::Foundation::{ERROR_CANCELLED, HWND};
    use windows::Win32::System::Com::{
        CLSCTX_ALL, COINIT, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
        CoInitializeEx, CoTaskMemFree, CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        FILEOPENDIALOGOPTIONS, FOS_FORCEFILESYSTEM, FOS_PATHMUSTEXIST, FOS_PICKFOLDERS,
        FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
    };
    use windows::core::{HRESULT, HSTRING};

    const RPC_E_CHANGED_MODE: HRESULT = HRESULT(0x80010106_u32 as _);

    fn show_dialog(owner: Option<HWND>, title: &str) -> anyhow::Result<Option<PathBuf>> {
        unsafe {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)?;
            let opts = dialog.GetOptions()?;
            dialog.SetOptions(FILEOPENDIALOGOPTIONS(
                opts.0 | FOS_PICKFOLDERS.0 | FOS_FORCEFILESYSTEM.0 | FOS_PATHMUSTEXIST.0,
            ))?;
            dialog.SetTitle(&HSTRING::from(title))?;
            match dialog.Show(owner) {
                Ok(()) => {
                    let item = dialog.GetResult()?;
                    let p = item.GetDisplayName(SIGDN_FILESYSPATH)?;
                    let s = p.to_string();
                    CoTaskMemFree(Some(p.0 as *const _));
                    Ok(Some(PathBuf::from(s?)))
                }
                Err(e) if e.code() == HRESULT::from_win32(ERROR_CANCELLED.0) => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
    }

    fn run_sta(
        owner: Option<HWND>,
        title: &str,
        allow_fallback: bool,
    ) -> anyhow::Result<Option<PathBuf>> {
        let flags = COINIT(COINIT_APARTMENTTHREADED.0 | COINIT_DISABLE_OLE1DDE.0);
        let hr = unsafe { CoInitializeEx(None, flags) };
        if hr == RPC_E_CHANGED_MODE && allow_fallback {
            // 主线程若已被初始化为 MTA，改在独立 STA 线程里打开系统选择框
            let title = title.to_owned();
            return std::thread::spawn(move || run_sta(None, &title, false))
                .join()
                .map_err(|_| anyhow::anyhow!("folder dialog thread panicked"))?;
        }
        if !hr.is_ok() {
            return Err(windows::core::Error::from(hr).into());
        }
        struct ComGuard;
        impl Drop for ComGuard {
            fn drop(&mut self) {
                unsafe { CoUninitialize() };
            }
        }
        let _guard = ComGuard;
        show_dialog(owner, title)
    }

    let owner = app
        .get_webview_window(crate::CONSOLE)
        .filter(|w| w.is_visible().unwrap_or(false))
        .and_then(|w| w.hwnd().ok());
    let title = tr!("选择日志导出目录", "Choose log export folder");
    run_sta(owner, &title, true)
}

#[cfg(target_os = "macos")]
fn pick_folder_on_main(_app: &AppHandle) -> anyhow::Result<Option<PathBuf>> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSModalResponseOK, NSOpenPanel};
    use objc2_foundation::{NSString, NSURL};

    let Some(mtm) = MainThreadMarker::new() else {
        anyhow::bail!("not on main thread");
    };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setCanCreateDirectories(true);
    panel.setAllowsMultipleSelection(false);
    if let Some(desktop) = dirs::desktop_dir().filter(|p| p.is_dir()) {
        let url = NSURL::fileURLWithPath(&NSString::from_str(&desktop.to_string_lossy()));
        panel.setDirectoryURL(Some(&url));
    }
    panel.setMessage(Some(&NSString::from_str(&tr!(
        "选择导出日志的目标目录（将在所选目录内生成 logs 文件夹）。",
        "Choose a folder to export logs to (a logs folder will be created inside)."
    ))));
    panel.setPrompt(Some(&NSString::from_str(&tr!("导出", "Export"))));
    crate::tray::front_panel(mtm, &panel);
    let dest = (panel.runModal() == NSModalResponseOK)
        .then(|| panel.URL().and_then(|u| u.to_file_path()))
        .flatten();
    Ok(dest)
}

#[cfg(target_os = "linux")]
fn pick_folder_on_main(app: &AppHandle) -> anyhow::Result<Option<PathBuf>> {
    use gtk::prelude::*;

    let parent = app
        .get_webview_window(crate::CONSOLE)
        .and_then(|w| w.gtk_window().ok());
    let title = tr!("选择日志导出目录", "Choose log export folder");
    let accept = tr!("导出", "Export");
    let cancel = tr!("取消", "Cancel");
    let dialog = gtk::FileChooserNative::new(
        Some(&title),
        parent.as_ref(),
        gtk::FileChooserAction::SelectFolder,
        Some(&accept),
        Some(&cancel),
    );
    dialog.set_create_folders(true);
    dialog.set_modal(true);
    if let Some(desktop) = dirs::desktop_dir().filter(|p| p.is_dir()) {
        let _ = dialog.set_current_folder(&desktop);
    }
    let resp = dialog.run();
    let picked = (resp == gtk::ResponseType::Accept)
        .then(|| dialog.filename())
        .flatten();
    dialog.destroy();
    Ok(picked)
}
