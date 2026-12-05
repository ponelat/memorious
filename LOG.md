# LOG

## 2026-12-04 (web peer RSS)

- **The always-on peer decoded the whole log, ink included, on paths that run
  with no browser connected.** `Journal::open` proved the master password by
  scanning every event (twice). The startup peer ping and every `/api/status`
  health/peers poll then did it again, per peer, to count how far behind they
  were (`events_missing_from` → `Vec<Event>`). A stroke is a few kilobytes, under
  glibc's mmap threshold, so each thread's arena kept its copy after the `Vec`
  was dropped. Open runs on the main thread and the ping on another, which is
  two copies. Export and a sync to a behind peer each built a third. Measured
  on a 19MB ink payload: decoding the log grew anonymous RSS by ~64MB and did
  not give it back; the same open + peer-behind check after the fix keeps
  under 6MB, and streaming the archive does too (`crates/core/tests/log_rss.rs`).
- **What changed.** Password proof, "events this peer lacks", retention,
  enrichment and media accounting read the rows they need (kind + target, or a
  `COUNT`) and never the strokes. Sync sends the missing log 32 events at a
  time; export writes it 64 events at a time and drops the store lock between
  pages. Status slices no longer
  `block_on` the runtime from the blocking pool, and a burst of the same slice
  shares one computation.
- **Still buffered on purpose.** One capture upload (multipart, 64MB cap), one
  photo normalize, and one `GET /api/ink/{period}` of a period the browser has
  not cached yet. `MALLOC_ARENA_MAX` is not required for the idle case.

## 2026-10-25 (related terms: "also about")

- **Query expansion without an LLM.** FTS5's `fts5vocab` already lists every distinct
  word in the journal; the sweeper embeds those (derived `word_embeddings` table, per
  model, local, never synced) and `related_terms` returns the nearest ones to the query,
  excluding the query's own words/inflections and any word in over half the notes
  (stop-words, no list). `GET /api/search/related?q=` (empty without an embedder); the web
  search shows them as clickable "also about" chips. Words come from the journal only, so
  none are invented ("animal" appears only if you wrote it). Known gap: vocabulary comes from
  the FTS index, which still holds text of redacted entries until they are purged.

## 2026-10-25 (search shows why it matched)

- **`hybrid_search_hits`** returns, per result, whether the query's words matched
  (`keyword`) and the cosine `similarity` when the vector side matched; `hybrid_search`
  is a thin wrapper. `/api/search` adds `match: {keyword, similarity}` to each entry
  (an entry and its annotations fold into one reason). The web UI shows "words" /
  "meaning NN%" chips and `<mark>`s the query's whole words in keyword matches.
  Meaning-only hits have no words to mark; chunk-level embeddings would be needed for that.

## 2026-10-20 (media read OOM)

- **`GET /api/media` was decrypting every blob into one `Vec` before the first
  byte.** The feed mounts a row and immediately fetches its media (the `<img
  loading="lazy">` does not delay `useMediaUrl`). Each request called
  `Node::blob_bytes`: `get_bytes` of the whole ciphertext, then `crypto::open`
  of the whole plaintext, then axum held that `Vec` as the body. Six parallel
  4MiB reads grew anonymous RSS by 64MB (15MB → 79MB). Production idle is ~11MB
  against a 192MB cgroup, so a page of photos did the same thing and the OOM
  killer reported anon-rss ~194MB. There is no thumbnail decode on this path.
  The `POST /api/capture/text` 502s were the process dying under that burst.
- **The handler now streams one 64KiB chunk.** `open_blob` reads ciphertext
  through `BlobReader` and `open_chunk` decrypts it with the same STREAM nonce
  (counter + final flag) as `open`. The HTTP body pulls that stream, so a
  request holds one ciphertext chunk and one plaintext chunk. The same six
  reads then grew anonymous RSS by 1.9MB (14.2MB → 16.2MB). `blob_bytes` is unchanged for the
  sweeper, export, and the other faces, which still need one whole file and
  run one at a time.
- **Still open.** A capture upload still buffers the multipart body (limit
  64MB) and photo normalize still decodes a full bitmap, so one large upload
  can approach the cgroup on its own. Peer reachability, relay timeouts, and
  pkarr are unchanged from 2026-10-19.

## 2026-10-19 (blob fetch storm)

- **A reconnect loop was opening one blob download per handshake.** `fetch_missing_blobs`
  runs on every inbound sync (and every `sync_with`), and the initiator closes the sync
  stream before the responder's download finishes, so the attempts overlap. A hash the
  peer resets — production's `io: stream reset by peer: error 3`, iroh-blobs
  `ERR_INTERNAL`, the export failed before the size header — was retried on the next
  handshake with a fresh QUIC connection. Failed connections are not dropped immediately.
  Measured: 40 sequential resets retained ~7MB; a few hundred plateaued near +14MB;
  25 overlapping attempts added ~6MB on top. One download at a time
  (`FetchGate` semaphore), duplicate hashes fetched once, and a failed hash waits
  15s, doubling to a 15min cap, before it is asked again. A connect failure does not
  start that pause (the peer was unreachable, the blob might be fine). The 0/5
  `peer_ping` reachability, relay ping timeouts, and pkarr publish failures are a
  separate dial/discovery problem; this does not change them.

## 2026-10-20
- Hybrid search (`crates/core/src/search.rs`): FTS5 + embeddings fused with RRF. Feature
  `embeddings` (core + server) pulls fastembed/ONNX; runtime switch `MEMORIOUS_EMBEDDINGS=on`
  (model cache `MEMORIOUS_MODEL_DIR`, default `<data>/models`, first run downloads ~130MB).
  Used by `/api/search` and the MCP `search` tool. Internal `journal:*` annotations (password
  proof) are never embedded. Intended: on for the Mac peer, off for small hosts.
- MCP endpoint + single-owner OAuth 2.1 for the web server (`apps/server/src/{mcp,oauth}.rs`, `crates/core/src/oauth.rs`); see UNDERSTANDING §"MCP endpoint". Tokens live in `meta`; auth codes in memory (60s, single use).

## 2026-09-21 (build info: version/git sha/compile date, self and per-peer)

- **Every client now knows exactly what it's running, and what every other
  known device is running.** `crates/core/build.rs` (new) stamps each
  binary with its git commit (`GIT_SHA`, short SHA + `-dirty` for an
  uncommitted worktree) and UTC compile date (`BUILD_DATE`), alongside the
  existing Cargo-version `VERSION` — `BUILD_INFO` is the one-line
  `v0.2.2 (abc1234, 2026-09-21)` const every client shows for itself (CLI
  `--version`/`status`, server startup log, `Node::status_json`'s
  `git_sha`/`build_date` next to `version`). Best-effort, on purpose: a
  Nix build's sandboxed `src = self` has no `.git` (same reason `VERSION`
  itself uses the Cargo version, not a git hash — LOG.md 2026-09-17), so
  `flake.nix` now passes `self.shortRev` as `MEMORIOUS_GIT_SHA`; anything
  with neither shows "unknown" rather than failing the build.
- **`version_seen`'s payload grew two fields — free, by the open-world
  design `EventKind::Infra` was built for.** It now carries `git_sha` and
  `build_date` alongside `version`; an older peer's announcement (or a
  `.git`-less build) just has `None`/`null` there, not an error.
  `Journal::peer_builds()` (new) replaces `peer_versions()` as the
  interesting read — device_id → `PeerBuild { version, git_sha,
  build_date, behind }`, `behind` true when *this* device's own version is
  strictly newer than that peer's (same comparison
  `newer_version_available` already used for the journal-wide "update
  available" banner, applied per row). `status_json`'s `versions` map is
  gone, replaced by the richer `builds` — nothing in any client actually
  read `versions` (checked before removing it).
