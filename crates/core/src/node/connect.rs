//! How one peer reaches another: an ordered ladder of channels, tried the same way every time, with a record of what was tried.
//!
//! A device is named only by its endpoint id; where it can be reached comes from several places, each a *channel*:
//!
//! | channel  | where the address comes from                                              |
//! |----------|----------------------------------------------------------------------------|
//! | `given`  | the caller: a pairing ticket, or the address stored at the last handshake  |
//! | `recent` | addresses that worked before (a small cache per peer, newest first)       |
//! | `known`  | the address stored at the last handshake, when it differs from `given`    |
//! | `bonjour`| the peer announced itself on this network (DNS-SD `_memorious._udp`)      |
//! | `lan`    | iroh's own local-network discovery (mDNS): direct addresses only          |
//! | `dns`    | public address lookup (n0 DNS/pkarr): home relay and direct addresses     |
//! | `relay`  | the home relay alone, from any relay URL we know, no direct addresses     |
//! | `auto`   | the id alone: iroh's own lookup and hole punching decide                  |
//!
//! `connect_ladder` starts the channels in that order, each [`STAGGER`] after the one before, and the first to connect wins; the others
//! are dropped. (The `relay` channel is for the debug probe only: iroh already races the relay against direct paths inside one dial, so a
//! separate relay dial only adds load to the relay. A peer that has failed several dials in a row gets just `given`, `bonjour` and `auto`,
//! until one works, so a dead peer does not cost seven dials a round.) Two channels that resolve to the same address are tried once. Every attempt, win or not, goes in a [`ConnectReport`]
//! kept per peer (the Peers page shows the last one), and a peer that synced has the address it actually used remembered for next time.
//! `probe_peer` is the verbose version for the debug screen: every channel on its own, one after another, nothing skipped.

use std::collections::VecDeque;

use futures_util::stream::FuturesUnordered;
use iroh::address_lookup::{AddressLookup, DnsAddressLookup};
use iroh::{EndpointId, TransportAddr};
#[cfg(not(target_os = "ios"))]
use iroh_mdns_address_lookup::MdnsAddressLookup;
use n0_future::StreamExt;

use super::*;

/// Delay between starting one channel and the next.
const STAGGER: Duration = Duration::from_millis(1200);
/// Longest a single connect may take.
const STEP_TIMEOUT: Duration = Duration::from_secs(8);
/// How long to wait for a local-network announcement.
#[cfg_attr(target_os = "ios", allow(dead_code))]
const RESOLVE_LAN: Duration = Duration::from_millis(2500);
/// How long to wait for the public lookup.
const RESOLVE_DNS: Duration = Duration::from_secs(4);
/// Per-channel budget in the debug probe, which is not racing anything.
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
const CACHE_MAX: usize = 6;
const CACHE_TRY: usize = 2;
/// After this many failed dials in a row a peer is dialled the light way (see `plan_steps`) until one works.
const LIGHT_AFTER: usize = 2;
const REPORTS_KEPT: usize = 8;
const CACHE_KEY: &str = "addr_cache:";

/// The address-lookup services this endpoint was built with, kept so a channel can ask one of them alone.
#[derive(Clone, Default)]
pub(super) struct Resolvers {
    #[cfg(not(target_os = "ios"))]
    pub mdns: Option<MdnsAddressLookup>,
    pub dns: Option<Arc<DnsAddressLookup>>,
}

impl Resolvers {
    /// Whether this endpoint can ask the local network by itself (never on iOS: Swift does DNS-SD and hands hints in).
    fn has_mdns(&self) -> bool {
        #[cfg(not(target_os = "ios"))]
        return self.mdns.is_some();
        #[cfg(target_os = "ios")]
        false
    }
}

/// One channel's try.
#[derive(Debug, Clone, Serialize)]
pub struct ChannelAttempt {
    pub channel: String,
    /// What was dialled, in words.
    pub target: String,
    /// When it started, ms after the ladder started.
    pub at_ms: u64,
    pub took_ms: u64,
    pub ok: bool,
    /// "connected", "failed: …", "skipped: …", or "not needed".
    pub outcome: String,
    #[serde(skip)]
    order: usize,
}

