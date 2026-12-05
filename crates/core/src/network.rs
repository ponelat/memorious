//! The network's identity as a user sees it, and the door that guards it.
//!
//! **The door** is a symmetric secret derived from the master key (`KeySet::door`). A device that has the password can compute it; one
//! that does not cannot, and is refused at the handshake (challenge-response, see `crypto::door_proof`). So changing the master password
//! ("rotate keys") is also what shuts a device out: nothing else has to be distributed, no event carries a secret, and no device is told
//! anything by the network, only by the owner (the new password travels out of band, as the password always has).
//!
//! **The name** is a short random label (`XXXX-XXXX`) plus a counter, the *epoch*. They are not derived from the password: a public digest
//! of it would let anyone who sees the name test password guesses offline. Rotating keys makes a new random name and raises the epoch.
//! Devices on the same network show the same name, which is how you see at a glance who has moved and who has not. A device learns the
//! current name and epoch from a peer **only after that peer passed the door**, so they cannot be forged by a stranger.
//!
//! **Staleness.** If a peer that fails the door shows a higher epoch than ours, the password was changed elsewhere and this device has not
//! caught up: we remember that (`password_stale`) so the app can ask for the new password. Adopting it re-keys this device locally
//! (`Journal::adopt_master_password`); the next sync proves it, because a wrong password never passes the door.

use anyhow::Result;
use rand::TryRngCore;
use serde::Serialize;

use crate::journal::Journal;

const NAME: &str = "network_name";
const EPOCH: &str = "network_epoch";
/// The highest epoch a peer that refused our door has shown: present means "the password was changed elsewhere".
const STALE: &str = "network_stale_epoch";

#[derive(Debug, Clone, Serialize)]
pub struct NetworkInfo {
    /// The network's name, the same on every device that has caught up with the latest key change.
    pub name: String,
    /// How many times the keys have been rotated.
    pub epoch: u64,
}

fn random_name() -> String {
    let mut b = [0u8; 5];
    rand::rngs::OsRng.try_fill_bytes(&mut b).expect("os randomness");
    let s = data_encoding::BASE32_NOPAD.encode(&b);
    format!("{}-{}", &s[..4], &s[4..8])
}

impl Journal {
    /// The secret that gets a peer past the door now (see the module note).
    pub fn door(&self) -> [u8; crate::journal::SECRET_LEN] {
        self.keys.read().unwrap().door()
    }

    /// The network's name; created on first use.
    pub fn network_name(&self) -> String {
        if let Ok(Some(n)) = self.store.meta_get(NAME) {
            if let Ok(n) = String::from_utf8(n) {
                return n;
            }
        }
        let n = random_name();
        let _ = self.store.meta_set(NAME, n.as_bytes());
        n
    }

    pub fn network_epoch(&self) -> u64 {
        self.store.meta_get(EPOCH).ok().flatten().and_then(|b| b.try_into().ok()).map(u64::from_le_bytes).unwrap_or(0)
    }

    pub fn network_info(&self) -> Result<NetworkInfo> {
        Ok(NetworkInfo { name: self.network_name(), epoch: self.network_epoch() })
    }

    /// Keys were just rotated here: a new random name and the next epoch. Any stale hint is moot.
    pub(crate) fn bump_network(&self) -> Result<()> {
        self.store.meta_set(NAME, random_name().as_bytes())?;
        self.store.meta_set(EPOCH, &(self.network_epoch() + 1).to_le_bytes())?;
        self.store.meta_delete(STALE)?;
        Ok(())
    }

    /// A peer showed us its network name and epoch. `passed_door`: it proved it holds the same door we do.
    ///
    /// Passed: it is a member, so take its name and epoch if they are newer (a higher epoch; at equal epochs the smaller name, so
    /// devices that joined at different moments settle on one name) and clear the stale hint once we are at least that far.
    /// Failed: it is not on our network, and if it is ahead of us, the keys were changed elsewhere (remember it, for the prompt).
    pub fn observe_network(&self, name: &str, epoch: u64, passed_door: bool) -> Result<()> {
        let (mine, my_epoch) = (self.network_name(), self.network_epoch());
        if passed_door {
            if epoch > my_epoch || (epoch == my_epoch && name < mine.as_str()) {
                self.store.meta_set(NAME, name.as_bytes())?;
                self.store.meta_set(EPOCH, &epoch.to_le_bytes())?;
            }
            if self.stale_epoch().is_some_and(|s| s <= self.network_epoch()) {
                self.store.meta_delete(STALE)?;
            }
        } else if epoch > my_epoch && self.stale_epoch().map_or(true, |s| epoch > s) {
            self.store.meta_set(STALE, &epoch.to_le_bytes())?;
        }
        Ok(())
    }

    fn stale_epoch(&self) -> Option<u64> {
        self.store.meta_get(STALE).ok().flatten().and_then(|b| b.try_into().ok()).map(u64::from_le_bytes)
    }

    /// The keys were changed on another device and this one has not caught up (see the module note).
    pub fn password_stale(&self) -> Result<bool> {
        Ok(self.stale_epoch().is_some())
    }

    /// Adopting a new password makes the old hint moot; the next sync decides whether it was right.
    pub(crate) fn clear_stale(&self) -> Result<()> {
        self.store.meta_delete(STALE)
    }
}
