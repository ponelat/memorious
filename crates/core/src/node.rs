//! A running peer: journal + blob store + iroh endpoint speaking the sync protocol.
//!
//! Protocol (ALPN `memorious/sync/0`), one bi stream per sync:
//!   initiator → Hello { auth, heads, addr }     auth = keyed blake3 of the journal secret
//!   responder → HelloAck { heads }              (or closes the connection on bad auth)
//!   responder → Event* EndEvents                events the initiator is missing
//!   initiator → Event* EndEvents                events the responder is missing
//!   responder → Done
//! Afterwards each side pulls any referenced-but-absent blobs over the iroh-blobs ALPN
//! (the responder dials back using the addr carried in Hello). Fetching *all* missing
//! referenced blobs each sync also heals earlier interrupted transfers.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use iroh::endpoint::{presets, Connection, ConnectionError, RecvStream, SendStream, VarInt};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, EndpointAddr, SecretKey};
use iroh_blobs::api::blobs::BlobReader;
use iroh_blobs::api::Store as BlobStore;
use iroh_blobs::store::fs::FsStore;
use iroh_blobs::{BlobsProtocol, Hash};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncRead;
use zeroize::Zeroize;

mod connect;
mod lan;
pub use lan::{LanAdvertisement, SERVICE_BONJOUR, SERVICE_TYPE};
pub use connect::{CachedAddr, ChannelAttempt, ChannelProbe, ConnectReport, ProbeReport};

use crate::event::{AudioKind, Event, MediaKind, Payload};
use crate::journal::{Journal, MediaHeld, SECRET_LEN};
use crate::store::Heads;

/// Blob GC cadence for real peers; see retention.rs for what GC may drop.
pub const DEFAULT_GC_INTERVAL: Duration = Duration::from_secs(10 * 60);

pub const SYNC_ALPN: &[u8] = b"memorious/sync/1";

/// Budget for *reaching* a sync peer (dial + QUIC handshake). Iroh's own dial
/// timeout is ~30s, which every foreground sync against a dead peer would
/// otherwise pay in full. Data transfer is deliberately unbudgeted — a big
/// media sync over a slow link may take minutes.
pub const SYNC_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a ping waits for a peer to answer before calling it unreachable. Covers every channel of the ladder (`connect.rs`) and the
/// handshake; the transfer after that has its own, much longer, budget ([`TRANSFER_BUDGET`]).
pub const REACH_BUDGET: Duration = Duration::from_secs(14);
/// How long a ping lets an already-answering peer keep transferring before it moves on (the rest happens next round).
pub const TRANSFER_BUDGET: Duration = Duration::from_secs(120);
/// Close code used when the peer fails journal-secret auth.
const CLOSE_BAD_AUTH: u32 = 1;
const CLOSE_ISOLATED: u32 = 2;
/// The peer has the journal secret but is not (yet) allowed in: it was recorded as a knock and told nothing else (trust.rs).
const CLOSE_KNOCKING: u32 = 3;

/// Raised on the dialling side when the other device answered with a closed door: it has noted our knock and is waiting for its
/// owner to accept us. `code` is what both screens show so the owner can tell our knock from a stranger's.
#[derive(Debug)]
pub struct Knocking {
    pub code: String,
}
impl std::fmt::Display for Knocking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "waiting for approval: the other device has not accepted this one yet (code {})", self.code)
    }
}
impl std::error::Error for Knocking {}

/// A failed attempt that is just "the other device is not there (yet)": worth retrying while asking to join.
fn is_unreachable(e: &anyhow::Error) -> bool {
    let m = format!("{e:#}");
    m.contains("peer unreachable") || m.contains("device unreachable") || m.contains("connect to peer")
}

/// The peer closed the connection because our door secret was not the one it expects.
#[derive(Debug)]
pub struct BadDoor;
impl std::fmt::Display for BadDoor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the other device refused this one: the master password does not match this network's (or it was changed there)")
    }
}
impl std::error::Error for BadDoor {}

fn bad_door(conn: &Connection) -> bool {
    matches!(conn.close_reason(), Some(ConnectionError::ApplicationClosed(c)) if c.error_code == VarInt::from(CLOSE_BAD_AUTH))
}

fn knocked_back(conn: &Connection) -> bool {
    matches!(conn.close_reason(), Some(ConnectionError::ApplicationClosed(c)) if c.error_code == VarInt::from(CLOSE_KNOCKING))
}

/// How long a device keeps asking another one to let it in (knocking, or waiting for it to come online) before it gives up.
pub const ASK_WAIT: Duration = Duration::from_secs(15 * 60);
/// Pause between two attempts while asking.
const ASK_RETRY: Duration = Duration::from_secs(3);

/// What the asking device is waiting on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AskState {
    /// The other device is not reachable (off, asleep, no network): we keep trying until it comes up.
    Unreachable,
    /// The other device answered and has our knock; its owner has to open it and accept.
    Knocking,
    /// Accepted, and the journal's data is here, but the master password tried does not decrypt it: waiting for the right one
    /// (`provide_passcode`). Nothing is asked of the other device again.
    NeedsPasscode,
}

/// A request to be let in by another device, still being pinged. Process-wide: there is one at a time, and the face polls this
/// to tell the owner what is going on (and, once the other side has our knock, the code to compare there).
#[derive(Debug, Clone, Serialize)]
pub struct JoinProgress {
    pub code: String,
    pub since_ms: i64,
    /// When we stop pinging (`since_ms` + [`ASK_WAIT`]).
    pub until_ms: i64,
    pub state: AskState,
    pub attempts: u32,
    /// With `NeedsPasscode`: a password was already tried and was wrong (false = none was tried yet, e.g. the server's default).
    pub wrong_passcode: bool,
}
static JOIN_PROGRESS: Mutex<Option<JoinProgress>> = Mutex::new(None);
static PASSCODE: Mutex<Option<String>> = Mutex::new(None);
static ASK_CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `Some` while a request to join waits for the other device (to come online, or for its owner to accept).
pub fn join_progress() -> Option<JoinProgress> {
    JOIN_PROGRESS.lock().unwrap().clone()
}

/// Answer a join that is waiting in `NeedsPasscode` with the journal's master password.
pub fn provide_passcode(passcode: String) {
    *PASSCODE.lock().unwrap() = Some(passcode);
}

/// A join reached the journal's data but the master password tried does not decrypt it (internal: becomes `NeedsPasscode`).
#[derive(Debug)]
struct WrongPasscode;
impl std::fmt::Display for WrongPasscode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "master password doesn't match this journal")
    }
}
impl std::error::Error for WrongPasscode {}

/// Stop asking (the owner changed their mind). The loop ends within one retry pause.
pub fn cancel_ask() {
    ASK_CANCEL.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Raised when a request to join is already being pinged: asking twice must not make a second knock.
#[derive(Debug)]
pub struct AlreadyAsking;
impl std::fmt::Display for AlreadyAsking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "already asking this device to accept this one — open it and accept")
    }
}
impl std::error::Error for AlreadyAsking {}

/// What is being asked right now, by key (the data dir of a join, or the node of a sync-with-ticket): the same thing twice is
/// refused, different things are independent (a process normally has one).
static ASKING: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> = std::sync::LazyLock::new(Default::default);

/// Held while a request is being pinged, so a second tap / retry / background sync cannot start another loop.
struct AskGuard {
    key: String,
    code: String,
}
impl AskGuard {
    fn begin(key: String, code: String) -> Result<Self> {
        if !ASKING.lock().unwrap().insert(key.clone()) {
            return Err(AlreadyAsking.into());
        }
        let mut p = JOIN_PROGRESS.lock().unwrap();
        let code_for_guard = code.clone();
        ASK_CANCEL.store(false, std::sync::atomic::Ordering::SeqCst);
        let now = unix_now_ms();
        *p = Some(JoinProgress {
            code,
            since_ms: now,
            until_ms: now + ASK_WAIT.as_millis() as i64,
            state: AskState::Unreachable,
            attempts: 0,
            wrong_passcode: false,
        });
        Ok(Self { key, code: code_for_guard })
    }
    /// Waiting for the master password; the 15 minutes start over (a person is typing).
    fn needs_passcode(&self, wrong: bool) {
        if let Some(p) = JOIN_PROGRESS.lock().unwrap().as_mut() {
            p.state = AskState::NeedsPasscode;
            p.wrong_passcode = wrong;
            p.until_ms = unix_now_ms() + ASK_WAIT.as_millis() as i64;
        }
    }
    fn note(&self, state: AskState) {
        if let Some(p) = JOIN_PROGRESS.lock().unwrap().as_mut() {
            p.state = state;
            p.attempts += 1;
        }
    }
}
impl Drop for AskGuard {
    fn drop(&mut self) {
        ASKING.lock().unwrap().remove(&self.key);
        let mut p = JOIN_PROGRESS.lock().unwrap();
        if p.as_ref().is_some_and(|x| x.code == self.code) {
            *p = None;
        }
    }
}
/// Where a joining device's network identity (its iroh endpoint key) is kept between attempts: next to the data dir, because the
/// dir itself is thrown away when an attempt fails. The other peer keys its knock — and, once accepted, its allowance — by this
/// identity, so every retry has to arrive as the SAME endpoint: one knock, no second approval, no second peer. It is deleted
/// when the join succeeds (the journal owns the key from then on) and when the device is reset (a new device, a new identity).
pub fn join_identity_path(root: &Path) -> std::path::PathBuf {
    let mut n = root.as_os_str().to_owned();
    n.push(".join-identity");
    std::path::PathBuf::from(n)
}

/// Where the device id a join presents is kept, next to the kept endpoint identity: a join that has to try the master password again
/// makes a new journal each time, and must arrive as the same device each time, not a new one per try.
fn join_device_path(root: &Path) -> std::path::PathBuf {
    let mut n = root.as_os_str().to_owned();
    n.push(".join-device");
    std::path::PathBuf::from(n)
}

/// The device id a join presents, created (and kept) the first time.
fn load_join_device(root: &Path) -> Result<String> {
    let path = join_device_path(root);
    if let Some(id) = std::fs::read_to_string(&path).ok().map(|s| s.trim().to_string()).filter(|s| s.starts_with("dev-")) {
        return Ok(id);
    }
    let id = format!("dev-{}", uuid::Uuid::now_v7().simple());
    std::fs::write(&path, &id).context("keep the join device id")?;
    Ok(id)
}

/// Forget the kept identity: the next join arrives as a new endpoint and a new device.
pub fn forget_join_identity(root: &Path) {
    let _ = std::fs::remove_file(join_identity_path(root));
    let _ = std::fs::remove_file(join_device_path(root));
}

/// The kept identity, created (and kept) the first time.
pub fn load_join_identity(root: &Path) -> Result<[u8; 32]> {
    let path = join_identity_path(root);
    match std::fs::read(&path) {
        Ok(b) => b.as_slice().try_into().map_err(|_| anyhow::anyhow!("malformed kept identity")),
        Err(_) => {
            let k = SecretKey::generate().to_bytes();
            std::fs::write(&path, k).context("keep the join identity")?;
            Ok(k)
        }
    }
}

/// Make `journal` use the kept identity, creating (and keeping) one the first time. `create` = false only applies one that exists.
pub fn apply_join_identity(journal: &Journal, root: &Path, create: bool) -> Result<()> {
    let path = join_identity_path(root);
    let key: [u8; 32] = match std::fs::read(&path) {
        Ok(b) => b.as_slice().try_into().map_err(|_| anyhow::anyhow!("malformed kept identity"))?,
        Err(_) if create => {
            let k = SecretKey::generate().to_bytes();
            std::fs::write(&path, k).context("keep the join identity")?;
            k
        }
        Err(_) => return Ok(()),
    };
    journal.store.meta_set("endpoint_secret", &key)
}

const MAX_FRAME: usize = 16 * 1024 * 1024;

/// Postcard-friendly form of `EndpointAddr` (iroh's own serde impl needs
/// `deserialize_any`, which postcard rejects), so addresses go as strings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AddrWire {
    id_hex: String,
    relays: Vec<String>,
    ips: Vec<String>,
}

impl AddrWire {
    pub(crate) fn from_addr(addr: &EndpointAddr) -> Self {
        Self {
            id_hex: addr.id.to_string(),
            relays: addr.relay_urls().map(|u| u.to_string()).collect(),
            ips: addr.ip_addrs().map(|a| a.to_string()).collect(),
        }
    }

    /// Drop the direct addresses, leaving only the relay route — what a peer
    /// on another network is left with. (Tests, `#[ignore]` network ones.)
    pub fn relay_only(mut self) -> Self {
        self.ips.clear();
        self
    }

    pub(crate) fn to_addr(&self) -> Result<EndpointAddr> {
        let id: iroh::EndpointId = self.id_hex.parse().context("bad endpoint id")?;
        let mut addr = EndpointAddr::new(id);
        for r in &self.relays {
            addr = addr.with_relay_url(r.parse().context("bad relay url")?);
        }
        for ip in &self.ips {
            addr = addr.with_ip_addr(ip.parse().context("bad socket addr")?);
        }
        Ok(addr)
    }
}

#[derive(Debug, Serialize, Deserialize)]
enum Msg {
    /// First message of a sync, from the initiator: its half of the door challenge and which network it believes it is on.
    Begin { nonce: [u8; crate::crypto::door_proof::NONCE_LEN], network: String, epoch: u64 },
    /// The responder's answer: its own nonce, and the network it is on (so a device that was left behind by a key change can tell).
    Challenge { nonce: [u8; crate::crypto::door_proof::NONCE_LEN], network: String, epoch: u64 },
    Hello {
        /// `door_proof::hello`: proves the initiator holds the door secret, for these two nonces only.
        auth: [u8; 32],
        heads: Heads,
        addr: AddrWire,
        /// The sender's journal device id, so the receiver can map endpoint
        /// id → device id. Optional for wire compat with older builds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        /// What the sender holds of the journal's media (heads already say
        /// what it holds of the events). Optional for wire compat.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media: Option<MediaHeld>,
        /// `Some(false)`: the sender is a write-only peer and wants no events sent to it. Optional for wire compat (an older
        /// peer ignores it and sends anyway; a write-only peer discards what it didn't ask for).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receive: Option<bool>,
        /// The sender's alive slots (UTC 5-minute slots, last 7 days), see alive.rs. Optional for wire compat.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alive: Option<crate::alive::Slots>,
        /// The sender's network name (see `Journal::network_name`). Optional for wire compat.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network: Option<String>,
        /// `Some(true)`: the sender can exchange ephemeral state on a second stream after the sync (`ephemeral.rs`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        eph: Option<bool>,
    },
    HelloAck {
        /// `door_proof::ack`: proves the responder holds the door secret too.
        proof: [u8; 32],
        heads: Heads,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        device: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        media: Option<MediaHeld>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        receive: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        alive: Option<crate::alive::Slots>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        network: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        eph: Option<bool>,
    },
    /// Ephemeral state, on the second stream only (`ephemeral.rs`): what the sender holds.
    Ephemeral { items: Vec<crate::ephemeral::EphItem> },
    Event(Event),
    EndEvents,
    Done,
}

#[derive(Debug, Default, Clone, Copy, Serialize)]
pub struct SyncReport {
    pub sent: usize,
    pub received: usize,
    pub blobs_fetched: usize,
}

/// Outcome of syncing one remembered peer. A failure never hides other outcomes.
#[derive(Debug, Serialize)]
pub struct PeerSync {
    pub endpoint_id: String,
    pub ok: bool,
    pub sent: usize,
    pub received: usize,
    pub blobs: usize,
    pub error: Option<String>,
}

/// Per-device network configuration, stored in journal meta (local, never
/// syncs — each device picks its own relays) and applied at [`Node::spawn`],
/// i.e. changes take effect on the next launch/restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NetConfig {
    /// "default" = Memorious's own relay first, then n0's public relays (any of them can carry a connection; the home relay is the
    /// nearest that answers), "n0" = n0's public relays only, "custom" = `relay_urls`, "disabled" =
    /// direct connections only (LAN / tickets with reachable addresses).
    pub relay_mode: String,
    pub relay_urls: Vec<String>,
    /// Publish/resolve peer addresses via the public iroh address lookup
    /// (DNS + pkarr records on the mainline DHT infrastructure). Off = peers
    /// are found only through tickets and last-known addresses.
    pub public_lookup: bool,
    /// Announce this device on the local network and look for peers there (mDNS), so two devices on one LAN find each other
    /// without a relay or the internet.
    #[serde(default = "yes")]
    pub local_discovery: bool,
    /// With relays in use (`relay_mode` not "disabled"): carry connections through Memorious's relay ([`MEMORIOUS_RELAY`]).
    #[serde(default = "yes")]
    pub use_memorious: bool,
    /// ...through n0's (iroh's) public relays.
    #[serde(default = "yes")]
    pub use_n0: bool,
    /// ...through relays the owner added, each of which can be switched off without being removed.
    #[serde(default)]
    pub custom_relays: Vec<CustomRelay>,
}

/// A relay the owner added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomRelay {
    pub url: String,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

