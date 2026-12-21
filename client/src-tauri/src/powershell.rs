use std::path::{Path, PathBuf};

/// 优先 PowerShell 7，再用系统自带的 Windows PowerShell。
pub(crate) fn candidates() -> impl Iterator<Item = (PathBuf, &'static str)> {
    const PWSH_PROFILE: &str = "{574e775e-4f2a-5b96-ac1e-a2962a402336}";
    const WINDOWS_POWERSHELL_PROFILE: &str = "{61c54bbd-c2c6-5271-96e7-009a87ff44bf}";
    let mut pwsh: Vec<_> = std::env::var_os("ProgramFiles")
        .iter()
        .map(|dir| Path::new(dir).join(r"PowerShell\7\pwsh.exe"))
        .collect();
    if let Some(path) = std::env::var_os("PATH") {
        pwsh.extend(std::env::split_paths(&path).map(|dir| dir.join("pwsh.exe")));
    }
    let windows = std::env::var_os("SystemRoot")
        .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
    let legacy = windows.join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    pwsh.into_iter()
        .map(|exe| (exe, PWSH_PROFILE))
        .chain([(legacy, WINDOWS_POWERSHELL_PROFILE)])
        .filter(|(exe, _)| exe.is_absolute() && exe.is_file())
}
