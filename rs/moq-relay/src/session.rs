//! Live sessions on this node: a registry an operator can list and nudge.
//!
//! Each admitted session (QUIC, WebSocket, stream) registers the request the
//! auth server already saw. A [`Filter`] selects by any subset of those fields;
//! a push asks the lease to re-check now, and the server's reply is the verdict.
//! One-shot HTTP and LAN peers are not sessions and stay out.

pub mod activity;

use kio::clock::Wall;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use moq_auth::{Peer, Request, Role, Transport};
use moq_net::Prefix;
use serde::{Deserialize, Serialize};
use serde_with::{DurationSecondsWithFrac, serde_as};

/// The live sessions on this node, cloned into every connection and the
/// internal listener.
#[derive(Clone, Default)]
pub struct Registry {
	inner: Arc<Mutex<Sessions>>,
}

/// Keyed by registration rather than [`Request::id`], so two live sessions that
/// share an id (reused by a client or a buggy auth path) stay apart and each
/// guard removes only its own.
#[derive(Default)]
struct Sessions {
	/// Boxed: the table keeps spare buckets, which then cost a pointer, not an entry.
	entries: HashMap<u64, Box<Entry>>,
	roots: BTreeMap<moq_net::Path, BTreeSet<u64>>,
	changes: Option<moq_net::stats::Changes>,
}

struct Entry {
	request: Request,
	started: Wall,
	handle: Handle,
	phase: Phase,
}

enum Phase {
	/// The decider has yet to answer. A push is kept for the session, which lists once admitted.
	Admitting,
	Admitted,
	Established {
		/// Weak, so the table never keeps a finished session's transport open.
		session: Weak<moq_net::Session>,
		/// Absent when nothing took [`Relay::activity`](crate::Relay::activity) first.
		observed: Option<Arc<activity::Live>>,
	},
	/// A link that carries tunnels, whose transport may count what crosses it.
	Linked(Option<kixel_net::transport::Wire>),
	Closed(Wall),
}

/// Where a live session's [`Stats`] are read.
enum Sample {
	Session(Weak<moq_net::Session>),
	Link(kixel_net::transport::Wire),
}

impl Sample {
	fn take(self) -> Option<Stats> {
		match self {
			Self::Session(session) => Some(Stats::new(session.upgrade()?.stats())),
			Self::Link(wire) => Some(Stats::crossed(&wire)),
		}
	}
}

/// A cloneable wake: a push increments `generation` and every waiter parked on
/// it observes the new value once, so a burst coalesces.
#[derive(Clone, Default)]
struct Handle {
	generation: Arc<AtomicU64>,
	notify: Arc<tokio::sync::Notify>,
}

impl Handle {
	fn wake(&self) {
		self.generation.fetch_add(1, Ordering::Release);
		self.notify.notify_waiters();
	}

	async fn wait(&self, seen: u64) -> u64 {
		loop {
			let notified = self.notify.notified();
			let now = self.generation.load(Ordering::Acquire);
			if now > seen {
				return now;
			}
			notified.await;
		}
	}
}

/// The guard a session holds: dropping it unregisters, and [`nudged`](Self::nudged)
/// resolves when a push matches it.
pub struct Registration {
	registry: Registry,
	key: u64,
	handle: Handle,
	seen: AtomicU64,
}

impl Sessions {
	fn unindex(&mut self, key: u64, phase: Phase) -> Option<moq_net::stats::Changes> {
		let Phase::Established {
			observed: Some(live), ..
		} = phase
		else {
			return None;
		};
		let keys = self.roots.get_mut(&live.root)?;
		keys.remove(&key);
		if keys.is_empty() {
			self.roots.remove(&live.root);
		}
		self.changes.clone()
	}
}

impl Registration {
	/// The session is a link that carries tunnels, over a transport that counts on `wire`.
	pub(crate) fn linked(&self, wire: Option<kixel_net::transport::Wire>) {
		let mut sessions = self.registry.inner.lock().unwrap_or_else(PoisonError::into_inner);
		let entry = sessions.entries.get_mut(&self.key).expect("registered until drop");
		entry.phase = Phase::Linked(wire);
	}

