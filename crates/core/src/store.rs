//! SQLite event log: canonical, append-only. FTS5 index is derived and rebuildable.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use crate::event::{Event, EventKind, Payload};

/// Per-device heads: highest contiguous seq we hold for each device. The version vector.
pub type Heads = BTreeMap<String, u64>;

pub struct Store {
    conn: Mutex<Connection>,
    /// Months that just got new ink (local or from a peer) — what `subscribe_ink` listens to. Not persisted.
    ink_tx: tokio::sync::broadcast::Sender<String>,
}

/// Infra kinds [`crate::journal::is_housekeeping`] ignores when a peer counts as behind.
/// The two lists are the same fact; `log_rss` checks they still agree.
const HOUSEKEEPING_SQL: &str = "NOT (kind = 'infra' AND json_extract(payload, '$.infra_kind') IN \
     ('peer_endpoint','media_report','blobs_released','blobs_reclaimed','peer_accept','peer_remove'))";

/// `WHERE` body (OR of per-device tails) for events a peer at `peer_heads` does not hold, and its binds.
fn missing_filter(peer_heads: &Heads) -> (String, Vec<rusqlite::types::Value>) {
    let mut conds: Vec<String> = Vec::new();
    let mut params: Vec<rusqlite::types::Value> = Vec::new();
    for (device, head) in peer_heads {
        conds.push("(device_id = ? AND seq > ?)".to_string());
        params.push(rusqlite::types::Value::Text(device.clone()));
        params.push(rusqlite::types::Value::Integer(*head as i64));
    }
    if peer_heads.is_empty() {
        conds.push("1".to_string());
    } else {
        let marks = vec!["?"; peer_heads.len()].join(",");
        conds.push(format!("device_id NOT IN ({marks})"));
        params.extend(peer_heads.keys().cloned().map(rusqlite::types::Value::Text));
    }
    (conds.join(" OR "), params)
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (
  key TEXT PRIMARY KEY,
  value BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS events (
  event_id    TEXT PRIMARY KEY,
  device_id   TEXT NOT NULL,
  seq         INTEGER NOT NULL,
  recorded_at INTEGER NOT NULL,
  kind        TEXT NOT NULL,
  payload     TEXT NOT NULL,
  will_enrich INTEGER NOT NULL DEFAULT 0,
  -- Envelope properties this build doesn't know (JSON object), kept verbatim so they sync on unchanged (open world).
  extra       TEXT,
  -- When THIS peer first saw the event. Local only, never syncs; the
  -- enrichment grace period counts from here, not from recorded_at.
  local_received_at INTEGER NOT NULL DEFAULT 0,
  UNIQUE(device_id, seq)
);
CREATE INDEX IF NOT EXISTS idx_events_recorded ON events(recorded_at, event_id);
CREATE INDEX IF NOT EXISTS idx_events_kind ON events(kind, recorded_at, device_id, seq);
CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(text, event_id UNINDEXED);
-- Derived semantic index (see search.rs): one unit vector per FTS row per
-- model, f32 little-endian. Local, rebuildable, never syncs.
CREATE TABLE IF NOT EXISTS embeddings (
  event_id TEXT NOT NULL,
  model    TEXT NOT NULL,
  vec      BLOB NOT NULL,
  PRIMARY KEY (event_id, model)
);
-- Distinct words in the FTS index (term, doc = rows containing it), and one
-- unit vector per word per model for related-terms. Derived like embeddings.
CREATE VIRTUAL TABLE IF NOT EXISTS events_vocab USING fts5vocab(events_fts, 'row');
CREATE TABLE IF NOT EXISTS word_embeddings (
  word  TEXT NOT NULL,
  model TEXT NOT NULL,
  vec   BLOB NOT NULL,
  PRIMARY KEY (word, model)
);
";

impl Store {
    /// Open (or create) an encrypted store. `db_key_hex` is the raw SQLCipher
    /// key (already password-stretched — see crypto::KeySet::db_key_hex).
    pub fn open(path: &Path, db_key_hex: &str) -> Result<Self> {
        Self::open_with(path, Some(db_key_hex))
    }

    fn open_with(path: &Path, db_key_hex: Option<&str>) -> Result<Self> {
        let conn = Connection::open(path).context("open sqlite")?;
        if let Some(hex) = db_key_hex {
            // Raw-key form: skips SQLCipher's own KDF (we already did Argon2id).
            conn.pragma_update(None, "key", format!("x'{hex}'"))
                .context("apply database key")?;
        }
        // Any read forces SQLCipher to actually check the key.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get::<_, i64>(0))
            .context("unlock database — wrong master password?")?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.execute_batch(SCHEMA).context("create schema")?;
        // Boring migration for pre-M5 databases; errors mean the column exists.
        let _ = conn.execute(
            "ALTER TABLE events ADD COLUMN local_received_at INTEGER NOT NULL DEFAULT 0",
            [],
        );
        // Open-world envelope extras (2026-11-24); errors mean the column exists.
        let _ = conn.execute("ALTER TABLE events ADD COLUMN extra TEXT", []);
        Ok(Self {
            conn: Mutex::new(conn),
            ink_tx: tokio::sync::broadcast::channel(256).0,
        })
    }

    /// Re-encrypt the already-open database under a new raw key (master
    /// password rotation). SQLCipher does this live, in place — no
    /// dump/reload. `db_key_hex` is the same raw-key form `open` uses.
    pub fn rekey(&self, db_key_hex: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.pragma_update(None, "rekey", format!("x'{db_key_hex}'"))
            .context("rekey database")?;
        // Rekey rewrites every page through the WAL; until a checkpoint the main file still carries the OLD key, so a process that
        // is killed afterwards (iOS does this to a backgrounded app) leaves a file the new password does not open. Fold it in now.
        for _ in 0..50 {
            let busy: i64 = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| r.get(0)).context("checkpoint after rekey")?;
            if busy == 0 {
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        anyhow::bail!("the database could not be fully re-keyed (it is busy); try again")
    }

    // ---- meta ----

    pub fn meta_get(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let conn = self.conn.lock().unwrap();
        let v = conn
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(v)
    }

    /// All meta entries whose key starts with `prefix`.
    pub fn meta_scan(&self, prefix: &str) -> Result<Vec<(String, Vec<u8>)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT key, value FROM meta WHERE key LIKE ?1 || '%'")?;
        let rows = stmt.query_map([prefix], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    pub fn meta_set(&self, key: &str, value: &[u8]) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO meta(key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn meta_delete(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM meta WHERE key = ?1", [key])?;
        Ok(())
    }

    // ---- event log ----

    /// Append an event authored by the local device. Assigns the next seq for `device_id`.
    pub fn append_local(
        &self,
        device_id: &str,
        kind: EventKind,
        payload: Payload,
        will_enrich: bool,
    ) -> Result<Event> {
        self.append_local_at(device_id, kind, payload, will_enrich, now_ms())
    }

    /// append_local with an explicit `recorded_at` — for the import tool, which
    /// must preserve original capture times.
    pub fn append_local_at(
        &self,
        device_id: &str,
        kind: EventKind,
        payload: Payload,
        will_enrich: bool,
        recorded_at: i64,
    ) -> Result<Event> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let head: u64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) FROM events WHERE device_id = ?1",
                [device_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let event = Event::new(uuid::Uuid::now_v7().to_string(), device_id.to_string(), head + 1, recorded_at, kind, payload, will_enrich);
        insert_event(&tx, &event)?;
        tx.commit()?;
        self.announce(&event);
        Ok(event)
    }

    /// Insert an event received from a peer. Idempotent: an event we already hold is a no-op
    /// (returns false). A seq gap is a protocol violation and errors out.
    pub fn insert_remote(&self, event: &Event) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let head: u64 = tx
            .query_row("SELECT COALESCE(MAX(seq), 0) FROM events WHERE device_id = ?1", [&event.device_id], |r| r.get(0))
            .unwrap_or(0);
        if event.seq <= head {
            return Ok(false);
        }
        if event.seq != head + 1 {
            bail!("seq gap for device {}: have head {}, got {}", event.device_id, head, event.seq);
        }
        insert_event(&tx, event)?;
        tx.commit()?;
        self.announce(event);
        Ok(true)
    }

    /// Highest seq per device.
    pub fn heads(&self) -> Result<Heads> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT device_id, MAX(seq) FROM events GROUP BY device_id")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))?;
        let mut heads = Heads::new();
        for row in rows {
            let (d, s) = row?;
            heads.insert(d, s);
        }
        Ok(heads)
    }

    /// Events the peer (with the given heads) is missing, ordered per device by seq.
    ///
    /// Prefer [`Self::events_missing_page`] or [`Self::count_substantive_missing`] on a
    /// large log: this materialises every missing event, and a canvas log is most of
    /// the database.
    pub fn events_missing_from(&self, peer_heads: &Heads) -> Result<Vec<Event>> {
        let mut out = Vec::new();
        let mut after: Option<(String, u64)> = None;
        loop {
            let batch = self.events_missing_page(peer_heads, after.as_ref().map(|(d, s)| (d.as_str(), *s)), 256)?;
            if batch.is_empty() {
                break;
            }
            after = Some((batch.last().unwrap().device_id.clone(), batch.last().unwrap().seq));
            out.extend(batch);
        }
        Ok(out)
    }

    /// One page of [`Self::events_missing_from`], in the same `(device_id, seq)` order,
    /// strictly after `after` when it is set. `limit` is clamped to 10_000. The caller
    /// drops the page before asking for the next, so a sync never holds the whole log.
    pub fn events_missing_page(&self, peer_heads: &Heads, after: Option<(&str, u64)>, limit: u32) -> Result<Vec<Event>> {
        let limit = limit.clamp(1, 10_000);
        let (filter, mut params) = missing_filter(peer_heads);
        let cursor = if let Some((device, seq)) = after {
            params.push(rusqlite::types::Value::Text(device.to_string()));
            params.push(rusqlite::types::Value::Text(device.to_string()));
            params.push(rusqlite::types::Value::Integer(seq as i64));
            "AND (device_id > ? OR (device_id = ? AND seq > ?))"
        } else {
            ""
        };
        let sql = format!(
            "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events WHERE ({filter}) {cursor} ORDER BY device_id, seq LIMIT {limit}"
        );
        self.collect_events(&sql, &params)
    }

    /// How many events past `peer_heads` are real journal content. Housekeeping infra
    /// (where a device can be reached, what media it lacks, releases, accepts) is left
    /// out — the same set as [`crate::journal::is_housekeeping`].
    pub fn count_substantive_missing(&self, peer_heads: &Heads) -> Result<u64> {
        let (filter, params) = missing_filter(peer_heads);
        let sql = format!("SELECT COUNT(*) FROM events WHERE ({filter}) AND {HOUSEKEEPING_SQL}");
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row(&sql, rusqlite::params_from_iter(params.iter()), |r| r.get(0))?;
        Ok(n as u64)
    }

    fn collect_events(&self, sql: &str, params: &[rusqlite::types::Value]) -> Result<Vec<Event>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter()), row_to_event)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// All events, ordered by (recorded_at, event_id) — a deterministic timeline.
    ///
    /// Decodes every payload, ink included. Callers that run on the always-on peer
    /// (open, health, export, sync) must not use this; page with
    /// [`Self::events_in_order_page`] or ask SQL for the rows they actually need.
    pub fn all_events(&self) -> Result<Vec<Event>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events ORDER BY recorded_at, event_id",
        )?;
        let rows = stmt.query_map([], row_to_event)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Up to `limit` events in `(recorded_at, event_id)` order, strictly after `after`.
    /// The lock is not held after this returns, so a caller can write the page out
    /// before asking for the next one.
    pub fn events_in_order_page(&self, after: Option<(i64, &str)>, limit: u32) -> Result<Vec<Event>> {
        let limit = limit.clamp(1, 10_000);
        let (cursor, params) = if let Some((at, id)) = after {
            (
                "WHERE recorded_at > ? OR (recorded_at = ? AND event_id > ?)",
                vec![
                    rusqlite::types::Value::Integer(at),
                    rusqlite::types::Value::Integer(at),
                    rusqlite::types::Value::Text(id.to_string()),
                ],
            )
        } else {
            ("", Vec::new())
        };
        let sql = format!(
            "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events {cursor} ORDER BY recorded_at, event_id LIMIT {limit}"
        );
        self.collect_events(&sql, &params)
    }

    /// Annotation events whose target is `target`, newest first.
    pub fn annotation_events(&self, target: &str) -> Result<Vec<Event>> {
        self.collect_events(
            "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events WHERE kind = 'annotation' AND json_extract(payload, '$.target') = ?1
             ORDER BY recorded_at DESC, event_id DESC",
            &[rusqlite::types::Value::Text(target.to_string())],
        )
    }

    /// Device that wrote the earliest event, if the log is not empty.
    pub fn earliest_device_id(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let id = conn
            .query_row("SELECT device_id FROM events ORDER BY recorded_at, event_id LIMIT 1", [], |r| r.get(0))
            .optional()?;
        Ok(id)
    }

    /// Events authored by anyone but `device`.
    pub fn count_events_except_device(&self, device: &str) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM events WHERE device_id != ?1", [device], |r| r.get(0))?;
        Ok(n as u64)
    }

    /// The earliest media capture from another device that carries a wrapped content key.
    pub fn first_foreign_media(&self, not_device: &str) -> Result<Option<Event>> {
        let rows = self.collect_events(
            "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events WHERE kind = 'capture' AND device_id != ?1 AND json_extract(payload, '$.crypto') IS NOT NULL
             ORDER BY recorded_at, event_id LIMIT 1",
            &[rusqlite::types::Value::Text(not_device.to_string())],
        )?;
        Ok(rows.into_iter().next())
    }

    /// Visible captures: how many, and the oldest / newest `recorded_at` (`None` when there are none).
    pub fn capture_timeline(&self) -> Result<(u64, Option<i64>, Option<i64>)> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT COUNT(*), MIN(recorded_at), MAX(recorded_at) FROM events
             WHERE kind = 'capture'
               AND event_id NOT IN (SELECT json_extract(payload, '$.target') FROM events WHERE kind = 'redact')",
            [],
            |r| Ok((r.get::<_, i64>(0)? as u64, r.get(1)?, r.get(2)?)),
        )
        .map_err(Into::into)
    }

    /// Redacted captures. The trash page lists them; the status light only needs the count.
    pub fn redacted_capture_count(&self) -> Result<u64> {
        let conn = self.conn.lock().unwrap();
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM events WHERE kind = 'capture'
               AND event_id IN (SELECT json_extract(payload, '$.target') FROM events WHERE kind = 'redact')",
            [],
            |r| r.get(0),
        )?;
        Ok(n as u64)
    }

    /// Highest seq, per device, of a capture that references a blob.
    pub fn media_capture_heads(&self) -> Result<Heads> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT device_id, MAX(seq) FROM events
             WHERE kind = 'capture' AND json_extract(payload, '$.hash') IS NOT NULL
             GROUP BY device_id",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u64>(1)?)))?;
        let mut heads = Heads::new();
        for row in rows {
            let (d, s) = row?;
            heads.insert(d, s);
        }
        Ok(heads)
    }

    /// Tell subscribers which month a freshly stored ink op belongs to (no-op for every other event).
    fn announce(&self, ev: &Event) {
        let month = match &ev.payload {
            Payload::Ink { period, .. } => Some(period),
            // legacy home of canvas ops, until migrated
            Payload::Infra { infra_kind, target: Some(month), .. } if infra_kind == "ink" => Some(month),
            _ => None,
        };
        if let Some(month) = month {
            let _ = self.ink_tx.send(month.clone()); // nobody listening is fine
        }
    }

    /// Rewrite legacy `infra`/`ink` events as `ink` events, in place: same event_id, device_id, seq and recorded_at, only the
    /// stored kind + payload representation change (`{type:infra, infra_kind:ink, target, data}` -> `{type:ink, month, op, ...}`).
    /// Idempotent; returns how many were rewritten.
    pub fn migrate_ink(&self) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT event_id, payload FROM events WHERE kind = 'infra' AND json_extract(payload, '$.infra_kind') = 'ink'")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<std::result::Result<_, _>>()?
        };
        let mut n = 0;
        for (id, payload) in rows {
            let v: serde_json::Value = serde_json::from_str(&payload)?;
            let (Some(month), Some(data)) = (v.get("target").and_then(|t| t.as_str()), v.get("data").and_then(|d| d.as_object())) else { continue };
            let Some(op) = data.get("op").and_then(|o| o.as_str()) else { continue };
            let mut m = data.clone();
            m.insert("type".into(), "ink".into());
            m.insert("period".into(), month.into());
            m.insert("op".into(), op.into());
            tx.execute("UPDATE events SET kind = 'ink', payload = ?2 WHERE event_id = ?1", params![id, serde_json::to_string(&m)?])?;
            n += 1;
        }
        tx.commit()?;
        Ok(n)
    }

    /// Candidates for "newest user-visible event": the latest capture of each device, limited (when `heads` is
    /// given) to those at or below that device's head — i.e. what a holder of exactly those heads has.
    pub fn newest_visible_events(&self, heads: Option<&Heads>) -> Result<Vec<Event>> {
        let conn = self.conn.lock().unwrap();
        let cols = "event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra";
        let mut out = Vec::new();
        match heads {
            Some(heads) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {cols} FROM events WHERE device_id = ?1 AND seq <= ?2 AND (kind = 'capture' OR (kind = 'ink' AND json_extract(payload, '$.op') = 'stroke')) ORDER BY recorded_at DESC, event_id DESC LIMIT 1"
                ))?;
                for (device, head) in heads {
                    for row in stmt.query_map(rusqlite::params![device, *head as i64], row_to_event)? {
                        out.push(row?);
                    }
                }
            }
            None => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {cols} FROM events WHERE kind = 'capture' OR (kind = 'ink' AND json_extract(payload, '$.op') = 'stroke') ORDER BY recorded_at DESC, event_id DESC LIMIT 1"
                ))?;
                for row in stmt.query_map([], row_to_event)? {
                    out.push(row?);
                }
            }
        }
        Ok(out)
    }

    /// The text of the latest annotation on `target` (a transcript, OCR, a note), if any.
    pub fn latest_annotation_text(&self, target: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT json_extract(payload, '$.text') FROM events WHERE kind = 'annotation' AND json_extract(payload, '$.target') = ?1
             ORDER BY recorded_at DESC, event_id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([target])?;
        Ok(match rows.next()? {
            Some(r) => r.get::<_, Option<String>>(0)?,
            None => None,
        })
    }

    /// Every event of one kind, oldest first.
    pub fn events_of_kind(&self, kind: &str) -> Result<Vec<Event>> {
        self.events_of_kinds(&[kind])
    }

    /// Every event whose kind is one of `kinds`, oldest first. Ink is the bulk of a
    /// canvas journal; callers that want captures and annotations ask for those kinds
    /// and leave the strokes in the database.
    pub fn events_of_kinds(&self, kinds: &[&str]) -> Result<Vec<Event>> {
        if kinds.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; kinds.len()].join(",");
        let sql = format!(
            "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events WHERE kind IN ({marks}) ORDER BY recorded_at, event_id"
        );
        let params: Vec<rusqlite::types::Value> = kinds.iter().map(|k| rusqlite::types::Value::Text((*k).to_string())).collect();
        self.collect_events(&sql, &params)
    }

    /// Every infra event of one `infra_kind`, oldest first. Narrower than `events_of_kind("infra")`: the legacy canvas ops are
    /// infra events too (until migrated), and they are by far the biggest, so asking for `peer_join` must not decode them.
    pub fn infra_events_of(&self, infra_kind: &str) -> Result<Vec<Event>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events WHERE kind = 'infra' AND json_extract(payload, '$.infra_kind') = ?1
             ORDER BY recorded_at, event_id",
        )?;
        let rows = stmt.query_map([infra_kind], row_to_event)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// A feed of month keys, one per ink op stored from now on (ours or a peer's).
    pub fn subscribe_ink(&self) -> tokio::sync::broadcast::Receiver<String> {
        self.ink_tx.subscribe()
    }

    /// Ink ops (`infra_kind: "ink"`) for one canvas month that THIS peer stored after `after` (a cursor from an
    /// earlier call; 0 = everything), each with its local cursor value, in arrival order.
    ///
    /// The cursor is the row id — arrival order on this peer — not `recorded_at`: an op drawn yesterday on a peer
    /// that only synced today carries an old `recorded_at` but arrives *after* the reader's last poll, and must
    /// still be delivered. Canvas order (the fold) is (recorded_at, event_id), which every peer shares; the
    /// reader sorts for that, the cursor is only "what's new since I last asked".
    pub fn ink_events(&self, month: &str, after: i64) -> Result<Vec<(i64, Event)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT rowid, event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
             FROM events
             WHERE rowid > ?2
               AND ((kind = 'ink' AND COALESCE(json_extract(payload, '$.period'), json_extract(payload, '$.month')) = ?1)
                 OR (kind = 'infra' AND json_extract(payload, '$.infra_kind') = 'ink'
                     AND json_extract(payload, '$.target') = ?1))
             ORDER BY rowid",
        )?;
        let rows = stmt.query_map(rusqlite::params![month, after], |r| {
            let rowid: i64 = r.get(0)?;
            let kind_str: String = r.get(5)?;
            let payload_str: String = r.get(6)?;
            let kind: EventKind = serde_json::from_str(&format!("\"{kind_str}\""))
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            Ok((
                rowid,
                Event::from_stored(r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, kind, &payload_str, r.get(7)?, r.get::<_, Option<String>>(8)?.as_deref())
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Canvas months that have any ink op, oldest first.
    pub fn ink_months(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT m FROM (
               SELECT COALESCE(json_extract(payload, '$.period'), json_extract(payload, '$.month')) AS m FROM events WHERE kind = 'ink'
               UNION ALL
               SELECT json_extract(payload, '$.target') AS m FROM events
                 WHERE kind = 'infra' AND json_extract(payload, '$.infra_kind') = 'ink'
             ) WHERE m IS NOT NULL ORDER BY m",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The latest token-set event by log order (recorded_at, then device_id,
    /// then seq) — the browser passcode in force. One indexed lookup; the
    /// server asks on every request, so this must never scan the log.
    pub fn latest_token_set(&self) -> Result<Option<Event>> {
        let conn = self.conn.lock().unwrap();
        let ev = conn
            .query_row(
                "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
                 FROM events WHERE kind = 'token_set'
                 ORDER BY recorded_at DESC, device_id DESC, seq DESC LIMIT 1",
                [],
                row_to_event,
            )
            .optional()?;
        Ok(ev)
    }

    pub fn get_event(&self, event_id: &str) -> Result<Option<Event>> {
        let conn = self.conn.lock().unwrap();
        let ev = conn
            .query_row(
                "SELECT event_id, device_id, seq, recorded_at, kind, payload, will_enrich, extra
                 FROM events WHERE event_id = ?1",
                [event_id],
                row_to_event,
            )
            .optional()?;
        Ok(ev)
    }

    /// Event ids struck out by redact events.
    pub fn redacted_ids(&self) -> Result<std::collections::HashSet<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT payload FROM events WHERE kind = 'redact'")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = std::collections::HashSet::new();
        for row in rows {
            let payload: Payload = serde_json::from_str(&row?)?;
            if let Payload::Redact { target } = payload {
                out.insert(target);
            }
        }
        Ok(out)
    }

    /// Blob hashes referenced by any capture, in timeline order. The hash is a field
    /// of the payload; the payload itself stays in the database.
    pub fn referenced_blob_hashes(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT json_extract(payload, '$.hash') FROM events
             WHERE kind = 'capture' AND json_extract(payload, '$.hash') IS NOT NULL
             ORDER BY recorded_at, event_id",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// The capture payload referencing a blob hash — where its wrapped
    /// content key lives.
    pub fn capture_payload_for_hash(&self, hash: &str) -> Result<Option<Payload>> {
        Ok(self.capture_for_hash(hash)?.map(|(_, payload)| payload))
    }

    /// Same as [`Self::capture_payload_for_hash`], plus the capture's own
    /// event id — needed to look up a `key_rewrap` infra event that may
    /// supersede its inline crypto envelope after a master-password rotation.
    pub fn capture_for_hash(&self, hash: &str) -> Result<Option<(String, Payload)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt =
            conn.prepare("SELECT event_id, payload FROM events WHERE kind = 'capture'")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (event_id, payload_str) = row?;
            let payload: Payload = serde_json::from_str(&payload_str)?;
            if let Payload::Photo { hash: h, .. }
            | Payload::Audio { hash: h, .. }
            | Payload::Video { hash: h, .. } = &payload
            {
                if h == hash {
                    return Ok(Some((event_id, payload)));
                }
            }
        }
        Ok(None)
    }

    /// When this peer first saw the event (local clock; never syncs).
    pub fn local_received_at(&self, event_id: &str) -> Result<Option<i64>> {
        let conn = self.conn.lock().unwrap();
        let v = conn
            .query_row(
                "SELECT local_received_at FROM events WHERE event_id = ?1",
                [event_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(v)
    }

    /// FTS rows with no stored vector for `model`: (event_id, text).
    pub fn rows_missing_embedding(&self, model: &str, limit: usize) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT f.event_id, f.text FROM events_fts f
             JOIN events ev ON ev.event_id = f.event_id
             LEFT JOIN embeddings e ON e.event_id = f.event_id AND e.model = ?1
             WHERE e.event_id IS NULL
               -- internal annotations (e.g. the password proof) target `journal:*`
               AND COALESCE(json_extract(ev.payload, '$.target'), '') NOT LIKE 'journal:%'
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![model, limit as i64], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn put_embeddings(&self, model: &str, items: &[(String, Vec<f32>)]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for (id, v) in items {
            let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            tx.execute(
                "INSERT OR REPLACE INTO embeddings (event_id, model, vec) VALUES (?1, ?2, ?3)",
                params![id, model, blob],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The `k` stored vectors most similar to `query` (dot product — vectors
    /// are unit length) scoring at least `min_score`, best first. Streams the
    /// table; never holds more than `k` candidates in memory.
    pub fn nearest(&self, model: &str, query: &[f32], k: usize, min_score: f32) -> Result<Vec<(String, f32)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT event_id, vec FROM embeddings WHERE model = ?1")?;
        let mut rows = stmt.query([model])?;
        let mut best: Vec<(String, f32)> = Vec::new();
        while let Some(r) = rows.next()? {
            let blob: Vec<u8> = r.get(1)?;
            if blob.len() != query.len() * 4 {
                continue;
            }
            let score: f32 = blob
                .chunks_exact(4)
                .zip(query)
                .map(|(b, q)| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) * q)
                .sum();
            if score < min_score {
                continue;
            }
            best.push((r.get(0)?, score));
            if best.len() > k * 2 {
                best.sort_by(|a, b| b.1.total_cmp(&a.1));
                best.truncate(k);
            }
        }
        best.sort_by(|a, b| b.1.total_cmp(&a.1));
        best.truncate(k);
        Ok(best)
    }

    /// Indexed words (3+ letters, no digits) with no stored vector for `model`.
    pub fn words_missing_embedding(&self, model: &str, limit: usize) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT v.term FROM events_vocab v
             LEFT JOIN word_embeddings w ON w.word = v.term AND w.model = ?1
             WHERE w.word IS NULL AND length(v.term) >= 3 AND v.term NOT GLOB '*[0-9_]*'
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![model, limit as i64], |r| r.get(0))?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }

    pub fn put_word_embeddings(&self, model: &str, items: &[(String, Vec<f32>)]) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        for (word, v) in items {
            let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            tx.execute(
                "INSERT OR REPLACE INTO word_embeddings (word, model, vec) VALUES (?1, ?2, ?3)",
                params![word, model, blob],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The `k` indexed words nearest to `query` scoring at least `min_score`,
    /// skipping words found in more than `max_doc_fraction` of the FTS rows
    /// (stop-words, without a list). Words no longer indexed drop out.
    pub fn nearest_words(&self, model: &str, query: &[f32], k: usize, min_score: f32, max_doc_fraction: f32) -> Result<Vec<(String, f32)>> {
        let conn = self.conn.lock().unwrap();
        let total: i64 = conn.query_row("SELECT count(*) FROM events_fts", [], |r| r.get(0))?;
        let max_doc = (total as f32 * max_doc_fraction).floor() as i64;
        let mut stmt = conn.prepare(
            "SELECT w.word, w.vec FROM word_embeddings w JOIN events_vocab v ON v.term = w.word
             WHERE w.model = ?1 AND v.doc <= ?2",
        )?;
        let mut rows = stmt.query(params![model, max_doc])?;
        let mut best: Vec<(String, f32)> = Vec::new();
        while let Some(r) = rows.next()? {
            let blob: Vec<u8> = r.get(1)?;
            if blob.len() != query.len() * 4 {
                continue;
            }
            let score: f32 = blob
                .chunks_exact(4)
                .zip(query)
                .map(|(b, q)| f32::from_le_bytes([b[0], b[1], b[2], b[3]]) * q)
                .sum();
            if score >= min_score {
                best.push((r.get(0)?, score));
            }
        }
        best.sort_by(|a, b| b.1.total_cmp(&a.1));
        best.truncate(k);
        Ok(best)
    }

    /// FTS search over entry text + annotations. Returns matching event ids.
    pub fn search(&self, query: &str) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT event_id FROM events_fts WHERE events_fts MATCH ?1 ORDER BY rank",
        )?;
        let rows = stmt.query_map([query], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn insert_event(tx: &rusqlite::Transaction, event: &Event) -> Result<()> {
    let kind = serde_json::to_string(&event.kind)?;
    let kind = kind.trim_matches('"');
    let payload = serde_json::to_string(&event.payload_json())?;
    tx.execute(
        "INSERT INTO events (event_id, device_id, seq, recorded_at, kind, payload, will_enrich, local_received_at, extra)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            event.event_id,
            event.device_id,
            event.seq,
            event.recorded_at,
            kind,
            payload,
            event.will_enrich,
            now_ms(),
            if event.extra.is_empty() { None } else { Some(serde_json::to_string(&event.extra)?) },
        ],
    )?;
    if let Some(text) = event.fts_text() {
        tx.execute(
            "INSERT INTO events_fts (text, event_id) VALUES (?1, ?2)",
            params![text, event.event_id],
        )?;
    }
    Ok(())
}

fn row_to_event(r: &rusqlite::Row) -> rusqlite::Result<Event> {
    let kind_str: String = r.get(4)?;
    let payload_str: String = r.get(5)?;
    let kind: EventKind = serde_json::from_str(&format!("\"{kind_str}\""))
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
    Event::from_stored(r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, kind, &payload_str, r.get(6)?, r.get::<_, Option<String>>(7)?.as_deref())
        .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const TEST_KEY: &str = "0707070707070707070707070707070707070707070707070707070707070707";

    fn open_temp() -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.sqlite"), TEST_KEY).unwrap();
        (dir, store)
    }

    fn text(t: &str) -> Payload {
        Payload::Text { text: t.into() }
    }

    /// The browser passcode is the latest token-set by log order: recorded_at,
    /// then device_id, then seq — one indexed query, not a scan of the log.
    #[test]
    fn latest_token_set_orders_by_time_then_device_then_seq() {
        let dir = tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.sqlite"), TEST_KEY).unwrap();
        let set = |dev: &str, hash: &str, at: i64| {
            store
                .append_local_at(dev, EventKind::TokenSet, Payload::TokenSet { hash: hash.into() }, false, at)
                .unwrap()
        };
        assert!(store.latest_token_set().unwrap().is_none());
        set("dev-a", "h1", 1000);
        set("dev-b", "h2", 2000);
        set("dev-a", "h3", 1500); // older than h2 despite being appended later
        let latest = store.latest_token_set().unwrap().unwrap();
        assert!(matches!(&latest.payload, Payload::TokenSet { hash } if hash == "h2"));
        // Same millisecond: device id breaks the tie, then seq on one device.
        set("dev-a", "h4", 3000);
        set("dev-b", "h5", 3000);
        assert!(matches!(&store.latest_token_set().unwrap().unwrap().payload, Payload::TokenSet { hash } if hash == "h5"));
        set("dev-b", "h6", 3000);
        assert!(matches!(&store.latest_token_set().unwrap().unwrap().payload, Payload::TokenSet { hash } if hash == "h6"));
        // A capture after it changes nothing.
        store
            .append_local("dev-b", EventKind::Capture, Payload::Text { text: "x".into() }, false)
            .unwrap();
        assert!(matches!(&store.latest_token_set().unwrap().unwrap().payload, Payload::TokenSet { hash } if hash == "h6"));
    }

    #[test]
    fn append_assigns_contiguous_seqs() {
        let (_d, store) = open_temp();
        let e1 = store
            .append_local("dev-a", EventKind::Capture, text("one"), false)
            .unwrap();
        let e2 = store
            .append_local("dev-a", EventKind::Capture, text("two"), false)
            .unwrap();
        assert_eq!(e1.seq, 1);
        assert_eq!(e2.seq, 2);
        assert_ne!(e1.event_id, e2.event_id);
    }

    #[test]
    fn heads_reflect_appends_per_device() {
        let (_d, store) = open_temp();
        store
            .append_local("dev-a", EventKind::Capture, text("a1"), false)
            .unwrap();
        store
            .append_local("dev-a", EventKind::Capture, text("a2"), false)
            .unwrap();
        let remote = Event {
            event_id: "evt-b1".into(),
            device_id: "dev-b".into(),
            seq: 1,
            recorded_at: 42,
            kind: EventKind::Capture,
            payload: text("b1"),
            will_enrich: false,
            extra: Default::default(),
            payload_extra: Default::default(),
        };
        assert!(store.insert_remote(&remote).unwrap());
        let heads = store.heads().unwrap();
        assert_eq!(heads.get("dev-a"), Some(&2));
        assert_eq!(heads.get("dev-b"), Some(&1));
    }

    #[test]
    fn insert_remote_is_idempotent_and_rejects_gaps() {
        let (_d, store) = open_temp();
        let ev = |seq: u64| Event {
            event_id: format!("evt-{seq}"),
            device_id: "dev-b".into(),
            seq,
            recorded_at: 42,
            kind: EventKind::Capture,
            payload: text("x"),
            will_enrich: false,
            extra: Default::default(),
            payload_extra: Default::default(),
        };
        assert!(store.insert_remote(&ev(1)).unwrap());
        assert!(!store.insert_remote(&ev(1)).unwrap()); // duplicate: no-op
        assert!(store.insert_remote(&ev(3)).is_err()); // gap: refused
        assert_eq!(store.heads().unwrap().get("dev-b"), Some(&1));
    }

    #[test]
    fn missing_from_peer_heads() {
        let (_d, store) = open_temp();
        for t in ["a1", "a2", "a3"] {
            store
                .append_local("dev-a", EventKind::Capture, text(t), false)
                .unwrap();
        }
        let mut peer = Heads::new();
        peer.insert("dev-a".into(), 1);
        let missing = store.events_missing_from(&peer).unwrap();
        assert_eq!(missing.len(), 2);
        assert_eq!(missing[0].seq, 2);
        assert_eq!(missing[1].seq, 3);
        // peer with nothing gets everything
        let all = store.events_missing_from(&Heads::new()).unwrap();
        assert_eq!(all.len(), 3);
    }

    #[test]
    fn redaction_is_an_event_not_a_delete() {
        let (_d, store) = open_temp();
        let e = store
            .append_local("dev-a", EventKind::Capture, text("secret"), false)
            .unwrap();
        store
            .append_local(
                "dev-a",
                EventKind::Redact,
                Payload::Redact {
                    target: e.event_id.clone(),
                },
                false,
            )
            .unwrap();
        // both events still in the log
        assert_eq!(store.all_events().unwrap().len(), 2);
        assert!(store.redacted_ids().unwrap().contains(&e.event_id));
    }

    #[test]
    fn fts_search_finds_text_and_annotations() {
        let (_d, store) = open_temp();
        let e = store
            .append_local("dev-a", EventKind::Capture, text("bought a kayak today"), false)
            .unwrap();
        store
            .append_local("dev-a", EventKind::Capture, text("nothing else"), false)
            .unwrap();
        let ann = store
            .append_local(
                "dev-a",
                EventKind::Annotation,
                Payload::Annotation {
                    target: e.event_id.clone(),
                    text: "paddling transcript".into(),
                },
                false,
            )
            .unwrap();
        let hits = store.search("kayak").unwrap();
        assert_eq!(hits, vec![e.event_id.clone()]);
        let hits = store.search("paddling").unwrap();
        assert_eq!(hits, vec![ann.event_id]);
    }

    #[test]
    fn events_round_trip_through_storage() {
        let (_d, store) = open_temp();
        let photo = store
            .append_local(
                "dev-a",
                EventKind::Capture,
                Payload::Photo {
                    hash: "deadbeef".into(),
                    size: 123,
                    crypto: crate::event::BlobCrypto::placeholder(),
                },
                true,
            )
            .unwrap();
        let got = store.get_event(&photo.event_id).unwrap().unwrap();
        assert_eq!(got, photo);
        assert_eq!(store.referenced_blob_hashes().unwrap(), vec!["deadbeef"]);
        let looked_up = store.capture_payload_for_hash("deadbeef").unwrap().unwrap();
        assert_eq!(looked_up, photo.payload);
        assert!(store.capture_payload_for_hash("cafe").unwrap().is_none());
    }

    #[test]
    fn database_file_is_ciphertext_and_needs_the_right_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        {
            let store = Store::open(&path, TEST_KEY).unwrap();
            store
                .append_local("dev-a", EventKind::Capture, text("very secret words"), false)
                .unwrap();
            // Fold WAL content back into the main file before inspecting it.
            store
                .conn
                .lock()
                .unwrap()
                .pragma_update(None, "wal_checkpoint", "TRUNCATE")
                .ok();
        }
        let raw = std::fs::read(&path).unwrap();
        assert!(!raw.starts_with(b"SQLite format 3"), "header must be encrypted");
        let needle = b"very secret words";
        assert!(
            !raw.windows(needle.len()).any(|w| w == needle),
            "plaintext must not appear in the database file"
        );

        let wrong = "0808080808080808080808080808080808080808080808080808080808080808";
        let err = Store::open(&path, wrong).err().expect("must fail");
        assert!(format!("{err:#}").contains("wrong master password"));
        // and the right key still opens it
        let store = Store::open(&path, TEST_KEY).unwrap();
        assert_eq!(store.all_events().unwrap().len(), 1);
    }
}
