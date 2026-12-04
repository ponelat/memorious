//! UniFFI face of the core for the iOS app. Thin and boring: methods block on a
//! private tokio runtime and hand JSON strings across the FFI (same shapes as
//! the HTTP API / Tauri commands), media as raw bytes.

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use memorious_core::api_json::{entry_json, entry_json_annotated};
use memorious_core::event::{AudioKind, MediaKind};
use memorious_core::retention::RetentionPolicy;
use memorious_core::node::JournalTicket;
use memorious_core::{Journal, Node};
use serde_json::json;

uniffi::setup_scaffolding!();

const LAST_PEER_TICKET: &str = "last_peer_ticket";

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum JournalError {
    #[error("{msg}")]
    Failure { msg: String },
}

impl From<anyhow::Error> for JournalError {
    fn from(e: anyhow::Error) -> Self {
        Self::Failure {
            msg: format!("{e:#}"),
        }
    }
}

static EXPORT_PROGRESS: std::sync::Mutex<Option<Arc<memorious_core::export_archive::ArchiveProgress>>> =
    std::sync::Mutex::new(None);

/// How far a running archive export is: media files done of total. None when no export runs. Cheap, any thread.
#[derive(uniffi::Record)]
pub struct ExportProgress {
    pub media_total: u64,
    pub media_done: u64,
    pub bytes_written: u64,
}

#[uniffi::export]
pub fn export_progress() -> Option<ExportProgress> {
    use std::sync::atomic::Ordering::Relaxed;
    EXPORT_PROGRESS.lock().unwrap().as_ref().map(|p| ExportProgress {
        media_total: p.media_total.load(Relaxed),
        media_done: p.media_done.load(Relaxed),
        bytes_written: p.bytes_written.load(Relaxed),
    })
}

/// How far a master-password change on this device has got: `done` of `total` steps (captures re-wrapped, the database
/// re-encrypted, the proof written). None before any change has started.
#[derive(uniffi::Record)]
pub struct RotateProgress {
    pub done: u64,
    pub total: u64,
}

#[uniffi::export]
pub fn rotate_progress() -> Option<RotateProgress> {
    use std::sync::atomic::Ordering::Relaxed;
    let total = memorious_core::journal::ROTATE_PROGRESS.1.load(Relaxed);
    (total > 0).then(|| RotateProgress { done: memorious_core::journal::ROTATE_PROGRESS.0.load(Relaxed), total })
}

type Result<T> = std::result::Result<T, JournalError>;

fn eph_item_json(i: &memorious_core::ephemeral::EphItem, me: &str) -> serde_json::Value {
    serde_json::json!({ "key": i.key, "device": i.device, "at_ms": i.at_ms, "value": i.value, "mine": i.device == me })
}

fn rt() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime")
    })
}

/// "ready" if a journal exists at `dir`, else "empty".
#[uniffi::export]
pub fn setup_state(dir: String) -> String {
    if PathBuf::from(dir).join("db.sqlite").exists() {
        "ready".into()
    } else {
        "empty".into()
    }
}

#[derive(uniffi::Object)]
pub struct MobileJournal {
    node: Arc<Node>,
}

fn spawn_node(journal: Journal) -> Result<Arc<Node>> {
    Ok(Arc::new(rt().block_on(Node::spawn(journal))?))
}

/// A phone frees space: transcribed voice notes and redacted media are
/// evicted after `RetentionPolicy::PHONE`'s windows (the always-on server
/// keeps everything). Installed once; a policy set later via
/// `set_retention_policy_json` is never overridden. Rules live in
/// crates/core/src/retention.rs.
fn ensure_phone_retention(journal: &Journal) -> Result<()> {
    if journal.retention_policy_if_set()?.is_none() {
        journal.set_retention_policy(&RetentionPolicy::PHONE)?;
    }
    Ok(())
}

/// This face only ships on the iPhone today; revisit when an iPad/Android
/// build exists.
const DEFAULT_DEVICE_NAME: &str = "iPhone";

/// The app keeps the master password in the iOS Keychain and passes it on
/// every open — the engine re-derives keys each time (a few hundred ms).
#[uniffi::export]
pub fn open_journal(dir: String, password: String) -> Result<Arc<MobileJournal>> {
    let journal = Journal::open(&PathBuf::from(dir), &password)?;
    journal.ensure_device_name(DEFAULT_DEVICE_NAME)?;
    journal.ensure_peer_join()?;
    journal.ensure_version_seen()?;
    ensure_phone_retention(&journal)?;
    let node = spawn_node(journal)?;
    Ok(Arc::new(MobileJournal { node }))
}

/// A brand-new journal. `networked: false` stores the offline net config BEFORE the node starts, so a journal that begins on one
/// device never makes a connection (no relay, no address lookup, no local discovery) until the owner turns the network on.
#[uniffi::export]
pub fn init_fresh(dir: String, password: String, networked: bool) -> Result<Arc<MobileJournal>> {
    let journal = Journal::init(&PathBuf::from(dir), &password)?;
    if !networked {
        journal.set_net_config(&memorious_core::node::NetConfig::offline())?;
    }
    journal.ensure_device_name(DEFAULT_DEVICE_NAME)?;
    journal.ensure_peer_join()?;
    journal.ensure_version_seen()?;
    ensure_phone_retention(&journal)?;
    let node = spawn_node(journal)?;
    Ok(Arc::new(MobileJournal { node }))
}

