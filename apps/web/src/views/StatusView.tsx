import { useCallback, useEffect, useRef, useState } from 'react'
import { api, RetentionView, ArchiveExport, ArchiveOptions, AgentKey, DownloadFile, ExportReport, NetConfig, PeerBuild, PeerHistory, Knock, PeerInfo, PeerPing, Status, BlobAccountItem, HolderState, GcBound } from '../api'
import { agoLabel, edgeKind } from '../components/PeerMap'
import { NetworkGlyph, type Health } from '../components/Icons'
import { PeerCards } from '../components/PeerCards'
import { Appearance, onAppearanceChange, readAppearance, setAppearance } from '../appearance'

function prettySize(bytes: number): string {
  if (bytes > 1_000_000_000) return `${(bytes / 1_000_000_000).toFixed(2)} GB`
  if (bytes > 1_000_000) return `${(bytes / 1_000_000).toFixed(1)} MB`
  if (bytes > 1_000) return `${Math.round(bytes / 1_000)} kB`
  return `${bytes} B`
}

/** "memorious-desktop-macos-arm64.zip" → "journal desktop · macos arm64" */
function prettyName(name: string): string {
  return name.replace(/\.(zip|dmg|tar\.gz)$/, '').replace(/-/g, ' ')
}

function prettyDate(ms: number): string {
  return new Date(ms).toLocaleDateString(undefined, {
    year: 'numeric',
    month: 'short',
    day: 'numeric',
  })
}

function shortId(id: string): string {
  // uuidv7 device ids share their (timestamp) prefix — the tail tells them apart.
  return `${id.slice(0, 8)}…${id.slice(-4)}`
}


/** A row on the devices list: this device, a live peer, or a device we only
 * know from the event log (no direct contact yet). */
interface DeviceRow {
  key: string
  deviceId?: string
  name?: string
  isSelf: boolean
  peer?: PeerInfo
  headSeq?: number
}

function deviceRows(status: Status): DeviceRow[] {
  const names = status.names ?? {}
  const rows: DeviceRow[] = [
    {
      key: status.device_id,
      deviceId: status.device_id,
      name: names[status.device_id],
      isSelf: true,
      headSeq: status.heads[status.device_id],
    },
  ]
  const mapped = new Set([status.device_id])
  for (const peer of status.peers ?? []) {
    const deviceId = peer.device_id ?? undefined
    if (deviceId) mapped.add(deviceId)
    rows.push({
      key: peer.endpoint_id,
      deviceId,
      name: deviceId ? names[deviceId] : undefined,
      isSelf: false,
      peer,
      headSeq: deviceId ? status.heads[deviceId] : undefined,
    })
  }
  for (const deviceId of Object.keys(status.heads)) {
    if (mapped.has(deviceId)) continue
    rows.push({ key: deviceId, deviceId, name: names[deviceId], isSelf: false, headSeq: status.heads[deviceId] })
  }
  return rows
}

/** What a peer holds, as of our last handshake with it: events as x of y
 * (version vectors, so "behind" is exact), media by its own tally — a gap
 * its retention policy excuses is named, not counted against it. */
function holdingsLabel(peer: PeerInfo, status: Status): { text: string; behind: boolean } {
  if (peer.events_held === null || peer.events_held === undefined) {
    return { text: 'holds: unknown — synced before this build', behind: false }
  }
  const total = status.events_total ?? Object.values(status.heads).reduce((a, b) => a + b, 0)
  const missing = peer.events_missing ?? 0
  let text = `holds ${peer.events_held} of ${total} events`
  text += missing > 0 ? ` · ${missing} behind` : ' · complete'
  let behind = missing > 0
  const m = peer.media
  if (m) {
    const mediaMissing = peer.media_missing ?? 0
    text += ` · media ${m.held} of ${m.referenced}`
    if (mediaMissing > 0) {
      text += ` · ${mediaMissing} missing`
      behind = true
    } else if (m.evictable > 0) {
      text += ` · ${m.evictable} let go by its policy`
    }
    if (m.lost) text += ` · ${m.lost} lost for good`
  }
  return { text, behind }
}

/** `v0.2.1 · abc1234 · built 2026-09-21` for one row of the devices list —
 * "who's out of date" without opening each device separately. `null` for a
 * device that has never announced (synced before this engine round, or a
 * log-only device we've never actually heard from). */
function buildLabel(build: PeerBuild | undefined): { text: string; behind: boolean } | null {
  if (!build) return null
  const text = `v${build.version} · ${build.git_sha ?? 'unknown'} · built ${build.build_date ?? 'unknown'}`
  return { text, behind: build.behind }
}

/** When a device joined, from the peer_join event log — the founding device
 * "founded", everyone else "joined". */
function joinLabel(isSelf: boolean, joinedAt: number): string {
  return `${isSelf ? 'founded' : 'joined'} ${prettyDate(joinedAt)}`
}

/** The two facts per peer: how it was discovered, and the data transport in
 * use right now (with any proxy in the chain called out). */
function discoveryLabel(peer: PeerInfo): string {
  if (peer.discovery === 'ticket') return 'discovered: pairing ticket'
  if (peer.discovery === 'inbound') return 'discovered: it found us'
  return 'discovered: before this build'
}

function transportLabel(peer: PeerInfo): string {
  const kind = edgeKind(peer)
  if (kind === 'lan') return `transport: direct QUIC on the LAN (${peer.conn!.detail}) · p2p, no proxy`
  if (kind === 'internet') return `transport: direct QUIC over the internet (${peer.conn!.detail}) · p2p, no proxy`
  if (kind === 'relay') return `transport: via public relay ${peer.conn!.detail} · proxied`
  return `transport: idle — last sync ${agoLabel(peer.last_ok_ms)}`
}

/** The probe verdict, spelled out: reachable (with round trip) or not (why). */
/** Whether the health light waits on this peer. Required is the default; an
 * optional peer (a laptop that is often off) never turns the light red or yellow. */
function RequiredToggle({ peer, onSaved }: { peer: PeerInfo; onSaved: () => void }) {
  const required = peer.required !== false
  return (
    <button
      className={`ghost req ${required ? 'on' : 'off'}`}
      aria-pressed={required}
      title={required ? 'required — the health light waits on this peer' : 'optional — the health light ignores this peer'}
      onClick={() => api.setPeerRequired(peer.endpoint_id, !required).then(onSaved)}
    >
      {required ? 'required' : 'optional'}
    </button>
  )
}

