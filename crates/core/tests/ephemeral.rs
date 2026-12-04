//! Ephemeral shared state: it follows you between peers on an ordinary sync, newest write wins, and it never becomes an event.

use memorious_core::node::{NetConfig, Node};
use memorious_core::Journal;
use serde_json::json;
use tempfile::tempdir;

fn offline(j: &Journal) {
    j.set_net_config(&NetConfig { relay_mode: "disabled".into(), relay_urls: vec![], public_lookup: false, local_discovery: false, ..Default::default() }).unwrap();
}

#[tokio::test]
async fn a_value_written_on_one_peer_reaches_the_other_and_the_newest_write_wins() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let a_heads = a.journal().store.heads().unwrap();

    // written on A (the iPad), and B (the phone) has it after a sync, in either direction
    a.eph_set("canvas.view", json!({ "cx": 120.5, "cy": -40.0, "z": 2.0, "layers": { "pencil": true, "pen": false, "image": true } })).unwrap();
    b.sync_events_with(&a.addr()).await.unwrap();
    let got = b.journal().eph_get("canvas.view").unwrap().expect("B received it");
    assert_eq!(got.value["z"], json!(2.0));
    assert_eq!(got.value["layers"]["pen"], json!(false));
    assert_eq!(got.device, a.journal().device_id());

    // later, B changes it; A learns it on A's next dial (the other direction)
    b.eph_set("canvas.view", json!({ "cx": 0.0, "cy": 0.0, "z": 0.5 })).unwrap();
    a.sync_events_with(&b.addr()).await.unwrap();
    assert_eq!(a.journal().eph_get("canvas.view").unwrap().unwrap().value["z"], json!(0.5));

    // an older write from anywhere does not undo it
    a.journal().eph_merge(vec![memorious_core::ephemeral::EphItem { key: "canvas.view".into(), device: "dev-old".into(), at_ms: 1, value: json!({"z": 9.0}) }]).unwrap();
    assert_eq!(a.journal().eph_get("canvas.view").unwrap().unwrap().value["z"], json!(0.5));

    // none of it is history: no events were appended on A by any of this (only the housekeeping a sync always does)
    let caps = |h: &memorious_core::store::Heads| h.values().sum::<u64>();
    assert!(caps(&a.journal().store.heads().unwrap()) - caps(&a_heads) <= 6, "eph writes are not events");
    assert!(a.journal().store_events_for_test().iter().all(|e| !format!("{:?}", e.payload).contains("canvas.view")));

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn a_stranger_at_the_door_gets_and_gives_nothing() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    ja.set_require_approval(true).unwrap(); // A lets nobody in until accepted
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    a.eph_set("canvas.view", json!({"z": 3.0})).unwrap();
    b.eph_set("canvas.view", json!({"z": 7.0})).unwrap();
    let _ = b.sync_events_with(&a.addr()).await; // knocks
    assert_eq!(a.journal().eph_get("canvas.view").unwrap().unwrap().value["z"], json!(3.0), "a stranger cannot write it");
    assert_eq!(b.journal().eph_get("canvas.view").unwrap().unwrap().value["z"], json!(7.0), "and learns nothing");
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn a_value_reaches_a_peer_that_was_offline_even_after_the_writer_is_gone() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    let jc = Journal::init_with_secret(&dir.path().join("c"), ja.secret(), "pw").unwrap();
    for j in [&ja, &jb, &jc] {
        offline(j);
    }
    let (a, b, c) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap(), Node::spawn(jc).await.unwrap());
    let c_addr = c.addr();

    // A (the phone) changes the view and pushes it to C (the always-on peer). B (the iPad) is not around.
    let written = a.eph_set("canvas.view", json!({ "cx": 10.0, "cy": 20.0, "z": 1.5, "from": "phone" })).unwrap();
    a.sync_events_with(&c_addr).await.unwrap();
    assert_eq!(c.journal().eph_get("canvas.view").unwrap().unwrap().value["from"], json!("phone"), "C holds it for whoever comes next");
    a.shutdown().await; // the phone is gone

    // later B comes online and meets only C: it still gets the phone's view, stamped with the phone's time and device
    b.sync_events_with(&c_addr).await.unwrap();
    let got = b.journal().eph_get("canvas.view").unwrap().expect("B got it through C");
    assert_eq!(got.value["from"], json!("phone"));
    assert_eq!(got.at_ms, written.at_ms);
    assert_eq!(got.device, written.device);

    // B then changes it (its clock, though, is an hour behind the phone's): its write still wins, because it has seen the phone's
    c.journal().eph_merge(vec![memorious_core::ephemeral::EphItem { key: "canvas.view".into(), device: "dev-fast".into(), at_ms: written.at_ms + 3_600_000, value: json!({"from": "fast clock"}) }]).unwrap();
    b.sync_events_with(&c_addr).await.unwrap();
    let mine = b.eph_set("canvas.view", json!({ "from": "ipad" })).unwrap();
    assert!(mine.at_ms > written.at_ms + 3_600_000, "a write after seeing a newer one is newer than it, whatever the clock says");
    c.sync_events_with(&b.addr()).await.unwrap();
    assert_eq!(c.journal().eph_get("canvas.view").unwrap().unwrap().value["from"], json!("ipad"));
    b.shutdown().await;
    c.shutdown().await;
}
