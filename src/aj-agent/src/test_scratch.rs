//! Scratch space for tests whose work can outlive them.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// What every root's name starts with. `scripts/check-test-scratch.sh`
/// allows this prefix followed by six alphanumeric characters.
const PREFIX: &str = "aj-task-lifetime-";

/// The file in a root that its process holds locked for as long as it lives.
const OWNER: &str = ".owner";

/// This test process's scratch root: a directory under the temp directory
/// that nothing removes while the process lives, so work that outlives its
/// test still has somewhere to write. Each fixture uses a subdirectory of
/// its own.
///
/// The first call also removes the roots that test processes which have
/// ended left behind.
pub fn process_lifetime_root() -> &'static Path {
    // The file is held for its lock and never read.
    static ROOT: OnceLock<(PathBuf, File)> = OnceLock::new();
    let (root, _) = ROOT.get_or_init(|| {
        let temp = std::env::temp_dir();
        remove_abandoned(&temp);
        create(&temp)
    });
    root
}

fn create(temp: &Path) -> (PathBuf, File) {
    loop {
        let name = format!("{PREFIX}{:06x}", rand::random::<u32>() & 0x00ff_ffff);
        let root = temp.join(name);
        match std::fs::create_dir(&root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create the scratch root {}: {error}", root.display()),
        }
        let owner = File::create_new(root.join(OWNER)).expect("create the scratch root's lock");
        owner.lock().expect("lock the scratch root");
        return (root, owner);
    }
}

/// Remove every root in `temp` whose process has ended.
///
/// A root is in use while its owner file is locked. The system drops the
/// lock when the process that took it ends, however it ends, and no later
/// process holds it, so a reused process id cannot make a root look
/// abandoned or in use. A root with no owner file is left alone: its process
/// may be between creating the directory and locking the file.
fn remove_abandoned(temp: &Path) {
    let Ok(entries) = std::fs::read_dir(temp) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(PREFIX) {
            continue;
        }
        let root = entry.path();
        let Ok(owner) = File::open(root.join(OWNER)) else {
            continue;
        };
        // The lock is held across the removal, so no other process removes
        // the same root at the same time. A failure leaves the rest for the
        // next test process.
        if owner.try_lock().is_ok() {
            let _ = std::fs::remove_dir_all(&root);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a root whose owner file exists and is unlocked is removed.
    #[test]
    fn only_a_root_whose_process_has_ended_is_removed() {
        let temp = tempfile::TempDir::new().unwrap();
        let (live, _held) = create(temp.path());
        let (abandoned, held) = create(temp.path());
        std::fs::write(abandoned.join("left-behind"), "x").unwrap();
        drop(held);
        let starting = temp.path().join(format!("{PREFIX}starting"));
        std::fs::create_dir(&starting).unwrap();
        let other = temp.path().join("aj-other");
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join(OWNER), "").unwrap();

        remove_abandoned(temp.path());

        assert!(!abandoned.exists(), "an abandoned root stays");
        assert!(live.join(OWNER).exists(), "a root in use was removed");
        assert!(
            starting.exists(),
            "a root without an owner file was removed"
        );
        assert!(other.exists(), "another directory was removed");
    }
}
