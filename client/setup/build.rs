fn main() {
    println!("cargo:rerun-if-changed=setup.rc");
    println!("cargo:rerun-if-changed=setup.manifest");
    println!("cargo:rerun-if-changed=../src-tauri/icons/icon.ico");
    println!("cargo:rerun-if-env-changed=AIRHAND_CORE_SETUP");

    if std::env::var_os("CARGO_FEATURE_EMBED_INSTALLER").is_some() {
        let core_path = std::env::var("AIRHAND_CORE_SETUP").unwrap_or_else(|_| {
            let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
            let ver = env!("CARGO_PKG_VERSION");
            let candidate = manifest.join(format!(
                "../src-tauri/target/release/bundle/nsis/Airhand_{ver}_x64-setup.exe"
            ));
            if candidate.exists() {
                return candidate.to_string_lossy().into_owned();
            }
            // 若版本带自定义后缀或目录里只有一个 setup.exe，兜底查找
            let nsis_dir = manifest.join("../src-tauri/target/release/bundle/nsis");
            if let Ok(entries) = std::fs::read_dir(&nsis_dir) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    if p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.ends_with("-setup.exe"))
                    {
                        return p.to_string_lossy().into_owned();
                    }
                }
            }
            candidate.to_string_lossy().into_owned()
        });
        println!("cargo:rerun-if-changed={core_path}");
        println!("cargo:rustc-env=AIRHAND_CORE_SETUP_PATH={core_path}");
    }

    embed_resource::compile("setup.rc", embed_resource::NONE)
        .manifest_required()
        .ok();
}
