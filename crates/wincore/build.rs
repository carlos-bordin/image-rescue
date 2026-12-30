//! The commit goes into the session log (`trace`).
fn main() {
    let git = |a: &[&str]| std::process::Command::new("git").args(a).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());
    let commit = git(&["rev-parse", "--short", "HEAD"]).unwrap_or_else(|| "unknown".into());
    let changed = git(&["status", "--porcelain", "--", "..", "../../Cargo.toml", "../../Cargo.lock", "../../.cargo"]).is_some_and(|s| !s.is_empty());
    println!("cargo:rustc-env=IR_COMMIT={commit}{}", if changed { "+" } else { "" });
    // The same files as in tools/make-kit.ps1.
    for f in [".git/logs/HEAD", "Cargo.toml", "Cargo.lock", ".cargo", "crates"] {
        println!("cargo:rerun-if-changed=../../{f}");
    }
}