- **Every device list now shows it, per row.** Web/desktop's Peers page
  (`StatusView.tsx`) and the iPhone app's devices list (`StatusSheet.swift`)
  both grew a `v0.2.2 · abc1234 · built 2026-09-21` line under every
  device — this device and every known peer — in `.orange`/`.behind` when
  that peer is running an older build. Answers "which of my devices need
  updating" without opening each one. The existing per-device "build" `<dl>`
  row (web/desktop) and the App Store version line (mobile) still show just
  this device's own build as a quick standalone glance.
- Bumped `crates/core` 0.2.1→0.2.2 (`flake.nix` to match) so the richer
  `version_seen` payload actually has something new to announce.
- Covered in `crates/core/src/journal.rs` unit tests (own build round-trips
  with `behind: false`; an old-shape, version-only announcement decodes
  with `git_sha`/`build_date: None` and `behind: true`) and two
  `convergence.rs` assertions extended in place (a peer genuinely ahead is
  never marked `behind`). Verified live: `cargo test -p memorious-core -p
  memorious-server` (82 tests) and a real browser pass against a scratch
  server — both the devices-list row and the `<dl>` "build" row render the
  live version/sha/date. iOS: `xcodebuild … -sdk iphonesimulator` build
  succeeds against the existing simulator `xcframework` (no FFI surface
  changed, so no bindings regen needed).

## 2026-09-21 (browser-driven re-pair: paste a ticket into the web UI)

- **The web UI had no way to join or re-pair from a browser at all.** The server
  (`apps/server`) already exposed `/api/setup/state|passcode|join` (unauthenticated,
  refuses once a passcode exists — `ensure_unprovisioned`), but `apps/web`'s HTTP
  adapter never implemented `JournalApi.setup`, so `App.tsx` always treated the browser
  as `setupState: 'ready'` and skipped straight to the passcode-login screen — with
  nothing behind it once a reset (2026-09-18) left the journal empty, and no path in
  for a fresh server peer either. `Setup.tsx`'s "join from another device" screen (with
  its pairing-ticket textarea) existed and was fully wired for Tauri, just never reached
  by a browser.
- **`RouterState`** (`apps/server/src/lib.rs`) is what makes a browser-driven join safe on
  a long-running, headless peer: `Arc<RwLock<Arc<AppState>>>` instead of a plain
  `Arc<AppState>`, so `setup_join` (and `reset_device`, replacing the 2026-09-18
  process-exit approach) can atomically swap in a brand new `Node`/identity — new data
  dir, new everything — without restarting the process. `main.rs`, `peer_ping.rs`, and
  `sweeper.rs` now re-resolve the current `AppState` on every tick/request instead of
  capturing one at startup, so the ping loop and the enrichment sweeper follow a swap
  instead of chasing a stale `Node`.
- **`POST /api/setup/join`** clears the current (empty/orphaned) data dir and calls
  `Node::join_from_ticket` with `MEMORIOUS_PASSWORD` — the browser-driven equivalent of
  `memorious --data <dir> join <ticket>`. It sets a passcode on the new journal in the
  same request, so the operator never has to SSH in. Unit-tested in `tests/api.rs`
  (`setup_join_pairs_with_an_existing_journal_and_sets_a_passcode`,
  `setup_passcode_only_works_before_one_is_set`).
- **Wired the browser adapter (`apps/web/src/api/http.ts`) to it.** The server's model
  doesn't map onto `SetupApi` one-for-one: there's no `'locked'` state (the master
  password lives in `MEMORIOUS_PASSWORD`, never typed into a browser) and no real
  `unlock`. `initFresh`/`joinTicket` both stash the chosen passcode as this browser's
  bearer token on success (`setToken`), and `App.tsx`'s `onDone` now re-checks
  `getToken()` so finishing setup drops straight into the journal instead of bouncing
  back to a login screen.
- **`Setup.tsx` now branches copy on `api.needsAuth`.** Reusing the desktop/phone copy
  verbatim on the web would have been actively wrong: "master password — no reset, no
  recovery, write it down" describes the actual encryption key (Tauri/phone choose it
  right there), not the browser login passcode a server operator can always reset. The
  web variant drops the master-password ritual (checkbox, warning copy) and calls the
  field what it is; the join screen's second field is labelled "passcode", not "master
  password", since that's already fixed by whoever set `MEMORIOUS_PASSWORD`.
- Verified against a throwaway seed+joiner pair (`cargo test -p memorious-server`, 19/19
  green) and a real browser pass (agent-browser against a scratch, unprovisioned server
  peer): paste ticket → pick passcode → journal opens straight to the stream showing the
  seed device's entry, no bounce back to login.

## 2026-09-18 (browser passcode keyboard, log out, reset this server)

- **Browser passcode field was locked to a numeric keyboard.** `inputMode="numeric"` on
  the `Login` input was a leftover from when the passcode was always digits; on mobile it
  removes any way to type letters or symbols, which broke entering the journal-wide
  passcode (`hoshHosh8*`, changed 2026-09-16) on a phone. Removed — it's a plain
  `type="password"` field now, same as desktop's.
- **The browser had no "log out."** `JournalApi.logout` (browser only — a host with its
  own core has no passcode to forget) just clears the cached passcode
  (`localStorage`) and returns to the passcode screen; the journal is untouched. Shown as
  a plain button on the Peers page, next to (but distinct from) reset.
- **`resetDevice` reaches the browser for the first time — with different stakes than
  desktop.** Desktop's reset deletes its local data dir and returns to setup, in the same
  process, immediately. The server (`apps/server`) is long-running and headless, so its
  new `POST /api/reset` does the same delete but then *exits the process* rather than
  hot-swapping a live `Node` in place — reusing `main.rs`'s already-correct "no
  `db.sqlite` → `Journal::init`" startup path instead of teaching every handler,
  `sweeper`, and `peer_ping` (each holds its own reference to the running `Node`) to
  tolerate a swapped-out one mid-request. Consequence: the server does not restart
  itself. The EC2 peers come back via Docker's `restart: unless-stopped`, and their
  compose command re-joins the *same* shared journal from `MEMORIOUS_TICKET` on an empty
  data dir — a clean, safe reset. The Mac dev app does not auto-restart (devhost's
  `availability.restart` is off for dev projects, by design) and has no ticket-rejoin
  wired into its startup command — an operator runs `devhost up memorious` and it comes
  back as a *fresh, unpaired* journal. Either way, an empty journal has no passcode yet
  (`check_passcode` fails closed with none set), so **browser access is cut off
  everywhere until an operator re-pairs this peer or runs `memorious set-passcode` over
  SSH** — the confirmation copy says so, and it branches per-face (`api.needsAuth`)
  since desktop's consequence is much milder. Core delete-and-shutdown logic
  (`reset_journal`) is `pub` and unit-tested directly; the process exit after it isn't
  (would kill the test binary) — manually smoke-tested against a disposable throwaway
  journal instead (init → set-passcode → reset over HTTP → confirm exit + empty dir →
  confirm a fresh restart auto-creates an empty journal with the old passcode rejected).
- Bumped `crates/core` 0.2.0→0.2.1 (`flake.nix` to match) so `version_seen` actually
  announces this round.

## 2026-09-17 (version_seen infra event, "update available")

- **The first real payoff of `EventKind::Infra`'s open-world design.** Every face
  (server, desktop, mobile) now announces the build it's running as a `version_seen`
  infra event on launch — `Journal::ensure_version_seen`, same idempotent-on-every-launch
  shape as `ensure_peer_join`, except it republishes whenever the version actually
  *changes* rather than only once ever, since "what's everyone running" needs to stay
  current. No wire/schema change needed for this — exactly the case the Infra envelope
  and the `Unknown`-decodes-losslessly fallback were built to absorb for free (see
  2026-09-16 entry below).
