//! How a peer reaches another: the channel ladder, the cache of addresses that worked, and the verbose probe for the debug screen.

use memorious_core::node::{NetConfig, Node};
use memorious_core::Journal;
use tempfile::tempdir;

fn offline(j: &Journal) {
    j.set_net_config(&NetConfig { relay_mode: "disabled".into(), relay_urls: vec![], public_lookup: false, local_discovery: false, ..Default::default() }).unwrap();
}

#[tokio::test]
async fn a_dial_records_which_channel_won_and_an_address_that_worked_is_remembered() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let b_id = b.endpoint_id().to_string();

    assert!(a.journal().addr_cache(&b_id).is_empty());
    a.sync_events_with(&b.addr()).await.unwrap();

    let report = a.last_connect(&b_id).expect("a dial leaves a report");
    assert_eq!(report.winner.as_deref(), Some("given"), "the address handed in is the first channel tried");
    assert!(report.attempts.iter().any(|x| x.channel == "auto"), "every channel is on the report, even those not needed");
    assert!(report.attempts.iter().filter(|x| x.ok).count() == 1);

    let cache = a.journal().addr_cache(&b_id);
    assert_eq!(cache.len(), 1, "what worked is remembered");
    assert_eq!(cache[0].channel, "given");

    // next time the remembered address is a channel of its own, and the caller's address is not repeated under another name
    a.sync_events_with(&b.addr()).await.unwrap();
    let again = a.last_connect(&b_id).unwrap();
    let names: Vec<&str> = again.attempts.iter().map(|x| x.channel.as_str()).collect();
    assert_eq!(names.iter().filter(|n| **n == "given").count(), 1);
    // the path iroh settled on may differ from the one dialled (a direct path found after a relay one), but never piles up
    assert!((1..=2).contains(&a.journal().addr_cache(&b_id).len()), "{:?}", a.journal().addr_cache(&b_id));

    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn the_probe_names_what_each_channel_found_and_what_reached_the_peer() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let b_id = b.endpoint_id().to_string();
    a.sync_events_with(&b.addr()).await.unwrap();

    let p = a.probe_peer(&b_id).await.unwrap();
    assert!(p.channels.iter().any(|c| c.ok), "something reaches a live peer: {p:#?}");
    assert!(p.summary.starts_with("Reachable by"), "{}", p.summary);
    let lan = p.channels.iter().find(|c| c.channel == "lan").expect("the lan row is always listed");
    assert!(!lan.ok && lan.outcome.contains("off"), "local discovery is off in this journal: {lan:?}");
    let text = p.to_text();
    assert!(text.contains("Channels, tried one at a time"));
    assert!(text.contains("On file for the peer"));

    // the peer goes away: no channel reaches it, and the report says so instead of hanging
    b.shutdown().await;
    let gone = a.probe_peer(&b_id).await.unwrap();
    assert!(gone.channels.iter().all(|c| !c.ok));
    assert!(gone.summary.starts_with("No channel reached"));
    a.shutdown().await;
}

#[test]
fn the_default_relay_is_ours_alone() {
    let map = memorious_core::node::default_relay_map().unwrap();
    let urls: Vec<String> = map.urls::<Vec<_>>().iter().map(|u| u.to_string()).collect();
    assert_eq!(urls.len(), 1, "{urls:?}");
    assert!(urls[0].starts_with("https://relay.memorious.app"), "{urls:?}");
}

/// No third party is ever contacted: whatever an older build or a client asked for, n0's relays and its DNS/pkarr address lookup
/// read back as off, and the relays in use are Memorious's and the owner's own.
#[tokio::test]
async fn no_third_party_relay_or_lookup_survives_in_any_config() {
    let dir = tempdir().unwrap();
    let j = Journal::init(&dir.path().join("j"), "pw").unwrap();
    let ask = NetConfig { relay_mode: "n0".into(), relay_urls: vec![], public_lookup: true, local_discovery: true, use_n0: true, ..Default::default() };
    j.set_net_config(&ask).unwrap();
    let read = j.net_config();
    assert!(read.use_memorious && !read.use_n0 && !read.public_lookup, "{read:?}");
    assert_eq!(read.relay_urls_in_use(), vec!["https://relay.memorious.app".to_string()]);
    assert!(NetConfig::default().relay_urls_in_use().iter().all(|u| u.contains("memorious.app")));
    assert!(!NetConfig::default().public_lookup && !NetConfig::default().use_n0);
    assert_eq!(NetConfig::default().relay_mode, "default");
}

fn direct_strings(n: &Node) -> Vec<String> {
    n.addr().ip_addrs().filter(|a| !a.ip().is_loopback()).map(|a| a.to_string()).collect()
}

#[tokio::test]
async fn a_peer_announced_on_the_network_is_dialled_by_its_announcement() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let direct = direct_strings(&b);
    if direct.is_empty() {
        eprintln!("no non-loopback address on this host; skipping");
        return;
    }
    // what the system Bonjour browser would hand over for B
    a.lan_found(&b.endpoint_id().to_string(), &direct);
    assert_eq!(a.lan_peers().len(), 1);

    // A has nothing but B's id: no ticket address, nothing stored. The announcement is the way in.
    a.sync_events_with(&iroh::EndpointAddr::new(b.endpoint_id())).await.unwrap();
    let report = a.last_connect(&b.endpoint_id().to_string()).unwrap();
    assert_eq!(report.winner.as_deref(), Some("bonjour"), "{report:#?}");

    // and a peer that is no longer announced is not offered
    a.lan_lost(&b.endpoint_id().to_string());
    assert!(a.lan_peers().is_empty());
    // announcing ourselves, or a loopback address, or garbage, is ignored
    a.lan_found(&a.endpoint_id().to_string(), &direct);
    a.lan_found(&b.endpoint_id().to_string(), &["127.0.0.1:9".into(), "not an address".into()]);
    assert!(a.lan_peers().is_empty());
    let ad = a.lan_advertisement().unwrap();
    assert_eq!(ad.service, "_memorious._udp");
    assert_eq!(ad.txt["id"], a.endpoint_id().to_string());
    assert!(ad.port > 0 && ad.instance.starts_with("m-"));

    a.shutdown().await;
    b.shutdown().await;
}