impl Default for NetConfig {
    fn default() -> Self {
        Self {
            relay_mode: "default".into(),
            relay_urls: Vec::new(),
            public_lookup: false,
            local_discovery: true,
            use_memorious: true,
            use_n0: false,
            custom_relays: Vec::new(),
        }
    }
}

impl NetConfig {
    /// The relay choice in its current form. Older stored configs said it with `relay_mode` alone ("n0" = iroh's only, "custom" =
    /// `relay_urls` only); this turns those into the switches, so everything after sees one shape.
    pub fn normalized(mut self) -> Self {
        // No third party is ever contacted: not n0's relays, not n0's DNS/pkarr address lookup (and with it the public DHT). Configs
        // saved by older builds that asked for them read back without.
        self.use_n0 = false;
        self.public_lookup = false;
        match self.relay_mode.as_str() {
            "n0" => {
                self.use_memorious = true;
                self.relay_mode = "default".into();
            }
            "custom" => {
                self.use_memorious = false;
                self.use_n0 = false;
                for u in std::mem::take(&mut self.relay_urls) {
                    if !self.custom_relays.iter().any(|c| c.url == u) {
                        self.custom_relays.push(CustomRelay { url: u, enabled: true });
                    }
                }
                self.relay_mode = "default".into();
            }
            _ => {}
        }
        self
    }

    /// Every relay URL this config would use, for showing and for binding: Memorious's, then n0's, then the owner's enabled ones.
    pub fn relay_urls_in_use(&self) -> Vec<String> {
        if self.relay_mode == "disabled" {
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.use_memorious {
            out.push(MEMORIOUS_RELAY.to_string());
        }
        out.extend(self.custom_relays.iter().filter(|c| c.enabled).map(|c| c.url.clone()));
        out
    }

    /// Nothing leaves this device: no relay, no public address lookup, no local discovery. The node still runs (it owns the journal
    /// and the blob store); it just makes no connection of its own.
    pub fn offline() -> Self {
        Self { relay_mode: "disabled".into(), public_lookup: false, local_discovery: false, ..Self::default() }
    }

    /// Devices on the same local network only: direct connections and local discovery, no relay and no address lookup.
    pub fn lan_only() -> Self {
        Self { relay_mode: "disabled".into(), public_lookup: false, local_discovery: true, ..Self::default() }
    }

    /// True when this config can never reach another device by itself (the shape `offline()` makes).
    pub fn is_offline(&self) -> bool {
        self.relay_mode == "disabled" && !self.public_lookup && !self.local_discovery
    }

    /// True when this config reaches past the local network: a relay, or the public address lookup.
    pub fn uses_internet(&self) -> bool {
        self.relay_mode != "disabled" || self.public_lookup
    }
}

const NET_CONFIG_KEY: &str = "net_config";

impl Journal {
    /// This device's network configuration (defaults when never set).
    pub fn net_config(&self) -> NetConfig {
        self.store
            .meta_get(NET_CONFIG_KEY)
            .ok()
            .flatten()
            .and_then(|bytes| serde_json::from_slice::<NetConfig>(&bytes).ok())
            .map(NetConfig::normalized)
            .unwrap_or_default()
    }

    /// Validate and store the network configuration. Applied on next spawn.
    pub fn set_net_config(&self, cfg: &NetConfig) -> Result<()> {
        let cfg = &cfg.clone().normalized();
        match cfg.relay_mode.as_str() {
            "default" | "disabled" => {}
            other => bail!("unknown relay mode: {other} (default/disabled)"),
        }
        for c in &cfg.custom_relays {
            let _: iroh::RelayUrl = c.url.parse().with_context(|| format!("bad relay url: {}", c.url))?;
        }
        if cfg.relay_mode != "disabled" && cfg.relay_urls_in_use().is_empty() {
            bail!("turn on at least one relay");
        }
        self.store
            .meta_set(NET_CONFIG_KEY, &serde_json::to_vec(cfg)?)
    }
}

/// The data transport to a peer, as reported on the status screen.
#[derive(Debug, Clone, Serialize)]
pub struct PeerConn {
    /// "relay" or "direct".
    pub transport: String,
    /// The relay url or the remote socket address.
    pub detail: String,
    /// Direct over a private/link-local address — the same LAN.
    pub lan: bool,
    /// Data flows through a middleman (the relay server forwards our
    /// ciphertext). False = genuine peer-to-peer. A standby relay path next
    /// to an active direct one does not count as a proxy in the chain.
    pub proxied: bool,
}

/// A known sync peer: everything the status screens show about it. Stale by
/// design — a peer's row is only as fresh as our last contact with it.
#[derive(Debug, Clone, Serialize)]
pub struct PeerInfo {
    pub endpoint_id: String,
    /// The peer's journal device id, once it has told us (Hello/HelloAck).
    pub device_id: Option<String>,
    /// Last completed event sync, unix ms.
    pub last_ok_ms: i64,
    /// How this peer entered our world: "ticket" (we redeemed a pairing
    /// ticket carrying its address) or "inbound" (it discovered us and
    /// connected in). Recorded at first contact, never rewritten.
    pub discovery: Option<String>,
    /// The transport in use right now, when the endpoint still holds a live
    /// path to the peer; `None` between contacts.
    pub conn: Option<PeerConn>,
    /// Per-device heads the peer was holding at our last completed
    /// handshake (`None` = synced only before this build).
    pub heads: Option<Heads>,
    /// Sum of `heads` — "the peer has x events"; pair with our own total.
    pub events_held: Option<u64>,
    /// Events we hold that the peer lacked as of last contact.
    pub events_missing: Option<u64>,
    /// The peer's own media tally at last contact.
    pub media: Option<MediaHeld>,
    /// Referenced media the peer lacked beyond its retention policy.
    pub media_missing: Option<u64>,
    /// Whether the health light waits on this peer (default yes; a local
    /// per-device mark, not synced).
    pub required: bool,
    /// The newest user-visible event within the heads it held at last contact — "newest it held".
    pub newest_held: Option<crate::peer_view::NewestEvent>,
    /// A sync with this peer is in flight right now.
    pub syncing: bool,
    /// When we last tried to sync with it (worked or not), unix ms.
    pub last_attempt_ms: Option<i64>,
    /// Why the last attempt failed; `None` when it worked (or nothing has been tried since launch).
    pub last_error: Option<String>,
    /// "joined" (we have synced with it) or "pending" (accepted, no sync yet).
    pub state: String,
    /// The name it gave when it knocked (or its code), kept at accept so a pending peer can be listed.
    pub label: Option<String>,
    /// Events the peer itself reported holding at its last handshake (its own word), as opposed to `events_held`, which also counts
    /// what we sent in that exchange. The gap is "sent, awaiting confirmation".
    pub events_confirmed: Option<u64>,
    /// The network name the peer reported at last contact; differs from ours until it has caught up with a rotation.
    pub network: Option<String>,
    /// How the last dial of this peer went, channel by channel (`connect.rs`); `None` until this device has dialled it since launch.
    pub connect: Option<ConnectReport>,
}

/// Private, loopback, or link-local — "same network" for the status UI.
fn is_lan_ip(ip: &std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(v4) => v4.is_private() || v4.is_loopback() || v4.is_link_local(),
        std::net::IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.to_ipv4_mapped().is_some_and(|v4| {
                    v4.is_private() || v4.is_loopback() || v4.is_link_local()
                })
        }
    }
}

/// On our own network: a private/loopback/link-local address, or a global IPv6 address in the same /64 as one of ours (same router,
/// the common home setup where devices have public IPv6 addresses).
fn is_lan_with(ip: &std::net::IpAddr, ours: &[std::net::IpAddr]) -> bool {
    if is_lan_ip(ip) {
        return true;
    }
    match ip {
        std::net::IpAddr::V6(theirs) => ours.iter().any(|o| matches!(o, std::net::IpAddr::V6(mine) if mine.octets()[..8] == theirs.octets()[..8])),
        _ => false,
    }
}

/// Ticket: journal secret + address of one existing peer. String form `memorious<base32>`.
#[derive(Debug, Serialize, Deserialize)]
pub struct JournalTicket {
    pub secret: [u8; SECRET_LEN],
    addr: AddrWire,
}

impl JournalTicket {
    pub fn new(secret: [u8; SECRET_LEN], addr: &EndpointAddr) -> Self {
        Self {
            secret,
            addr: AddrWire::from_addr(addr),
        }
    }

    pub fn addr(&self) -> Result<EndpointAddr> {
        self.addr.to_addr()
    }

    /// How the inviting device was reachable when it made this invite: `(on its local network, through a relay)`. A joining device
    /// starts from the same channels, and can change them.
    pub fn channels(&self) -> Result<(bool, bool)> {
        let addr = self.addr()?;
        let lan = addr.ip_addrs().next().is_some();
        let relay = addr.relay_urls().next().is_some();
        Ok((lan, relay))
    }
}

const TICKET_PREFIX: &str = "memorious";

impl JournalTicket {
    pub fn encode(&self) -> String {
        let bytes = postcard::to_allocvec(self).expect("ticket serializes");
        format!(
            "{TICKET_PREFIX}{}",
            data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase()
        )
    }

    pub fn decode(s: &str) -> Result<Self> {
        let rest = s
            .trim()
            .strip_prefix(TICKET_PREFIX)
            .context("not a Memorious invite (missing prefix)")?;
        let bytes = data_encoding::BASE32_NOPAD
            .decode(rest.to_uppercase().as_bytes())
            .context("the invite is not valid (base32)")?;
        postcard::from_bytes::<Self>(&bytes).context("the invite is not valid (payload)")
    }
}

/// What each known peer is doing right now, from our side: a sync in flight, and the outcome of the last attempt. Plus
/// when the next scheduled sync (set by whoever runs the ping loop) and any debounced "push soon" nudge will fire.
#[derive(Default)]
struct SyncState {
    attempts: Mutex<HashMap<String, Attempt>>,
    schedule: Mutex<Schedule>,
    /// The last few real dials per peer, newest first (`connect.rs`).
    reports: Mutex<HashMap<String, connect::ReportQueue>>,
    /// Why a ping stopped waiting for a sync it then dropped, by peer: shown instead of a vague "no answer". `None` text = not a failure.
    cancel_note: Mutex<HashMap<String, Option<String>>>,
}

#[derive(Default, Clone)]
struct Attempt {
    in_flight: u32,
    last_attempt_ms: Option<i64>,
    last_error: Option<String>,
}

#[derive(Default, Clone, Copy)]
struct Schedule {
    next_ms: i64,
    interval_ms: u64,
    nudge_at_ms: i64,
    nudge_gen: u64,
}

/// Marks a sync as in flight; whatever way the future ends (finished, errored, dropped by a timeout) it records the outcome.
struct AttemptGuard<'a> {
    state: &'a SyncState,
    peer: String,
    outcome: Option<Option<String>>,
}

impl<'a> AttemptGuard<'a> {
    fn begin(state: &'a SyncState, peer: String) -> Self {
        state.attempts.lock().unwrap().entry(peer.clone()).or_default().in_flight += 1;
        Self { state, peer, outcome: None }
    }
    fn finish(mut self, error: Option<String>) {
        self.outcome = Some(error);
    }
}

impl Drop for AttemptGuard<'_> {
    fn drop(&mut self) {
        let error = self.outcome.take().unwrap_or_else(|| {
            match self.state.cancel_note.lock().unwrap().remove(&self.peer) {
                Some(note) => note,
                None => Some("stopped before it finished".into()),
            }
        });
        let mut map = self.state.attempts.lock().unwrap();
        let a = map.entry(self.peer.clone()).or_default();
        a.in_flight = a.in_flight.saturating_sub(1);
        a.last_attempt_ms = Some(unix_now_ms());
        a.last_error = error;
    }
}

pub struct Node {
    sync_state: SyncState,
    journal: Arc<Journal>,
    blobs: BlobStore,
    /// Swapped when this device rotates its endpoint key (`rotation.rs`); read it with [`Node::ep`].
    endpoint: std::sync::RwLock<Endpoint>,
    router: tokio::sync::Mutex<Router>,
    /// The address-lookup services, kept so each connection channel can ask one alone (`connect.rs`).
    resolvers: std::sync::RwLock<connect::Resolvers>,
    /// Peers announced on the local network and our own DNS-SD service (`lan.rs`).
    lan: Arc<lan::LanState>,
    _fs_store: FsStore,
    /// One blob download at a time, and a pause after a hash the peer reset.
    fetch_gate: Arc<FetchGate>,
    embedder: crate::mcp_quic::SharedEmbedder,
}

/// Why [`Node::open_blob`] refused.
#[derive(Debug)]
pub enum BlobOpenError {
    /// No capture event references this hash.
    Unreferenced,
    /// The hash is malformed, the key will not unwrap, or the blob is not here.
    Unavailable(anyhow::Error),
}

impl std::fmt::Display for BlobOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unreferenced => write!(f, "no capture references this blob"),
            Self::Unavailable(err) => write!(f, "{err:#}"),
        }
    }
}

impl std::error::Error for BlobOpenError {}

/// A stored blob opened for chunked decrypt. `len` is the plaintext size.
pub struct OpenedBlob {
    pub kind: MediaKind,
    pub len: u64,
    pub plaintext: BlobPlaintext,
}

/// Plaintext chunks of one blob. Each item is at most [`crate::crypto::CHUNK_LEN`]
/// bytes; the ciphertext of that chunk is dropped before the next one is read.
pub struct BlobPlaintext {
    reader: Pin<Box<BlobReader>>,
    ck: [u8; crate::crypto::KEY_LEN],
    nonce_base: [u8; crate::crypto::NONCE_BASE_LEN],
    index: u32,
    n_chunks: u32,
    plaintext_len: u64,
    buf: Vec<u8>,
    filled: usize,
    ct_len: usize,
    done: bool,
    failed: bool,
}

fn chunk_ct_len(index: u32, n_chunks: u32, plaintext_len: u64) -> usize {
    let pt = if index + 1 == n_chunks {
        plaintext_len - index as u64 * crate::crypto::CHUNK_LEN as u64
    } else {
        crate::crypto::CHUNK_LEN as u64
    };
    pt as usize + crate::crypto::TAG_LEN
}

impl Drop for BlobPlaintext {
    fn drop(&mut self) {
        self.ck.zeroize();
        self.buf.zeroize();
    }
}

impl n0_future::Stream for BlobPlaintext {
    type Item = Result<Vec<u8>>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.done || this.failed {
            return Poll::Ready(None);
        }
        loop {
            if this.filled < this.ct_len {
                let n = {
                    let mut read_buf =
                        tokio::io::ReadBuf::new(&mut this.buf[this.filled..this.ct_len]);
                    match this.reader.as_mut().poll_read(cx, &mut read_buf) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Err(err)) => {
                            this.failed = true;
                            return Poll::Ready(Some(Err(
                                anyhow::Error::from(err).context("read blob"),
                            )));
                        }
                        Poll::Ready(Ok(())) => read_buf.filled().len(),
                    }
                };
                if n == 0 {
                    this.failed = true;
                    return Poll::Ready(Some(Err(anyhow::anyhow!(
                        "blob ended during chunk {}",
                        this.index
                    ))));
                }
                this.filled += n;
                continue;
            }

            let is_final = this.index + 1 == this.n_chunks;
            let pt = match crate::crypto::open_chunk(
                &this.buf[..this.ct_len],
                &this.ck,
                &this.nonce_base,
                this.index,
                is_final,
            ) {
                Ok(pt) => pt,
                Err(err) => {
                    this.failed = true;
                    return Poll::Ready(Some(Err(err)));
                }
            };
            this.buf[..this.ct_len].zeroize();
            this.index += 1;
            if this.index == this.n_chunks {
                this.done = true;
                this.buf.clear();
            } else {
                this.ct_len = chunk_ct_len(this.index, this.n_chunks, this.plaintext_len);
                this.buf.resize(this.ct_len, 0);
                this.filled = 0;
            }
            return Poll::Ready(Some(Ok(pt)));
        }
    }
}

/// Memorious's own relay, tried first by every device that has not been configured otherwise.
pub const MEMORIOUS_RELAY: &str = "https://relay.memorious.app";

/// The relay of the default config: Memorious's own, and nobody else's.
pub fn default_relay_map() -> Result<iroh::RelayMap> {
    let own: iroh::RelayUrl = MEMORIOUS_RELAY.parse().context("bad built-in relay url")?;
    Ok(iroh::RelayMap::from_iter([own]))
}

const NET_PORTS_KEY: &str = "net_ports";

/// The UDP ports (IPv4, IPv6) this device's endpoint was last bound to.
fn stored_ports(journal: &Journal) -> (Option<u16>, Option<u16>) {
    journal
        .store
        .meta_get(NET_PORTS_KEY)
        .ok()
        .flatten()
        .and_then(|b| serde_json::from_slice::<(Option<u16>, Option<u16>)>(&b).ok())
        .unwrap_or((None, None))
}

