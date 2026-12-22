//! Windows 只向顶层窗口广播显示变化。管理线程要跟随输入桌面，不能一直持有窗口。
use std::sync::mpsc;
use std::thread::{self, JoinHandle};

use anyhow::{Result, ensure};
use tracing::warn;
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, MSG,
    PostThreadMessageW, RegisterClassW, UnregisterClassW, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_QUIT,
    WM_SETTINGCHANGE, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::w;

use super::HUB;

pub(super) struct Listener {
    id: u32,
    thread: Option<JoinHandle<()>>,
}

pub(super) fn start() -> Option<Listener> {
    let (tx, rx) = mpsc::channel();
    let thread = thread::Builder::new()
        .name("airhand-display-changes".into())
        .spawn(move || {
            if let Err(e) = run(tx) {
                warn!("can't listen for display changes: {e:#}");
            }
        })
        .inspect_err(|e| warn!("can't start display listener: {e}"))
        .ok()?;
    // 窗口就绪后再查一次主屏，避免漏掉启动期间的变化。
    Some(Listener {
        id: rx.recv().ok()?,
        thread: Some(thread),
    })
}

impl Drop for Listener {
    fn drop(&mut self) {
        if unsafe { PostThreadMessageW(self.id, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok()
            && let Some(thread) = self.thread.take()
        {
            let _ = thread.join();
        }
    }
}

fn run(ready: mpsc::Sender<u32>) -> Result<()> {
    unsafe {
        let module = HINSTANCE(GetModuleHandleW(None)?.0);
        let name = w!("AirhandDisplayChanges");
        let class = WNDCLASSW {
            hInstance: module,
            lpszClassName: name,
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        };
        ensure!(
            RegisterClassW(&class) != 0,
            "can't register display listener"
        );
        let window = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            name,
            None,
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(module),
            None,
        );
        if let Ok(hwnd) = &window {
            if ready.send(GetCurrentThreadId()).is_ok() {
                let mut msg = MSG::default();
                while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                    DispatchMessageW(&msg);
                }
            }
            let _ = DestroyWindow(*hwnd);
        }
        let _ = UnregisterClassW(name, Some(module));
        window?;
    }
    Ok(())
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if matches!(msg, WM_DISPLAYCHANGE | WM_DPICHANGED | WM_SETTINGCHANGE) {
        HUB.wants.lock().unwrap().poke();
    }
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
