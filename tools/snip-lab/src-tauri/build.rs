use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let libmpv = manifest.join("../../../src-tauri/vendor/libmpv");
    println!("cargo:rustc-link-search=native={}", libmpv.display());
    // Put libmpv-2.dll next to the built exe so it loads at runtime.
    if let Ok(profile) = std::env::var("PROFILE") {
        let out = manifest.join("target").join(profile);
        let _ = std::fs::create_dir_all(&out);
        let dll = libmpv.join("libmpv-2.dll");
        let dst = out.join("libmpv-2.dll");
        let stale = match (std::fs::metadata(&dll), std::fs::metadata(&dst)) {
            (Ok(a), Ok(b)) => a.len() != b.len(),
            _ => true,
        };
        if stale {
            let _ = std::fs::copy(&dll, &dst);
        }
    }
    tauri_build::build();
}