/// Keep the ports the endpoint ended up on, for the next start.
fn remember_ports(journal: &Journal, endpoint: &Endpoint) {
    let (mut v4, mut v6) = (None, None);
    for a in endpoint.bound_sockets() {
        match a {
            std::net::SocketAddr::V4(a) if a.port() != 0 => v4 = Some(a.port()),
            std::net::SocketAddr::V6(a) if a.port() != 0 => v6 = Some(a.port()),
            _ => {}
        }
    }
    if (v4, v6) != stored_ports(journal) {
        if let Ok(b) = serde_json::to_vec(&(v4, v6)) {
            let _ = journal.store.meta_set(NET_PORTS_KEY, &b);
        }
    }
}

/// Bind an iroh endpoint with this device's key, shaped by the journal's per-device net config (presets::N0 minus whatever the owner
/// turned off).
async fn bind_endpoint(journal: &Journal, secret_key: SecretKey) -> Result<(Endpoint, connect::Resolvers)> {
    let cfg = journal.net_config();
    let relay_mode = if cfg.relay_mode == "disabled" {
        iroh::RelayMode::Disabled
    } else {
        let map = iroh::RelayMap::empty();
        let mut own = Vec::new();
        if cfg.use_memorious {
            own.push(MEMORIOUS_RELAY.to_string());
        }
        own.extend(cfg.custom_relays.iter().filter(|c| c.enabled).map(|c| c.url.clone()));
        for u in own {
            let url: iroh::RelayUrl = u.parse().with_context(|| format!("bad relay url: {u}"))?;
            for (url, relay) in iroh::RelayMap::from_iter([url]).relays::<Vec<_>>().into_iter().map(|r| (r.url.clone(), r)) {
                map.insert(url, relay);
            }
        }
        iroh::RelayMode::Custom(map)
    };
    // The endpoint is bound twice at most: first on the UDP ports it had last time (an invite carries them, so a port that moved on every
    // start made every earlier invite point at nothing), then, if one of those is taken, on fresh ones.
    let build = |ports: Option<(Option<u16>, Option<u16>)>| -> Result<iroh::endpoint::Builder> {
        let mut builder = Endpoint::builder(presets::Minimal)
            .crypto_provider(crate::pq::provider())
            .secret_key(secret_key.clone())
            .relay_mode(relay_mode.clone());
        // iroh's port mapper probes the router (UPnP, PCP, NAT-PMP): local-network traffic, and iOS shows its "find devices on your
        // local network" prompt for it. It only helps reach across the internet, so a journal that stays off the internet (offline, or
        // local network only) never runs it.
        if !cfg.uses_internet() {
            builder = builder.portmapper_config(iroh::endpoint::PortmapperConfig::Disabled);
        }
        if let Some((v4, v6)) = ports {
            if let Some(port) = v4 {
                builder = builder
                    .bind_addr(std::net::SocketAddr::from(([0, 0, 0, 0], port)))
                    .map_err(|e| anyhow::anyhow!("bad ipv4 port {port}: {e:?}"))?;
            }
            if let Some(port) = v6 {
                // IPv6 is optional: a host without it still starts
                builder = builder
                    .bind_addr_with_opts(
                        std::net::SocketAddr::new(std::net::IpAddr::V6(std::net::Ipv6Addr::UNSPECIFIED), port),
                        iroh::endpoint::BindOpts::default().set_is_required(false),
                    )
                    .map_err(|e| anyhow::anyhow!("bad ipv6 port {port}: {e:?}"))?;
            }
        }
        Ok(builder)
    };
    let stored = stored_ports(journal);
    let endpoint = match stored {
        (None, None) => build(None)?.bind().await.context("bind iroh endpoint")?,
        ports => match build(Some(ports))?.bind().await {
            Ok(ep) => ep,
            Err(e) => {
                tracing::debug!("could not reuse the last ports {ports:?} ({e:#}); binding new ones");
                build(None)?.bind().await.context("bind iroh endpoint")?
            }
        },
    };
    remember_ports(journal, &endpoint);
    #[cfg_attr(target_os = "ios", allow(unused_mut))]
    let mut resolvers = connect::Resolvers::default();
    // not on iOS: raw multicast there needs Apple's entitlement; the app uses the system Bonjour instead (lan.rs)
    #[cfg(not(target_os = "ios"))]
    if cfg.local_discovery {
        // best effort: a host with no multicast (a container, a locked-down network) simply has no local discovery
        match iroh_mdns_address_lookup::MdnsAddressLookup::builder().build(endpoint.id()) {
            Ok(mdns) => {
                if let Ok(services) = endpoint.address_lookup() {
                    services.add(mdns.clone());
                }
                resolvers.mdns = Some(mdns);
            }
            Err(e) => tracing::debug!("local discovery unavailable: {e:#}"),
        }
    }
    Ok((endpoint, resolvers))
}

fn start_router(
    endpoint: &Endpoint,
    journal: &Arc<Journal>,
    blobs: &BlobStore,
    fetch_gate: &Arc<FetchGate>,
    embedder: &crate::mcp_quic::SharedEmbedder,
) -> Router {
    let proto = SyncProto { journal: journal.clone(), blobs: blobs.clone(), endpoint: endpoint.clone(), fetch_gate: fetch_gate.clone() };
    let blobs_proto = Gated { inner: BlobsProtocol::new(blobs, None), journal: journal.clone() };
    Router::builder(endpoint.clone())
        .accept(SYNC_ALPN, proto)
        .accept(iroh_blobs::ALPN, blobs_proto)
        .accept(crate::mcp_quic::MCP_ALPN, crate::mcp_quic::McpProto { journal: journal.clone(), embedder: embedder.clone() })
        .spawn()
}

impl Node {
    /// Bind an endpoint, register sync + blobs protocols, and start accepting.
    pub async fn spawn(journal: Journal) -> Result<Self> {
        Self::spawn_with_gc_interval(journal, DEFAULT_GC_INTERVAL).await
    }

    /// `spawn` with an explicit blob-GC cadence (tests use a fast one).
    pub async fn spawn_with_gc_interval(journal: Journal, gc_interval: Duration) -> Result<Self> {
        journal.grandfather_known_peers()?;
        // what retention lets this device drop is announced to the network (it used to be silent)
        let _ = journal.announce_retention_releases(unix_now_ms());
        let journal = Arc::new(journal);
        let fs_store = {
            // Retention: the event log is the only GC root. Before each GC pass
            // iroh-blobs asks us which hashes are live; we answer "everything
            // the log references, minus what retention.rs says this device may
            // drop". Ingest tags are removed once the capture event exists
            // (see `drop_ingest_tag`), so a tag only ever protects an
            // in-flight capture.
            let protect_journal = journal.clone();
            let cb: iroh_blobs::store::ProtectCb = Arc::new(move |live: &mut HashSet<Hash>| {
                let journal = protect_journal.clone();
                Box::pin(async move {
                    match live_blob_hashes(&journal) {
                        Ok(hashes) => {
                            live.extend(hashes);
                            iroh_blobs::store::ProtectOutcome::Continue
                        }
                        Err(err) => {
                            tracing::warn!("retention: skipping GC pass: {err:#}");
                            iroh_blobs::store::ProtectOutcome::Abort
                        }
                    }
                })
            });
            let root = journal.blobs_dir();
            let mut options = iroh_blobs::store::fs::options::Options::new(&root);
            options.gc = Some(iroh_blobs::store::GcConfig {
                interval: gc_interval,
                add_protected: Some(cb),
            });
            FsStore::load_with_opts(root.join("blobs.db"), options).await?
        };
        let blobs: BlobStore = fs_store.clone().into();
        drop_ingest_tags_for_referenced(&blobs, &journal).await?;

        // Endpoint identity is per-device and persistent, so peers can re-dial us.
        let secret_key = match journal.store.meta_get("endpoint_secret")? {
            Some(bytes) => {
                let arr: [u8; 32] = bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| anyhow::anyhow!("malformed endpoint secret"))?;
                SecretKey::from_bytes(&arr)
            }
            None => {
                let key = SecretKey::generate();
                journal.store.meta_set("endpoint_secret", &key.to_bytes())?;
                key
            }
        };

        let (endpoint, resolvers) = bind_endpoint(&journal, secret_key).await?;

        let fetch_gate = Arc::new(FetchGate::new());
        let embedder: crate::mcp_quic::SharedEmbedder = Arc::default();
        let router = start_router(&endpoint, &journal, &blobs, &fetch_gate, &embedder);

        // "Alive" heartbeat for the Peers page: mark this device alive in the current 5-minute slot, now and every minute
        // while the node exists (the task ends when the journal is dropped).
        let _ = journal.touch_alive(unix_now_ms());
        {
            let weak = Arc::downgrade(&journal);
            tokio::spawn(async move {
                let mut tick = tokio::time::interval(Duration::from_secs(60));
                loop {
                    tick.tick().await;
                    match weak.upgrade() {
                        Some(j) => {
                            let _ = j.touch_alive(unix_now_ms());
                        }
                        None => break,
                    }
                }
            });
        }

