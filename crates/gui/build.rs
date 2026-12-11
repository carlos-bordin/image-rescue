fn main() {
    // Embed a manifest: run elevated (disk access), Common Controls v6.
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{dir}\\app.manifest");
    println!("cargo:rustc-link-arg-bins=/MANIFESTUAC:NO");
}
