use memorious_core::journal::Journal;
use memorious_core::node::Node;
use tempfile::tempdir;

#[tokio::test]
async fn the_device_that_changed_the_password_reopens_with_it_after_a_peer_synced() {
    let dir = tempdir().unwrap();
    let ra = dir.path().join("a");
    let ja = Journal::init(&ra, "old-pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "old-pw").unwrap();
    let a = Node::spawn(ja).await.unwrap();
    let b = Node::spawn(jb).await.unwrap();
    a.journal().capture_text("one").unwrap();
    b.capture_blob(memorious_core::event::MediaKind::Photo, b"from the other device".to_vec()).await.unwrap();
    b.sync_with(&a.addr()).await.unwrap();
    a.sync_with(&b.addr()).await.unwrap();

    a.journal().rotate_master_password("new-pw").unwrap();
    a.journal().capture_text("two").unwrap();
    assert!(b.sync_with(&a.addr()).await.is_err(), "the door moved with the password: b is shut out until it adopts");
    b.journal().adopt_master_password("new-pw").unwrap();
    b.sync_with(&a.addr()).await.unwrap();
    a.shutdown().await;
    b.shutdown().await;

    match Journal::open(&ra, "new-pw") {
        Ok(_) => {}
        Err(e) => {
            let old = Journal::open(&ra, "old-pw").map(|_| "opens").unwrap_or_else(|e| Box::leak(format!("{e:#}").into_boxed_str()));
            panic!("new password: {e:#}; old password: {old}");
        }
    }
}

#[tokio::test]
async fn a_device_on_the_old_password_reopens_knows_it_is_behind_and_catches_up() {
    let dir = tempdir().unwrap();
    let (ra, rb) = (dir.path().join("a"), dir.path().join("b"));
    let ja = Journal::init(&ra, "old-pw").unwrap();
    let jb = Journal::init_with_secret(&rb, ja.secret(), "old-pw").unwrap();
    let a = Node::spawn(ja).await.unwrap();
    let b = Node::spawn(jb).await.unwrap();
    b.capture_blob(memorious_core::event::MediaKind::Photo, b"b's photo".to_vec()).await.unwrap();
    a.sync_with(&b.addr()).await.unwrap();
    b.sync_with(&a.addr()).await.unwrap();
    assert!(!a.journal().password_stale().unwrap());
    a.journal().rotate_master_password("new-pw").unwrap();
    assert!(!a.journal().password_stale().unwrap(), "the device that changed it is not behind");
    assert!(b.sync_with(&a.addr()).await.is_err(), "the door changed with the password");
    assert!(b.journal().password_stale().unwrap(), "the other device sees the change");
    a.shutdown().await;
    b.shutdown().await;

    let b = Journal::open(&rb, "old-pw").expect("a device that has not caught up still opens with what it has");
    assert!(b.password_stale().unwrap());
    b.adopt_master_password("new-pw").unwrap();
    assert!(!b.password_stale().unwrap());
    drop(b);
    Journal::open(&rb, "new-pw").expect("and with the new one after");
    Journal::open(&ra, "new-pw").expect("the changing device too");
}