        // every device tells the log where it can be reached, so every other one can find it (mesh.rs); and the peers it let in before the
        // network recorded such decisions (membership.rs) are recorded now
        let _ = journal.publish_own_endpoint(&endpoint.id().to_string());
        let _ = journal.publish_missing_accepts();
        let node = Self {
            sync_state: SyncState::default(),
            journal,
            blobs,
            endpoint: std::sync::RwLock::new(endpoint.clone()),
            router: tokio::sync::Mutex::new(router),
            resolvers: std::sync::RwLock::new(resolvers),
            _fs_store: fs_store,
            fetch_gate,
            embedder,
            lan: Arc::new(lan::LanState::default()),
        };
        node.lan_refresh();
        Ok(node)
    }

    /// Redeem a ticket: create the local journal from its secret, pull the
    /// event log, and prove the master password — but leave media blobs for a
    /// later [`Self::sync_with`], so joining a media-heavy journal is usable
    /// immediately. The ticket authorizes replication; the password (entered
    /// separately, never in the ticket) authorizes reading — proven by
    /// unwrapping a media key from the event log, so a typo can't silently
    /// produce a journal whose media never decrypts.
    pub async fn pair_from_ticket(
        root: &Path,
        ticket: &str,
        password: &str,
    ) -> Result<(Self, SyncReport)> {
        let (node, report, _) = Self::pair_from_ticket_inner(root, ticket, password, true, false, None).await?;
        Ok((node, report))
    }

    /// [`Self::pair_from_ticket`], but a master password that does not decrypt the journal is not the end of the join: once the
    /// other device has accepted this one, progress moves to `NeedsPasscode` and the join waits for `provide_passcode` (retrying
    /// costs no new knock and no new approval: the identity is kept and the other device already allows it). `password_is_a_guess`
    /// = the first password came from a person (so a mismatch is "wrong"), not from a default. Also returns the password that
    /// worked. One join at a time per process, decided before anything on disk is touched.
    pub async fn pair_from_ticket_prompting(
        root: &Path,
        ticket: &str,
        password: &str,
        password_is_a_guess: bool,
    ) -> Result<(Self, SyncReport, String)> {
        Self::pair_from_ticket_inner(root, ticket, password, password_is_a_guess, true, None).await
    }

    /// [`Self::pair_from_ticket_prompting`] with the network settings this device joins with. The node starts with them, so the join
    /// itself (the knock, the first sync) only uses the channels chosen: local network, internet relays, or both.
    pub async fn pair_from_ticket_prompting_with(
        root: &Path,
        ticket: &str,
        password: &str,
        password_is_a_guess: bool,
        net: NetConfig,
    ) -> Result<(Self, SyncReport, String)> {
        Self::pair_from_ticket_inner(root, ticket, password, password_is_a_guess, true, Some(net)).await
    }

    /// `prompt` false: a master password that does not decrypt the journal fails the join (CLI, scripts, tests).
    async fn pair_from_ticket_inner(
        root: &Path,
        ticket: &str,
        password: &str,
        password_is_a_guess: bool,
        prompt: bool,
        net: Option<NetConfig>,
    ) -> Result<(Self, SyncReport, String)> {
        let ticket = JournalTicket::decode(ticket)?;
        let peer_addr = ticket.addr()?;
        let key = load_join_identity(root)?;
        let device = load_join_device(root)?;
        let guard = AskGuard::begin(
            format!("join:{}", root.display()),
            crate::trust::knock_code(&SecretKey::from_bytes(&key).public().to_string()),
        )?;
        let mut password = password.to_string();
        let mut wrong = password_is_a_guess;
        loop {
            let journal = Journal::init_with_secret_as(root, ticket.secret, &password, Some(&device))?;
            if let Some(cfg) = &net {
                journal.set_net_config(cfg)?; // before the node starts: the join must not touch a channel that was not chosen
            }
            // From here on a failure must not leave the half-made journal behind: `init_with_secret` refuses to run over an
            // existing db.sqlite, so a peer that was unreachable (or a mistyped password) would otherwise turn every retry
            // into "journal already exists" and, on next launch, into an empty journal that asks to be unlocked.
            if let Err(e) = apply_join_identity(&journal, root, true) {
                Journal::discard_created(root);
                return Err(e);
            }
            let node = match Self::spawn(journal).await {
                Ok(node) => node,
                Err(e) => {
                    Journal::discard_created(root);
                    return Err(e);
                }
            };
            match Self::ask_and_prove(&node, &peer_addr, &guard, prompt).await {
                Ok(report) => {
                    forget_join_identity(root); // the journal owns the key now
                    return Ok((node, report, password));
                }
                Err(e) if prompt && e.downcast_ref::<WrongPasscode>().is_some() => {
                    node.shutdown().await;
                    Journal::discard_created(root);
                    password = Self::wait_for_passcode(&guard, wrong).await?;
                    wrong = true;
                }
                Err(e) => {
                    node.shutdown().await;
                    Journal::discard_created(root);
                    return Err(e);
                }
            }
        }
    }

    /// Keep asking the device at `addr` to let this one in, for up to [`ASK_WAIT`]: it may be off (we retry until it is reachable)
    /// and its owner has to open it and tap accept (it holds our knock meanwhile). Idempotent: one loop at a time per process, a
    /// second call fails with [`AlreadyAsking`] rather than knocking again; and every attempt comes from this node's one endpoint,
    /// which the other side keys its knock by, so it only ever holds one. Returns the first sync report that goes through.
    pub async fn ask_to_join(&self, addr: &EndpointAddr) -> Result<SyncReport> {
        let id = self.ep().id().to_string();
        let guard = AskGuard::begin(format!("node:{id}"), crate::trust::knock_code(&id))?;
        self.ask_loop(addr, &guard, true).await
    }

    /// `retry_unreachable`: keep trying while the other device is off (an app showing progress) rather than failing at once (CLI, scripts).
    /// A closed door (waiting to be accepted) is always waited on.
    async fn ask_loop(&self, addr: &EndpointAddr, guard: &AskGuard, retry_unreachable: bool) -> Result<SyncReport> {
        let started = std::time::Instant::now();
        loop {
            // an attempt can take 10s to give up on an offline peer: watch for "stop asking" meanwhile
            let attempt = self.sync_events_with(addr);
            tokio::pin!(attempt);
            let result = loop {
                tokio::select! {
                    r = &mut attempt => break r,
                    _ = tokio::time::sleep(Duration::from_millis(200)) => {
                        if ASK_CANCEL.load(std::sync::atomic::Ordering::SeqCst) {
                            bail!("cancelled");
                        }
                    }
                }
            };
            match result {
                Ok(r) => return Ok(r),
                Err(e) => {
                    let state = if e.downcast_ref::<Knocking>().is_some() {
                        AskState::Knocking
                    } else if retry_unreachable && is_unreachable(&e) {
                        AskState::Unreachable
                    } else {
                        return Err(e);
                    };
                    guard.note(state);
                    if ASK_CANCEL.load(std::sync::atomic::Ordering::SeqCst) {
                        bail!("cancelled");
                    }
                    if started.elapsed() >= ASK_WAIT {
                        return Err(match state {
                            AskState::Knocking => anyhow::anyhow!("not accepted within 15 minutes: open the other device and accept this one, then try again"),
                            AskState::Unreachable | AskState::NeedsPasscode => e.context("the other device never came online within 15 minutes"),
                        });
                    }
                    tokio::time::sleep(ASK_RETRY).await;
                }
            }
        }
    }

    /// The network half of pairing: ask until accepted and pull the event log, then prove the master password by unwrapping a
    /// key from it. A password that does not match is [`WrongPasscode`], not a failure of the join.
    async fn ask_and_prove(node: &Self, peer_addr: &EndpointAddr, guard: &AskGuard, retry_unreachable: bool) -> Result<SyncReport> {
        let report = match node.ask_loop(peer_addr, guard, retry_unreachable).await {
            Ok(r) => r,
            // The door is derived from the master password, so a wrong one is refused before anything else happens, and (for a join
            // that can ask) it is the same "needs the password" state as a password that does not decrypt the journal.
            Err(e) if retry_unreachable && e.downcast_ref::<BadDoor>().is_some() => return Err(WrongPasscode.into()),
            Err(e) => return Err(e),
        };
        match node.journal.prove_password() {
            Ok(true) => Ok(report),
            Ok(false) => bail!(
                "this journal carries no password proof yet — open it once on the device \
                 that created it (with a current build), then join again"
            ),
            Err(e) if format!("{e:#}").contains("master password doesn't match") => {
                tracing::warn!("join: master password does not match — {}", node.journal.proof_report());
                Err(WrongPasscode.into())
            }
            Err(e) => Err(e),
        }
    }

    /// Wait for the owner to type the master password (`provide_passcode`), up to 15 minutes.
    async fn wait_for_passcode(guard: &AskGuard, wrong: bool) -> Result<String> {
        *PASSCODE.lock().unwrap() = None;
        guard.needs_passcode(wrong);
        let started = std::time::Instant::now();
        loop {
            if let Some(p) = PASSCODE.lock().unwrap().take() {
                return Ok(p);
            }
            if ASK_CANCEL.load(std::sync::atomic::Ordering::SeqCst) {
                bail!("cancelled");
            }
            if started.elapsed() >= ASK_WAIT {
                bail!("no master password entered within 15 minutes");
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Join a network as a **write-only** peer: a full peer in code that pulls nothing. It takes the ticket's journal secret (and
    /// the master password for its own storage and media keys), keeps its own events, and pushes them when it syncs. Bring it up,
    /// capture, `sync_events_with` the ticket's address, then throw the data directory away: the events live on in the network.
    /// Unlike a normal join it does not verify the password against the network's proofs (that would mean pulling).
    pub async fn join_write_only(root: &Path, ticket: &str, password: &str) -> Result<Self> {
        let ticket = JournalTicket::decode(ticket)?;
        let journal = Journal::init_with_secret(root, ticket.secret, password)?;
        journal.set_write_only(true)?;
        Self::spawn(journal).await
    }

    /// [`Self::pair_from_ticket`] plus the full media fetch, for callers that
    /// want everything before returning (CLI join).
    pub async fn join_from_ticket(
        root: &Path,
        ticket: &str,
        password: &str,
    ) -> Result<(Self, SyncReport)> {
        let (node, report, _) = Self::join_from_ticket_inner(root, ticket, password, true, false).await?;
        Ok((node, report))
    }

    /// [`Self::join_from_ticket`] over [`Self::pair_from_ticket_prompting`]: also returns the master password that worked.
    pub async fn join_from_ticket_prompting(
        root: &Path,
        ticket: &str,
        password: &str,
        password_is_a_guess: bool,
    ) -> Result<(Self, SyncReport, String)> {
        Self::join_from_ticket_inner(root, ticket, password, password_is_a_guess, true).await
    }

    async fn join_from_ticket_inner(
        root: &Path,
        ticket: &str,
        password: &str,
        password_is_a_guess: bool,
        prompt: bool,
    ) -> Result<(Self, SyncReport, String)> {
        let (node, mut report, used) = Self::pair_from_ticket_inner(root, ticket, password, password_is_a_guess, prompt, None).await?;
        let peer_addr = JournalTicket::decode(ticket)?.addr()?;
        report.blobs_fetched = fetch_missing_blobs(
            &node.ep(),
            &node.blobs,
            &node.journal,
            &peer_addr,
            &node.fetch_gate,
        )
        .await
        .context("fetch blobs")?;
        Ok((node, report, used))
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    /// Write ephemeral shared state (see `ephemeral.rs`): kept in step with the other peers, never part of the event log.
    pub fn eph_set(&self, key: &str, value: serde_json::Value) -> Result<crate::ephemeral::EphItem> {
        self.journal.eph_set(key, value)
    }

    pub fn endpoint(&self) -> Endpoint {
        self.ep()
    }

    fn ep(&self) -> Endpoint {
        self.endpoint.read().unwrap().clone()
    }

    /// The ping loop tells the node when the next scheduled sync is due, so the Peers page can say "sends in 4 min".
    pub fn set_sync_schedule(&self, next_ms: i64, interval_ms: u64) {
        let mut sc = self.sync_state.schedule.lock().unwrap();
        sc.next_ms = next_ms;
        sc.interval_ms = interval_ms;
    }

    /// Announce a "push soon" after `delay` (new local data). Returns a generation; only the latest nudge of a burst should
    /// act, which it asks with [`Self::nudge_take`] once the delay has passed.
    pub fn nudge_begin(&self, delay: Duration) -> u64 {
        let mut sc = self.sync_state.schedule.lock().unwrap();
        sc.nudge_gen += 1;
        sc.nudge_at_ms = unix_now_ms() + delay.as_millis() as i64;
        sc.nudge_gen
    }

    /// True (and the nudge is cleared) when `gen` is still the latest nudge.
    pub fn nudge_take(&self, gen: u64) -> bool {
        let mut sc = self.sync_state.schedule.lock().unwrap();
        if sc.nudge_gen == gen {
            sc.nudge_at_ms = 0;
            true
        } else {
            false
        }
    }

    /// This node's endpoint id (what peers know us by).
    pub fn endpoint_id(&self) -> iroh::EndpointId {
        self.ep().id()
    }

    /// Our current address, waiting briefly for direct addresses to be discovered.
    pub fn addr(&self) -> EndpointAddr {
        self.ep().addr()
    }

    /// Wait until the address is dialable (has at least one transport addr).
    pub async fn dialable_addr(&self) -> Result<EndpointAddr> {
        for _ in 0..100 {
            let addr = self.ep().addr();
            if !addr.addrs.is_empty() {
                return Ok(addr);
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        bail!("endpoint never became dialable");
    }

    /// Our address as we tell it to a peer: with the home relay when one is configured, waiting a moment for it to be learned (it comes
    /// after the first direct address, e.g. just after a restart). A peer that stores an address without it can reach us on the same
    /// network but not over the internet.
    async fn addr_with_relay(&self) -> EndpointAddr {
        let mut addr = self.dialable_addr().await.unwrap_or_else(|_| self.ep().addr());
        if self.journal.net_config().relay_mode != "disabled" {
            for _ in 0..40 {
                if addr.relay_urls().next().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                addr = self.ep().addr();
            }
        }
        addr
    }

    /// Opt this node's MCP-over-QUIC search into meaning-based matching.
    pub fn set_embedder(&self, e: Arc<dyn crate::search::Embedder>) {
        *self.embedder.write().unwrap() = Some(e);
    }

    /// Mint a revocable MCP-only agent key and return the ticket a bridge
    /// dials with. The key is not the journal secret: it cannot sync.
    pub async fn mint_agent_ticket(&self, name: &str) -> Result<String> {
        let key = crate::mcp_quic::mint_key(&self.journal, name)?;
        let mut addr = self.dialable_addr().await?;
        // A ticket without the home relay only works on the LAN. The relay is
        // learned a moment after the first direct address, so wait a little
        // (best effort — a relay-less config, or an offline host, just skips).
        if self.journal.net_config().relay_mode != "disabled" {
            for _ in 0..60 {
                if addr.relay_urls().next().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                addr = self.ep().addr();
            }
        }
        Ok(crate::mcp_quic::AgentTicket::new(key, &addr).encode())
    }

    pub fn agent_keys(&self) -> Result<Vec<crate::mcp_quic::AgentKey>> {
        crate::mcp_quic::list_keys(&self.journal)
    }

    pub fn revoke_agent_key(&self, id: &str) -> Result<()> {
        crate::mcp_quic::revoke_key(&self.journal, id)
    }

    /// [`Self::ticket`], with the home relay in it when this device uses relays: the relay is learned a moment after the first direct
    /// address (just after a start, or a change of sync switches), and an invite made before that would say "no relay" for a device that
    /// has one. Waits a few seconds for it; a device that uses no relay does not wait.
    pub async fn ticket_with_relay(&self) -> Result<String> {
        let addr = self.addr_with_relay().await;
        if addr.addrs.is_empty() {
            bail!("endpoint address not ready yet");
        }
        Ok(JournalTicket::new(self.journal.secret(), &addr).encode())
    }

    /// Pairing ticket for this journal, pointing at this peer.
    pub fn ticket(&self) -> Result<String> {
        let addr = self.ep().addr();
        if addr.addrs.is_empty() {
            bail!("endpoint address not ready yet");
        }
        Ok(JournalTicket::new(self.journal.secret(), &addr).encode())
    }

    /// Store media bytes in the blob store and append a capture event referencing them.
    /// Audio captured this way is `AudioKind::Voice`; use `capture_audio` for music.
    pub async fn capture_blob(&self, kind: MediaKind, bytes: Vec<u8>) -> Result<Event> {
        self.capture_blob_with_intent(kind, bytes, false).await
    }

    /// `will_enrich` = "this peer intends to enrich this capture itself" — others
    /// hold off for the grace period.
    pub async fn capture_blob_with_intent(
        &self,
        kind: MediaKind,
        bytes: Vec<u8>,
        will_enrich: bool,
    ) -> Result<Event> {
        self.capture_with(kind, bytes, AudioKind::Voice, will_enrich).await
    }

    /// Audio capture with its kind decided up front (retention.rs). Music is
    /// never enriched, so `will_enrich` only applies to voice.
    pub async fn capture_audio(&self, bytes: Vec<u8>, audio_kind: AudioKind) -> Result<Event> {
        self.capture_audio_with_intent(bytes, audio_kind, false).await
    }

    pub async fn capture_audio_with_intent(
        &self,
        bytes: Vec<u8>,
        audio_kind: AudioKind,
        will_enrich: bool,
    ) -> Result<Event> {
        let will_enrich = will_enrich && audio_kind == AudioKind::Voice;
        self.capture_with(MediaKind::Audio, bytes, audio_kind, will_enrich).await
    }

    async fn capture_with(
        &self,
        kind: MediaKind,
        bytes: Vec<u8>,
        audio_kind: AudioKind,
        will_enrich: bool,
    ) -> Result<Event> {
        let (payload, tag) = self.seal_and_store(kind, bytes, audio_kind).await?;
        let event = self.journal.store.append_local(
            self.journal.device_id(),
            crate::event::EventKind::Capture,
            payload,
            will_enrich,
        )?;
        self.drop_ingest_tag(tag).await;
        Ok(event)
    }

    /// Once the capture event exists the log protects the blob; the ingest
    /// tag would otherwise pin it past retention forever. Best effort — a
    /// leftover tag is cleaned up at the next spawn.
    async fn drop_ingest_tag(&self, tag: iroh_blobs::api::tags::TagInfo) {
        if let Err(err) = self.blobs.tags().delete(tag.name).await {
            tracing::debug!("ingest tag not dropped: {err:#}");
        }
    }

    /// Media capture with an explicit `recorded_at` (import tool).
    pub async fn capture_blob_at(
        &self,
        kind: MediaKind,
        bytes: Vec<u8>,
        recorded_at: i64,
    ) -> Result<Event> {
        let (payload, tag) = self.seal_and_store(kind, bytes, AudioKind::Voice).await?;
        let event = self.journal.store.append_local_at(
            self.journal.device_id(),
            crate::event::EventKind::Capture,
            payload,
            false,
            recorded_at,
        )?;
        self.drop_ingest_tag(tag).await;
        Ok(event)
    }

    /// Encrypt-at-ingest: seal plaintext under a fresh content key, store the
    /// ciphertext (the blob identity is the ciphertext hash), wrap the key
    /// into the payload. The blob store never sees plaintext.
    async fn seal_and_store(
        &self,
        kind: MediaKind,
        bytes: Vec<u8>,
        audio_kind: AudioKind,
    ) -> Result<(Payload, iroh_blobs::api::tags::TagInfo)> {
        let size = bytes.len() as u64;
        let mut sealed = tokio::task::spawn_blocking(move || crate::crypto::seal(&bytes)).await??;
        let envelope = self.journal.wrap_blob_keys(&sealed)?;
        let ciphertext = std::mem::take(&mut sealed.ciphertext);
        let tag = self.blobs.add_bytes(ciphertext).await?;
        let payload =
            Payload::media_audio_kind(kind, tag.hash.to_hex().to_string(), size, envelope, audio_kind);
        Ok((payload, tag))
    }

    /// Whole blob plaintext, by (ciphertext) hex hash: fetch, unwrap the
    /// content key from the referencing capture event, decrypt.
    ///
    /// This holds the ciphertext and the plaintext at once. The HTTP media
    /// route serves many blobs together and must use [`Self::open_blob`]
    /// instead, which decrypts one chunk at a time.
    pub async fn blob_bytes(&self, hash_hex: &str) -> Result<Vec<u8>> {
        let hash: Hash = hash_hex.parse().context("bad blob hash")?;
        let (capture_event_id, payload) = self
            .journal
            .store
            .capture_for_hash(hash_hex)?
            .context("no capture references this blob")?;
        let original = payload
            .blob_crypto()
            .context("not a media payload")?;
        // A master-password rotation since this was captured leaves the
        // original envelope wrapped under the old key forever (events are
        // immutable) — try every envelope this capture has had for the one
        // that matches whatever key *this* device currently has active.
        let (ck, nonce_base) = self.journal.unwrap_capture_blob_keys(&capture_event_id, original)?;
        let ciphertext = self.blobs.get_bytes(hash).await?;
        tokio::task::spawn_blocking(move || crate::crypto::open(&ciphertext, &ck, &nonce_base))
            .await?
    }

    /// Plaintext of one stored blob, decrypted a chunk at a time.
    ///
    /// The chunk size is the seal size (64 KiB plus its tag). Callers that
    /// pull the stream and drop each chunk — the HTTP media handler — keep
    /// a few kilobytes per request instead of a copy of the file.
    pub async fn open_blob(
        &self,
        hash_hex: &str,
    ) -> std::result::Result<OpenedBlob, BlobOpenError> {
        let hash: Hash = hash_hex
            .parse()
            .map_err(|e| BlobOpenError::Unavailable(anyhow::anyhow!("bad blob hash: {e}")))?;
        let (capture_event_id, payload) = self
            .journal
            .store
            .capture_for_hash(hash_hex)
            .map_err(BlobOpenError::Unavailable)?
            .ok_or(BlobOpenError::Unreferenced)?;
        let kind = payload.media_kind().ok_or(BlobOpenError::Unreferenced)?;
        let len = payload.media_len().ok_or(BlobOpenError::Unreferenced)?;
        let original = payload
            .blob_crypto()
            .ok_or_else(|| BlobOpenError::Unavailable(anyhow::anyhow!("not a media payload")))?;
        let (ck, nonce_base) = self
            .journal
            .unwrap_capture_blob_keys(&capture_event_id, original)
            .map_err(BlobOpenError::Unavailable)?;
        let n_chunks = len.div_ceil(crate::crypto::CHUNK_LEN as u64).max(1);
        if n_chunks > u32::MAX as u64 {
            return Err(BlobOpenError::Unavailable(anyhow::anyhow!("blob too large")));
        }
        // Refuse before the first plaintext byte if the stored ciphertext is
        // missing or not the length `seal` would have written for `len`.
        let expected = len + n_chunks * crate::crypto::TAG_LEN as u64;
        match self
            .blobs
            .status(hash)
            .await
            .map_err(|e| BlobOpenError::Unavailable(e.into()))?
        {
            iroh_blobs::api::blobs::BlobStatus::Complete { size } if size == expected => {}
            iroh_blobs::api::blobs::BlobStatus::Complete { size } => {
                return Err(BlobOpenError::Unavailable(anyhow::anyhow!(
                    "blob length {size} does not match sealed plaintext {len}"
                )));
            }
            iroh_blobs::api::blobs::BlobStatus::NotFound
            | iroh_blobs::api::blobs::BlobStatus::Partial { .. } => {
                return Err(BlobOpenError::Unavailable(anyhow::anyhow!(
                    "blob not on this device"
                )));
            }
        }
        let n_chunks = n_chunks as u32;
        let ct_len = chunk_ct_len(0, n_chunks, len);
        Ok(OpenedBlob {
            kind,
            len,
            plaintext: BlobPlaintext {
                reader: Box::pin(self.blobs.reader(hash)),
                ck,
                nonce_base,
                index: 0,
                n_chunks,
                plaintext_len: len,
                buf: vec![0u8; ct_len],
                filled: 0,
                ct_len,
                done: false,
                failed: false,
            },
        })
    }

    pub async fn has_blob(&self, hash_hex: &str) -> Result<bool> {
        let hash: Hash = hash_hex.parse().context("bad blob hash")?;
        Ok(self.blobs.has(hash).await?)
    }

    /// This device's media tally — what it tells peers in the handshake and
    /// what the status screen shows for "this device".
    pub async fn media_held(&self) -> Result<MediaHeld> {
        media_held(&self.blobs, &self.journal).await
    }

    /// Referenced blobs this device does not hold and is still waiting for:
    /// not let go by retention, not declared lost. Each row names the capture
    /// that references it, so a human can decide whether it is `media_lost`.
    pub async fn missing_media(&self) -> Result<Vec<serde_json::Value>> {
        let policy = self.journal.retention_policy()?;
        let evictable: HashSet<String> = self
            .journal
            .evictable_blob_hashes(&policy, unix_now_ms())?
            .into_iter()
            .collect();
        let lost = self.journal.lost_blob_hashes()?;
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for hex in self.journal.store.referenced_blob_hashes()? {
            if evictable.contains(&hex) || lost.contains(&hex) || !seen.insert(hex.clone()) {
                continue;
            }
            let hash: Hash = hex.parse().context("bad hash in log")?;
            if self.blobs.has(hash).await? {
                continue;
            }
            let capture = self.journal.store.capture_for_hash(&hex)?;
            let (event_id, kind) = match &capture {
                Some((id, p)) => (Some(id.clone()), p.media_kind().map(|k| format!("{k:?}").to_lowercase())),
                None => (None, None),
            };
            let recorded_at = match &event_id {
                Some(id) => self.journal.store.get_event(id)?.map(|e| e.recorded_at),
                None => None,
            };
            out.push(serde_json::json!({"hash": hex, "capture": event_id, "kind": kind, "recorded_at": recorded_at}));
        }
        Ok(out)
    }

    /// One full sync round-trip with the peer at `addr`: events, then media.
    pub async fn sync_with(&self, addr: &EndpointAddr) -> Result<SyncReport> {
        if self.journal.is_isolated()? {
            anyhow::bail!("this device is isolated: end isolation before syncing");
        }
        let mut report = self.sync_events_with(addr).await?;
        if self.journal.is_write_only()? {
            return Ok(report); // nothing to fetch: a write-only peer references no one else's media
        }
        report.blobs_fetched = fetch_missing_blobs(
            &self.ep(),
            &self.blobs,
            &self.journal,
            addr,
            &self.fetch_gate,
        )
        .await
        .context("fetch blobs")?;
        let _ = self.publish_media_report_if_due().await;
        Ok(report)
    }

    /// Event-log-only round-trip: timelines converge, media stays deferred. Records the attempt (in flight, then how it went)
    /// for the Peers page.
    pub async fn sync_events_with(&self, addr: &EndpointAddr) -> Result<SyncReport> {
        self.sync_events_with_reach(addr, None).await
    }

    /// [`Self::sync_events_with`], telling `reached` the moment the peer has answered the handshake: from there the peer is known to be
    /// there, and only the transfer is left. A caller with a short budget for *reaching* peers (the ping) uses it so that a slow transfer
    /// is not mistaken for an unreachable peer, and cut off.
    pub async fn sync_events_with_reach(&self, addr: &EndpointAddr, reached: Option<Arc<tokio::sync::Notify>>) -> Result<SyncReport> {
        let guard = AttemptGuard::begin(&self.sync_state, addr.id.to_string());
        let result = self.sync_events_with_inner(addr, &reached).await;
        if result.is_ok() {
            self.note_good(addr).await;
            // a key change by another device may have just arrived with its new content roots
            let _ = self.journal.load_roots();
        }
        guard.finish(result.as_ref().err().map(|e| format!("{e:#}")));
        result
    }

    async fn sync_events_with_inner(&self, addr: &EndpointAddr, reached: &Option<Arc<tokio::sync::Notify>>) -> Result<SyncReport> {
        if self.journal.is_isolated()? {
            anyhow::bail!("this device is isolated: end isolation before syncing");
        }
        let conn = self.connect_ladder(addr, SYNC_ALPN).await?;
        let (mut send, mut recv) = conn.open_bi().await?;

        // The door is a challenge-response: each side adds a fresh nonce, so nothing recorded from one sync works in the next.
        let door = self.journal.door();
        let my_nonce = crate::crypto::door_proof::nonce();
        write_msg(&mut send, &Msg::Begin { nonce: my_nonce, network: self.journal.network_name(), epoch: self.journal.network_epoch() }).await?;
        let (their_nonce, their_network, their_epoch) = match read_msg(&mut recv).await {
            Ok(Some(Msg::Challenge { nonce, network, epoch })) => (nonce, network, epoch),
            other => {
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                if knocked_back(&conn) {
                    return Err(Knocking { code: crate::trust::knock_code(&self.ep().id().to_string()) }.into());
                }
                match other {
                    Ok(Some(other)) => bail!("protocol violation: expected Challenge, got {other:?}"),
                    Ok(None) => bail!("the other device closed the connection during the handshake (is it the same journal?)"),
                    Err(e) => return Err(e),
                }
            }
        };

        let my_addr = self.addr_with_relay().await;
        let _ = self.journal.touch_alive(unix_now_ms());
        write_msg(
            &mut send,
            &Msg::Hello {
                auth: crate::crypto::door_proof::hello(&door, &my_nonce, &their_nonce),
                heads: self.journal.store.heads()?,
                addr: AddrWire::from_addr(&my_addr),
                device: Some(self.journal.device_id().to_string()),
                media: self.media_held().await.ok(),
                receive: self.journal.is_write_only()?.then_some(false),
                alive: self.journal.alive_self().ok(),
                network: Some(self.journal.network_name()),
                eph: Some(true),
            },
        )
        .await?;

        let mut peer_eph = false;
        let first = read_msg(&mut recv).await;
        let (peer_heads, peer_device, peer_media, peer_receive, peer_alive) = match first {
            Ok(Some(Msg::HelloAck { proof, heads, device, media, receive, alive, network, eph, .. })) => {
                // The other end must hold the door too, not just be the endpoint id we dialled.
                if !crate::crypto::door_proof::same(&proof, &crate::crypto::door_proof::ack(&door, &my_nonce, &their_nonce)) {
                    bail!("the other device did not prove it holds this network's keys");
                }
                let _ = self.journal.observe_network(&their_network, their_epoch, true);
                peer_eph = eph == Some(true);
                if let Some(n) = &network {
                    let _ = self.journal.store.meta_set(&format!("peer_network:{}", addr.id), n.as_bytes());
                }
                (heads, device, media, receive, alive)
            }
            other => {
                // the close code may land a moment after the stream ends
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                if knocked_back(&conn) {
                    return Err(Knocking { code: crate::trust::knock_code(&self.ep().id().to_string()) }.into());
                }
                if bad_door(&conn) {
                    // Refused. If that device is further along (a higher epoch), the keys were changed elsewhere: say so.
                    let _ = self.journal.observe_network(&their_network, their_epoch, false);
                    return Err(BadDoor.into());
                }
                match other {
                    Ok(Some(other)) => bail!("protocol violation: expected HelloAck, got {other:?}"),
                    Ok(None) => bail!("the other device closed the connection during the handshake (is it the same journal?)"),
                    Err(e) => return Err(e),
                }
            }
        };

        // the peer answered: from here it is only the transfer
        if let Some(n) = reached {
            n.notify_one();
        }

        // Receive what we're missing.
        let write_only = self.journal.is_write_only()?;
        let mut report = SyncReport::default();
        loop {
            match read_msg(&mut recv).await? {
                // a write-only peer takes nothing in, even from a peer that sends anyway
                Some(Msg::Event(_)) if write_only => {}
                Some(Msg::Event(ev)) => {
                    if self.journal.store.insert_remote(&ev)? {
                        report.received += 1;
                    }
                }
                Some(Msg::EndEvents) => break,
                Some(other) => bail!("protocol violation: expected Event/EndEvents, got {other:?}"),
                None => bail!("the other device closed the connection mid-sync"),
            }
        }

        // Send what the peer is missing, a page at a time. The whole missing log used to
        // sit in one Vec for the length of a relay transfer (minutes, on a rate-limited relay).
        report.sent += if peer_receive == Some(false) {
            0
        } else {
            write_missing_events(&self.journal.store, &peer_heads, &mut send).await?
        };
        write_msg(&mut send, &Msg::EndEvents).await?;
        send.finish()?;

        match read_msg(&mut recv).await? {
            Some(Msg::Done) => {}
            other => bail!("protocol violation: expected Done, got {other:?}"),
        }

        // ephemeral state (canvas view and the like) rides on a second stream, after the sync, and only with a peer that said it can
        if peer_eph {
            let _ = tokio::time::timeout(Duration::from_secs(4), self.eph_exchange_dial(&conn)).await;
        }
        conn.close(VarInt::from(0u32), b"done");
        // We dial only addresses that came out of a pairing ticket (fresh or
        // remembered) — that's how this peer was discovered.
        // we chose to dial it and it answered: it is one of ours
        self.journal.allow_peer(&addr.id.to_string())?;
        self.journal.record_sync_contact(
            &addr.id.to_string(),
            unix_now_ms(),
            peer_device.as_deref(),
            "ticket",
        )?;
        let _ = self.journal.note_link(&addr.id.to_string(), true, unix_now_ms());
        if let Some(alive) = &peer_alive {
            let _ = self.journal.record_peer_alive(&addr.id.to_string(), alive, unix_now_ms());
        }
        // What it told us it held before this exchange: its own word (the inference below is what we sent on top of it).
        let _ = self.journal.record_peer_confirmed(&addr.id.to_string(), &peer_heads);
        // Converged: the peer now holds exactly our heads.
        self.journal.record_peer_holdings(
            &addr.id.to_string(),
            &self.journal.store.heads()?,
            peer_media.as_ref(),
        )?;
        self.remember_peer_addr(addr);
        // retention is time-driven: announce whatever has become droppable since the last time we looked
        let _ = self.journal.announce_retention_releases(unix_now_ms());
        let _ = self.journal.publish_own_endpoint(&self.ep().id().to_string());
        Ok(report)
    }

    /// Publish this device's media report when due (see `accounting.rs`): what it lacks, so every peer can tell who has what.
    pub async fn publish_media_report_if_due(&self) -> Result<()> {
        publish_media_report_if_due(&self.blobs, &self.journal).await
    }

    /// Who has each media file, who does not, and whether anyone does (see `accounting.rs`).
    pub async fn media_accounting(&self) -> Result<Vec<crate::accounting::BlobAccount>> {
        let mut held = HashSet::new();
        for hex in self.journal.store.referenced_blob_hashes()? {
            if held.contains(&hex) {
                continue;
            }
            let hash: Hash = hex.parse().context("bad hash in log")?;
            if self.blobs.has(hash).await? {
                held.insert(hex);
            }
        }
        self.journal.account_media(&held)
    }

    /// Manual GC of voice notes (not music, photos or video) from `from` to `to`: release them and announce it, so peers stop asking
    /// this device for them. Entries and transcripts stay; the bytes go at the next blob GC pass.
    pub fn gc_voice(&self, from: crate::release::GcBound, to: crate::release::GcBound) -> Result<crate::release::GcReport> {
        self.journal.gc_voice(from, to, unix_now_ms())
    }

    /// The owner tapped accept on a knock: let that endpoint in. Its next sync (it keeps knocking) goes through.
    pub fn accept_knock(&self, endpoint_id: &str) -> Result<()> {
        self.journal.allow_peer(endpoint_id)
    }

    pub fn reject_knock(&self, endpoint_id: &str) -> Result<()> {
        self.journal.reject_knock(endpoint_id)
    }

    /// Remove a peer: forget it entirely, so it stops being dialled and, if it syncs with us again, it is a first knock. The network
    /// Removing is not shutting a device out: rotate the keys (change the master password, `Journal::rotate_master_password`) for that.
    pub fn remove_peer(&self, endpoint_id: &str) -> Result<()> {
        self.journal.remove_peer(endpoint_id)?;
        self.sync_state.attempts.lock().unwrap().remove(endpoint_id);
        Ok(())
    }

    /// Known sync peers with their device mapping, last contact, and (when
    /// the endpoint still holds a live path) the transport in use.
    pub async fn peers(&self) -> Result<Vec<PeerInfo>> {
        let store = &self.journal.store;
        let mut out = Vec::new();
        // every peer we have synced with, plus those accepted but not yet synced with (listed at once, as pending)
        let mut ids: Vec<(String, i64)> = store
            .meta_scan("peer_last_ok:")?
            .into_iter()
            .map(|(key, value)| {
                let ms = value.as_slice().try_into().map(i64::from_le_bytes).unwrap_or(0);
                (key.trim_start_matches("peer_last_ok:").to_string(), ms)
            })
            .collect();
        for (key, _) in store.meta_scan("peer_allowed:")? {
            let id = key.trim_start_matches("peer_allowed:").to_string();
            if !ids.iter().any(|(i, _)| *i == id) {
                ids.push((id, 0));
            }
        }
        // the rest of the network (mesh.rs): every other device's endpoint is in the log; listing it makes the ping and sync loops dial it
        let me = self.ep().id().to_string();
        let mut introduced_device: HashMap<String, String> = HashMap::new();
        for (device, endpoint) in self.journal.network_endpoints()? {
            let removed = matches!(self.journal.log_decision(&endpoint)?, Some(crate::membership::Decision::Removed { .. }));
            if endpoint != me && !removed {
                if !ids.iter().any(|(i, _)| *i == endpoint) {
                    ids.push((endpoint.clone(), 0));
                }
                introduced_device.insert(endpoint, device);
            }
        }
        for (endpoint_id, last_ok_ms) in ids {
            let endpoint_id_for_required = endpoint_id.clone();
            let meta_str = |prefix: &str| -> Option<String> {
                store
                    .meta_get(&format!("{prefix}{endpoint_id}"))
                    .ok()
                    .flatten()
                    .and_then(|b| String::from_utf8(b).ok())
            };
            // Of the currently-active paths, prefer a direct one — iroh moves
            // data off the relay as soon as a direct path works, so an active
            // direct path means the relay (if also active) is only standby.
            let our_ips: Vec<std::net::IpAddr> = self.ep().addr().ip_addrs().map(|a| a.ip()).collect();
            let conn = match endpoint_id.parse::<iroh::EndpointId>() {
                Ok(id) => self.ep().remote_info(id).await.and_then(|info| {
                    let active: Vec<_> = info
                        .addrs()
                        .filter(|a| matches!(a.usage(), iroh::endpoint::TransportAddrUsage::Active))
                        .map(|a| a.addr().clone())
                        .collect();
                    // a LAN path first: with local discovery on, a peer can have several direct paths at once
                    let mut direct: Vec<&iroh::TransportAddr> = active.iter().collect();
                    direct.sort_by_key(|a| !matches!(a, iroh::TransportAddr::Ip(s) if is_lan_with(&s.ip(), &our_ips)));
                    direct
                        .into_iter()
                        .find_map(|a| match a {
                            iroh::TransportAddr::Ip(sock) => Some(PeerConn {
                                transport: "direct".into(),
                                detail: sock.to_string(),
                                lan: is_lan_with(&sock.ip(), &our_ips),
                                proxied: false,
                            }),
                            _ => None,
                        })
                        .or_else(|| {
                            active.iter().find_map(|a| match a {
                                iroh::TransportAddr::Relay(url) => Some(PeerConn {
                                    transport: "relay".into(),
                                    detail: url.to_string(),
                                    lan: false,
                                    proxied: true,
                                }),
                                _ => None,
                            })
                        })
                }),
                Err(_) => None,
            };
            let device_id = meta_str("peer_device:").or_else(|| introduced_device.get(&endpoint_id).cloned());
            let discovery = meta_str("peer_discovery:");
            let holdings = self.journal.peer_holdings(&endpoint_id)?;
            let events_held = holdings.heads.as_ref().map(|h| h.values().sum());
            let events_missing = match &holdings.heads {
                Some(h) => Some(self.journal.peer_events_missing(h)?),
                None => None,
            };
            let media_missing = holdings.media.as_ref().map(MediaHeld::missing);
            let newest_held = match &holdings.heads {
                Some(h) => self.journal.newest_event(Some(h))?,
                None => None,
            };
            let attempt = self.sync_state.attempts.lock().unwrap().get(&endpoint_id).cloned().unwrap_or_default();
            let events_confirmed = holdings.confirmed.as_ref().map(|h| h.values().sum());
            let network = meta_str("peer_network:");
            let label = meta_str("peer_label:").or_else(|| {
                introduced_device.get(&endpoint_id).and_then(|d| self.journal.device_names().ok().and_then(|n| n.get(d).cloned()))
            });
            out.push(PeerInfo {
                endpoint_id,
                device_id,
                last_ok_ms,
                discovery,
                conn,
                heads: holdings.heads,
                events_held,
                events_missing,
                media: holdings.media,
                media_missing,
                required: self.journal.peer_required(&endpoint_id_for_required)?,
                newest_held,
                syncing: attempt.in_flight > 0,
                last_attempt_ms: attempt.last_attempt_ms,
                last_error: attempt.last_error,
                state: if last_ok_ms > 0 { "joined" } else { "pending" }.into(),
                label,
                events_confirmed,
                network,
                connect: self.last_connect(&endpoint_id_for_required),
            });
        }
        out.sort_by_key(|p| std::cmp::Reverse(p.last_ok_ms));
        Ok(out)
    }

    /// The Peers page's 7-day history for every known peer (see `alive.rs`): one shape for every face.
    pub async fn peers_history(&self) -> Result<serde_json::Value> {
        let now = unix_now_ms();
        let mut peers = Vec::new();
        for p in self.peers().await? {
            peers.push(self.journal.peer_history(&p.endpoint_id, now)?);
        }
        Ok(serde_json::json!({"now": now, "slot_ms": crate::alive::SLOT_MS, "peers": peers}))
    }

    /// The status screen's JSON, one shape for every face (HTTP, Tauri, FFI).
    pub async fn status_json(&self) -> Result<serde_json::Value> {
        let journal = self.journal();
        let timeline = journal.timeline()?;
        // Oldest join per device — a device that (implausibly) authored more
        // than one keeps its earliest, matching "when it first joined".
        let mut joins = std::collections::HashMap::new();
        for (device_id, recorded_at) in journal.peer_joins()? {
            joins.entry(device_id).or_insert(recorded_at);
        }
        let sync = {
            let sc = *self.sync_state.schedule.lock().unwrap();
            serde_json::json!({"next_ms": sc.next_ms, "interval_ms": sc.interval_ms, "nudge_at_ms": sc.nudge_at_ms})
        };
        let mut v = serde_json::json!({
            "device_id": journal.device_id(),
            "isolated": journal.is_isolated()?,
            "write_only": journal.is_write_only()?,
            "knocks": journal.knocks(unix_now_ms())?,
            "knock_code": crate::trust::knock_code(&self.ep().id().to_string()),
            "password_stale": journal.password_stale().unwrap_or(false),
            "network": journal.network_name(),
            "retention": journal.retention_policy()?,
            "entries": timeline.entries,
            "trash": journal.trash_len()?,
            "heads": journal.store.heads()?,
            "events_total": journal.events_total()?,
            "media": self.media_held().await?,
            "timeline": timeline,
            "storage": journal.storage_usage()?,
            "health": journal.sync_health(unix_now_ms())?,
            "names": journal.device_names()?,
            "joins": joins,
            "peers": self.peers().await?,
            "newest_here": journal.newest_event(None)?,
            "sync": sync,
            "net": journal.net_config(),
            "version": crate::VERSION,
            "git_sha": crate::GIT_SHA,
            "build_date": crate::BUILD_DATE,
            // device_id → that device's own announced build (incl. this one) —
            // the Peers page's per-row version/sha/date and "behind" marker.
            "builds": journal.peer_builds()?,
            "newer_version": journal.newer_version_available()?,
        });
        if let Ok(t) = self.ticket() {
            v["ticket"] = t.into();
        }
        Ok(v)
    }

    /// One slice of [`Self::status_json`], so a page can load the cheap facts at once and the expensive ones (each scans the log, the blob
    /// store or the disk) one by one. Parts: `core`, `health`, `peers`, `newest`, `timeline`, `trash`, `media`, `storage`.
    /// `None` for a name that is not a part. The slices merge into the same object `status_json` returns.
    pub async fn status_part(&self, part: &str) -> Result<Option<serde_json::Value>> {
        match part {
            "peers" => Ok(Some(serde_json::json!({ "peers": self.peers().await? }))),
            "media" => Ok(Some(serde_json::json!({ "media": self.media_held().await? }))),
            _ => self.status_part_sync(part),
        }
    }

    /// The parts that need no `await`: safe to run on a blocking thread, so a slow scan never holds up the server's other requests.
    pub fn status_part_sync(&self, part: &str) -> Result<Option<serde_json::Value>> {
        let journal = self.journal();
        Ok(Some(match part {
            "core" => {
                let mut joins = std::collections::HashMap::new();
                for (device_id, recorded_at) in journal.peer_joins()? {
                    joins.entry(device_id).or_insert(recorded_at);
                }
                let sync = {
                    let sc = *self.sync_state.schedule.lock().unwrap();
                    serde_json::json!({"next_ms": sc.next_ms, "interval_ms": sc.interval_ms, "nudge_at_ms": sc.nudge_at_ms})
                };
                let mut v = serde_json::json!({
                    "device_id": journal.device_id(),
                    "isolated": journal.is_isolated()?,
                    "write_only": journal.is_write_only()?,
                    "knocks": journal.knocks(unix_now_ms())?,
                    "knock_code": crate::trust::knock_code(&self.ep().id().to_string()),
                    "network": journal.network_name(),
                    "retention": journal.retention_policy()?,
                    "heads": journal.store.heads()?,
                    "events_total": journal.events_total()?,
                    "names": journal.device_names()?,
                    "joins": joins,
                    "sync": sync,
                    "net": journal.net_config(),
                    "version": crate::VERSION,
                    "git_sha": crate::GIT_SHA,
                    "build_date": crate::BUILD_DATE,
                    "builds": journal.peer_builds()?,
                    "newer_version": journal.newer_version_available()?,
                });
                if let Ok(t) = self.ticket() {
                    v["ticket"] = t.into();
                }
                v
            }
            "health" => {
                let syncing = self.sync_state.attempts.lock().unwrap().values().any(|a| a.in_flight > 0);
                serde_json::json!({ "health": journal.sync_health(unix_now_ms())?, "syncing": syncing })
            }
            "newest" => serde_json::json!({ "newest_here": journal.newest_event(None)? }),
            "timeline" => {
                let timeline = journal.timeline()?;
                serde_json::json!({ "entries": timeline.entries, "timeline": timeline })
            }
            "trash" => serde_json::json!({ "trash": journal.trash_len()? }),
            "storage" => serde_json::json!({ "storage": journal.storage_usage()? }),
            _ => return Ok(None),
        }))
    }

    pub async fn shutdown(self) {
        self.shutdown_ref().await;
    }

    /// Same as `shutdown`, for callers that only hold an `Arc<Node>` (the
    /// mobile face: the app closes the journal before deleting its data
    /// dir). Releases the endpoint, the blob store and its database.
    pub async fn shutdown_ref(&self) {
        self.lan.stop_dns_sd();
        let _ = self.router.lock().await.shutdown().await;
        let _ = self.blobs.shutdown().await;
        self.ep().close().await;
    }
}

/// Pull every blob referenced by the log that we don't hold, from `provider`.
/// Referenced media a device neither holds nor may drop nor has declared lost, sorted.
async fn missing_hashes(blobs: &BlobStore, journal: &Journal) -> Result<Vec<String>> {
    let evictable: HashSet<String> = journal
        .evictable_blob_hashes(&journal.retention_policy()?, unix_now_ms())?
        .into_iter()
        .collect();
    let lost = journal.lost_blob_hashes()?;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for hex in journal.store.referenced_blob_hashes()? {
        if evictable.contains(&hex) || lost.contains(&hex) || !seen.insert(hex.clone()) {
            continue;
        }
        let hash: Hash = hex.parse().context("bad hash in log")?;
        if !blobs.has(hash).await? {
            out.push(hex);
        }
    }
    out.sort();
    Ok(out)
}

async fn publish_media_report_if_due(blobs: &BlobStore, journal: &Journal) -> Result<()> {
    let missing = missing_hashes(blobs, journal).await?;
    let set: HashSet<String> = missing.iter().cloned().collect();
    if journal.media_report_due(&set, unix_now_ms())? {
        journal.publish_media_report(&missing)?;
    }
    Ok(())
}

/// Count referenced blobs against the store. One `has` per referenced hash:
/// local lookups, cheap enough for every handshake.
async fn media_held(blobs: &BlobStore, journal: &Journal) -> Result<MediaHeld> {
    let policy = journal.retention_policy()?;
    let evictable: HashSet<String> = journal
        .evictable_blob_hashes(&policy, unix_now_ms())?
        .into_iter()
        .collect();
    let mut tally = MediaHeld {
        policy: Some(policy),
        bytes: journal.storage_usage()?.blobs_bytes,
        ..MediaHeld::default()
    };
    let lost = journal.lost_blob_hashes()?;
    for hex in journal.store.referenced_blob_hashes()? {
        tally.referenced += 1;
        let hash: Hash = hex.parse().context("bad hash in log")?;
        if blobs.has(hash).await? {
            tally.held += 1;
        } else if lost.contains(&hex) {
            tally.lost += 1;
        } else if evictable.contains(&hex) {
            tally.evictable += 1;
        }
    }
    Ok(tally)
}

/// First retry after a blob fetch fails, then doubling until [`BLOB_RETRY_CAP`].
const BLOB_RETRY_BASE: Duration = Duration::from_secs(15);
/// Stop lengthening the pause. A blob the peer cannot serve is asked again
/// every fifteen minutes, not on every handshake.
const BLOB_RETRY_CAP: Duration = Duration::from_secs(15 * 60);

struct BlobRetry {
    failures: u32,
    not_before: Instant,
}

/// Serialises blob downloads and remembers hashes a peer just failed to serve.
///
/// Every inbound sync calls [`fetch_missing_blobs`], and the initiator closes
/// its sync stream before that download finishes, so a peer that reconnects
/// in a loop used to open one QUIC connection per attempt. A failed attempt
/// does not drop that connection immediately (it drains until the idle
/// timeout). Measured on a reset-at-header peer — the production failure
/// `io: stream reset by peer: error 3`, iroh-blobs `ERR_INTERNAL` — forty
/// sequential attempts retained about 7MB and a few hundred plateaued near
/// 14MB, with overlapping attempts stacking on top. One download at a time,
/// and a pause after a hash that actually failed, keeps a reconnect storm
/// from allocating a connection per handshake.
struct FetchGate {
    slots: tokio::sync::Semaphore,
    retries: Mutex<HashMap<Hash, BlobRetry>>,
}

impl FetchGate {
    fn new() -> Self {
        Self {
            slots: tokio::sync::Semaphore::new(1),
            retries: Mutex::new(HashMap::new()),
        }
    }

    fn retry_delay(failures: u32) -> Duration {
        let exp = failures.saturating_sub(1).min(6);
        let secs = BLOB_RETRY_BASE
            .as_secs()
            .checked_shl(exp)
            .unwrap_or(u64::MAX)
            .min(BLOB_RETRY_CAP.as_secs());
        Duration::from_secs(secs)
    }

    fn ready(&self, hash: &Hash) -> bool {
        let map = self.retries.lock().unwrap();
        match map.get(hash) {
            Some(retry) => Instant::now() >= retry.not_before,
            None => true,
        }
    }

    fn note_failure(&self, hash: Hash) {
        let mut map = self.retries.lock().unwrap();
        let entry = map.entry(hash).or_insert(BlobRetry {
            failures: 0,
            not_before: Instant::now(),
        });
        entry.failures = entry.failures.saturating_add(1);
        entry.not_before = Instant::now() + Self::retry_delay(entry.failures);
    }

    fn note_success(&self, hash: &Hash) {
        self.retries.lock().unwrap().remove(hash);
    }

    #[cfg(test)]
    fn clear(&self) {
        self.retries.lock().unwrap().clear();
    }
}

async fn fetch_missing_blobs(
    endpoint: &Endpoint,
    blobs: &BlobStore,
    journal: &Journal,
    provider: &EndpointAddr,
    gate: &FetchGate,
) -> Result<usize> {
    // A burst of handshakes must not each open a download. The one in flight
    // covers this peer; the next handshake retries anything it skipped.
    let Ok(_permit) = gate.slots.try_acquire() else {
        tracing::debug!("blob fetch already in progress");
        return Ok(0);
    };

    // A relaxed policy takes its releases back first, so what it lets go of is fetched again below.
    let _ = journal.announce_retention_releases(unix_now_ms());
    // Retention: don't pull back what this device's policy says it may drop
    // (retention.rs) — the GC would only remove it again.
    let evictable: HashSet<String> = journal
        .evictable_blob_hashes(&journal.retention_policy()?, unix_now_ms())?
        .into_iter()
        .collect();
    let lost = journal.lost_blob_hashes()?;
    // Blobs the provider has released (retention or manual GC) are not worth asking it for.
    let provider_device = journal
        .store
        .meta_get(&format!("peer_device:{}", provider.id))?
        .and_then(|b| String::from_utf8(b).ok());
    let released = if provider_device.is_some() { journal.released_map()? } else { Default::default() };
    let mut missing = Vec::new();
    let mut seen = HashSet::new();
    for hex in journal.store.referenced_blob_hashes()? {
        if evictable.contains(&hex) || lost.contains(&hex) {
            continue;
        }
        if let Some(dev) = &provider_device {
            if released.get(&hex).is_some_and(|devices| devices.contains(dev)) {
                continue;
            }
        }
        let hash: Hash = hex.parse().context("bad hash in log")?;
        if !seen.insert(hash) {
            continue;
        }
        if !gate.ready(&hash) {
            tracing::debug!("blob {} still in retry backoff", hash.fmt_short());
            continue;
        }
        if !blobs.has(hash).await? {
            missing.push(hash);
        }
    }
    if missing.is_empty() {
        return Ok(0);
    }
    let conn = tokio::time::timeout(
        SYNC_CONNECT_TIMEOUT,
        endpoint.connect(provider.clone(), iroh_blobs::ALPN),
    )
    .await
    .map_err(|_| anyhow::anyhow!("other device unreachable ({}s)", SYNC_CONNECT_TIMEOUT.as_secs()))?
    .context("connect for blobs")?;
    let mut fetched = 0;
    for hash in missing {
        match blobs.remote().fetch(conn.clone(), hash).await {
            Ok(_) => {
                gate.note_success(&hash);
                fetched += 1;
            }
            // The provider may legitimately not hold this blob (it came from a third
            // peer). Sync must not fail over it; a later sync will heal it — after
            // the retry pause, so a hash that resets on every attempt cannot pin a
            // new connection per handshake.
            Err(err) => {
                gate.note_failure(hash);
                tracing::warn!("blob {} not fetched: {err:#}", hash.fmt_short());
            }
        }
    }
    conn.close(VarInt::from(0u32), b"done");
    Ok(fetched)
}

/// One peer's answer to "can I reach you right now?".
#[derive(Debug, Clone, Serialize)]
pub struct PeerPing {
    pub endpoint_id: String,
    pub device_id: Option<String>,
    pub ok: bool,
    /// Handshake-to-Done round trip, when reachable.
    pub rtt_ms: Option<u64>,
    pub error: Option<String>,
}

impl Node {
    /// Remember the address a peer was actually reached at (latest wins), so
    /// it can be probed later without a fresh ticket. Best effort — meta only.
    fn remember_peer_addr(&self, addr: &EndpointAddr) {
        if let Ok(json) = serde_json::to_vec(&AddrWire::from_addr(addr)) {
            let _ = self
                .journal
                .store
                .meta_set(&format!("peer_addr:{}", addr.id), &json);
        }
    }

    fn stored_peer_addr(&self, endpoint_id: &str) -> Result<Option<EndpointAddr>> {
        match self.journal.store.meta_get(&format!("peer_addr:{endpoint_id}"))? {
            Some(bytes) => {
                let wire: AddrWire = serde_json::from_slice(&bytes)?;
                Ok(Some(wire.to_addr()?))
            }
            None => Ok(None),
        }
    }

    /// Push captures to known peers without holding up the capturing face.
    /// Offline peers keep their missing events until the next ordinary sync.
    pub async fn sync_known_peers(&self) -> Result<()> {
        for outcome in self.sync_saved_peers().await? {
            if let Some(error) = outcome.error {
                tracing::debug!("capture sync deferred: {error}");
            }
        }
        Ok(())
    }

    /// Sync every known peer concurrently, including peers first met inbound.
    /// An offline peer must not prevent the remaining peers from converging.
    pub async fn sync_saved_peers(&self) -> Result<Vec<PeerSync>> {
        let peers = self.peers().await?;
        Ok(n0_future::join_all(peers.into_iter().map(|peer| async move {
            let result: Result<SyncReport> = async {
                let addr = match self.stored_peer_addr(&peer.endpoint_id)? {
                    Some(addr) => addr,
                    None => EndpointAddr::new(peer.endpoint_id.parse()?),
                };
                self.sync_with(&addr).await
            }.await;
            match result {
                Ok(report) => PeerSync { endpoint_id: peer.endpoint_id, ok: true,
                    sent: report.sent, received: report.received, blobs: report.blobs_fetched, error: None },
                Err(error) => PeerSync { endpoint_id: { let _ = self.journal.note_link(&peer.endpoint_id, false, unix_now_ms()); peer.endpoint_id }, ok: false,
                    sent: 0, received: 0, blobs: 0, error: Some(format!("{error:#}")) },
            }
        })).await)
    }

    /// Probe one known peer: the ordinary event sync with a stopwatch and a
    /// timeout. Reachable literally means "able to sync", and a behind peer is
    /// healed by the probe. Never errors — the answer *is* the outcome.
    pub async fn ping_peer(&self, endpoint_id: &str, device_id: Option<String>, timeout: Duration) -> PeerPing {
        let mut ping = PeerPing {
            endpoint_id: endpoint_id.to_string(),
            device_id,
            ok: false,
            rtt_ms: None,
            error: None,
        };
        let addr = match self.stored_peer_addr(endpoint_id) {
            Ok(Some(addr)) => addr,
            Ok(None) => {
                // Synced before this build (or never): no address on file yet;
                // the next real sync records one.
                ping.error = Some("no known address for this peer yet".into());
                return ping;
            }
            Err(err) => {
                ping.error = Some(format!("{err:#}"));
                return ping;
            }
        };
        let start = std::time::Instant::now();
        // `timeout` is the budget for *reaching* the peer. Once it has answered, the transfer runs on to the end (up to
        // TRANSFER_BUDGET) instead of being cancelled half way and reported as a failure.
        let reached = Arc::new(tokio::sync::Notify::new());
        let sync = self.sync_events_with_reach(&addr, Some(reached.clone()));
        tokio::pin!(sync);
        let reach_deadline = tokio::time::sleep(timeout);
        tokio::pin!(reach_deadline);
        let mut reached_at: Option<Duration> = None;
        let transfer_deadline = tokio::time::sleep(Duration::from_secs(60 * 60 * 24));
        tokio::pin!(transfer_deadline);
        loop {
            tokio::select! {
                r = &mut sync => {
                    match r {
                        Ok(_) => {
                            ping.ok = true;
                            ping.rtt_ms = Some(reached_at.unwrap_or_else(|| start.elapsed()).as_millis() as u64);
                        }
                        Err(err) => ping.error = Some(format!("{err:#}")),
                    }
                    break;
                }
                _ = reached.notified(), if reached_at.is_none() => {
                    reached_at = Some(start.elapsed());
                    transfer_deadline.as_mut().reset(tokio::time::Instant::now() + TRANSFER_BUDGET);
                }
                _ = &mut reach_deadline, if reached_at.is_none() => {
                    let tried = self.last_connect(endpoint_id).map(|r| r.attempts.iter().filter(|a| a.outcome != "not needed").count()).unwrap_or(0);
                    let why = format!("no answer within {} s ({tried} way(s) of reaching it tried)", timeout.as_secs());
                    self.sync_state.cancel_note.lock().unwrap().insert(endpoint_id.to_string(), Some(why.clone()));
                    ping.error = Some(why);
                    break;
                }
                _ = &mut transfer_deadline, if reached_at.is_some() => {
                    // it is there and answering, only slow: this is not a failed link, and the rest comes next round
                    ping.ok = true;
                    ping.rtt_ms = reached_at.map(|d| d.as_millis() as u64);
                    ping.error = Some(format!("still transferring after {} s; carries on next round", TRANSFER_BUDGET.as_secs()));
                    // it is there and answering, so this is not a failed attempt
                    self.sync_state.cancel_note.lock().unwrap().insert(endpoint_id.to_string(), None);
                    break;
                }
            }
        }
        if !ping.ok {
            let _ = self.journal.note_link(endpoint_id, false, unix_now_ms());
        }
        ping
    }

    /// Probe every known peer concurrently. Order matches `peers()`
    /// (most recently heard from first).
    pub async fn ping_peers(&self, timeout: Duration) -> Result<Vec<PeerPing>> {
        if self.journal.is_isolated()? {
            return Ok(Vec::new());
        }
        let peers = self.peers().await?;
        let probes = peers
            .into_iter()
            .map(|p| self.ping_peer_owned(p.endpoint_id, p.device_id, timeout));
        Ok(n0_future::join_all(probes).await)
    }

    async fn ping_peer_owned(&self, endpoint_id: String, device_id: Option<String>, timeout: Duration) -> PeerPing {
        self.ping_peer(&endpoint_id, device_id, timeout).await
    }
}

impl Drop for Node {
    /// The blob store's GC task (retention) holds its own handle to the store
    /// actor, so merely dropping `FsStore` no longer closes the database — a
    /// Node dropped without `shutdown()` would keep `blobs.db` locked for the
    /// life of the process. Ask the actor to stop explicitly (idempotent after
    /// `shutdown`; best effort outside a runtime).
    fn drop(&mut self) {
        let blobs = self.blobs.clone();
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = blobs.shutdown().await;
            });
        }
    }
}

impl Node {
    /// The dialing side of the ephemeral exchange: send what we hold, take in what the peer holds.
    async fn eph_exchange_dial(&self, conn: &Connection) -> Result<()> {
        let (mut send, mut recv) = conn.open_bi().await?;
        write_msg(&mut send, &Msg::Ephemeral { items: self.journal.eph_all()? }).await?;
        send.finish()?;
        if let Some(Msg::Ephemeral { items }) = read_msg(&mut recv).await? {
            self.journal.eph_merge(items)?;
        }
        Ok(())
    }
}

impl SyncProto {
    /// The answering side: the dialer opens a second stream with what it holds; keep what is newer and answer with what we now hold.
    async fn eph_serve(&self, connection: &Connection) -> Result<()> {
        let (mut send, mut recv) = connection.accept_bi().await?;
        if let Some(Msg::Ephemeral { items }) = read_msg(&mut recv).await? {
            self.journal.eph_merge(items)?;
        }
        write_msg(&mut send, &Msg::Ephemeral { items: self.journal.eph_all()? }).await?;
        send.finish()?;
        Ok(())
    }
}

/// Hashes the GC must keep: everything the log references minus what this
/// device's retention policy lets go. The policy itself is `retention.rs`.
fn live_blob_hashes(journal: &Journal) -> Result<Vec<Hash>> {
    let evictable: HashSet<String> = journal
        .evictable_blob_hashes(&journal.retention_policy()?, unix_now_ms())?
        .into_iter()
        .collect();
    let mut live = Vec::new();
    for hex in journal.store.referenced_blob_hashes()? {
        if evictable.contains(&hex) {
            continue;
        }
        live.push(hex.parse::<Hash>().context("bad hash in log")?);
    }
    Ok(live)
}

/// Remove ingest tags for blobs the log already references, so the log is the
/// only GC root (older journals tagged every blob at ingest). Tags on
/// *unreferenced* blobs are left alone: they belong to captures still in
/// flight between ingest and event append.
async fn drop_ingest_tags_for_referenced(blobs: &BlobStore, journal: &Journal) -> Result<()> {
    use n0_future::StreamExt;
    let referenced: HashSet<Hash> = journal
        .store
        .referenced_blob_hashes()?
        .iter()
        .filter_map(|h| h.parse().ok())
        .collect();
    let mut tags = blobs.tags().list().await?;
    let mut names = Vec::new();
    while let Some(tag) = tags.next().await {
        let tag = tag?;
        if referenced.contains(&tag.hash) {
            names.push(tag.name);
        }
    }
    for name in names {
        blobs.tags().delete(name).await?;
    }
    Ok(())
}

fn unix_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// anyhow::Error doesn't impl std::error::Error; box it for AcceptError.
fn acc(err: anyhow::Error) -> AcceptError {
    AcceptError::from_boxed(err.into())
}

#[derive(Clone)]
struct SyncProto {
    journal: Arc<Journal>,
    blobs: BlobStore,
    endpoint: Endpoint,
    fetch_gate: Arc<FetchGate>,
}

impl std::fmt::Debug for SyncProto {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncProto").finish_non_exhaustive()
    }
}

/// Wraps a protocol so an isolated peer refuses its connections (see `isolate.rs`).
#[derive(Clone)]
struct Gated<P> {
    inner: P,
    journal: Arc<Journal>,
}

impl<P> std::fmt::Debug for Gated<P> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gated").finish_non_exhaustive()
    }
}

