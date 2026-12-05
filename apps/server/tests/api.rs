//! M2 server acceptance: capture all three types over HTTP, auth end to end,
//! and convergence with a plain core peer over iroh.

use memorious_server::passcode::PasscodeExt;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use memorious_core::{Journal, Node};
use memorious_server::{app, AppState, AuthGuard, AuthLimits};
use tower::ServiceExt;

/// `app()` takes the swappable `RouterState`, not a bare `Arc<AppState>` —
/// tests build the latter (so they can still poke `state.node` directly)
/// and wrap it right before handing it to the router.
fn wrap(state: Arc<AppState>) -> memorious_server::RouterState {
    memorious_server::RouterState(Arc::new(std::sync::RwLock::new(state)))
}

/// `reset_journal`/`setup_join` read `MEMORIOUS_PASSWORD` from the process
/// environment — correct for the real deployment (headless, no keychain,
/// docs/DEPLOY.md), but `cargo test` runs test functions on separate
/// threads of the *same* process, and env vars are process-global. Every
/// test that sets it holds this for its whole body, so two such tests never
/// interleave their set/read/unset — without it this was genuinely flaky
/// (confirmed: ~1 in 5 runs) rather than just theoretically risky.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    ENV_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

async fn test_state() -> (tempfile::TempDir, Arc<AppState>) {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::init(&dir.path().join("j"), "pw").unwrap();
    journal.set_passcode("sesame").unwrap();
    let node = Node::spawn(journal).await.unwrap();
    let data_dir = dir.path().join("j");
    (dir, Arc::new(AppState::new(node, None, data_dir)))
}

fn authed(req: axum::http::request::Builder) -> axum::http::request::Builder {
    req.header(header::AUTHORIZATION, "Bearer sesame")
}

async fn body_json(resp: axum::response::Response) -> serde_json::Value {
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn multipart_body(field_bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = "testboundary42";
    let mut body = Vec::new();
    body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    body.extend_from_slice(
        b"Content-Disposition: form-data; name=\"file\"; filename=\"upload.bin\"\r\n\r\n",
    );
    body.extend_from_slice(field_bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

#[tokio::test]
async fn auth_gates_everything() {
    let (_d, state) = test_state().await;
    let router = app(wrap(state), None);

    // No token → 401.
    let resp = router
        .clone()
        .oneshot(Request::get("/api/feed").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Wrong passcode check → 401; right one → 204.
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/auth/check")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"passcode":"nope"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/auth/check")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"passcode":"sesame"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn status_carries_stats_names_and_net_config() {
    let (_d, state) = test_state().await;
    state.node.journal().ensure_device_name("web").unwrap();
    state.node.journal().capture_text("hello").unwrap();
    let router = app(wrap(state.clone()), None);

    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    let me = state.node.journal().device_id();
    assert_eq!(v["entries"], 1);
    assert_eq!(v["names"][me], "web");
    assert!(v["storage"]["db_bytes"].as_u64().unwrap() > 0);
    assert!(v["timeline"]["first_recorded_at"].is_i64());
    assert!(v["peers"].is_array());
    assert_eq!(v["net"]["relay_mode"], "default");
    assert_eq!(v["net"]["public_lookup"], false, "no third party by default");

    // Rename this device through the API; the new name shows up in status.
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/device-name"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(
                    r#"{{"device_id":"{me}","name":"living room server"}}"#
                )))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let v = body_json(resp).await;
    assert_eq!(v["names"][me], "living room server");

    // Bad names are refused.
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/device-name"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"device_id":"{me}","name":"  "}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Net config: reject garbage, accept a real one, see it in status.
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/net-config"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"relay_mode":"custom","relay_urls":[],"public_lookup":true}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/net-config"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"relay_mode":"disabled","relay_urls":[],"public_lookup":false}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let v = body_json(resp).await;
    assert_eq!(v["net"]["relay_mode"], "disabled");
    assert_eq!(v["net"]["public_lookup"], false);
}

