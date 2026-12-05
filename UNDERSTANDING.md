# Infinite Journal v2 — Shared Understanding

> **Naming (2026-08-11):** the product is now called **Memorious** (memorious.app).
> This founding document predates the name and is kept as written.

Agreed 2026-08-10 (grilling session). This is the founding document: what we're building and every
decision made, with the reasoning that mattered. Supersedes v1 idioms — read v1
(`~/projects/infinite-journal`) for history, not for design.

## What it is

A brutally minimalist, append-only capture device for **text, audio, and photos**. Local-first:
every app owns its full data and works offline. Peers sync directly with each other over
**Iroh** — no central server required. There is a server, but it is *just another peer* that
happens to be always on.

## Components (one core, three shells + web)

- **`crates/core`** — shared Rust crate holding the whole engine: event log, storage, sync
  protocol, enrichment scheduling. All the hard parts live here, once.
- **iPhone app** — native SwiftUI, calling the core via UniFFI-generated Swift bindings.
  Chosen over Tauri-iOS because capture ergonomics (camera, mic, share sheet) matter most on
  the phone.
- **Desktop app** — native OS shells embedding the Rust core: GTK 4/libadwaita on Linux.
  macOS and Windows retain the Tauri shell until their native replacements are built.
- **Server peer** — the core running headless behind a small **axum** HTTP server. Always on:
  acts as backup, rendezvous point, browser gateway, and enrichment sweeper. No PocketBase.
- **Web client** — browsers can't speak Iroh, so the browser is a thin client of the server
  peer over plain HTTP/JSON.
- **Web UI** — one React + Vite codebase used by the browser and the remaining Tauri
  shells; a thin adapter layer switches between Tauri commands and HTTP calls.

Monorepo layout: Rust workspace (`crates/core`, `apps/server`, `apps/desktop`) plus `apps/web`
(React) and `apps/ios` (Xcode project + generated bindings).

## Data model

A **flat stream of events**. No conversations, no chunks, no stored grouping, no captions,
no tags, no digest/handled/inbox states. Any grouping (day headers, photo runs) is derived at
render time.

Event envelope: `event_id`, `device_id`, `seq` (per-device), `recorded_at`, `kind`, payload.

Event kinds:
- **capture** — text (inline), audio, or photo. Media payloads are BLAKE3 hash references into
  the blob store. Optional `will_enrich` flag (see Enrichment).
- **redact** — references an earlier entry; trash semantics: hidden everywhere, recoverable,
  media blob eventually garbage-collected. History is never rewritten, only struck through.
- **token-set** — sets the browser passcode (stores a **hash**, never the live secret).
  Exactly one passcode is active: latest event wins; concurrent offline sets resolved by log
  ordering (timestamp, device-id tiebreak). No revoke — only replace.
- **annotation** — transcription or OCR text referencing a media entry (see Enrichment).
  An annotation may instead target a **device id** (`dev-…` prefix keeps the namespaces
  apart): that is a device's editable friendly name, latest wins, synced like everything
  else — device naming without a fifth event kind (2026-08-12).

## Sync (DIY, no iroh-docs)

