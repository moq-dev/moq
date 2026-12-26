//! The lite-05+ SETUP message: each endpoint advertises its capabilities once, as
//! the sole message on a unidirectional Setup Stream, then closes it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::coding::*;

use super::{Message, Parameters, Version};

/// Setup Parameter id for the Probe capability level.
const PARAM_PROBE: u64 = 0x1;
/// Setup Parameter id for the request Path (client-only, URI-less transports).
const PARAM_PATH: u64 = 0x2;
/// Setup Parameter id for the client's intended [`Role`] (client-only).
const PARAM_ROLE: u64 = 0x3;
/// Setup Parameter id for the link cost the sender assigns to this connection.
const PARAM_COST: u64 = 0x4;
/// Setup Parameter id for the endpoint's Hop ID before lite-07, and its Node ID from lite-07.
const PARAM_HOP: u64 = 0x5;
/// Setup Parameter id for the sender's implementation, as `name/version` product tokens.
const PARAM_IMPLEMENTATION: u64 = 0x6;
/// Setup Parameter id for the client's connection credential (client-only, lite-07+).
const PARAM_TOKEN: u64 = 0x7;
/// An empty offer to report loss and recovery of a Tracks Stream's sync.
const PARAM_TRACK_RESYNC: u64 = 0x8;
/// An empty offer to accept a SUBSCRIBE that continues another.
const PARAM_HANDOVER: u64 = 0x9;
/// Setup Parameter id offering the `ietf` extension (draft-lcurley-moq-ietf): "IETF" in ASCII.
const PARAM_IETF: u64 = 0x4945_5446;

/// The cost of crossing a link that neither end priced.
///
/// One, so a mesh that configures no costs accumulates a route cost equal to the
/// hop count and ranks routes exactly as pre-lite-06 shortest-path routing did. Before
/// lite-07, pricing a link at 0 makes it free (a sibling in the same datacenter); pricing
/// it higher makes it a last resort (a metered backbone).
pub const DEFAULT_COST: u64 = 1;

/// The probe capability an endpoint advertises in SETUP.
///
/// Monotonic: a higher level implies every lower one. An unknown (future) value
/// decodes as the highest level we understand, so a peer that gains a new level is
/// treated as at least [`Increase`](Self::Increase).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum ProbeLevel {
	/// No probing. Equivalent to omitting the parameter.
	#[default]
	None,
	/// The publisher can measure and periodically report at least one of the PROBE
	/// metrics: its estimated bitrate, its round-trip time, or both. Either may be
	/// unknown in any given report, since the two are independent on the wire.
	Report,
	/// The publisher can additionally pad the connection (or send redundant data).
	Increase,
}

impl ProbeLevel {
	/// The level to advertise for `session`, from what its transport actually exposes.
	///
	/// [`Report`](Self::Report) claims the publisher can measure and periodically
	/// report. A transport that exposes neither a send-rate estimate nor an RTT can
	/// honour neither, and the draft requires such a publisher to reset any Probe
	/// Stream a subscriber opens. Advertising [`None`](Self::None) instead stops the
	/// subscriber opening one at all.
	///
	/// Both metrics are sampled rather than declared, so this only works for a
	/// transport whose figures exist by the time the session starts. QUIC and TCP
	/// both qualify: their RTT comes from the handshake, which has already happened.
	///
	/// [`Increase`](Self::Increase) additionally needs a sender, a transport
	/// [`Probe`](crate::transport::Probe), since the session probes to the peer's
	/// target through it. Without one a peer's target could never be honored.
	#[cfg(feature = "async")]
	pub fn detect(session: &crate::driver::Transport) -> Self {
		use crate::transport::Metrics as _;
		use crate::transport::poll::Session as _;
		let metrics = session.metrics();
		if metrics.estimated_send_rate().is_none() && metrics.rtt().is_none() {
			return Self::None;
		}
		match session.probe().is_some() {
			true => Self::Increase,
			false => Self::Report,
		}
	}

	/// Map the wire value to a level, saturating unknown values to [`Increase`](Self::Increase).
	fn from_code(code: u64) -> Self {
		match code {
			0 => Self::None,
			1 => Self::Report,
			_ => Self::Increase,
		}
	}

	/// The wire value for this level.
	fn to_code(self) -> u64 {
		match self {
			Self::None => 0,
			Self::Report => 1,
			Self::Increase => 2,
		}
	}
}

