//! Encryption at rest (UNDERSTANDING.md §"Encryption at rest").
//!
//! One master password per journal → Argon2id → master key; blake3-derived
//! subkeys key the SQLCipher database and wrap per-blob content keys. Blobs
//! are sealed *before* ingest with chunked XChaCha20-Poly1305 (STREAM nonces),
//! so the blob store, the hashes, and the sync layer only ever see ciphertext.

use anyhow::{bail, Context, Result};
use chacha20poly1305::aead::{Aead, KeyInit};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand::TryRngCore;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::event::BlobCrypto;
use crate::journal::SECRET_LEN;

pub const KEY_LEN: usize = 32;
pub const SALT_LEN: usize = 16;
/// XChaCha nonce (24) = base (19) ‖ chunk counter u32 BE (4) ‖ final flag (1).
pub const NONCE_BASE_LEN: usize = 19;
pub const CHUNK_LEN: usize = 64 * 1024;
pub const TAG_LEN: usize = 16;
const WRAP_NONCE_LEN: usize = 24;

const SALT_CONTEXT: &str = "memorious kdf salt v1";
const DB_KEY_CONTEXT: &str = "memorious db key v1";
const WRAP_KEY_CONTEXT: &str = "memorious wrap key v1";
const LOCAL_KEY_CONTEXT: &str = "memorious local cache key v1";
const DOOR_CONTEXT: &str = "memorious door v2";
const ROOT_WRAP_CONTEXT: &str = "memorious content root wrap v1";
const AUTH_HELLO_CONTEXT: &[u8] = b"memorious auth v2 hello";
const AUTH_ACK_CONTEXT: &[u8] = b"memorious auth v2 ack";
/// First byte of a sealed local file: the format, so it can change.
const LOCAL_FORMAT: u8 = 1;

/// Argon2id parameters, recorded per journal in keys.json for future agility.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct KdfParams {
    /// KiB of memory.
    pub m_cost: u32,
    pub t_cost: u32,
    pub p_cost: u32,
}

impl Default for KdfParams {
    fn default() -> Self {
        // 64 MiB / 3 passes: strong on a laptop, sub-second on a phone.
        Self { m_cost: 64 * 1024, t_cost: 3, p_cost: 1 }
    }
}

/// The Argon2id salt is a pure function of the journal secret, so every paired
/// device derives identical keys with no coordination. It is mirrored into the
/// plaintext keys.json because the secret itself lives inside the encrypted
/// database and cannot be read before unlock.
pub fn salt_from_secret(secret: &[u8; SECRET_LEN]) -> [u8; SALT_LEN] {
    let full = blake3::derive_key(SALT_CONTEXT, secret);
    let mut salt = [0u8; SALT_LEN];
    salt.copy_from_slice(&full[..SALT_LEN]);
    salt
}

/// The unlocked keys: SQLCipher database key + content-key-wrapping key.
/// The intermediate master key is zeroized inside `derive`.
#[derive(ZeroizeOnDrop)]
pub struct KeySet {
    db_key: [u8; KEY_LEN],
    kwk: [u8; KEY_LEN],
}

impl KeySet {
    pub fn derive(password: &str, salt: &[u8; SALT_LEN], params: &KdfParams) -> Result<Self> {
        let argon = argon2::Argon2::new(
            argon2::Algorithm::Argon2id,
            argon2::Version::V0x13,
            argon2::Params::new(params.m_cost, params.t_cost, params.p_cost, Some(KEY_LEN))
                .map_err(|e| anyhow::anyhow!("bad kdf params: {e}"))?,
        );
        let mut mk = [0u8; KEY_LEN];
        argon
            .hash_password_into(password.as_bytes(), salt, &mut mk)
            .map_err(|e| anyhow::anyhow!("argon2: {e}"))?;
        let set = Self {
            db_key: blake3::derive_key(DB_KEY_CONTEXT, &mk),
            kwk: blake3::derive_key(WRAP_KEY_CONTEXT, &mk),
        };
        mk.zeroize();
        Ok(set)
    }