/// Two nodes on this machine find each other with real DNS-SD (multicast). Needs a network with multicast, so it only runs on request:
/// `cargo test -p memorious-core --test connect -- --ignored`.
#[tokio::test]
#[ignore]
async fn two_nodes_find_each_other_by_dns_sd() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    for j in [&ja, &jb] {
        j.set_net_config(&NetConfig { relay_mode: "disabled".into(), relay_urls: vec![], public_lookup: false, local_discovery: true, ..Default::default() }).unwrap();
    }
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let (a_id, b_id) = (a.endpoint_id().to_string(), b.endpoint_id().to_string());
    let mut found = false;
    for _ in 0..60 {
        if a.lan_peers().iter().any(|(id, via)| *id == b_id && *via == "dns-sd") && b.lan_peers().iter().any(|(id, _)| *id == a_id) {
            found = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    assert!(found, "a: {:?} b: {:?}", a.lan_peers(), b.lan_peers());
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn the_probe_always_lists_bonjour_and_lan_with_the_reason_when_there_is_nothing_to_dial() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let b_id = b.endpoint_id().to_string();
    a.sync_events_with(&b.addr()).await.unwrap();
    a.lan_status("advertising m-test on port 1; browsing for _memorious._udp; 0 peer(s) resolved");

    let p = a.probe_peer(&b_id).await.unwrap();
    let names: Vec<&str> = p.channels.iter().map(|c| c.channel.as_str()).collect();
    for want in ["given", "bonjour", "lan", "dns", "auto"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    assert!(names.iter().position(|n| *n == "bonjour") < names.iter().position(|n| *n == "lan"), "bonjour comes before lan: {names:?}");
    let bonjour = p.channels.iter().find(|c| c.channel == "bonjour").unwrap();
    assert!(bonjour.outcome.contains("has not announced itself"), "{}", bonjour.outcome);
    assert!(p.local.iter().any(|l| l.contains("Bonjour on this device: advertising m-test")), "{:?}", p.local);
    assert!(p.local.iter().any(|l| l.contains("announced on this network: nobody")), "{:?}", p.local);

    // once the peer announces itself the row turns into a real attempt, and the announcement is listed
    let direct = direct_strings(&b);
    if !direct.is_empty() {
        a.lan_found(&b_id, &direct);
        let p = a.probe_peer(&b_id).await.unwrap();
        let bonjour = p.channels.iter().find(|c| c.channel == "bonjour").unwrap();
        assert!(bonjour.ok, "{bonjour:#?}");
        assert!(p.local.iter().any(|l| l.contains("<- this peer")), "{:?}", p.local);
    }
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn a_ping_tells_reaching_a_peer_from_finishing_the_transfer() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    for i in 0..300 {
        jb.capture_text(&format!("entry {i}")).unwrap();
    }
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());

    // the reach signal fires when the peer answers the handshake, before the transfer is over
    let reached = std::sync::Arc::new(tokio::sync::Notify::new());
    let report = a.sync_events_with_reach(&b.addr(), Some(reached.clone())).await.unwrap();
    assert!(report.received >= 300);
    tokio::time::timeout(std::time::Duration::from_millis(100), reached.notified()).await.expect("the peer answered, so the signal was given");

    // a ping with a small reach budget still succeeds: it only has to reach the peer in that time
    let ping = a.ping_peer(&b.endpoint_id().to_string(), None, std::time::Duration::from_secs(10)).await;
    assert!(ping.ok, "{ping:?}");
    assert!(ping.rtt_ms.unwrap() < 10_000);
    a.shutdown().await;
    b.shutdown().await;
}

#[tokio::test]
async fn a_dead_peer_fails_with_the_number_of_ways_tried_and_then_is_dialled_the_light_way() {
    let dir = tempdir().unwrap();
    let ja = Journal::init(&dir.path().join("a"), "pw").unwrap();
    let jb = Journal::init_with_secret(&dir.path().join("b"), ja.secret(), "pw").unwrap();
    offline(&ja);
    offline(&jb);
    let (a, b) = (Node::spawn(ja).await.unwrap(), Node::spawn(jb).await.unwrap());
    let b_id = b.endpoint_id().to_string();
    a.sync_events_with(&b.addr()).await.unwrap(); // stores an address and a cached good one
    b.shutdown().await;

    let ping = a.ping_peer(&b_id, None, std::time::Duration::from_secs(12)).await;
    assert!(!ping.ok);
    let err = ping.error.clone().unwrap();
    assert!(err.contains("way(s) of reaching it tried") || err.contains("unreachable"), "{err}");
    let first = a.last_connect(&b_id).unwrap();
    assert!(first.attempts.len() >= 3, "the full ladder the first times: {first:#?}");

    let _ = a.ping_peer(&b_id, None, std::time::Duration::from_secs(12)).await;
    let _ = a.ping_peer(&b_id, None, std::time::Duration::from_secs(12)).await;
    let later = a.last_connect(&b_id).unwrap();
    assert!(later.attempts.len() < first.attempts.len(), "after repeated failures a peer costs fewer dials: {} -> {}", first.attempts.len(), later.attempts.len());
    assert!(later.attempts.iter().any(|x| x.channel == "auto"));
    a.shutdown().await;
}
