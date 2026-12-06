//! #634: the spawner's cgroup folder mode. Its own test file with one test
//! (one process, nothing in parallel), because it sets the umask, which is
//! process wide. The work folder check is in regression_634_work_dir.rs.

#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use sawbones_driver_host::spawner::make_group_dir;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("saw-634-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn regression_634_the_driver_cgroup_folder_is_0700_despite_a_0177_umask() {
    let root = scratch("cgroup");
    // The spawner's own umask, which leaves a new folder at 0600.
    let before = rustix::process::umask(rustix::fs::Mode::from_raw_mode(0o177));
    let dir = root.join("driver-1-0");
    let made = make_group_dir(&dir);
    let plain = root.join("plain");
    let plain_made = std::fs::create_dir(&plain);
    // Restored before any unwrap, so a failure cannot leave it set.
    rustix::process::umask(before);
    made.unwrap();
    plain_made.unwrap();
    assert_eq!(
        std::fs::metadata(&plain).unwrap().permissions().mode() & 0o777,
        0o600,
        "the umask really was 0177: a plain mkdir gives 0600"
    );
    assert_eq!(
        std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    // A second make of the same folder is an error that names the step.
    let again = make_group_dir(&dir).unwrap_err();
    assert!(again.contains("mkdir"), "{again}");
    let _ = std::fs::remove_dir_all(&root);
}