	/// The decider admitted the session, which starts now.
	pub(crate) fn admitted(&self) {
		let started = kio::clock::wall();
		let mut sessions = self.registry.inner.lock().unwrap_or_else(PoisonError::into_inner);
		let entry = sessions.entries.get_mut(&self.key).expect("registered until drop");
		(entry.started, entry.phase) = (started, Phase::Admitted);
	}

	pub(crate) fn closed(&self) {
		let mut sessions = self.registry.inner.lock().unwrap_or_else(PoisonError::into_inner);
		let entry = sessions.entries.get_mut(&self.key).expect("registered until drop");
		if matches!(entry.phase, Phase::Closed(_)) {
			return;
		}
		let previous = std::mem::replace(&mut entry.phase, Phase::Closed(kio::clock::wall()));
		if let Some(changes) = sessions.unindex(self.key, previous) {
			drop(sessions);
			changes.notify();
		}
	}

	/// Wait until a push has asked this session to re-check since the last observation.
	pub async fn nudged(&self) {
		let seen = self.seen.load(Ordering::Relaxed);
		let now = self.handle.wait(seen).await;
		self.seen.store(now, Ordering::Relaxed);
	}
}

impl Drop for Registration {
	fn drop(&mut self) {
		let mut sessions = self.registry.inner.lock().unwrap_or_else(PoisonError::into_inner);
		if let Some(entry) = sessions.entries.remove(&self.key)
			&& let Some(changes) = sessions.unindex(self.key, entry.phase)
		{
			drop(sessions);
			changes.notify();
		}
	}
}

impl Registry {
	/// An empty registry.
	pub fn new() -> Self {
		Self::default()
	}

	/// Track an admitted session until the returned guard is dropped.
	pub fn register(&self, request: Request) -> Registration {
		self.insert(request, Phase::Admitted)
	}

	/// Track a session the decider is about to be asked about, until the returned guard is
	/// dropped. A push from here on reaches the session once it is
	/// [`admitted`](Registration::admitted).
	pub(crate) fn admitting(&self, request: Request) -> Registration {
		self.insert(request, Phase::Admitting)
	}

	fn insert(&self, request: Request, phase: Phase) -> Registration {
		let handle = Handle::default();
		// Allocated before the node-wide lock is taken.
		let entry = Box::new(Entry {
			request,
			started: kio::clock::wall(),
			phase,
			handle: handle.clone(),
		});
		// Process-wide so an activity id from another relay can never select this session.
		static NEXT: AtomicU64 = AtomicU64::new(0);
		let key = NEXT.fetch_add(1, Ordering::Relaxed);
		let mut sessions = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
		sessions.entries.insert(key, entry);
		drop(sessions);
		Registration {
			registry: self.clone(),
			key,
			handle,
			seen: AtomicU64::new(0),
		}
	}

	/// The sessions matching `filter`, as the list route returns them.
	///
	/// Reads each live session's latest transport sample without waiting for a new one, and
	/// asks its driver to refresh it for the next call.
	pub fn list(&self, filter: &Filter) -> Vec<View> {
		// Sample after releasing the lock: a read takes the session's own lock, and
		// dropping the upgraded handle can be what closes the session.
		let matched: Vec<_> = self
			.inner
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entries
			.values()
			.filter(|entry| filter.matches(&entry.request))
			.filter_map(|entry| {
				let (sample, closed): (Option<Sample>, _) = match &entry.phase {
					Phase::Admitting => return None,
					Phase::Admitted => (None, None),
					Phase::Established { session, .. } => (Some(Sample::Session(session.clone())), None),
					Phase::Linked(wire) => (wire.clone().map(Sample::Link), None),
					Phase::Closed(at) => (None, Some(*at)),
				};
				Some((View::from_session(&entry.request, entry.started, closed), sample))
			})
			.collect();
		matched
			.into_iter()
			.map(|(mut view, sample)| {
				view.stats = sample.and_then(Sample::take);
				view
			})
			.collect()
	}

