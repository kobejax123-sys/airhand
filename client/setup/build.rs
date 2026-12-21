fn main() {
    println!("cargo:rerun-if-changed=setup.rc");
    println!("cargo:rerun-if-changed=setup.manifest");
    println!("cargo:rerun-if-changed=../src-tauri/icons/icon.ico");
    println!("cargo:rerun-if-env-changed=AIRHAND_CORE_SETUP");

    if std::env::var_os("CARGO_FEATURE_EMBED_INSTALLER").is_some() {
        let path = std::env::var("AIRHAND_CORE_SETUP")
            .expect("set AIRHAND_CORE_SETUP to the NSIS installer");
        println!("cargo:rerun-if-changed={path}");
        println!("cargo:rustc-env=AIRHAND_CORE_SETUP_PATH={path}");
    }

    let version = env!("CARGO_PKG_VERSION");
    let numbers = format!(
        "{},{},{},0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
    );
    let resource_version = format!("AIRHAND_VERSION=\"{version}\"");
    let numeric_version = format!("AIRHAND_VERSION_NUMBERS={numbers}");
    let macros = [resource_version.as_str(), numeric_version.as_str()];
    embed_resource::compile("setup.rc", macros)
        .manifest_required()
        .expect("compile Windows setup resources");
}