#[tokio::test]
async fn capture_all_three_types_and_read_back() {
    let (_d, state) = test_state().await;
    let router = app(wrap(state.clone()), None);

    // Text.
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/text"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"text":"typed in a browser"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Photo: a PNG goes in, JPEG comes out.
    let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
        8,
        8,
        image::Rgb([0, 128, 255]),
    ));
    let mut png = std::io::Cursor::new(Vec::new());
    img.write_to(&mut png, image::ImageFormat::Png).unwrap();
    let (ct, body) = multipart_body(png.get_ref());
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/photo"))
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let photo = body_json(resp).await;
    let photo_url = photo["media"]["url"].as_str().unwrap().to_string();

    // Audio: an m4a-shaped container passes straight through.
    let mut m4a = vec![0, 0, 0, 24];
    m4a.extend_from_slice(b"ftypM4A ");
    m4a.extend_from_slice(&[7; 64]);
    let (ct, body) = multipart_body(&m4a);
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/audio"))
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Feed shows all three, newest first.
    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/feed")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let feed = body_json(resp).await;
    let kinds: Vec<_> = feed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, vec!["audio", "photo", "text"]);

    // Media fetch returns the normalized JPEG.
    let resp = router
        .clone()
        .oneshot(authed(Request::get(&photo_url)).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/jpeg"
    );
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..2], &[0xFF, 0xD8]);
}