impl<P: ProtocolHandler> ProtocolHandler for Gated<P> {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        if self.journal.is_isolated().unwrap_or(false) {
            connection.close(VarInt::from(CLOSE_ISOLATED), b"isolated");
            return Err(AcceptError::from_err(std::io::Error::other("this device is isolated")));
        }
        // media is for peers that are in, same as events
        if !self.journal.is_peer_allowed(&connection.remote_id().to_string()).unwrap_or(false) {
            connection.close(VarInt::from(CLOSE_KNOCKING), b"knocking");
            return Err(AcceptError::from_err(std::io::Error::other("this peer is not allowed in")));
        }
        self.inner.accept(connection).await
    }
}

impl ProtocolHandler for SyncProto {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        if self.journal.is_isolated().unwrap_or(false) {
            connection.close(VarInt::from(CLOSE_ISOLATED), b"isolated");
            return Err(AcceptError::from_err(std::io::Error::other("this device is isolated")));
        }
        let (mut send, mut recv) = connection.accept_bi().await?;

        // Begin -> Challenge: our nonce goes back with the network we are on, before anything is trusted.
        let (their_nonce, their_network, their_epoch) = match read_msg(&mut recv).await.map_err(acc)? {
            Some(Msg::Begin { nonce, network, epoch }) => (nonce, network, epoch),
            _ => return Err(AcceptError::from_err(std::io::Error::other("protocol violation: expected Begin"))),
        };
        let my_nonce = crate::crypto::door_proof::nonce();
        write_msg(
            &mut send,
            &Msg::Challenge { nonce: my_nonce, network: self.journal.network_name(), epoch: self.journal.network_epoch() },
        )
        .await
        .map_err(acc)?;
        let door = self.journal.door();