/// The single direction a client intends to use the session for.
///
/// A client advertises this in its SETUP so the server can reject a token that lacks
/// the matching scope during the handshake, instead of accepting a connection that
/// then silently carries no media (a subscribe-only token used to publish, or vice
/// versa). It only ever narrows what the server grants, so it is not a security
/// boundary: the server still enforces the token's scope regardless.
///
/// A session is bidirectional by default, which the wire says by omitting the
/// parameter. `Option<Role>` mirrors that: `None` is the default, and it's also what
/// a client that predates the parameter decodes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Role {
	/// The client will publish tracks (ingest); the server must consume.
	Publisher,
	/// The client will subscribe to tracks (egress); the server must publish.
	Subscriber,
}

impl Role {
	/// Map the wire value to a role. `0` and any unrecognized future value are `None`
	/// (bidirectional): the draft requires a receiver that does not recognize the value
	/// to treat it as both directions, so a newer client can't break an older server (it
	/// just loses the early reject and defers fully to the token's scope).
	fn from_code(code: u64) -> Option<Self> {
		match code {
			1 => Some(Role::Publisher),
			2 => Some(Role::Subscriber),
			_ => None,
		}
	}

	/// The wire value for this role.
	fn to_code(self) -> u64 {
		match self {
			Role::Publisher => 1,
			Role::Subscriber => 2,
		}
	}

	/// Derive the advertised role from which origins a client wired up: publish-only is
	/// a [`Publisher`](Role::Publisher), consume-only a [`Subscriber`](Role::Subscriber),
	/// and both (or neither) advertises nothing. This keeps the advertised role from
	/// drifting away from what the session actually does.
	pub(crate) fn from_origins(publishes: bool, consumes: bool) -> Option<Self> {
		match (publishes, consumes) {
			(true, false) => Some(Role::Publisher),
			(false, true) => Some(Role::Subscriber),
			_ => None,
		}
	}

	/// Lowercase label for this role (`"publisher"` / `"subscriber"`).
	pub fn as_str(self) -> &'static str {
		match self {
			Role::Publisher => "publisher",
			Role::Subscriber => "subscriber",
		}
	}
}

impl std::fmt::Display for Role {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(self.as_str())
	}
}

/// The SETUP message, sent once per endpoint on the unidirectional Setup Stream.
///
/// lite-05+ only. The two endpoints' SETUP messages are independent: neither side
/// blocks on the peer's before opening other streams, but a stream whose encoding
/// depends on a negotiated capability (e.g. PROBE) must wait for it.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Setup {
	/// The probe capability this endpoint supports. [`ProbeLevel::None`] when absent.
	pub probe: ProbeLevel,
	/// The request path, for transports that carry no request URI (native QUIC,
	/// qmux over TCP/TLS, unix sockets), with `?` and the URI query appended when
	/// there is one. Sent only by the client; a server never sends one and a relay
	/// never forwards it. `None` when the transport URI carries the target, where it would
	/// be a protocol violation, even empty. Otherwise an empty path selects the root, like
	/// `None`.
	pub path: Option<String>,
	/// The single direction the client intends to use, or `None` for a bidirectional
	/// session. `None` is sent as the absence of the parameter, which is also how a
	/// client that predates the parameter decodes.
	pub role: Option<Role>,
	/// What subscribing from this endpoint costs (lite-06+), added by the peer to the
	/// route cost of every announcement we forward it.
	///
	/// Directional: it prices the sender's own egress, so both ends declare their own
	/// and the two need not match. `None` means the default cost of 1. Lite-07 refuses 0
	/// both ways: a free link would leave a route as close as the one it came from.
	pub cost: Option<u64>,
	/// This endpoint's Hop ID, the identity forwarded announcements name it by.
	/// The peer uses it to serve this endpoint's subscriptions from a route that
	/// does not flow through it (the same split horizon the announce filter
	/// applies). `None` when the endpoint has no meaningful identity (a
	/// leaf that never forwards); a wire value of 0 decodes as `None`. Lite-07 declares
	/// [`node`](Self::node) instead, so it never sends one.
	pub hop: Option<crate::Hop>,
	/// This endpoint's Node ID (lite-07+): it forwards, and trusts the peer with the
	/// whole tree. Two endpoints that both declare one exchange routes; any other pair
	/// exchanges claims alone.
	pub node: Option<crate::route::NodeName>,
	/// The connection credential (lite-07+), which the empty-token Auth Stream names.
	/// Sent only by the client. The parameter carries no Token Type, so it is always
	/// [`Token::OUT_OF_BAND`](crate::setup::Token::OUT_OF_BAND).
	pub token: Option<crate::setup::Token>,
	/// Whether this endpoint offers the `ietf` extension (lite-07+). Negotiated only when
	/// both endpoints offer it.
	pub ietf: bool,
	/// Whether this endpoint offers track resync (lite-07+).
	pub track_resync: bool,
	/// Whether this endpoint accepts a SUBSCRIBE that continues another (lite-07+). Either
	/// endpoint offers it alone, for the subscriptions it serves.
	pub handover: bool,
	/// The sender's implementation, as space-separated `name/version` product tokens
	/// (`moq-net-rs/0.3.10`). Opaque; `None` omits the parameter.
	pub implementation: Option<String>,
}