	/// Nudge every matching session and return their ids, in the order they
	/// currently sit in the table. A session still being admitted is one of them, though
	/// [`list`](Self::list) leaves it out: it re-checks once admitted.
	pub fn revalidate(&self, filter: &Filter) -> Vec<String> {
		let mut ids = Vec::new();
		for entry in self
			.inner
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entries
			.values()
		{
			if filter.matches(&entry.request) {
				entry.handle.wake();
				ids.push(entry.request.id.clone());
			}
		}
		ids
	}
}

/// A partial request: every given field must match, and an empty filter is
/// every session on this node.
///
/// `id` and every scalar are exact. `prefix` matches the dialed path and every path
/// beneath it. `remote` is an IP or CIDR with the port dropped and IPv4-mapped IPv6
/// folded. `query` and `token` are not fields: they carry the credential.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Filter {
	/// Session id.
	pub id: Option<String>,
	/// The relay's node name.
	pub node: Option<String>,
	/// How the session reached the relay.
	pub transport: Option<Transport>,
	/// Peer address as an IP or CIDR, port dropped.
	pub remote: Option<Remote>,
	/// The relay's local socket, exact including port.
	pub local: Option<SocketAddr>,
	/// The SNI that selected the relay's certificate; sessions without one never match.
	pub server_name: Option<String>,
	/// Negotiated application protocol.
	pub alpn: Option<String>,
	/// A prefix covering the dialed path: it or any path beneath it.
	pub prefix: Option<Prefix>,
	/// SETUP role, when the client declared one.
	pub role: Option<Role>,
	/// Certificate SAN/CN/fingerprint.
	pub tls_name: Option<String>,
	/// Certificate SHA-256, hex.
	pub tls_fingerprint: Option<String>,
	/// Certificate issuer DN.
	pub tls_issuer: Option<String>,
	/// The peer identity an embedder's transport verified; sessions without one never match.
	pub identity: Option<String>,
}

/// An IP or a CIDR used to match a session's remote address.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Remote {
	/// A single address; IPv4-mapped IPv6 folds to IPv4.
	Ip(IpAddr),
	/// A network; the session IP is folded the same way, then prefix-matched.
	Cidr {
		/// The network address.
		addr: IpAddr,
		/// The prefix length in bits.
		prefix: u8,
	},
}

impl std::str::FromStr for Remote {
	type Err = String;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		if let Some((addr, prefix)) = s.split_once('/') {
			let addr: IpAddr = addr.parse().map_err(|_| format!("invalid remote CIDR: {s}"))?;
			let mut prefix: u8 = prefix.parse().map_err(|_| format!("invalid remote CIDR: {s}"))?;
			let canonical = addr.to_canonical();
			// An IPv4-mapped IPv6 network names IPv4 bits after the 96-bit mapping prefix.
			if canonical.is_ipv4() && !addr.is_ipv4() {
				if prefix < 96 {
					return Err(format!("invalid remote CIDR: {s}"));
				}
				prefix -= 96;
			}
			let max = if canonical.is_ipv4() { 32 } else { 128 };
			if prefix > max {
				return Err(format!("invalid remote CIDR: {s}"));
			}
			Ok(Self::Cidr {
				addr: canonical,
				prefix,
			})
		} else {
			let addr: IpAddr = s.parse().map_err(|_| format!("invalid remote address: {s}"))?;
			Ok(Self::Ip(addr.to_canonical()))
		}
	}
}