        let mut initiator_eph = false;
        let (heads, initiator_addr, initiator_device, initiator_media, initiator_receive, initiator_alive) =
            match read_msg(&mut recv).await.map_err(acc)? {
                Some(Msg::Hello { auth, heads, addr, device, media, receive, alive, network, eph, .. }) => {
                    initiator_eph = eph == Some(true);
                    if !crate::crypto::door_proof::same(&auth, &crate::crypto::door_proof::hello(&door, &their_nonce, &my_nonce)) {
                        tracing::warn!("sync refused: {} did not prove it holds this network's keys ({})", connection.remote_id(), self.journal.network_name());
                        // If it is on a newer epoch, we were the one left behind: remember it, so the app can ask for the new password.
                        // Only from a peer this device already lets in: a stranger that knows our endpoint id must not be able to make the
                        // app ask for a password.
                        if self.journal.is_peer_allowed(&connection.remote_id().to_string()).unwrap_or(false) {
                            let _ = self.journal.observe_network(&their_network, their_epoch, false);
                        }
                        connection.close(VarInt::from(CLOSE_BAD_AUTH), b"bad auth");
                        return Err(AcceptError::from_err(std::io::Error::other(
                            "peer failed journal auth",
                        )));
                    }
                    let _ = self.journal.observe_network(&their_network, their_epoch, true);
                    if let Some(n) = &network {
                        let _ = self.journal.store.meta_set(&format!("peer_network:{}", connection.remote_id()), n.as_bytes());
                    }
                    (heads, addr.to_addr().map_err(acc)?, device, media, receive, alive)
                }
                _ => {
                    return Err(AcceptError::from_err(std::io::Error::other(
                        "protocol violation: expected Hello",
                    )))
                }
            };