impl std::fmt::Debug for Setup {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Setup")
			.field("probe", &self.probe)
			// Native transports carry the JWT in this request target.
			.field(
				"path",
				&self.path.as_deref().map(|path| path.split('?').next().unwrap()),
			)
			.field("role", &self.role)
			.field("cost", &self.cost)
			.field("hop", &self.hop)
			.field("node", &self.node)
			.field("token", &self.token)
			.field("ietf", &self.ietf)
			.field("track_resync", &self.track_resync)
			.field("handover", &self.handover)
			.field("implementation", &self.implementation)
			.finish()
	}
}

impl<'a> Message<'a> for Setup {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Session);
	const MAX_SIZE: usize = crate::setup::MAX_SETUP_SIZE;

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		ReceivedSetup::decode_msg(r, version).map(|received| received.setup)
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		if !version.has_setup_stream() {
			return Err(EncodeError::Version);
		}

		let mut params = Parameters::default();
		// None is the wire default, so omit it to keep the message empty when nothing is set.
		if self.probe != ProbeLevel::None {
			params.set_varint(PARAM_PROBE, self.probe.to_code(), version)?;
		}
		if let Some(path) = &self.path {
			params.set_bytes(PARAM_PATH, path.as_bytes().to_vec());
		}
		// Bidirectional is the wire default (absence of the parameter), so only a
		// directional role is encoded.
		if let Some(role) = self.role {
			params.set_varint(PARAM_ROLE, role.to_code(), version)?;
		}
		if let Some(cost) = self.cost {
			if cost == 0 && version.has_routes() {
				return Err(EncodeError::InvalidState);
			}
			params.set_varint(PARAM_COST, cost, version)?;
		}
		if let Some(hop) = self.hop.filter(|_| !version.has_routes()) {
			params.set_varint(PARAM_HOP, hop.wire_id(version.into()), version)?;
		}
		if let Some(node) = self.node {
			if !version.has_routes() {
				return Err(EncodeError::Version);
			}
			if node.marked {
				return Err(EncodeError::InvalidState);
			}
			let mut value = Vec::new();
			let mut body = Encoder::new(&mut value, version.into());
			super::announce::encode_node(&mut body, node)?;
			params.set_bytes(PARAM_HOP, value);
		}
		if let Some(implementation) = &self.implementation {
			params.set_bytes(PARAM_IMPLEMENTATION, implementation.as_bytes().to_vec());
		}
		if let Some(token) = &self.token {
			if !version.has_auth() {
				return Err(EncodeError::Version);
			}
			// An empty value is no credential, and the untyped parameter cannot carry another type.
			if token.kind != crate::setup::Token::OUT_OF_BAND || token.value.is_empty() {
				return Err(EncodeError::Unsupported);
			}
			params.set_bytes(PARAM_TOKEN, token.value.clone());
		}
		if self.track_resync {
			if !version.has_tracks() {
				return Err(EncodeError::Version);
			}
			params.set_bytes(PARAM_TRACK_RESYNC, Vec::new());
		}
		if self.handover {
			if !version.has_tracks() {
				return Err(EncodeError::Version);
			}
			params.set_bytes(PARAM_HANDOVER, Vec::new());
		}
		if self.ietf {
			// The framing it changes is unpublished, so a published version cannot offer it.
			if !version.has_ietf() {
				return Err(EncodeError::Version);
			}
			params.set_bytes(PARAM_IETF, Vec::new());
		}

		params.encode(w, version)
	}
}