/** Devices at the door: they hold the journal secret (a photographed QR code is enough) but only come in once the owner accepts here.
 * The code is the one the joining device shows on its own screen: compare before accepting. */
function KnockList({ knocks, onChanged }: { knocks: Knock[]; onChanged: () => void }) {
  if (knocks.length === 0) return null
  return (
    <>
      <h3>knocking</h3>
      <ul className="devices">
        {knocks.map((k) => (
          <li key={k.endpoint_id}>
            <span className="device-line">
              <strong className="mono">{k.code}</strong>
              {k.device ? <span className="hint"> · {k.device}</span> : null}
              <span className="hint"> · {agoLabel(k.last_ms)}</span>
            </span>
            <button onClick={() => api.acceptKnock(k.endpoint_id).then(onChanged)}>accept</button>{' '}
            <button className="ghost" onClick={() => api.rejectKnock(k.endpoint_id).then(onChanged)}>reject</button>
          </li>
        ))}
      </ul>
    </>
  )
}

function PingLine({ ping }: { ping: PeerPing }) {
  if (ping.ok) {
    return <span className="ping-ok">ping: reachable · {ping.rtt_ms} ms — able to sync</span>
  }
  return <span className="ping-fail">ping: unreachable — {ping.error ?? 'no answer'}</span>
}

function NameEditor({ deviceId, name, onSaved }: { deviceId: string; name?: string; onSaved: () => void }) {
  const [editing, setEditing] = useState(false)
  const [draft, setDraft] = useState(name ?? '')
  const [err, setErr] = useState<string | null>(null)

  async function save() {
    const next = draft.trim()
    if (!next || next === name) {
      setEditing(false)
      return
    }
    try {
      await api.setDeviceName(deviceId, next)
      setEditing(false)
      setErr(null)
      onSaved()
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    }
  }

  if (!editing) {
    return (
      <span className="device-name">
        {name ?? <span className="mono">{shortId(deviceId)}</span>}
        <button
          className="ghost rename"
          title="rename this device"
          onClick={() => {
            setDraft(name ?? '')
            setEditing(true)
          }}
        >
          ✎
        </button>
      </span>
    )
  }
  return (
    <span className="device-name editing">
      <input
        autoFocus
        value={draft}
        maxLength={64}
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === 'Enter') save()
          if (e.key === 'Escape') setEditing(false)
        }}
      />
      <button className="ghost" onClick={save}>save</button>
      {err && <span className="error">{err}</span>}
    </span>
  )
}

function NetworkForm({ net, onSaved }: { net: NetConfig; onSaved: () => void }) {
  const [mode, setMode] = useState(net.relay_mode === 'n0' ? 'default' : net.relay_mode)
  const [urls, setUrls] = useState(net.relay_urls.join('\n'))
  const [local, setLocal] = useState(net.local_discovery !== false)
  const [msg, setMsg] = useState<string | null>(null)
  const dirty =
    mode !== net.relay_mode ||
    local !== (net.local_discovery !== false) ||
    urls.split('\n').map((u) => u.trim()).filter(Boolean).join('\n') !== net.relay_urls.join('\n')

  async function save() {
    setMsg(null)
    try {
      await api.setNetConfig({
        relay_mode: mode,
        relay_urls: mode === 'custom' ? urls.split('\n').map((u) => u.trim()).filter(Boolean) : [],
        public_lookup: false,
        local_discovery: local,
      })
      setMsg('saved — applies when this peer restarts')
      onSaved()
    } catch (e) {
      setMsg(e instanceof Error ? e.message : String(e))
    }
  }

  return (
    <div className="net-form">
      <label className="net-row">
        <input type="radio" name="relay" checked={mode === 'default'} onChange={() => setMode('default')} />
        Memorious relay (default)
      </label>
      <label className="net-row">
        <input type="radio" name="relay" checked={mode === 'custom'} onChange={() => setMode('custom')} />
        custom relays
      </label>
      {mode === 'custom' && (
        <textarea
          rows={2}
          placeholder={'https://relay.example.com\none url per line'}
          value={urls}
          onChange={(e) => setUrls(e.target.value)}
        />
      )}
      <label className="net-row">
        <input type="radio" name="relay" checked={mode === 'disabled'} onChange={() => setMode('disabled')} />
        no relays — direct connections only
      </label>
      <label className="net-row lookup">
        <input type="checkbox" checked={local} onChange={(e) => setLocal(e.target.checked)} />
        find and announce this peer on the local network (mDNS)
      </label>
      <div className="net-actions">
        <button className="ghost" disabled={!dirty} onClick={save}>save network settings</button>
        {msg && <span className="hint">{msg}</span>}
      </div>
    </div>
  )
}

/** system / light / dark — the phone's appearance picker, remembered per browser. */
function AppearancePicker() {
  const [current, setCurrent] = useState<Appearance>(readAppearance)
  useEffect(() => onAppearanceChange(() => setCurrent(readAppearance())), [])
  return (
    <span className="appearance">
      {(['system', 'light', 'dark'] as Appearance[]).map((a) => (
        <button key={a} className={a === current ? 'tab active' : 'tab'} onClick={() => setAppearance(a)}>
          {a}
        </button>
      ))}
    </span>
  )
}

/** Change this journal's master password, or catch up to a change another
 * device already made. The password never travels in a pairing ticket
 * (only the journal secret does) — every device needs telling out-of-band. */