        // The secret got this peer to the door; whether it comes in is the owner's call (trust.rs). A stranger is recorded as a
        // knock and told nothing: no heads, no events, no media tally.
        let remote = connection.remote_id().to_string();
        if !self.journal.is_peer_allowed(&remote).map_err(acc)? {
            let _ = self.journal.record_knock(&remote, initiator_device.as_deref(), unix_now_ms());
            connection.close(VarInt::from(CLOSE_KNOCKING), b"knocking");
            return Ok(());
        }

        let my_heads = self.journal.store.heads().map_err(acc)?;
        let my_media = media_held(&self.blobs, &self.journal).await.ok();
        write_msg(
            &mut send,
            &Msg::HelloAck {
                proof: crate::crypto::door_proof::ack(&door, &their_nonce, &my_nonce),
                heads: my_heads,
                device: Some(self.journal.device_id().to_string()),
                media: my_media,
                receive: self.journal.is_write_only().map_err(acc)?.then_some(false),
                alive: { let _ = self.journal.touch_alive(unix_now_ms()); self.journal.alive_self().ok() },
                network: Some(self.journal.network_name()),
                eph: Some(true),
            },
        )
        .await
        .map_err(acc)?;
        let i_am_write_only = self.journal.is_write_only().map_err(acc)?;

        // Send the initiator what it's missing, a page at a time (see write_missing_events).
        if initiator_receive != Some(false) {
            write_missing_events(&self.journal.store, &heads, &mut send).await.map_err(acc)?;
        }
        write_msg(&mut send, &Msg::EndEvents)
            .await
            .map_err(acc)?;

        // Receive what we're missing.
        loop {
            match read_msg(&mut recv).await.map_err(acc)? {
                Some(Msg::Event(_)) if i_am_write_only => {} // a write-only peer takes nothing in
                Some(Msg::Event(ev)) => {
                    self.journal.store.insert_remote(&ev).map_err(acc)?;
                }
                Some(Msg::EndEvents) => break,
                _ => {
                    return Err(AcceptError::from_err(std::io::Error::other(
                        "protocol violation: expected Event/EndEvents",
                    )))
                }
            }
        }

        write_msg(&mut send, &Msg::Done)
            .await
            .map_err(acc)?;
        send.finish()?;
        let _ = self.journal.load_roots();

        // Events are converged both ways at this point — a real contact.
        let _ = self.journal.record_sync_contact(
            &connection.remote_id().to_string(),
            unix_now_ms(),
            initiator_device.as_deref(),
            "inbound",
        );
        let _ = self.journal.note_link(&connection.remote_id().to_string(), true, unix_now_ms());
        if let Some(alive) = &initiator_alive {
            let _ = self.journal.record_peer_alive(&connection.remote_id().to_string(), alive, unix_now_ms());
        }
        let _ = self.journal.record_peer_confirmed(&connection.remote_id().to_string(), &heads);
        if let Ok(heads) = self.journal.store.heads() {
            let _ = self.journal.record_peer_holdings(
                &connection.remote_id().to_string(),
                &heads,
                initiator_media.as_ref(),
            );
        }
        if let Ok(json) = serde_json::to_vec(&AddrWire::from_addr(&initiator_addr)) {
            let _ = self
                .journal
                .store
                .meta_set(&format!("peer_addr:{}", connection.remote_id()), &json);
        }

        if initiator_eph {
            let _ = tokio::time::timeout(Duration::from_secs(5), self.eph_serve(&connection)).await;
        }

        // Pull blobs we now reference but don't hold, dialing back the initiator.
        if let Err(err) = fetch_missing_blobs(
            &self.endpoint,
            &self.blobs,
            &self.journal,
            &initiator_addr,
            &self.fetch_gate,
        )
        .await
        {
            tracing::warn!("responder blob fetch failed: {err:#}");
        }
        let _ = publish_media_report_if_due(&self.blobs, &self.journal).await;

        connection.closed().await;
        Ok(())
    }
}

// Wire frames are JSON: `Payload` is internally tagged (`#[serde(tag = "type")]`),
// which postcard cannot decode (needs deserialize_any).
/// How many events one sync page holds. Small enough that a slow relay never
/// has the whole canvas log resident, large enough that a caught-up peer is one query.
const EVENT_PAGE: u32 = 32;

/// Write every event `peer_heads` lacks, then return how many were sent.
/// Pages are fetched, written, and dropped before the next page is read, so the
/// sqlite lock is not held across the network and the heap stays one page deep.
async fn write_missing_events(store: &crate::store::Store, peer_heads: &crate::store::Heads, send: &mut SendStream) -> Result<usize> {
    let mut after: Option<(String, u64)> = None;
    let mut sent = 0usize;
    loop {
        let batch = store.events_missing_page(peer_heads, after.as_ref().map(|(d, s)| (d.as_str(), *s)), EVENT_PAGE)?;
        if batch.is_empty() {
            break;
        }
        for ev in batch {
            after = Some((ev.device_id.clone(), ev.seq));
            write_msg(send, &Msg::Event(ev)).await?;
            sent += 1;
        }
    }
    Ok(sent)
}

async fn write_msg(send: &mut SendStream, msg: &Msg) -> Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    send.write_all(&(bytes.len() as u32).to_le_bytes()).await?;
    send.write_all(&bytes).await?;
    Ok(())
}