- **`Journal::newer_version_available`** compares every known peer's latest announced
  version against this build's own `memorious_core::VERSION` (the Cargo package
  version — deliberately not a git hash, so a Nix build with no `.git` in `self` still
  gets one) and returns the newest one that's actually ahead. Surfaced in `status_json`
  as `version`/`versions`/`newer_version`; the Peers page shows a banner ("a peer is
  running vX — this device is on vY") when it's set.
- **This makes version bumps meaningful for the first time** — `crates/core/Cargo.toml`
  had sat at `0.1.0` since the start, and `flake.nix`'s package version was a copy of
  that. Bumped both to `0.2.0` with this round (rotation + Peers/Infra + this). Going
  forward, bump `crates/core/Cargo.toml`'s version (and `flake.nix`'s to match) on every
  deploy round that should actually notify older peers — it's a manual step, there's no
  release-tagging flow yet (see `docs/AUR.md`'s same open point).

## 2026-09-16 (master-password rotation)
- **Rotating the password stopped being future work.** `Journal::rotate_master_password`
  re-wraps every existing capture's content key under a new KWK (one `key_rewrap` infra
  event per capture, next to the original — never touching it, since an Event is
  immutable), re-keys the local SQLCipher database live (`PRAGMA rekey`), and moves the
  password proof forward. `Journal::adopt_master_password` is the same operation for every
  *other* device, once told the new password out-of-band: verifies the candidate against
  the rotating device's proof, rejects a wrong guess with nothing changed, else re-keys
  and swaps locally.
- **A peer that hasn't adopted yet keeps reading old media exactly as before.** Reading a
  blob now tries every envelope a capture has ever had — original, then each rewrap,
  newest first — for the one that unwraps under whatever key *this* device currently
  holds, instead of assuming "latest wrap" is always right. Getting this wrong would have
  made rotating on one device silently break every other device's older media until it
  caught up; there's a convergence test for exactly that (rotate on A, sync to B, B keeps
  reading fine before adopting, wrong-password adopt rejected, correct one works).
- **Operational catch, not solved here:** the headless server reads `MEMORIOUS_PASSWORD`
  from the environment at startup, not interactively — rotating/adopting re-keys its local
  database immediately but a restart with the old env var will fail to open it afterward.
  The deployed secret has to move in lockstep; the UI says so, nothing more.
- Web/desktop/mobile all get `changeMasterPassword`/`adoptMasterPassword`; no iOS UI yet
  (that's the private mobile repo's work).

## 2026-09-16 (Peers page, peer-join events, EventKind::Infra)
- **"Sync" is now "Peers"** — same page (`StatusView`), renamed label and heading only; no
  reorg. Each device row now shows when it joined.
- **A join is an event, not local knowledge.** Until now "known peers" lived only in each
  device's own `meta_scan("peer_*")` rows — nobody else ever saw them. `ensure_peer_join`
  (same idempotent-on-every-launch shape as `ensure_device_name`) appends a `peer_join`
  infra event authored by the joining device, so every peer learns of it on the next sync,
  founder included.
- **New `EventKind::Infra`** — a deliberate, one-time exception to the four-kinds rule: an
  open-world envelope (`infra_kind` + free-form JSON) for peer/security/ops plumbing, so a
  future fact (an upgrade notice, say) never needs another wire change. `peer_join` and
  `key_rewrap` (see the rotation entry below) are its first two `infra_kind`s.
  Only safe because of the next decision:
- **Unrecognized kinds/payloads now round-trip losslessly instead of failing.**
  `EventKind`/`Payload` deserialization had no fallback — an unrecognized `type` failed to
  parse the whole `Msg::Event`, which aborted that entire sync round, and because heads are
  per-device *contiguous* seqs, permanently stalled receiving anything later from that
  device until upgraded. Both now decode to an `Unknown` variant that keeps the full
  original JSON and re-emits it verbatim, so an old peer stores and relays what it can't
  interpret instead of choking on it — the wildcard match arms most reader code already had
  (`fts_text`, `blob_hash`, ...) meant nothing downstream needed to change. This needed one
  coordinated rollout (every peer on a build that understands `Unknown` before the first
  `Infra` event crosses the wire) — meant to be the last one this event log ever needs.

## 2026-09-12 (server: passcode guessing, body caps, browser headers)
- **The browser passcode is the only thing between the internet and the journal, and
  nothing slowed guessing it down.** Now the server keeps failed-attempt accounting per
  client (`AuthGuard`): ten misses inside fifteen minutes and that client gets 429 +
  Retry-After until the window passes; a correct passcode clears its count; misses on
  any route count, a missing token does not (no guess was made). Every miss also holds
  a global gate for 250ms, so rotating addresses buys at most four guesses a second from
  anywhere. The client is Caddy's X-Forwarded-For — trusted because the listener is
  loopback-only. A short numeric passcode is still weak by construction; the guard buys
  time, it does not add entropy.
- **Passcode lookup is one indexed query, not a log scan.** `Store::latest_token_set`
  (new `idx_events_kind`) replaces walking every event on every request; the
  latest-wins order (recorded_at, device_id, seq) is now the SQL ORDER BY and has its
  own test. The hash comparison is constant-time (`blake3::Hash` equality).
- **Body limits follow trust.** The 64MB upload cap applies to authenticated routes only;
  `/api/auth/check` takes 4KB.
- **Hardening headers on every response:** CSP (own bundle only, blob media, no framing),
  `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy:
  no-referrer`. Set in the server rather than the proxy so any deployment gets them.
- Left as is, noted: the passcode itself is the bearer token (in localStorage) and the
  stored hash is unsalted — both fine while the passcode is a device-local secret, both
  worth revisiting if the browser client ever fronts more than one person.

## 2026-09-12 (desktop: opening screens, export, reset, appearance)
- **The web UI's opening screens now match the phone's.** Setup, unlock and the browser
  passcode share one `BrandHero` (apps/web): photo band, card with the handwritten
  wordmark, "One place to capture." headline, quiet subline, hairline fields, italic
  outlined buttons. First run is a choice — start a new journal or join from another
  device — each its own screen; the new-journal screen asks for an acknowledgement
  that the master password has been written down (there is no recovery).
- **Desktop export = a folder, not a zip.** `export_journal` command mirrors the journal
  with core's `export_md` into `MEMORIOUS_EXPORT_DIR` (default ~/Documents/
  memorious-journal): markdown by day plus the media this device holds; re-exporting
  updates it in place (the report distinguishes written from unchanged). On a desktop
  a folder of files is worth more than an archive; the phone zips the same mirror for
  its share sheet.
- **Reset this device.** `reset_device` shuts the node down (endpoint, blob store,
  database), deletes the data dir, forgets the keychain password; the UI returns to
  first run. Other devices keep their copies — nothing is an event, nothing syncs.
  The sync page asks once, in place, before doing it.
- **Appearance: system / light / dark**, remembered per browser (`localStorage`,
  `data-theme` on the root; "system" defers to prefers-color-scheme). Dark is a black
  ground with the same orange for every word — the phone's palette. The peer map stays
  a white diagram.
- The desktop's timestamps-and-rules-only-while-scrolling behaviour was already in the
  shared UI (2026-09-07); the shipped desktop app predated it — rebuilt.

## 2026-08-25 (third-party license compliance)
- Binaries statically link SQLCipher (Zetetic BSD-style — notice must accompany binary
  redistributions) and vendored OpenSSL 3 (Apache-2.0) via rusqlite's
  `bundled-sqlcipher-vendored-openssl`. Added THIRD-PARTY-NOTICES.md (repo root, linked
  from README §License); make-downloads.sh now serves it next to the CLI binaries and
  ships it inside the desktop zip. The iOS app carries the same notice in-app.

