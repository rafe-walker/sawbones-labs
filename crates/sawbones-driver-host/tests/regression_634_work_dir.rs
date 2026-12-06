//! #634: the spawner refuses a work folder that is not a folder. Kept apart
//! from regression_634.rs, whose test changes the process umask.

#![cfg(target_os = "linux")]

use std::path::PathBuf;

use sawbones_driver_host::spawner::check_work_dir;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("saw-634-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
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