/// What one dial of a peer did.
#[derive(Debug, Clone, Serialize)]
pub struct ConnectReport {
    pub at_ms: i64,
    pub winner: Option<String>,
    pub total_ms: u64,
    pub attempts: Vec<ChannelAttempt>,
}

/// An address that worked.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedAddr {
    pub addr: AddrWire,
    pub channel: String,
    pub at_ms: i64,
    pub rtt_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChannelProbe {
    pub channel: String,
    /// What this channel is.
    pub about: String,
    /// What it found (addresses), before any connect.
    pub found: Vec<String>,
    pub took_ms: u64,
    pub ok: bool,
    pub outcome: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProbeReport {
    pub at_ms: i64,
    pub peer: String,
    pub device: Option<String>,
    /// Our side: endpoint id, address, relay, and which discovery is on.
    pub local: Vec<String>,
    /// Addresses on file for the peer.
    pub on_file: Vec<String>,
    pub channels: Vec<ChannelProbe>,
    /// The last real dials, newest first.
    pub recent: Vec<ConnectReport>,
    pub summary: String,
}

#[derive(Debug, Clone)]
enum Plan {
    Fixed(&'static str, EndpointAddr),
    Lan,
    Dns,
    /// A channel that has nothing to dial here, kept in the debug report so the reason shows.
    Absent(&'static str, String),
}

/// The order channels are listed in, for the report.
const ORDER: [&str; 8] = ["given", "recent", "known", "bonjour", "lan", "dns", "relay", "auto"];

impl Plan {
    fn name(&self) -> &'static str {
        match self {
            Plan::Absent(n, _) => n,
            Plan::Fixed(n, _) => n,
            Plan::Lan => "lan",
            Plan::Dns => "dns",
        }
    }
}

fn about(channel: &str) -> &'static str {
    match channel {
        "given" => "address supplied by the caller: a pairing ticket, or the address stored at the last handshake",
        "recent" => "an address that worked before",
        "known" => "the address stored at the last handshake",
        "bonjour" => "the peer announced itself on this network (DNS-SD, service _memorious._udp)",
        "lan" => "iroh's own local-network discovery (mDNS), direct addresses only",
        "dns" => "public address lookup (n0 DNS / pkarr): home relay and direct addresses",
        "relay" => "the peer's home relay alone, no direct addresses",
        "auto" => "the id alone: iroh's own lookup and hole punching decide",
        _ => "",
    }
}

fn summarize(addr: &EndpointAddr) -> String {
    let relays: Vec<String> = addr.relay_urls().map(|u| u.to_string()).collect();
    let ips: Vec<String> = addr.ip_addrs().map(|a| a.to_string()).collect();
    if relays.is_empty() && ips.is_empty() {
        return "id only".into();
    }
    let mut parts = Vec::new();
    if !relays.is_empty() {
        parts.push(format!("relay {}", relays.join(", ")));
    }
    if !ips.is_empty() {
        parts.push(format!("direct {}", ips.join(", ")));
    }
    parts.join(" + ")
}

fn list(addr: &EndpointAddr) -> Vec<String> {
    let mut v: Vec<String> = addr.relay_urls().map(|u| format!("relay {u}")).collect();
    v.extend(addr.ip_addrs().map(|a| format!("direct {a}")));
    v
}

impl Journal {
    /// Addresses that worked for this peer, newest first.
    pub fn addr_cache(&self, endpoint_id: &str) -> Vec<CachedAddr> {
        self.store
            .meta_get(&format!("{CACHE_KEY}{endpoint_id}"))
            .ok()
            .flatten()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    /// Remember an address that worked (replacing an older entry for the same address), keeping the newest few.
    pub(crate) fn remember_good_addr(&self, endpoint_id: &str, addr: &EndpointAddr, channel: &str, rtt_ms: u64) {
        if addr.addrs.is_empty() {
            return;
        }
        let mut cache = self.addr_cache(endpoint_id);
        let wire = AddrWire::from_addr(addr);
        cache.retain(|c| c.addr.to_addr().map(|a| a != *addr).unwrap_or(false));
        cache.insert(0, CachedAddr { addr: wire, channel: channel.into(), at_ms: unix_now_ms(), rtt_ms });
        cache.truncate(CACHE_MAX);
        if let Ok(json) = serde_json::to_vec(&cache) {
            let _ = self.store.meta_set(&format!("{CACHE_KEY}{endpoint_id}"), &json);
        }
    }
}

impl Node {
    fn resolvers(&self) -> Resolvers {
        self.resolvers.read().unwrap().clone()
    }

    /// The channels to try for `given`, in order, with the addresses that are already known; `lan` and `dns` resolve when they run.
    fn plan_steps(&self, given: &EndpointAddr, full: bool) -> Vec<Plan> {
        let id = given.id;
        let me = id.to_string();
        let r = self.resolvers();
        let light = !full && self.failing_streak(&me) >= LIGHT_AFTER;
        let mut plans: Vec<Plan> = Vec::new();
        let mut seen: Vec<EndpointAddr> = Vec::new();
        let mut push = |plans: &mut Vec<Plan>, name: &'static str, addr: EndpointAddr| {
            if !seen.contains(&addr) {
                seen.push(addr.clone());
                plans.push(Plan::Fixed(name, addr));
            }
        };
        if !given.addrs.is_empty() {
            push(&mut plans, "given", given.clone());
        }
        // a peer that announced itself on this network a moment ago: its direct addresses, no relay
        if let Some((addrs, _via)) = self.lan.addrs_for(&me) {
            let mut a = EndpointAddr::new(id);
            for sock in addrs {
                a.addrs.insert(TransportAddr::Ip(sock));
            }
            // always listed, even when it is the same address as another channel: the report should say it was announced
            plans.push(Plan::Fixed("bonjour", a));
        }
        let known = self.stored_peer_addr(&me).ok().flatten();
        if !light {
            for c in self.journal.addr_cache(&me).into_iter().take(CACHE_TRY) {
                if let Ok(a) = c.addr.to_addr() {
                    push(&mut plans, "recent", a);
                }
            }
            if let Some(a) = known.clone() {
                push(&mut plans, "known", a);
            }
            if r.has_mdns() {
                plans.push(Plan::Lan);
            }
            if r.dns.is_some() {
                plans.push(Plan::Dns);
            }
        }
        // the home relay alone, from the first relay URL we know of
        let relay = given
            .relay_urls()
            .next()
            .cloned()
            .or_else(|| known.as_ref().and_then(|a| a.relay_urls().next().cloned()))
            .or_else(|| {
                self.journal.addr_cache(&me).iter().find_map(|c| c.addr.to_addr().ok().and_then(|a| a.relay_urls().next().cloned()))
            });
        if let (true, Some(url)) = (full, relay) {
            let mut a = EndpointAddr::new(id);
            a.addrs.insert(TransportAddr::Relay(url));
            push(&mut plans, "relay", a);
        }
        plans.push(Plan::Fixed("auto", EndpointAddr::new(id)));
        plans
    }

    async fn resolve_one(svc: &dyn AddressLookup, id: EndpointId, wait: Duration, ip_only: bool) -> Result<EndpointAddr, String> {
        let Some(mut stream) = svc.resolve(id) else { return Err("resolver unavailable".into()) };
        match tokio::time::timeout(wait, stream.next()).await {
            Ok(Some(Ok(item))) => {
                let mut a = item.to_endpoint_addr();
                if ip_only {
                    a.addrs.retain(|t| matches!(t, TransportAddr::Ip(_)));
                }
                if a.addrs.is_empty() {
                    Err("announced no usable address".into())
                } else {
                    Ok(a)
                }
            }
            Ok(Some(Err(e))) => Err(format!("{e:#}")),
            Ok(None) => Err("no record".into()),
            Err(_) => Err(format!("nothing found in {} ms", wait.as_millis())),
        }
    }

    async fn dial(&self, addr: EndpointAddr, alpn: &'static [u8], limit: Duration) -> Result<Connection, String> {
        match tokio::time::timeout(limit, self.ep().connect(addr, alpn)).await {
            Ok(Ok(c)) => Ok(c),
            Ok(Err(e)) => Err(format!("{e:#}")),
            Err(_) => Err(format!("no answer in {} s", limit.as_secs())),
        }
    }

    /// One channel: resolve its address if it needs resolving, skip it if another channel already tried that address, then connect.
    async fn run_step(
        &self,
        order: usize,
        plan: Plan,
        id: EndpointId,
        alpn: &'static [u8],
        started: Instant,
        deadline: Instant,
        tried: &Mutex<Vec<EndpointAddr>>,
    ) -> (ChannelAttempt, Option<(Connection, EndpointAddr)>) {
        tokio::time::sleep(STAGGER * order as u32).await;
        let t0 = Instant::now();
        let at_ms = started.elapsed().as_millis() as u64;
        let channel = plan.name();
        let r = self.resolvers();
        let addr: Result<EndpointAddr, String> = match &plan {
            Plan::Fixed(_, a) => Ok(a.clone()),
            #[cfg(not(target_os = "ios"))]
            Plan::Lan => match &r.mdns {
                Some(m) => Self::resolve_one(m, id, RESOLVE_LAN, true).await,
                None => Err("local discovery is off".into()),
            },
            #[cfg(target_os = "ios")]
            Plan::Lan => Err("local discovery is off".into()),
            Plan::Dns => match &r.dns {
                Some(d) => Self::resolve_one(d.as_ref(), id, RESOLVE_DNS, false).await,
                None => Err("public lookup is off".into()),
            },
            Plan::Absent(_, why) => Err(why.clone()),
        };
        let mk = |target: String, ok: bool, outcome: String| ChannelAttempt {
            channel: channel.into(),
            target,
            at_ms,
            took_ms: t0.elapsed().as_millis() as u64,
            ok,
            outcome,
            order,
        };
        let addr = match addr {
            Ok(a) => a,
            Err(e) => return (mk("—".into(), false, format!("failed: {e}")), None),
        };
        let target = summarize(&addr);
        {
            let mut t = tried.lock().unwrap();
            if t.contains(&addr) {
                return (mk(target, false, "skipped: same address as another channel".into()), None);
            }
            t.push(addr.clone());
        }
        let left = deadline.saturating_duration_since(Instant::now()).min(STEP_TIMEOUT);
        match self.dial(addr.clone(), alpn, left).await {
            Ok(conn) => (mk(target, true, "connected".into()), Some((conn, addr))),
            Err(e) => (mk(target, false, format!("failed: {e}")), None),
        }
    }

    /// Connect to `given` by every channel there is, in order, first to answer wins. See the module note.
    pub(super) async fn connect_ladder(&self, given: &EndpointAddr, alpn: &'static [u8]) -> Result<Connection> {
        let id = given.id;
        let peer = id.to_string();
        let started = Instant::now();
        let deadline = started + SYNC_CONNECT_TIMEOUT;
        let plans = self.plan_steps(given, false);
        let tried = Mutex::new(Vec::new());
        let mut futs = FuturesUnordered::new();
        for (order, plan) in plans.iter().cloned().enumerate() {
            let tried = &tried;
            futs.push(self.run_step(order, plan, id, alpn, started, deadline, tried));
        }
        let mut attempts: Vec<ChannelAttempt> = Vec::new();
        let mut won: Option<(Connection, EndpointAddr, String)> = None;
        while let Some((attempt, conn)) = futs.next().await {
            let channel = attempt.channel.clone();
            attempts.push(attempt);
            if let Some((c, a)) = conn {
                won = Some((c, a, channel));
                break;
            }
        }
        drop(futs);
        // channels that were still waiting their turn or mid-connect when another one won
        for (order, plan) in plans.iter().enumerate() {
            if !attempts.iter().any(|a| a.order == order) {
                attempts.push(ChannelAttempt {
                    channel: plan.name().into(),
                    target: "—".into(),
                    at_ms: 0,
                    took_ms: 0,
                    ok: false,
                    outcome: if won.is_some() { "not needed".into() } else { "failed: out of time".into() },
                    order,
                });
            }
        }
        attempts.sort_by_key(|a| a.order);
        let report = ConnectReport {
            at_ms: unix_now_ms(),
            winner: won.as_ref().map(|(_, _, c)| c.clone()),
            total_ms: started.elapsed().as_millis() as u64,
            attempts,
        };
        let failures = report.attempts.iter().filter(|a| !a.ok && a.outcome.starts_with("failed")).count();
        {
            let mut map = self.sync_state.reports.lock().unwrap();
            let q = map.entry(peer.clone()).or_default();
            q.push_front(report.clone());
            q.truncate(REPORTS_KEPT);
        }
        match won {
            Some((conn, _, channel)) => {
                tracing::debug!("connected to {peer} via {channel} in {} ms", report.total_ms);
                Ok(conn)
            }
            None => bail!(
                "other device unreachable: {} channels tried, {failures} failed, {} s (see Debug connection on that device)",
                report.attempts.len(),
                report.total_ms / 1000
            ),
        }
    }

    /// The addresses iroh holds for a peer right now, as an address: what the live paths actually are.
    async fn observed_addr(&self, id: EndpointId) -> Option<EndpointAddr> {
        let info = self.ep().remote_info(id).await?;
        let mut addr = EndpointAddr::new(id);
        for a in info.addrs() {
            if matches!(a.usage(), iroh::endpoint::TransportAddrUsage::Active) {
                addr.addrs.insert(a.addr().clone());
            }
        }
        (!addr.addrs.is_empty()).then_some(addr)
    }

    /// After a sync worked: remember the address that actually carried it, with the channel that found it.
    pub(super) async fn note_good(&self, addr: &EndpointAddr) {
        let peer = addr.id.to_string();
        let (channel, rtt) = self
            .sync_state
            .reports
            .lock()
            .unwrap()
            .get(&peer)
            .and_then(|q| q.front().map(|r| (r.winner.clone().unwrap_or_else(|| "given".into()), r.total_ms)))
            .unwrap_or_else(|| ("given".into(), 0));
        let used = self.observed_addr(addr.id).await.unwrap_or_else(|| addr.clone());
        self.journal.remember_good_addr(&peer, &used, &channel, rtt);
    }

    /// How many dials of this peer in a row have failed, newest first.
    fn failing_streak(&self, peer: &str) -> usize {
        self.sync_state.reports.lock().unwrap().get(peer).map(|q| q.iter().take_while(|r| r.winner.is_none()).count()).unwrap_or(0)
    }

    /// The last real dial of a peer.
    pub fn last_connect(&self, endpoint_id: &str) -> Option<ConnectReport> {
        self.sync_state.reports.lock().unwrap().get(endpoint_id).and_then(|q| q.front().cloned())
    }

    /// Try every channel to a peer on its own, one after another, and say exactly what each found and did. For the debug screen.
    pub async fn probe_peer(&self, endpoint_id: &str) -> Result<ProbeReport> {
        let id: EndpointId = endpoint_id.parse().context("not an endpoint id")?;
        let started = Instant::now();
        let given = self.stored_peer_addr(endpoint_id)?.unwrap_or_else(|| EndpointAddr::new(id));
        let me = self.ep();
        let r = self.resolvers();
        let cfg = self.journal.net_config();
        let my_addr = me.addr();
        let mut local = vec![
            format!("this device: {}", me.id()),
            format!("our address: {}", summarize(&my_addr)),
            format!(
                "relay: {} ({})",
                if my_addr.relay_urls().next().is_some() { "connected" } else { "none connected" },
                cfg.relay_mode
            ),
            format!("local discovery (mDNS): {}", if r.has_mdns() { "on" } else { "off" }),
            format!("public lookup (DNS): {}", if r.dns.is_some() { "on" } else { "off" }),
            format!(
                "DNS-SD {}: {}, {} peer(s) announced on this network",
                super::lan::SERVICE_BONJOUR,
                if self.lan.dns_sd_running() { "advertising from this device".to_string() } else { "advertised by the app's system Bonjour (iOS) or off".to_string() },
                self.lan.count()
            ),
        ];
        if let Some(rel) = my_addr.relay_urls().next() {
            local.push(format!("home relay: {rel}"));
        }
        if let Some(st) = self.lan.status() {
            local.push(format!("Bonjour on this device: {st}"));
        }
        if let Some(ad) = self.lan_advertisement() {
            local.push(format!("advertising {} as {} port {}{}", ad.service, ad.instance, ad.port, if ad.enabled { "" } else { " (turned off in settings)" }));
        }
        let heard = self.lan.snapshot();
        if heard.is_empty() {
            local.push("announced on this network: nobody".into());
        }
        for (hid, via, addrs, age) in heard {
            let who = if hid == endpoint_id { " <- this peer" } else { "" };
            let addrs: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
            local.push(format!("announced on this network: {}… via {via}, {} ({age} s ago){who}", &hid[..hid.len().min(10)], addrs.join(", ")));
        }
        let mut on_file = Vec::new();
        if let Some(a) = self.stored_peer_addr(endpoint_id)? {
            on_file.push(format!("last handshake: {}", summarize(&a)));
        }
        for c in self.journal.addr_cache(endpoint_id) {
            if let Ok(a) = c.addr.to_addr() {
                on_file.push(format!("worked via {} {} s ago ({} ms): {}", c.channel, (unix_now_ms() - c.at_ms) / 1000, c.rtt_ms, summarize(&a)));
            }
        }
        if on_file.is_empty() {
            on_file.push("no address on file".into());
        }

        let mut channels = Vec::new();
        let mut tried: Vec<(EndpointAddr, &'static str, bool, String)> = Vec::new();
        let mut plans = self.plan_steps(&given, true);
        let has = |plans: &Vec<Plan>, n: &str| plans.iter().any(|p| p.name() == n);
        if !has(&plans, "bonjour") {
            let others = self.lan.snapshot();
            let why = if others.is_empty() {
                "this peer has not announced itself on this network, and no other Memorious device has either (it may be on another network, asleep, or this network blocks multicast)".to_string()
            } else {
                format!("this peer has not announced itself on this network; {} other Memorious device(s) have", others.len())
            };
            plans.push(Plan::Absent("bonjour", why));
        }
        if !has(&plans, "lan") {
            plans.push(Plan::Absent(
                "lan",
                if cfg!(target_os = "ios") {
                    "not used on iOS: raw multicast needs Apple's Multicast Networking entitlement; Bonjour (above) does this job".to_string()
                } else {
                    "iroh's own local discovery is off on this device (settings) or could not start".to_string()
                },
            ));
        }
        if !has(&plans, "dns") {
            plans.push(Plan::Absent("dns", "public lookup is off on this device (settings)".into()));
        }
        plans.sort_by_key(|p| ORDER.iter().position(|n| *n == p.name()).unwrap_or(ORDER.len()));
        for plan in plans {
            let t0 = Instant::now();
            let channel = plan.name();
            let resolved: Result<EndpointAddr, String> = match &plan {
                Plan::Fixed(_, a) => Ok(a.clone()),
                #[cfg(not(target_os = "ios"))]
                Plan::Lan => match &r.mdns {
                    Some(m) => Self::resolve_one(m, id, RESOLVE_LAN, true).await,
                    None => Err("local discovery is off".into()),
                },
                #[cfg(target_os = "ios")]
                Plan::Lan => Err("local discovery is off".into()),
                Plan::Dns => match &r.dns {
                    Some(d) => Self::resolve_one(d.as_ref(), id, RESOLVE_DNS, false).await,
                    None => Err("public lookup is off".into()),
                },
                Plan::Absent(_, why) => Err(why.clone()),
            };
            let mut probe = ChannelProbe {
                channel: channel.into(),
                about: about(channel).into(),
                found: Vec::new(),
                took_ms: 0,
                ok: false,
                outcome: String::new(),
            };
            match resolved {
                Err(e) => probe.outcome = format!("nothing to dial: {e}"),
                Ok(addr) => {
                    probe.found = list(&addr);
                    if probe.found.is_empty() {
                        probe.found.push("id only".into());
                    }
                    if let Some((_, earlier, ok, outcome)) = tried.iter().find(|(a, ..)| *a == addr) {
                        probe.ok = *ok;
                        probe.outcome = format!("same address as {earlier} (not dialled again): {outcome}");
                    } else {
                        match self.dial(addr.clone(), SYNC_ALPN, PROBE_TIMEOUT).await {
                            Ok(conn) => {
                                probe.ok = true;
                                let path = match self.observed_addr(id).await {
                                    Some(a) => format!(" via {}", summarize(&a)),
                                    None => String::new(),
                                };
                                probe.outcome = format!("connected{path}");
                                conn.close(VarInt::from(0u32), b"probe");
                            }
                            Err(e) => probe.outcome = format!("failed: {e}"),
                        }
                        tried.push((addr, channel, probe.ok, probe.outcome.clone()));
                    }
                }
            }
            probe.took_ms = t0.elapsed().as_millis() as u64;
            channels.push(probe);
        }
        let ok: Vec<&str> = channels.iter().filter(|c| c.ok).map(|c| c.channel.as_str()).collect();
        let summary = if ok.is_empty() {
            "No channel reached this peer. It is probably off, asleep, or on a network that blocks us and the relay.".to_string()
        } else {
            format!("Reachable by: {}.", ok.join(", "))
        };
        let recent = self.sync_state.reports.lock().unwrap().get(endpoint_id).map(|q| q.iter().cloned().collect()).unwrap_or_default();
        let device = self.journal.store.meta_get(&format!("peer_device:{endpoint_id}")).ok().flatten().and_then(|b| String::from_utf8(b).ok());
        tracing::debug!("probed {endpoint_id} in {} ms", started.elapsed().as_millis());
        Ok(ProbeReport { at_ms: unix_now_ms(), peer: endpoint_id.into(), device, local, on_file, channels, recent, summary })
    }
}

impl ProbeReport {
    /// The report as plain text, for terminals and the phone.
    pub fn to_text(&self) -> String {
        let mut s = String::new();
        s.push_str(&format!("Debug network — peer {}\n", self.peer));
        if let Some(d) = &self.device {
            s.push_str(&format!("device {d}\n"));
        }
        s.push_str("\nThis device\n");
        for l in &self.local {
            s.push_str(&format!("  {l}\n"));
        }
        s.push_str("\nOn file for the peer\n");
        for l in &self.on_file {
            s.push_str(&format!("  {l}\n"));
        }
        s.push_str("\nChannels, tried one at a time\n");
        for c in &self.channels {
            s.push_str(&format!("  {} {} — {}\n", if c.ok { "✓" } else { "✗" }, c.channel, c.about));
            for f in &c.found {
                s.push_str(&format!("      found {f}\n"));
            }
            s.push_str(&format!("      {} ({} ms)\n", c.outcome, c.took_ms));
        }
        s.push_str(&format!("\n{}\n", self.summary));
        if !self.recent.is_empty() {
            s.push_str("\nLast real syncs, newest first\n");
            for r in &self.recent {
                s.push_str(&format!(
                    "  {} s ago: {} in {} ms\n",
                    (unix_now_ms() - r.at_ms) / 1000,
                    r.winner.as_deref().map(|w| format!("connected via {w}")).unwrap_or_else(|| "no channel connected".into()),
                    r.total_ms
                ));
                for a in &r.attempts {
                    s.push_str(&format!("      {} {} — {} ({} ms)\n", a.channel, a.target, a.outcome, a.took_ms));
                }
            }
        }
        s
    }
}

pub(super) type ReportQueue = VecDeque<ConnectReport>;