/// RFC 3986 pchar, '/', and '?' (the first '?' begins the query, which permits more).
fn target_byte(bytes: &[u8], i: usize) -> bool {
	let byte = bytes[i];
	byte.is_ascii_alphanumeric()
		|| b"-._~!$&'()*+,;=:@/?".contains(&byte)
		|| (byte == b'%'
			&& bytes
				.get(i + 1..i + 3)
				.is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit)))
}

/// URL parsing leaves some delimiters raw, and a Unix target is form-decoded.
/// Preserve existing percent escapes while quoting bytes outside the request-target grammar.
#[cfg(feature = "async")]
pub(crate) fn encode_target(target: String) -> String {
	use std::fmt::Write as _;
	let bytes = target.as_bytes();
	let Some(first) = (0..bytes.len()).find(|&i| !target_byte(bytes, i)) else {
		return target;
	};
	let mut out = target[..first].to_owned();
	for i in first..bytes.len() {
		if target_byte(bytes, i) {
			out.push(char::from(bytes[i]));
		} else {
			write!(out, "%{:02X}", bytes[i]).unwrap();
		}
	}
	out
}

/// RFC 3986 path-abempty [ "?" query ].
fn request_target(bytes: &[u8]) -> Result<String, DecodeError> {
	let target = std::str::from_utf8(bytes).map_err(|_| DecodeError::InvalidValue)?;
	// TEMPORARY MIGRATION: until the next relay bump, accept released Unix clients'
	// relative ?path=room targets (path-noscheme excludes ':' in the first segment).
	if target.split(['/', '?']).next().is_some_and(|first| first.contains(':')) {
		return Err(DecodeError::InvalidValue);
	}
	if !(0..bytes.len()).all(|i| target_byte(bytes, i)) {
		return Err(DecodeError::InvalidValue);
	}
	Ok(target.to_owned())
}

/// Raw presence is needed even when an unknown Role decodes as bidirectional.
#[derive(Debug)]
pub(super) struct ReceivedSetup {
	pub setup: Setup,
	role_present: bool,
}

impl<'a> Message<'a> for ReceivedSetup {
	const CONTROL: Option<crate::stats::Message> = Some(crate::stats::Message::Session);
	const MAX_SIZE: usize = Setup::MAX_SIZE;

	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		if !version.has_setup_stream() {
			return Err(DecodeError::Version);
		}

		let params = Parameters::decode(r, version)?;
		let probe = params
			.get_varint(PARAM_PROBE, version)?
			.map(ProbeLevel::from_code)
			.unwrap_or_default();
		let path = params.get_bytes(PARAM_PATH).map(request_target).transpose()?;
		let role_code = params.get_varint(PARAM_ROLE, version)?;
		let role = role_code.and_then(Role::from_code);
		let cost = params.get_varint(PARAM_COST, version)?;
		if cost == Some(0) && version.has_routes() {
			return Err(DecodeError::InvalidValue);
		}
		// Before lite-07, 0 is legal on the wire but carries no identity (it can't be
		// excluded), so it decodes as "not declared" rather than an error. A lite-07
		// Node ID is never 0.
		let (hop, node) = match version.has_routes() {
			true => match params.get_bytes(PARAM_HOP) {
				None => (None, None),
				Some(value) => {
					let mut body = Decoder::new(value, version.into());
					let node = super::announce::decode_session_node(&mut body)?;
					if !body.is_empty() {
						return Err(DecodeError::InvalidValue);
					}
					(None, Some(node))
				}
			},
			false => {
				let declared = params.get_varint(PARAM_HOP, version)?;
				(declared.and_then(std::num::NonZeroU64::new).map(crate::Hop::from), None)
			}
		};
		let implementation = if version.has_implementation() {
			crate::setup::decode_implementation(params.get_bytes(PARAM_IMPLEMENTATION))?
		} else {
			None
		};
		// An older version does not know these parameters, so it ignores them like any other.
		let token = match params.get_bytes(PARAM_TOKEN) {
			Some([]) if version.has_auth() => return Err(DecodeError::InvalidValue),
			Some(value) if version.has_auth() => Some(crate::setup::Token {
				kind: crate::setup::Token::OUT_OF_BAND,
				value: value.to_vec(),
			}),
			_ => None,
		};
		let offered = |param| match params.get_bytes(param) {
			Some([]) if version.has_tracks() => Ok(true),
			Some(_) if version.has_tracks() => Err(DecodeError::InvalidValue),
			_ => Ok(false),
		};
		let track_resync = offered(PARAM_TRACK_RESYNC)?;
		let handover = offered(PARAM_HANDOVER)?;
		let ietf = match params.get_bytes(PARAM_IETF) {
			Some(value) if version.has_ietf() => match value.is_empty() {
				true => true,
				false => return Err(DecodeError::InvalidValue),
			},
			_ => false,
		};

