fn main() {
    println!("cargo:rerun-if-changed=agy-turbo.manifest");
    let is_win = std::env::var_os("CARGO_CFG_WINDOWS").is_some();
    let is_msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if is_win && is_msvc {
        if let Ok(manifest_dir) = std::env::var("CARGO_MANIFEST_DIR") {
            let manifest = std::path::Path::new(&manifest_dir).join("agy-turbo.manifest");
            println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
            println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", manifest.display());
        }
    }
}
