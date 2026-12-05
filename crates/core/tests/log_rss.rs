//! Opening the journal and answering "how far behind is a peer?" must not
//! materialise the canvas log.
//!
//! Production idle RSS was ~11MB in October 2026 (small log). By December the
//! always-on peer sat at ~170MB anonymous + ~150MB swap with no HTTP in
//! flight, against a 192MB cgroup. `Journal::open` proves the master password
//! by scanning every event, and the startup peer ping asks, per peer, for
//! every event that peer lacks — both used to decode the whole log, ink
//! included, into `Vec<Event>`. Those strings are a few kilobytes each, under
//! glibc's mmap threshold, so the arenas keep them after the `Vec` is dropped.
//! Two threads (open on the main thread, the ping on its own) retain about
//! two copies. This is that regression, with a log big enough to see and
//! small enough to run here.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use memorious_core::export_archive::{export_archive_dir, ArchiveOpts};
use memorious_core::node::{NetConfig, Node};
use memorious_core::store::Heads;
use memorious_core::Journal;
use serde_json::json;
use tempfile::tempdir;

const EVENTS: usize = 1_200;
const PAD: usize = 16 * 1024;
/// The log is ~19MB of payload. A scan that keeps it resident grows by far
/// more than this; a query that never decodes ink stays under it.
const MAX_GROWTH: u64 = 6 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn rss_anon_bytes() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("RssAnon:") {
            let kb: u64 = rest.split_whitespace().next().expect("RssAnon").parse().unwrap();
            return kb * 1024;
        }
    }
    panic!("RssAnon missing from /proc/self/status");
}

#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn rss_anon_bytes() -> u64 {
    let mut info: libc::mach_task_basic_info = unsafe { std::mem::zeroed() };
    let mut count = (std::mem::size_of::<libc::mach_task_basic_info>() / std::mem::size_of::<libc::natural_t>()) as libc::mach_msg_type_number_t;
    let kr = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO as libc::task_flavor_t,
            &mut info as *mut _ as libc::task_info_t,
            &mut count,
        )
    };
    assert_eq!(kr, 0, "task_info failed");
    info.resident_size
}

fn watch_rss(flag: Arc<AtomicBool>) -> (Arc<AtomicU64>, std::thread::JoinHandle<()>) {
    let peak = Arc::new(AtomicU64::new(rss_anon_bytes()));
    let peak_bg = peak.clone();
    let handle = std::thread::spawn(move || {
        while flag.load(Ordering::Relaxed) {
            peak_bg.fetch_max(rss_anon_bytes(), Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(2));
        }
        peak_bg.fetch_max(rss_anon_bytes(), Ordering::Relaxed);
    });
    (peak, handle)
}

fn seed_ink(root: &std::path::Path) {
    let j = Journal::init(root, "pw").unwrap();
    let pad = "x".repeat(PAD);
    for i in 0..EVENTS {
        j.append_ink(
            "2026-W49",
            json!({
                "op": "stroke",
                "tool": "pen",
                "cid": format!("c{i}"),
                "pts": pad,
            }),
        )
        .unwrap();
    }
    // A peer the health light and the ping both have to judge. Empty heads:
    // everything we hold is "missing" from its point of view.
    let now = memorious_core::store::now_ms();
    j.store.meta_set("peer_last_ok:peer", &now.to_le_bytes()).unwrap();
    j.store.meta_set("last_sync_heads", b"{}").unwrap();
    drop(j);
}