		Ok(Self {
			role_present: role_code.is_some(),
			setup: Setup {
				probe,
				path,
				role,
				cost,
				hop,
				node,
				token,
				ietf,
				track_resync,
				handover,
				implementation,
			},
		})
	}

	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		self.setup.encode_msg(w, version)
	}
}

/// Shared slot for the peer's SETUP, written once when its Setup stream is read.
///
/// Streams whose encoding depends on a negotiated capability (e.g. the PROBE
/// stream) wait on this before deciding what to do. Cheap to clone: every handle
/// shares the same slot.
#[derive(Clone)]
pub(crate) struct PeerSetup(kio::Shared<PeerSetupState>);

struct PeerSetupState {
	client: bool,
	address: crate::transport::Address,
	/// Whether our own SETUP offers the `ietf` extension.
	ietf: bool,
	track_resync: bool,
	peer: Peer,
	/// Where the peer's advertised implementation is published for the session handle.
	implementation: crate::setup::PeerImplementation,
	/// The session's auth link to tell once the peer's SETUP accepts the connection.
	accept: Option<crate::auth::Link>,
	/// Whether the peer may be a relay: until its SETUP arrives, then if it declared a Node ID.
	relay: Arc<AtomicBool>,
	/// Unique to the session, so the route layer tells its streams' sessions apart.
	tag: u64,
}

/// Where the peer's SETUP stands.
enum Peer {
	/// No Setup Stream yet.
	Waiting,
	/// The Setup Stream is claimed and its body still decoding, so no other may arrive.
	Claimed,
	Received(Box<Setup>),
}

impl PeerSetupState {
	/// Record the peer's SETUP, refusing a second one.
	fn set(&mut self, setup: Setup) -> Result<(), crate::Error> {
		if let Peer::Received(_) = self.peer {
			return Err(crate::Error::ProtocolViolation);
		}
		self.implementation.set(setup.implementation.clone());
		self.relay.store(setup.node.is_some(), Ordering::Release);
		self.peer = Peer::Received(Box::new(setup));
		Ok(())
	}

	/// The peer's SETUP, once it arrived.
	fn setup(&self) -> Option<&Setup> {
		match &self.peer {
			Peer::Received(setup) => Some(setup),
			Peer::Waiting | Peer::Claimed => None,
		}
	}
}

impl PeerSetup {
	pub fn new(client: bool, address: crate::transport::Address) -> Self {
		Self::tagged(client, address, crate::route::session_tag())
	}

	/// As [`Self::new`], for a session the route layer already knows as `tag`.
	pub fn tagged(client: bool, address: crate::transport::Address, tag: u64) -> Self {
		Self(kio::Shared::new(PeerSetupState {
			client,
			address,
			ietf: false,
			track_resync: false,
			peer: Peer::Waiting,
			implementation: Default::default(),
			accept: None,
			relay: Arc::new(AtomicBool::new(true)),
			tag,
		}))
	}

	/// Unique to this session: every route stream of the session shares it.
	pub fn tag(&self) -> u64 {
		self.0.read().tag
	}

	/// Poll for the Node ID the peer's SETUP declared (lite-07), waiting until it arrives.
	pub fn poll_node(&self, waiter: &kio::Waiter) -> std::task::Poll<Option<crate::route::NodeName>> {
		self.poll_get(waiter, |setup| setup.node)
	}

	/// Whether the peer may be a relay, so far as its SETUP tells: true until it arrives, then
	/// whether it declared a Node ID.
	pub fn relay(&self) -> Arc<AtomicBool> {
		self.0.read().relay.clone()
	}

	/// Tell `link` once the peer's SETUP arrives that it accepted the connection credential.
	pub fn accepting(self, link: crate::auth::Link) -> Self {
		link.await_acceptance();
		self.0.lock().accept = Some(link);
		self
	}

	/// Publish the peer's advertised implementation to `slot` once its SETUP arrives.
	pub fn with_implementation(self, slot: crate::setup::PeerImplementation) -> Self {
		self.0.lock().implementation = slot;
		self
	}