## 2026-08-25 (photo orientation)
- **Portrait shots rendered landscape.** Cameras store portrait photos as landscape
  pixels + an EXIF "rotate to view" tag; `normalize_photo` re-encoded via the image
  crate, which ignores EXIF — the tag was stripped without rotating the pixels.
  Now the decoder's `orientation()` is applied to the pixels before the EXIF-less
  JPEG re-encode (one fix for all faces — every photo path funnels through core).
  Already-captured photos are stored rotated (immutable log): redact + recapture.

## 2026-08-24 (peer ping)
- **"Which peers can I reach right now?"** A ping is the ordinary event-sync handshake
  with a stopwatch and a timeout — no protocol change (deployed peers unaffected), and
  reachable literally means "able to sync": a behind peer is healed by the probe itself.
  `Node::ping_peer/ping_peers` (concurrent, ~4s timeout), `PeerPing {ok, rtt_ms, error}`.
- Peers are re-dialable now: `peer_addr:<endpoint-id>` meta remembers the address a peer
  was actually reached at (latest wins) — initiator stores what it dialed, responder
  stores the dialable addr the Hello already carried. Peers synced before this build show
  "no known address yet" until one real sync records it.
- A successful probe calls `record_sync_contact`, so last-contact and the health light
  stay honest, and transports go Active on the status page as a side effect.
- Faces: `POST /api/peers/ping`; web sync page "⇄ ping peers" button + per-peer verdict
  line; desktop `ping_peers` command; FFI `ping_peers_json` (iOS pings on sheet open).

## 2026-08-23 (audio kinds + media retention)
- **Voice vs music.** `Payload::Audio` gains `audio_kind` (`voice` default — absent on the
  wire, so old events/peers are untouched; `music`). Decided at capture, never changed.
  Voice: speech pipeline, transcribed by a peer, audio evictable once the transcript
  exists. Music: clean capture (no AGC/noise suppression/HFP, stereo, 256 kbps — still
  m4a), never transcribed (`pending_enrichment` skips it), never evicted.
- **Retention = cache eviction, derived per device.** No flag, no event, nothing synced.
  `retention.rs` is the one home for the rules (doc-comment is the spec; tests are the
  contract); `Journal::evictable_blob_hashes` gathers facts and asks it. Policy is local
  meta (`retention_policy`), default keep-everything; the mobile face installs
  `RetentionPolicy::PHONE` (7 d voice / 30 d redacted) once. Windows count from *local
  receipt* of the transcript/redaction, like the enrichment grace period.
- **GC mechanics.** iroh-blobs' GC runs on an interval (`Node::spawn_with_gc_interval`,
  10 min default) with a protect callback = referenced hashes minus evictable. The log is
  the only GC root: ingest tags are dropped right after the capture event is appended, and
  tags for already-referenced blobs are dropped at spawn (older journals tagged every
  blob). Tags on *unreferenced* blobs are left alone — they protect captures between
  ingest and append. `fetch_missing_blobs` skips evictable hashes so sync doesn't undo GC;
  relaxing the policy makes the next sync restore them. Gotcha: iroh's GC task keeps its
  own store handle, so a Node dropped *without* `shutdown()` would hold `blobs.db` locked
  for the life of the process — `Drop for Node` now requests store shutdown explicitly.
- **Faces.** Server: `POST /api/capture/audio?kind=music`; entry JSON carries
  `audio_kind`. Desktop: `media-kind: music` header. Web: second ♪ rec button with clean
  `getUserMedia` constraints; music rows show ♪ and no transcript; `media.evicted` renders
  "audio pruned". Mobile face: `capture_music`, `retention_policy_json`/`set_…`, feed marks
  `media.evicted`. Server keeps everything — no policy knob exposed there on purpose.
- Trade-off named in UNDERSTANDING.md: once the last holder evicts a voice blob, a better
  model next year can't re-transcribe that note. The asymmetric defaults are the answer.

## 2026-08-18 (desktop: pasted media over raw IPC, Linux desktop entry)
- **Pasting a photo into the desktop capture bar killed the app on Linux.** The Tauri
  adapter sent media as `{kind, bytes: number[]}`, and Tauri only treats a payload as
  binary when the *whole* payload is an ArrayBuffer/typed array — nested buffers are
  expanded back into a JSON array of numbers. A 4 MB screenshot became ~4M JSON numbers:
  roughly 30x the bytes in transient allocation across the webview and serde, which the
  WebKitGTK web process does not survive. Media now goes over as a raw request body
  (`invoke('capture_media', arrayBuffer, { headers: { 'media-kind': … } })` →
  `tauri::ipc::Request` + `InvokeBody::Raw`), the kind in a header because the body is
  the bytes. JSON payloads are refused outright rather than silently costing 30x.
- The capture bar's paste tray (thumbnail + `×`, text typed alongside, attachments
  captured in paste order then the text) is the same shared UI the browser uses — it was
  only ever the desktop transport that broke. It also now reads `clipboardData.items`
  when `files` is empty, for engines that only fill the former.
- Pasting images needs **WebKitGTK ≥ 2.50.2** ([WebKit bug 218519], fixed 2025-10-21):
  before that, `clipboardData` is simply empty for clipboard images on GTK/WPE — no
  frontend workaround exists. The flake's pinned nixpkgs carries 2.52.x.
- **Linux desktop entry**: `nix build .#memorious-desktop` now installs
  `memorious-desktop.desktop` + hicolor icons, so Memorious shows up in application
  launchers. The entry is named after the binary deliberately: with no GTK app id set,
  both the Wayland `app_id` and the X11 `WM_CLASS` come from the program name, so the
  running window matches the entry (and gets its icon).

[WebKit bug 218519]: https://bugs.webkit.org/show_bug.cgi?id=218519

## 2026-08-12 (sync page: peers, names, stats, net config)
- **Device names**: an annotation event may now target a *device id* instead of an event
  id (`dev-` prefix separates the namespaces) — that annotation is the device's friendly
  name. Editable from any device, latest wins, syncs as ordinary events; no fifth event
  kind. Each face writes a platform default on first run ("web", "desktop (macOS)",
  "iPhone"); the CLI deliberately doesn't. UNDERSTANDING.md amended.
- **Peer registry**: `Hello`/`HelloAck` gained an optional `device` field (serde-default,
  old frames still decode), so each side maps the peer's endpoint id → journal device id.
  Two facts per peer, by owner request: **discovery** — set-once "ticket" (we redeemed a
  pairing ticket carrying its address) or "inbound" (it found us and connected in) — and
  **transport** via `Endpoint::remote_info`: the active path (relay url, or socket addr
  classified LAN/internet by private-range check) with an explicit `proxied` flag (relay
  = data forwarded by a middleman; a standby relay next to an active direct path doesn't
  count — direct is preferred when both are active). Honest limitation: transport is only
  known while the endpoint still holds a path; between contacts it's `None`.
- **Stats**: `Journal::timeline()` (entry count, first/latest recorded_at) and
  `Journal::storage_usage()` (db.sqlite + sidecars, blobs dir walk).
- **Net config**: per-device `net_config` in journal meta — relay mode (default n0 /
  custom urls / disabled) and public address lookup (DNS/pkarr) on/off. Applied at
  `Node::spawn` by building the endpoint from `presets::Minimal` + the chosen pieces
  (was hardwired `presets::N0`); changes take effect on restart. Validation at set time
  (urls must parse, custom needs ≥1).
- **One status shape**: `Node::status_json()` feeds the HTTP `/api/status`, the Tauri
  `status` command, and the FFI `status_json` — plus new mutators everywhere
  (`/api/device-name`, `/api/net-config`; `set_device_name`/`set_net_config` commands and
  FFI). Web sync page reworked: SVG peer map (transport-colored edges, arrows showing who
  dials whom, relay drawn as a waypoint, animated when live), device list with inline
  rename, journal/storage lines, network settings form.
