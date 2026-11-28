use serde::Serialize;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_LOCATE_DEVNODE_NORMAL, CM_Locate_DevNodeW, CR_SUCCESS, DIGCF_PRESENT, GUID_DEVCLASS_DISPLAY,
    SP_DEVINFO_DATA, SPDRP_HARDWAREID, SetupDiDestroyDeviceInfoList, SetupDiEnumDeviceInfo,
    SetupDiGetClassDevsW, SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceRegistryPropertyW,
};
use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dwm::{DWMWINDOWATTRIBUTE, DwmSetWindowAttribute};
use windows::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION, TOKEN_QUERY, TokenElevation,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize, IPersistFile, STGM_READ,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, INFINITE, OpenProcessToken, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellLinkW,
    SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify, SHCreateItemFromParsingName,
    SHELLEXECUTEINFOW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, ShellExecuteExW,
    SIGDN_FILESYSPATH, ShellLink,
};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};
use windows::core::{HSTRING, Interface, PCWSTR};
use winreg::RegKey;
use winreg::enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE};

const UNINST_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Uninstall\Airhand";
const MANU_KEY: &str = r"Software\airhand";
const MANU_PRODUCT_KEY: &str = r"Software\airhand\Airhand";
const USER_KEY: &str = r"Software\Airhand";
const VDD_KEY: &str = r"Software\Airhand\VirtualDisplay";
const VDD_HARDWARE_ID: &str = r"Root\MttVDD";
const VDD_INSTANCE: &str = r"ROOT\AIRHANDVIRTUALDISPLAY\0000";
const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const BUNDLE_ID: &str = "app.airhand.client";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallState {
    pub app_version: String,
    pub mode: String, // "install" | "upgrade" | "uninstall"
    pub installed: bool,
    pub installed_version: Option<String>,
    pub existing_mode: Option<String>, // "allUsers" | "currentUser"
    pub existing_dir: Option<String>,
    pub default_all_users_dir: String,
    pub default_current_user_dir: String,
    pub vdd_installed: bool,
    pub vdd_foreign: bool,
    pub is_admin: bool,
}

pub fn to_wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

pub fn default_all_users_dir() -> String {
    let pf = std::env::var("ProgramFiles").unwrap_or_else(|_| r"C:\Program Files".into());
    PathBuf::from(pf).join("Airhand").to_string_lossy().into_owned()
}

pub fn default_current_user_dir() -> String {
    let local = std::env::var("LOCALAPPDATA")
        .unwrap_or_else(|_| r"C:\Users\Default\AppData\Local".into());
    PathBuf::from(local)
        .join("Programs")
        .join("Airhand")
        .to_string_lossy()
        .into_owned()
}

pub fn is_elevated() -> bool {
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut size = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut size,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    }
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches('"').to_string()
}

fn read_existing() -> (Option<String>, Option<String>, Option<String>) {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    if let Ok(k) = hklm.open_subkey(UNINST_KEY) {
        let ver: Option<String> = k.get_value("DisplayVersion").ok();
        let loc: Option<String> = k
            .get_value::<String, _>("InstallLocation")
            .ok()
            .map(|s| unquote(&s))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                hklm.open_subkey(MANU_PRODUCT_KEY)
                    .ok()
                    .and_then(|mk| mk.get_value::<String, _>("").ok())
                    .map(|s| unquote(&s))
            });
        return (Some("allUsers".into()), ver, loc);
    }

    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    if let Ok(k) = hkcu.open_subkey(UNINST_KEY) {
        let ver: Option<String> = k.get_value("DisplayVersion").ok();
        let loc: Option<String> = k
            .get_value::<String, _>("InstallLocation")
            .ok()
            .map(|s| unquote(&s))
            .filter(|s| !s.is_empty())
            .or_else(|| {
                hkcu.open_subkey(USER_KEY)
                    .ok()
                    .and_then(|uk| uk.get_value::<String, _>("UserInstall").ok())
                    .and_then(|p| Path::new(&p).parent().map(|d| d.to_string_lossy().into_owned()))
            });
        return (Some("currentUser".into()), ver, loc);
    }

    (None, None, None)
}