/// A request to be let in by another device that is still being pinged (for up to 15 minutes).
#[derive(uniffi::Record)]
pub struct AskProgress {
    /// The code both screens show, to compare before accepting.
    pub code: String,
    /// "unreachable" (the other device is off / not reachable yet) or "knocking" (it has our knock, its owner has to accept).
    pub state: String,
    pub since_ms: i64,
    /// When pinging stops.
    pub until_ms: i64,
    pub attempts: u32,
    /// With "needs_passcode": a password was tried and was wrong (false: none tried yet).
    pub wrong_passcode: bool,
}

/// While a request to join waits for the other device: what it is waiting on and until when, else nil. Cheap, any thread.
#[uniffi::export]
pub fn join_progress() -> Option<AskProgress> {
    memorious_core::node::join_progress().map(|p| AskProgress {
        code: p.code,
        wrong_passcode: p.wrong_passcode,
        state: match p.state {
            memorious_core::node::AskState::Unreachable => "unreachable".into(),
            memorious_core::node::AskState::Knocking => "knocking".into(),
            memorious_core::node::AskState::NeedsPasscode => "needs_passcode".into(),
        },
        since_ms: p.since_ms,
        until_ms: p.until_ms,
        attempts: p.attempts,
    })
}

/// Answer a join that is waiting for the journal's master password ("needs_passcode").
#[uniffi::export]
pub fn provide_join_passcode(passcode: String) {
    memorious_core::node::provide_passcode(passcode);
}

/// Stop asking another device to accept this one.
#[uniffi::export]
pub fn cancel_join() {
    memorious_core::node::cancel_ask();
}