    /// The door secret: what a device must know to be let into the network. A one-way derivation of the master key, so it changes
    /// exactly when the password does, and only a device that has the password can compute it. Symmetric and 256-bit, so quantum
    /// attacks only halve it; the strength that matters is the password's.
    pub fn door(&self) -> [u8; KEY_LEN] {
        blake3::derive_key(DOOR_CONTEXT, &self.kwk)
    }

    /// Raw-key form for `PRAGMA key = "x'…'"` — the password stretching already
    /// happened here; SQLCipher's own KDF must not run again.
    pub fn db_key_hex(&self) -> String {
        data_encoding::HEXLOWER.encode(&self.db_key)
    }

    /// Wrap a content key directly under the password-derived key (the form every capture had before content roots; password proofs
    /// and captures made before a device has any root still use it).
    pub fn wrap(&self, ck: &[u8; KEY_LEN], nonce_base: &[u8; NONCE_BASE_LEN]) -> Result<BlobCrypto> {
        wrap_under(&self.kwk, None, ck, nonce_base)
    }

    /// Recover (content key, nonce base) from an envelope wrapped directly under the password-derived key.
    /// Fails authentication if this device's master password differs from the one the capturing device used — the only cross-device
    /// password check.
    pub fn unwrap(&self, crypto: &BlobCrypto) -> Result<([u8; KEY_LEN], [u8; NONCE_BASE_LEN])> {
        unwrap_under(&self.kwk, crypto)
    }

    /// Wrap a content root under the password-derived key: base64 of `nonce (24) | ciphertext + tag`.
    pub fn wrap_root(&self, root: &[u8; KEY_LEN]) -> Result<String> {
        let key = zeroize::Zeroizing::new(blake3::derive_key(ROOT_WRAP_CONTEXT, &self.kwk));
        let cipher = XChaCha20Poly1305::new((&*key).into());
        let mut nonce = [0u8; WRAP_NONCE_LEN];
        rand::rngs::OsRng.try_fill_bytes(&mut nonce)?;
        let ct = cipher.encrypt(XNonce::from_slice(&nonce), root.as_slice()).map_err(|_| anyhow::anyhow!("wrap content root"))?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&ct);
        Ok(data_encoding::BASE64.encode(&out))
    }

    /// Open what [`Self::wrap_root`] made. Fails for another password.
    pub fn unwrap_root(&self, wrapped: &str) -> Result<[u8; KEY_LEN]> {
        let raw = data_encoding::BASE64.decode(wrapped.as_bytes()).context("content root: base64")?;
        if raw.len() != WRAP_NONCE_LEN + KEY_LEN + TAG_LEN {
            bail!("content root: wrong length");
        }
        let key = zeroize::Zeroizing::new(blake3::derive_key(ROOT_WRAP_CONTEXT, &self.kwk));
        let cipher = XChaCha20Poly1305::new((&*key).into());
        let v = cipher
            .decrypt(XNonce::from_slice(&raw[..WRAP_NONCE_LEN]), &raw[WRAP_NONCE_LEN..])
            .map_err(|_| anyhow::anyhow!("content root won't unwrap — wrong master password?"))?;
        Ok(v.as_slice().try_into().expect("32-byte root"))
    }
}

/// A fresh random content root.
pub fn new_root() -> Result<[u8; KEY_LEN]> {
    let mut r = [0u8; KEY_LEN];
    rand::rngs::OsRng.try_fill_bytes(&mut r)?;
    Ok(r)
}

/// Wrap a content key under a content root (`root_id` names which one, so a reader finds it).
pub fn wrap_under_root(root: &[u8; KEY_LEN], root_id: u64, ck: &[u8; KEY_LEN], nonce_base: &[u8; NONCE_BASE_LEN]) -> Result<BlobCrypto> {
    wrap_under(root, Some(root_id), ck, nonce_base)
}

