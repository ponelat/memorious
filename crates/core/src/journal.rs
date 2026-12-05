//! The journal: a data directory holding the event log, blob store, and identity.
//!
//! Identity model: the journal secret is shared by all paired devices (possession = trust);
//! the device id is unique per device and namespaces its seq counter.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rand::TryRngCore;
use serde::{Deserialize, Serialize};

use crate::crypto::{self, KdfParams, KeySet};
use crate::event::{BlobCrypto, Event, EventKind, Payload};
use crate::store::Store;

/// 32-byte shared journal secret, hex-encoded in tickets and storage.
pub const SECRET_LEN: usize = 32;

const KEYS_FILE: &str = "keys.json";

/// Parse a Cargo-style `major.minor.patch` version string for ordering.
/// `None` for anything that doesn't fit — a `version_seen` event's `version`
/// field is open-world (a future build could put anything there), and an
/// unparseable one should never win a comparison.
fn parse_semver(v: &str) -> Option<(u64, u64, u64)> {
    let mut parts = v.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// Plaintext sidecar holding what unlock needs *before* the database opens:
/// the Argon2id salt (derived from the journal secret, not sensitive) and the
/// KDF parameters. Never key material.
#[derive(Serialize, Deserialize)]
struct KeysFile {
    version: u32,
    kdf: String,
    /// base64, 16 bytes.
    salt: String,
    #[serde(flatten)]
    params: KdfParams,
}

/// Device ids look like `dev-<uuid>`; annotation targets with this prefix are
/// device names, everything else is enrichment on an event.
const DEVICE_ID_PREFIX: &str = "dev-";
const DEVICE_NAME_MAX: usize = 64;
/// Annotation target carrying the master-password proof (see `write_password_proof`).
pub const PASSWORD_PROOF_TARGET: &str = "journal:password-proof";

/// Span of the visible timeline (non-redacted captures).
#[derive(Debug, Clone, serde::Serialize)]
pub struct TimelineStats {
    pub entries: usize,
    /// Unix ms of the oldest / newest visible entry; `None` when empty.
    pub first_recorded_at: Option<i64>,
    pub last_recorded_at: Option<i64>,
}

/// Bytes on disk under this journal's root.
#[derive(Debug, Clone, serde::Serialize)]
pub struct StorageUsage {
    /// The SQLCipher database (incl. WAL/shm sidecars).
    pub db_bytes: u64,
    /// The iroh-blobs store (sealed media ciphertext).
    pub blobs_bytes: u64,
}

/// Traffic-light summary of replication state; see [`Journal::sync_health`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct SyncHealth {
    pub color: String, // "green" | "yellow" | "red"
    pub pending: bool,
    pub stalest_ms: Option<i64>,
    /// Every peer we know.
    pub peers: usize,
    /// The ones the light waits on: peers not marked optional (the default).
    pub required_peers: usize,
    /// Required peers whose last-seen holdings fall short of ours: behind on
    /// events, or missing media their own retention policy does not excuse.
    pub peers_behind: usize,
}

/// What a device holds of the journal's media, as it reports itself in the
/// sync handshake (and as we remember it for each peer). Counts are over the
/// blobs the event log references; `evictable` is the slice its retention
/// policy currently lets go, so `held + evictable >= referenced` means
/// "complete, by its own rules". `policy` explains the gap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MediaHeld {
    pub referenced: u64,
    pub held: u64,
    pub evictable: u64,
    /// Declared lost for good (`media_lost` events): referenced, held by no
    /// device, and no longer waited for.
    pub lost: u64,
    /// Bytes in the blob store (everything on disk, not just referenced).
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub policy: Option<crate::retention::RetentionPolicy>,
}

impl MediaHeld {
    /// Referenced blobs neither held nor excused by policy.
    pub fn missing(&self) -> u64 {
        self.referenced
            .saturating_sub(self.held)
            .saturating_sub(self.evictable)
            .saturating_sub(self.lost)
    }
    pub fn complete(&self) -> bool {
        self.missing() == 0
    }
}

/// A peer's holdings as of our last completed handshake with it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PeerHoldings {
    /// What the peer holds as we infer it after an exchange: our own heads when both sides finished (events went both ways).
    pub heads: Option<crate::store::Heads>,
    /// What the peer itself reported at its last handshake (before that exchange): its own word, one sync behind. The difference
    /// from `heads` is what was sent and is not yet confirmed by the peer.
    pub confirmed: Option<crate::store::Heads>,
    pub media: Option<MediaHeld>,
}

/// One device's self-announced build, from its latest `version_seen` infra
/// event — the Peers page's "who's out of date" (LOG.md 2026-09-21).
/// `git_sha`/`build_date` are `None` for an announcement made before this
/// engine round added them to `version_seen`'s payload — an older peer's
/// announcement, not a broken one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PeerBuild {
    pub version: String,
    pub git_sha: Option<String>,
    pub build_date: Option<String>,
    /// True when this device's own running version is strictly newer than
    /// this peer's — same semver comparison `newer_version_available` uses
    /// for the journal-wide "update available" banner, applied per row.
    /// Always false for this device's own entry (compared to itself).
    pub behind: bool,
}

pub struct Journal {
    pub store: Store,
    root: PathBuf,
    device_id: String,
    /// Behind a lock: a network rotation replaces the shared secret (and with it the salt and the keys) in place.
    secret: std::sync::RwLock<[u8; SECRET_LEN]>,
    /// Argon2id salt and params — fixed for the journal's life (derived from
    /// `secret`, not the password; see `crypto::salt_from_secret`), kept
    /// here so a master-password rotation can re-derive keys without
    /// re-reading `keys.json`.
    salt: std::sync::RwLock<[u8; crypto::SALT_LEN]>,
    params: KdfParams,
    /// Behind a lock, not a plain field: a master-password rotation swaps
    /// this in place (`rotate_master_password`/`adopt_master_password`)
    /// while `Journal` is shared behind `Arc<Node>`.
    pub(crate) keys: std::sync::RwLock<KeySet>,
    /// The content roots this device can open (see "content roots" below), by id. Loaded from the log; never written to disk.
    roots: std::sync::RwLock<std::collections::BTreeMap<u64, [u8; crypto::KEY_LEN]>>,
}

/// Progress of a master-password change in this process: (done, total) steps. (0, 0) when none has run.
pub static ROTATE_PROGRESS: (std::sync::atomic::AtomicU64, std::sync::atomic::AtomicU64) =
    (std::sync::atomic::AtomicU64::new(0), std::sync::atomic::AtomicU64::new(0));

const PASSWORD_VERIFIED: &str = "password_verified";

impl Journal {
    /// Create a brand-new journal (fresh secret) in `root`. Fails if one exists.
    pub fn init(root: &Path, password: &str) -> Result<Self> {
        let mut secret = [0u8; SECRET_LEN];
        rand::rngs::OsRng.try_fill_bytes(&mut secret)?;
        let journal = Self::init_with_secret(root, secret, password)?;
        // The creator knows the password by definition: publish the proof
        // every later device must pass (see `prove_password`).
        journal.write_password_proof()?;
        journal.store.meta_set(PASSWORD_VERIFIED, b"1")?;
        journal.ensure_roots()?;
        Ok(journal)
    }

