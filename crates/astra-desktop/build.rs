use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/windows/astra.manifest");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    // Embed Per-Monitor V2 DPI-awareness & ComCtl32 v6 manifest automatically when linking
    // with MSVC link.exe on Windows (or when explicitly requested via ASTRA_EMBED_MANIFEST=1).
    if cfg!(target_os = "windows") || env::var_os("ASTRA_EMBED_MANIFEST").is_some() {
        let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
        let manifest_path = manifest_dir
            .join("assets")
            .join("windows")
            .join("astra.manifest");
        if manifest_path.exists() {
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!(
                "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
                manifest_path.display()
            );
        }
    }
}