pub fn has_vdd_installed() -> bool {
    let hklm = RegKey::predef(HKEY_LOCAL_MACHINE);
    let Some(instance) = hklm
        .open_subkey(VDD_KEY)
        .ok()
        .and_then(|k| k.get_value::<String, _>("Instance").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    else {
        return false;
    };

    let id = HSTRING::from(instance);
    let mut node = 0u32;
    unsafe { CM_Locate_DevNodeW(&mut node, &id, CM_LOCATE_DEVNODE_NORMAL) == CR_SUCCESS }
}

/// 检查本机是否存在其他程序安装的同类 MttVDD 设备（例如 Sunshine），避免安装或界面误判
pub fn has_foreign_vdd() -> bool {
    unsafe {
        let Ok(set) = SetupDiGetClassDevsW(
            Some(&GUID_DEVCLASS_DISPLAY),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT,
        ) else {
            return false;
        };
        let mut i = 0u32;
        let mut found = false;
        loop {
            let mut data = SP_DEVINFO_DATA {
                cbSize: std::mem::size_of::<SP_DEVINFO_DATA>() as u32,
                ..Default::default()
            };
            if SetupDiEnumDeviceInfo(set, i, &mut data).is_err() {
                break;
            }
            i += 1;

            let mut buf = vec![0u8; 1024];
            let mut needed = 0u32;
            if SetupDiGetDeviceRegistryPropertyW(
                set,
                &data,
                SPDRP_HARDWAREID,
                None,
                Some(&mut buf),
                Some(&mut needed),
            )
            .is_err()
            {
                continue;
            }
            let units: Vec<u16> = buf[..(needed as usize).min(buf.len())]
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            let has_mttvdd = units
                .split(|&c| c == 0)
                .filter(|s| !s.is_empty())
                .map(String::from_utf16_lossy)
                .any(|id| id.eq_ignore_ascii_case(VDD_HARDWARE_ID));
            if !has_mttvdd {
                continue;
            }

            let mut inst_buf = [0u16; 512];
            let mut inst_len = 0u32;
            if SetupDiGetDeviceInstanceIdW(set, &data, Some(&mut inst_buf), Some(&mut inst_len))
                .is_err()
            {
                continue;
            }
            let end = inst_buf.iter().position(|&c| c == 0).unwrap_or(inst_buf.len());
            let inst_id = String::from_utf16_lossy(&inst_buf[..end]);
            if !inst_id.eq_ignore_ascii_case(VDD_INSTANCE) {
                found = true;
                break;
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
        found
    }
}

pub fn detect_state(forced_uninstall_dir: Option<&str>) -> InstallState {
    let (existing_mode, installed_version, mut existing_dir) = read_existing();
    if let Some(dir) = forced_uninstall_dir {
        existing_dir = Some(dir.to_string());
    }
    let installed = existing_mode.is_some() || forced_uninstall_dir.is_some();
    let mode = if forced_uninstall_dir.is_some() {
        "uninstall"
    } else if installed {
        "upgrade"
    } else {
        "install"
    };

    InstallState {
        app_version: env!("CARGO_PKG_VERSION").to_string(),
        mode: mode.to_string(),
        installed,
        installed_version,
        existing_mode,
        existing_dir,
        default_all_users_dir: default_all_users_dir(),
        default_current_user_dir: default_current_user_dir(),
        vdd_installed: has_vdd_installed(),
        vdd_foreign: has_foreign_vdd(),
        is_admin: is_elevated(),
    }
}

fn is_under(path: &Path, base: Option<String>) -> bool {
    let Some(base) = base else {
        return false;
    };
    let p = path.to_string_lossy().replace('/', "\\").to_lowercase();
    let b = base
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase();
    p == b || p.starts_with(&format!("{b}\\"))
}

/// 校验安装路径是否符合系统安全与权限约定（与 hooks.nsh 一致）
pub fn validate_install_dir(all_users: bool, dir: &str) -> Result<String, String> {
    let trimmed = dir.trim().trim_matches('"');
    if trimmed.is_empty() {
        return Err("请选择有效的安装目录".into());
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err("安装路径必须是完整的磁盘路径（例如 C:\\Program Files\\Airhand）".into());
    }

    let pf64 = std::env::var("ProgramFiles").ok();
    let pf86 = std::env::var("ProgramFiles(x86)").ok();
    let win_dir = std::env::var("WINDIR").ok();

    let in_pf = is_under(path, pf64) || is_under(path, pf86);
    let in_win = is_under(path, win_dir);

    if all_users {
        if !in_pf {
            return Err("为所有用户安装时，必须安装在 Program Files 目录下".into());
        }
    } else if in_pf || in_win {
        return Err("仅为当前用户安装时，不能安装在 Program Files 或 Windows 目录下".into());
    }

    Ok(trimmed.to_string())
}

pub fn enable_rounded_corners(hwnd: isize) {
    unsafe {
        // DWMWA_WINDOW_CORNER_PREFERENCE = 33, DWMWCP_ROUND = 2
        let pref: u32 = 2;
        let _ = DwmSetWindowAttribute(
            HWND(hwnd as _),
            DWMWINDOWATTRIBUTE(33),
            &pref as *const _ as *const _,
            std::mem::size_of::<u32>() as u32,
        );
    }
}

pub fn pick_folder(hwnd: isize, initial: &str) -> Option<String> {
    unsafe {
        let init_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let res = (|| -> windows::core::Result<Option<String>> {
            let dialog: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_ALL)?;
            let opts = dialog.GetOptions()?;
            dialog.SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;

            if !initial.is_empty() {
                let candidate = if Path::new(initial).exists() {
                    PathBuf::from(initial)
                } else {
                    Path::new(initial)
                        .parent()
                        .filter(|p| p.exists())
                        .map(Path::to_path_buf)
                        .unwrap_or_default()
                };
                if !candidate.as_os_str().is_empty() {
                    let wide = HSTRING::from(candidate.to_string_lossy().as_ref());
                    if let Ok(item) =
                        SHCreateItemFromParsingName::<_, _, windows::Win32::UI::Shell::IShellItem>(
                            &wide, None,
                        )
                    {
                        let _ = dialog.SetFolder(&item);
                    }
                }
            }

            if dialog.Show(Some(HWND(hwnd as _))).is_err() {
                return Ok(None);
            }
            let item = dialog.GetResult()?;
            let pwstr = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            let selected = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const _));
            Ok(selected)
        })();
        if init_hr.is_ok() {
            CoUninitialize();
        }
        res.ok().flatten()
    }
}