    /// Create a journal joined to an existing one (secret from a pairing ticket).
    /// The password must be the journal's master password — media keys wrapped
    /// by other devices won't unwrap otherwise (checked after the first sync).
    pub fn init_with_secret(root: &Path, secret: [u8; SECRET_LEN], password: &str) -> Result<Self> {
        Self::init_with_secret_as(root, secret, password, None)
    }

    /// [`Self::init_with_secret`] as a given device. A join that has to try the master password again makes a new journal each time;
    /// keeping the device id the same means the device it presents to the others is the same one every time, not a new one per try.
    pub fn init_with_secret_as(root: &Path, secret: [u8; SECRET_LEN], password: &str, device_id: Option<&str>) -> Result<Self> {
        if root.join("db.sqlite").exists() {
            bail!("journal already exists at {}", root.display());
        }
        std::fs::create_dir_all(root.join("blobs")).context("create data dir")?;
        let salt = crypto::salt_from_secret(&secret);
        let params = KdfParams::default();
        let keys_file = KeysFile {
            version: 1,
            kdf: "argon2id".into(),
            salt: data_encoding::BASE64.encode(&salt),
            params,
        };
        std::fs::write(
            root.join(KEYS_FILE),
            serde_json::to_vec_pretty(&keys_file)?,
        )
        .context("write keys.json")?;
        let keys = KeySet::derive(password, &salt, &params)?;
        let store = Store::open(&root.join("db.sqlite"), &keys.db_key_hex())?;
        let device_id = match device_id {
            Some(id) if id.starts_with(DEVICE_ID_PREFIX) => id.to_string(),
            _ => format!("{DEVICE_ID_PREFIX}{}", uuid::Uuid::now_v7().simple()),
        };
        store.meta_set("device_id", device_id.as_bytes())?;
        store.meta_set("journal_secret", &secret)?;
        Ok(Self {
            store,
            root: root.to_path_buf(),
            device_id,
            secret: std::sync::RwLock::new(secret),
            salt: std::sync::RwLock::new(salt),
            params,
            keys: std::sync::RwLock::new(keys),
            roots: Default::default(),
        })
    }

    /// Remove what [`Self::init_with_secret`] just created, after a pairing
    /// that failed before the journal was worth keeping. Only the files init
    /// writes (database + sidecars, keys.json, the empty blob store) — never
    /// anything else that may live under `root`. Best effort, errors ignored:
    /// the caller is already returning the real error.
    pub fn discard_created(root: &Path) {
        for name in ["db.sqlite", "db.sqlite-wal", "db.sqlite-shm", "db.sqlite-journal", KEYS_FILE] {
            let _ = std::fs::remove_file(root.join(name));
        }
        let _ = std::fs::remove_dir_all(root.join("blobs"));
    }

