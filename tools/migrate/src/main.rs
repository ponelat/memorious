//! `memorious-migrate`: one-shot migrations for an owner's own journals.
//!
//! These live outside the shipping engine on purpose: the engine only ever opens current-format journals, and every migration here reads
//! an old format *raw* (SQL rows, JSON), so it keeps working after the engine drops support for that format. The list of migrations, what
//! each is for and which journals it has been applied to is `docs/PROD-MIGRATIONS.md` in the super repo; keep the two in step.
//!
//! ```text
//! memorious-migrate list
//! memorious-migrate check <journal-dir> [--password P]     read-only: which migrations apply here
//! memorious-migrate run <id> <journal-dir> [--password P]  backs the journal up beside itself first
//! ```
//! The password comes from `--password` or `MEMORIOUS_PASSWORD`.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use iroh_blobs::api::Store as BlobStore;
use iroh_blobs::store::fs::FsStore;
use memorious_core::journal::SECRET_LEN;
use memorious_core::{Event, Journal, MediaKind, Payload};
use rusqlite::{Connection, OpenFlags};

/// Every migration, in the order they should be applied.
const MIGRATIONS: &[(&str, &str)] = &[(
    "001-encrypt-plaintext-journal",
    "Rebuild a pre-encryption (plaintext SQLite, plaintext blobs, no keys.json) journal as an encrypted one. Same journal secret, device id, endpoint key and event ids/seqs/timestamps; every photo/audio/video is re-encrypted under a fresh content key (new blob hashes, payloads rewritten). Old directory kept as <dir>.pre-001. Other devices must re-pair.",
)];

#[tokio::main]
async fn main() -> Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let password = take_flag(&mut args, "--password").or_else(|| std::env::var("MEMORIOUS_PASSWORD").ok());
    match args.iter().map(String::as_str).collect::<Vec<_>>().as_slice() {
        ["list"] => {
            for (id, what) in MIGRATIONS {
                println!("{id}\n    {what}\n");
            }
        }
        ["check", dir] => print!("{}", check(Path::new(dir), password.as_deref())?),
        ["run", "001-encrypt-plaintext-journal", dir] => {
            let password = password.context("a master password is required (--password or MEMORIOUS_PASSWORD): it becomes the journal's password")?;
            let r = encrypt_plaintext_journal(Path::new(dir), &password).await?;
            println!("encrypted: {} events, {} media blobs ({} bytes) re-encrypted", r.events, r.media, r.media_bytes);
            println!("old journal kept at {}", r.backup_dir.display());
            println!("other devices must re-pair (delete their data, then join)");
        }
        ["run", id, _] => bail!("unknown migration {id:?}; try `list`"),
        _ => bail!("usage: memorious-migrate list | check <dir> [--password P] | run <id> <dir> [--password P]"),
    }
    Ok(())
}

fn take_flag(args: &mut Vec<String>, name: &str) -> Option<String> {
    let i = args.iter().position(|a| a == name)?;
    args.remove(i);
    (i < args.len()).then(|| args.remove(i))
}

/// Read-only report of which migrations apply to this journal.
fn check(root: &Path, password: Option<&str>) -> Result<String> {
    if !root.join("db.sqlite").exists() {
        bail!("no journal at {}", root.display());
    }
    let mut out = String::new();
    if root.join("keys.json").exists() {
        out.push_str("001-encrypt-plaintext-journal: not needed (journal is encrypted)\n");
        if let Some(pw) = password {
            let j = Journal::open(root, pw)?;
            let odd = j
                .store
                .all_events()?
                .iter()
                .filter(|e| matches!(&e.payload, Payload::Unknown { type_tag, .. } if matches!(type_tag.as_str(), "photo" | "audio" | "video")))
                .count();
            out.push_str(&format!("media events this engine cannot read (missing encryption details): {odd}\n"));
        } else {
            out.push_str("(pass --password to also count unreadable media events)\n");
        }
    } else {
        let db = open_plain(root)?;
        let events: i64 = db.query_row("SELECT count(*) FROM events", [], |r| r.get(0))?;
        let media: i64 = db.query_row("SELECT count(*) FROM events WHERE json_extract(payload,'$.type') IN ('photo','audio','video')", [], |r| r.get(0))?;
        out.push_str(&format!("001-encrypt-plaintext-journal: NEEDED — plaintext journal, {events} events, {media} media\n"));
    }
    Ok(out)
}