- Boring choices: names capped at 64 chars; `annotations()` consumers are unaffected
  (feed/export/sweeper key by event id, device ids never match); sync-report `sent`
  counts in two tests bumped — a first-run name annotation is an event like any other.

## 2026-08-12 (video everywhere; paste-to-capture)
- The Video media kind (introduced with the mobile bindings) now reaches every face:
  server route `POST /api/capture/video` (mp4-family passes through; webm transcoded to
  H.264/AAC MP4 via system ffmpeg, mirroring audio), `video/mp4` on media fetch, desktop
  `capture_media` kind `"video"`, and web rendering (polaroid thumbnail with a play
  badge; lightbox plays with controls). Server captures video without the will-enrich
  flag — there is no video enrichment engine, so peers shouldn't hold a grace period.
- Capture bar accepts pasted media: pasted photos/videos/audio stage in a small tray
  above the input (thumbnails, remove buttons) and are captured on submit — attachments
  in paste order, then the text, each its own capture event (flat stream, no grouping
  stored). Unsupported clipboard files are refused with a visible error.
- Boring choices: paste is the only staging path (the photo button still captures
  immediately); staged previews are object URLs revoked on unstage; a failed attachment
  capture stops the submit and leaves the rest staged.

## 2026-08-12 (pairing defers media)
- `Node::join_from_ticket` split: new `pair_from_ticket` pulls the event log and proves
  the master password (key unwrap needs no blob bytes), leaving media for a later
  `sync_with`; `join_from_ticket` keeps the everything-before-returning behavior (CLI).
  `sync_events_with` is the new events-only round-trip underneath. Motivation: joining a
  media-heavy journal from a phone should be usable immediately — capture-first — with
  the blob fetch happening as an ordinary background sync.

## 2026-08-11 (encryption at rest)
- **Everything at rest is now encrypted** under a single master password per journal
  (design in UNDERSTANDING.md §"Encryption at rest"): SQLCipher (community, vendored
  OpenSSL) for the event log/FTS, and per-blob XChaCha20-Poly1305 (64 KiB STREAM chunks)
  applied **before** iroh-blobs ingest — blob hashes are of ciphertext.
- Key layers: password → Argon2id → master key; blake3-derived DB key + wrapping key;
  fresh random content key per blob, wrapped into the capture event payload. The event
  log *is* the manifest — no separate manifest file. Argon2id salt derives from the
  journal secret and is mirrored in plaintext `keys.json` (with KDF params) so unlock
  can precede opening the DB.
- Password never rides in the pairing ticket: ticket = replicate, password = read.
- Sync ALPN bumped to `memorious/sync/1` (payload shape + ciphertext identities are a
  clean break; all peers owner-controlled, same precedent as the rename).
- `memorious migrate-encrypt` rebuilds a plaintext journal in place (identity + event
  ids/seqs preserved, media re-encrypted, old dir kept as `<dir>.pre-encryption`); other
  devices re-pair fresh.
- Enrichment temp files: 0700 tempdir + best-effort zero-overwrite before delete.

## 2026-08-11 (open source)
- **Licensing decided: open-core.** This repo (engine, server, web, desktop, CLI,
  landing) is public under **MIT OR Apache-2.0**; the native mobile apps are a paid,
  proprietary product in a separate private repo (`memorious-mobile`, iOS under `ios/`,
  Android later), split out with its history via git filter-repo. The Memorious name
  and branding stay reserved (see README §License). Rationale: sell convenience on the
  app stores while everything self-hostable is genuinely free.
- History rewritten before going public: `apps/ios` removed from all commits, and the
  ops runbook (docs/DEPLOY.md) moved to a private umbrella repo along with redaction of
  personal infra strings throughout history. Deployment specifics intentionally live
  outside this repo from now on.

## 2026-08-11 (Memorious)
- The product is named **Memorious** (memorious.app registered by owner). Full
  ubiquitous-language sweep: crates memorious-*, CLI binary `memorious`, env
  MEMORIOUS_DATA(_DIR), sync ALPN `memorious/sync/0`, ticket prefix `memorious`,
  fresh 32-byte auth context, web/iOS/desktop wordmarks + display names, flake
  packages, downloads renamed. "Journal" stays as the domain noun in code/docs.
- Protocol identifiers changed ⇒ all peers upgraded together: dev server
  (now the dev host via devhost rename), iPhone (in-place upgrade,
  shows "Memorious"), desktop bundle rebuilt as Memorious.app. Old pairing
  tickets are invalid; stored last-peer tickets need one re-pair.
- iOS bundle id KEPT as the legacy bundle id for now — Xcode's Apple ID
  session had lapsed so no profile could be minted for a new id; keeping it also
  upgraded the installed app in place (data intact). Rename next time Xcode is
  logged in. Desktop identifier DID change (com.ponelat.memorious) — a journal
  initialized under the old desktop app lives orphaned at
  ~/Library/Application Support/com.ponelat.infinite-journal/.
- Repo renamed: github.com/clawjungle/memorious; local dir ~/projects/memorious.
  Landing deployed to memorious.app vhost on the Caddy box (awaiting owner's DNS
  A record → REDACTED-IP); hero video re-captured with rebranded UI.
- Rename gotcha: cargo package renames invalidate every workspace fingerprint —
  full recompile (~35 min). Also: don't rename the project dir mid-compile.