    /// Open an existing journal with its master password.
    pub fn open(root: &Path, password: &str) -> Result<Self> {
        if !root.join("db.sqlite").exists() {
            bail!("no journal at {} (run init first)", root.display());
        }
        let keys_path = root.join(KEYS_FILE);
        if !keys_path.exists() {
            bail!(
                "journal at {} has no keys.json — it is not an encrypted Memorious journal",
                root.display()
            );
        }
        let keys_file: KeysFile = serde_json::from_slice(
            &std::fs::read(&keys_path).context("read keys.json")?,
        )
        .context("parse keys.json")?;
        if keys_file.version != 1 || keys_file.kdf != "argon2id" {
            bail!("keys.json from a newer memorious — upgrade this build");
        }
        let salt_vec = data_encoding::BASE64
            .decode(keys_file.salt.as_bytes())
            .context("keys.json salt")?;
        let salt: [u8; crypto::SALT_LEN] = salt_vec
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("keys.json salt has wrong length"))?;
        let keys = KeySet::derive(password, &salt, &keys_file.params)?;
        let store = Store::open(&root.join("db.sqlite"), &keys.db_key_hex())?;
        let device_id = String::from_utf8(
            store
                .meta_get("device_id")?
                .context("journal missing device_id")?,
        )?;
        let secret_bytes = store
            .meta_get("journal_secret")?
            .context("journal missing secret")?;
        let secret: [u8; SECRET_LEN] = secret_bytes
            .as_slice()
            .try_into()
            .map_err(|_| anyhow::anyhow!("malformed journal secret"))?;
        let journal = Self {
            store,
            root: root.to_path_buf(),
            device_id,
            secret: std::sync::RwLock::new(secret),
            salt: std::sync::RwLock::new(salt),
            params: keys_file.params,
            keys: std::sync::RwLock::new(keys),
            roots: Default::default(),
        };
        journal.ensure_password_proof()?;
        journal.ensure_roots()?;
        Ok(journal)
    }

    // ---- media keys ----

    /// Wrap a sealed blob's key material into a capture event's envelope: under the newest content root this device holds, or (a device
    /// that has none yet, such as a joiner that has not synced) directly under the password-derived key.
    pub fn wrap_blob_keys(&self, sealed: &crypto::Sealed) -> Result<BlobCrypto> {
        if self.roots.read().unwrap().is_empty() {
            let _ = self.load_roots(); // the creator's roots may have arrived by sync since this was opened
        }
        if let Some((id, root)) = self.roots.read().unwrap().iter().next_back() {
            return crypto::wrap_under_root(root, *id, &sealed.ck, &sealed.nonce_base);
        }
        self.keys.read().unwrap().wrap(&sealed.ck, &sealed.nonce_base)
    }

    /// Recover a blob's (content key, nonce base) from one envelope: through its content root when it names one (loading roots from the
    /// log if this device has not seen that one yet), else with the password-derived key.
    pub fn unwrap_blob_keys(
        &self,
        crypto: &BlobCrypto,
    ) -> Result<([u8; crypto::KEY_LEN], [u8; crypto::NONCE_BASE_LEN])> {
        match crypto.root {
            None => self.keys.read().unwrap().unwrap(crypto),
            Some(id) => {
                if !self.roots.read().unwrap().contains_key(&id) {
                    self.load_roots()?;
                }
                let roots = self.roots.read().unwrap();
                let root = roots.get(&id).context("content root unavailable — wrong master password, or this device has not caught up with a key change")?;
                crypto::unwrap_under_root(root, crypto)
            }
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn blobs_dir(&self) -> PathBuf {
        self.root.join("blobs")
    }

    /// Seal bytes that stay on this device under a key derived from the master password (see `KeySet::local_seal`).
    pub fn seal_local(&self, context: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
        self.keys.read().unwrap().local_seal(context, plaintext)
    }

    /// Open what [`Self::seal_local`] sealed; an error means "treat it as missing" (another password, changed, or not ours).
    pub fn open_local(&self, context: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        self.keys.read().unwrap().local_open(context, sealed)
    }

    pub fn device_id(&self) -> &str {
        &self.device_id
    }

    /// The shared secret of the network this journal belongs to (what an invite carries). A copy: a rotation can replace it.
    pub fn secret(&self) -> [u8; SECRET_LEN] {
        *self.secret.read().unwrap()
    }

    pub(crate) fn salt(&self) -> [u8; crypto::SALT_LEN] {
        *self.salt.read().unwrap()
    }

    // ---- master password proof ----
    //
    // The pairing ticket authorizes replication of the event log; the master
    // password authorizes reading media (per-blob keys are wrapped under a
    // password-derived key). Until 2026-09-12 the only cross-device password
    // check was unwrapping a media key, so a journal with no media yet
    // accepted ANY password on join — and the joiner's own captures were then
    // wrapped under keys no other device could open. The proof is a throwaway
    // content key wrapped exactly like a media key, published as an annotation
    // on a reserved target (replicates like device names, older peers ignore
    // it). Anyone holding the right password unwraps it; nobody else can.

    /// Validate a candidate against this peer's active database key, without
    /// opening another connection or changing the journal password.
    pub fn check_master_password(&self, password: &str) -> Result<()> {
        let candidate = KeySet::derive(password, &self.salt(), &self.params)?;
        let candidate = zeroize::Zeroizing::new(candidate.db_key_hex());
        let active = zeroize::Zeroizing::new(self.keys.read().unwrap().db_key_hex());
        if candidate != active { bail!("wrong master password"); }
        Ok(())
    }

    /// Publish the password proof (creator, or a device that has proven the
    /// password some other way), under whichever keys are currently active —
    /// so re-publishing after a master-password rotation moves the proof
    /// forward too. Latest annotation wins, so re-publishing is harmless.
    pub fn write_password_proof(&self) -> Result<Event> {
        let mut ck = [0u8; crypto::KEY_LEN];
        rand::rngs::OsRng.try_fill_bytes(&mut ck)?;
        let mut nonce_base = [0u8; crypto::NONCE_BASE_LEN];
        rand::rngs::OsRng.try_fill_bytes(&mut nonce_base)?;
        let proof = self.keys.read().unwrap().wrap(&ck, &nonce_base)?;
        self.annotate(PASSWORD_PROOF_TARGET, &serde_json::to_string(&proof)?)
    }

    /// Every proof annotation in the log, latest first.
    fn password_proofs(&self) -> Result<Vec<Event>> {
        let mut proofs: Vec<Event> = self
            .store
            .all_events()?
            .into_iter()
            .filter(|e| matches!(&e.payload, Payload::Annotation { target, .. } if target == PASSWORD_PROOF_TARGET))
            .collect();
        proofs.sort_by(|a, b| (b.recorded_at, &b.event_id).cmp(&(a.recorded_at, &a.event_id)));
        Ok(proofs)
    }

    fn parse_proof(e: &Event) -> Result<BlobCrypto> {
        match &e.payload {
            Payload::Annotation { text, .. } => serde_json::from_str(text).context("password proof"),
            _ => bail!("not a proof event"),
        }
    }

    /// What the proof check looked at, for the log when a password does not match: every proof annotation (newest first) as
    /// `device:age-in-hours`, and how many events other devices wrote.
    pub fn proof_report(&self) -> String {
        let now = crate::store::now_ms();
        let proofs = self.password_proofs().unwrap_or_default();
        let list: Vec<String> = proofs
            .iter()
            .map(|e| format!("{}{}:{}h", if e.device_id == self.device_id { "self-" } else { "" }, &e.device_id[..e.device_id.len().min(12)], (now - e.recorded_at) / 3_600_000))
            .collect();
        let others = self.store.all_events().map(|v| v.iter().filter(|e| e.device_id != self.device_id).count()).unwrap_or(0);
        format!("{} proofs [{}], {} events from other devices", proofs.len(), list.join(", "), others)
    }

    /// The journal's published proof (any device's, latest), if one exists.
    pub fn password_proof(&self) -> Result<Option<BlobCrypto>> {
        self.password_proofs()?.first().map(Self::parse_proof).transpose()
    }

    /// Prove this device's master password against what OTHER devices wrote:
    /// their latest proof, else a media key one of them wrapped. Our own
    /// proof or captures prove nothing (a device that joined with the wrong
    /// password would happily vouch for itself). `Ok(true)` = proven,
    /// `Ok(false)` = nothing to check against (a legacy journal with no
    /// media, seen only from a joiner), `Err` = mismatch.
    pub fn prove_password(&self) -> Result<bool> {
        let proven = self.prove_keys(&self.keys.read().unwrap())?;
        if proven {
            self.store.meta_set(PASSWORD_VERIFIED, b"1")?;
        }
        Ok(proven)
    }

    /// This device has, at some point, had its password confirmed against the journal (it created it, joined and proved it, or
    /// changed/adopted it). From then on the database key itself is the check at open; other devices' proofs may legitimately
    /// be under a different password (one of them changed it, or this one did).
    fn password_verified(&self) -> bool {
        if matches!(self.store.meta_get(PASSWORD_VERIFIED), Ok(Some(_))) {
            return true;
        }
        // Journals from before the marker existed: the creator knows its password by definition, and a joiner that survived its
        // first sync passed the proof then (a failed one is wiped).
        let creator = self.store.all_events().ok().and_then(|evs| {
            evs.into_iter().min_by(|a, b| (a.recorded_at, &a.event_id).cmp(&(b.recorded_at, &b.event_id))).map(|e| e.device_id == self.device_id)
        });
        let synced = self.store.meta_scan("peer_last_ok:").map(|v| !v.is_empty()).unwrap_or(false);
        creator == Some(true) || synced
    }

    /// [`Self::prove_password`], parameterized over a candidate key set — the
    /// same check, but usable *before* `candidate` becomes `self.keys` (see
    /// `adopt_master_password`).
    fn prove_keys(&self, candidate: &KeySet) -> Result<bool> {
        if let Some(proof) = self
            .password_proofs()?
            .iter()
            .find(|e| e.device_id != self.device_id)
        {
            candidate
                .unwrap(&Self::parse_proof(proof)?)
                .context("master password doesn't match this journal")?;
            return Ok(true);
        }
        for ev in self.store.all_events()? {
            if ev.device_id == self.device_id {
                continue;
            }
            if let Some(crypto) = ev.payload.blob_crypto() {
                candidate
                    .unwrap(crypto)
                    .context("master password doesn't match this journal")?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// On open: fail if the password is provably wrong; publish the proof if
    /// none exists and this device can vouch for it (it created the journal,
    /// or it unwrapped another device's media key). A joiner of a legacy
    /// media-less journal can do neither and leaves it to the creator.
    fn ensure_password_proof(&self) -> Result<()> {
        let proven = match self.prove_password() {
            Ok(p) => p,
            // The database opened, so the password is right for what is on this device; the proofs that disagree are from a
            // device on another password.
            Err(e) if self.password_verified() && format!("{e:#}").contains("master password doesn't match") => false,
            Err(e) => return Err(e),
        };
        if self.password_proof()?.is_some() {
            return Ok(());
        }
        let creator = self
            .store
            .all_events()?
            .into_iter()
            .min_by(|a, b| (a.recorded_at, &a.event_id).cmp(&(b.recorded_at, &b.event_id)))
            .map(|first| first.device_id == self.device_id)
            .unwrap_or(true);
        if proven || creator {
            self.write_password_proof()?;
        }
        Ok(())
    }

    // ---- content roots ----
    //
    // A capture's content key is wrapped under a **content root**: one random 32-byte key per epoch of the journal (a new one each time
    // the keys are rotated). All the roots live in one `content_roots` infra event, each wrapped under the password-derived key, so
    // changing the password re-wraps a handful of keys in ONE event instead of one event per capture. A new capture uses the newest
    // root; old captures keep the root they were made under, and the new event carries every root so a device with the new password
    // reads the whole past. A device that has not adopted the new password cannot open the newest event, so it keeps the roots it
    // already has and reads what it always could, but nothing wrapped under the newer root.
    //
    // What this does NOT do: events are immutable, so the old event (roots wrapped under the old password) stays in the log forever;
    // anyone with the old password and a copy of the log still opens everything from before the rotation.

    const CONTENT_ROOTS: &'static str = "content_roots";

    /// Load the content roots this device can open from the log: the newest `content_roots` event whose roots all open under the
    /// current keys. Roots already known are kept (an older event never removes one).
    pub(crate) fn load_roots(&self) -> Result<()> {
        let events = self.infra_events(Self::CONTENT_ROOTS)?; // oldest first
        for ev in events.iter().rev() {
            let Payload::Infra { data, .. } = &ev.payload else { continue };
            let Some(map) = data.get("roots").and_then(|r| r.as_object()) else { continue };
            let keys = self.keys.read().unwrap();
            let mut opened = std::collections::BTreeMap::new();
            for (id, wrapped) in map {
                let (Ok(id), Some(w)) = (id.parse::<u64>(), wrapped.as_str()) else { continue };
                if let Ok(root) = keys.unwrap_root(w) {
                    opened.insert(id, root);
                }
            }
            drop(keys);
            if !opened.is_empty() {
                self.roots.write().unwrap().extend(opened);
                return Ok(());
            }
        }
        Ok(())
    }

    /// Write the `content_roots` event for `roots`, wrapped under `keys`.
    fn publish_roots(&self, keys: &KeySet, roots: &std::collections::BTreeMap<u64, [u8; crypto::KEY_LEN]>) -> Result<()> {
        let mut wrapped = serde_json::Map::new();
        for (id, root) in roots {
            wrapped.insert(id.to_string(), serde_json::Value::String(keys.wrap_root(root)?));
        }
        self.append_infra(Self::CONTENT_ROOTS, None, serde_json::json!({ "roots": wrapped }))?;
        Ok(())
    }

    /// On open: load the roots; if the journal has none at all and this device created it, make root 0 (an older journal gets one the
    /// first time it is opened by its creator, like the password proof). A joiner leaves it to the creator: roots reach it by sync.
    fn ensure_roots(&self) -> Result<()> {
        self.load_roots()?;
        if !self.roots.read().unwrap().is_empty() || !self.infra_events(Self::CONTENT_ROOTS)?.is_empty() {
            return Ok(());
        }
        let creator = self
            .store
            .all_events()?
            .into_iter()
            .min_by(|a, b| (a.recorded_at, &a.event_id).cmp(&(b.recorded_at, &b.event_id)))
            .map(|first| first.device_id == self.device_id)
            .unwrap_or(true);
        if creator {
            let roots = std::collections::BTreeMap::from([(0u64, crypto::new_root()?)]);
            self.publish_roots(&self.keys.read().unwrap(), &roots)?;
            *self.roots.write().unwrap() = roots;
        }
        Ok(())
    }

    // ---- master password rotation ----
    //
    // The Argon2id salt is a pure function of the journal secret, not the
    // password (`salt`/`params` above), so rotating never touches keys.json.
    // Per-blob content keys (CKs) never need re-encrypting either — only
    // their *wrap* does, and only for existing captures, since an Event is
    // immutable: `rotate_master_password` appends one `key_rewrap` infra
    // event per capture instead of touching the original. `current_blob_crypto`
    // is where a reader picks the newest wrap over the capture's own.

    /// Change the master password on *this* device: re-wrap every existing
    /// capture's content key under the new key, re-key the local database,
    /// and start using the new key. Every other device must separately run
    /// [`Self::adopt_master_password`] once told the new password
    /// out-of-band — the password itself never travels through the event
    /// log (see the module note on pairing tickets).
    pub fn rotate_master_password(&self, new_password: &str) -> Result<()> {
        use std::sync::atomic::Ordering::Relaxed;
        let new_keys = KeySet::derive(new_password, &self.salt(), &self.params)?;
        self.load_roots()?;
        // Captures made before content roots (their key is wrapped straight under the password) are moved under the newest root once,
        // here, one `key_rewrap` each; after that a rotation never touches a capture again.
        let legacy: Vec<Event> = if self.roots.read().unwrap().is_empty() {
            Vec::new()
        } else {
            self.store
                .all_events()?
                .into_iter()
                .filter(|e| e.kind == EventKind::Capture && e.payload.blob_crypto().is_some())
                .filter(|e| {
                    let original = e.payload.blob_crypto().expect("filtered");
                    self.latest_capture_envelope(&e.event_id, original).map(|c| c.root.is_none()).unwrap_or(false)
                })
                .collect()
        };
        // legacy captures, one step each, plus: roots, database, proof
        let total = legacy.len() as u64 + 3;
        ROTATE_PROGRESS.0.store(0, Relaxed);
        ROTATE_PROGRESS.1.store(total, Relaxed);
        let (cur_id, cur_root) = self.roots.read().unwrap().iter().next_back().map(|(i, r)| (*i, *r)).context("this device has no content root yet: sync with another device first")?;
        for ev in legacy {
            ROTATE_PROGRESS.0.fetch_add(1, Relaxed);
            let original = ev.payload.blob_crypto().expect("filtered");
            let current = self.latest_capture_envelope(&ev.event_id, original)?;
            let (ck, nonce_base) = self.keys.read().unwrap().unwrap(&current)?;
            let rewrapped = crypto::wrap_under_root(&cur_root, cur_id, &ck, &nonce_base)?;
            self.append_infra("key_rewrap", Some(&ev.event_id), serde_json::to_value(&rewrapped)?)?;
        }
        // A new root for everything captured from now on, and ONE event with every root under the new password.
        let mut roots = self.roots.read().unwrap().clone();
        roots.insert(cur_id + 1, crypto::new_root()?);
        self.publish_roots(&new_keys, &roots)?;
        ROTATE_PROGRESS.0.fetch_add(1, Relaxed);
        self.store.rekey(&new_keys.db_key_hex())?;
        *self.keys.write().unwrap() = new_keys;
        *self.roots.write().unwrap() = roots;
        self.store.meta_set(PASSWORD_VERIFIED, b"1")?;
        ROTATE_PROGRESS.0.fetch_add(1, Relaxed);
        // Moves the proof forward under the new key, so any device that
        // hasn't adopted yet can still verify a *correct* new password once
        // it's told it (see `prove_keys`), and a brand-new joiner works too.
        self.write_password_proof()?;
        // The door is derived from the keys, so it has just changed too: a new network name and epoch say so to everyone who sees it.
        self.bump_network()?;
        ROTATE_PROGRESS.0.store(total, Relaxed);
        Ok(())
    }

    /// Catch up to a master-password rotation another device already
    /// published: verify `candidate` against the latest password proof not
    /// authored by this device, and if it's right, re-key locally and start
    /// using it. Errors (rather than silently no-op) if there's no proof
    /// from anyone else to verify against yet — sync first.
    pub fn adopt_master_password(&self, candidate: &str) -> Result<()> {
        let candidate_keys = KeySet::derive(candidate, &self.salt(), &self.params)?;
        // No check against the log here: the proofs this device holds predate the change (it could not sync, the door had moved), so
        // they cannot tell a typo from the new password. The door decides at the next sync: a wrong password never passes it, and
        // entering the right one again fixes a typo.
        self.store.rekey(&candidate_keys.db_key_hex())?;
        *self.keys.write().unwrap() = candidate_keys;
        self.store.meta_set(PASSWORD_VERIFIED, b"1")?;
        self.clear_stale()?;
        let _ = self.load_roots(); // the newest roots arrive with the next sync; what is already held keeps working
        Ok(())
    }

    /// This device's own newest envelope for a capture: the latest
    /// `key_rewrap` it (monotonically) knows of, else the original. Used
    /// only from [`Self::rotate_master_password`], where "latest" is
    /// unambiguous — this device's own history is always consistent with
    /// its own `self.keys`. NOT what a general reader should use (see
    /// [`Self::unwrap_capture_blob_keys`]): a peer that hasn't adopted a
    /// rotation yet has an *older* active key than the latest rewrap.
    fn latest_capture_envelope(&self, capture_event_id: &str, original: &BlobCrypto) -> Result<BlobCrypto> {
        match self.latest_infra_for_target("key_rewrap", capture_event_id)? {
            Some(Event { payload: Payload::Infra { data, .. }, .. }) => {
                serde_json::from_value(data).context("malformed key_rewrap envelope")
            }
            _ => Ok(original.clone()),
        }
    }

    /// Recover a capture's (content key, nonce base) under whichever key
    /// this device actually has active right now — trying every envelope
    /// the capture has ever had (its original, and any `key_rewrap`s,
    /// newest first) for the one that unwraps. This is what makes rotation
    /// safe for peers on different schedules: a device that hasn't adopted
    /// a rotation yet still reads old media fine (its original envelope
    /// unwraps under its still-old key); one that has adopted reads via
    /// whichever rewrap matches its new key.
    pub fn unwrap_capture_blob_keys(
        &self,
        capture_event_id: &str,
        original: &BlobCrypto,
    ) -> Result<([u8; crypto::KEY_LEN], [u8; crypto::NONCE_BASE_LEN])> {
        let mut rewraps = self.infra_events("key_rewrap")?; // oldest first
        rewraps.retain(|e| {
            matches!(&e.payload, Payload::Infra { target: Some(t), .. } if t == capture_event_id)
        });
        for candidate in rewraps.iter().rev() {
            let Payload::Infra { data, .. } = &candidate.payload else {
                unreachable!("filtered to Payload::Infra above")
            };
            let Ok(envelope) = serde_json::from_value::<BlobCrypto>(data.clone()) else { continue };
            if let Ok(unwrapped) = self.unwrap_blob_keys(&envelope) {
                return Ok(unwrapped);
            }
        }
        self.unwrap_blob_keys(original).context(
            "content key won't unwrap — wrong master password, or this device hasn't \
             adopted a master-password rotation yet",
        )
    }

    // ---- sync health ----

    /// A completed event sync with `peer` (either direction): remember when,
    /// and snapshot our heads so "pending to push" is detectable later.
    /// `device` maps the peer's endpoint id to its journal device id when the
    /// peer told us; `discovery` records how the peer entered our world
    /// ("ticket"/"inbound") — set at first contact, never rewritten.
    pub fn record_sync_contact(
        &self,
        peer: &str,
        now_ms: i64,
        device: Option<&str>,
        discovery: &str,
    ) -> Result<()> {
        self.store
            .meta_set(&format!("peer_last_ok:{peer}"), &now_ms.to_le_bytes())?;
        if let Some(device) = device {
            self.store
                .meta_set(&format!("peer_device:{peer}"), device.as_bytes())?;
        }
        if self.store.meta_get(&format!("peer_discovery:{peer}"))?.is_none() {
            self.store
                .meta_set(&format!("peer_discovery:{peer}"), discovery.as_bytes())?;
        }
        let heads = self.store.heads()?;
        self.store
            .meta_set("last_sync_heads", &serde_json::to_vec(&heads)?)?;
        Ok(())
    }

    /// Remember what a peer holds, as of a completed handshake: the heads
    /// both sides converged on (events sync both ways, so ours after the
    /// exchange are exactly the peer's) and the media tally it reported in
    /// its Hello/HelloAck (taken before that sync's blob fetch — the next
    /// handshake corrects it). This is the version-vector "ack": what the
    /// peer has, per device, not merely when we last heard from it.
    pub fn record_peer_holdings(
        &self,
        peer: &str,
        heads: &crate::store::Heads,
        media: Option<&MediaHeld>,
    ) -> Result<()> {
        self.store
            .meta_set(&format!("peer_heads:{peer}"), &serde_json::to_vec(heads)?)?;
        if let Some(media) = media {
            self.store
                .meta_set(&format!("peer_media:{peer}"), &serde_json::to_vec(media)?)?;
        }
        Ok(())
    }

    /// What the peer told us it holds (its heads in its handshake message). Unlike `record_peer_holdings` this is not inferred.
    pub fn record_peer_confirmed(&self, peer: &str, heads: &crate::store::Heads) -> Result<()> {
        self.store.meta_set(&format!("peer_confirmed:{peer}"), &serde_json::to_vec(heads)?)
    }

    pub fn peer_holdings(&self, peer: &str) -> Result<PeerHoldings> {
        let heads = match self.store.meta_get(&format!("peer_heads:{peer}"))? {
            Some(bytes) => serde_json::from_slice(&bytes).ok(),
            None => None,
        };
        let media = match self.store.meta_get(&format!("peer_media:{peer}"))? {
            Some(bytes) => serde_json::from_slice(&bytes).ok(),
            None => None,
        };
        let confirmed = match self.store.meta_get(&format!("peer_confirmed:{peer}"))? {
            Some(bytes) => serde_json::from_slice(&bytes).ok(),
            None => None,
        };
        Ok(PeerHoldings { heads, confirmed, media })
    }

    /// Events a peer lacks, judged by its last-seen heads against ours: the
    /// sum over devices of `ours - theirs`. `None` when we have never
    /// recorded the peer's heads (synced before this build).
    pub fn peer_events_missing(&self, peer_heads: &crate::store::Heads) -> Result<u64> {
        // Housekeeping a node writes on its own (where it can be reached, what media it lacks, releases) is not "waiting to be sent" as
        // far as health goes: it is published after each sync, so it would otherwise make every peer look one event behind.
        Ok(self.store.events_missing_from(peer_heads)?.iter().filter(|e| !is_housekeeping(e)).count() as u64)
    }

    /// Sum of heads: how many events the log holds across all devices.
    pub fn events_total(&self) -> Result<u64> {
        Ok(self.store.heads()?.values().sum())
    }

    /// Whether the traffic light waits on `peer`. Every peer counts until it is
    /// marked optional. A local preference of this device — deliberately not an
    /// event, so it is never synced and each device chooses what it needs.
    pub fn peer_required(&self, peer: &str) -> Result<bool> {
        Ok(self.store.meta_get(&format!("peer_optional:{peer}"))?.is_none())
    }

    pub fn set_peer_required(&self, peer: &str, required: bool) -> Result<()> {
        let key = format!("peer_optional:{peer}");
        if required {
            self.store.meta_delete(&key)
        } else {
            self.store.meta_set(&key, b"1")
        }
    }

    /// Traffic light for the sync status UX (UNDERSTANDING.md), judged by the
    /// *required* peers only (all of them unless marked optional): red = a
    /// required peer unheard-from for 48h (outranks all), yellow = local data
    /// no peer has picked up yet OR a required peer last seen holding less than
    /// we do (events, or media its retention policy doesn't excuse), green =
    /// every required peer holds everything (or none are required — solo, or
    /// all optional: nothing to be late to).
    pub fn sync_health(&self, now_ms: i64) -> Result<SyncHealth> {
        const STALE_MS: i64 = 48 * 3600 * 1000;
        let all = self.store.meta_scan("peer_last_ok:")?;
        let total = all.len();
        let mut peers = Vec::with_capacity(total);
        for (key, value) in all {
            if self.peer_required(key.trim_start_matches("peer_last_ok:"))? {
                peers.push((key, value));
            }
        }
        if peers.is_empty() {
            return Ok(SyncHealth { color: "green".into(), pending: false, stalest_ms: None, peers: total, required_peers: 0, peers_behind: 0 });
        }
        let stalest = peers
            .iter()
            .filter_map(|(_, v)| v.as_slice().try_into().ok().map(i64::from_le_bytes))
            .min()
            .unwrap_or(0);
        let pending = match self.store.meta_get("last_sync_heads")? {
            Some(bytes) => {
                let then: crate::store::Heads = serde_json::from_slice(&bytes).unwrap_or_default();
                self.store.events_missing_from(&then)?.iter().any(|e| !is_housekeeping(e))
            }
            None => true,
        };
        // A peer counts as behind when its last-seen holdings fall short of
        // ours: events (version vector) or media beyond what its own retention
        // policy excuses. Peers we never recorded holdings for don't count —
        // there is nothing to judge them by.
        let mut peers_behind = 0;
        for (key, _) in &peers {
            let peer = key.trim_start_matches("peer_last_ok:");
            let holdings = self.peer_holdings(peer)?;
            let events_behind = match &holdings.heads {
                Some(h) => self.peer_events_missing(h)? > 0,
                None => false,
            };
            let media_behind = holdings.media.as_ref().is_some_and(|m| !m.complete());
            if events_behind || media_behind {
                peers_behind += 1;
            }
        }
        let color = if now_ms - stalest > STALE_MS {
            "red"
        } else if pending || peers_behind > 0 {
            "yellow"
        } else {
            "green"
        };
        Ok(SyncHealth {
            color: color.into(),
            pending,
            stalest_ms: Some(stalest),
            peers: total,
            required_peers: peers.len(),
            peers_behind,
        })
    }

    // ---- capture ----

    pub fn capture_text(&self, text: &str) -> Result<Event> {
        self.capture_text_at(text, crate::store::now_ms())
    }

    /// Append text captured at a known wall-clock time.  Capture clients which
    /// can be offline (for example push-to-talk) use this so their entries
    /// remain ordered by when they were spoken, not when a relay came back.
    pub fn capture_text_at(&self, text: &str, recorded_at: i64) -> Result<Event> {
        if text.trim().is_empty() {
            anyhow::bail!("empty text");
        }
        self.store.append_local_at(
            &self.device_id,
            EventKind::Capture,
            Payload::Text { text: text.into() },
            false,
            recorded_at,
        )
    }

    pub fn redact(&self, target_event_id: &str) -> Result<Event> {
        let target = self
            .store
            .get_event(target_event_id)?
            .with_context(|| format!("no such event {target_event_id}"))?;
        if target.kind != EventKind::Capture {
            bail!("only captures can be redacted");
        }
        self.store.append_local(
            &self.device_id,
            EventKind::Redact,
            Payload::Redact {
                target: target_event_id.into(),
            },
            false,
        )
    }

    /// The visible timeline: captures in (recorded_at, event_id) order, redacted ones removed.
    pub fn list(&self) -> Result<Vec<Event>> {
        let redacted = self.store.redacted_ids()?;
        Ok(self
            .store
            .events_of_kind("capture")?
            .into_iter()
            .filter(|e| e.kind == EventKind::Capture && !redacted.contains(&e.event_id))
            .collect())
    }

    /// Redacted captures (the trash view).
    pub fn trash(&self) -> Result<Vec<Event>> {
        let redacted = self.store.redacted_ids()?;
        Ok(self
            .store
            .events_of_kind("capture")?
            .into_iter()
            .filter(|e| e.kind == EventKind::Capture && redacted.contains(&e.event_id))
            .collect())
    }

    // ---- device names ----
    // A name is an annotation event whose target is a *device id* instead of
    // an event id (the `dev-` prefix keeps the namespaces apart). It syncs and
    // resolves latest-wins exactly like enrichment annotations, so any device
    // can rename any other and every peer converges on the same names.

    /// Name a device (this one or any other). Editable: latest wins.
    pub fn set_device_name(&self, device_id: &str, name: &str) -> Result<Event> {
        if !device_id.starts_with(DEVICE_ID_PREFIX) {
            bail!("not a device id: {device_id}");
        }
        let name = name.trim();
        if name.is_empty() {
            bail!("device name is empty");
        }
        if name.chars().count() > DEVICE_NAME_MAX {
            bail!("device name too long ({DEVICE_NAME_MAX} chars max)");
        }
        self.annotate(device_id, name)
    }

    /// Friendly name per device id (latest annotation wins).
    pub fn device_names(&self) -> Result<std::collections::HashMap<String, String>> {
        Ok(self
            .annotations()?
            .into_iter()
            .filter(|(target, _)| target.starts_with(DEVICE_ID_PREFIX))
            .collect())
    }

    /// First-run default: name this device `default` unless it has a name
    /// already (from an earlier run or set by a peer).
    pub fn ensure_device_name(&self, default: &str) -> Result<()> {
        if !self.device_names()?.contains_key(self.device_id()) {
            let device_id = self.device_id().to_string();
            self.set_device_name(&device_id, default)?;
        }
        Ok(())
    }

    // A join is a `peer_join` infra event targeting this device's own id,
    // authored by this device — so it syncs and every peer learns of it,
    // the same way a capture or a device name does. Idempotent: called on
    // every launch (the same call sites as `ensure_device_name`), it only
    // ever writes once per device, including the very first device that
    // founds the journal (no special-casing the originator).

    /// Publish this device's join, once. Safe to call on every launch.
    pub fn ensure_peer_join(&self) -> Result<()> {
        let already = self
            .infra_events("peer_join")?
            .iter()
            .any(|e| e.device_id == self.device_id());
        if !already {
            self.append_infra("peer_join", Some(self.device_id()), serde_json::json!({}))?;
        }
        Ok(())
    }

    /// device_id → when it (first) joined, oldest first — the Peers page
    /// history.
    pub fn peer_joins(&self) -> Result<Vec<(String, i64)>> {
        Ok(self
            .infra_events("peer_join")?
            .into_iter()
            .map(|e| (e.device_id, e.recorded_at))
            .collect())
    }

    // ---- version announce ----
    //
    // Every launch, a device republishes the build it's running as a
    // `version_seen` infra event targeting its own device id (same shape as
    // `peer_join`) — but unlike a join, it writes again whenever the
    // version actually *changes*, so "what's everyone running" stays
    // current instead of freezing at first launch. Comparing every known
    // device's latest announcement against this build's own `VERSION` is
    // how an older peer learns a newer one exists — the "a future upgrade
    // notice" case `EventKind::Infra` was built for (LOG.md 2026-09-16).

    /// Publish this device's running build — version, git commit, compile
    /// date — unless it's already exactly what this device last announced.
    /// Safe to call on every launch.
    pub fn ensure_version_seen(&self) -> Result<()> {
        let current = serde_json::json!({
            "version": crate::VERSION,
            "git_sha": crate::GIT_SHA,
            "build_date": crate::BUILD_DATE,
        });
        let already = matches!(
            self.latest_infra_for_target("version_seen", self.device_id())?,
            Some(Event { payload: Payload::Infra { data, .. }, .. }) if data == current
        );
        if !already {
            self.append_infra("version_seen", Some(self.device_id()), current)?;
        }
        Ok(())
    }

    /// Each known device's latest announced build, device_id → [`PeerBuild`]
    /// (version, git commit, compile date, and whether it's behind this
    /// device's own version) — the Peers page's per-row "who's out of
    /// date" (LOG.md 2026-09-21). Includes this device's own entry: it
    /// announces itself the same way every peer does.
    pub fn peer_builds(&self) -> Result<std::collections::HashMap<String, PeerBuild>> {
        let own = parse_semver(crate::VERSION);
        let mut out = std::collections::HashMap::new();
        for e in self.infra_events("version_seen")? {
            let Payload::Infra { data, .. } = &e.payload else { continue };
            let Some(version) = data.get("version").and_then(|v| v.as_str()) else { continue };
            let behind = matches!((parse_semver(version), own), (Some(peer), Some(own)) if peer < own);
            out.insert(
                e.device_id,
                PeerBuild {
                    version: version.to_string(),
                    git_sha: data.get("git_sha").and_then(|v| v.as_str()).map(str::to_string),
                    build_date: data.get("build_date").and_then(|v| v.as_str()).map(str::to_string),
                    behind,
                },
            );
        }
        Ok(out)
    }

    /// Each known device's latest announced version only, device_id →
    /// semver string — `newer_version_available`'s input. [`peer_builds`]
    /// for the full (version, git_sha, build_date, behind) the Peers page
    /// shows.
    pub fn peer_versions(&self) -> Result<std::collections::HashMap<String, String>> {
        Ok(self.peer_builds()?.into_iter().map(|(id, b)| (id, b.version)).collect())
    }

    /// The newest version any known peer has announced, if it's newer than
    /// this build's own `VERSION` — what the Peers page shows as "update
    /// available". `None` once this device is caught up (or ahead, or
    /// alone). Malformed/foreign version strings are ignored rather than
    /// erroring, since `version_seen` is an open `Infra` fact.
    pub fn newer_version_available(&self) -> Result<Option<String>> {
        let base = parse_semver(crate::VERSION);
        Ok(self
            .peer_versions()?
            .into_values()
            .filter(|v| matches!((parse_semver(v), base), (Some(c), Some(b)) if c > b))
            .max_by_key(|v| parse_semver(v)))
    }

    // ---- journal stats ----

    /// Entry count and time span of the visible timeline.
    pub fn timeline(&self) -> Result<TimelineStats> {
        let list = self.list()?; // (recorded_at, event_id) order
        Ok(TimelineStats {
            entries: list.len(),
            first_recorded_at: list.first().map(|e| e.recorded_at),
            last_recorded_at: list.last().map(|e| e.recorded_at),
        })
    }

    /// Disk footprint of the database and blob store: what the journal's content takes, not the empty stores' own overhead. The
    /// blob store's index file starts out at 1 MiB + 8 KiB (pre-allocated) and the database's shared-memory scratch file is just an index,
    /// so a journal with one text entry reads as a few hundred KB of database and no media, not 1 MB of media.
    pub fn storage_usage(&self) -> Result<StorageUsage> {
        const BLOB_INDEX_BASELINE: u64 = (1 << 20) + 8192;
        let mut db_bytes = 0;
        for suffix in ["", "-wal"] {
            let path = self.root.join(format!("db.sqlite{suffix}"));
            if let Ok(meta) = std::fs::metadata(&path) {
                db_bytes += meta.len();
            }
        }
        let mut blobs_bytes = 0;
        let mut index_bytes = 0;
        let mut stack = vec![self.blobs_dir()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for entry in entries.flatten() {
                let Ok(meta) = entry.metadata() else { continue };
                if meta.is_dir() {
                    stack.push(entry.path());
                } else if entry.file_name() == "blobs.db" {
                    index_bytes += meta.len();
                } else {
                    blobs_bytes += meta.len();
                }
            }
        }
        // small blobs live inside the index file, so what it holds beyond its empty size is media too
        blobs_bytes += index_bytes.saturating_sub(BLOB_INDEX_BASELINE);
        Ok(StorageUsage { db_bytes, blobs_bytes })
    }

    // ---- browser passcode (server peers only) ----
}

#[cfg(feature = "server")]
impl Journal {
    /// Set the browser passcode. Stores only the blake3 hash; latest token-set wins.
    pub fn set_passcode(&self, passcode: &str) -> Result<Event> {
        self.store.append_local(
            &self.device_id,
            EventKind::TokenSet,
            Payload::TokenSet {
                hash: blake3::hash(passcode.as_bytes()).to_hex().to_string(),
            },
            false,
        )
    }

    /// Check a passcode against the latest token-set event. The comparison
    /// is constant-time (`blake3::Hash`'s equality), so a wrong guess costs
    /// the same however many leading characters it gets right.
    pub fn check_passcode(&self, passcode: &str) -> Result<bool> {
        let Some(active) = self.active_passcode_hash()? else {
            return Ok(false); // no passcode set: browser access denied
        };
        let Ok(active) = blake3::Hash::from_hex(&active) else {
            return Ok(false);
        };
        Ok(blake3::hash(passcode.as_bytes()) == active)
    }

    /// Latest wins: recorded_at, then device_id, then seq (same-device
    /// same-ms sets) — one indexed query in the store, never a log scan.
    pub fn active_passcode_hash(&self) -> Result<Option<String>> {
        Ok(self.store.latest_token_set()?.and_then(|e| match e.payload {
            Payload::TokenSet { hash } => Some(hash),
            _ => None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const PW: &str = "test password";

    #[test]
    fn init_open_round_trip_preserves_identity() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("j");
        let j = Journal::init(&root, PW).unwrap();
        let (dev, secret) = (j.device_id().to_string(), j.secret());
        drop(j);
        let j = Journal::open(&root, PW).unwrap();
        assert_eq!(j.device_id(), dev);
        assert_eq!(j.secret(), secret);
        assert!(root.join("blobs").is_dir());
        assert!(root.join("keys.json").is_file());
    }

    #[test]
    fn checking_password_does_not_rotate_or_reopen_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::init(dir.path(), PW).unwrap();
        assert!(journal.check_master_password("wrong").is_err());
        journal.check_master_password(PW).unwrap();
        journal.capture_text("still open").unwrap();
        assert_eq!(journal.list().unwrap().len(), 1);
    }

    #[test]
    fn wrong_password_fails_to_open() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("j");
        Journal::init(&root, PW).unwrap();
        let err = Journal::open(&root, "not it").err().expect("must fail");
        assert!(format!("{err:#}").contains("wrong master password"));
    }

    #[test]
    fn journal_without_keys_json_gets_a_pointed_error() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("j");
        std::fs::create_dir_all(&root).unwrap();
        // db.sqlite present, no keys.json.
        std::fs::write(root.join("db.sqlite"), b"not a database").unwrap();
        let err = Journal::open(&root, PW).err().expect("must fail");
        assert!(format!("{err:#}").contains("keys.json"));
    }

    #[test]
    fn init_refuses_existing_journal() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("j");
        Journal::init(&root, PW).unwrap();
        assert!(Journal::init(&root, PW).is_err());
    }

    #[test]
    fn init_with_secret_joins_existing_journal() {
        let dir = tempdir().unwrap();
        let a = Journal::init(&dir.path().join("a"), PW).unwrap();
        let b = Journal::init_with_secret(&dir.path().join("b"), a.secret(), PW).unwrap();
        assert_eq!(a.secret(), b.secret());
        assert_ne!(a.device_id(), b.device_id());
        // Same secret + same password ⇒ identical wrapping keys: a key wrapped
        // on one device unwraps on the other (the sync story for media).
        let sealed = crate::crypto::seal(b"pixels").unwrap();
        let envelope = a.wrap_blob_keys(&sealed).unwrap();
        // The key is wrapped under a content root, and roots reach a joiner with the log: until then it cannot open it.
        assert!(b.unwrap_blob_keys(&envelope).is_err(), "no roots before the first sync");
        for ev in a.store.all_events().unwrap() {
            b.store.insert_remote(&ev).unwrap();
        }
        let (ck, nb) = b.unwrap_blob_keys(&envelope).unwrap();
        assert_eq!(ck, sealed.ck);
        assert_eq!(nb, sealed.nonce_base);
        // A device joined with the wrong password cannot unwrap.
        let c = Journal::init_with_secret(&dir.path().join("c"), a.secret(), "typo").unwrap();
        for ev in a.store.all_events().unwrap() {
            c.store.insert_remote(&ev).unwrap();
        }
        assert!(c.unwrap_blob_keys(&envelope).is_err());
    }

    #[test]
    fn list_hides_redacted_trash_shows_them() {
        let dir = tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), PW).unwrap();
        let keep = j.capture_text("keep").unwrap();
        let toss = j.capture_text("toss").unwrap();
        j.redact(&toss.event_id).unwrap();
        let listed: Vec<_> = j.list().unwrap().iter().map(|e| e.event_id.clone()).collect();
        assert_eq!(listed, vec![keep.event_id]);
        let trashed: Vec<_> = j.trash().unwrap().iter().map(|e| e.event_id.clone()).collect();
        assert_eq!(trashed, vec![toss.event_id]);
    }

    #[test]
    fn redact_requires_existing_capture() {
        let dir = tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), PW).unwrap();
        assert!(j.redact("nope").is_err());
        let r = j.capture_text("x").unwrap();
        let redaction = j.redact(&r.event_id).unwrap();
        // a redaction itself can't be redacted
        assert!(j.redact(&redaction.event_id).is_err());
    }

    #[test]
    fn device_names_default_then_edit_latest_wins() {
        let dir = tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), PW).unwrap();
        assert!(j.device_names().unwrap().is_empty());

        // First-run default sticks; a second ensure never overwrites.
        j.ensure_device_name("desktop (macOS)").unwrap();
        j.ensure_device_name("web").unwrap();
        let me = j.device_id().to_string();
        assert_eq!(j.device_names().unwrap().get(&me).map(String::as_str), Some("desktop (macOS)"));

        // An explicit rename wins (latest annotation).
        j.set_device_name(&me, "study mac").unwrap();
        assert_eq!(j.device_names().unwrap().get(&me).map(String::as_str), Some("study mac"));

        // Any device can (re)name any other device.
        j.set_device_name("dev-feedbeef", "old phone").unwrap();
        assert_eq!(
            j.device_names().unwrap().get("dev-feedbeef").map(String::as_str),
            Some("old phone")
        );

        // Guard rails: device ids only, no empty or silly-long names.
        assert!(j.set_device_name("not-a-device", "x").is_err());
        assert!(j.set_device_name(&me, "   ").is_err());
        assert!(j.set_device_name(&me, &"x".repeat(65)).is_err());

        // Naming never leaks into the entry timeline.
        assert_eq!(j.list().unwrap().len(), 0);
    }

    #[test]
    fn timeline_and_storage_stats() {
        let dir = tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), PW).unwrap();
        let t = j.timeline().unwrap();
        assert_eq!(t.entries, 0);
        assert_eq!(t.first_recorded_at, None);

        let first = j.capture_text("first").unwrap();
        let last = j.capture_text("last").unwrap();
        let toss = j.capture_text("toss").unwrap();
        j.redact(&toss.event_id).unwrap();

        let t = j.timeline().unwrap();
        assert_eq!(t.entries, 2);
        assert_eq!(t.first_recorded_at, Some(first.recorded_at));
        assert_eq!(t.last_recorded_at, Some(last.recorded_at));

        let s = j.storage_usage().unwrap();
        assert!(s.db_bytes > 0, "SQLite file must count: {s:?}");
        assert_eq!(s.blobs_bytes, 0, "no media captured yet: {s:?}");
    }

    #[cfg(feature = "server")]
    #[test]
    fn passcode_latest_token_set_wins() {
        let dir = tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), PW).unwrap();
        assert!(!j.check_passcode("anything").unwrap()); // none set yet
        j.set_passcode("first").unwrap();
        assert!(j.check_passcode("first").unwrap());
        j.set_passcode("second").unwrap();
        assert!(!j.check_passcode("first").unwrap());
        assert!(j.check_passcode("second").unwrap());
    }

    #[test]
    fn version_seen_carries_git_sha_and_build_date_and_is_never_behind_itself() {
        let dir = tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), PW).unwrap();
        j.ensure_version_seen().unwrap();

        let builds = j.peer_builds().unwrap();
        let mine = builds.get(j.device_id()).expect("own device announced");
        assert_eq!(mine.version, crate::VERSION);
        assert_eq!(mine.git_sha.as_deref(), Some(crate::GIT_SHA));
        assert_eq!(mine.build_date.as_deref(), Some(crate::BUILD_DATE));
        // Compared to itself, a device is never "behind" — same rule
        // `newer_version_available` uses (strictly newer, not just different).
        assert!(!mine.behind);
    }

    #[test]
    fn peer_builds_treats_a_version_only_announcement_as_an_older_peer_not_a_broken_one() {
        let dir = tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), PW).unwrap();
        // A single journal can only author events as itself (append_local
        // always stamps the local device id), so this simulates the
        // pre-2026-09-21 shape as this device's own earlier announcement
        // — checked before `ensure_version_seen` would supersede it. A
        // *peer's* old-shape announcement round-trips the same way once
        // synced in (see the convergence test's `version_only` assertion).
        j.append_infra("version_seen", Some(j.device_id()), serde_json::json!({ "version": "0.0.1" }))
            .unwrap();

        let builds = j.peer_builds().unwrap();
        let mine = builds.get(j.device_id()).expect("own device announced");
        assert_eq!(mine.version, "0.0.1");
        assert_eq!(mine.git_sha, None, "no git_sha in an old-shape announcement");
        assert_eq!(mine.build_date, None, "no build_date in an old-shape announcement");
        assert!(mine.behind, "0.0.1 is older than this build's own VERSION");
    }
}


/// Events a node writes on its own account (see `mesh.rs`, `release.rs`, `accounting.rs`): they travel with the log but never make a
/// peer "behind" or the traffic light "pending".
pub fn is_housekeeping(e: &crate::event::Event) -> bool {
    matches!(
        &e.payload,
        Payload::Infra { infra_kind, .. }
            if ["peer_endpoint", "media_report", "blobs_released", "blobs_reclaimed", "peer_accept", "peer_remove"].contains(&infra_kind.as_str())
    )
}
