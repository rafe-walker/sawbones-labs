//! #634: the spawner's cgroup folder mode and its work folder check. Its own
//! test file (one process), because the first test sets the umask, which is
//! process wide.

#![cfg(target_os = "linux")]

use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

use sawbones_driver_host::spawner::{check_work_dir, make_group_dir};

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
    std::fs::create_dir(&plain).unwrap();
    rustix::process::umask(before);
    made.unwrap();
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

#[test]
fn regression_634_the_spawner_refuses_a_work_dir_that_is_not_a_folder() {
    let root = scratch("work");
    assert!(check_work_dir(&root).is_ok());
    assert!(check_work_dir(&root.join("missing")).is_err());
    let file = root.join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(check_work_dir(&file).is_err(), "a file is not a folder");
    assert!(check_work_dir(std::path::Path::new("")).is_err());
    let _ = std::fs::remove_dir_all(&root);
}