/// Read one frame; `None` on clean end-of-stream.
async fn read_msg(recv: &mut RecvStream) -> Result<Option<Msg>> {
    use iroh::endpoint::ReadExactError;
    let mut len_bytes = [0u8; 4];
    match recv.read_exact(&mut len_bytes).await {
        Ok(()) => {}
        Err(ReadExactError::FinishedEarly(_)) => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_le_bytes(len_bytes) as usize;
    if len > MAX_FRAME {
        bail!("frame too large: {len}");
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.context("frame body")?;
    Ok(Some(serde_json::from_slice(&buf).context("frame decode")?))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use super::*;

    #[test]
    fn ticket_round_trips() {
        let addr = EndpointAddr::new(SecretKey::generate().public())
            .with_ip_addr("127.0.0.1:4242".parse().unwrap());
        let ticket = JournalTicket::new([7u8; SECRET_LEN], &addr);
        let s = ticket.encode();
        assert!(s.starts_with("memorious"));
        let back = JournalTicket::decode(&s).unwrap();
        assert_eq!(back.secret, ticket.secret);
        let back_addr = back.addr().unwrap();
        assert_eq!(back_addr.id, addr.id);
        assert_eq!(back_addr.ip_addrs().count(), 1);
    }

    #[test]
    fn hello_without_device_field_still_decodes() {
        // Wire compat: peers running the previous build send Hello/HelloAck
        // without `device`. JSON frames must keep decoding both ways.
        let old_hello = serde_json::json!({
            "Hello": {
                "auth": vec![0u8; 32],
                "heads": crate::store::Heads::new(),
                "addr": { "id_hex": "00", "relays": [], "ips": [] },
            }
        });
        let msg: Msg = serde_json::from_value(old_hello).unwrap();
        assert!(matches!(msg, Msg::Hello { device: None, media: None, .. }));
        let old_ack = serde_json::json!({ "HelloAck": { "proof": vec![0u8; 32], "heads": crate::store::Heads::new() } });
        let msg: Msg = serde_json::from_value(old_ack).unwrap();
        assert!(matches!(msg, Msg::HelloAck { device: None, media: None, .. }));
    }

    #[test]
    fn net_config_defaults_validates_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let j = crate::Journal::init(&dir.path().join("j"), "pw").unwrap();

        // Nothing stored yet: the n0 defaults, public lookup on.
        let cfg = j.net_config();
        assert_eq!(cfg.relay_mode, "default");
        assert!(!cfg.public_lookup && !cfg.use_n0, "no third party by default");

        // Custom relays must parse as URLs; garbage is refused.
        let bad = NetConfig {
            relay_mode: "custom".into(),
            relay_urls: vec!["not a url".into()],
            public_lookup: true,
            local_discovery: true, ..Default::default() };
        assert!(j.set_net_config(&bad).is_err());
        let empty_custom = NetConfig {
            relay_mode: "custom".into(),
            relay_urls: vec![],
            public_lookup: true,
            local_discovery: true, ..Default::default() };
        assert!(j.set_net_config(&empty_custom).is_err());
        let unknown_mode = NetConfig {
            relay_mode: "turbo".into(),
            relay_urls: vec![],
            public_lookup: true,
            local_discovery: true, ..Default::default() };
        assert!(j.set_net_config(&unknown_mode).is_err());

        // Older "custom" configs read back as the switches they mean.
        let old_custom = NetConfig {
            relay_mode: "custom".into(),
            relay_urls: vec!["https://relay.example.com".into()],
            public_lookup: false,
            local_discovery: false,
            ..Default::default()
        };
        j.set_net_config(&old_custom).unwrap();
        let read = j.net_config();
        assert_eq!(read.relay_mode, "default");
        assert!(!read.use_memorious && !read.use_n0);
        assert_eq!(read.custom_relays, vec![CustomRelay { url: "https://relay.example.com".into(), enabled: true }]);
        assert_eq!(read.relay_urls_in_use(), vec!["https://relay.example.com".to_string()]);

        // The switches: Memorious and iroh each on or off, several of the owner's, each on or off, and at least one must be on.
        let mixed = NetConfig {
            use_n0: false,
            custom_relays: vec![
                CustomRelay { url: "https://a.example.com".into(), enabled: true },
                CustomRelay { url: "https://b.example.com".into(), enabled: false },
            ],
            ..Default::default()
        };
        j.set_net_config(&mixed).unwrap();
        assert_eq!(j.net_config(), mixed);
        assert_eq!(j.net_config().relay_urls_in_use(), vec![MEMORIOUS_RELAY.to_string(), "https://a.example.com".to_string()]);
        let none = NetConfig { use_memorious: false, use_n0: false, ..Default::default() };
        assert!(j.set_net_config(&none).is_err(), "no relay on is refused");
    }

    #[test]
    fn lan_classification() {
        for ip in ["127.0.0.1", "10.1.2.3", "192.168.0.42", "172.16.9.9", "169.254.1.1", "::1", "fe80::1", "fd00::1"] {
            assert!(is_lan_ip(&ip.parse().unwrap()), "{ip} should be LAN");
        }
        for ip in ["8.8.8.8", "196.25.1.1", "2001:4860::1"] {
            assert!(!is_lan_ip(&ip.parse().unwrap()), "{ip} should not be LAN");
        }
    }

    // ---- handshake: what a hostile or broken peer can and cannot do ----

    async fn raw_session(target: &EndpointAddr) -> (Endpoint, Connection, SendStream, RecvStream) {
        let ep = Endpoint::builder(presets::Minimal)
            .crypto_provider(crate::pq::provider())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let conn = ep.connect(target.clone(), SYNC_ALPN).await.unwrap();
        let (send, recv) = conn.open_bi().await.unwrap();
        (ep, conn, send, recv)
    }

    fn hello_with(ep: &Endpoint, auth: [u8; 32]) -> Msg {
        Msg::Hello {
            auth,
            heads: crate::store::Heads::new(),
            addr: AddrWire::from_addr(&ep.addr()),
            device: None,
            media: None,
            receive: None,
            alive: None,
            network: None,
            eph: None,
        }
    }

    async fn no_ack(recv: &mut RecvStream) -> bool {
        match tokio::time::timeout(Duration::from_secs(5), read_msg(recv)).await {
            Ok(Ok(Some(Msg::HelloAck { .. }))) => false,
            Ok(Ok(Some(Msg::Event(_)))) => false,
            _ => true,
        }
    }

    #[tokio::test]
    async fn a_hello_proof_recorded_from_one_session_is_useless_in_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let node = quiet_node(&dir.path().join("j")).await;
        let door = node.journal().door();
        let n1 = crate::crypto::door_proof::nonce();

        // session 1: the proof a legitimate initiator would send
        let (_ep1, _c1, mut s1, mut r1) = raw_session(&node.addr()).await;
        write_msg(&mut s1, &Msg::Begin { nonce: n1, network: "x".into(), epoch: 0 }).await.unwrap();
        let Some(Msg::Challenge { nonce: nr1, .. }) = read_msg(&mut r1).await.unwrap() else { panic!("expected a challenge") };
        let recorded = crate::crypto::door_proof::hello(&door, &n1, &nr1);

        // session 2: the same initiator nonce and the recorded proof, against the responder's NEW nonce
        let (ep2, _c2, mut s2, mut r2) = raw_session(&node.addr()).await;
        write_msg(&mut s2, &Msg::Begin { nonce: n1, network: "x".into(), epoch: 0 }).await.unwrap();
        let Some(Msg::Challenge { nonce: nr2, .. }) = read_msg(&mut r2).await.unwrap() else { panic!("expected a challenge") };
        assert_ne!(nr1, nr2, "every session gets a fresh nonce");
        write_msg(&mut s2, &hello_with(&ep2, recorded)).await.unwrap();
        assert!(no_ack(&mut r2).await, "a replayed proof must not get an answer");
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_hello_without_a_begin_and_garbage_frames_get_nothing_and_harm_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let node = quiet_node(&dir.path().join("j")).await;
        node.journal().capture_text("private").unwrap();

        // Hello first, no Begin
        let (ep, _c, mut s, mut r) = raw_session(&node.addr()).await;
        write_msg(&mut s, &hello_with(&ep, [0u8; 32])).await.unwrap();
        assert!(no_ack(&mut r).await);

        // a frame that claims to be enormous, then bytes that are not JSON
        let (_ep, _c, mut s, mut r) = raw_session(&node.addr()).await;
        s.write_all(&(u32::MAX).to_le_bytes()).await.unwrap();
        assert!(no_ack(&mut r).await);
        let (_ep, _c, mut s, mut r) = raw_session(&node.addr()).await;
        s.write_all(&5u32.to_le_bytes()).await.unwrap();
        s.write_all(b"junk!").await.unwrap();
        assert!(no_ack(&mut r).await);

        // and the node still serves a proper peer afterwards
        let dir2 = tempfile::tempdir().unwrap();
        let other = crate::Journal::init_with_secret(&dir2.path().join("o"), node.journal().secret(), "pw").unwrap();
        other
            .set_net_config(&NetConfig { relay_mode: "disabled".into(), relay_urls: vec![], public_lookup: false, local_discovery: false, ..Default::default() })
            .unwrap();
        let other = Node::spawn(other).await.unwrap();
        other.sync_events_with(&node.addr()).await.unwrap();
        other.shutdown().await;
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_stranger_cannot_make_this_device_ask_for_a_new_password() {
        let dir = tempfile::tempdir().unwrap();
        let node = quiet_node(&dir.path().join("j")).await;
        node.journal().set_require_approval(true).unwrap();

        // someone who is not let in claims a far newer epoch and fails the door
        let (ep, _c, mut s, mut r) = raw_session(&node.addr()).await;
        write_msg(&mut s, &Msg::Begin { nonce: crate::crypto::door_proof::nonce(), network: "ZZZZ-ZZZZ".into(), epoch: 99 }).await.unwrap();
        let Some(Msg::Challenge { .. }) = read_msg(&mut r).await.unwrap() else { panic!("expected a challenge") };
        write_msg(&mut s, &hello_with(&ep, [1u8; 32])).await.unwrap();
        assert!(no_ack(&mut r).await);
        assert!(!node.journal().password_stale().unwrap(), "a stranger must not be able to trigger the keys-changed prompt");

        // control: the same claim from a peer that IS let in does mark it
        node.journal().allow_peer(&ep.id().to_string()).unwrap();
        let (ep2, _c2, mut s2, mut r2) = raw_session(&node.addr()).await;
        node.journal().allow_peer(&ep2.id().to_string()).unwrap();
        write_msg(&mut s2, &Msg::Begin { nonce: crate::crypto::door_proof::nonce(), network: "ZZZZ-ZZZZ".into(), epoch: 99 }).await.unwrap();
        let Some(Msg::Challenge { .. }) = read_msg(&mut r2).await.unwrap() else { panic!("expected a challenge") };
        write_msg(&mut s2, &hello_with(&ep2, [1u8; 32])).await.unwrap();
        assert!(no_ack(&mut r2).await);
        assert!(node.journal().password_stale().unwrap(), "a member that is ahead does");
        node.shutdown().await;
    }

    /// Provider that accepts the blobs ALPN and resets the response stream with
    /// error 3 (iroh-blobs `ERR_INTERNAL`) once the request arrives — the same
    /// failure production logs as `io: stream reset by peer: error 3`.
    #[derive(Debug)]
    struct ResetBlobs {
        dials: Arc<AtomicUsize>,
        streams: Arc<AtomicUsize>,
        inflight: Arc<AtomicUsize>,
        max_inflight: Arc<AtomicUsize>,
        hold: Duration,
    }

    impl ProtocolHandler for ResetBlobs {
        async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
            self.dials.fetch_add(1, Ordering::SeqCst);
            let now = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_inflight.fetch_max(now, Ordering::SeqCst);
            // One connection carries every hash of that fetch. Count streams,
            // not dials, so a duplicate hash is visible.
            loop {
                let (mut send, mut recv) = match connection.accept_bi().await {
                    Ok(pair) => pair,
                    Err(_) => break,
                };
                self.streams.fetch_add(1, Ordering::SeqCst);
                let mut buf = [0u8; 256];
                let _ = recv.read(&mut buf).await;
                if !self.hold.is_zero() {
                    tokio::time::sleep(self.hold).await;
                }
                let _ = send.reset(VarInt::from_u32(3));
            }
            self.inflight.fetch_sub(1, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn wait_addr(endpoint: &Endpoint) -> EndpointAddr {
        for _ in 0..100 {
            let addr = endpoint.addr();
            if !addr.addrs.is_empty() {
                return addr;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("endpoint never became dialable");
    }

    async fn quiet_node(root: &std::path::Path) -> Node {
        let journal = crate::Journal::init(root, "pw").unwrap();
        journal
            .set_net_config(&NetConfig {
                relay_mode: "disabled".into(),
                relay_urls: vec![],
                public_lookup: false,
                local_discovery: false, ..Default::default() })
            .unwrap();
        Node::spawn_with_gc_interval(journal, Duration::from_secs(3600))
            .await
            .unwrap()
    }

    fn reference_missing_blob(node: &Node) {
        node.journal
            .store
            .append_local(
                node.journal.device_id(),
                crate::event::EventKind::Capture,
                Payload::Photo {
                    hash: Hash::from_bytes([0xAB; 32]).to_hex(),
                    size: 1024,
                    crypto: crate::event::BlobCrypto::placeholder(),
                },
                false,
            )
            .unwrap();
    }

    async fn bind_reset_provider(handler: ResetBlobs) -> (Endpoint, Router, EndpointAddr) {
        let endpoint = Endpoint::builder(presets::Minimal)
            .crypto_provider(crate::pq::provider())
            .relay_mode(iroh::RelayMode::Disabled)
            .bind()
            .await
            .unwrap();
        let router = Router::builder(endpoint.clone())
            .accept(iroh_blobs::ALPN, handler)
            .spawn();
        let addr = wait_addr(&endpoint).await;
        (endpoint, router, addr)
    }

    /// A burst of syncs must not open one blob download per sync.
    ///
    /// `fetch_missing_blobs` runs after every handshake, and the initiator
    /// closes the sync stream before the responder's download finishes, so a
    /// peer that reconnects in a loop stacks a download per attempt. Each
    /// attempt is its own QUIC connection, and a reset does not free it
    /// immediately.
    #[tokio::test]
    async fn overlapping_reset_fetches_stay_single_flight() {
        let dir = tempfile::tempdir().unwrap();
        let node = quiet_node(&dir.path().join("j")).await;
        reference_missing_blob(&node);

        let dials = Arc::new(AtomicUsize::new(0));
        let inflight = Arc::new(AtomicUsize::new(0));
        let max_inflight = Arc::new(AtomicUsize::new(0));
        let (_provider, _router, addr) = bind_reset_provider(ResetBlobs {
            dials: dials.clone(),
            streams: Arc::new(AtomicUsize::new(0)),
            inflight: inflight.clone(),
            max_inflight: max_inflight.clone(),
            hold: Duration::from_millis(400),
        })
        .await;

        let ep = node.ep();
        let fetch = || {
            fetch_missing_blobs(
                &ep,
                &node.blobs,
                &node.journal,
                &addr,
                &node.fetch_gate,
            )
        };
        let (r1, r2, r3, r4) = tokio::join!(fetch(), fetch(), fetch(), fetch());
        r1.unwrap();
        r2.unwrap();
        r3.unwrap();
        r4.unwrap();

        assert_eq!(
            max_inflight.load(Ordering::SeqCst),
            1,
            "blob fetches from overlapping syncs must share one in-flight download"
        );
        assert_eq!(
            dials.load(Ordering::SeqCst),
            1,
            "a hash the peer just reset must not be dialed again immediately"
        );

        node.shutdown().await;
    }

    /// The same missing hash, asked again on the next sync, waits out a
    /// backoff instead of dialing on every handshake.
    #[tokio::test]
    async fn reset_blob_is_not_refetched_until_backoff_clears() {
        let dir = tempfile::tempdir().unwrap();
        let node = quiet_node(&dir.path().join("j")).await;
        reference_missing_blob(&node);

        let dials = Arc::new(AtomicUsize::new(0));
        let (_provider, _router, addr) = bind_reset_provider(ResetBlobs {
            dials: dials.clone(),
            streams: Arc::new(AtomicUsize::new(0)),
            inflight: Arc::new(AtomicUsize::new(0)),
            max_inflight: Arc::new(AtomicUsize::new(0)),
            hold: Duration::ZERO,
        })
        .await;

        let ep = node.ep();
        let fetch = || {
            fetch_missing_blobs(
                &ep,
                &node.blobs,
                &node.journal,
                &addr,
                &node.fetch_gate,
            )
        };
        fetch().await.unwrap();
        fetch().await.unwrap();
        assert_eq!(
            dials.load(Ordering::SeqCst),
            1,
            "second sync must not redial a hash that just failed"
        );

        // A later sync, once the pause is lifted, tries again.
        node.fetch_gate.clear();
        fetch().await.unwrap();
        assert_eq!(dials.load(Ordering::SeqCst), 2);

        node.shutdown().await;
    }

    /// The same hash referenced by two captures is one download, not two.
    #[tokio::test]
    async fn duplicate_blob_refs_are_fetched_once() {
        let dir = tempfile::tempdir().unwrap();
        let node = quiet_node(&dir.path().join("j")).await;
        reference_missing_blob(&node);
        reference_missing_blob(&node);

        let streams = Arc::new(AtomicUsize::new(0));
        let (_provider, _router, addr) = bind_reset_provider(ResetBlobs {
            dials: Arc::new(AtomicUsize::new(0)),
            streams: streams.clone(),
            inflight: Arc::new(AtomicUsize::new(0)),
            max_inflight: Arc::new(AtomicUsize::new(0)),
            hold: Duration::ZERO,
        })
        .await;

        fetch_missing_blobs(
            &node.ep(),
            &node.blobs,
            &node.journal,
            &addr,
            &node.fetch_gate,
        )
        .await
        .unwrap();
        assert_eq!(
            streams.load(Ordering::SeqCst),
            1,
            "two captures of one hash must open one blob stream"
        );
        node.shutdown().await;
    }

    #[test]
    fn blob_retry_backs_off_exponentially_and_caps() {
        assert_eq!(FetchGate::retry_delay(1), Duration::from_secs(15));
        assert_eq!(FetchGate::retry_delay(2), Duration::from_secs(30));
        assert_eq!(FetchGate::retry_delay(3), Duration::from_secs(60));
        assert_eq!(FetchGate::retry_delay(6), Duration::from_secs(480));
        assert_eq!(FetchGate::retry_delay(7), Duration::from_secs(15 * 60));
        assert_eq!(FetchGate::retry_delay(100), Duration::from_secs(15 * 60));
    }
}
