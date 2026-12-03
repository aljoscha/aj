//! Bake the build's identity into the binary: the cargo version and the git
//! revision of the tree it was built from, as the `AJ_VERSION` variable that
//! `aj_app::VERSION` reads.

use std::process::Command;

fn main() {
    let version = std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION");
    let revision = git(&["rev-parse", "--short=12", "HEAD"])
        .filter(|hash| !hash.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=AJ_VERSION={version} ({revision})");
    watch();
}

fn watch() {
    // Watch Git metadata, not the working tree. Cargo rebuilds dependents
    // whenever this script runs, even if the version string stays the same.
    // The reflog catches commits that move the branch without changing HEAD
    // itself. If the reflog is absent, Cargo reruns the script each time.
    for path in ["HEAD", "logs/HEAD"] {
        if let Some(path) = git(&["rev-parse", "--path-format=absolute", "--git-path", path]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}

/// Trimmed stdout of a git command run in this package, which resolves the
/// repository from linked worktrees as well.
fn git(args: &[&str]) -> Option<String> {
    let dir = std::env::var_os("CARGO_MANIFEST_DIR")?;
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8(output.stdout).ok()?.trim().to_string())
}