We deliberately skip iroh-docs (community-maintained, user doesn't want the dependency) and
build a tiny custom protocol on iroh connections:

1. Peers exchange per-device heads (version vectors: "latest seq I have per device").
2. Each sends the other its missing events.
3. Media blobs fetched via **iroh-blobs** (content-addressed).

Merging is a union of append-only logs — no conflicts exist by construction.

**Pairing & trust:** a journal is born on one device. Adding a device = showing a QR/ticket on
an existing device; the ticket carries the journal's shared secret + peer addresses. Possession
of the secret *is* identity. No accounts, no users table, anywhere.

**Relays:** config carries a relay list — n0's public relays **plus** a self-hosted iroh-relay
on our server (small Rust binary, needs domain + TLS) as fallback. Each device stores its own
network config in journal meta (2026-08-12): relay mode (n0 default / custom list / disabled)
and whether the peer publishes to the public address lookup (DNS/pkarr). Local, never syncs,
applied when the peer's endpoint spawns — i.e. on restart.

**iOS reality:** foreground sync only (on open / while active). No background-sync heroics in v1.

**Sync status UX:** every app has a status screen listing each known peer, last successful
sync, and whether it's missing anything we hold — plus a badge when this device has undelivered
local entries. Honest caveat: a peer's status is only as fresh as our last contact with it.
Peers also carry (2026-08-12): the device id ↔ endpoint id mapping and friendly name, how the
pair first met (who dialed whom), and — while the endpoint still holds a live path — the
transport in use (direct LAN / direct internet / public relay). The status screen additionally
shows journal stats (entry count, first→latest entry dates, disk usage of database and media
store) and the network config knobs above.
**Holdings (2026-09-09):** every handshake already carries per-device heads (version vectors
— the TCP-style "what I have acked"); the engine now *keeps* them per peer (`peer_heads:`
meta = the heads both sides converged on) and adds a media tally to Hello/HelloAck
(`MediaHeld`: referenced / held / evictable / bytes / policy, optional on the wire for old
peers; `peer_media:` meta). Status therefore says "peer holds x of y events, media a of b",
with a peer counted as *behind* when its last-seen heads fall short of ours or it lacks
media its own retention policy doesn't excuse. The health light is yellow while any known
required peer is behind and green only when every required peer holds everything. Peers are
required by default; a device can mark a peer optional (a laptop that is often off) so it never
turns the light red or yellow — a local, unsynced preference of that device, and with no required
peer there is nothing to be late to, so the light is green. Caveats stay: numbers are
as of the last handshake (the media tally predates that handshake's blob fetch), and heads
say a peer *received* events, not that its disk is intact.

## Browser auth

Single bearer passcode, generated on any trusted peer → appended as a token-set event → syncs
to the server peer, which validates browser requests against the hash. Browser stores the
token in localStorage/cookie. No sessions, no email, no users.

## MCP endpoint (decided 2026-10-20)

The server peer exposes `POST /mcp` (MCP streamable HTTP, JSON responses) for AI agents.
Tools: `add_entry` (text capture only), `search`, `recent`. No redact/delete/media — an
agent can add and read, nothing more. Still **no accounts**: the server is a single-owner
OAuth 2.1 authorization server (dynamic client registration, PKCE S256 only, public
clients). The consent page's only credential is the browser passcode. Tokens and registered
clients are local `meta` rows (hashed, never synced). Every token is bound to the passcode
hash active at issue time, so changing the passcode — on any peer — signs all MCP clients
out. MCP tokens never open `/api`, and the raw passcode is never an MCP credential.
Public URL comes from `MEMORIOUS_PUBLIC_URL` or the proxy's forwarded headers.

## MCP over QUIC (decided 2026-11-03)

Every node (server, desktop, phone) answers the same three MCP tools on its iroh endpoint,
ALPN `memorious/mcp/1`, so a chat client can use any peer that is online. The tool surface
lives once, in `crates/core/src/mcp.rs`; the server's HTTP `/mcp` and the QUIC transport are
two thin carriers of it. No chat client speaks MCP over QUIC, so `memorious mcp-bridge
<agent-ticket>` is a stdio MCP server that dials the peer; a peer that is off yields a
JSON-RPC error, never a hang.

Auth is a separate **agent key**, not the journal secret: minted per bridge, shown once
inside an `memorious-mcp-…` ticket (key + dial address), stored only as a blake3 hash in local
`meta` (never synced, never an event), revocable, and re-checked on every request so revoking
cuts off live sessions. It opens the three tools and nothing else — no sync, no blobs, no
`/api`. Minting and revoking is a peer-local act (server: authed `/api/agents`). Keys are
per node: a ticket reaches the node that minted it. A phone answers only while its app is
running.

## Local daemon mode (decided 2026-11-04)

A desktop may offer **Run in the background**. This is a process handoff, not a
second local peer: the desktop first closes its embedded node, then the bundled
`memorious daemon` takes exclusive ownership of the exact same journal directory,
device identity, and sync endpoint. The desktop becomes a local client over an
owner-only Unix socket. Turning the option off stops the daemon before the desktop
reopens that same directory directly. The lock makes both owners impossible at once.

The CLI can either own a journal directly or be a local daemon client. **Push-to-talk
is an optional desktop feature, available only while Run in the background is on.**
The desktop configures and bundles its platform capture worker; the background daemon
starts it and owns its lifetime. The worker is a daemon client only: it submits text
plus the canonical `recorded_at` time and never receives the journal password, pairing
ticket, journal token, or read API. Recording, local spooling, transcription, and
cleanup remain in that worker; neither the CLI nor the daemon captures audio. It is
not offered in embedded mode: a closed desktop must not silently lose a held-to-talk
capture, and keeping the journal owner singular is the point of the handoff. The local
protocol is versioned, deliberately narrow, and a convenience boundary between the
owner's own processes—not a new account or authorization model.

## Media

Exactly one stored format per type, chosen for native-iOS-capture + universal playback:
- Audio: **AAC in m4a**.
- Photos: **JPEG**, normalized on capture. No originals kept.

## Audio kinds and media retention (decided 2026-08-23)

An audio capture is one of two things, decided **at capture** and carried on the payload
(`audio_kind`, absent = `voice` so older events and peers stay valid):

- **voice** — a dictated note. The transcript is the record; the audio was only the means.
  Captured through the platform's speech pipeline (AGC, noise suppression, headset mic).
- **music** — a recording. The audio *is* the record. Captured clean (voice processing off,
  stereo where available, music bitrate — still AAC/m4a), **never transcribed, never
  evicted**.

This is not a tag: it is a property of the recording like photo-vs-audio, immutable once
captured. There is no reclassification.

**Retention is cache eviction, not deletion.** The log is never touched. A device may drop
the *bytes* of a blob it can always fetch again from a peer that still holds them. Eligibility
is **derived** from facts in the log plus a **per-device policy** stored in that device's
local meta — nothing is marked, nothing is synced, no fifth event kind. Two rules:

1. Transcribed voice audio (non-empty winning annotation), after a per-device window
   counted from *local receipt* of the transcript (same reasoning as enrichment's grace).
2. Media of redacted entries, after a window counted from local receipt of the redaction.

Photos, video, music, untranscribed or silently-transcribed voice: kept unconditionally.
Shipped defaults are asymmetric: **phones evict** (7 days / 30 days), **the always-on
server keeps everything** — so a pruned phone is always recoverable, and "latest annotation
wins, re-run a better model next year" still holds somewhere. Turning eviction on at the
last peer holding a blob is a deliberate choice to make the transcript the only record.

The single executable statement of all of this — rules, policy, defaults, and the tests
that are the contract — is **`crates/core/src/retention.rs`**. Every face calls it; none
re-implements it.

## Storage (per peer)

- **SQLite** — the event log (canonical), indexes, and **FTS5** full-text search over entry
  text + annotations. FTS is derived, local, rebuildable, never syncs. Enabled from day one.
- **iroh-blobs fs store** — media blobs by hash.
- **Derived markdown export** — a one-way year/month/day file tree any peer can mirror to
  disk. Considered as *the* storage and rejected: day files are mutable aggregates that fight
  log-union sync. Canonical stays the log; the tree is an export.

QMD (tobi/qmd hybrid search) was first **rejected**, then **adopted in spirit 2026-10-20**
as a native Rust port (not the Node tool): BM25 from FTS5 fused (Reciprocal Rank Fusion) with
vector similarity. Vectors live in a derived `embeddings` table inside the encrypted DB —
local, rebuildable, never synced, keyed by model name. The embedder is a trait; the real one
(BGE-small, ONNX, `embeddings` cargo feature) is **per-peer opt-in** (`MEMORIOUS_EMBEDDINGS=on`).
A peer without it, or whose embedder fails, has plain keyword search — never an error. No LLM
re-ranking, no query expansion (minimalism).

## Enrichment (transcription + OCR)

Enrichment results are just **annotation events** — they sync like everything else. The
coordination dance (agreed in detail):

1. **Capture always syncs immediately.** Enrichment never delays or holds data.
2. The capturing device may set a `will_enrich` flag on the capture event ("I intend to
   enrich this"). Peers that see the flag hold off. A peer that knows it can't/won't enrich
   (low battery, no model) simply omits the flag.
3. **Grace period measured from local receipt time** (~15 min), *not* capture time —
   otherwise an entry captured offline for a day arrives pre-expired and everyone piles on.
   After the grace period, any capable peer may enrich (in practice, the server sweeps).
4. Races produce duplicate annotations; harmless. **Latest annotation wins** (tie-break:
   event id). Latest-wins chosen deliberately: it makes upgrades free — re-run a better model
   next year, or append a manual correction, and it wins just by being newer.

Server enrichment stack: whisper for audio, an OCR pass for images.

## Reading UX

Reverse-chronological infinite stream. Derived day/time headers. **Polaroid fan-out kept from
v1** for runs of consecutive photos (compresses multiple images on the timeline). Audio as a
simple play row with duration. Full-screen photo on tap. Trash view for redacted entries.
Search box everywhere (FTS). Nothing else.

## Import

One-off tool that replays a v1 export (v1's `/api/export`) as events into a fresh v2 journal,
timestamps preserved. Mostly for testing with real data.

## Milestones

1. **Core** — event log, SQLite + blob storage, two peers syncing over Iroh; proven with a
   CLI harness.
2. **Server + web** — axum peer serving the React client; capture all three types from the
   browser; bearer-token auth.
3. **Desktop** — Tauri 2 wrapping the shared UI.
4. **iPhone** — SwiftUI + UniFFI bindings.
5. **Enrichment + search** — annotations, whisper/OCR sweeper on server, FTS UI.
6. **Import + export** — v1 import tool; derived markdown tree.

Each milestone leaves something working end to end.

## Encryption at rest (decided 2026-08-11)

**Threat model:** an attacker with read access to the disk (stolen laptop, shared machine,
server box image) learns nothing useful from the SQLite database, the blob store, or any
sidecar file. In-memory attacks while an app runs are out of scope.

### Key hierarchy

One **master password per journal**, shared by all paired devices (they must all derive the
same keys to read each other's media). It is entered once per device and cached in the OS
keychain where one exists (iOS/macOS); the headless server takes it from the environment.
The password does **not** travel in the pairing ticket — a ticket grants sync/replication,
the password grants reading. A photographed QR no longer exposes journal contents.

```
master password ──Argon2id(salt, params from keys.json)──▶ master key MK   (never on disk)
    ├── blake3 derive_key("memorious db key v1")   ──▶ SQLCipher database key
    └── blake3 derive_key("memorious wrap key v1") ──▶ key-wrapping key (KWK)
per blob: fresh random 32-byte content key (CK), wrapped by KWK into the capture event
```

- The Argon2id **salt is derived from the journal secret** (blake3 `derive_key`), so every
  peer computes identical keys with no coordination; it is copied into a plaintext
  `keys.json` in the journal root (with the KDF parameters) because the secret itself lives
  inside the encrypted database and must not be needed before unlock. The salt is not
  sensitive.
- **The manifest is the event log.** The proposal's external `manifest.enc` is redundant
  here: capture events already sync to every peer and now sit inside an encrypted database,
  so the wrapped CK + nonce base ride in the media payload (`Payload::Photo/Audio`). One
  sync mechanism, no second source of truth.
- **Rotating the password (decided 2026-09-16).** The salt is a function of the journal
  secret, not the password, so `keys.json` never changes. On the device where the owner
  types the new password, `Journal::rotate_master_password` derives a new MK/KWK, appends one
  `key_rewrap` infra event (`EventKind::Infra`, see "Infra events" below) per existing capture
  — its CK unwrapped under the old KWK, rewrapped under the new one — then re-keys the local
  SQLCipher database live (`PRAGMA rekey`, no dump/reload) and republishes the password proof
  under the new key. Blobs still never need re-encryption; only the wrap moves, and only via a
  new event (an Event is immutable — the original capture's envelope is never touched).
  Every *other* device keeps working on the old password until told the new one out-of-band
  (same trust boundary as the password itself: never in a ticket) and calls
  `Journal::adopt_master_password`, which verifies the candidate against the rotating device's
  proof, then re-keys and swaps locally. Reading a blob tries every envelope a capture has ever
  had — original, then each rewrap, newest first — for the one that unwraps under whatever key
  *this* device currently holds, so a peer that hasn't adopted yet keeps reading old media
  exactly as before; nothing breaks by lagging.

### Sealed sync payloads (decided 2026-12-05)

Rotating the password means: "from now on, what I write is encrypted differently, to protect it
from a device still on the old password." Key rewrap (above) only covered media; text and every
other payload crossed sync in the clear, so a device on the old password kept seeing new entries.
This closes that gap. It is a *content* guarantee, not revocation: a device on the old password is
still a peer and keeps syncing; cutting a device off is rotating the network keys, a separate matter.

- **Seal at the sync boundary, not in storage.** On egress each event's payload is sealed
  (XChaCha20-Poly1305) under the sender's current *epoch key*, a blake3 subkey of the master key
  (context `payload-seal`). On ingest a device that holds the epoch key opens it and stores the
  plaintext event in SQLCipher exactly as today. Nothing is stored sealed in the event log's own
  tables, so every read path (stream, search, enrichment, trash, annotations, FFI) is unchanged.
- **Per event, not per batch.** Sync is set-difference over individual events; a batch blob could
  not be split again when forwarding. The envelope stays in the clear — `event_id`, `device_id`,
  `seq`, `recorded_at`, `kind`, plus `epoch` (a short blake3 id of the epoch key, not the key) —
  the metadata a peer needs to hold, count, dedupe and forward. The payload (and `payload_extra`,
  `will_enrich`) are inside the seal. The seal's AAD is the envelope, so a payload cannot be
  moved onto another event. `Payload::Sealed { epoch, nonce, ct }` is the wire form only.
- **Stale devices park, they do not drop.** A device with no key for `epoch` stores the event in a
  side table (`sealed_events`: envelope + sealed bytes, opaque), counts it, serves it onward to
  other peers verbatim, and reports `sealed_waiting` in status ("N entries waiting for the new
  password"). When it adopts the new password (`adopt_master_password`), it opens the parked events
  and ingests them in place; no re-sync. Event ids and seq numbers advance as normal so heads
  and sync health stay truthful.
- **Forwarding.** An event ingested in plaintext is re-sealed under the forwarder's *current* epoch
  when sent on. A parked event is forwarded in its original sealed form, so a device never needs
  a key to relay.
- **Epoch key chain.** Rotation appends one `epoch_chain` infra event: all previous epoch keys,
  wrapped under the new epoch's KWK. A device that missed A→B→C adopts C and can then open
  events sealed under A or B. Each epoch key is itself derivable only from that epoch's password,
  so the chain is as strong as the newest password. A device that rotated keeps its old epoch
  keys in memory only for the session and in the chain event on disk.
- **Old data is not retracted.** Events the old-password device already holds stay readable there;
  nothing before the rotation is re-sealed. The claim is exactly: *content written after a
  rotation is unreadable to a device that lacks the new password.* Metadata (who, when, kind, sizes)
  is visible to every peer by design.
- **Wire & compatibility: still ALPN `memorious/sync/1`.** Owner is the only user and upgrades every
  client himself, so no bump and no mixed-fleet tolerance: every peer must run a build that
  understands `Sealed`. An older build would store a `Sealed` event via the `Unknown` fallback and
  show nothing. Journals already on disk need no migration (stored events are plaintext as before).
- **Always sealed, from the first sync.** The ticket grants replication, the password grants
  reading (see the pairing-ticket note); a ticket-only device must therefore never see payloads
  in the clear. The password a journal is created with is epoch 0; every egress is sealed, and an
  unsealed payload arriving from a peer is a protocol error, not a legacy case. A rotation just
  starts the next epoch.
- **Authenticity.** Sealing is AEAD, so a peer without the epoch key can neither read nor forge a
  payload that opens under it. It does not hide *that* an event exists.
- **Not in scope:** sealing the blob transport (blobs are already ciphertext), the web/server face
  (follows the engine after App Review), and the network-key rotation / peer revocation.

## Infra events (decided 2026-09-16)

`EventKind::Infra` is a deliberate, one-time exception to "the four event kinds, no more
without a fight" (`AGENTS.md`): an open-world envelope, `{infra_kind, target, data}`, for
peer/security/ops plumbing — a device join, a master-password key rewrap, a future upgrade
notice. Adding a new fact is a new `infra_kind` string, never a new wire/schema change.

This only works because unrecognized `kind`/payload `type` strings decode losslessly instead
of failing: `EventKind`/`Payload` have custom (de)serialization with an `Unknown` fallback that
keeps the entire original JSON verbatim, so a peer that predates a given `infra_kind` — or, if
it ever comes to that, a whole new `EventKind` — still stores, syncs, and forwards it byte for
byte; it just doesn't act on it (`crates/core/src/event.rs`). That guarantee needed one
coordinated rollout to land (every peer on a build that understands `Unknown` before the first
event of an unrecognized shape crosses the wire) — the last such rollout this event log should
ever need.

The "future upgrade notice" case is real as of 2026-09-17: every face announces its running
version as a `version_seen` infra event on launch (`Journal::ensure_version_seen`), and
`Journal::newer_version_available` compares them so an older peer's Peers page can say so. No
wire change needed to add it — the payoff `EventKind::Infra` was built for.

### SQLite: SQLCipher (community edition)

`rusqlite` with `bundled-sqlcipher-vendored-openssl`; the database key is applied with
`PRAGMA key = "x'…'"` (raw-key form — we already did the password stretching; SQLCipher's
own KDF would just re-stretch). FTS5 works unchanged — the whole file, FTS index included,
is encrypted. Wrong password surfaces as SQLCipher's "file is not a database" and is
reported as such.

### Blobs: encrypt at ingest, ciphertext is the identity

All encryption happens **before** `add_bytes`: the iroh-blobs store only ever contains
ciphertext, and the BLAKE3 hash / outboard / sync identity are of the ciphertext. No
store-level shim, nothing to leak. Peers exchange ciphertext blobs as before; the wrapped
CK arrives with the capture event.

Format (all media): plaintext split into 64 KiB chunks, each sealed with
XChaCha20-Poly1305; nonce = 19-byte random base ‖ 4-byte big-endian chunk counter ‖ 1-byte
final flag (the STREAM construction — reordering, truncation, and cross-blob splicing all
fail authentication). `size` in the payload stays the plaintext length.

### Master-password proof (added 2026-09-12)

The ticket authorizes *replication*; the password authorizes *reading media*. Until
2026-09-12 the only cross-device password check was unwrapping a media key from the log,
so a journal with no media yet accepted **any** password on join (an iPad "got through"
with a rubbish one) — and that device's own captures were then wrapped under keys no other
device could open. Now the creator publishes a **proof**: a throwaway CK wrapped exactly
like a media key, carried as an annotation on the reserved target
`journal:password-proof` (replicates like device names; older peers ignore it, latest
wins). `Journal::init` writes it; `Node::pair_from_ticket` requires `prove_password()`
(proof, else another device's media key) to succeed and **fails closed** on a legacy
journal that has neither ("open it once on the device that created it"); `Journal::open`
verifies the proof on every open (a device that joined with the wrong password is refused
once the proof arrives — the iPhone/iPad unlock screen offers "reset this device") and,
for legacy journals, publishes it when this device can vouch (it created the journal, or
it unwrapped another device's media). Offline brute force against the proof is no easier
than against any wrapped media key (Argon2id in front of both).

### Faces

- **CLI**: `--password`, `MEMORIOUS_PASSWORD`, or interactive prompt.
- **Server**: `MEMORIOUS_PASSWORD` env var, required. Browser flow unchanged — the server
  holds the keys and serves decrypted media over the existing passcode-authed API.
- **Desktop**: unlock screen on first launch; password cached in the OS keychain.
- **iPhone**: unlock/setup screens; password cached in the iOS Keychain.
- **Enrichment** shells out via temp files: 0700 tempdirs, plaintext zero-overwritten
  best-effort before deletion.

### Migration & compatibility

Encrypted journals are the only kind the engine opens (single code path; a journal without
`keys.json` gets a pointed error). (`memorious migrate-encrypt`, which rebuilt a plaintext journal
in place — same journal secret, device id, endpoint key, event ids/seqs/timestamps;
media re-encrypted under fresh CKs (new blob hashes, payloads rewritten) — leaving the old
directory beside it as a backup, was removed 2026-12-05 once every owner journal was encrypted. Peers re-paired fresh, exactly like the protocol rename.)
Sync ALPN bumps to `memorious/sync/1`; media payloads carry the crypto fields, so old and
new builds don't interoperate (deliberate, all peers are owner-controlled).

## Native desktop shells (decided 2026-11-11)

Desktop UI follows each operating system’s native toolkit. Linux is implemented first,
with GTK 4 and libadwaita in `apps/desktop/linux`; the Rust engine remains the shared
source of storage, encryption, sync, search, and media normalization. The Linux shell
embeds its own node, uses the existing `app.memorious/journal` data directory, and
keeps blocking work off the GTK main thread. The web client remains a browser client.
The existing Tauri shell remains available for macOS and Windows during the transition.

## Desktop transcription providers (decided 2026-11-11)

Desktop dictation and voice-file enrichment can run locally or through a remote
transcription API. Local is multilingual Whisper Small, full precision, with its
complete model below 500 MB. Model downloads are explicit and integrity checked;
weights are a per-device cache, never journal events or synced media. The selected
provider and optional language hint are local settings. Existing configurations
retain remote transcription; new configurations default to local. Local mode must
never send speech or transcripts to a remote cleanup service, or fall back to one
when a model is missing. Pending PTT captures remain queued after a failure.
Voice-file captures sync before transcription; their results are annotation events.
Music remains excluded by the core retention/enrichment policy.


## Background peer sync (decided 2026-11-11)

The local journal daemon syncs all remembered peers at startup and then starts
another round one minute after each round finishes. Local captures also trigger
an immediate best-effort push. Periodic rounds pull changes even when this device
has no new captures; unreachable peers are retried on the next round.
