//! The browser passcode: a hash of it travels as a `TokenSet` event (latest wins), and the web face and the MCP OAuth consent page check
//! against it. Only server peers have a passcode, so this lives here and not in the engine that every device (the phone, the iPad)
//! shares; it is an extension trait because the data it touches is the engine's `Journal`.

use anyhow::Result;
use memorious_core::{Event, EventKind, Journal, Payload};

pub trait PasscodeExt {
    /// Set the browser passcode. Stores only the blake3 hash; latest token-set wins.
    fn set_passcode(&self, passcode: &str) -> Result<Event>;
    /// Check a passcode against the latest token-set event. The comparison is constant-time (`blake3::Hash`'s equality), so a wrong guess
    /// costs the same however many leading characters it gets right.
    fn check_passcode(&self, passcode: &str) -> Result<bool>;
    /// Latest wins: recorded_at, then device_id, then seq: one indexed query in the store, never a log scan.
    fn active_passcode_hash(&self) -> Result<Option<String>>;
}

impl PasscodeExt for Journal {
    fn set_passcode(&self, passcode: &str) -> Result<Event> {
        self.store.append_local(
            self.device_id(),
            EventKind::TokenSet,
            Payload::TokenSet { hash: blake3::hash(passcode.as_bytes()).to_hex().to_string() },
            false,
        )
    }

    fn check_passcode(&self, passcode: &str) -> Result<bool> {
        let Some(active) = self.active_passcode_hash()? else {
            return Ok(false); // no passcode set: browser access denied
        };
        let Ok(active) = blake3::Hash::from_hex(&active) else {
            return Ok(false);
        };
        Ok(blake3::hash(passcode.as_bytes()) == active)
    }

    fn active_passcode_hash(&self) -> Result<Option<String>> {
        Ok(self.store.latest_token_set()?.and_then(|e| match e.payload {
            Payload::TokenSet { hash } => Some(hash),
            _ => None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passcode_latest_set_wins_and_none_means_denied() {
        let dir = tempfile::tempdir().unwrap();
        let j = Journal::init(&dir.path().join("j"), "pw").unwrap();
        assert!(!j.check_passcode("anything").unwrap()); // none set yet
        j.set_passcode("first").unwrap();
        assert!(j.check_passcode("first").unwrap());
        j.set_passcode("second").unwrap();
        assert!(!j.check_passcode("first").unwrap());
        assert!(j.check_passcode("second").unwrap());
    }
}
