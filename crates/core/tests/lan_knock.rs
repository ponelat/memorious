//! A device that is only on the local network (no relay, no address lookup) must still hear a knock: the invite it makes carries
//! its LAN addresses, a joiner dials them, and the knock lands in `knocks()` to be accepted.

use memorious_core::node::{JournalTicket, NetConfig, Node};
use memorious_core::Journal;
use tempfile::tempdir;

async fn spawn(path: &std::path::Path, secret: Option<[u8; 32]>, cfg: NetConfig) -> Node {
    let j = match secret {
        Some(s) => Journal::init_with_secret(path, s, "pw").unwrap(),
        None => Journal::init(path, "pw").unwrap(),
    };
    j.set_require_approval(true).unwrap(); // the test build leaves the door open otherwise (feature `open-door`)
    j.set_net_config(&cfg).unwrap();
    Node::spawn(j).await.unwrap()
}

async fn knock_over(inviter: NetConfig, joiner: NetConfig) {
    let dir = tempdir().unwrap();
    let a = spawn(&dir.path().join("a"), None, inviter).await;
    let b = spawn(&dir.path().join("b"), Some(a.journal().secret()), joiner).await;

    // the invite, the way the app makes it
    a.dialable_addr().await.unwrap();
    let ticket = JournalTicket::decode(&a.ticket().unwrap()).unwrap();
    let addr = ticket.addr().unwrap();

    let err = b.sync_events_with(&addr).await.unwrap_err();
    assert!(format!("{err:#}").contains("waiting for approval"), "{err:#}");
    let knocks = a.journal().knocks(memorious_core::store::now_ms()).unwrap();
    assert_eq!(knocks.len(), 1, "the knock reached the inviting device");
    assert_eq!(knocks[0].endpoint_id, b.endpoint_id().to_string());
}

#[tokio::test]
async fn a_knock_arrives_when_both_devices_are_local_network_only() {
    knock_over(NetConfig::lan_only(), NetConfig::lan_only()).await;
}

#[tokio::test]
async fn a_knock_arrives_at_a_local_network_only_device_from_one_with_relays_on() {
    knock_over(NetConfig::lan_only(), NetConfig::default()).await;
}

#[tokio::test]
async fn a_knock_arrives_at_a_device_on_relays_from_a_local_network_only_one() {
    knock_over(NetConfig::default(), NetConfig::lan_only()).await;
}

#[tokio::test]
async fn an_invite_says_which_channels_the_inviter_has() {
    let dir = tempdir().unwrap();
    let lan = spawn(&dir.path().join("lan"), None, NetConfig::lan_only()).await;
    lan.dialable_addr().await.unwrap();
    let t = JournalTicket::decode(&lan.ticket_with_relay().await.unwrap()).unwrap();
    assert_eq!(t.channels().unwrap(), (true, false), "a local-network-only device: local addresses, no relay, and no waiting for one");
}