function MasterPasswordRow() {
  const [mode, setMode] = useState<'rotate' | 'adopt'>('rotate')
  const [password, setPassword] = useState('')
  const [confirm, setConfirm] = useState('')
  const [busy, setBusy] = useState(false)
  const [msg, setMsg] = useState<string | null>(null)
  const [err, setErr] = useState<string | null>(null)

  async function submit() {
    setErr(null)
    setMsg(null)
    if (!password) {
      setErr('enter a password')
      return
    }
    if (mode === 'rotate' && password !== confirm) {
      setErr("passwords don't match")
      return
    }
    setBusy(true)
    try {
      if (mode === 'rotate') {
        await api.changeMasterPassword(password)
        setMsg('changed on this device — tell every other device the new password so they can catch up')
      } else {
        await api.adoptMasterPassword(password)
        setMsg('caught up — this device now uses the new password')
      }
      setPassword('')
      setConfirm('')
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  return (
    <div className="net-form">
      <label className="net-row">
        <input
          type="radio"
          name="master-password-mode"
          checked={mode === 'rotate'}
          onChange={() => setMode('rotate')}
        />
        change the password — this device sets a new one
      </label>
      <label className="net-row">
        <input
          type="radio"
          name="master-password-mode"
          checked={mode === 'adopt'}
          onChange={() => setMode('adopt')}
        />
        catch up — another device already changed it
      </label>
      <input
        type="password"
        placeholder={mode === 'rotate' ? 'new password' : 'the new password'}
        value={password}
        onChange={(e) => setPassword(e.target.value)}
      />
      {mode === 'rotate' && (
        <input
          type="password"
          placeholder="confirm new password"
          value={confirm}
          onChange={(e) => setConfirm(e.target.value)}
        />
      )}
      <div className="net-actions">
        <button className="ghost" disabled={busy} onClick={submit}>
          {busy ? 'working…' : mode === 'rotate' ? 'change password' : 'catch up'}
        </button>
      </div>
      {msg && <p className="hint">{msg}</p>}
      {err && <p className="error">{err}</p>}
    </div>
  )
}

/** MCP over QUIC: tickets for `memorious mcp-bridge`, so a chat client (Claude
 * Desktop/Code…) can use this peer while it is online. One key per bridge. */
function AgentsRow() {
  const [keys, setKeys] = useState<AgentKey[]>([])
  const [name, setName] = useState('')
  const [ticket, setTicket] = useState<{ name: string; ticket: string } | null>(null)
  const [copied, setCopied] = useState<string | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const agents = api.agents!

  const load = () => agents.list().then(setKeys).catch((e) => setErr(String(e)))
  useEffect(() => {
    load()
  }, [])

  async function mint() {
    setBusy(true)
    setErr(null)
    try {
      const t = await agents.mint(name.trim())
      setTicket({ name: name.trim(), ticket: t })
      setName('')
      load()
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  const copy = (text: string, what: string) => {
    navigator.clipboard.writeText(text)
    setCopied(what)
  }
  const snippet = (t: string) =>
    JSON.stringify({ mcpServers: { memorious: { command: 'memorious', args: ['mcp-bridge', t] } } }, null, 2)

  // Only a browser-served peer has an HTTP endpoint to connect to directly.
  const directUrl = api.needsAuth ? `${window.location.origin}/mcp` : null

  return (
    <div className="net-form">
      <div className="agent-help">
        <p className="hint">
          Give an AI client search, recent and add-a-note on this journal. Two ways to connect:
        </p>
        {directUrl && (
          <>
            <p>
              <strong>directly</strong> — in claude.ai (or any client with remote MCP + OAuth), add a custom connector
              with this URL. It will ask for this journal’s web password; changing the web password signs it out.
            </p>
            <div className="net-actions">
              <code className="agent-url">{directUrl}</code>
              <button className="ghost" onClick={() => copy(directUrl, 'url')}>
                {copied === 'url' ? 'copied' : 'copy url'}
              </button>
            </div>
          </>
        )}
        <p>
          <strong>through a bridge</strong> — works with any peer, no public address needed. Make a ticket below, then
          have your client run <code>memorious mcp-bridge &lt;ticket&gt;</code> (Claude Desktop / Claude Code: an MCP
          server with that command). Revoking a ticket cuts the bridge off.
        </p>
      </div>
      {keys.length === 0 && <p className="hint">no agents yet</p>}
      {keys.map((k) => (
        <div key={k.id} className="net-row">
          <span>{k.name}</span>
          <span className="hint">{' '}· {prettyDate(k.created_at)}</span>
          <button
            className="ghost"
            onClick={async () => {
              await agents.revoke(k.id)
              load()
            }}
          >
            revoke
          </button>
        </div>
      ))}
      <div className="net-actions">
        <input placeholder="name this agent (e.g. laptop Claude)" value={name} maxLength={80} onChange={(e) => setName(e.target.value)} />
        <button className="ghost" disabled={busy || !name.trim()} onClick={mint}>
          {busy ? 'working…' : 'new agent ticket'}
        </button>
      </div>
      {ticket && (
        <div>
          <p className="hint">
            ticket for “{ticket.name}” — shown once. It reaches this peer only while it is online.
          </p>
          <textarea readOnly rows={3} value={ticket.ticket} onFocus={(e) => e.currentTarget.select()} />
          <div className="net-actions">
            <button className="ghost" onClick={() => copy(ticket.ticket, 'ticket')}>
              {copied === 'ticket' ? 'copied' : 'copy ticket'}
            </button>
            <button className="ghost" onClick={() => copy(snippet(ticket.ticket), 'config')}>
              {copied === 'config' ? 'copied' : 'copy Claude config'}
            </button>
          </div>
        </div>
      )}
      {err && <p className="error">{err}</p>}
    </div>
  )
}

/** Keep this peer out of the network for a while: new address, no peers, no sync in or out. Nothing it has written or
 *  received is touched; it carries on alone, and can pair with the network again later. */
function IsolationRow({ isolated, onChange }: { isolated: boolean; onChange: () => void }) {
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  async function set(on: boolean) {
    if (on && !window.confirm('Isolate this peer? It gets a new address and forgets every peer, and syncs with nobody until you end isolation. Its events are not changed.')) return
    setBusy(true)
    setErr(null)
    try {
      await api.setIsolated!(on)
      onChange()
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }
  return (
    <>
      {isolated && <p className="hint">isolated — not syncing with anyone. new events stay on this peer.</p>}
      <button className="ghost" disabled={busy} onClick={() => void set(!isolated)}>
        {busy ? '…' : isolated ? 'end isolation' : 'isolate this peer…'}
      </button>
      {err && <p className="error">{err}</p>}
    </>
  )
}

/** What this device keeps: everything, or only what is visible (transcribed voice audio and redacted media are let go after a window). */
function HistoryRow({ status, onChange }: { status: Status; onChange: () => void }) {
  const [view, setView] = useState<RetentionView | null>(null)
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  useEffect(() => {
    void api.getRetention!().then(setView).catch(() => {})
  }, [status.retention?.voice_audio.mode])
  async function set(preset: 'keep_everything' | 'phone') {
    setBusy(true)
    setErr(null)
    try {
      setView(await api.setRetention!(preset))
      onChange()
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }
  const keeps = (view?.policy ?? status.retention)?.voice_audio.mode !== 'after_days'
  return (
    <>
      <p className="hint">{keeps ? 'keeping everything' : 'keeping what’s visible'}</p>
      <button className="ghost" disabled={busy} onClick={() => void set(keeps ? 'phone' : 'keep_everything')}>
        {busy ? '…' : keeps ? 'keep only what’s visible' : 'keep everything'}
      </button>
      {err && <p className="error">{err}</p>}
    </>
  )
}

const fmtBytes = (n: number) => (n >= 1e9 ? `${(n / 1e9).toFixed(1)} GB` : n >= 1e6 ? `${(n / 1e6).toFixed(1)} MB` : `${Math.max(1, Math.round(n / 1e3))} KB`)
const fmtLeft = (ms: number) => {
  const m = Math.max(0, Math.round((ms - Date.now()) / 60000))
  return m >= 120 ? `${Math.round(m / 60)} h left` : `${m} min left`
}

/** The lossless archive (every event as JSON, the JSON Schemas, the media in plain formats) as a download LINK: built in the
 *  background, then a secret, expiring, resumable URL that works from any machine (curl -C -, a browser, wget). */
function ArchiveRow() {
  const [opts, setOpts] = useState<ArchiveOptions>({ format: 'jsonl', media: true })
  const [ttl, setTtl] = useState(24)
  const [links, setLinks] = useState<ArchiveExport[]>([])
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  const [copied, setCopied] = useState<string | null>(null)

  const load = useCallback(async () => {
    try {
      setLinks(await api.listArchiveLinks!())
    } catch {}
  }, [])
  useEffect(() => {
    void load()
  }, [load])
  const running = links.some((l) => l.status === 'running')
  useEffect(() => {
    if (!running) return
    const t = window.setInterval(() => void load(), 1500)
    return () => window.clearInterval(t)
  }, [running, load])

  async function create() {
    setBusy(true)
    setErr(null)
    try {
      await api.createArchiveLink!({ ...opts, ttlHours: ttl })
      await load()
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }
  async function revoke(id: string) {
    setErr(null)
    try {
      await api.deleteArchiveLink!(id)
      await load()
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    }
  }
  const url = (l: ArchiveExport) => `${window.location.origin}${l.link}`
  async function copy(l: ArchiveExport) {
    await navigator.clipboard.writeText(url(l))
    setCopied(l.id)
    window.setTimeout(() => setCopied((c) => (c === l.id ? null : c)), 2000)
  }

  return (
    <>
      <button className="ghost" disabled={busy || running} onClick={create}>
        {running ? 'building archive…' : 'create download link'}
      </button>
      <label className="row">
        <input type="checkbox" checked={opts.media} onChange={(e) => setOpts({ ...opts, media: e.target.checked })} /> media
      </label>
      <label className="row">
        <input type="checkbox" checked={opts.format === 'json'} onChange={(e) => setOpts({ ...opts, format: e.target.checked ? 'json' : 'jsonl' })} /> one json array (not jsonl)
      </label>
      <label className="row">
        link lives for{' '}
        <select value={ttl} onChange={(e) => setTtl(Number(e.target.value))}>
          <option value={1}>1 hour</option>
          <option value={24}>24 hours</option>
          <option value={168}>7 days</option>
        </select>
      </label>
      {err && <p className="error">{err}</p>}
      {links.map((l) => (
        <div key={l.id} className="hint">
          {l.status === 'running' && (
            <span>
              building…{' '}
              {l.progress && l.progress.media_total > 0
                ? `${l.progress.media_done}/${l.progress.media_total} media · ${fmtBytes(l.progress.bytes)}`
                : l.progress
                  ? `${l.progress.events} events`
                  : ''}
            </span>
          )}
          {l.status === 'failed' && <span className="error">failed: {l.error}</span>}
          {l.status === 'ready' && (
            <>
              <a href={url(l)} download>
                {l.name}
              </a>{' '}
              · {fmtBytes(l.size)} · {fmtLeft(l.expires_ms)}{' '}
              <button className="ghost" onClick={() => void copy(l)}>
                {copied === l.id ? 'copied' : 'copy link'}
              </button>
            </>
          )}{' '}
          {l.status !== 'running' && (
            <button className="ghost" onClick={() => void revoke(l.id)}>
              delete
            </button>
          )}
        </div>
      ))}
    </>
  )
}

/** Export the journal as a folder of markdown by day plus media (desktop). */
function ExportRow() {
  const [busy, setBusy] = useState(false)
  const [report, setReport] = useState<ExportReport | null>(null)
  const [err, setErr] = useState<string | null>(null)

  async function run() {
    setBusy(true)
    setErr(null)
    try {
      setReport(await api.exportJournal!())
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  function reveal(path: string) {
    void import('@tauri-apps/plugin-opener').then((m) => m.revealItemInDir(path))
  }

  return (
    <>
      <button className="ghost" disabled={busy} onClick={run}>
        {busy ? 'exporting…' : 'export journal…'}
      </button>
      <p className="hint">
        a folder of markdown by day plus the media this computer holds. exporting again updates it in place.
      </p>
      {report && (
        <p className="hint">
          {report.days} day{report.days === 1 ? '' : 's'} · {report.media} media file{report.media === 1 ? '' : 's'} →{' '}
          <span className="mono">{report.path}</span>{' '}
          <button className="ghost" onClick={() => reveal(report.path)}>
            show folder
          </button>
        </p>
      )}
      {err && <p className="error">{err}</p>}
    </>
  )
}

/** Forget the passcode cached in this browser. Doesn't touch the server or
 * the journal — just returns to the passcode screen. */
function LogoutRow() {
  return (
    <>
      <button className="ghost" onClick={() => api.logout!()}>
        log out
      </button>
      <p className="hint">forgets the web password saved in this browser. the journal is untouched.</p>
    </>
  )
}

/** Delete this peer's copy of the journal; asks once, in place. On the
 * browser this also takes the server offline (see `resetDevice`'s doc in
 * types.ts) — a materially bigger consequence than desktop's in-place
 * return to setup, so the copy and the confirmation branch on `needsAuth`. */
function ResetRow() {
  const [confirming, setConfirming] = useState(false)
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  const web = api.needsAuth

  async function reset() {
    setBusy(true)
    setErr(null)
    try {
      await api.resetDevice!()
      window.dispatchEvent(new Event('journal:reset')) // back to first run: a blank client, no restart needed
    } catch (e) {
      setErr(e instanceof Error ? e.message : String(e))
      setBusy(false)
    }
  }

  if (!confirming) {
    return (
      <>
        <button className="ghost danger" onClick={() => setConfirming(true)}>
          reset this {web ? 'server' : 'device'}
        </button>
        <p className="hint">
          {web
            ? "deletes this server's copy: web password, data and peers. other devices keep theirs."
            : "deletes this computer's copy. other devices keep theirs."}
        </p>
      </>
    )
  }
  return (
    <>
      <p>
        {web
          ? "Delete this server's journal, web password and peers? Other devices keep theirs. " +
            'Anything captured here and not yet synced is lost. It becomes a blank client that whoever opens it can set up or join a peer with. There is no undo.'
          : 'Delete this computer’s copy of the journal? Other devices keep theirs. Anything captured ' +
            'here and not yet synced is lost. There is no undo.'}
      </p>
      <div className="net-actions">
        <button className="danger" disabled={busy} onClick={reset}>
          {busy ? 'deleting…' : web ? 'delete journal on this server' : 'delete journal on this computer'}
        </button>
        <button className="ghost" disabled={busy} onClick={() => setConfirming(false)}>
          cancel
        </button>
      </div>
      {err && <p className="error">{err}</p>}
    </>
  )
}

const STATE_LABEL: Record<HolderState, string> = { has: 'has it', lacks: 'lacks it', released: 'let it go', unknown: "hasn't said" }

/** Is the whole network accounted for? Every media file that is not held by somebody, grouped by the device that made it: who has
 *  it, who lacks it, who let it go, who has not said. The ways out are here too: declare a file lost, retire a device that is gone
 *  for good, clear this device's voice notes. */
function MediaAccounting() {
  const [data, setData] = useState<{ items: BlobAccountItem[]; self: string } | null>(null)
  const [err, setErr] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const load = useCallback(() => {
    void api.mediaAccounting!().then(setData).catch((e) => setErr(e instanceof Error ? e.message : String(e)))
  }, [])
  useEffect(() => { load() }, [load])
  if (!data) return err ? <p className="error">{err}</p> : null

  const name = (id: string, n: string | null) => n ?? `${id.slice(0, 8)}…${id.slice(-4)}`
  const attention = data.items.filter((i) => i.verdict !== 'held')
  const held = data.items.length - attention.length
  const groups = new Map<string, BlobAccountItem[]>()
  for (const i of attention) groups.set(i.origin, [...(groups.get(i.origin) ?? []), i])

  async function act(work: () => Promise<unknown>) {
    setBusy(true); setErr(null)
    try { await work(); load() } catch (e) { setErr(e instanceof Error ? e.message : String(e)) } finally { setBusy(false) }
  }
  const lost = (i: BlobAccountItem) => api.markMediaLost!(i.hash, 'no device that holds it is known')

  return (
    <div>
      <p>
        {attention.length === 0
          ? `Every media file is held by a device (${held}).`
          : `${held} held · ${attention.filter((i) => i.verdict === 'nowhere').length} nowhere · ${attention.filter((i) => i.verdict === 'unknown').length} waiting on a device`}
      </p>
      {[...groups.entries()].map(([origin, items]) => {
        const nowhere = items.filter((i) => i.verdict === 'nowhere')
        const silent = new Map<string, string>()
        for (const i of items) for (const d of i.devices) if (d.state === 'unknown') silent.set(d.device_id, name(d.device_id, d.name))
        return (
          <div key={origin} style={{ marginBottom: 12 }}>
            <b>From {name(origin, items[0].origin_name)}</b> ({items.length}){' '}
            {nowhere.length > 1 && (
              <button className="ghost" disabled={busy} onClick={() => void act(async () => { for (const i of nowhere) await lost(i) })}>
                declare all {nowhere.length} lost
              </button>
            )}{' '}
            {origin !== data.self && (
              <button className="ghost danger" disabled={busy} onClick={() => void act(() => api.retireDevice!(origin))}>
                retire this device
              </button>
            )}
            {items.map((i) => (
              <div key={i.hash} className="hint">
                {i.kind} · {new Date(i.recorded_at).toLocaleDateString()}{i.bytes ? ` · ${Math.max(1, Math.round(i.bytes / 1024))} KB` : ''}
                {' — '}
                {i.devices.map((d) => `${name(d.device_id, d.name)} ${STATE_LABEL[d.state]}`).join(' · ')}{' '}
                {i.verdict === 'nowhere' && (
                  <button className="ghost" disabled={busy} onClick={() => void act(() => lost(i))}>declare lost</button>
                )}
                {i.verdict === 'unknown' && silent.size > 0 && <span> · waiting on {[...silent.values()].join(', ')}</span>}
              </div>
            ))}
          </div>
        )
      })}
      <ClearVoice onDone={load} />
      {err && <p className="error">{err}</p>}
    </div>
  )
}

/** Clear this device's voice notes from `oldest` (or a date) to `now` (or a date). Voice notes only — not music, photos or video. The
 *  entries and their transcripts stay; other devices are told, so they stop asking this one for the audio. */
function ClearVoice({ onDone }: { onDone: () => void }) {
  const [open, setOpen] = useState(false)
  const [from, setFrom] = useState('')
  const [to, setTo] = useState('')
  const [count, setCount] = useState<number | null>(null)
  const [busy, setBusy] = useState(false)
  const [err, setErr] = useState<string | null>(null)
  const bound = (v: string, dflt: 'oldest' | 'now'): GcBound => (v ? new Date(v).getTime() : dflt)
  useEffect(() => {
    if (!open) return
    setCount(null)
    void api.gcVoice!(bound(from, 'oldest'), bound(to, 'now'), true).then((r) => setCount(r.released)).catch(() => {})
  }, [open, from, to])
  if (!open) return <button className="ghost" onClick={() => setOpen(true)}>clear voice notes…</button>
  async function run() {
    setBusy(true); setErr(null)
    try { await api.gcVoice!(bound(from, 'oldest'), bound(to, 'now')); setOpen(false); onDone() } catch (e) { setErr(e instanceof Error ? e.message : String(e)) } finally { setBusy(false) }
  }
  return (
    <div>
      <label className="row">from <input type="date" value={from} onChange={(e) => setFrom(e.target.value)} /> {from ? '' : '(oldest)'}</label>
      <label className="row">to <input type="date" value={to} onChange={(e) => setTo(e.target.value)} /> {to ? '' : '(now)'}</label>
      <p>{count === null ? '…' : `${count} voice note${count === 1 ? '' : 's'} will be cleared from this device.`}</p>
      <button className="danger" disabled={busy || !count} onClick={() => void run()}>clear</button>{' '}
      <button className="ghost" disabled={busy} onClick={() => setOpen(false)}>cancel</button>
      {err && <p className="error">{err}</p>}
    </div>
  )
}

function BackgroundRow() {
  const [state, setState] = useState<'direct' | 'background' | 'stopped' | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const refresh = () => api.background!.status().then((s) => {
    setState(s.mode)
    setError(s.error ?? null)
  }).catch((e) => {
    setState('stopped')
    setError(String(e))
  })
  useEffect(() => { refresh() }, [])
  async function act(action: () => Promise<void>) {
    setBusy(true); setError(null)
    try { await action(); await refresh() } catch (e) { setError(e instanceof Error ? e.message : String(e)) }
    finally { setBusy(false) }
  }
  if (state === null) return <span className="hint">checking…</span>
  if (state === 'background') return <>
    <span>running in the background</span>{' '}
    <button className="ghost" disabled={busy} onClick={() => act(() => api.background!.disable())}>stop background mode</button>
    {error && <p className="error">{error}</p>}
  </>
  if (state === 'stopped') return <>
    <span className="behind">background daemon stopped</span>{' '}
    <button className="ghost" disabled={busy} onClick={() => act(() => api.background!.reclaim())}>take ownership back</button>
    {error && <p className="hint">{error}</p>}
  </>
  return <>
    <span>this app owns the journal</span>{' '}
    <button className="ghost" disabled={busy} onClick={() => act(() => api.background!.enable())}>run in the background</button>
    {error && <p className="error">{error}</p>}
  </>
}

function PttRow() {
  const [status, setStatus] = useState<import('../api').PttStatus | null>(null)
  const [enabled, setEnabled] = useState(false)
  const [key, setKey] = useState('KEY_RIGHTCTRL')
  const [apiKey, setApiKey] = useState('')
  const [message, setMessage] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const refresh = () => api.ptt!.status().then((next) => {
    setStatus(next); setEnabled(next.enabled); setKey(next.key)
  }).catch((e) => setMessage(e instanceof Error ? e.message : String(e)))
  useEffect(() => { refresh() }, [])
  async function save() {
    setBusy(true); setMessage(null)
    try {
      await api.ptt!.configure({ enabled, key, api_key: apiKey || undefined, stt_model: status!.stt_model, cleanup_model: status!.cleanup_model })
      setApiKey(''); await refresh()
      setMessage('saved — restart background mode to apply the worker change')
    } catch (e) { setMessage(e instanceof Error ? e.message : String(e)) }
    finally { setBusy(false) }
  }
  if (!status) return <span className="hint">checking…</span>
  if (!status.available) return <span className="hint">available when background mode is running</span>
  if (!status.supported) return <span className="hint">not bundled for this desktop platform</span>
  const worker = status.worker
  return <div className="ptt-settings">
    <label><input type="checkbox" checked={enabled} onChange={(e) => setEnabled(e.target.checked)} /> enable push-to-talk</label>
    <label>key <input value={key} onChange={(e) => setKey(e.target.value)} placeholder="KEY_RIGHTCTRL" /></label>
    <label>transcription API key <input type="password" value={apiKey} onChange={(e) => setApiKey(e.target.value)} placeholder={status.api_key_configured ? 'stored (leave blank to keep)' : 'required to enable'} /></label>
    <button className="ghost" disabled={busy} onClick={save}>{busy ? 'saving…' : 'save PTT settings'}</button>
    {worker && <p className="hint">worker: {worker.state ?? 'unknown'}{worker.queued ? ` · ${worker.queued} queued` : ''}{worker.error ? ` · ${worker.error}` : ''}</p>}
    {status.restart_required && <p className="hint">worker starts with background mode</p>}
    {message && <p className="hint">{message}</p>}
  </div>
}

export function StatusView() {
  const [status, setStatus] = useState<Status | null>(null)
  const [error, setError] = useState(false)
  const [copied, setCopied] = useState(false)
  const [ticketIn, setTicketIn] = useState('')
  const [syncMsg, setSyncMsg] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const [rotateKeep, setRotateKeep] = useState<Record<string, boolean> | null>(null)
  const [rotating, setRotating] = useState(false)
  const [downloads, setDownloads] = useState<DownloadFile[]>([])

  const [history, setHistory] = useState<PeerHistory[] | undefined>(undefined)
  const [now, setNow] = useState(() => Date.now())

  // How many of the status slices have arrived, for the progress bar (the page shows from the first one).
  const [progress, setProgress] = useState<{ done: number; total: number } | null>(null)
  const runId = useRef(0)

  const refresh = () => {
    setNow(Date.now())
    api.peersHistory?.().then((h) => setHistory(h.peers)).catch(() => {})
    if (!api.statusPart) return api.status().then(setStatus).catch(() => setError(true))
    // The cheap facts first, so the page is there at once; each slow slice (log scans, disk, peers) fills in as it arrives.
    const id = ++runId.current
    const part = api.statusPart
    const slices = ['core', 'health', 'peers', 'newest', 'timeline', 'trash', 'media', 'storage']
    let done = 0
    setProgress({ done, total: slices.length })
    const merge = (p: Partial<Status>) => setStatus((prev) => ({ entries: 0, trash: 0, heads: {}, ...prev, ...p }) as Status)
    const finish = () => {
      done++
      if (runId.current === id) setProgress(done >= slices.length ? null : { done, total: slices.length })
    }
    // A server without the slice endpoints answers them with the page itself: then load the whole status the old way.
    const whole = () =>
      api.status().then((st) => {
        if (runId.current === id) { setStatus(st); setProgress(null) }
      })
    return part('core')
      .then(
        (c) => {
          if (runId.current === id) merge(c)
          finish()
          return Promise.all(
            slices.slice(1).map((name) =>
              part(name)
                .then((p) => {
                  if (runId.current === id) merge(p)
                })
                .catch(() => {})
                .finally(finish),
            ),
          )
        },
        () => whole(),
      )
      .then(() => undefined)
      .catch(() => {
        if (runId.current === id) { setError(true); setProgress(null) }
      })
  }

  useEffect(() => {
    refresh()
    api.downloads?.().then(setDownloads).catch(() => {})
    const t = setInterval(refresh, 30_000)
    return () => clearInterval(t)
  }, [])

  // endpoint_id → outcome of the latest probe round; 'probing' while in flight.
  const [pings, setPings] = useState<Record<string, PeerPing> | 'probing' | null>(null)

  async function pingPeers() {
    setPings('probing')
    try {
      const results = await api.pingPeers()
      setPings(Object.fromEntries(results.map((p) => [p.endpoint_id, p])))
      refresh() // a successful probe refreshes last-contact and transports
    } catch {
      setPings(null)
    }
  }

  async function syncNow() {
    if (!api.syncNow) return
    setBusy(true)
    setSyncMsg(null)
    try {
      const r = await api.syncNow(ticketIn.trim() || undefined)
      setSyncMsg(`sent ${r.sent ?? 0}, received ${r.received}, blobs ${r.blobs}`)
      refresh()
    } catch (e) {
      setSyncMsg(e instanceof Error ? e.message : String(e))
    } finally {
      setBusy(false)
    }
  }

  if (error) return <main className="stream"><p className="error">could not load status</p></main>
  if (!status) return <main className="stream" />

  const names = status.names ?? {}
  const rows = deviceRows(status)
  const health = status.health

  return (
    <main className="stream status">
      {progress && (
        <div className="status-progress" role="progressbar" aria-valuemin={0} aria-valuemax={progress.total} aria-valuenow={progress.done}>
          <div style={{ width: `${(progress.done / progress.total) * 100}%` }} />
        </div>
      )}
      <h2>
        peers
        {health && (
          <span className="health-glyph" title={
            health.color === 'green' ? (
              health.required_peers === 0 && health.peers > 0 ? 'no peer is required' : 'every required peer holds everything'
            ) :
            health.color === 'yellow' ? (
              (health.peers_behind ?? 0) > 0
                ? `${health.peers_behind} required peer${health.peers_behind === 1 ? '' : 's'} behind (events or media)`
                : 'local entries not yet picked up by any peer'
            ) :
            'a required peer has been out of touch for 48h+'
          }>
            <NetworkGlyph health={health.color as Health} />
          </span>
        )}
      </h2>

      {status.newer_version && (
        <p className="update-banner">
          a peer is running v{status.newer_version} — this device is on v{status.version ?? '?'}
        </p>
      )}

      <KnockList knocks={status.knocks ?? []} onChanged={refresh} />
      <section className="net-card">
        <div className="net-head">
          <h3 style={{ margin: 0 }}>network</h3>
          {status.network && <span className="net-name" title="Changes when the network is rotated. Every peer should show the same name.">{status.network}</span>}
        </div>
        {status.ticket && (
          <div className="net-row">
            <button
              className="ghost"
              onClick={() => {
                navigator.clipboard.writeText(status.ticket!)
                setCopied(true)
              }}
            >
              {copied ? 'ticket copied' : 'copy invite ticket'}
            </button>
          </div>
        )}
        {api.syncNow && (
          <div className="net-row">
            <input
              placeholder="peer ticket (blank = last used)"
              value={ticketIn}
              onChange={(e) => setTicketIn(e.target.value)}
            />
            <button className="ghost" disabled={busy} onClick={syncNow}>
              {busy ? 'connecting…' : 'connect'}
            </button>
          </div>
        )}
        {syncMsg && <p className="hint" style={{ margin: 0 }}>{syncMsg}</p>}
        {api.rotateNetwork && (
          <div className="net-row rotate-row">
            {!rotateKeep ? (
              <button className="ghost" onClick={() => setRotateKeep(Object.fromEntries((status.peers ?? []).map((p) => [p.endpoint_id, true])))}>
                rotate network…
              </button>
            ) : (
              <>
                {(status.peers ?? []).map((p) => (
                  <label key={p.endpoint_id} className="rotate-pick">
                    <input
                      type="checkbox"
                      checked={rotateKeep[p.endpoint_id] !== false}
                      onChange={(e) => setRotateKeep({ ...rotateKeep, [p.endpoint_id]: e.target.checked })}
                    />
                    {(p.device_id && names[p.device_id]) || shortId(p.device_id ?? p.endpoint_id)}
                  </label>
                ))}
                <div className="rotate-actions">
                  <button
                    className="ghost danger"
                    disabled={rotating}
                    onClick={() => {
                      const keep = (status.peers ?? []).filter((p) => rotateKeep[p.endpoint_id] !== false).map((p) => p.endpoint_id)
                      setRotating(true)
                      void api.rotateNetwork!(keep).then(() => { setRotateKeep(null); return refresh() }).finally(() => setRotating(false))
                    }}
                  >
                    {rotating ? 'rotating…' : `rotate, keeping ${(status.peers ?? []).filter((p) => rotateKeep[p.endpoint_id] !== false).length + 1} devices`}
                  </button>
                  <button className="ghost" disabled={rotating} onClick={() => setRotateKeep(null)}>cancel</button>
                </div>
              </>
            )}
          </div>
        )}
      </section>
      <PeerCards
        onProbe={api.probePeer ? (id) => api.probePeer!(id).then((r) => r.text) : undefined}
        status={status}
        history={history}
        now={now}
        nameOf={(p) => (p.device_id ? names[p.device_id] ?? shortId(p.device_id) : shortId(p.endpoint_id))}
        buildText={(p) => buildLabel(p.device_id ? status.builds?.[p.device_id] : undefined)?.text ?? null}
        onPing={pingPeers}
        pinging={pings === 'probing'}
        renderTools={(p) => (
          <div className="pc-tools">
            {p.device_id && <NameEditor deviceId={p.device_id} name={names[p.device_id]} onSaved={refresh} />}
            <div className="pc-seg" role="group" aria-label="required or optional">
              <button aria-pressed={p.required !== false} onClick={() => api.setPeerRequired(p.endpoint_id, true).then(refresh)}>Required</button>
              <button aria-pressed={p.required === false} onClick={() => api.setPeerRequired(p.endpoint_id, false).then(refresh)}>Optional</button>
            </div>
            <button
              className="ghost danger"
              onClick={() => {
                if (window.confirm(`Remove ${p.device_id ? names[p.device_id] ?? shortId(p.device_id) : shortId(p.endpoint_id)}? It can knock again later; rotate the network to shut a device out for good.`)) {
                  void api.removePeer(p.endpoint_id).then(refresh)
                }
              }}
            >
              remove
            </button>
          </div>
        )}
      />

      <h3>
        devices
        {(status.peers ?? []).length > 0 && (
          <button className="ghost ping" onClick={pingPeers} disabled={pings === 'probing'}
            title="probe every known peer — reachable means able to sync right now">
            {pings === 'probing' ? 'pinging…' : '⇄ ping peers'}
          </button>
        )}
      </h3>
      <ul className="devices">
        {rows.filter((row) => !row.peer).map((row) => (
          <li key={row.key}>
            <span className="device-line">
              {row.isSelf ? '● ' : '○ '}
              {row.deviceId ? (
                <NameEditor deviceId={row.deviceId} name={row.name} onSaved={refresh} />
              ) : (
                <span className="mono">{shortId(row.key)}</span>
              )}
              {!row.isSelf && row.peer && <RequiredToggle peer={row.peer} onSaved={refresh} />}
            </span>
            <span className="device-meta hint">
              {row.deviceId && status.joins?.[row.deviceId] !== undefined && (
                <span>{joinLabel(row.isSelf, status.joins[row.deviceId])}</span>
              )}
              {row.isSelf && (
                <span>
                  this device{row.headSeq !== undefined && ` · ${row.headSeq} events`}
                  {status.media && ` · media ${status.media.held} of ${status.media.referenced}`}
                  {status.media && status.media.evictable > 0 && ` (${status.media.evictable} let go by policy)`}
                  {status.media && !!status.media.lost && ` · ${status.media.lost} lost for good`}
                </span>
              )}
              {!row.isSelf && row.peer && (
                <>
                  <span>{discoveryLabel(row.peer)}</span>
                  <span>{transportLabel(row.peer)}</span>
                  {pings && pings !== 'probing' && pings[row.peer.endpoint_id] && (
                    <PingLine ping={pings[row.peer.endpoint_id]} />
                  )}
                  {(() => {
                    const h = holdingsLabel(row.peer, status)
                    return <span className={h.behind ? 'behind' : undefined}>{h.text}</span>
                  })()}
                  {row.headSeq !== undefined && <span>{row.headSeq} events in the log</span>}
                </>
              )}
              {!row.isSelf && !row.peer && (
                <span>known from the log only{row.headSeq !== undefined && ` · ${row.headSeq} events`}</span>
              )}
              {(() => {
                const b = buildLabel(row.deviceId ? status.builds?.[row.deviceId] : undefined)
                return b && <span className={b.behind ? 'behind' : undefined}>{b.text}</span>
              })()}
            </span>
          </li>
        ))}
      </ul>

      <dl>
        {status.timeline && (
          <>
            <dt>journal</dt>
            <dd>
              {status.timeline.entries} entries ({status.trash} in trash)
              {status.timeline.first_recorded_at != null && status.timeline.last_recorded_at != null && (
                <span className="hint">
                  {' '}· {prettyDate(status.timeline.first_recorded_at)} → {prettyDate(status.timeline.last_recorded_at)}
                </span>
              )}
            </dd>
          </>
        )}
        {status.storage && (
          <>
            <dt>storage</dt>
            <dd>
              {prettySize(status.storage.blobs_bytes + status.storage.db_bytes)}
              <span className="hint">
                {' '}({prettySize(status.storage.blobs_bytes)} media store · {prettySize(status.storage.db_bytes)} database)
              </span>
            </dd>
          </>
        )}
        {status.net && (
          <>
            <dt>network</dt>
            <dd>
              <NetworkForm net={status.net} onSaved={refresh} />
            </dd>
          </>
        )}
        {api.agents && (
          <>
            <dt>AI agents (MCP)</dt>
            <dd>
              <AgentsRow />
            </dd>
          </>
        )}
        <dt>master password</dt>
        <dd>
          <MasterPasswordRow />
        </dd>
        {api.getRetention && (
          <>
            <dt>history</dt>
            <dd>
              <HistoryRow status={status} onChange={refresh} />
            </dd>
          </>
        )}
        {api.setIsolated && (
          <>
            <dt>isolation</dt>
            <dd>
              <IsolationRow isolated={!!status.isolated} onChange={refresh} />
            </dd>
          </>
        )}
        <dt>appearance</dt>
        <dd>
          <AppearancePicker />
        </dd>
        {api.createArchiveLink && (
          <>
            <dt>archive</dt>
            <dd>
              <ArchiveRow />
            </dd>
          </>
        )}
        {api.exportJournal && (
          <>
            <dt>export</dt>
            <dd>
              <ExportRow />
            </dd>
          </>
        )}
        {api.mediaAccounting && (
          <>
            <dt>media</dt>
            <dd><MediaAccounting /></dd>
          </>
        )}
        {api.background && (
          <>
            <dt>background</dt>
            <dd><BackgroundRow /></dd>
          </>
        )}
        {api.ptt && (
          <>
            <dt>push-to-talk</dt>
            <dd><PttRow /></dd>
          </>
        )}
        {api.logout && (
          <>
            <dt>session</dt>
            <dd>
              <LogoutRow />
            </dd>
          </>
        )}
        {api.resetDevice && (
          <>
            <dt>reset</dt>
            <dd>
              <ResetRow />
            </dd>
          </>
        )}
        {downloads.length > 0 && (
          <>
            <dt>get the apps</dt>
            <dd>
              <ul className="downloads">
                {downloads.map((f) => (
                  <li key={f.name}>
                    <a href={f.url} download={f.name}>
                      {prettyName(f.name)}
                    </a>{' '}
                    <span className="hint">{prettySize(f.size)}</span>
                  </li>
                ))}
              </ul>
            </dd>
          </>
        )}
        <dt>build</dt>
        <dd>
          v{status.version ?? '?'} <span className="hint">· {status.git_sha ?? '?'} · built {status.build_date ?? '?'}</span>
        </dd>
      </dl>
      <p className="hint">
        a peer's status is only as fresh as our last contact with it.
      </p>
    </main>
  )
}
