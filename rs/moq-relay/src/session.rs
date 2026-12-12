//! Live sessions on this node: a registry an operator can list and nudge.
//!
//! Each admitted session (QUIC, WebSocket, stream) registers the request the
//! auth server already saw. A [`Filter`] selects by any subset of those fields;
//! a push asks the lease to re-check now, and the server's reply is the verdict.
//! One-shot HTTP and LAN peers are not sessions and stay out.

use kio::clock::Wall;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use moq_auth::{Peer, Request, Role, Transport};
use moq_net::Prefix;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;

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
	entries: HashMap<u64, Entry>,
	next: u64,
}

struct Entry {
	request: Request,
	started: Wall,
	closed: Arc<OnceLock<Wall>>,
	handle: Handle,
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
	closed: Arc<OnceLock<Wall>>,
}

impl Registration {
	pub(crate) fn closed(&self) {
		self.closed.get_or_init(kio::clock::wall);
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
		self.registry
			.inner
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entries
			.remove(&self.key);
	}
}

impl Registry {
	/// An empty registry.
	pub fn new() -> Self {
		Self::default()
	}

	/// Track an admitted session until the returned guard is dropped.
	pub fn register(&self, request: Request) -> Registration {
		let handle = Handle::default();
		let closed = Arc::new(OnceLock::new());
		let mut sessions = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
		let key = sessions.next;
		sessions.next += 1;
		sessions.entries.insert(
			key,
			Entry {
				request,
				started: kio::clock::wall(),
				closed: closed.clone(),
				handle: handle.clone(),
			},
		);
		drop(sessions);
		Registration {
			registry: self.clone(),
			key,
			handle,
			seen: AtomicU64::new(0),
			closed,
		}
	}

	/// The sessions matching `filter`, as the list route returns them.
	pub fn list(&self, filter: &Filter) -> Vec<View> {
		self.inner
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.entries
			.values()
			.filter(|entry| filter.matches(&entry.request))
			.map(|entry| View::from_session(&entry.request, entry.started, entry.closed.get().copied()))
			.collect()
	}

	/// Nudge every matching session and return their ids, in the order they
	/// currently sit in the table.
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
/// saw, never its credentials (`query` and `token`), plus its admission and close times.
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
mod tests {
	use super::*;
	use std::time::Duration;

	fn request(id: &str, path: &str, remote: &str) -> Request {
		let mut request = Request::new("relay-1", Transport::Quic, path);
		request.id = id.to_owned();
		request.remote = Some(remote.parse().unwrap());
		request.query = Some("jwt=secret".into());
		request
	}

	#[test]
	fn an_empty_filter_matches_every_session() {
		let filter = Filter::from_query(None).unwrap();
		assert!(filter.matches(&request("a", "/room", "203.0.113.9:4433")));
	}

	#[test]
	fn query_and_unknown_fields_are_refused() {
		assert!(matches!(Filter::from_query(Some("query=jwt")), Err(Error::Unknown(field)) if field == "query"));
		assert!(matches!(Filter::from_query(Some("foo=bar")), Err(Error::Unknown(field)) if field == "foo"));
		assert!(matches!(Filter::from_query(Some("id=a&id=a")), Err(Error::Repeated(field)) if field == "id"));
		assert!(
			matches!(Filter::from_query(Some("tls.name=a&node=b&tls.name=c")), Err(Error::Repeated(field)) if field == "tls.name")
		);
	}

	#[test]
	fn every_transport_spelling_filters() {
		for transport in [
			Transport::Quic,
			Transport::Http,
			Transport::Rtmp,
			Transport::Srt,
			Transport::WebRtc,
			Transport::WebTransport,
			Transport::Embedded,
			Transport::Unknown,
		] {
			let filter = Filter::from_query(Some(&format!("transport={transport}"))).unwrap();
			assert_eq!(filter.transport, Some(transport));
		}
		assert!(Filter::from_query(Some("transport=carrier-pigeon")).is_err());
	}