/// Recover (content key, nonce base) from an envelope wrapped under `root`.
pub fn unwrap_under_root(root: &[u8; KEY_LEN], crypto: &BlobCrypto) -> Result<([u8; KEY_LEN], [u8; NONCE_BASE_LEN])> {
    unwrap_under(root, crypto)
}

fn wrap_under(key: &[u8; KEY_LEN], root: Option<u64>, ck: &[u8; KEY_LEN], nonce_base: &[u8; NONCE_BASE_LEN]) -> Result<BlobCrypto> {
    let cipher = XChaCha20Poly1305::new(key.into());
    let mut nonce = [0u8; WRAP_NONCE_LEN];
    rand::rngs::OsRng.try_fill_bytes(&mut nonce)?;
    let ct = cipher.encrypt(XNonce::from_slice(&nonce), ck.as_slice()).map_err(|_| anyhow::anyhow!("wrap content key"))?;
    let mut wrapped = nonce.to_vec();
    wrapped.extend_from_slice(&ct);
    Ok(BlobCrypto { ck: data_encoding::BASE64.encode(&wrapped), nonce: data_encoding::BASE64.encode(nonce_base), root })
}

fn unwrap_under(key: &[u8; KEY_LEN], crypto: &BlobCrypto) -> Result<([u8; KEY_LEN], [u8; NONCE_BASE_LEN])> {
    let wrapped = data_encoding::BASE64.decode(crypto.ck.as_bytes()).context("blob crypto: ck base64")?;
    if wrapped.len() != WRAP_NONCE_LEN + KEY_LEN + TAG_LEN {
        bail!("blob crypto: wrapped ck has wrong length");
    }
    let cipher = XChaCha20Poly1305::new(key.into());
    let ck_vec = cipher
        .decrypt(XNonce::from_slice(&wrapped[..WRAP_NONCE_LEN]), &wrapped[WRAP_NONCE_LEN..])
        .map_err(|_| anyhow::anyhow!("content key won't unwrap — wrong master password?"))?;
    let ck: [u8; KEY_LEN] = ck_vec.as_slice().try_into().expect("32-byte ck");
    let nb_vec = data_encoding::BASE64.decode(crypto.nonce.as_bytes()).context("blob crypto: nonce base64")?;
    let nonce_base: [u8; NONCE_BASE_LEN] = nb_vec.as_slice().try_into().map_err(|_| anyhow::anyhow!("blob crypto: nonce base has wrong length"))?;
    Ok((ck, nonce_base))
}

impl KeySet {
    /// Seal bytes that stay on this device (a cache of what the journal holds, say) under a key derived from the master password, so
    /// nothing Memorious keeps on disk is readable without it. `context` names what the bytes are (a file name, say) and is
    /// authenticated with them: a file cannot be swapped for another and still open. Format: `1 | nonce (24) | ciphertext + tag`.
    pub fn local_seal(&self, context: &str, plaintext: &[u8]) -> Result<Vec<u8>> {
        let key = zeroize::Zeroizing::new(blake3::derive_key(LOCAL_KEY_CONTEXT, &self.kwk));
        let cipher = XChaCha20Poly1305::new((&*key).into());
        let mut nonce = [0u8; WRAP_NONCE_LEN];
        rand::rngs::OsRng.try_fill_bytes(&mut nonce)?;
        let ct = cipher
            .encrypt(XNonce::from_slice(&nonce), chacha20poly1305::aead::Payload { msg: plaintext, aad: context.as_bytes() })
            .map_err(|_| anyhow::anyhow!("seal local data"))?;
        let mut out = Vec::with_capacity(1 + WRAP_NONCE_LEN + ct.len());
        out.push(LOCAL_FORMAT);
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Open what [`Self::local_seal`] made. Fails for another password, another context, a changed byte or an unknown format.
    pub fn local_open(&self, context: &str, sealed: &[u8]) -> Result<Vec<u8>> {
        if sealed.len() < 1 + WRAP_NONCE_LEN + TAG_LEN || sealed[0] != LOCAL_FORMAT {
            bail!("not a sealed local file");
        }
        let key = zeroize::Zeroizing::new(blake3::derive_key(LOCAL_KEY_CONTEXT, &self.kwk));
        let cipher = XChaCha20Poly1305::new((&*key).into());
        cipher
            .decrypt(
                XNonce::from_slice(&sealed[1..1 + WRAP_NONCE_LEN]),
                chacha20poly1305::aead::Payload { msg: &sealed[1 + WRAP_NONCE_LEN..], aad: context.as_bytes() },
            )
            .map_err(|_| anyhow::anyhow!("local data won't open — another password, or it changed"))
    }
}

impl KeySet {
    /// The two derived keys as bytes (db key then key-wrapping key). Used to hand a rotated network's keys to its members, sealed.
    pub fn to_bytes(&self) -> zeroize::Zeroizing<[u8; 2 * KEY_LEN]> {
        let mut out = [0u8; 2 * KEY_LEN];
        out[..KEY_LEN].copy_from_slice(&self.db_key);
        out[KEY_LEN..].copy_from_slice(&self.kwk);
        zeroize::Zeroizing::new(out)
    }

