use memorious_core::journal::Journal;
use tempfile::tempdir;

fn fresh(path: &std::path::Path) -> Journal {
    // the creator of a journal: it makes the first content root (a device that only joined has none until it has synced)
    Journal::init(path, "old-pw").unwrap()
}

/// What an iPhone does: change the password, keep using the app, get killed (no clean close), reopen.
#[test]
fn after_a_change_the_new_password_opens_even_when_the_process_was_killed() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("j");
    let j = fresh(&root);
    j.capture_text("one").unwrap();
    j.rotate_master_password("new-pw").unwrap();
    j.capture_text("two").unwrap();
    std::mem::forget(j); // killed: the connection never closes, nothing is checkpointed
    match Journal::open(&root, "new-pw") {
        Ok(j2) => assert_eq!(j2.list().unwrap().len(), 2),
        Err(e) => {
            let old = Journal::open(&root, "old-pw").is_ok();
            panic!("new password fails after kill: {e:#}; old password opens: {old}");
        }
    }
}

#[test]
fn after_a_change_the_new_password_opens_after_a_real_process_kill() {
    if let Ok(root) = std::env::var("ROTATE_CHILD") {
        let j = fresh(std::path::Path::new(&root));
        j.capture_text("one").unwrap();
        j.rotate_master_password("new-pw").unwrap();
        j.capture_text("two").unwrap();
        std::process::abort();
    }
    let dir = tempdir().unwrap();
    let root = dir.path().join("j");
    let me = std::env::current_exe().unwrap();
    let st = std::process::Command::new(me)
        .args(["after_a_change_the_new_password_opens_after_a_real_process_kill", "--exact", "--nocapture"])
        .env("ROTATE_CHILD", &root)
        .status()
        .unwrap();
    assert!(!st.success(), "the child was killed");
    let files: Vec<_> = std::fs::read_dir(&root).unwrap().map(|e| e.unwrap().file_name()).collect();
    match Journal::open(&root, "new-pw") {
        Ok(j2) => assert_eq!(j2.list().unwrap().len(), 2, "files {files:?}"),
        Err(e) => {
            let old = Journal::open(&root, "old-pw").is_ok();
            panic!("new password fails after kill: {e:#}; old password opens: {old}; files {files:?}");
        }
    }
}

#[test]
fn changing_it_twice_and_using_the_app_between_opens_the_last_one() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("j");
    let j = fresh(&root);
    j.capture_text("one").unwrap();
    j.rotate_master_password("second").unwrap();
    j.capture_text("two").unwrap();
    j.rotate_master_password("third").unwrap();
    j.capture_text("three").unwrap();
    drop(j);
    let j = Journal::open(&root, "third").expect("last password opens");
    assert_eq!(j.list().unwrap().len(), 3);
    assert!(!j.prove_password().unwrap(), "nothing from another device to check against");
    drop(j);
    assert!(Journal::open(&root, "old-pw").is_err());
    assert!(Journal::open(&root, "second").is_err());
}