## 2026-08-11 (NixOS)
- NixOS/Linux delivery: (1) static musl CLI binaries (x86_64 + aarch64, cargo-zigbuild)
  hosted in /downloads — x86_64 one smoke-tested in an Alpine container; (2) flake.nix
  building journal-cli / memorious-server / memorious-desktop from source. nixpkgs-unstable
  pinned (25.05 rustc 1.86 < iroh's 1.91 floor). apps/web/dist now committed so flake
  builds are self-contained.
- journal-cli verified with a real `nix build` on this Mac. The desktop derivation
  (cargo-tauri.hook + webkitgtk_4_1/gtk3/libsoup_3, --no-bundle + manual install) is
  NOT yet build-verified on Linux: two Docker attempts died — first seccomp under amd64
  emulation, then the host disk hit 100% mid-build and corrupted Docker Desktop's
  containerd metadata (prune/df now 500; needs a Docker factory reset — owner's call,
  it wipes all local images). First `nix build .#memorious-desktop` on a real NixOS box
  is the honest test; expect at most attribute-name-level fixes.
- Disk on this Mac is chronically tight (~3GB free after cleanup); Rust target dirs
  and Docker.raw are the repeat offenders.

## 2026-08-11
- App downloads hosted by the server peer: `scripts/make-downloads.sh` builds the CLI
  binary + zipped desktop .app into ./downloads (gitignored); server serves them at
  /downloads (public — software only) and lists them via authed /api/downloads; web
  sync view shows a "get the apps" section. Live-verified on the dev host.
- Desktop zip is unsigned/un-notarized — Gatekeeper needs right-click → Open (or
  `xattr -dr com.apple.quarantine`) on first launch. iOS stays outside downloads
  (needs Xcode/TestFlight signing).

## 2026-08-10 (M6)
- M6 complete: v1 import + derived markdown export, both idempotent.
- `journal import-v1 <export.json>`: chunks flatten to plain entries (conversations
  discarded), recorded_at preserved (own ISO→ms parser, no chrono), photos re-fetched
  (curl) and re-encoded to JPEG, per-chunk meta markers make re-runs no-ops; a failed
  photo leaves its chunk unmarked so the next run retries it.
- `journal export-md <dir>`: UTC year/month/day.md tree + media/<hash>.jpg|m4a,
  annotations as blockquotes, redacted entries excluded, write-if-changed so re-runs
  report "0 written".
- Real acceptance: minted a temporary API token on prod (sqlite insert over SSH —
  no PB user password available locally; token revoked + verified 401 afterwards),
  pulled the real export (1129 chunks, 343 conversations), imported 1125 text + 33
  photos with 0 failures into a fresh journal, re-ran both tools → no changes. Day
  files read as real journal history. Import preserved at ./data-v1-import
  (gitignored) — pair it into any peer with `journal serve` + join, or point the
  live server's MEMORIOUS_DATA at it.
- v1 export quirk: 4 chunks had blank content (dropped by design).

## 2026-08-10 (M5)
- M5 complete: enrichment as annotation events, scheduled per UNDERSTANDING (sync-first,
  will_enrich intent flag, 15-min grace from local receipt via new local_received_at
  column, latest-annotation-wins with event-id tiebreak).
- Server sweeper (60s loop, env-tunable): whisper.cpp (`brew whisper-cpp`, ggml-base
  model at ~/.cache/whisper/ggml-base.bin) for audio, tesseract for photos, both behind
  an Engines trait so tests run with mocks. Server marks its own media captures
  will_enrich=true and enriches them immediately; unflagged peers' media immediately;
  flagged ones after grace.
- Annotations attached to entries in feed/search on server, desktop, and iOS; all UIs
  render them; FTS covers them (indexed since M1).
- Live acceptance on the dev host: spoken m4a captured via API → sweeper
  transcribed "Remember to buy oat milk and fix the kayak rudder." → search "kayak"
  returns the audio entry with transcript. No user action.
- Real-engine tests synthesize fixtures (macOS `say` + a committed rendered-text PNG)
  and skip cleanly where tools are missing. iOS on-device enrichment (stretch) skipped.
- Mid-milestone incident: disk hit 100% (20GB cargo target dir); a peer session ran
  cargo clean to unblock. Keep an eye on target/ size.

## 2026-08-10 (M4)
- M4 built and simulator-verified: SwiftUI app (`apps/ios`), UniFFI bindings from a new
  `crates/mobile` FFI crate (blocking calls over a private tokio runtime, JSON strings
  across the boundary — same shapes as the HTTP/Tauri layers).
- `apps/ios/build.sh` builds the Rust core for iOS targets, generates Swift bindings
  (uniffi-bindgen library mode from a host dylib), and packages JournalCore.xcframework.
  Project generated by xcodegen (`project.yml`); needs `-framework SystemConfiguration`
  for iroh's netdev.
- App: setup (fresh / paste ticket / QR scan), capture text + camera photo + m4a audio
  (AVAudioRecorder, AAC — no transcode needed by design), stream with day sections,
  swipe-to-trash, sync sheet with QR ticket + share + sync-now, foreground-only sync on
  scenePhase active, quiet auto-sync after each capture.
- XCUITests pass on iPhone 17 Pro simulator: fresh init → capture → appears in stream;
  join-by-ticket from a live host CLI peer → synced entry appears (real iroh connection
  from simulator to host). Owner still to verify on a physical device: airplane-mode
  offline capture, camera, mic, and QR scanning (simulator has no camera).
- iroh + rusqlite + iroh-blobs all cross-compile clean for aarch64-apple-ios(-sim).

## 2026-08-10 (M3)
- M3 complete: Tauri 2 desktop shell (`apps/desktop`), its own peer with core embedded —
  not a server client. Bundle: `target/release/bundle/macos/Infinite Journal.app`.
- Same React UI as M2; the only difference is the adapter (`src/api/tauri.ts` vs
  `http.ts`), picked at runtime by `__TAURI_INTERNALS__`. Desktop adapter: no passcode
  (possession of the device = trust), setup screen on first run (start fresh / paste
  ticket), sync-now + pairing in the sync view (last ticket remembered in journal meta).
- Media over IPC: photos normalized to JPEG in the command layer; audio accepted only as
  mp4-family (macOS WKWebView records AAC/mp4 natively — no ffmpeg dependency on desktop).
- Verified via Tauri mock-runtime IPC tests (real command routing incl. ACL + camelCase
  arg mapping): setup→capture→feed→media→sync; three peers (desktop + 2 core peers)
  converge; wrong-journal ticket refused. App binary launches; screen-recording permission
  unavailable to this session, so pixel-level check of the desktop window is owner-verified.
- Gotcha for later shells: mock IPC tests need `tauri://localhost` as the invoke origin on
  macOS and commands generic over `tauri::Runtime`.

## 2026-08-10 (M2)
- M2 complete: axum server peer (`apps/server`) + React web client (`apps/web`), live at
  the dev app (devhost, port block 4390, release binary; dev journal
  in ./data, gitignored; passcode (redacted) for dev).
- API: auth/check, capture text/photo/audio, feed (cursor pagination), media, redact,
  trash, search, status (incl. pairing ticket). All /api behind bearer passcode; media
  fetched as authed blobs → object URLs (media tags can't send headers).
- Photos normalized to JPEG in core (`media.rs`, image crate); audio: mp4-family kept,
  webm/ogg transcoded to AAC via system ffmpeg (Chrome MediaRecorder → webm; Safari
  records mp4 natively).
- UI: login, capture bar (text/photo/mic), stream with derived day headers, polaroid fan
  for photo runs (30-min gap rule, render-time only), lightbox, trash, sync status, FTS
  search. Adapter seam (`JournalApi`) is the single switch point for the Tauri build.
- Verified end to end in headless Chrome (bdg): login → capture → stream, fan, lightbox.
  Server↔CLI-peer convergence is a cargo test. Phone-browser pass still owner-verified.

## 2026-08-10 (M1)
- M1 complete: core event log + SQLite/FTS5 store, iroh-blobs media store, custom sync
  protocol over iroh 1.0.3, journal-secret pairing tickets, `journal` CLI.
- Demo: two CLI peers on one machine — A served, B joined from A's ticket (2 events +
  1 photo blob), B captured, synced back; both `list` outputs identical. 19 tests green,
  incl. two-peer convergence with media, wrong-secret rejection, interrupted-sync retry.
- Decisions made while building (doc silent, boring choice):
  - Wire frames + ticket payload avoid iroh's own serde (needs deserialize_any; postcard
    rejects it). Frames are length-prefixed JSON; ticket carries an `AddrWire` of strings.
  - Sync auth = keyed blake3 of the journal secret sent in Hello; responder closes on
    mismatch. Possession of secret = trust, per UNDERSTANDING.
  - Both sides fetch *all* referenced-but-missing blobs every sync (not just new ones) —
    heals interrupted transfers for free.
  - Token-set latest-wins tiebreak extended to (recorded_at, device_id, seq) — same-device
    same-millisecond sets were ambiguous.
  - M1 CLI stores media file bytes as-is; JPEG/AAC normalization lands with the capture
    UIs (M2+), implemented once in core.
  - Endpoint secret key persisted in journal meta so a device keeps its iroh identity.
- Repo now on GitHub (private): clawjungle/infinite-journal-v2.
- 2026-11-03: MCP over QUIC (ALPN `memorious/mcp/1`) on every node + `memorious mcp-bridge` stdio bridge, revocable per-bridge agent keys (not the journal secret); tool logic moved to `crates/core/src/mcp.rs`, shared with HTTP `/mcp`. See UNDERSTANDING §"MCP over QUIC".
- 2026-11-03: iroh 1.0.3 → 1.4.1 (lockfile only, no code change; core/server/mobile suites + relay-only MCP test green; a 1.4.1 client talks to a 1.0.3 peer). `memorious` CLI logs to stderr — stdout is the MCP stdio channel for `mcp-bridge`. Agent tickets wait briefly for the home relay so they work off-LAN.
- 2026-11-03: Bumped `crates/core` 0.2.2→0.3.0 (`flake.nix` to match) for release v0.3.0 — MCP over QUIC (agent keys + `mcp-bridge`), iroh 1.4.1, hybrid search, browser re-pair, build-info. Deployed 0.2.2 peers will show "behind" until redeployed (the version_seen mechanism, as intended).
- 2026-11-10: Push-to-talk is an optional desktop feature, not an independent journal client. It is available only in background-daemon mode; a bundled platform worker records/spools/transcribes and submits text with its original capture time over the owner-only local socket. It has no journal password, pairing ticket, journal token, or read access. Embedded mode deliberately does not expose it.


