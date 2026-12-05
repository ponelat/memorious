//! Idle, a status burst, and an archive build must stay far under the 192MB
//! cgroup. December 2026: the web peer sat near 170MB anonymous plus 150MB
//! swap with no HTTP, and `POST /api/exports` then OOM-killed it. The log was
//! being decoded whole (see `crates/core/tests/log_rss.rs`). This drives the
//! server the way that peer is driven: a fat ink log, the startup "who is
//! behind" check, a burst of status polls, and an export.

use memorious_server::passcode::PasscodeExt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use memorious_core::node::{NetConfig, Node};
use memorious_core::Journal;
use memorious_server::{app, AppState};
use serde_json::json;
use tower::ServiceExt;

const EVENTS: usize = 1_200;
const PAD: usize = 16 * 1024;
/// The payload is ~19MB. Holding it (and a second copy on the export thread)
/// was the production failure. The fixed paths stay well under one copy.
const MAX_GROWTH: u64 = 24 * 1024 * 1024;

#[cfg(target_os = "linux")]
fn rss_anon_bytes() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").expect("/proc/self/status");
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("RssAnon:") {
            let kb: u64 = rest.split_whitespace().next().expect("RssAnon").parse().unwrap();
            return kb * 1024;
        }
    }
    panic!("RssAnon missing");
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

#[cfg(target_os = \"linux\")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn idle_status_burst_and_export_stay_small() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("j");
    let journal = Journal::init(&root, "pw").unwrap();
    journal.set_passcode("sesame").unwrap();
    journal
        .set_net_config(&NetConfig {
            relay_mode: "disabled".into(),
            relay_urls: vec![],
            public_lookup: false,
            local_discovery: false,
            ..Default::default()
        })
        .unwrap();
    let pad = "x".repeat(PAD);
    for i in 0..EVENTS {
        journal
            .append_ink("2026-W49", json!({"op": "stroke", "tool": "pen", "cid": format!("c{i}"), "pts": pad}))
            .unwrap();
    }
    // Six peers, none of whom hold anything: the old ping decoded the log once per peer.
    let now = memorious_core::store::now_ms().to_le_bytes();
    for i in 0..6 {
        journal.store.meta_set(&format!("peer_last_ok:peer{i}"), &now).unwrap();
    }
    journal.store.meta_set("last_sync_heads", b"{}").unwrap();

    let node = Node::spawn_with_gc_interval(journal, Duration::from_secs(3600)).await.unwrap();
    // What the startup ping asks before it dials.
    let _ = node.peers().await.unwrap();
    let health = node.journal().sync_health(memorious_core::store::now_ms()).unwrap();
    assert_eq!(health.required_peers, 6);
    assert!(health.peers_behind <= 6);

    let state = Arc::new(AppState::new(node, None, root));
    let router = app(memorious_server::RouterState(Arc::new(std::sync::RwLock::new(state.clone()))), None);

    let idle = rss_anon_bytes();
    let flag = Arc::new(AtomicBool::new(true));
    let (peak, watcher) = watch_rss(flag.clone());
    peak.fetch_max(idle, Ordering::Relaxed);

    let paths = [
        "/api/status/health",
        "/api/status/peers",
        "/api/status/core",
        "/api/status/timeline",
        "/api/status/trash",
        "/api/status",
        "/api/feed",
    ];
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..4 {
        for path in paths {
            let router = router.clone();
            let path = path.to_string();
            tasks.spawn(async move {
                let resp = router
                    .oneshot(
                        Request::get(&path)
                            .header(header::AUTHORIZATION, "Bearer sesame")
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(resp.status(), StatusCode::OK, "{path}");
                let _ = resp.into_body().collect().await;
            });
        }
    }
    while let Some(joined) = tasks.join_next().await {
        joined.expect("status task");
    }

    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/exports")
                .header(header::AUTHORIZATION, "Bearer sesame")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"media":false}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let id = body["export"]["id"].as_str().unwrap().to_string();

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let resp = router
            .clone()
            .oneshot(
                Request::get("/api/exports")
                    .header(header::AUTHORIZATION, "Bearer sesame")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let list: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let status = list["exports"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["id"] == id)
            .unwrap()["status"]
            .as_str()
            .unwrap()
            .to_string();
        if status == "ready" {
            break;
        }
        assert_ne!(status, "failed", "export failed: {list}");
        assert!(std::time::Instant::now() < deadline, "export did not finish");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    flag.store(false, Ordering::Relaxed);
    watcher.join().unwrap();
    let growth = peak.load(Ordering::Relaxed).saturating_sub(idle);
    let final_rss = rss_anon_bytes();
    eprintln!("server rss idle {idle} peak {} growth {growth} after {final_rss}", peak.load(Ordering::Relaxed));
    assert!(
        idle < 96 * 1024 * 1024,
        "idle anonymous RSS {idle} after startup with a {}-byte ink log",
        EVENTS * PAD
    );
    assert!(
        growth <= MAX_GROWTH,
        "status burst + export grew anonymous RSS by {growth} (limit {MAX_GROWTH})"
    );
    assert!(
        final_rss < 96 * 1024 * 1024,
        "RSS after the burst is {final_rss}, still holding the log"
    );

    state.node.shutdown_ref().await;
}