pub fn run_and_wait(exe: &Path, args: &str, elevate: bool, hidden: bool) -> Result<i32, String> {
    let exe_str = exe.to_string_lossy().into_owned();
    let exe_w = to_wide(&exe_str);
    let args_w = to_wide(args);
    let verb_w = elevate.then(|| to_wide("runas"));
    let dir_w = exe.parent().map(|p| to_wide(&p.to_string_lossy()));

    unsafe {
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI,
            lpVerb: verb_w
                .as_ref()
                .map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(args_w.as_ptr()),
            lpDirectory: dir_w
                .as_ref()
                .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            nShow: if hidden { SW_HIDE.0 } else { SW_SHOWNORMAL.0 },
            ..Default::default()
        };

        if ShellExecuteExW(&mut sei).is_err() {
            let err = windows::Win32::Foundation::GetLastError();
            if err == ERROR_CANCELLED {
                return Err("已取消管理员授权".into());
            }
            return Err(format!("无法启动进程（错误码 {}）", err.0));
        }

        if sei.hProcess.is_invalid() {
            return Err("无法获取子进程状态".into());
        }

        let wait_res = WaitForSingleObject(sei.hProcess, INFINITE);
        let mut exit_code = 1u32;
        let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
        let _ = CloseHandle(sei.hProcess);

        if wait_res != WAIT_OBJECT_0 {
            return Err("等待操作完成失败".into());
        }
        Ok(exit_code as i32)
    }
}