fn open_plain(root: &Path) -> Result<Connection> {
    Connection::open_with_flags(root.join("db.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY).context("open plaintext db.sqlite")
}

#[derive(Debug, Default)]
pub struct Report {
    pub events: usize,
    pub media: usize,
    pub media_bytes: u64,
    pub backup_dir: PathBuf,
}

fn sibling(root: &Path, suffix: &str) -> Result<PathBuf> {
    let name = root.file_name().context("journal path has no directory name")?.to_string_lossy();
    Ok(root.with_file_name(format!("{name}{suffix}")))
}

/// Migration 001. Reads the old journal raw, writes a new encrypted one beside it, then swaps the directories.
pub async fn encrypt_plaintext_journal(root: &Path, password: &str) -> Result<Report> {
    if root.join("keys.json").exists() {
        bail!("journal at {} is already encrypted", root.display());
    }
    if !root.join("db.sqlite").exists() {
        bail!("no journal at {}", root.display());
    }
    let staging = sibling(root, ".encrypting-001")?;
    let backup = sibling(root, ".pre-001")?;
    if staging.exists() || backup.exists() {
        bail!("leftover {} or {} from an earlier attempt — remove it first", staging.display(), backup.display());
    }

    let old = open_plain(root)?;
    let meta: Vec<(String, Vec<u8>)> = old
        .prepare("SELECT key, value FROM meta")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let secret: [u8; SECRET_LEN] = meta
        .iter()
        .find(|(k, _)| k == "journal_secret")
        .map(|(_, v)| v.as_slice())
        .context("journal has no journal_secret")?
        .try_into()
        .map_err(|_| anyhow::anyhow!("malformed journal secret"))?;
    let old_fs = FsStore::load(root.join("blobs")).await?;
    let old_blobs: BlobStore = old_fs.clone().into();

    let mut report = Report::default();
    {
        let new_journal = Journal::init_with_secret(&staging, secret, password)?;
        // Identity travels wholesale: device id, endpoint secret, peer tickets, import markers…
        for (key, value) in &meta {
            new_journal.store.meta_set(key, value)?;
        }
        let new_fs = FsStore::load(staging.join("blobs")).await?;
        let new_blobs: BlobStore = new_fs.clone().into();

        let mut stmt = old.prepare("SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich FROM events ORDER BY device_id, seq")?;
        let rows: Vec<(String, String, i64, i64, String, String, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (event_id, device_id, seq, recorded_at, kind, payload, will_enrich) in rows {
            let mut payload: serde_json::Value = serde_json::from_str(&payload).with_context(|| format!("event {event_id}: payload is not JSON"))?;
            let media_kind = match payload.get("type").and_then(|t| t.as_str()) {
                Some("photo") => Some(MediaKind::Photo),
                Some("audio") => Some(MediaKind::Audio),
                Some("video") => Some(MediaKind::Video),
                _ => None,
            };
            if let Some(mk) = media_kind {
                if payload.get("crypto").map_or(true, |c| c.is_null()) {
                    let hash = payload["hash"].as_str().with_context(|| format!("event {event_id}: media without a hash"))?.to_string();
                    let size = payload["size"].as_u64().unwrap_or(0);
                    let plaintext = old_blobs
                        .get_bytes(hash.parse::<iroh_blobs::Hash>().context("bad hash in log")?)
                        .await
                        .with_context(|| format!("event {event_id}: read blob {hash} — is it present here?"))?;
                    report.media += 1;
                    report.media_bytes += plaintext.len() as u64;
                    let mut sealed = memorious_core::crypto::seal(&plaintext)?;
                    let envelope = new_journal.wrap_blob_keys(&sealed)?;
                    let tag = new_blobs.add_bytes(std::mem::take(&mut sealed.ciphertext)).await?;
                    let audio_kind = payload.get("audio_kind").and_then(|a| serde_json::from_value(a.clone()).ok()).unwrap_or(memorious_core::AudioKind::Voice);
                    let new = Payload::media_audio_kind(mk, tag.hash.to_hex().to_string(), size, envelope, audio_kind);
                    payload = serde_json::to_value(&new)?;
                }
            }
            let ev: Event = serde_json::from_value(serde_json::json!({
                "event_id": event_id, "device_id": device_id, "seq": seq, "recorded_at": recorded_at,
                "kind": kind, "payload": payload, "will_enrich": will_enrich != 0,
            }))
            .with_context(|| format!("event {event_id}: does not decode"))?;
            new_journal.store.insert_remote(&ev)?;
            report.events += 1;
        }
        new_blobs.shutdown().await?;
    }
    old_blobs.shutdown().await?;
    drop(old);

    std::fs::rename(root, &backup).context("move old journal aside")?;
    std::fs::rename(&staging, root).context("move encrypted journal into place")?;
    report.backup_dir = backup;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// A pre-encryption journal built with raw SQL, the way old builds left it: plaintext rows, plaintext blobs, no `crypto`.
    async fn legacy_journal(root: &Path, media: &[u8]) -> (String, String) {
        std::fs::create_dir_all(root.join("blobs")).unwrap();
        let fs = FsStore::load(root.join("blobs")).await.unwrap();
        let blobs: BlobStore = fs.clone().into();
        let hash = blobs.add_bytes(media.to_vec()).await.unwrap().hash.to_hex().to_string();
        blobs.shutdown().await.unwrap();
        let db = Connection::open(root.join("db.sqlite")).unwrap();
        db.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value BLOB NOT NULL);
             CREATE TABLE events (event_id TEXT PRIMARY KEY, device_id TEXT NOT NULL, seq INTEGER NOT NULL, recorded_at INTEGER NOT NULL,
               kind TEXT NOT NULL, payload TEXT NOT NULL, will_enrich INTEGER NOT NULL DEFAULT 0, local_received_at INTEGER NOT NULL DEFAULT 0,
               UNIQUE(device_id, seq));",
        )
        .unwrap();
        db.execute("INSERT INTO meta VALUES ('device_id', ?1)", [b"dev-legacy".to_vec()]).unwrap();
        db.execute("INSERT INTO meta VALUES ('journal_secret', ?1)", [vec![42u8; 32]]).unwrap();
        db.execute("INSERT INTO meta VALUES ('endpoint_secret', ?1)", [vec![7u8; 32]]).unwrap();
        let ins = |id: &str, seq: i64, kind: &str, payload: String| {
            db.execute("INSERT INTO events (event_id, device_id, seq, recorded_at, kind, payload) VALUES (?1,'dev-legacy',?2,?3,?4,?5)", rusqlite::params![id, seq, 1_700_000_000_000i64 + seq, kind, payload]).unwrap();
        };
        ins("ev-text", 1, "capture", r#"{"type":"text","text":"kept as-is"}"#.into());
        ins("ev-photo", 2, "capture", format!(r#"{{"type":"photo","hash":"{hash}","size":{}}}"#, media.len()));
        ins("ev-note", 3, "annotation", r#"{"type":"annotation","target":"ev-photo","text":"a kayak"}"#.into());
        (hash, "ev-photo".into())
    }

    #[tokio::test]
    async fn encrypts_a_plaintext_journal_and_keeps_its_events() {
        let dir = tempdir().unwrap();
        let root = dir.path().join("journal");
        let media = b"jpeg bytes, honest".to_vec();
        let (old_hash, photo_id) = legacy_journal(&root, &media).await;

        assert!(check(&root, None).unwrap().contains("NEEDED"));
        let report = encrypt_plaintext_journal(&root, "swordfish").await.unwrap();
        assert_eq!((report.events, report.media), (3, 1));
        assert!(report.backup_dir.join("db.sqlite").exists());

        let j = Journal::open(&root, "swordfish").unwrap();
        assert_eq!(j.device_id(), "dev-legacy");
        assert_eq!(j.secret(), [42u8; 32]);
        let photo = j.store.get_event(&photo_id).unwrap().unwrap();
        let new_hash = match &photo.payload {
            Payload::Photo { hash, size, crypto } => {
                assert_eq!(*size, media.len() as u64);
                assert!(!crypto.ck.is_empty() && !crypto.nonce.is_empty());
                hash.clone()
            }
            other => panic!("expected photo, got {other:?}"),
        };
        assert_ne!(new_hash, old_hash, "identity is now the ciphertext hash");
        assert_eq!(j.store.search("kayak").unwrap().len(), 1);

        let node = memorious_core::Node::spawn(j).await.unwrap();
        assert_eq!(node.blob_bytes(&new_hash).await.unwrap(), media);
        node.shutdown().await;

        assert!(check(&root, Some("swordfish")).unwrap().contains("not needed"));
        assert!(encrypt_plaintext_journal(&root, "swordfish").await.is_err(), "twice is refused");
    }
}