impl Filter {
	/// Parse the query string both routes take. An unknown or repeated field is
	/// an error naming it, never ignored; `query` is refused the same way.
	pub fn from_query(query: Option<&str>) -> Result<Self, Error> {
		let mut filter = Self::default();
		let Some(query) = query.filter(|query| !query.is_empty()) else {
			return Ok(filter);
		};
		let mut seen = std::collections::HashSet::new();
		for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
			match key.as_ref() {
				"id" => filter.id = Some(value.into_owned()),
				"node" => filter.node = Some(value.into_owned()),
				"transport" => {
					filter.transport = Some(parse_transport(&value).ok_or_else(|| Error::Invalid {
						field: "transport",
						value: value.into_owned(),
					})?);
				}
				"remote" => {
					filter.remote = Some(value.parse().map_err(|err| Error::Invalid {
						field: "remote",
						value: err,
					})?);
				}
				"local" => {
					filter.local = Some(value.parse().map_err(|_| Error::Invalid {
						field: "local",
						value: value.into_owned(),
					})?);
				}
				"server_name" => filter.server_name = Some(value.into_owned()),
				"alpn" => filter.alpn = Some(value.into_owned()),
				"prefix" => {
					filter.prefix = Some(value.parse().map_err(|_| Error::Invalid {
						field: "prefix",
						value: value.into_owned(),
					})?);
				}
				// It matched a wildcard pattern, so `path=demo` meant only `demo`: refused rather
				// than read as a prefix, which would widen an exact revalidation to a subtree.
				"path" => return Err(Error::Path),
				"role" => {
					filter.role = Some(parse_role(&value).ok_or_else(|| Error::Invalid {
						field: "role",
						value: value.into_owned(),
					})?);
				}
				"tls.name" => filter.tls_name = Some(value.into_owned()),
				"tls.fingerprint" => filter.tls_fingerprint = Some(value.into_owned()),
				"tls.issuer" => filter.tls_issuer = Some(value.into_owned()),
				"identity" => filter.identity = Some(value.into_owned()),
				other => return Err(Error::Unknown(other.to_string())),
			}
			if !seen.insert(key.clone()) {
				return Err(Error::Repeated(key.into_owned()));
			}
		}
		Ok(filter)
	}

	/// Whether every given field matches `request`.
	pub fn matches(&self, request: &Request) -> bool {
		if self.id.as_ref().is_some_and(|id| id != &request.id) {
			return false;
		}
		if self.node.as_ref().is_some_and(|node| node != &request.node) {
			return false;
		}
		if self.transport.is_some_and(|transport| transport != request.transport) {
			return false;
		}
		if let Some(remote) = &self.remote {
			let Some(addr) = request.remote else {
				return false;
			};
			if !remote.matches(addr.ip()) {
				return false;
			}
		}
		if self.local.is_some_and(|local| request.local != Some(local)) {
			return false;
		}
		if self
			.server_name
			.as_ref()
			.is_some_and(|name| request.server_name.as_ref() != Some(name))
		{
			return false;
		}
		if self
			.alpn
			.as_ref()
			.is_some_and(|alpn| request.alpn.as_ref() != Some(alpn))
		{
			return false;
		}
		if let Some(prefix) = &self.prefix
			&& !prefix.matches(&request.path)
		{
			return false;
		}
		if self.role.is_some_and(|role| request.role != Some(role)) {
			return false;
		}
		if !optional_matches(&self.tls_name, request.tls.as_ref().map(|tls| tls.name.as_str())) {
			return false;
		}
		if !optional_matches(
			&self.tls_fingerprint,
			request.tls.as_ref().map(|tls| tls.fingerprint.as_str()),
		) {
			return false;
		}
		if !optional_matches(&self.tls_issuer, request.tls.as_ref().map(|tls| tls.issuer.as_str())) {
			return false;
		}
		if !optional_matches(&self.identity, request.identity.as_deref()) {
			return false;
		}
		true
	}
}

impl Remote {
	fn matches(&self, ip: IpAddr) -> bool {
		let ip = ip.to_canonical();
		match self {
			Self::Ip(want) => ip == *want,
			Self::Cidr { addr, prefix } => in_cidr(ip, *addr, *prefix),
		}
	}
}