pub fn spawn_detached(exe: &Path, args: &str) -> Result<(), String> {
    let exe_str = exe.to_string_lossy().into_owned();
    let exe_w = to_wide(&exe_str);
    let args_w = to_wide(args);
    let dir_w = exe.parent().map(|p| to_wide(&p.to_string_lossy()));

    unsafe {
        let mut sei = SHELLEXECUTEINFOW {
            cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
            fMask: SEE_MASK_FLAG_NO_UI,
            lpFile: PCWSTR(exe_w.as_ptr()),
            lpParameters: PCWSTR(args_w.as_ptr()),
            lpDirectory: dir_w
                .as_ref()
                .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
            nShow: SW_SHOWNORMAL.0,
            ..Default::default()
        };
        ShellExecuteExW(&mut sei).map_err(|e| format!("启动失败：{e}"))?;
        Ok(())
    }
}

fn run_hidden_cmd(exe: &Path, args: &[&str]) -> Option<i32> {
    std::process::Command::new(exe)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .ok()
        .and_then(|s| s.code())
}

fn delete_reg_value(root: winreg::HKEY, subkey: &str, name: &str) {
    let rk = RegKey::predef(root);
    if let Ok(k) = rk.open_subkey_with_flags(subkey, KEY_READ | KEY_WRITE) {
        let _ = k.delete_value(name);
    }
}

fn delete_reg_key_if_empty(root: winreg::HKEY, subkey: &str) {
    let rk = RegKey::predef(root);
    if let Ok(k) = rk.open_subkey_with_flags(subkey, KEY_READ) {
        let has_sub = k.enum_keys().next().is_some();
        let has_val = k.enum_values().next().is_some();
        drop(k);
        if !has_sub && !has_val {
            let _ = rk.delete_subkey(subkey);
        }
    }
}

fn lnk_points_to(lnk: &Path, expected_target: &Path) -> bool {
    unsafe {
        let init_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let matches = (|| -> windows::core::Result<bool> {
            let shell_link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
            let persist: IPersistFile = shell_link.cast()?;
            let wide = HSTRING::from(lnk.to_string_lossy().as_ref());
            persist.Load(&wide, STGM_READ)?;
            let mut buf = [0u16; 1024];
            shell_link.GetPath(&mut buf, std::ptr::null_mut(), 0)?;
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            let target = String::from_utf16_lossy(&buf[..len]);
            Ok(target.eq_ignore_ascii_case(&expected_target.to_string_lossy()))
        })()
        .unwrap_or(false);
        if init_hr.is_ok() {
            CoUninitialize();
        }
        matches
    }
}

fn remove_matching_shortcut(lnk: &Path, target_exe: &Path) {
    if lnk.exists() && lnk_points_to(lnk, target_exe) {
        let _ = std::fs::remove_file(lnk);
    }
}

