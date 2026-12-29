fn main() {
    // tauri-build 2.7.x links its Windows resource (`resource.lib`) into binaries only
    // (`rustc-link-arg-bins`), leaving `cargo test --lib` without Common Controls v6 when `muda`
    // pulls in `comctl32!TaskDialogIndirect` (`STATUS_ENTRYPOINT_NOT_FOUND`). On MSVC, embed
    // `windows-app-manifest.xml` via the linker for every target (binaries + unit tests) while
    // `tauri-build` keeps embedding the app icon and version metadata in `lucent.exe`.
    let msvc_windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");

    let windows = if msvc_windows {
        let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("windows-app-manifest.xml");
        println!("cargo:rerun-if-changed={}", manifest.display());
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTUAC:NO");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
        tauri_build::WindowsAttributes::new_without_app_manifest()
    } else {
        tauri_build::WindowsAttributes::new().app_manifest(include_str!("windows-app-manifest.xml"))
    };
    tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows)).expect("run tauri-build");
}