fn in_cidr(ip: IpAddr, network: IpAddr, prefix: u8) -> bool {
	match (ip.to_canonical(), network.to_canonical()) {
		(IpAddr::V4(ip), IpAddr::V4(net)) => {
			if prefix > 32 {
				return false;
			}
			let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
			u32::from(ip) & mask == u32::from(net) & mask
		}
		(IpAddr::V6(ip), IpAddr::V6(net)) => {
			if prefix > 128 {
				return false;
			}
			let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
			u128::from(ip) & mask == u128::from(net) & mask
		}
		_ => false,
	}
}

fn optional_matches(want: &Option<String>, have: Option<&str>) -> bool {
	match want {
		Some(want) => have == Some(want.as_str()),
		None => true,
	}
}

/// The wire spelling `moq-auth` serializes, so a new transport is filterable without a second list.
fn parse_transport(value: &str) -> Option<Transport> {
	use serde::{Deserialize, de::IntoDeserializer};
	// Operator filters must reject typos even though incoming auth facts accept future names.
	Transport::deserialize(IntoDeserializer::<serde::de::value::Error>::into_deserializer(value))
		.ok()
		.filter(|transport| transport.as_str() == value)
}

fn parse_role(value: &str) -> Option<Role> {
	Some(match value {
		"publisher" => Role::Publisher,
		"subscriber" => Role::Subscriber,
		_ => return None,
	})
}

/// Why a filter could not be built from a query string.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// A field the routes do not filter on, including `query`.
	Unknown(String),
	/// A known field whose value did not parse.
	Invalid {
		/// The field name.
		field: &'static str,
		/// The value that did not parse.
		value: String,
	},
	/// A field given more than once, which would otherwise keep only the last.
	Repeated(String),
	/// The `path` field, which took a wildcard pattern: `prefix` replaces it.
	Path,
}

impl std::fmt::Display for Error {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Unknown(field) => write!(f, "unknown filter field: {field}"),
			Self::Invalid { field, value } => write!(f, "invalid {field}: {value}"),
			Self::Repeated(field) => write!(f, "repeated filter field: {field}"),
			Self::Path => write!(
				f,
				"the path filter field is gone: use prefix, which matches a path and every path beneath it"
			),
		}
	}
}

impl std::error::Error for Error {}

impl IntoResponse for Error {
	fn into_response(self) -> Response {
		(StatusCode::BAD_REQUEST, self.to_string()).into_response()
	}
}

/// One live session as the list route returns it: a subset of the request the server
/// saw, never its credentials (`query` and `token`), plus its admission and close times
/// and its transport stats.
#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct View {
	/// Random 128-bit hex, unique per session.
	pub id: String,
	/// The operator's name for the relay.
	pub node: String,
	/// How the session reached the relay.
	pub transport: Transport,
	/// The peer's socket address.
	pub remote: Option<SocketAddr>,
	/// The relay's socket address the session arrived on.
	pub local: Option<SocketAddr>,
	/// The SNI that selected the relay's certificate.
	pub server_name: Option<String>,
	/// The negotiated application protocol.
	pub alpn: Option<String>,
	/// The path exactly as dialed.
	pub path: String,
	/// The direction the client declared at SETUP.
	pub role: Option<Role>,
	/// The verified client certificate, when one was presented.
	pub tls: Option<Peer>,
	/// The peer identity an embedder's transport verified, when it reported one.
	pub identity: Option<String>,
	/// When the session was admitted, as unix seconds.
	#[serde_as(as = "kio::clock::serde::UnixSeconds")]
	pub started: Wall,
	/// When supervision observed the session closed, as unix seconds, absent while open.
	#[serde_as(as = "Option<kio::clock::serde::UnixSeconds>")]
	pub closed: Option<Wall>,
	/// The latest transport sample, absent until the session is established and once it closed.
	pub stats: Option<Stats>,
}

impl View {
	fn from_session(request: &Request, started: Wall, closed: Option<Wall>) -> Self {
		Self {
			id: request.id.clone(),
			node: request.node.clone(),
			transport: request.transport,
			remote: request.remote,
			local: request.local,
			server_name: request.server_name.clone(),
			alpn: request.alpn.clone(),
			path: request.path.clone(),
			role: request.role,
			tls: request.tls.clone(),
			identity: request.identity.clone(),
			started,
			closed,
			stats: None,
		}
	}
}