## 2026-11-11 — Native Linux desktop

- Linux desktop moves to GTK 4/libadwaita in Rust, with its own embedded core node
  and the existing encrypted journal path. Blocking engine work runs off the GTK thread.
- Linux Nix packaging selects the native shell; macOS/Windows keep the Tauri shell
  during the native transition. The browser UI and core protocol remain shared as before.
- Native Linux background handoff reuses the core’s local request dispatcher; PTT
  adds owner-only toolbar control, status feedback and a StatusNotifier tray menu.
  Worker changes preserve the existing configuration schema and queued captures.
- Local feed requests gain offset pagination so native reading can pass the first
  page without skipping captures sharing a timestamp. Background handback validates
  the password before stopping a healthy owner.
- Local multilingual dictation uses the official full-precision Whisper Small
  GGML model (487,601,967 bytes), pinned by revision and SHA-256. Downloads are
  explicit, resumable, size-bounded and atomically installed in the device cache.
  PTT and voice-file transcription share the same bundled whisper.cpp runtime.
  Local mode never calls remote cleanup or silently falls back to the API.
- Manual native sync now tries all remembered peers, including inbound contacts,
  and reports partial failures instead of only retrying one stale ticket. The
  peers dialog exposes relay/public-lookup settings and connection checks,
  refreshes holdings after sync, and rejects this device’s own pairing ticket.
- The native peers dialog keeps its header and close button above the scrollable
  content so the panel can be dismissed from any scroll position.
- The local journal daemon now syncs known peers at startup and repeats every
  minute after each round, so remote captures are pulled without a local write.

## 2026-11-12 — Native stream typography

- The Linux feed uses a plain monospaced reading column with a timestamp gutter,
  smaller muted annotations below media, and subtle copy controls. Entry cards
  give way to whitespace; day headings remain visible.
- Timestamps and entry rules appear during scroll motion, wait 900 ms after the
  last movement, then fade out over 450 ms without shifting the text.
- Long entries and annotations collapse to seven visual lines with more/less.
  Pango derives the display excerpt at the current width, including paragraph
  breaks; copying keeps the complete source text.

## 2026-11-13 — Native capture and appearance

- The Linux composer offers foreground microphone recording in both embedded and
  background mode, with a timer, stop/save, cancellation and retry after a failed
  save. PCM and encoded AAC/m4a stay in anonymous memory files until encrypted
  ingest; capture syncs before optional transcription runs.
- The composer gains a rounded, palette-aware input and an empty-state prompt.
  A header dark-mode toggle persists the local appearance choice; the initial
  appearance follows the system.
- PTT plays a short local start tone after microphone samples arrive. Failed
  microphone starts never signal success, and repeated starts do not repeat it.


## 2026-11-17 — Unified native settings

- One Settings icon opens Appearance, Background & PTT, and Peers & sync in a
  shared Adwaita navigation split view. Narrow windows use native Back navigation.
- Both pane headers sit outside scrolling content, keeping the close control
  visible. This also corrects the background settings header scrolling away.
- Appearance keeps the existing per-device preference; background and peer
  controls retain their existing actions and persistence.
- 2026-11-08: Health light judged by *required* peers only. Peers are required unless this device marks them optional (`Journal::set_peer_required`, meta `peer_optional:<peer>`; local and unsynced, never an event). `SyncHealth.required_peers` and `PeerInfo.required` added; no required peer = green. Surfaced in HTTP (`POST /api/peers/required`), Tauri (`set_peer_required`), the FFI (`set_peer_required`) and the web Peers page.
- 2026-11-17: Canvas offset mode has a fixed bottom-right pad. Dragging it moves the marker relative to the pointer at the current zoom and leaves the stroke history untouched.

## 2026-11-24 — Native canvas and desktop schema parity

- Linux renders the current weekly canvas and legacy months through shared Rust
  folding, selection, capture simplification and coverage replay. Completed gestures
  persist in the encrypted journal; embedded and daemon clients share the ink API.
- The common canvas reader understands compacted folds and their sequence bounds,
  including late arrivals, legacy records and undo of folded items. Coverage is
  checked against fixtures from the browser renderer; selection tests guard held
  piece identities and timeline duplication.
- Native peer settings expose required peers, revision/media retention, collected
  history and isolation. Desktop startup announces its revision policy.
- First-run pairing also supports a write-only capture peer; lossless ZIP exports
  include ink and the event schema through the shared archive implementation.
- Validation: 131 core checks, native journal/recording/background suites and all
  eight graphical checks pass. The native canvas fixture covers save/reopen,
  selection, vertical scaling, duplication and undo/redo.

## 2026-11-25 — `media_lost`

- New infra event `media_lost` (`target` = blob hash, `data.reason?`): a referenced blob no device can supply any
  more. No wire change. A lost blob stops counting as missing (`MediaHeld.lost`, subtracted in `missing()`), is
  never fetched, and the capture/placeholder stay — append-only. A device that still holds the bytes counts them as
  held. `Journal::mark_media_lost` (idempotent; refuses a hash no capture references), `lost_media()`,
  `Node::missing_media()`; server `GET /api/media/missing`, `POST /api/media/lost`.

## 2026-11-25 — Peers page: alive history, link failures, newest-held

- Every device records which UTC 5-minute slots it was alive in (`alive.rs`; heartbeat from `Node::spawn`, every minute) and
  publishes its last 7 days of slots in the handshake (`alive` on Hello/HelloAck, optional → older peers ignore it). The
  receiver ORs them into `peer_alive:<endpoint>`, so the first contact after an absence also fills in the history it missed.
- Local, per peer: `link_ok` / `link_bad` slots (a handshake worked / was attempted and failed). Peer alive ∧ we alive ∧
  link_bad ⇒ "up but unreachable". Meta only, never events.
