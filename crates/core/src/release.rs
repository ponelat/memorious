//! `blobs_released`: a device says it no longer holds, and will not serve, these blobs.
//!
//! An infra event (`infra_kind: "blobs_released"`, no target, `data: {hashes, reason, from_ms?, to_ms?}`), so it needs no wire
//! change and an older peer simply stores and forwards it. The author is the device that released: every other peer now knows not to
//! ask it for those hashes, and — together with the other devices' own releases and reports — can tell who still has a blob and
//! whether anyone does (see `accounting`).
//!
//! Two things publish it, with the same event:
//! * **retention** (`reason: "retention"`): the policy of `retention.rs` lets this device drop a blob (a phone's voice notes a week after
//!   they were transcribed). Before this event that was silent, so the other devices could not tell "let go on purpose" from "not
//!   fetched yet".
//! * **manual GC** (`reason: "manual"`): the owner clears voice notes from a time range (`from`/`to`, with `Oldest` and `Now`).
//!
//! Releasing frees the bytes on that device only. The capture, its transcript and the log are untouched.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde_json::json;

use crate::event::{AudioKind, Payload};
use crate::journal::Journal;

pub const BLOBS_RELEASED: &str = "blobs_released";
/// The opposite: this device holds (or will fetch) these blobs again — a retention policy that was relaxed.
pub const BLOBS_RECLAIMED: &str = "blobs_reclaimed";
/// Hashes per event, so one release stays a modest event however many notes are cleared.
const CHUNK: usize = 400;

/// One end of a manual GC range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GcBound {
    /// The oldest capture there is.
    Oldest,
    /// Right now.
    Now,
    /// A moment, unix ms.
    At(i64),
}

impl GcBound {
    pub fn ms(self, now_ms: i64) -> i64 {
        match self {
            GcBound::Oldest => 0,
            GcBound::Now => now_ms,
            GcBound::At(ms) => ms,
        }
    }
}

/// What a manual GC did.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct GcReport {
    /// Blobs newly released by this call.
    pub released: usize,
    /// Voice notes in the range that were already released (nothing to do for them).
    pub already: usize,
}

impl Journal {
    /// Per blob, the devices that currently have it released and why (`retention` / `manual`): releases and reclaims folded in the
    /// log's order, so the latest word of each device wins.
    pub fn released_state(&self) -> Result<HashMap<String, HashMap<String, String>>> {
        let mut events = self.infra_events(BLOBS_RELEASED)?;
        events.extend(self.infra_events(BLOBS_RECLAIMED)?);
        events.sort_by(|a, b| (a.recorded_at, &a.event_id).cmp(&(b.recorded_at, &b.event_id)));
        let mut out: HashMap<String, HashMap<String, String>> = HashMap::new();
        for e in events {
            let Payload::Infra { infra_kind, data, .. } = &e.payload else { continue };
            let Some(hashes) = data.get("hashes").and_then(|h| h.as_array()) else { continue };
            let reason = data.get("reason").and_then(|r| r.as_str()).unwrap_or("manual").to_string();
            for h in hashes.iter().filter_map(|h| h.as_str()) {
                if infra_kind == BLOBS_RELEASED {
                    out.entry(h.to_string()).or_default().insert(e.device_id.clone(), reason.clone());
                } else if let Some(m) = out.get_mut(h) {
                    m.remove(&e.device_id);
                }
            }
        }
        out.retain(|_, devices| !devices.is_empty());
        Ok(out)
    }

    /// Every blob any device has released, with the devices that did.
    pub fn released_map(&self) -> Result<HashMap<String, HashSet<String>>> {
        Ok(self
            .released_state()?
            .into_iter()
            .map(|(h, devices)| (h, devices.into_keys().collect()))
            .collect())
    }

    /// The blobs THIS device has released (it must not fetch them again and may drop them).
    pub fn released_by_self(&self) -> Result<HashSet<String>> {
        let me = self.device_id().to_string();
        Ok(self
            .released_map()?
            .into_iter()
            .filter(|(_, devices)| devices.contains(&me))
            .map(|(h, _)| h)
            .collect())
    }

    /// Publish a release of `hashes` by this device (those it has already released are skipped). Returns how many were new.
    pub fn publish_release(&self, hashes: &[String], reason: &str, range: Option<(i64, i64)>) -> Result<usize> {
        let already = self.released_by_self()?;
        let fresh: Vec<&String> = hashes.iter().filter(|h| !already.contains(*h)).collect();
        for chunk in fresh.chunks(CHUNK) {
            let mut data = json!({ "hashes": chunk, "reason": reason });
            if let Some((from, to)) = range {
                data["from_ms"] = json!(from);
                data["to_ms"] = json!(to);
            }
            self.append_infra(BLOBS_RELEASED, None, data)?;
        }
        Ok(fresh.len())
    }

    /// Say so when this device's retention policy lets it drop a blob it has not yet announced (the automatic release), and take
    /// back a retention release the policy no longer wants (relaxed policy: the blob is fetched again). Returns how many were newly
    /// released. Manual releases are never taken back here.
    pub fn announce_retention_releases(&self, now_ms: i64) -> Result<usize> {
        let policy = self.retention_policy()?;
        let by_policy: HashSet<String> = self.policy_evictable_blob_hashes(&policy, now_ms)?.into_iter().collect();
        let me = self.device_id().to_string();
        let state = self.released_state()?;
        let reclaim: Vec<String> = state
            .iter()
            .filter(|(h, devices)| devices.get(&me).is_some_and(|r| r == "retention") && !by_policy.contains(*h))
            .map(|(h, _)| h.clone())
            .collect();
        for chunk in reclaim.chunks(CHUNK) {
            self.append_infra(BLOBS_RECLAIMED, None, json!({ "hashes": chunk }))?;
        }
        let fresh: Vec<String> = by_policy.into_iter().collect();
        self.publish_release(&fresh, "retention", None)
    }

    /// Voice notes (not music, photos or video) recorded in `[from, to]`: their blob hashes, oldest first, de-duplicated.
    pub fn voice_blob_hashes_between(&self, from_ms: i64, to_ms: i64) -> Result<Vec<String>> {
        let mut events: Vec<_> = self
            .store
            .events_of_kind("capture")?
            .into_iter()
            .filter(|e| e.recorded_at >= from_ms && e.recorded_at <= to_ms)
            .collect();
        events.sort_by(|a, b| (a.recorded_at, &a.event_id).cmp(&(b.recorded_at, &b.event_id)));
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for e in events {
            if e.payload.audio_kind() != Some(AudioKind::Voice) {
                continue;
            }
            if let Some(h) = e.blob_hash() {
                if seen.insert(h.to_string()) {
                    out.push(h.to_string());
                }
            }
        }
        Ok(out)
    }

    /// Manual GC of voice notes: release every voice note recorded between `from` and `to` (`Oldest`/`Now`/a moment). The bytes go at
    /// the next blob GC pass; the entries and their transcripts stay. Publishes `blobs_released` (reason `manual`).
    pub fn gc_voice(&self, from: GcBound, to: GcBound, now_ms: i64) -> Result<GcReport> {
        let (from_ms, to_ms) = (from.ms(now_ms), to.ms(now_ms));
        let hashes = self.voice_blob_hashes_between(from_ms, to_ms)?;
        let released = self.publish_release(&hashes, "manual", Some((from_ms, to_ms)))?;
        Ok(GcReport { released, already: hashes.len() - released })
    }
}