#[test]
fn opening_and_judging_peers_does_not_retain_the_ink_log() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("j");
    seed_ink(&root);

    // Argon2id (64MB) runs inside `open` and is freed before we look. The regression
    // is what open's proof check and the peer-behind count keep afterwards.
    let j = Journal::open(&root, "pw").unwrap();
    let flag = Arc::new(AtomicBool::new(true));
    let (peak, watcher) = watch_rss(flag.clone());
    let baseline = rss_anon_bytes();

    assert!(j.password_proof().unwrap().is_some(), "the creator's proof is still there");
    let missing = j.peer_events_missing(&Heads::new()).unwrap();
    assert!(missing > EVENTS as u64 / 2, "the empty peer is behind by the ink log, got {missing}");
    let health = j.sync_health(memorious_core::store::now_ms()).unwrap();
    assert_eq!(health.required_peers, 1);
    drop(j);

    flag.store(false, Ordering::Relaxed);
    watcher.join().unwrap();
    let growth = peak.load(Ordering::Relaxed).saturating_sub(baseline);
    eprintln!("open+peers rss baseline {baseline} growth {growth}");
    assert!(
        growth <= MAX_GROWTH,
        "open + peer-behind check grew anonymous RSS by {growth} bytes \
         (ink payload is {}); the log was decoded into memory",
        EVENTS * PAD
    );
}

/// The count the health light uses and the events a sync would send must describe the same log.
#[test]
fn substantive_missing_skips_housekeeping_and_pages_cover_the_log() {
    let dir = tempdir().unwrap();
    let j = Journal::init(&dir.path().join("j"), "pw").unwrap();
    j.capture_text("a note").unwrap();
    j.append_infra("peer_endpoint", Some(j.device_id()), json!({ "endpoint_id": "abc" })).unwrap();
    j.append_ink("2026-W49", json!({ "op": "stroke", "cid": "c", "pts": [[0, 0, 0.5, 0]] })).unwrap();

    let all = j.store.events_missing_from(&Heads::new()).unwrap();
    let expect = all.iter().filter(|e| !memorious_core::journal::is_housekeeping(e)).count() as u64;
    assert!(expect < all.len() as u64, "the fixture must include a housekeeping event");
    assert_eq!(j.peer_events_missing(&Heads::new()).unwrap(), expect);
    assert_eq!(j.peer_events_missing(&j.store.heads().unwrap()).unwrap(), 0);

    let mut paged = Vec::new();
    let mut cursor: Option<(String, u64)> = None;
    loop {
        let batch = j
            .store
            .events_missing_page(&Heads::new(), cursor.as_ref().map(|(d, s)| (d.as_str(), *s)), 2)
            .unwrap();
        if batch.is_empty() {
            break;
        }
        cursor = Some((batch.last().unwrap().device_id.clone(), batch.last().unwrap().seq));
        paged.extend(batch);
        assert!(paged.len() <= all.len() + 1, "paging did not advance");
    }
    assert_eq!(paged, all);
}

/// Building an archive must stream the log. The December export OOM was this
/// `Vec` on top of the copy `open` had already left in another thread's arena.
#[tokio::test]
async fn export_does_not_retain_the_ink_log() {
    let dir = tempdir().unwrap();
    let root = dir.path().join("j");
    seed_ink(&root);
    let j = Journal::open(&root, "pw").unwrap();
    j.set_net_config(&NetConfig {
        relay_mode: "disabled".into(),
        relay_urls: vec![],
        public_lookup: false,
        local_discovery: false,
        ..Default::default()
    })
    .unwrap();
    let node = Node::spawn(j).await.unwrap();

    let flag = Arc::new(AtomicBool::new(true));
    let (peak, watcher) = watch_rss(flag.clone());
    let baseline = rss_anon_bytes();
    let report = export_archive_dir(&node, &dir.path().join("out"), ArchiveOpts { media: false, ..ArchiveOpts::default() }, 0)
        .await
        .unwrap();
    assert!(report.events > EVENTS, "the archive dropped events ({})", report.events);
    flag.store(false, Ordering::Relaxed);
    watcher.join().unwrap();
    node.shutdown().await;

    let growth = peak.load(Ordering::Relaxed).saturating_sub(baseline);
    eprintln!("export rss baseline {baseline} growth {growth}");
    assert!(
        growth <= MAX_GROWTH,
        "export grew anonymous RSS by {growth} bytes (ink payload is {})",
        EVENTS * PAD
    );
}
