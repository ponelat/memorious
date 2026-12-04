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
    b.sync_with(&a.addr()).await.unwrap();
    a.sync_with(&b.addr()).await.unwrap();

    a.journal().rotate_master_password("new-pw").unwrap();
    a.journal().capture_text("two").unwrap();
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