	#[test]
	fn path_and_cidr_select_the_right_subset() {
		let a = request("a", "/demo/one", "203.0.113.9:1");
		let b = request("b", "/demo/two", "198.51.100.2:1");
		let c = request("c", "/other", "203.0.113.10:1");

		let prefix = Filter::from_query(Some("prefix=demo")).unwrap();
		assert!(prefix.matches(&a) && prefix.matches(&b) && !prefix.matches(&c));
		assert_eq!(Filter::from_query(Some("path=demo")), Err(Error::Path));
		assert!(Filter::from_query(Some("prefix=demo/**")).is_err());

		let cidr = Filter::from_query(Some("remote=203.0.113.0/24")).unwrap();
		assert!(cidr.matches(&a) && !cidr.matches(&b) && cidr.matches(&c));

		let mapped = request("m", "/demo/one", "[::ffff:203.0.113.9]:1");
		assert!(cidr.matches(&mapped));
		assert!(Filter::from_query(Some("remote=203.0.113.9")).unwrap().matches(&mapped));
	}

	#[test]
	fn mapped_cidr_prefix_folds_to_ipv4() {
		let mapped: Remote = "::ffff:203.0.113.0/120".parse().unwrap();
		assert_eq!(
			mapped,
			Remote::Cidr {
				addr: "203.0.113.0".parse().unwrap(),
				prefix: 24,
			}
		);
		let a = request("a", "/demo/one", "203.0.113.9:1");
		let b = request("b", "/demo/two", "198.51.100.2:1");
		let filter = Filter {
			remote: Some(mapped),
			..Filter::default()
		};
		assert!(filter.matches(&a));
		assert!(!filter.matches(&b));

		assert!("::ffff:203.0.113.0/80".parse::<Remote>().is_err());
		assert!("::ffff:203.0.113.0/129".parse::<Remote>().is_err());
	}

	#[kio::test]
	async fn list_omits_credentials() {
		let registry = Registry::new();
		let mut session = request("abc", "/room", "127.0.0.1:1");
		session.query = Some("jwt=secret".into());
		session.token = Some(moq_auth::Token::new(moq_auth::Token::OUT_OF_BAND, b"secret".to_vec()));
		let _reg = registry.register(session);
		let list = registry.list(&Filter::default());
		assert_eq!(list.len(), 1);
		assert_eq!(list[0].id, "abc");
		let json = serde_json::to_value(&list[0]).unwrap();
		assert!(json.get("query").is_none());
		assert!(json.get("token").is_none());
	}

	/// A verified identity an embedder reported is listed and filterable, like a
	/// certificate's name.
	#[test]
	fn list_shows_and_filters_the_verified_identity() {
		let registry = Registry::new();
		let mut embedded = Request::new("relay-1", Transport::Embedded, "/room");
		embedded.id = "a".into();
		embedded.identity = Some("ed25519:9c41".into());
		let _a = registry.register(embedded);
		let _b = registry.register(request("b", "/room", "127.0.0.1:1"));

		let filter = Filter::from_query(Some("identity=ed25519:9c41")).unwrap();
		let list = registry.list(&filter);
		assert_eq!(list.len(), 1);
		assert_eq!(list[0].id, "a");
		let json = serde_json::to_value(&list[0]).unwrap();
		assert_eq!(json["identity"], "ed25519:9c41");

		let all = registry.list(&Filter::default());
		let unverified = all.iter().find(|view| view.id == "b").unwrap();
		assert!(serde_json::to_value(unverified).unwrap().get("identity").is_none());
	}

	/// Two live sessions sharing an id are both listed and nudged, and ending one
	/// leaves the other registered.
	#[kio::test]
	async fn a_shared_id_keeps_each_registration_apart() {
		let registry = Registry::new();
		let first = registry.register(request("abc", "/one", "127.0.0.1:1"));
		let second = registry.register(request("abc", "/two", "127.0.0.1:2"));
		assert_eq!(registry.list(&Filter::default()).len(), 2);
		assert_eq!(registry.revalidate(&Filter::default()), ["abc", "abc"]);

		drop(first);
		let list = registry.list(&Filter::default());
		assert_eq!(list.len(), 1);
		assert_eq!(list[0].path, "/two");
		drop(second);
		assert!(registry.list(&Filter::default()).is_empty());
	}

	#[tokio::test(start_paused = true)]
	async fn a_push_wakes_the_registration_once() {
		use futures::FutureExt;

		let registry = Registry::new();
		let request = request("abc", "/room", "127.0.0.1:1");
		let reg = registry.register(request);
		let ids = registry.revalidate(&Filter::from_query(Some("id=abc")).unwrap());
		assert_eq!(ids, ["abc"]);
		kio::clock::timeout(Duration::from_secs(1), reg.nudged())
			.await
			.expect("the registration woke");
		assert!(reg.nudged().now_or_never().is_none(), "a single push wakes once");
	}
}
