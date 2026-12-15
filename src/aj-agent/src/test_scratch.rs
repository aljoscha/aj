//! Scratch space for tests whose work can outlive them.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

const PREFIX: &str = "aj-task-lifetime-";

/// The file in a root that its process holds locked for as long as it lives.
const OWNER: &str = ".owner";
const STARTING: &str = ".starting";

/// This test process's scratch root: a private directory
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
        // The guard owns the whole run. Plain Cargo and editor launches
        // share a checkout-local area instead of searching the system temp dir.
        let base = std::env::var_os("AJ_TEST_RUN_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target"));
        allocate(&base)
    });
    root
}

fn allocate(base: &Path) -> (PathBuf, File) {
    let area = base.join("aj-test-processes");
    std::fs::create_dir_all(&area).expect("create the test process area");
    assert!(!area.is_symlink(), "refusing to collect through a symlink");
    remove_abandoned(&area);
    create(&area)
}

fn create(temp: &Path) -> (PathBuf, File) {
    let (root, owner) = start(temp);
    publish(&root, &owner);
    (root, owner)
}

fn start(temp: &Path) -> (PathBuf, File) {
    loop {
        let name = format!("{PREFIX}{:06x}", rand::random::<u32>() & 0x00ff_ffff);
        let root = temp.join(name);
        match std::fs::create_dir(&root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("create the scratch root {}: {error}", root.display()),
        }
        let owner = File::create_new(root.join(STARTING)).expect("create the scratch root's lock");
        return (root, owner);
    }
}

// A collector must never see an unlocked owner until the process exits.
// Renaming the file preserves the lock on the open handle.
fn publish(root: &Path, owner: &File) {
    owner.lock().expect("lock the scratch root");
    std::fs::rename(root.join(STARTING), root.join(OWNER)).expect("publish the scratch root");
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
        let name = entry.file_name();
        let Some(id) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
            continue;
        };
        if id.len() != 6 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            continue;
        }
        let root = entry.path();
        let marker = root.join(OWNER);
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !marker.symlink_metadata().is_ok_and(|m| m.is_file())
        {
            continue;
        }
        let Ok(owner) = File::open(marker) else {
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

    #[test]
    fn collection_is_confined_to_the_test_process_area() {
        let temp = tempfile::TempDir::new().unwrap();
        let (outside, owner) = create(temp.path());
        drop(owner);
        let (inside, owner) = allocate(temp.path());
        let marker = inside.join("old");
        std::fs::write(&marker, "").unwrap();
        drop(owner);
        let _next = allocate(temp.path());
        assert!(outside.join(OWNER).exists());
        assert!(!marker.exists());
    }

    #[test]
    fn collection_during_startup_cannot_remove_the_new_root() {
        let temp = tempfile::TempDir::new().unwrap();
        let (root, owner) = start(temp.path());
        remove_abandoned(temp.path());
        publish(&root, &owner);
        remove_abandoned(temp.path());
        assert!(root.join(OWNER).is_file());

        drop(owner);
        remove_abandoned(temp.path());
        assert!(!root.exists());
    }

    /// Only a root whose owner file exists and is unlocked is removed.
    #[test]
    fn only_a_root_whose_process_has_ended_is_removed() {
        let temp = tempfile::TempDir::new().unwrap();
        let (live, _held) = create(temp.path());
        let (abandoned, held) = create(temp.path());
        std::fs::write(abandoned.join("left-behind"), "x").unwrap();
        drop(held);
        let (starting, pending) = start(temp.path());
        drop(pending);
        std::fs::remove_file(starting.join(STARTING)).unwrap();
        let other = temp.path().join(format!("{PREFIX}not-a-root"));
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