/// 在本进程（须已具备对应权限）内直接执行完整的 Airhand 卸载流程
pub fn perform_uninstall(
    target_dir: &str,
    all_users: bool,
    delete_data: bool,
    remove_vdd: bool,
) -> Result<(), String> {
    let inst_dir = PathBuf::from(target_dir.trim().trim_matches('"'));
    let exe = inst_dir.join("airhand.exe");

    // 1. 注销系统服务 / 开机启动项并退出托盘
    let uninst_ok = exe.exists() && run_hidden_cmd(&exe, &["--uninstall"]) == Some(0);
    if !uninst_ok {
        if all_users {
            let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let sc = PathBuf::from(sys).join("System32").join("sc.exe");
            let _ = run_hidden_cmd(&sc, &["stop", "Airhand"]);
            std::thread::sleep(std::time::Duration::from_secs(2));
            let _ = run_hidden_cmd(&sc, &["delete", "Airhand"]);
            delete_reg_value(HKEY_LOCAL_MACHINE, RUN_KEY, "Airhand");
        } else {
            delete_reg_value(HKEY_CURRENT_USER, RUN_KEY, "Airhand");
            delete_reg_value(HKEY_CURRENT_USER, USER_KEY, "UserInstall");
        }
    }

    // 2. 移除虚拟显示器驱动（需在删除 vdd\MttVDD.inf 之前执行）
    if remove_vdd && exe.exists() {
        let _ = run_hidden_cmd(&exe, &["--uninstall-vdd"]);
    }

    // 3. 确保托盘和残留进程已完全停止后再删文件
    if exe.exists() {
        let _ = run_hidden_cmd(&exe, &["--stop"]);
        for _ in 0..20 {
            if std::fs::remove_file(&exe).is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        if exe.exists() {
            return Err("无法删除 airhand.exe，请先手动关闭运行中的 Airhand 后重试".into());
        }
    }

    // 4. 删除程序附带文件与自身副本（调用方已在 %TEMP% 运行，因此安装目录内的文件均未锁定）
    let _ = std::fs::remove_dir_all(inst_dir.join("vdd"));
    let _ = std::fs::remove_file(inst_dir.join("uninstall.exe"));
    let _ = std::fs::remove_file(inst_dir.join("airhand-uninstall.exe"));

    // 5. 清理桌面与开始菜单快捷方式
    for env_key in ["PUBLIC", "USERPROFILE"] {
        if let Ok(base) = std::env::var(env_key) {
            remove_matching_shortcut(&PathBuf::from(base).join("Desktop").join("Airhand.lnk"), &exe);
        }
    }
    if let Ok(pd) = std::env::var("ProgramData") {
        remove_matching_shortcut(
            &PathBuf::from(pd)
                .join(r"Microsoft\Windows\Start Menu\Programs\Airhand.lnk"),
            &exe,
        );
    }
    if let Ok(ad) = std::env::var("APPDATA") {
        remove_matching_shortcut(
            &PathBuf::from(ad)
                .join(r"Microsoft\Windows\Start Menu\Programs\Airhand.lnk"),
            &exe,
        );
    }

    // 6. 清理卸载注册表、开机自启记录与无驱动时的 VDD 询问标记
    let root = if all_users {
        HKEY_LOCAL_MACHINE
    } else {
        HKEY_CURRENT_USER
    };
    let _ = RegKey::predef(root).delete_subkey_all(UNINST_KEY);
    delete_reg_value(HKEY_CURRENT_USER, RUN_KEY, "Airhand");
    delete_reg_value(root, STARTUP_APPROVED_KEY, "Airhand");
    delete_reg_key_if_empty(HKEY_CURRENT_USER, USER_KEY);

    if !has_vdd_installed() {
        let _ = RegKey::predef(HKEY_LOCAL_MACHINE).delete_subkey_all(VDD_KEY);
    }
    delete_reg_key_if_empty(HKEY_LOCAL_MACHINE, USER_KEY);

    // 7. 清理防火墙规则与 WebView 临时目录
    let sys = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let netsh = PathBuf::from(sys).join("System32").join("netsh.exe");
    let prog_arg = format!("program={}", exe.to_string_lossy());
    let _ = run_hidden_cmd(&netsh, &["advfirewall", "firewall", "delete", "rule", "name=all", &prog_arg]);

    if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && name.starts_with("airhand-webview-")
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    // 8. 仅当用户明确勾选“删除应用程序数据”时才删除 config.toml 及应用数据目录
    if delete_data {
        let _ = std::fs::remove_file(inst_dir.join("config.toml"));
        let _ = std::fs::remove_file(inst_dir.join("config.toml.tmp"));
        let _ = RegKey::predef(root).delete_subkey_all(MANU_PRODUCT_KEY);
        delete_reg_key_if_empty(root, MANU_KEY);
        delete_reg_value(HKEY_CURRENT_USER, MANU_PRODUCT_KEY, "Installer Language");
        delete_reg_key_if_empty(HKEY_CURRENT_USER, MANU_PRODUCT_KEY);
        delete_reg_key_if_empty(HKEY_CURRENT_USER, MANU_KEY);

        if let Ok(ad) = std::env::var("APPDATA") {
            let _ = std::fs::remove_dir_all(PathBuf::from(ad).join(BUNDLE_ID));
        }
        if let Ok(lad) = std::env::var("LOCALAPPDATA") {
            let _ = std::fs::remove_dir_all(PathBuf::from(lad).join(BUNDLE_ID));
        }
    }

    // 若目录已空则删掉安装目录；若保留了 config.toml 则安全留存
    let _ = std::fs::remove_dir(&inst_dir);
    unsafe {
        SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, None, None);
    }
    Ok(())
}

pub fn prepare_webview2_env() {
    if std::env::var_os("WEBVIEW2_USER_DATA_FOLDER").is_none() {
        let dir = std::env::temp_dir().join("airhand-setup-wv2");
        unsafe {
            std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", dir);
        }
    }
}
