use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=assets/windows/astra.manifest");
    println!("cargo:rerun-if-env-changed=ASTRA_EMBED_MANIFEST");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    // `gpui_platform` 0.3.0 enables `gpui/windows-manifest` on Windows (embedding PerMonitorV2,
    // ComCtl32 v6, asInvoker, SegmentHeap via `gpui.lib`). Only embed `astra.manifest` manually
    // when explicitly requested via `ASTRA_EMBED_MANIFEST=1` to avoid MSVC CVT1100 duplicate MANIFEST.
    if env::var_os("ASTRA_EMBED_MANIFEST").is_some() {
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
