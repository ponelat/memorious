//! Rotating keys = changing the master password. The door is derived from it, so the device that changed it is shut off from every
//! device that has not caught up, with no event carrying a secret. Those devices notice (same name, higher epoch elsewhere), are
//! asked for the new password, and are back in the network once they enter it. A device that is never told stays out.

use memorious_core::node::Node;
use memorious_core::Journal;
use tempfile::tempdir;

#[tokio::test]
async fn rotate_keys_shuts_out_whoever_is_not_told_and_takes_back_whoever_is() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "old").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "old").unwrap();
    let jc = Journal::init_with_secret(&dir.path().join("c"), ja.secret(), "old").unwrap();
    let jd = Journal::init_with_secret(&dir.path().join("d"), ja.secret(), "old").unwrap();
    let (a, b, c, d) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap(), Node::spawn(jc).await.unwrap(), Node::spawn(jd).await.unwrap());
    // Names settle on the smallest one seen; in a star around A that takes two rounds (the first leaves A holding the smallest).
    for _ in 0..2 {
        for n in [&b, &c, &d] {
            n.sync_events_with(&a.addr()).await.unwrap();
        }
    }
    let (old_door, old_name) = (a.journal().door(), a.journal().network_name());
    for n in [&b, &c, &d] {
        assert_eq!(n.journal().network_name(), old_name, "one network, one name");
        assert_eq!(n.journal().door(), old_door);
    }

    a.journal().rotate_master_password("new").unwrap();
    assert_ne!(a.journal().door(), old_door, "the door moved with the password");
    assert_ne!(a.journal().network_name(), old_name, "the network has a new name");
    assert_eq!(a.journal().network_epoch(), 1);
    assert_eq!(a.journal().secret(), b.journal().secret(), "the journal secret is untouched");

    // B has not been told: it is refused, and sees that it has been left behind.
    assert!(!b.journal().password_stale().unwrap());
    assert!(b.sync_events_with(&a.addr()).await.is_err());
    assert!(b.journal().password_stale().unwrap(), "a refused device that sees a higher epoch knows the keys changed");
    assert_eq!(b.journal().network_name(), old_name, "and keeps its own name: nothing from a stranger is believed");

    // The other direction too: A dialling B is refused by B, and B learns it is behind from what A sent.
    assert!(!c.journal().password_stale().unwrap());
    assert!(a.sync_events_with(&c.addr()).await.is_err());
    assert!(c.journal().password_stale().unwrap(), "the device that was dialled finds out as well");

    // B is told the new password. A typo gets nowhere, the right one gets back in, and B takes the network's name.
    b.journal().adopt_master_password("nwe").unwrap();
    assert!(b.sync_events_with(&a.addr()).await.is_err(), "a mistyped password never passes the door");
    b.journal().adopt_master_password("new").unwrap();
    assert!(!b.journal().password_stale().unwrap());
    b.sync_events_with(&a.addr()).await.unwrap();
    assert_eq!(b.journal().network_name(), a.journal().network_name());
    assert_eq!(b.journal().network_epoch(), 1);
    assert_eq!(b.journal().door(), a.journal().door());

    // D is never told: it stays on the old network and cannot get in, from A or from B.
    assert!(d.sync_events_with(&a.addr()).await.is_err());
    assert!(d.sync_events_with(&b.addr()).await.is_err());
    assert_eq!(d.journal().door(), old_door);

    // New entries from here on reach the members and nobody else.
    a.journal().capture_text("after the change").unwrap();
    b.sync_events_with(&a.addr()).await.unwrap();
    let texts = |n: &Node| n.journal().store.all_events().unwrap().iter().filter(|e| matches!(&e.payload, memorious_core::Payload::Text { text } if text == "after the change")).count();
    assert_eq!(texts(&b), 1);
    assert_eq!(texts(&d), 0);

    for n in [a, b, c, d] {
        n.shutdown().await;
    }
}

#[tokio::test]
async fn two_devices_that_joined_at_different_moments_settle_on_one_name() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    assert_ne!(a.journal().network_name(), b.journal().network_name(), "each made its own until they meet");
    b.sync_events_with(&a.addr()).await.unwrap();
    assert_eq!(a.journal().network_name(), b.journal().network_name());
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn rotating_rewraps_roots_not_captures_and_new_captures_are_closed_to_the_old_password() {
    use memorious_core::event::MediaKind;
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "old").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "old").unwrap();
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let before = a.capture_blob(MediaKind::Photo, b"before".to_vec()).await.unwrap();
    let before_hash = before.blob_hash().unwrap().to_string();
    b.sync_with(&a.addr()).await.unwrap();
    assert_eq!(b.blob_bytes(&before_hash).await.unwrap(), b"before");
    let events_before = a.journal().store.all_events().unwrap().len();

    a.journal().rotate_master_password("new").unwrap();
    let events_after = a.journal().store.all_events().unwrap().len();
    // roots event + the password proof; no event per capture
    assert!(events_after - events_before <= 2, "rotation wrote {} events", events_after - events_before);

    let after = a.capture_blob(MediaKind::Photo, b"after".to_vec()).await.unwrap();
    let after_hash = after.blob_hash().unwrap().to_string();
    assert_eq!(a.blob_bytes(&before_hash).await.unwrap(), b"before", "the past is still readable");
    assert_eq!(a.blob_bytes(&after_hash).await.unwrap(), b"after");

    // B adopts the new password, syncs, and reads both: the past through the roots event, the new capture through the new root.
    b.journal().adopt_master_password("new").unwrap();
    b.sync_with(&a.addr()).await.unwrap();
    assert_eq!(b.blob_bytes(&before_hash).await.unwrap(), b"before");
    assert_eq!(b.blob_bytes(&after_hash).await.unwrap(), b"after");
    a.shutdown().await;
    b.shutdown().await;

    // Reopened with the new password, the roots come back from the log.
    let a2 = Journal::open(&dir.path().join("a"), "new").unwrap();
    let env = after.payload.blob_crypto().unwrap().clone();
    assert!(env.root.is_some(), "a capture is wrapped under a content root");
    assert!(a2.unwrap_blob_keys(&env).is_ok());
    // The old password opens the old journal but not the new root: what was captured after the change is closed to it.
    let old_view = Journal::open(&dir.path().join("a"), "old");
    assert!(old_view.is_err(), "the database was re-keyed");
}
