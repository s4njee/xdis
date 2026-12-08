//! Embeds the git revision as `XDIS_GIT_REV` for the worker fingerprint (plan.md E8.1). A build
//! from a copied source tree (a macOS worker, E11.1) has no `.git`; the coordinator passes its own
//! revision in the `XDIS_GIT_REV` environment variable instead.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn main() {
    println!("cargo:rerun-if-env-changed=XDIS_GIT_REV");
    let rev = std::env::var("XDIS_GIT_REV")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            if let Some(dir) = git(&["rev-parse", "--absolute-git-dir"]) {
                println!("cargo:rerun-if-changed={dir}/HEAD");
                println!("cargo:rerun-if-changed={dir}/refs/heads");
                println!("cargo:rerun-if-changed={dir}/packed-refs");
            }
            git(&["rev-parse", "--short=12", "HEAD"])
        })
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=XDIS_GIT_REV={rev}");
}