#[tokio::test]
async fn capture_video_mp4_roundtrip() {
    let (_d, state) = test_state().await;
    let router = app(wrap(state), None);

    // An mp4-shaped container passes straight through.
    let mut mp4 = vec![0, 0, 0, 24];
    mp4.extend_from_slice(b"ftypisom");
    mp4.extend_from_slice(&[7; 64]);
    let (ct, body) = multipart_body(&mp4);
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/video"))
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let entry = body_json(resp).await;
    assert_eq!(entry["kind"], "video");

    // Media fetch serves it back as video/mp4, bytes intact.
    let url = entry["media"]["url"].as_str().unwrap().to_string();
    let resp = router
        .clone()
        .oneshot(authed(Request::get(&url)).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "video/mp4"
    );
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(memorious_core::media::is_mp4_family(&bytes));

    // Garbage is refused.
    let (ct, body) = multipart_body(b"definitely not a video");
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/video"))
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn audio_transcodes_webm_when_ffmpeg_available() {
    if std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_err()
    {
        eprintln!("ffmpeg not installed — skipping transcode test");
        return;
    }
    // Make a tiny real webm/opus file with ffmpeg itself.
    let dir = tempfile::tempdir().unwrap();
    let webm_path = dir.path().join("t.webm");
    let ok = std::process::Command::new("ffmpeg")
        .args(["-y", "-f", "lavfi", "-i", "sine=frequency=440:duration=0.3"])
        .args(["-c:a", "libopus"])
        .arg(&webm_path)
        .output()
        .unwrap()
        .status
        .success();
    assert!(ok, "ffmpeg fixture generation failed");
    let webm = std::fs::read(&webm_path).unwrap();

    let (_d, state) = test_state().await;
    let router = app(wrap(state), None);
    let (ct, body) = multipart_body(&webm);
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/audio"))
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let entry = body_json(resp).await;

    // Stored blob must be an mp4-family container now.
    let url = entry["media"]["url"].as_str().unwrap().to_string();
    let resp = router
        .clone()
        .oneshot(authed(Request::get(&url)).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert!(memorious_core::media::is_mp4_family(&bytes));
}

#[tokio::test]
async fn redact_hides_from_feed_shows_in_trash() {
    let (_d, state) = test_state().await;
    let router = app(wrap(state), None);

    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/text"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"text":"mistake"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    let id = body_json(resp).await["event_id"].as_str().unwrap().to_string();

    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/redact"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"event_id":"{id}"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    let feed = body_json(
        router
            .clone()
            .oneshot(authed(Request::get("/api/feed")).body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(feed["entries"].as_array().unwrap().len(), 0);

    let trash = body_json(
        router
            .clone()
            .oneshot(authed(Request::get("/api/trash")).body(Body::empty()).unwrap())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(trash["entries"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn downloads_are_listed_and_publicly_fetchable() {
    let dir = tempfile::tempdir().unwrap();
    let dl = dir.path().join("downloads");
    std::fs::create_dir_all(&dl).unwrap();
    std::fs::write(dl.join("journal-cli-macos-arm64"), b"fake binary").unwrap();
    std::fs::write(dl.join(".hidden"), b"nope").unwrap();

    let journal = Journal::init(&dir.path().join("j"), "pw").unwrap();
    journal.set_passcode("sesame").unwrap();
    let data_dir = dir.path().join("j");
    let state = Arc::new(AppState::new(Node::spawn(journal).await.unwrap(), Some(dl), data_dir));
    let router = app(wrap(state), None);

    // Authed listing.
    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/downloads")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let list = body_json(resp).await;
    let files = list["files"].as_array().unwrap();
    assert_eq!(files.len(), 1, "dotfiles are hidden");
    assert_eq!(files[0]["name"], "journal-cli-macos-arm64");
    assert_eq!(files[0]["url"], "/downloads/journal-cli-macos-arm64");

    // The file itself is public (software only, never journal data).
    let resp = router
        .clone()
        .oneshot(
            Request::get("/downloads/journal-cli-macos-arm64")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"fake binary");

    // But the listing endpoint stays behind auth like the rest of /api.
    let resp = router
        .clone()
        .oneshot(Request::get("/api/downloads").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn server_peer_converges_with_core_peer() {
    let _env_guard = lock_env(); // a running join (process-wide) would make this pairing "already asking"
    let (_d, state) = test_state().await;

    // Capture on the server over "HTTP" (direct handler call).
    let router = app(wrap(state.clone()), None);
    router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/text"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"text":"from the server"}"#))
                .unwrap(),
        )
        .await
        .unwrap();

    // A plain core peer joins via the server's ticket and captures too.
    let dir = tempfile::tempdir().unwrap();
    let ticket = state.node.ticket().unwrap();
    let (peer, report) = Node::join_from_ticket(&dir.path().join("cli"), &ticket, "pw")
        .await
        .unwrap();
    assert!(report.received >= 1);
    peer.journal().capture_text("from the cli").unwrap();
    peer.sync_with(&state.node.addr()).await.unwrap();

    let server_ids: Vec<_> = state
        .node
        .journal()
        .list()
        .unwrap()
        .iter()
        .map(|e| e.event_id.clone())
        .collect();
    let peer_ids: Vec<_> = peer
        .journal()
        .list()
        .unwrap()
        .iter()
        .map(|e| e.event_id.clone())
        .collect();
    assert_eq!(server_ids, peer_ids);
    assert_eq!(server_ids.len(), 2);

    peer.shutdown().await;
}

#[tokio::test]
async fn music_uploads_carry_their_kind_and_are_never_transcribed() {
    // `?kind=music` is the only way a browser says "this is a recording, not
    // a note". The kind rides the entry JSON so the UI can render it; the
    // sweeper must leave it alone (crates/core/src/retention.rs).
    let (_dir, state) = test_state().await;
    let router = app(wrap(state.clone()), None);
    let mut m4a = vec![0, 0, 0, 24];
    m4a.extend_from_slice(b"ftypM4A ");
    m4a.extend_from_slice(&[7; 64]);

    for (query, expect) in [("?kind=music", "music"), ("", "voice")] {
        let (ct, body) = multipart_body(&m4a);
        let resp = router
            .clone()
            .oneshot(
                authed(Request::post(format!("/api/capture/audio{query}")))
                    .header(header::CONTENT_TYPE, ct)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let entry = body_json(resp).await;
        assert_eq!(entry["kind"], "audio");
        assert_eq!(entry["audio_kind"], expect, "query {query:?}");
    }

    let (ct, body) = multipart_body(&m4a);
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/audio?kind=polka"))
                .header(header::CONTENT_TYPE, ct)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

    // Feed shows both kinds; only voice is pending enrichment.
    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/feed")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let feed = body_json(resp).await;
    let kinds: Vec<_> = feed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["audio_kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, vec!["voice", "music"]);
    let pending = state.node.journal().pending_enrichment(0).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].payload.audio_kind(),
        Some(memorious_core::AudioKind::Voice)
    );
}

#[tokio::test]
async fn ping_endpoint_reports_reachable_peers() {
    let dir = tempfile::tempdir().unwrap();
    let peer = Node::spawn(Journal::init(&dir.path().join("peer"), "pw").unwrap())
        .await
        .unwrap();
    let sj = Journal::init_with_secret(&dir.path().join("server"), peer.journal().secret(), "pw")
        .unwrap();
    sj.set_passcode("sesame").unwrap();
    let data_dir = dir.path().join("server");
    let state = Arc::new(AppState::new(Node::spawn(sj).await.unwrap(), None, data_dir));
    state.node.sync_with(&peer.addr()).await.unwrap();
    let router = app(wrap(state), None);

    let resp = router
        .clone()
        .oneshot(authed(Request::post("/api/peers/ping")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body = body_json(resp).await;
    let pings = body["pings"].as_array().unwrap();
    assert_eq!(pings.len(), 1);
    assert_eq!(pings[0]["ok"], true);
    assert!(pings[0]["rtt_ms"].as_u64().is_some());
    assert_eq!(pings[0]["endpoint_id"].as_str().unwrap(), peer.addr().id.to_string());
}

fn check(passcode: &str, client: &str) -> Request<Body> {
    Request::post("/api/auth/check")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", client)
        .body(Body::from(format!(r#"{{"passcode":"{passcode}"}}"#)))
        .unwrap()
}

/// Wrong passcodes lock a client out for the window; the lock is per client
/// (Caddy's X-Forwarded-For), counts failures on any route, and a correct
/// passcode clears the client's count.
#[tokio::test]
async fn auth_failures_lock_a_client_out() {
    let dir = tempfile::tempdir().unwrap();
    let journal = Journal::init(&dir.path().join("j"), "pw").unwrap();
    journal.set_passcode("sesame").unwrap();
    let data_dir = dir.path().join("j");
    let mut state = AppState::new(Node::spawn(journal).await.unwrap(), None, data_dir);
    state.auth = AuthGuard::new(AuthLimits {
        max_failures: 3,
        window: std::time::Duration::from_millis(300),
        failure_delay: std::time::Duration::ZERO,
    });
    let router = app(wrap(Arc::new(state)), None);

    for _ in 0..3 {
        let resp = router.clone().oneshot(check("nope", "203.0.113.9")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let resp = router.clone().oneshot(check("nope", "203.0.113.9")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(resp.headers().contains_key(header::RETRY_AFTER));
    // Locked means locked — even the right passcode waits.
    let resp = router.clone().oneshot(check("sesame", "203.0.113.9")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
    // Another client is unaffected.
    let resp = router.clone().oneshot(check("nope", "198.51.100.4")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // Bad bearer tokens on API routes count too.
    for _ in 0..2 {
        let resp = router
            .clone()
            .oneshot(
                Request::get("/api/feed")
                    .header(header::AUTHORIZATION, "Bearer wrong")
                    .header("x-forwarded-for", "198.51.100.4")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
    let resp = router
        .clone()
        .oneshot(
            Request::get("/api/feed")
                .header(header::AUTHORIZATION, "Bearer wrong")
                .header("x-forwarded-for", "198.51.100.4")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);

    // The window passes: both clients may try again.
    tokio::time::sleep(std::time::Duration::from_millis(350)).await;
    let resp = router.clone().oneshot(check("sesame", "203.0.113.9")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);

    // A success clears the count: two misses, a hit, two more misses — no lock.
    for _ in 0..2 {
        router.clone().oneshot(check("nope", "192.0.2.7")).await.unwrap();
    }
    let resp = router.clone().oneshot(check("sesame", "192.0.2.7")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    for _ in 0..2 {
        let resp = router.clone().oneshot(check("nope", "192.0.2.7")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}

/// The unauthenticated route takes a passcode, not an upload: bodies are capped small.
#[tokio::test]
async fn auth_check_body_is_capped() {
    let (_d, state) = test_state().await;
    let router = app(wrap(state), None);
    let big = format!(r#"{{"passcode":"{}"}}"#, "x".repeat(16 * 1024));
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/auth/check")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(big))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    // Authed capture still takes real uploads (well under the 64MB cap).
    let text = "y".repeat(200 * 1024);
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/text"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"text":"{text}"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}

/// Every response carries the browser hardening headers: a CSP that only
/// allows our own bundle and blob media, no sniffing, no framing.
#[tokio::test]
async fn security_headers_on_every_response() {
    let (_d, state) = test_state().await;
    let web = tempfile::tempdir().unwrap();
    std::fs::write(web.path().join("index.html"), "<!doctype html><title>t</title>").unwrap();
    let router = app(wrap(state), Some(web.path().to_path_buf()));
    for req in [
        Request::get("/").body(Body::empty()).unwrap(),
        Request::get("/anything/spa").body(Body::empty()).unwrap(),
        authed(Request::get("/api/status")).body(Body::empty()).unwrap(),
        Request::get("/api/feed").body(Body::empty()).unwrap(), // a 401 too
    ] {
        let resp = router.clone().oneshot(req).await.unwrap();
        let h = resp.headers();
        let csp = h.get("content-security-policy").expect("csp").to_str().unwrap();
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("frame-ancestors 'none'"), "{csp}");
        assert!(csp.contains("media-src 'self' blob:"), "{csp}");
        assert_eq!(h.get("x-content-type-options").unwrap(), "nosniff");
        assert_eq!(h.get("x-frame-options").unwrap(), "DENY");
        assert_eq!(h.get("referrer-policy").unwrap(), "no-referrer");
    }
}

#[tokio::test]
async fn master_password_rotate_and_adopt_over_http() {
    let (_dir, state) = test_state().await;
    let router = app(wrap(state.clone()), None);

    // Rotating requires auth, same as everything else.
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/master-password/rotate")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"new-pw"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/master-password/rotate"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"password":"new-pw"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["ok"], true);

    // The server keeps working immediately — capture round-trips against
    // the just-rekeyed local database, not just a success response.
    let resp = router
        .clone()
        .oneshot(
            authed(Request::post("/api/capture/text"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"text":"after rotation"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // A second peer that hasn't adopted yet...
    let dir2 = tempfile::tempdir().unwrap();
    let secret = state.node.journal().secret();
    let jb = Journal::init_with_secret(&dir2.path().join("b"), secret, "pw").unwrap();
    let b = Node::spawn(jb).await.unwrap();
    // The door moved with the password: a device still on the old one is refused until it adopts the new one.
    assert!(b.sync_with(&state.node.addr()).await.is_err());
    assert!(b.journal().password_stale().unwrap(), "and it sees the keys were changed");
    b.journal().adopt_master_password("new-pw").unwrap();
    b.sync_with(&state.node.addr()).await.unwrap();
    b.shutdown().await;
}

#[tokio::test]
async fn reset_requires_auth() {
    // The route is wired under the same bearer-auth middleware as every
    // other /api route — not a smoke test of the reset itself (that swaps a
    // whole new AppState into the running router; see
    // `resetting_the_journal_replaces_it_with_an_empty_one` for the part
    // that's safe to exercise directly, and `reset_over_http_lands_on_a_
    // fresh_unprovisioned_journal` for the route end to end).
    let (_dir, state) = test_state().await;
    let router = app(wrap(state), None);
    let resp = router.oneshot(Request::post("/api/reset").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn resetting_the_journal_replaces_it_with_an_empty_one() {
    // Exercises `reset_journal` directly rather than the `/api/reset` route
    // — same reasoning as `wrap`, just for a function instead of a state.
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("j");
    let journal = Journal::init(&data_dir, "pw").unwrap();
    journal.set_passcode("sesame").unwrap();
    journal.capture_text("gone after reset").unwrap();
    let state = AppState::new(Node::spawn(journal).await.unwrap(), None, data_dir.clone());

    let _env_guard = lock_env();
    std::env::set_var("MEMORIOUS_PASSWORD", "pw");
    let node = memorious_server::reset_journal(&state).await.unwrap();
    std::env::remove_var("MEMORIOUS_PASSWORD");

    assert!(data_dir.join("db.sqlite").exists(), "a fresh journal should be left in place");
    assert_eq!(node.journal().list().unwrap().len(), 0, "the new journal should be empty");
    assert!(
        node.journal().active_passcode_hash().unwrap().is_none(),
        "a fresh journal has no passcode yet"
    );
    node.shutdown().await;
}

#[tokio::test]
async fn reset_over_http_lands_on_a_fresh_unprovisioned_journal() {
    // The route end to end: swaps in place, no process exit, and the
    // browser can immediately see it needs setup (this is the bug fix —
    // see LOG.md 2026-09-18's incident note).
    let _env_guard = lock_env();
    std::env::set_var("MEMORIOUS_PASSWORD", "pw");
    let (_dir, state) = test_state().await;
    let router = app(wrap(state), None);

    let resp = router
        .clone()
        .oneshot(authed(Request::post("/api/reset")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["ok"], true);

    // The old passcode is gone with the old journal...
    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    // ...but the server is still up, and says so without needing auth.
    let resp = router
        .oneshot(Request::get("/api/setup/state").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["state"], "empty");
    std::env::remove_var("MEMORIOUS_PASSWORD");
}

#[tokio::test]
async fn setup_passcode_only_works_before_one_is_set() {
    let _env_guard = lock_env(); // setup/state answers "empty" while a join runs (process-wide)
    // (setup/passcode never touches MEMORIOUS_PASSWORD — only reset/join do,
    // since only they have to re-open or re-join a journal from scratch.)
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("j");
    let journal = Journal::init(&data_dir, "pw").unwrap();
    let state = Arc::new(AppState::new(Node::spawn(journal).await.unwrap(), None, data_dir));
    let router = app(wrap(state), None);

    let resp = router
        .clone()
        .oneshot(Request::get("/api/setup/state").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(body_json(resp).await["state"], "empty");

    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/setup/passcode")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"passcode":"sesame"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // Now logged-in access works...
    let resp = router.clone().oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);

    // ...and setup refuses a second time.
    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/setup/passcode")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"passcode":"other"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let resp = router
        .oneshot(Request::get("/api/setup/state").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(body_json(resp).await["state"], "ready");
}

/// Poll `join-progress` until the join job reaches `state` (the join runs in the background).
async fn wait_join(router: &axum::Router, state: &str) -> serde_json::Value {
    for _ in 0..200 {
        let resp = router.clone().oneshot(Request::get("/api/setup/join-progress").body(Body::empty()).unwrap()).await.unwrap();
        let v = body_json(resp).await;
        if v["job"]["state"] == state {
            return v;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("join never reached {state}");
}

#[tokio::test]
async fn a_failed_join_leaves_a_blank_working_client_not_a_broken_one() {
    let _env_guard = lock_env();
    std::env::set_var("MEMORIOUS_PASSWORD", "pw");
    let dir = tempfile::tempdir().unwrap();
    // a peer that is gone: its ticket is valid but nobody answers
    let peer = Node::spawn(Journal::init(&dir.path().join("peer"), "pw").unwrap()).await.unwrap();
    let ticket = peer.ticket().unwrap();
    peer.shutdown().await;

    let data_dir = dir.path().join("server");
    let journal = Journal::init(&data_dir, "pw").unwrap();
    let state = Arc::new(AppState::new(Node::spawn(journal).await.unwrap(), None, data_dir));
    let router = app(wrap(state), None);
    let join = |body: String| {
        router.clone().oneshot(Request::post("/api/setup/join").header(header::CONTENT_TYPE, "application/json").body(Body::from(body)).unwrap())
    };

    // garbage is refused before anything is touched
    let bad = join(r#"{"ticket":"nonsense","passcode":"x"}"#.into()).await.unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    let body = format!(r#"{{"ticket":"{ticket}","passcode":"sesame"}}"#);
    assert_eq!(join(body.clone()).await.unwrap().status(), StatusCode::ACCEPTED);
    // asking again while it runs is a no-op, not a second request
    let again = join(body).await.unwrap();
    assert_eq!(again.status(), StatusCode::ACCEPTED);
    assert_eq!(body_json(again).await["already"], true);

    // the user gives up once the request is out
    while memorious_core::node::join_progress().is_none() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    router.clone().oneshot(Request::post("/api/setup/join-cancel").body(Body::empty()).unwrap()).await.unwrap();
    let v = wait_join(&router, "failed").await;
    assert_eq!(v["job"]["error"], "cancelled");

    // still a working, blank, unprovisioned client: setup can proceed without a restart
    let resp = router.clone().oneshot(Request::get("/api/setup/state").body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(body_json(resp).await["state"], "empty");
    let resp = router
        .clone()
        .oneshot(Request::post("/api/setup/passcode").header(header::CONTENT_TYPE, "application/json").body(Body::from(r#"{"passcode":"sesame"}"#)).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    std::env::remove_var("MEMORIOUS_PASSWORD");
}

#[tokio::test]
async fn setup_join_pairs_with_an_existing_journal_and_sets_a_passcode() {
    let _env_guard = lock_env();
    std::env::set_var("MEMORIOUS_PASSWORD", "pw");
    let dir = tempfile::tempdir().unwrap();

    // A live peer holding the "real" journal.
    let peer = Node::spawn(Journal::init(&dir.path().join("peer"), "pw").unwrap()).await.unwrap();
    peer.journal().capture_text("from the real journal").unwrap();
    let ticket = peer.ticket().unwrap();

    // An empty, unprovisioned server peer — like one fresh off a reset.
    let data_dir = dir.path().join("server");
    let journal = Journal::init(&data_dir, "pw").unwrap();
    let state = Arc::new(AppState::new(Node::spawn(journal).await.unwrap(), None, data_dir));
    let router = app(wrap(state), None);

    let resp = router
        .clone()
        .oneshot(
            Request::post("/api/setup/join")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"ticket":"{ticket}","passcode":"sesame"}}"#)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::ACCEPTED, "{:?}", body_json(resp).await);
    wait_join(&router, "done").await;

    // Immediately usable, no restart: the new passcode works, and the
    // joined journal's entry is there.
    let resp = router
        .clone()
        .oneshot(authed(Request::get("/api/feed")).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let feed = body_json(resp).await;
    assert_eq!(feed["entries"][0]["text"], "from the real journal");

    // Setup routes are closed again now that a passcode exists.
    let resp = router
        .oneshot(Request::get("/api/setup/state").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(body_json(resp).await["state"], "ready");
    peer.shutdown().await;
    std::env::remove_var("MEMORIOUS_PASSWORD");
}

#[tokio::test]
async fn peers_can_be_marked_optional_and_health_follows() {
    let (_d, state) = test_state().await;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    // One required peer we haven't heard from in 3 days: red.
    state.node.journal().record_sync_contact("peer-a", now - 72 * 3600 * 1000, None, "ticket").unwrap();
    let router = app(wrap(state.clone()), None);

    let get_status = || async {
        let resp = router
            .clone()
            .oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        body_json(resp).await
    };
    let v = get_status().await;
    assert_eq!(v["peers"][0]["required"], true, "required unless marked otherwise");
    assert_eq!(v["health"]["color"], "red");
    assert_eq!(v["health"]["required_peers"], 1);

    let post = |body: &'static str| {
        router.clone().oneshot(
            authed(Request::post("/api/peers/required"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
    };
    assert_eq!(post(r#"{"endpoint_id":"peer-a","required":false}"#).await.unwrap().status(), StatusCode::OK);
    state.status_cache.lock().unwrap().clear(); // status slices are cached for a moment; this asks for the change
    let v = get_status().await;
    assert_eq!(v["peers"][0]["required"], false);
    assert_eq!(v["health"]["color"], "green", "an optional peer cannot make it red");
    assert_eq!(v["health"]["required_peers"], 0);
    assert_eq!(v["health"]["peers"], 1);

    assert_eq!(post(r#"{"endpoint_id":"peer-a","required":true}"#).await.unwrap().status(), StatusCode::OK);
    state.status_cache.lock().unwrap().clear();
    assert_eq!(get_status().await["health"]["color"], "red");

    // Malformed body is a client error, not a 500.
    assert_eq!(post(r#"{"endpoint_id":"peer-a"}"#).await.unwrap().status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn isolate_over_http_resets_the_node_in_place_and_keeps_the_journal() {
    let _env_guard = lock_env();
    std::env::set_var("MEMORIOUS_PASSWORD", "pw");
    let (_dir, state) = test_state().await;
    state.node.journal().capture_text("stays").unwrap();
    state.node.journal().store_meta_for_test("peer_last_ok:abc", &1i64.to_le_bytes());
    let before = state.node.status_json().await.unwrap();
    assert_eq!(before["isolated"], false);
    let ticket_before = state.node.ticket().unwrap();
    let events_before = before["events_total"].as_u64().unwrap();
    let router = app(wrap(state), None);

    let post = |on: bool| {
        authed(Request::post("/api/isolate"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(format!("{{\"isolate\":{on}}}")))
            .unwrap()
    };
    let resp = router.clone().oneshot(post(true)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let out = body_json(resp).await;
    assert_eq!(out["isolated"], true);
    assert_eq!(out["peers_removed"], 1);
    assert_eq!(out["address_reset"], true);

    // same server, same passcode, same journal: isolated, no peers, every event still there
    let resp = router.clone().oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let status = body_json(resp).await;
    assert_eq!(status["isolated"], true);
    assert_eq!(status["peers"].as_array().unwrap().len(), 0);
    // (every event is still there; the new address is announced to the log, one more event — mesh.rs)
    assert_eq!(status["events_total"].as_u64().unwrap(), events_before + 1);

    // and ending isolation lifts the block
    let resp = router.clone().oneshot(post(false)).await.unwrap();
    assert_eq!(body_json(resp).await["isolated"], false);
    let resp = router.oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(body_json(resp).await["isolated"], false);
    let _ = ticket_before;
    std::env::remove_var("MEMORIOUS_PASSWORD");
}

#[tokio::test]
async fn retention_over_http_changes_what_this_device_keeps() {
    let (_dir, state) = test_state().await;
    let router = app(wrap(state), None);
    let get = || authed(Request::get("/api/retention")).body(Body::empty()).unwrap();
    let post = |body: &str| {
        authed(Request::post("/api/retention")).header(header::CONTENT_TYPE, "application/json").body(Body::from(body.to_string())).unwrap()
    };

    let v = body_json(router.clone().oneshot(get()).await.unwrap()).await;
    assert_eq!(v["policy"]["voice_audio"]["mode"], "forever", "the default keeps everything");

    let resp = router.clone().oneshot(post(r#"{"preset":"phone"}"#)).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["policy"]["voice_audio"]["days"], 7);
    let st = body_json(router.clone().oneshot(authed(Request::get("/api/status")).body(Body::empty()).unwrap()).await.unwrap()).await;
    assert_eq!(st["retention"]["voice_audio"]["days"], 7);

    let resp = router.clone().oneshot(post(r#"{"preset":"keep_everything"}"#)).await.unwrap();
    assert_eq!(body_json(resp).await["policy"]["voice_audio"]["mode"], "forever");
    assert_eq!(router.clone().oneshot(post(r#"{"preset":"nope"}"#)).await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(router.oneshot(post("{}")).await.unwrap().status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn media_accounting_gc_and_retire_over_http() {
    let (_d, state) = test_state().await;
    state.node.capture_audio(b"a voice note".to_vec(), memorious_core::event::AudioKind::Voice).await.unwrap();
    let router = app(wrap(state.clone()), None);
    let post = |path: &'static str, body: &'static str| {
        router.clone().oneshot(authed(Request::post(path)).header(header::CONTENT_TYPE, "application/json").body(Body::from(body)).unwrap())
    };

    let resp = router.clone().oneshot(authed(Request::get("/api/media/accounting")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let v = body_json(resp).await;
    assert_eq!(v["items"].as_array().unwrap().len(), 1);
    assert_eq!(v["items"][0]["verdict"], "held", "this device holds it");

    // a dry run changes nothing
    let v = body_json(post("/api/media/gc", r#"{"from":"oldest","to":"now","dry_run":true}"#).await.unwrap()).await;
    assert_eq!((v["released"].as_u64(), v["dry_run"].as_bool()), (Some(1), Some(true)));
    assert!(state.node.journal().released_by_self().unwrap().is_empty());
    // the real thing releases the voice note, once
    let v = body_json(post("/api/media/gc", r#"{"from":"oldest","to":"now"}"#).await.unwrap()).await;
    assert_eq!(v["released"], 1);
    let v = body_json(post("/api/media/gc", r#"{"from":"oldest","to":"now"}"#).await.unwrap()).await;
    assert_eq!((v["released"].as_u64(), v["already"].as_u64()), (Some(0), Some(1)));
    // junk bounds are a client error
    assert_eq!(post("/api/media/gc", r#"{"from":"yesterday","to":"now"}"#).await.unwrap().status(), StatusCode::BAD_REQUEST);

    let me = state.node.journal().device_id().to_string();
    let body: &'static str = Box::leak(format!(r#"{{"device_id":"{me}"}}"#).into_boxed_str());
    let v = body_json(post("/api/devices/retire", body).await.unwrap()).await;
    assert_eq!(v["new"], true);
}

#[tokio::test]
async fn ephemeral_state_is_written_read_and_kept_out_of_the_event_log() {
    let (_dir, state) = test_state().await;
    let heads = state.node.journal().store.heads().unwrap();
    let router = app(wrap(state.clone()), None);

    let put = router
        .clone()
        .oneshot(
            authed(Request::builder().method("PUT").uri("/api/ephemeral/canvas.view"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"cx":10.5,"cy":-3,"z":2,"layers":{"pencil":true,"pen":false,"image":true}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(put.status(), StatusCode::OK);
    let put = body_json(put).await;
    assert_eq!(put["item"]["mine"], serde_json::json!(true));

    let got = router.clone().oneshot(authed(Request::builder().uri("/api/ephemeral/canvas.view")).body(Body::empty()).unwrap()).await.unwrap();
    let got = body_json(got).await;
    assert_eq!(got["item"]["value"]["z"], serde_json::json!(2));
    assert_eq!(got["item"]["value"]["layers"]["pen"], serde_json::json!(false));

    let none = router.clone().oneshot(authed(Request::builder().uri("/api/ephemeral/nothing.here")).body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(body_json(none).await["item"], serde_json::Value::Null);

    let bad = router
        .clone()
        .oneshot(authed(Request::builder().method("PUT").uri("/api/ephemeral/Bad%20Key")).header(header::CONTENT_TYPE, "application/json").body(Body::from("1")).unwrap())
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    assert_eq!(state.node.journal().store.heads().unwrap(), heads, "none of it became an event");
}