/// Join an existing journal from a pairing ticket. Pairing pulls the event log
/// and proves the password, but defers media to the next `sync_now` — the app
/// runs that in the background so joining isn't blocked by the media fetch.
#[uniffi::export]
pub fn join_ticket(dir: String, ticket: String, password: String, lan: bool, internet: bool) -> Result<Arc<MobileJournal>> {
    use memorious_core::node::NetConfig;
    // The channels this device joins over. The node starts with them, so the join itself stays on them.
    let net = match (lan, internet) {
        (true, true) => NetConfig::default(),
        (true, false) => NetConfig::lan_only(),
        (false, true) => NetConfig { local_discovery: false, ..NetConfig::default() },
        (false, false) => return Err(JournalError::Failure { msg: "pick at least one way to connect: the local network or the internet".into() }),
    };
    // A master password that does not decrypt the journal waits for the right one (`join_progress` says "needs_passcode",
    // `provide_join_passcode` answers) instead of failing after the other device has already accepted. An empty password means none
    // typed yet: the join knocks and is accepted first, and the password is asked for after (not a "wrong" one: none tried yet).
    let (password, typed) = if password.is_empty() {
        (format!("pending-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)), false)
    } else {
        (password, true)
    };
    let (node, _report, _used) =
        rt().block_on(Node::pair_from_ticket_prompting_with(&PathBuf::from(dir), &ticket, &password, typed, net))?;
    node.journal().ensure_device_name(DEFAULT_DEVICE_NAME)?;
    node.journal().ensure_peer_join()?;
    node.journal().ensure_version_seen()?;
    ensure_phone_retention(node.journal())?;
    node.journal()
        .store
        .meta_set(LAST_PEER_TICKET, ticket.trim().as_bytes())
        .map_err(JournalError::from)?;
    Ok(Arc::new(MobileJournal {
        node: Arc::new(node),
    }))
}

/// What an invite says about how the inviting device can be reached: its local network, and/or a relay. The join screen starts its
/// channel switches from this.
#[derive(uniffi::Record)]
pub struct InviteChannels {
    pub lan: bool,
    pub internet: bool,
}

/// Read the channels out of an invite; None when the text is not (yet) a valid invite.
#[uniffi::export]
pub fn invite_channels(ticket: String) -> Option<InviteChannels> {
    let t = JournalTicket::decode(ticket.trim()).ok()?;
    let (lan, internet) = t.channels().ok()?;
    Some(InviteChannels { lan, internet })
}

impl MobileJournal {
    fn offline(&self) -> bool {
        self.node.journal().net_config().is_offline()
    }

    fn require_network(&self) -> Result<()> {
        if self.offline() {
            return Err(JournalError::Failure { msg: "the network is off".into() });
        }
        Ok(())
    }

    /// `media.evicted = true` on entries whose blob this phone no longer holds
    /// (retention.rs) — the UI shows the transcript with a "pruned" marker
    /// instead of a play button that would fail.
    fn mark_evicted(&self, entries: &mut [serde_json::Value]) {
        for e in entries.iter_mut() {
            let Some(hash) = e["media"]["hash"].as_str().map(str::to_string) else { continue };
            if let Ok(false) = rt().block_on(self.node.has_blob(&hash)) {
                e["media"]["evicted"] = true.into();
            }
        }
    }

    fn capture_audio_kind(&self, bytes: Vec<u8>, kind: AudioKind) -> Result<String> {
        if !memorious_core::media::is_mp4_family(&bytes) {
            return Err(JournalError::Failure {
                msg: "audio must be an m4a recording".into(),
            });
        }
        let e = rt().block_on(self.node.capture_audio(bytes, kind))?;
        Ok(entry_json(&e).to_string())
    }
}

#[uniffi::export]
impl MobileJournal {
    pub fn capture_text(&self, text: String) -> Result<String> {
        let e = self.node.journal().capture_text(&text)?;
        Ok(entry_json(&e).to_string())
    }

    /// Any decodable image in; JPEG stored.
    pub fn capture_photo(&self, bytes: Vec<u8>) -> Result<String> {
        let jpeg = memorious_core::media::normalize_photo(&bytes)?;
        let e = rt().block_on(self.node.capture_blob(MediaKind::Photo, jpeg))?;
        Ok(entry_json(&e).to_string())
    }

    /// iOS records AAC/m4a natively; anything else is refused. This is a
    /// voice note: transcribed by a peer, audio evictable afterwards.
    pub fn capture_audio(&self, bytes: Vec<u8>) -> Result<String> {
        self.capture_audio_kind(bytes, AudioKind::Voice)
    }

    /// A music recording: the audio *is* the record — never transcribed,
    /// never evicted (crates/core/src/retention.rs).
    pub fn capture_music(&self, bytes: Vec<u8>) -> Result<String> {
        self.capture_audio_kind(bytes, AudioKind::Music)
    }

    /// A voice note this phone intends to transcribe itself (on-device
    /// speech): `will_enrich` makes peers hold off for the grace period
    /// (enrich.rs). If the phone never annotates, a peer does after that.
    pub fn capture_voice_with_intent(&self, bytes: Vec<u8>, will_enrich: bool) -> Result<String> {
        if !memorious_core::media::is_mp4_family(&bytes) {
            return Err(JournalError::Failure {
                msg: "audio must be an m4a recording".into(),
            });
        }
        let e = rt().block_on(self.node.capture_audio_with_intent(
            bytes,
            AudioKind::Voice,
            will_enrich,
        ))?;
        Ok(entry_json(&e).to_string())
    }

    /// The phone's own transcript for a capture — the same annotation a
    /// peer would write. Latest annotation wins, as everywhere.
    pub fn annotate(&self, target_event_id: String, text: String) -> Result<String> {
        let e = self.node.journal().annotate(&target_event_id, &text)?;
        Ok(entry_json(&e).to_string())
    }

    /// This device's retention policy as JSON (see retention.rs for the shape).
    pub fn retention_policy_json(&self) -> Result<String> {
        let p = self.node.journal().retention_policy().map_err(JournalError::from)?;
        Ok(serde_json::to_string(&p).map_err(|e| JournalError::Failure { msg: e.to_string() })?)
    }

    pub fn set_retention_policy_json(&self, json: String) -> Result<()> {
        let p: RetentionPolicy =
            serde_json::from_str(&json).map_err(|e| JournalError::Failure { msg: e.to_string() })?;
        self.node.journal().set_retention_policy(&p)?;
        Ok(())
    }

    /// H.264/AAC MP4 — the canonical video format; anything else is refused.
    /// (The app exports camera footage to MP4 before handing it over.)
    pub fn capture_video(&self, bytes: Vec<u8>) -> Result<String> {
        if !memorious_core::media::is_mp4_family(&bytes) {
            return Err(JournalError::Failure {
                msg: "video must be an mp4 recording".into(),
            });
        }
        let e = rt().block_on(self.node.capture_blob(MediaKind::Video, bytes))?;
        Ok(entry_json(&e).to_string())
    }

    /// Probe every known peer (~4s worst case; blocking like the rest of this
    /// face — call it off the main thread). Same JSON shape as the server's
    /// POST /api/peers/ping.
    pub fn ping_peers_json(&self) -> Result<String> {
        if self.offline() {
            return Ok(serde_json::json!({ "pings": [] }).to_string());
        }
        let pings = rt()
            .block_on(self.node.ping_peers(memorious_core::node::REACH_BUDGET))?;
        Ok(serde_json::json!({ "pings": pings }).to_string())
    }

    pub fn feed(&self, before: Option<i64>, limit: u32) -> Result<String> {
        let annotations = self.node.journal().annotations().map_err(JournalError::from)?;
        let mut entries = self.node.journal().list().map_err(JournalError::from)?;
        entries.reverse();
        let mut page: Vec<_> = entries
            .iter()
            .filter(|e| before.map(|b| e.recorded_at < b).unwrap_or(true))
            .take(limit.clamp(1, 500) as usize)
            .map(|e| entry_json_annotated(e, &annotations))
            .collect();
        self.mark_evicted(&mut page);
        let next_before = page.last().and_then(|e| e["recorded_at"].as_i64());
        Ok(json!({"entries": page, "next_before": next_before}).to_string())
    }

    pub fn media_bytes(&self, hash: String) -> Result<Vec<u8>> {
        Ok(rt().block_on(self.node.blob_bytes(&hash))?)
    }

    /// Canvas ink (docs/CANVAS-SYNC.md). `ops_json` is a JSON array of op objects; returns
    /// `{events:[{event_id,recorded_at}]}` — the same JSON as the server's `POST /api/ink/{month}`.
    pub fn ink_append(&self, month: String, ops_json: String) -> Result<String> {
        let ops: Vec<serde_json::Value> = serde_json::from_str(&ops_json)
            .map_err(|e| JournalError::Failure { msg: format!("ink ops must be a JSON array: {e}") })?;
        Ok(self.node.journal().ink_append_json(&month, ops)?.to_string())
    }

    /// `{device_id, cursor, events:[{event_id,device_id,recorded_at,data}]}` for one month, arrival order after `after`
    /// (0 = all) — same JSON as `GET /api/ink/{month}?after=`.
    pub fn ink_list(&self, month: String, after: i64) -> Result<String> {
        Ok(self.node.journal().ink_list_json(&month, after)?.to_string())
    }

    /// `{months:[...]}` — months that have any ink.
    pub fn ink_months(&self) -> Result<String> {
        Ok(self.node.journal().ink_months_json()?.to_string())
    }

    pub fn redact(&self, event_id: String) -> Result<()> {
        self.node.journal().redact(&event_id)?;
        Ok(())
    }

    pub fn trash_json(&self) -> Result<String> {
        let mut entries = self.node.journal().trash().map_err(JournalError::from)?;
        entries.reverse();
        Ok(json!({"entries": entries.iter().map(entry_json).collect::<Vec<_>>()}).to_string())
    }

    pub fn search(&self, q: String) -> Result<String> {
        let journal = self.node.journal();
        let redacted = journal.store.redacted_ids().map_err(JournalError::from)?;
        let mut out = Vec::new();
        for id in journal.store.search(&q).map_err(JournalError::from)? {
            if let Some(e) = journal.store.get_event(&id).map_err(JournalError::from)? {
                let display = match &e.payload {
                    memorious_core::Payload::Annotation { target, .. } => {
                        journal.store.get_event(target).map_err(JournalError::from)?
                    }
                    _ => Some(e),
                };
                if let Some(e) = display {
                    if e.kind == memorious_core::EventKind::Capture && !redacted.contains(&e.event_id)
                    {
                        out.push(entry_json(&e));
                    }
                }
            }
        }
        Ok(json!({"entries": out}).to_string())
    }

    /// The Peers page's 7-day alive/contact history per peer (same JSON as `GET /api/peers/history`).
    pub fn peers_history_json(&self) -> Result<String> {
        Ok(rt().block_on(self.node.peers_history())?.to_string())
    }

    /// The shared status shape (device, stats, names, peers, net config) —
    /// same JSON the HTTP API and Tauri commands return.
    pub fn status_json(&self) -> Result<String> {
        Ok(rt().block_on(self.node.status_json())?.to_string())
    }

    /// Name a device (this one or any peer). Editable; latest wins everywhere.
    pub fn set_device_name(&self, device_id: String, name: String) -> Result<()> {
        self.node.journal().set_device_name(&device_id, &name)?;
        Ok(())
    }

    /// The owner tapped accept on a knock, rejected one, or removed a peer (trust.rs). A removed peer is a stranger again: if it
    /// syncs with us it has to knock.
    pub fn accept_knock(&self, endpoint_id: String) -> Result<()> {
        self.node.accept_knock(&endpoint_id)?;
        Ok(())
    }
    pub fn reject_knock(&self, endpoint_id: String) -> Result<()> {
        self.node.reject_knock(&endpoint_id)?;
        Ok(())
    }
    /// Write ephemeral shared state (`ephemeral.rs`): a JSON value under a key such as `canvas.view`, kept in step with the other peers and
    /// never part of the event log. Returns the item as JSON: `{key, device, at_ms, value, mine}`.
    pub fn eph_set_json(&self, key: String, value_json: String) -> Result<String> {
        let value: serde_json::Value = serde_json::from_str(&value_json).map_err(anyhow::Error::from)?;
        let item = self.node.eph_set(&key, value)?;
        Ok(eph_item_json(&item, self.node.journal().device_id()).to_string())
    }
    /// One ephemeral key as `{key, device, at_ms, value, mine}`, or `null`.
    pub fn eph_get_json(&self, key: String) -> Result<String> {
        let me = self.node.journal().device_id().to_string();
        let item = self.node.journal().eph_get(&key)?;
        Ok(item.map(|i| eph_item_json(&i, &me)).unwrap_or(serde_json::Value::Null).to_string())
    }
    /// Push ephemeral state to every known peer now: an events-only sync, no media (blocking, bounded; call off the main thread).
    pub fn eph_push(&self) {
        if self.offline() {
            return;
        }
        let _ = rt().block_on(self.node.ping_peers(memorious_core::node::REACH_BUDGET));
    }
    /// What this device should advertise on the local network (Bonjour service `_memorious._udp`): `{enabled, service, instance, port, txt}`,
    /// or `null` while the endpoint has no bound port. The iOS app registers it with the system and re-reads it now and then (the
    /// port changes when the network rotates).
    pub fn lan_advertisement_json(&self) -> Result<String> {
        if self.offline() {
            return Ok("null".into());
        }
        Ok(serde_json::to_string(&self.node.lan_advertisement()).map_err(anyhow::Error::from)?)
    }
    /// The system Bonjour browser found a peer: its endpoint id (from the TXT record) and `ip:port` addresses.
    pub fn lan_found(&self, endpoint_id: String, addrs: Vec<String>) {
        self.node.lan_found(&endpoint_id, &addrs);
    }
    /// How the system Bonjour layer is doing ("advertising", "browsing", or the error), for the debug report.
    pub fn lan_status(&self, text: String) {
        self.node.lan_status(&text);
    }
    /// The system Bonjour browser lost a peer.
    pub fn lan_lost(&self, endpoint_id: String) {
        self.node.lan_lost(&endpoint_id);
    }
    /// Try every way of reaching a peer, one at a time, and report what each found and did, as plain text (Debug network). Blocking, up
    /// to ~40 s when nothing answers: call off the main thread.
    pub fn probe_peer_text(&self, endpoint_id: String) -> Result<String> {
        self.require_network()?;
        Ok(rt().block_on(self.node.probe_peer(&endpoint_id))?.to_text())
    }
    /// Rotate the network (see `Node::rotate_network`); returns how many devices stay. Blocking: call off the main thread.
    pub fn rotate_network(&self) -> Result<u32> {
        Ok(rt().block_on(self.node.rotate_network())? as u32)
    }
    /// Rotate, keeping only these peers (endpoint ids); the rest are dropped. Returns how many devices stay. Blocking: call off the main thread.
    pub fn rotate_network_keeping(&self, keep: Vec<String>) -> Result<u32> {
        Ok(rt().block_on(self.node.rotate_network_keeping(&keep))? as u32)
    }
    /// `{members, rotated_at_ms, listed, waiting}` — the network's size and how far the latest rotation has got.
    pub fn network_info_json(&self) -> Result<String> {
        let info = self.node.journal().network_info().map_err(JournalError::from)?;
        Ok(serde_json::to_string(&info).map_err(anyhow::Error::from)?)
    }
    pub fn remove_peer(&self, endpoint_id: String) -> Result<()> {
        self.node.remove_peer(&endpoint_id)?;
        Ok(())
    }

    /// Mark a peer required (the default) or optional: the health light only
    /// waits on required peers. A local preference of this device, not synced.
    pub fn set_peer_required(&self, endpoint_id: String, required: bool) -> Result<()> {
        self.node.journal().set_peer_required(&endpoint_id, required)?;
        Ok(())
    }

    /// MCP over QUIC: mint a revocable agent ticket for a chat-client bridge.
    /// The key inside is shown only here. Answers only while the app runs.
    pub fn mint_agent_ticket(&self, name: String) -> Result<String> {
        self.require_network()?;
        if name.trim().is_empty() {
            return Err(JournalError::Failure { msg: "name must not be empty".into() });
        }
        Ok(rt().block_on(self.node.mint_agent_ticket(name.trim()))?)
    }

    /// Agent keys as JSON: `[{id, name, created_at}]` (never the secrets).
    pub fn agent_keys(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.node.agent_keys()?).expect("serializes"))
    }

    pub fn revoke_agent_key(&self, id: String) -> Result<()> {
        self.node.revoke_agent_key(&id)?;
        Ok(())
    }

    /// Whether this journal may talk to other devices at all. False = the offline net config (see `NetConfig::offline`).
    pub fn network_on(&self) -> bool {
        !self.offline()
    }

    /// How many devices are waiting to be let in (knocks not yet accepted or rejected). Cheap: the app polls it so the sync icon can
    /// flash the moment someone asks, without Settings being open.
    pub fn knock_count(&self) -> u32 {
        self.node.journal().knocks(memorious_core::store::now_ms()).map(|k| k.len() as u32).unwrap_or(0)
    }

    /// Seal bytes that stay on this device (the canvas ink cache) under a key derived from the master password. `context` names what
    /// they are (the file) and is bound to them.
    pub fn cache_seal(&self, context: String, data: Vec<u8>) -> Result<Vec<u8>> {
        Ok(self.node.journal().seal_local(&context, &data)?)
    }

    /// Open what `cache_seal` sealed. None = treat it as missing (another password, a changed file, or not ours): a cache is only a
    /// copy, so a miss just means reading again from the journal.
    pub fn cache_open(&self, context: String, data: Vec<u8>) -> Option<Vec<u8>> {
        self.node.journal().open_local(&context, &data).ok()
    }

    /// Where this journal's sync reaches: "off" (nothing connects), "lan" (the local network only) or "internet" (relays and/or the
    /// public address lookup, as well as the local network).
    pub fn net_level(&self) -> String {
        let cfg = self.node.journal().net_config();
        if cfg.is_offline() {
            "off".into()
        } else if cfg.uses_internet() {
            "internet".into()
        } else {
            "lan".into()
        }
    }

    /// The stored network config as JSON (`relay_mode`, `relay_urls`, `public_lookup`, `local_discovery`), to fill the relay settings.
    pub fn net_config_json(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.node.journal().net_config()).map_err(anyhow::Error::from)?)
    }

    /// Set the sync level: "off", "lan", or "internet" (the default config: Memorious's relay, then iroh's, with address lookup).
    /// Stored now, applied the next time the journal is opened: the app closes and reopens it right after. Fine-grained relay
    /// settings go through `set_net_config`.
    pub fn set_net_level(&self, level: String) -> Result<()> {
        let cfg = match level.as_str() {
            "off" => memorious_core::node::NetConfig::offline(),
            "lan" => memorious_core::node::NetConfig::lan_only(),
            "internet" => memorious_core::node::NetConfig::default(),
            other => {
                return Err(JournalError::Failure { msg: format!("unknown sync level: {other}") });
            }
        };
        self.node.journal().set_net_config(&cfg)?;
        Ok(())
    }

    /// Store the network config from its JSON form. Applied on next launch.
    pub fn set_net_config(&self, json: String) -> Result<()> {
        let cfg: memorious_core::node::NetConfig =
            serde_json::from_str(&json).map_err(|e| JournalError::Failure {
                msg: format!("bad net config: {e}"),
            })?;
        self.node.journal().set_net_config(&cfg)?;
        Ok(())
    }

    /// Originate a master-password change on this device: re-wraps existing
    /// media, re-keys the local database, and starts using it immediately.
    /// Every other device must separately call `adopt_master_password` once
    /// told the new password (out-of-band — it never travels in a ticket).
    pub fn rotate_master_password(&self, password: String) -> Result<()> {
        self.node.journal().rotate_master_password(&password)?;
        Ok(())
    }

    /// Catch up to a rotation another device already published. Rejects a
    /// wrong guess (verified against that device's password proof) without
    /// changing anything.
    pub fn adopt_master_password(&self, password: String) -> Result<()> {
        self.node.journal().adopt_master_password(&password)?;
        Ok(())
    }

    /// How many events this device holds (the sum of its heads). Cheap: the app polls it to notice events that arrived on their own
    /// (a peer syncing with us, a ping that pulled something) and refreshes the feed when it changes.
    pub fn event_count(&self) -> u64 {
        self.node.journal().store.heads().map(|h| h.values().sum()).unwrap_or(0)
    }

    /// Who has each media file (see core `accounting.rs`): `{"items":[…],"self":"dev-…"}`.
    pub fn media_accounting_json(&self) -> Result<String> {
        let items = rt().block_on(self.node.media_accounting())?;
        Ok(json!({ "items": items, "self": self.node.journal().device_id() }).to_string())
    }

    /// Clear this device's voice notes (not music, photos or video) between `from` and `to` — "oldest", "now" or unix ms. With
    /// `dry_run` only counts. Returns `{"released":n,"already":m}`.
    pub fn gc_voice(&self, from: String, to: String, dry_run: bool) -> Result<String> {
        use memorious_core::release::GcBound;
        let bound = |s: &str| -> Result<GcBound> {
            match s {
                "oldest" => Ok(GcBound::Oldest),
                "now" => Ok(GcBound::Now),
                ms => ms
                    .parse::<i64>()
                    .map(GcBound::At)
                    .map_err(|_| JournalError::Failure { msg: format!("not a time: {ms}") }),
            }
        };
        let (from, to) = (bound(&from)?, bound(&to)?);
        let journal = self.node.journal();
        if dry_run {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let hashes = journal.voice_blob_hashes_between(from.ms(now), to.ms(now)).map_err(JournalError::from)?;
            let already = journal.released_by_self().map_err(JournalError::from)?;
            let new = hashes.iter().filter(|h| !already.contains(*h)).count();
            return Ok(json!({ "released": new, "already": hashes.len() - new, "dry_run": true }).to_string());
        }
        let report = self.node.gc_voice(from, to).map_err(JournalError::from)?;
        Ok(serde_json::to_string(&report).map_err(anyhow::Error::from)?)
    }

    /// Declare a media file lost for good (a synced fact): nothing waits for it any more.
    pub fn mark_media_lost(&self, hash: String, reason: Option<String>) -> Result<()> {
        self.node.journal().mark_media_lost(&hash, reason.as_deref()).map_err(JournalError::from)?;
        Ok(())
    }

    /// The network stops counting this device when it asks who still has a file (a synced decision).
    pub fn retire_device(&self, device_id: String) -> Result<()> {
        self.node.journal().retire_device(&device_id).map_err(JournalError::from)?;
        Ok(())
    }

    /// Traffic-light replication state: {"color","pending","stalest_ms","peers"}.
    pub fn sync_health(&self) -> Result<String> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let h = self.node.journal().sync_health(now).map_err(JournalError::from)?;
        Ok(serde_json::to_string(&h).map_err(anyhow::Error::from)?)
    }

    pub fn my_ticket(&self) -> Result<String> {
        self.require_network()?;
        rt().block_on(self.node.dialable_addr())?;
        // with the relay in it when this device uses relays, so a joiner can see and use that channel
        Ok(rt().block_on(self.node.ticket_with_relay())?)
    }

    /// Write the markdown mirror (`YYYY/MM/DD.md` + `media/`, see
    /// core::export_md) into `out_dir`; the app zips and shares it. Media this
    /// phone let go of by retention is skipped, not an error. Returns a JSON
    /// report `{ "days": n, "media": n }`.
    pub fn export_markdown(&self, out_dir: String) -> Result<String> {
        let report = rt().block_on(memorious_core::export_md::export_markdown(
            &self.node,
            &PathBuf::from(out_dir),
        ))?;
        Ok(json!({
            "days": report.day_files_written + report.day_files_unchanged,
            "media": report.media_written + report.media_unchanged,
        })
        .to_string())
    }

    /// Write the lossless archive (every event as JSON Lines, schema, manifest, media as jpg/m4a/mp4) straight into a zip at
    /// `zip_path`, with `prefix` as the zip's root folder. `media: false` leaves the media out (small and fast). Returns a JSON
    /// report; progress can be read from `export_progress()` meanwhile. Blocking: call off the main thread.
    pub fn export_archive(&self, zip_path: String, prefix: String, media: bool) -> Result<String> {
        use memorious_core::export_archive::{export_archive, ArchiveOpts, ArchiveProgress, EventsEncoding, ZipSink};
        let progress = Arc::new(ArchiveProgress::default());
        *EXPORT_PROGRESS.lock().unwrap() = Some(progress.clone());
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let result = (|| -> anyhow::Result<_> {
            let file = std::fs::File::create(&zip_path)?;
            let mut sink = ZipSink::new(file, &prefix);
            let opts = ArchiveOpts { events: EventsEncoding::Jsonl, media, progress: Some(progress) };
            let report = rt().block_on(export_archive(&self.node, &mut sink, opts, now_ms))?;
            sink.finish()?;
            Ok(report)
        })();
        *EXPORT_PROGRESS.lock().unwrap() = None;
        let report = result?;
        Ok(json!({
            "events": report.events,
            "media": report.media_included,
            "media_redacted": report.media_redacted,
            "media_unavailable": report.media_unavailable,
            "media_bytes": report.media_bytes,
        })
        .to_string())
    }

    /// Release the network endpoint, the blob store and its database, so the
    /// app can delete the data dir (reset this device). The object is dead
    /// afterwards; drop it.
    pub fn close(&self) {
        rt().block_on(self.node.shutdown_ref());
    }

    /// Sync with the ticket's peer (or the last-used one). Returns a report JSON.
    pub fn sync_now(&self, ticket: Option<String>) -> Result<String> {
        self.require_network()?;
        let journal = self.node.journal();
        let ticket_str = match ticket {
            Some(t) if !t.trim().is_empty() => t.trim().to_string(),
            _ => journal
                .store
                .meta_get(LAST_PEER_TICKET)
                .map_err(JournalError::from)?
                .and_then(|b| String::from_utf8(b).ok())
                .ok_or_else(|| JournalError::Failure {
                    msg: "no other device yet — join or invite one first".into(),
                })?,
        };
        let t = JournalTicket::decode(&ticket_str).map_err(JournalError::from)?;
        if t.secret != journal.secret() {
            return Err(JournalError::Failure {
                msg: "this invite is for a different journal".into(),
            });
        }
        let addr = t.addr().map_err(JournalError::from)?;
        // A device this one has never been let in by is asked for 15 minutes (it may be off; its owner has to accept) rather than
        // failing at once; the app shows the progress. Asking twice does not knock twice (`AlreadyAsking`).
        let first_contact = !journal.is_peer_allowed(&addr.id.to_string()).map_err(JournalError::from)?;
        let report = rt().block_on(async {
            if first_contact {
                self.node.ask_to_join(&addr).await?;
            }
            self.node.sync_with(&addr).await
        })?;
        journal
            .store
            .meta_set(LAST_PEER_TICKET, ticket_str.as_bytes())
            .map_err(JournalError::from)?;
        Ok(json!({
            "sent": report.sent,
            "received": report.received,
            "blobs": report.blobs_fetched,
        })
        .to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffi_surface_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("j").to_string_lossy().to_string();
        assert_eq!(setup_state(d.clone()), "empty");
        let j = init_fresh(d.clone(), "pw".into(), true).unwrap();
        assert_eq!(setup_state(d.clone()), "ready");
        // Wrong password never opens the journal.
        assert!(open_journal(d.clone(), "nope".into()).is_err());
        let e: serde_json::Value =
            serde_json::from_str(&j.capture_text("from ffi".into()).unwrap()).unwrap();
        assert_eq!(e["kind"], "text");
        let feed: serde_json::Value = serde_json::from_str(&j.feed(None, 50).unwrap()).unwrap();
        assert_eq!(feed["entries"].as_array().unwrap().len(), 1);
        let ticket = j.my_ticket().unwrap();
        assert!(ticket.starts_with("memorious"));

        // Second device joins by ticket and converges.
        let d2 = dir.path().join("j2").to_string_lossy().to_string();
        let j2 = join_ticket(d2, ticket, "pw".into(), true, true).unwrap();
        let feed2: serde_json::Value = serde_json::from_str(&j2.feed(None, 50).unwrap()).unwrap();
        assert_eq!(feed2["entries"], feed["entries"]);
        // and sync_now uses the remembered ticket
        // (4 sent: the "reply" capture, this device's default-name
        // annotation, its peer-join infra event, and its version-seen
        // infra event — all events, all sync like everything else)
        j2.capture_text("reply".into()).unwrap();
        let report: serde_json::Value =
            serde_json::from_str(&j2.sync_now(None).unwrap()).unwrap();
        assert!(report["sent"].as_u64().unwrap() >= 4, "the capture and the housekeeping events");

        // Status carries the sync-page surface; the default name is set and
        // editable over the FFI.
        let status: serde_json::Value =
            serde_json::from_str(&j2.status_json().unwrap()).unwrap();
        let me = status["device_id"].as_str().unwrap().to_string();
        assert_eq!(status["names"][&me], "iPhone");
        assert!(status["storage"]["db_bytes"].as_u64().unwrap() > 0);
        assert_eq!(status["peers"][0]["discovery"], "ticket");
        assert_eq!(status["peers"][0]["conn"]["proxied"], false);

        // Required-vs-optional peers over the FFI: default required; marking one
        // optional shows in status and in the health summary.
        assert_eq!(status["peers"][0]["required"], true);
        let peer_id = status["peers"][0]["endpoint_id"].as_str().unwrap().to_string();
        j2.set_peer_required(peer_id.clone(), false).unwrap();
        let after: serde_json::Value = serde_json::from_str(&j2.status_json().unwrap()).unwrap();
        assert_eq!(after["peers"][0]["required"], false);
        let health: serde_json::Value = serde_json::from_str(&j2.sync_health().unwrap()).unwrap();
        assert_eq!(health["required_peers"], 0);
        assert_eq!(health["color"], "green");
        j2.set_peer_required(peer_id, true).unwrap();
        j2.set_device_name(me.clone(), "Josh's phone".into()).unwrap();
        let status: serde_json::Value =
            serde_json::from_str(&j2.status_json().unwrap()).unwrap();
        assert_eq!(status["names"][&me], "Josh's phone");
        assert_eq!(status["net"]["relay_mode"], "default");
        j2.set_net_config(r#"{"relay_mode":"disabled","relay_urls":[],"public_lookup":false}"#.into())
            .unwrap();
        assert!(j2.set_net_config("not json".into()).is_err());

        // MCP over QUIC: mint, list (no secrets), revoke — over the FFI.
        assert!(j2.mint_agent_ticket("  ".into()).is_err());
        let t = j2.mint_agent_ticket("laptop".into()).unwrap();
        assert!(t.starts_with("memorious-mcp-"));
        let keys: serde_json::Value = serde_json::from_str(&j2.agent_keys().unwrap()).unwrap();
        assert_eq!(keys[0]["name"], "laptop");
        assert!(!keys.to_string().contains("memorious-mcp-"));
        j2.revoke_agent_key(keys[0]["id"].as_str().unwrap().into()).unwrap();
        assert_eq!(j2.agent_keys().unwrap(), "[]");
    }

    #[test]
    fn a_journal_that_starts_on_one_device_is_offline() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("j").to_string_lossy().to_string();
        let j = init_fresh(d.clone(), "pw".into(), false).unwrap();
        assert!(!j.network_on());
        assert_eq!(j.knock_count(), 0);
        // the journal works as ever
        j.capture_text("on one device".into()).unwrap();
        assert!(j.feed(None, 10).unwrap().contains("on one device"));
        // nothing that talks to another device does anything
        assert!(j.sync_now(None).unwrap_err().to_string().contains("network is off"));
        assert!(j.my_ticket().is_err());
        assert!(j.mint_agent_ticket("laptop".into()).is_err());
        assert!(j.probe_peer_text("x".into()).is_err());
        assert_eq!(j.lan_advertisement_json().unwrap(), "null");
        assert_eq!(j.ping_peers_json().unwrap(), r#"{"pings":[]}"#);
        // the stored config is the offline one, and survives a reopen
        j.close();
        drop(j);
        let j = open_journal(d.clone(), "pw".into()).unwrap();
        assert!(!j.network_on());
        // turning the network on is stored, applied on the next open
        j.set_net_level("lan".into()).unwrap();
        j.close();
        drop(j);
        let j = open_journal(d, "pw".into()).unwrap();
        assert!(j.network_on());
        assert_eq!(j.net_level(), "lan");
        assert!(j.my_ticket().is_ok());
        let status: serde_json::Value = serde_json::from_str(&j.status_json().unwrap()).unwrap();
        assert_eq!(status["net"]["relay_mode"], "disabled");
        assert_eq!(status["net"]["local_discovery"], true);
    }

    #[test]
    fn the_sync_ladder_has_three_rungs() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("j").to_string_lossy().to_string();
        let j = init_fresh(d, "pw".into(), false).unwrap();
        assert_eq!(j.net_level(), "off");
        j.set_net_level("lan".into()).unwrap();
        assert_eq!(j.net_level(), "lan");
        j.set_net_level("internet".into()).unwrap();
        assert_eq!(j.net_level(), "internet");
        // fine-grained relay settings: iroh's relays only, no address lookup, still the internet rung
        j.set_net_config(r#"{"relay_mode":"n0","relay_urls":[],"public_lookup":false,"local_discovery":true}"#.into()).unwrap();
        assert_eq!(j.net_level(), "internet");
        let read = j.net_config_json().unwrap();
        assert!(read.contains("\"use_memorious\":true") && read.contains("\"use_n0\":false"), "{read}");
        assert!(j.set_net_level("sideways".into()).is_err());
        j.set_net_level("off".into()).unwrap();
        assert!(!j.network_on());
    }

    #[test]
    fn the_archive_goes_straight_into_a_zip() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("j").to_string_lossy().to_string();
        let j = init_fresh(d, "pw".into(), false).unwrap();
        j.capture_text("zipped words".into()).unwrap();
        let out = dir.path().join("a.zip").to_string_lossy().to_string();
        let report: serde_json::Value =
            serde_json::from_str(&j.export_archive(out.clone(), "memorious-archive".into(), true).unwrap()).unwrap();
        assert!(report["events"].as_u64().unwrap() >= 1);
        assert!(export_progress().is_none());
        let bytes = std::fs::read(&out).unwrap();
        assert_eq!(&bytes[..2], b"PK");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("memorious-archive/events.jsonl"));
        assert!(text.contains("memorious-archive/manifest.json"));
    }

    #[test]
    fn a_join_takes_the_channels_it_is_given_and_an_invite_says_which_the_inviter_has() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a").to_string_lossy().to_string();
        // the inviter is on the local network only: its invite says so
        let ja = init_fresh(a, "pw".into(), true).unwrap();
        ja.set_net_level("lan".into()).unwrap();
        ja.close();
        drop(ja);
        let ja = open_journal(dir.path().join("a").to_string_lossy().to_string(), "pw".into()).unwrap();
        let ticket = ja.my_ticket().unwrap();
        let ch = invite_channels(ticket.clone()).expect("a valid invite");
        assert!(ch.lan, "it carries local addresses");
        assert!(!ch.internet, "a LAN-only inviter's invite has no relay");
        assert!(invite_channels("not an invite".into()).is_none());

        // joining with neither channel is refused; with the local network only, the journal is local-network only
        let b = dir.path().join("b").to_string_lossy().to_string();
        assert!(join_ticket(b.clone(), ticket.clone(), "pw".into(), false, false).is_err());
        let jb = join_ticket(b, ticket, "pw".into(), true, false).unwrap();
        assert_eq!(jb.net_level(), "lan");
        let cfg: serde_json::Value = serde_json::from_str(&jb.net_config_json().unwrap()).unwrap();
        assert_eq!(cfg["relay_mode"], "disabled");
        assert_eq!(cfg["public_lookup"], false);
    }

    #[test]
    fn the_cache_is_sealed_through_the_ffi_and_a_miss_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().join("j").to_string_lossy().to_string();
        let j = init_fresh(d, "pw".into(), false).unwrap();
        let sealed = j.cache_seal("canvas-ops-2026-W49".into(), b"ink".to_vec()).unwrap();
        assert!(!String::from_utf8_lossy(&sealed).contains("ink"));
        assert_eq!(j.cache_open("canvas-ops-2026-W49".into(), sealed.clone()), Some(b"ink".to_vec()));
        assert_eq!(j.cache_open("canvas-ops-2026-W48".into(), sealed), None);
        assert_eq!(j.cache_open("canvas-ops-2026-W49".into(), b"plain old json".to_vec()), None);
    }
}