    pub fn from_bytes(b: &[u8; 2 * KEY_LEN]) -> Self {
        let mut db_key = [0u8; KEY_LEN];
        let mut kwk = [0u8; KEY_LEN];
        db_key.copy_from_slice(&b[..KEY_LEN]);
        kwk.copy_from_slice(&b[KEY_LEN..]);
        Self { db_key, kwk }
    }
}

/// A sealed blob ready for ingest: ciphertext plus the material to wrap.
pub struct Sealed {
    pub ciphertext: Vec<u8>,
    pub ck: [u8; KEY_LEN],
    pub nonce_base: [u8; NONCE_BASE_LEN],
}

impl Drop for Sealed {
    fn drop(&mut self) {
        self.ck.zeroize();
    }
}

fn chunk_nonce(nonce_base: &[u8; NONCE_BASE_LEN], index: u32, is_final: bool) -> [u8; 24] {
    let mut nonce = [0u8; 24];
    nonce[..NONCE_BASE_LEN].copy_from_slice(nonce_base);
    nonce[NONCE_BASE_LEN..NONCE_BASE_LEN + 4].copy_from_slice(&index.to_be_bytes());
    nonce[23] = is_final as u8;
    nonce
}

/// Seal plaintext under a fresh random content key. 64 KiB chunks, each with
/// its own tag; the counter + final-flag nonce (STREAM) makes reordering,
/// truncation, and cross-blob splicing all fail authentication.
pub fn seal(plaintext: &[u8]) -> Result<Sealed> {
    let mut ck = [0u8; KEY_LEN];
    rand::rngs::OsRng.try_fill_bytes(&mut ck)?;
    let mut nonce_base = [0u8; NONCE_BASE_LEN];
    rand::rngs::OsRng.try_fill_bytes(&mut nonce_base)?;

    let cipher = XChaCha20Poly1305::new((&ck).into());
    let n_chunks = plaintext.len().div_ceil(CHUNK_LEN).max(1);
    if n_chunks > u32::MAX as usize {
        bail!("blob too large");
    }
    let mut ciphertext = Vec::with_capacity(plaintext.len() + n_chunks * TAG_LEN);
    for i in 0..n_chunks {
        let chunk = &plaintext[i * CHUNK_LEN..plaintext.len().min((i + 1) * CHUNK_LEN)];
        let nonce = chunk_nonce(&nonce_base, i as u32, i == n_chunks - 1);
        let ct = cipher
            .encrypt(XNonce::from_slice(&nonce), chunk)
            .map_err(|_| anyhow::anyhow!("seal chunk {i}"))?;
        ciphertext.extend_from_slice(&ct);
    }
    Ok(Sealed { ciphertext, ck, nonce_base })
}

/// Decrypt one ciphertext chunk. `index` is the STREAM counter; `is_final`
/// must be set only on the last chunk, or authentication fails.
pub fn open_chunk(
    ciphertext: &[u8],
    ck: &[u8; KEY_LEN],
    nonce_base: &[u8; NONCE_BASE_LEN],
    index: u32,
    is_final: bool,
) -> Result<Vec<u8>> {
    let max = CHUNK_LEN + TAG_LEN;
    if ciphertext.len() < TAG_LEN || ciphertext.len() > max {
        bail!("blob chunk {index} has a bad length");
    }
    if !is_final && ciphertext.len() != max {
        bail!("blob chunk {index} is short");
    }
    let cipher = XChaCha20Poly1305::new(ck.into());
    let nonce = chunk_nonce(nonce_base, index, is_final);
    cipher
        .decrypt(XNonce::from_slice(&nonce), ciphertext)
        .map_err(|_| anyhow::anyhow!("blob chunk {index} fails authentication"))
}

/// Open a sealed blob. Any bit flip, chunk swap, or truncation errors out.
pub fn open(
    ciphertext: &[u8],
    ck: &[u8; KEY_LEN],
    nonce_base: &[u8; NONCE_BASE_LEN],
) -> Result<Vec<u8>> {
    const CT_CHUNK: usize = CHUNK_LEN + TAG_LEN;
    if ciphertext.len() < TAG_LEN {
        bail!("ciphertext shorter than one tag");
    }
    let full = ciphertext.len() / CT_CHUNK;
    let rem = ciphertext.len() % CT_CHUNK;
    if rem > 0 && rem < TAG_LEN {
        bail!("ciphertext has a malformed final chunk");
    }
    let n_chunks = full + (rem > 0) as usize;
    let mut out = Vec::with_capacity(ciphertext.len().saturating_sub(n_chunks * TAG_LEN));
    for i in 0..n_chunks {
        let start = i * CT_CHUNK;
        let end = ciphertext.len().min(start + CT_CHUNK);
        let chunk = open_chunk(
            &ciphertext[start..end],
            ck,
            nonce_base,
            i as u32,
            i + 1 == n_chunks,
        )?;
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_params() -> KdfParams {
        // Keep KDF tests fast; production uses Default.
        KdfParams { m_cost: 8, t_cost: 1, p_cost: 1 }
    }

    #[test]
    fn kdf_is_deterministic_and_input_sensitive() {
        let salt = salt_from_secret(&[9u8; SECRET_LEN]);
        let a = KeySet::derive("hunter2", &salt, &tiny_params()).unwrap();
        let b = KeySet::derive("hunter2", &salt, &tiny_params()).unwrap();
        let c = KeySet::derive("hunter3", &salt, &tiny_params()).unwrap();
        let other_salt = salt_from_secret(&[10u8; SECRET_LEN]);
        let d = KeySet::derive("hunter2", &other_salt, &tiny_params()).unwrap();
        assert_eq!(a.db_key_hex(), b.db_key_hex());
        assert_ne!(a.db_key_hex(), c.db_key_hex());
        assert_ne!(a.db_key_hex(), d.db_key_hex());
        // db key and wrapping key are independent subkeys
        assert_ne!(a.db_key, a.kwk);
    }

    #[test]
    fn seal_open_round_trips_across_chunk_boundaries() {
        for len in [0, 1, 100, CHUNK_LEN - 1, CHUNK_LEN, CHUNK_LEN + 1, 3 * CHUNK_LEN + 500] {
            let plaintext: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
            let sealed = seal(&plaintext).unwrap();
            assert_ne!(sealed.ciphertext, plaintext);
            let expected_ct = plaintext.len() + plaintext.len().div_ceil(CHUNK_LEN).max(1) * TAG_LEN;
            assert_eq!(sealed.ciphertext.len(), expected_ct, "len {len}");
            let back = open(&sealed.ciphertext, &sealed.ck, &sealed.nonce_base).unwrap();
            assert_eq!(back, plaintext, "len {len}");
        }
    }

    #[test]
    fn open_chunk_round_trips_without_the_rest_of_the_blob() {
        let plaintext: Vec<u8> = (0..2 * CHUNK_LEN + 100).map(|i| (i % 251) as u8).collect();
        let sealed = seal(&plaintext).unwrap();
        let n = plaintext.len().div_ceil(CHUNK_LEN);
        const CT: usize = CHUNK_LEN + TAG_LEN;
        let mut got = Vec::new();
        for i in 0..n {
            let end = sealed.ciphertext.len().min((i + 1) * CT);
            let chunk = open_chunk(
                &sealed.ciphertext[i * CT..end],
                &sealed.ck,
                &sealed.nonce_base,
                i as u32,
                i + 1 == n,
            )
            .unwrap();
            got.extend_from_slice(&chunk);
        }
        assert_eq!(got, plaintext);

        // A chunk authenticated as final when it is not, and the reverse.
        assert!(open_chunk(
            &sealed.ciphertext[..CT],
            &sealed.ck,
            &sealed.nonce_base,
            0,
            true,
        )
        .is_err());
        let last = &sealed.ciphertext[(n - 1) * CT..];
        assert!(open_chunk(last, &sealed.ck, &sealed.nonce_base, (n - 1) as u32, false).is_err());
    }

    #[test]
    fn tampering_fails_authentication() {
        let plaintext: Vec<u8> = (0..2 * CHUNK_LEN + 77).map(|i| (i % 256) as u8).collect();
        let sealed = seal(&plaintext).unwrap();
        let (ck, nb) = (&sealed.ck, &sealed.nonce_base);

        // bit flip
        let mut flipped = sealed.ciphertext.clone();
        flipped[10] ^= 1;
        assert!(open(&flipped, ck, nb).is_err());

        // chunk swap (reordering)
        const CT: usize = CHUNK_LEN + TAG_LEN;
        let mut swapped = sealed.ciphertext.clone();
        let (a, rest) = swapped.split_at_mut(CT);
        a.swap_with_slice(&mut rest[..CT]);
        assert!(open(&swapped, ck, nb).is_err());

        // truncation to a clean chunk boundary (final flag catches it)
        assert!(open(&sealed.ciphertext[..CT], ck, nb).is_err());

        // wrong key
        let other = seal(b"x").unwrap();
        assert!(open(&sealed.ciphertext, &other.ck, nb).is_err());
    }

    #[test]
    fn wrap_unwrap_round_trips_and_wrong_password_fails() {
        let salt = salt_from_secret(&[1u8; SECRET_LEN]);
        let keys = KeySet::derive("right", &salt, &tiny_params()).unwrap();
        let sealed = seal(b"media bytes").unwrap();
        let crypto = keys.wrap(&sealed.ck, &sealed.nonce_base).unwrap();
        let (ck, nb) = keys.unwrap(&crypto).unwrap();
        assert_eq!(ck, sealed.ck);
        assert_eq!(nb, sealed.nonce_base);

        let wrong = KeySet::derive("wrong", &salt, &tiny_params()).unwrap();
        let err = wrong.unwrap(&crypto).unwrap_err();
        assert!(err.to_string().contains("wrong master password"));
    }

    #[test]
    fn wrap_is_randomized() {
        let salt = salt_from_secret(&[2u8; SECRET_LEN]);
        let keys = KeySet::derive("pw", &salt, &tiny_params()).unwrap();
        let sealed = seal(b"same").unwrap();
        let a = keys.wrap(&sealed.ck, &sealed.nonce_base).unwrap();
        let b = keys.wrap(&sealed.ck, &sealed.nonce_base).unwrap();
        assert_ne!(a.ck, b.ck, "fresh wrap nonce every time");
    }

    #[test]
    fn local_data_is_sealed_under_the_master_password_and_bound_to_what_it_is() {
        let salt = salt_from_secret(&[9u8; SECRET_LEN]);
        let keys = KeySet::derive("hunter2", &salt, &tiny_params()).unwrap();
        let plain = br#"{"ops":["a stroke"],"cursor":7}"#.to_vec();

        let sealed = keys.local_seal("canvas-ops-2026-W49", &plain).unwrap();
        assert_ne!(&sealed[25..], plain.as_slice(), "the bytes on disk are not the plaintext");
        assert!(!String::from_utf8_lossy(&sealed).contains("stroke"));
        assert_eq!(keys.local_open("canvas-ops-2026-W49", &sealed).unwrap(), plain);

        // a fresh nonce every time
        assert_ne!(sealed, keys.local_seal("canvas-ops-2026-W49", &plain).unwrap());
        // another file's name: refused (a sealed file cannot be swapped for another)
        assert!(keys.local_open("canvas-ops-2026-W48", &sealed).is_err());
        // another master password: refused
        let other = KeySet::derive("hunter3", &salt, &tiny_params()).unwrap();
        assert!(other.local_open("canvas-ops-2026-W49", &sealed).is_err());
        // a changed byte, a truncated file, an unknown format: refused
        let mut bent = sealed.clone();
        *bent.last_mut().unwrap() ^= 1;
        assert!(keys.local_open("canvas-ops-2026-W49", &bent).is_err());
        assert!(keys.local_open("canvas-ops-2026-W49", &sealed[..20]).is_err());
        let mut v2 = sealed.clone();
        v2[0] = 2;
        assert!(keys.local_open("canvas-ops-2026-W49", &v2).is_err());
        // not the same key as anything else derived from the password
        assert_ne!(blake3::derive_key(LOCAL_KEY_CONTEXT, &keys.kwk), keys.kwk);
    }
}

/// Proofs that two devices both hold the door secret, bound to a fresh nonce from each side so a recording of one is useless in the
/// next handshake (and cannot be used to test password guesses offline).
pub mod door_proof {
    use super::{AUTH_ACK_CONTEXT, AUTH_HELLO_CONTEXT, KEY_LEN};

    pub const NONCE_LEN: usize = 16;

    fn mac(context: &[u8], door: &[u8; KEY_LEN], initiator: &[u8; NONCE_LEN], responder: &[u8; NONCE_LEN]) -> [u8; 32] {
        let mut h = blake3::Hasher::new_keyed(door);
        h.update(context);
        h.update(initiator);
        h.update(responder);
        *h.finalize().as_bytes()
    }

    /// What the initiator sends in `Hello`.
    pub fn hello(door: &[u8; KEY_LEN], initiator: &[u8; NONCE_LEN], responder: &[u8; NONCE_LEN]) -> [u8; 32] {
        mac(AUTH_HELLO_CONTEXT, door, initiator, responder)
    }

    /// What the responder sends in `HelloAck`, so the initiator knows the other end holds the door too.
    pub fn ack(door: &[u8; KEY_LEN], initiator: &[u8; NONCE_LEN], responder: &[u8; NONCE_LEN]) -> [u8; 32] {
        mac(AUTH_ACK_CONTEXT, door, initiator, responder)
    }

    /// Constant-time comparison.
    pub fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
        blake3::Hash::from_bytes(*a) == blake3::Hash::from_bytes(*b)
    }

    pub fn nonce() -> [u8; NONCE_LEN] {
        use rand::TryRngCore;
        let mut n = [0u8; NONCE_LEN];
        rand::rngs::OsRng.try_fill_bytes(&mut n).expect("os randomness");
        n
    }
}

/// A fresh 256-bit random token, base64url without padding (agent keys, OAuth tokens, codes).
pub fn random_token() -> String {
    use rand::RngCore;
    let mut b = [0u8; 32];
    rand::rng().fill_bytes(&mut b);
    data_encoding::BASE64URL_NOPAD.encode(&b)
}