/// One session's transport counters since it connected, as its driver last sampled them.
///
/// An absent field is one the transport does not report, not a zero. See
/// [`moq_net::session::Stats`] for what each one measures.
#[serde_as]
#[serde_with::skip_serializing_none]
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct Stats {
	/// How old the sample was when listed. Listing asks for a new one rather than waiting,
	/// so the first read of an idle session can be old. `datagrams_unrouted` is always current.
	#[serde_as(as = "DurationSecondsWithFrac<f64>")]
	#[serde(rename = "sampled_seconds_ago")]
	pub age: Duration,
	/// Smoothed round-trip time, in seconds on the wire.
	#[serde_as(as = "Option<DurationSecondsWithFrac<f64>>")]
	#[serde(rename = "rtt_seconds")]
	pub rtt: Option<Duration>,
	/// The congestion controller's send estimate, in bits per second.
	pub estimated_send_rate: Option<u64>,
	/// Bytes sent, including retransmissions and overhead.
	pub bytes_sent: Option<u64>,
	/// Bytes received, including duplicates and overhead.
	pub bytes_received: Option<u64>,
	/// Bytes detected as lost.
	pub bytes_lost: Option<u64>,
	/// Transport datagrams sent.
	pub packets_sent: Option<u64>,
	/// Transport datagrams received.
	pub packets_received: Option<u64>,
	/// Transport datagrams detected as lost.
	pub packets_lost: Option<u64>,
	/// Receive streams evicted because incomplete messages exhausted the receive window.
	pub streams_evicted: Option<u64>,
	/// Times sending blocked with all the peer's connection-level credit spent.
	pub credit_stalls: Option<u64>,
	/// Total time spent in `credit_stalls`, in seconds on the wire.
	#[serde_as(as = "Option<DurationSecondsWithFrac<f64>>")]
	#[serde(rename = "credit_stalled_seconds")]
	pub credit_stalled: Option<Duration>,
	/// MoQ datagrams received that matched no subscription.
	pub datagrams_unrouted: Option<u64>,
}

impl Stats {
	/// A link's, which counts bytes alone.
	fn crossed(wire: &kixel_net::transport::Wire) -> Self {
		let bytes = wire.counts_bytes().then(|| crate::connection::crossed(wire));
		Self {
			age: Duration::ZERO,
			rtt: None,
			estimated_send_rate: None,
			bytes_sent: bytes.map(|(sent, _)| sent),
			bytes_received: bytes.map(|(_, received)| received),
			bytes_lost: None,
			packets_sent: None,
			packets_received: None,
			packets_lost: None,
			streams_evicted: None,
			credit_stalls: None,
			credit_stalled: None,
			datagrams_unrouted: None,
		}
	}

	fn new(stats: moq_net::session::Stats) -> Self {
		Self {
			age: kio::clock::now().saturating_duration_since(stats.at),
			rtt: stats.rtt,
			estimated_send_rate: stats.estimated_send_rate.map(|rate| rate.as_bps()),
			bytes_sent: stats.bytes_sent,
			bytes_received: stats.bytes_received,
			bytes_lost: stats.bytes_lost,
			packets_sent: stats.packets_sent,
			packets_received: stats.packets_received,
			packets_lost: stats.packets_lost,
			streams_evicted: stats.streams_evicted,
			credit_stalls: stats.credit_stalls,
			credit_stalled: stats.credit_stalled,
			datagrams_unrouted: stats.datagrams_unrouted,
		}
	}
}

/// `GET /sessions` body.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[non_exhaustive]
pub struct List {
	/// Matching sessions, credentials omitted.
	pub sessions: Vec<View>,
}

/// `POST /sessions/revalidate` body.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[non_exhaustive]
pub struct Nudged {
	/// Matching session ids; the re-checks run in the background.
	pub ids: Vec<String>,
}

#[cfg(test)]
mod test;