	pub(super) fn receive(&self, received: ReceivedSetup) -> Result<(), crate::Error> {
		let mut state = self.0.lock();
		if ((state.client || state.address == crate::transport::Address::Uri) && received.setup.path.is_some())
			|| (state.client && (received.role_present || received.setup.token.is_some()))
		{
			return Err(crate::Error::ProtocolViolation);
		}
		state.set(received.setup)?;
		let accept = state.accept.take();
		drop(state);
		if let Some(link) = accept {
			link.accepted();
		}
		Ok(())
	}

	/// Note our track resync offer before either endpoint opens a listing.
	pub fn offer_track_resync(self, offered: bool) -> Self {
		self.0.lock().track_resync = offered;
		self
	}

	/// Both endpoints must offer track resync before a listing can lose sync.
	pub fn poll_track_resync(&self, waiter: &kio::Waiter) -> std::task::Poll<bool> {
		if !self.0.read().track_resync {
			return std::task::Poll::Ready(false);
		}
		self.poll_get(waiter, |setup| setup.track_resync)
	}

	/// Whether the peer accepts a SUBSCRIBE that continues another, false until its SETUP says so.
	pub fn handover(&self) -> bool {
		self.0.read().setup().is_some_and(|setup| setup.handover)
	}

	/// Note whether our own SETUP offers the `ietf` extension, before any stream depends on it.
	pub fn offer_ietf(self, ietf: bool) -> Self {
		self.0.lock().ietf = ietf;
		self
	}

	/// Poll whether the `ietf` extension is negotiated: both SETUPs offer it.
	///
	/// Resolves at once when we did not offer it, and otherwise once the peer's SETUP arrives.
	pub fn poll_ietf(&self, waiter: &kio::Waiter) -> std::task::Poll<bool> {
		if !self.0.lock().ietf {
			return std::task::Poll::Ready(false);
		}
		self.poll_get(waiter, |setup| setup.ietf)
	}

	/// Whether the `ietf` extension is negotiated, or `None` before the peer's SETUP arrives.
	pub fn ietf(&self) -> Option<bool> {
		let state = self.0.lock();
		match state.ietf {
			false => Some(false),
			true => state.setup().map(|setup| setup.ietf),
		}
	}

	/// Record the peer's SETUP.
	pub fn set(&self, setup: Setup) -> Result<(), crate::Error> {
		self.0.lock().set(setup)
	}

	/// Claim the Setup Stream before decoding its body, refusing any second stream.
	pub fn claim(&self) -> Result<(), crate::Error> {
		let mut state = self.0.lock();
		match state.peer {
			Peer::Waiting => {
				state.peer = Peer::Claimed;
				Ok(())
			}
			Peer::Claimed | Peer::Received { .. } => Err(crate::Error::ProtocolViolation),
		}
	}

	/// Poll for the peer's advertised probe level, waiting until its SETUP arrives.
	pub fn poll_probe_level(&self, waiter: &kio::Waiter) -> std::task::Poll<ProbeLevel> {
		self.poll_get(waiter, |setup| setup.probe)
	}

	/// Poll for the link cost the peer declared in its SETUP.
	/// `None` when it declared none, meaning the default cost of 1.
	pub fn poll_cost(&self, waiter: &kio::Waiter) -> std::task::Poll<Option<u64>> {
		self.poll_get(waiter, |setup| setup.cost)
	}

	/// Poll for the identity the peer declared in its SETUP, the same on every session to it:
	/// its `Hop`, or since lite-07 the relay of its Node ID. `None` when it declared none: a
	/// leaf with no identity worth excluding.
	pub fn poll_hop(&self, waiter: &kio::Waiter) -> std::task::Poll<Option<crate::Hop>> {
		self.poll_get(waiter, |setup| {
			setup.hop.or_else(|| setup.node.map(|node| node.relay.into()))
		})
	}

	/// Poll for a field of the peer's SETUP.
	///
	/// The peer MUST send exactly one SETUP, so this resolves once that stream is read.
	/// Pends forever if it never does; the caller is session state, dropped with the
	/// driver.
	fn poll_get<T>(&self, waiter: &kio::Waiter, f: impl FnOnce(&Setup) -> T) -> std::task::Poll<T> {
		let state = std::task::ready!(self.0.poll(waiter, |state| match state.setup() {
			Some(_) => std::task::Poll::Ready(()),
			None => std::task::Poll::Pending,
		}));
		std::task::Poll::Ready(f(state.setup().expect("judged under this lock")))
	}
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod registry;
