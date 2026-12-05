//! Is the whole network accounted for? Who has each media file, who does not, and whether anyone does.
//!
//! Everything here is derived from the synced log, so every peer reaches the same answer and none has to be asked:
//!
//! * the **devices** of the network are the ones in `peer_join` events (every peer knows the whole list), minus any the user has
//!   **retired** (`device_retired`, a decision: "this device is gone for good, stop counting it");
//! * a device that **released** a blob (`blobs_released`, see `release.rs`) says it let go of it, on purpose;
//! * a device **reports** (`media_report`) which referenced files it still lacks, together with the heads it had seen when it looked.
//!   A device that reports nothing missing for a capture it had seen holds the file; one whose report lists it lacks it; one that
//!   never reported, or reported before the capture existed, is **unknown**.
//!
//! A blob is then *held* (somebody has it), *nowhere* (every device has released it or lacks it: the only way out is to declare it
//! lost), or *unknown* (some device has not said yet — wait for it, or retire it if it is gone). Nothing here ever deletes anything.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde::Serialize;
use serde_json::json;

use crate::event::Payload;
use crate::journal::Journal;
use crate::store::Heads;

pub const MEDIA_REPORT: &str = "media_report";
pub const DEVICE_RETIRED: &str = "device_retired";
/// A report names at most this many missing blobs (beyond it the rest read as unknown).
const REPORT_CAP: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HolderState {
    Has,
    Lacks,
    Released,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// At least one device has it.
    Held,
    /// No device has it: every one released it or lacks it.
    Nowhere,
    /// Nobody known has it, but some device has not said yet.
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct DeviceStatus {
    pub device_id: String,
    pub name: Option<String>,
    pub state: HolderState,
}

#[derive(Debug, Clone, Serialize)]
pub struct BlobAccount {
    pub hash: String,
    /// The capture that references it.
    pub capture: String,
    /// `photo` / `audio` / `video`, and for audio `voice` / `music`.
    pub kind: String,
    pub recorded_at: i64,
    /// The device that made the capture.
    pub origin: String,
    pub origin_name: Option<String>,
    pub bytes: Option<u64>,
    pub devices: Vec<DeviceStatus>,
    pub verdict: Verdict,
}

/// A device's latest `media_report`.
#[derive(Debug, Clone)]
pub struct MediaReport {
    pub at_ms: i64,
    pub heads: Heads,
    pub missing: HashSet<String>,
    /// How many it lacked in all (more than `missing.len()` when the list was cut).
    pub missing_total: usize,
}

impl Journal {
    /// Retire a device: the network stops counting it when it asks "who still has this". A decision of the owner, synced.
    pub fn retire_device(&self, device_id: &str) -> Result<bool> {
        if self.retired_devices()?.contains(device_id) {
            return Ok(false);
        }
        self.append_infra(DEVICE_RETIRED, Some(device_id), json!({}))?;
        Ok(true)
    }

    pub fn retired_devices(&self) -> Result<HashSet<String>> {
        Ok(self
            .infra_events(DEVICE_RETIRED)?
            .into_iter()
            .filter_map(|e| match e.payload {
                Payload::Infra { target: Some(t), .. } => Some(t),
                _ => None,
            })
            .collect())
    }

    /// Every device of the network that still counts: those that joined, those that wrote anything, and this one; retired ones left out.
    pub fn network_devices(&self) -> Result<Vec<String>> {
        let retired = self.retired_devices()?;
        let mut set: HashSet<String> = self.peer_joins()?.into_iter().map(|(d, _)| d).collect();
        set.extend(self.store.heads()?.into_keys());
        set.insert(self.device_id().to_string());
        let mut out: Vec<String> = set.into_iter().filter(|d| !retired.contains(d)).collect();
        out.sort();
        Ok(out)
    }

    /// Publish this device's report: what it lacks (`missing`, at most [`REPORT_CAP`] named) and the heads it has seen.
    pub fn publish_media_report(&self, missing: &[String]) -> Result<()> {
        let named: Vec<&String> = missing.iter().take(REPORT_CAP).collect();
        self.append_infra(
            MEDIA_REPORT,
            None,
            json!({ "heads": self.store.heads()?, "missing": named, "missing_total": missing.len() }),
        )?;
        Ok(())
    }

    /// The latest report of every device (this one's included).
    pub fn media_reports(&self) -> Result<HashMap<String, MediaReport>> {
        let mut out: HashMap<String, MediaReport> = HashMap::new();
        for e in self.infra_events(MEDIA_REPORT)? {
            let Payload::Infra { data, .. } = &e.payload else { continue };
            let heads: Heads = data.get("heads").and_then(|h| serde_json::from_value(h.clone()).ok()).unwrap_or_default();
            let missing: HashSet<String> = data
                .get("missing")
                .and_then(|m| m.as_array())
                .map(|a| a.iter().filter_map(|h| h.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let missing_total = data.get("missing_total").and_then(|n| n.as_u64()).map(|n| n as usize).unwrap_or(missing.len());
            // infra_events is oldest first, so the last report of a device wins
            out.insert(e.device_id.clone(), MediaReport { at_ms: e.recorded_at, heads, missing, missing_total });
        }
        Ok(out)
    }

    /// Should this device publish a fresh report? When what it lacks changed since its last one, or media was captured that its last
    /// report had not seen (at most every five minutes).
    pub fn media_report_due(&self, missing: &HashSet<String>, now_ms: i64) -> Result<bool> {
        let me = self.device_id();
        let Some(last) = self.media_reports()?.remove(me) else { return Ok(true) };
        let named_now: HashSet<&String> = missing.iter().collect();
        let named_then: HashSet<&String> = last.missing.iter().collect();
        if missing.len() != last.missing_total || (missing.len() <= REPORT_CAP && named_now != named_then) {
            return Ok(true);
        }
        if now_ms - last.at_ms < 5 * 60_000 {
            return Ok(false);
        }
        // new media captures the last report did not cover
        let heads = self.store.media_capture_heads()?;
        for (device, seq) in heads {
            if last.heads.get(&device).copied().unwrap_or(0) < seq {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The accounting of every referenced media file not declared lost. `self_held` = the blobs this device holds right now (the
    /// caller asks its blob store); everything else comes from the log.
    pub fn account_media(&self, self_held: &HashSet<String>) -> Result<Vec<BlobAccount>> {
        let lost = self.lost_blob_hashes()?;
        let devices = self.network_devices()?;
        let names = self.device_names()?;
        let released = self.released_map()?;
        let reports = self.media_reports()?;
        let me = self.device_id().to_string();
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut events: Vec<_> = self.store.events_of_kind("capture")?.into_iter().filter(|e| e.blob_hash().is_some()).collect();
        events.sort_by(|a, b| (a.recorded_at, &a.event_id).cmp(&(b.recorded_at, &b.event_id)));
        for e in events {
            let hash = e.blob_hash().unwrap().to_string();
            if lost.contains(&hash) || !seen.insert(hash.clone()) {
                continue;
            }
            let released_by = released.get(&hash);
            let mut statuses = Vec::new();
            for d in &devices {
                let state = if released_by.is_some_and(|s| s.contains(d)) {
                    HolderState::Released
                } else if *d == me {
                    if self_held.contains(&hash) { HolderState::Has } else { HolderState::Lacks }
                } else {
                    match reports.get(d) {
                        None => HolderState::Unknown,
                        Some(r) if r.missing.contains(&hash) => HolderState::Lacks,
                        // reported before it had seen this capture, or its list of missing files was cut off: not known
                        Some(r) if r.heads.get(&e.device_id).copied().unwrap_or(0) < e.seq || r.missing_total > r.missing.len() => {
                            HolderState::Unknown
                        }
                        Some(_) => HolderState::Has,
                    }
                };
                statuses.push(DeviceStatus { device_id: d.clone(), name: names.get(d).cloned(), state });
            }
            let verdict = if statuses.iter().any(|s| s.state == HolderState::Has) {
                Verdict::Held
            } else if statuses.iter().all(|s| matches!(s.state, HolderState::Lacks | HolderState::Released)) {
                Verdict::Nowhere
            } else {
                Verdict::Unknown
            };
            let kind = match (e.payload.media_kind(), e.payload.audio_kind()) {
                (Some(_), Some(k)) => format!("audio · {}", format!("{k:?}").to_lowercase()),
                (Some(k), None) => format!("{k:?}").to_lowercase(),
                _ => "media".into(),
            };
            out.push(BlobAccount {
                hash,
                capture: e.event_id.clone(),
                kind,
                recorded_at: e.recorded_at,
                origin: e.device_id.clone(),
                origin_name: names.get(&e.device_id).cloned(),
                bytes: e.payload.media_len(),
                devices: statuses,
                verdict,
            });
        }
        Ok(out)
    }
}
