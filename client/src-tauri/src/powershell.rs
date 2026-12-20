use std::path::{Path, PathBuf};

/// 先找 PowerShell 7 的默认安装路径，再查当前用户的 PATH（包括 Microsoft Store 的应用执行别名）。
pub fn pwsh_candidates() -> impl Iterator<Item = PathBuf> {
    let mut candidates: Vec<_> = std::env::var_os("ProgramFiles")
        .iter()
        .map(|dir| Path::new(dir).join(r"PowerShell\7\pwsh.exe"))
        .collect();
    if let Some(path) = std::env::var_os("PATH") {
        candidates.extend(std::env::split_paths(&path).map(|dir| dir.join("pwsh.exe")));
    }
    candidates
        .into_iter()
        .filter(|exe| exe.is_absolute() && exe.is_file())
}