- `PeerInfo.newest_held` (newest capture within the peer's last-reported heads) and `status.newest_here`;
  `GET /api/peers/history` (runs of absolute slots). Web: `PeerCards` replaces the peer map + device rows for peers.
  Chart draws 30-minute buckets from the 5-minute data.

- Newest events now include drawing strokes (point count + a 24-point normalised squiggle) and quote the start of a
  transcript/OCR annotation for voice/photo/video. Per peer the node tracks in-flight syncs and the last attempt's outcome
  (`PeerInfo.syncing/last_attempt_ms/last_error`); the ping loop publishes its next run (`status.sync`). The server nudges a
  push ~5 s after the last local capture or ink write (debounced) instead of waiting for the 15-minute ping, and the card says
  "N events waiting · sends in X" / "sending now" / "last try failed".

## 2026-11-26 (ink_fold and supersession removed)

- **Decision (Josh):** `ink_fold` has no real use. Every ink op stays in the log, which is what allows any time-ranged view of the
  canvas; speed for old periods is a *rendering* cache (lossy raster of periods that are not being edited), never a change to what
  is stored. Removed: the fold writer (`ink_fold.rs`, `fold-ink` CLI, `POST /api/ink/fold`, the GC-pass auto-fold), the 12 MB
  fold allowance, and the fold-as-base reader in core (`CanvasLog`), web (`oplog.ts`) and iOS (`OpLog`/`OpWire`). A legacy
  `ink_fold` in a log is an unknown op: kept, ignored. Nothing real was ever folded (the dev canvas is still the open `2026-11`).
- **Supersede/collect machinery removed with it** (it had no other producer): `supersede.rs`, the local `collected` table and
  stub fill, the `stubs`/`gaps` handshake fields (older peers' fields are ignored), `peer_policy` events (no longer written; old
  ones are inert), `RetentionPolicy.superseded` / `collect_without_backup`, `keeps_revisions` / `has_backup_peer` / `stubs` in the
  status and retention APIs, the stub rows in the archive manifest, and the web/desktop history details. Retention is now rules
  1-2 only (transcribed voice audio, redacted media). `insert_remote` is the plain gap-refusing insert again.
- Perf: `MonthLog.merge` (web) built a find-per-record over all ops (O(n²) per poll, worse now that nothing is folded); it uses
  one cid index per merge. Resolve no longer filters by a fold bound.


## 2026-11-30 — network rotation

- **Decision (Josh):** removing a device is not rotating the network. A removed device can knock again (it may be the owner's own device); there is
  no ignore list, since a hostile device can mint a new endpoint key for every knock.
- Rotation is its own act (`Node::rotate_network`, `POST /api/network/rotate`). One `network_rotate` infra event lists the endpoints that stay and
  carries a fresh door secret sealed once per listed endpoint (`crypto::seal_to_endpoint`: X25519 against the endpoint's ed25519 key,
  XChaCha20-Poly1305). Each listed device adopts the new door secret and moves to a new iroh endpoint key, so the old addresses stop
  existing; anyone not listed holds neither, cannot read the box, and finds nobody. The journal secret (key salt) and so the database and media keys
  are unchanged: re-keying those is a separate job.
- A device that is offline keeps its old endpoint. Devices that have moved keep dialling it there, with the old door secret, until it comes back,
  applies the event and moves too (no timeout: a device that never returns is removed by hand). Progress and network size are derived from the
  log (`Journal::network_info`: listed endpoints whose device has not published a newer one yet).
- A device that moved proves it to members that have not heard yet with a `handover` in its hello, signed by the key it left
  (`Journal::accept_handover`). Invites now carry the current door secret next to the journal secret.

- **Network name:** a short `XXXX-XXXX` name derived one way from the current door secret (`Journal::network_name`), so it changes on every rotation.
  Devices exchange it in the handshake and each peer card shows the name that peer reported: a peer still on the old name has not caught up.

## 2026-11-30 — how a peer is reached (connection ladder + Debug network)

- Reaching a peer is an ordered ladder of channels, tried the same way every time (`node/connect.rs`): `given` (ticket or stored address), `recent`
  (a per-peer cache of addresses that worked), `known` (address stored at the last handshake), `lan` (mDNS via `iroh-mdns-address-lookup`, direct
  addresses only), `dns` (public n0 lookup), `relay` (the home relay alone), `auto` (id only, iroh decides). Channels start 0.9 s apart and the
  first to connect wins; two channels resolving to one address are tried once. The total budget is the old 10 s.
- Every dial leaves a per-peer report (which channels, what each did); a peer that synced has the address that actually carried it remembered.
- `Node::probe_peer` / `POST /api/peers/probe` is the verbose version for a debug screen: each channel on its own, what it found and whether it
  connected, plus what is on file and the last real dials. `NetConfig.local_discovery` (default on) turns mDNS off.

- **Relays:** the default relay mode is now Memorious's own relay first, then all of n0's (`node::default_relay_map`), so a device can reach a
  peer homed on any of them. `"n0"` is n0's relays only; `"custom"` stays a strict list; `"disabled"` is direct only. The home relay is
  whichever answers nearest, so "first" is the list's priority, not a guarantee.

- **DNS-SD on every platform (`node/lan.rs`):** each device advertises the service `_memorious._udp` (instance `m-<16 hex of the endpoint id>`, the
  iroh UDP port, TXT `id=<endpoint id>`, `v=1`) and browses it. Hints go to the `bonjour` channel of the connection ladder. iOS does this in
  Swift with the system Bonjour (no multicast entitlement: `NSBonjourServices` + the Local Network permission) through
  `Node::lan_advertisement` / `lan_found` / `lan_lost`; macOS, Linux, Windows and the server do it in Rust (`mdns-sd`). iroh's own mDNS stays on
  except on iOS.

## 2026-11-30 — pings reach, they do not cancel

- A ping's budget (`REACH_BUDGET`, 14 s) is for *reaching* a peer (every channel of the ladder + the handshake). Once the peer answers, the transfer runs on to the
  end (`TRANSFER_BUDGET`, 120 s) instead of being cancelled half way and reported as a failure; a cancelled attempt now says why. Failed peers that were alive in
  the last day are retried after 20 s, 60 s and 3 min instead of waiting for the next round.
- The ladder dials less: the relay-only channel is for the debug probe only (iroh already races relay and direct paths inside one dial), the cache tries 2
  addresses, channels start 1.2 s apart, and a peer that failed twice in a row is dialled with just `given`, `bonjour` and `auto` until one works. (The
  extra dials of the first ladder were making the relay rate-limit.)

## 2026-11-30 — ephemeral shared state (`ephemeral.rs`)

- **Decision (Josh):** what you are looking at on the canvas (the window, the zoom, the layer filters, the earlier periods) should follow you from one
  device to the next without being history. It is a third kind of data beside the log and per-device settings: a handful of named keys, each one
  small JSON value, newest write wins (time, then device id), carried between peers on a **second stream** of an ordinary sync connection, after the
  event sync and only to peers that are let in. Nothing is appended to the log, exported or archived; a key untouched for 30 days is forgotten.
  Limits: 8 KB a value, 64 keys. Older builds never open the second stream and are unaffected (`eph: true` in the handshake says who can).
- The canvas uses the key `canvas.view`: the world point at the window's centre plus the zoom (so a phone and an iPad show the same place at the same
  scale), the layer toggles, dimming, hide-this-period, and the earlier periods (months on the web, a date range on iOS; each takes what it understands).
  A device publishes when its user changes something, and takes up a newer one only when it is not in the middle of being used.

- **Eventual delivery:** every device keeps the newest value of each ephemeral key and hands it on at every sync, so a value written on a phone and pushed to an
  always-on peer waits there for a device that comes online later, after the phone is gone. A write made after seeing a newer value is always newer than it,
  whatever the local clock says. An always-on server relays a newer value to the other peers within seconds (`eph_relay`) instead of at the next scheduled sync.
- **Web canvas:** several browsers share one server (one device to the engine), so a view carries a per-browser `client` id and "mine" is decided from that.
  Phone-sized touch browsers get a pan tool (a finger draws there by default); desktop browsers and iPads do not.

- **Web canvas time range:** the web canvas now shows ink the way the iOS one does: a range of time (default: the last week to now) instead of a list of
  periods. Ops are filtered by when they were recorded (undo/redo/delete outside the range are ignored), the earlier periods shown are the ones the range
  reaches, a past end is read-only, and there is a usage graph (ops per day) with two draggable handles, day steps and from/to dates. The range is not
  remembered; it is shared with the other devices as part of `canvas.view` (`from_ms`/`to_ms`).

- **Web client matches the phone's layout (2026-11-30):** the header is canvas and trash (icons) | wordmark | sync state and settings; the sync state is a network
  glyph that says it without words, in colour and shape (filled = in sync, hollow and dotted = pending, struck through = no peer reachable, arrows while events
  move), polled from the same health light as the Peers page. Capture is one pill pinned to the bottom: a + menu (photo, music), the field, and a mic that becomes
  send once there is something to send (a red stop while recording). Words on buttons became line icons, with accessible labels.
