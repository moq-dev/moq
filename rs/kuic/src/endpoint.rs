//! The endpoint: one socket's connection routing, and how connections are dialed and accepted.

use std::{
	collections::HashMap,
	convert::TryFrom,
	fmt, mem,
	net::{IpAddr, SocketAddr},
	ops::{Index, IndexMut},
	sync::Arc,
};

use bytes::{BufMut, Bytes, BytesMut};
use rand::{Rng, RngExt, rngs::StdRng};
use rustc_hash::FxHashMap;
use slab::Slab;
use thiserror::Error;
use tracing::{debug, error, trace, warn};

pub use crate::config::endpoint::{CidGenerator, Config};
use crate::{
	ConfigError, INITIAL_MTU, Instant, MAX_CID_SIZE, MIN_INITIAL_SIZE, RESET_TOKEN_SIZE, ResetToken, Side, Transmit,
	TransportError, Version,
	cid_generator::ConnectionIdGenerator,
	client,
	coding::BufMutExt,
	config::endpoint::Resolved,
	connection::{Connection, ConnectionArgs, Error as ConnectionError, SideArgs},
	crypto::{self, Keys},
	frame,
	packet::{
		FixedLengthConnectionIdParser, Header, InitialHeader, InitialPacket, PacketDecodeError, PacketNumber,
		PartialDecode, SpaceId,
	},
	path::Id as PathId,
	server,
	shared::{
		ConnectionEvent, ConnectionEventInner, ConnectionId, DatagramConnectionEvent, EcnCodepoint, EndpointEvent,
		EndpointEventInner, IssuedCid, OtherEvent, PathDatagram,
	},
	token::{IncomingToken, InvalidRetryTokenError, Token, TokenPayload},
	transport,
	transport_parameters::{PreferredAddress, TransportParameters},
};

/// Remembers when each source last got a stateless reset, in a table of fixed size
///
/// A single timestamp for the whole endpoint would let one spoofed source packet per interval
/// suppress the resets every real peer needs after a restart. A source only shares its slot with
/// the others that hash to it, under a key an attacker cannot see, so silencing everyone takes
/// spoofing from about as many addresses as there are slots, every interval.
struct ResetLimiter {
	key: u64,
	last: Box<[Option<Instant>; Self::SLOTS]>,
}

impl ResetLimiter {
	const SLOTS: usize = 256;

	fn new(rng: &mut StdRng) -> Self {
		Self {
			key: rng.random(),
			last: Box::new([None; Self::SLOTS]),
		}
	}

	fn slot(&self, source: IpAddr) -> usize {
		use std::hash::{DefaultHasher, Hash, Hasher};

		// SipHash, since a hash whose low bits ignore an address's last octet would crowd a subnet into one slot.
		let mut hasher = DefaultHasher::new();
		hasher.write_u64(self.key);
		source.hash(&mut hasher);
		hasher.finish() as usize % Self::SLOTS
	}

	/// Whether `source` shares a slot with a reset sent less than `interval` ago
	fn limited(&self, source: IpAddr, now: Instant, interval: crate::Duration) -> bool {
		self.last[self.slot(source)].is_some_and(|last| last.saturating_add(interval) > now)
	}

	fn record(&mut self, source: IpAddr, now: Instant) {
		let slot = self.slot(source);
		self.last[slot] = Some(now);
	}
}

/// The main entry point to the library
///
/// This object performs no I/O whatsoever. Instead, it consumes incoming packets and
/// connection-generated events via `handle` and `handle_event`.
pub struct Endpoint {
	rng: StdRng,
	index: ConnectionIndex,
	connections: Slab<ConnectionMeta>,
	/// The paths besides path 0 of each connection that has any, which only a connection that
	/// negotiated multipath has; a connection's entry, never empty, goes with its last path
	other_paths: FxHashMap<ConnectionHandle, FxHashMap<PathId, PathMeta>>,
	local_cid_generator: Box<dyn ConnectionIdGenerator>,
	config: Resolved,
	server_config: Option<Arc<server::Config>>,
	/// Whether the underlying UDP socket promises not to fragment packets
	allow_mtud: bool,
	/// When each source last got a stateless reset
	resets: ResetLimiter,
	/// Buffered Initial messages for pending incoming connections
	incoming_buffers: Slab<IncomingBuffer>,
	all_incoming_buffers_total_bytes: u64,
}

impl Endpoint {
	/// Create a new endpoint
	///
	/// `allow_mtud` enables path MTU detection when requested by `Connection` configuration for
	/// better performance. This requires that outgoing packets are never fragmented, which can be
	/// achieved via e.g. the `IPV6_DONTFRAG` socket option.
	///
	/// Errors on a configuration [`Config::validate`] refuses. Panics if the endpoint cannot be
	/// seeded from the operating system random source.
	pub fn new(config: Config, allow_mtud: bool) -> Result<Self, ConfigError> {
		use rand::SeedableRng;

		let (resolved, cid_generator) = config.resolve()?;
		let mut rng = match config.rng_seed {
			Some(seed) => StdRng::from_seed(seed),
			None => crate::entropy::std_rng(),
		};
		Ok(Self {
			index: ConnectionIndex::default(),
			connections: Slab::new(),
			other_paths: FxHashMap::default(),
			local_cid_generator: cid_generator,
			config: resolved,
			server_config: config.server.map(Arc::new),
			allow_mtud,
			resets: ResetLimiter::new(&mut rng),
			incoming_buffers: Slab::new(),
			all_incoming_buffers_total_bytes: 0,
			rng,
		})
	}

	/// Set the socket's path MTU discovery capability for new dials and pending accepts.
	///
	/// As in [`Self::new`], pass `true` only if the socket prevents IP fragmentation.
	/// On rebind, also call [`Connection::set_allow_mtud`] on each live connection.
	pub fn set_allow_mtud(&mut self, allow_mtud: bool) {
		self.allow_mtud = allow_mtud;
	}

	/// The rustls provider every connection's TLS must be built on
	///
	/// Build dial configs from this handle: [`connect`](Self::connect) refuses one on another.
	pub fn provider(&self) -> &Arc<rustls::crypto::CryptoProvider> {
		&self.config.provider
	}

	/// Replace the server configuration, affecting new incoming connections only
	///
	/// Pending incoming connections retain the configuration active when they first arrived.
	#[cfg(test)]
	pub(crate) fn set_server_config(&mut self, server_config: Option<server::Config>) {
		self.server_config = server_config.map(Arc::new);
	}

	/// Process `EndpointEvent`s emitted from related `Connection`s
	///
	/// In turn, processing this event may return a `ConnectionEvent` for the same `Connection`.
	pub fn handle_event(&mut self, ch: ConnectionHandle, event: EndpointEvent) -> Option<ConnectionEvent> {
		use EndpointEventInner::*;
		match event.0 {
			NeedIdentifiers(path, now, n) => {
				return Some(self.send_new_identifiers(now, ch, path, n));
			}
			ResetToken(path, remote, token) => {
				let owner = (ch, path);
				if let Some((old_remote, old_token)) = self.path_meta(ch, path).reset_token.replace((remote, token)) {
					self.index.connection_reset_tokens.remove(old_remote, old_token, owner);
				}
				if self.index.connection_reset_tokens.insert(remote, token, owner) {
					debug!("duplicate reset token");
				}
			}
			RetireConnectionId(path, now, seq, allow_more_cids) => {
				// A path retired already has no connection IDs left, and gets none back
				if let Some(cid) = self
					.held_path_meta(ch, path)
					.and_then(|meta| meta.loc_cids.remove(&seq))
				{
					trace!(path = path.0, "peer retired CID {}: {}", seq, cid);
					self.index.remove_cid(ch, path, cid);
					if allow_more_cids {
						return Some(self.send_new_identifiers(now, ch, path, 1));
					}
				}
			}
			ForgetResetToken(path) => {
				if let Some((remote, token)) = self.held_path_meta(ch, path).and_then(|meta| meta.reset_token.take()) {
					self.index.connection_reset_tokens.remove(remote, token, (ch, path));
				}
			}
			RetirePath(path) => self.retire_path(ch, path),
			Draining => {}
			Drained => {
				if let Some(conn) = self.connections.try_remove(ch.0) {
					self.index.remove(ch, &conn);
					for (path, meta) in self.other_paths.remove(&ch).into_iter().flatten() {
						self.index.remove_path(ch, path, &meta);
					}
				} else {
					// This indicates a bug in downstream code, which could cause spurious
					// connection loss instead of this error if the CID was (re)allocated prior to
					// the illegal call.
					error!(id = ch.0, "unknown connection drained");
				}
			}
		}
		None
	}

	/// Process an incoming UDP datagram
	///
	/// A response the endpoint sends itself is written to `buf` and described by the
	/// [`DatagramEvent::Response`].
	// Inline, so a driver's loop builds the event in place, for the usual datagram: one a connection
	// ID of path 0 routes. Anything else goes out of line to `handle_rest`, keeping this part small.
	#[inline]
	pub fn handle(&mut self, now: Instant, received: Received, buf: &mut Vec<u8>) -> Option<DatagramEvent> {
		let Received {
			remote,
			local_ip,
			ecn,
			data,
			arrival,
		} = received;
		let datagram_len = data.len();
		// The limit every peer was told (RFC 9000 section 18.2)
		if datagram_len as u64 > self.config.max_udp_payload_size.into_inner() {
			return self.oversized(datagram_len);
		}
		// Partially decode packet or short-circuit if unable
		let (first_decode, remaining) = match PartialDecode::new(
			data,
			&FixedLengthConnectionIdParser::new(self.local_cid_generator.cid_len()),
			self.config.grease_quic_bit,
		) {
			Ok(decoded) => decoded,
			Err(error) => return self.undecodable(error, datagram_len, remote, local_ip, buf),
		};
		let event = DatagramConnectionEvent {
			now,
			arrival,
			remote,
			local_ip,
			ecn,
			first_decode,
			remaining,
		};
		match self.index.get(&event.first_decode) {
			Some(RouteDatagramTo::Connection(ch)) => Some(DatagramEvent::ConnectionEvent(
				ch,
				ConnectionEvent(ConnectionEventInner::Datagram(event)),
			)),
			route => self.handle_rest(route, event, FourTuple { remote, local_ip }, datagram_len, buf),
		}
	}

	/// Drop a datagram larger than the `max_udp_payload_size` this endpoint advertises
	#[cold]
	#[inline(never)]
	fn oversized(&self, datagram_len: usize) -> Option<DatagramEvent> {
		debug!(datagram_len, "dropping datagram over max_udp_payload_size");
		None
	}

	/// Answer a datagram whose first header does not decode
	#[cold]
	#[inline(never)]
	fn undecodable(
		&mut self,
		error: PacketDecodeError,
		datagram_len: usize,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		buf: &mut Vec<u8>,
	) -> Option<DatagramEvent> {
		match error {
			PacketDecodeError::UnsupportedVersion {
				src_cid,
				dst_cid,
				version,
			} => {
				if self.server_config.is_none() {
					debug!("dropping packet with unsupported version");
					return None;
				}
				// RFC 9000 §5.2.2: "Servers MUST drop smaller packets that specify unsupported
				// versions." Responding to short packets would let a spoofed source elicit a
				// Version Negotiation packet larger than the datagram that triggered it.
				if datagram_len < MIN_INITIAL_SIZE as usize {
					debug!("dropping short packet with unsupported version");
					return None;
				}
				trace!("sending version negotiation");
				buf.clear();
				// Negotiate versions
				Header::VersionNegotiate {
					random: self.rng.random::<u8>() | 0x40,
					src_cid: dst_cid,
					dst_cid: src_cid,
				}
				// Version Negotiation has no Length field
				.encode(buf, 0);
				// Grease with a reserved version
				buf.write::<u32>(match version {
					0x0a1a_2a3a => 0x0a1a_2a4a,
					_ => 0x0a1a_2a3a,
				});
				for version in Version::ALL {
					buf.write(version.wire());
				}
				Some(DatagramEvent::Response(Transmit {
					remote,
					ecn: None,
					size: buf.len(),
					segment_size: None,
					local_ip,
					local: None,
				}))
			}
			error => {
				trace!("malformed header: {}", error);
				None
			}
		}
	}

	/// Handle a datagram [`Self::handle`] did not route inline: one for a connection attempt,
	/// another path of a connection, or no connection at all
	#[inline(never)]
	fn handle_rest(
		&mut self,
		route: Option<RouteDatagramTo>,
		mut event: DatagramConnectionEvent,
		addresses: FourTuple,
		datagram_len: usize,
		buf: &mut Vec<u8>,
	) -> Option<DatagramEvent> {
		let now = event.now;
		let dst_cid = event.first_decode.dst_cid();
		let found = match route {
			Some(route) => Some(Found::from(route)),
			None => self.index.find(&addresses, &event.first_decode),
		};
		if let Some(found) = found {
			// Handle packet on existing connection
			match found {
				Found::Incoming(incoming_idx) => {
					let incoming_buffer = &mut self.incoming_buffers[incoming_idx];
					let config = &incoming_buffer.server_config;
					let size = buffered_size(datagram_len);

					if incoming_buffer
						.total_bytes
						.checked_add(size)
						.is_some_and(|n| n <= config.incoming_buffer_size)
						&& self
							.all_incoming_buffers_total_bytes
							.checked_add(size)
							.is_some_and(|n| n <= config.incoming_buffer_size_total)
					{
						event.detach();
						incoming_buffer.datagrams.push(event);
						incoming_buffer.total_bytes += size;
						self.all_incoming_buffers_total_bytes += size;
					}

					None
				}
				Found::Connection(ch, PathId::ZERO) => Some(DatagramEvent::ConnectionEvent(
					ch,
					ConnectionEvent(ConnectionEventInner::Datagram(event)),
				)),
				// Boxed only until the connection handles it, as the datagram's own buffer is, so a
				// flood of spoofed datagrams to a path's connection ID costs an allocation each
				// and holds nothing after
				Found::Connection(ch, path) => Some(DatagramEvent::ConnectionEvent(
					ch,
					ConnectionEvent(ConnectionEventInner::Other(Box::new(OtherEvent::PathDatagram(
						PathDatagram { path, datagram: event },
					)))),
				)),
			}
		} else if event.first_decode.initial_header().is_some() {
			// Potentially create a new connection

			self.handle_first_packet(datagram_len, event, addresses, buf)
		} else if !matches!(event.first_decode.space(), Some(SpaceId::Handshake | SpaceId::Data)) {
			// Unprotected or 0-RTT, sent before the peer could have learned a reset token
			debug!("ignoring non-initial packet for unknown connection {}", dst_cid);
			None
		} else if self.local_cid_generator.validate(dst_cid).is_err() {
			debug!("dropping packet with invalid CID");
			None
		} else if dst_cid.is_empty() {
			trace!("dropping unrecognized packet without ID");
			None
		} else {
			// If we got this far, we're receiving a seemingly valid packet for an unknown
			// connection. Send a stateless reset if possible. A Handshake packet draws one too:
			// until its handshake is confirmed, a client's probes carry nothing else (RFC 9002
			// section 6.2.1), so ignoring them would leave it to its idle timeout.
			self.stateless_reset(now, datagram_len, addresses, dst_cid, buf)
				.map(DatagramEvent::Response)
		}
	}

	fn stateless_reset(
		&mut self,
		now: Instant,
		inciting_dgram_len: usize,
		addresses: FourTuple,
		dst_cid: ConnectionId,
		buf: &mut Vec<u8>,
	) -> Option<Transmit> {
		if self
			.resets
			.limited(addresses.remote.ip(), now, self.config.min_reset_interval)
		{
			debug!("ignoring unexpected packet within minimum stateless reset interval");
			return None;
		}

		/// Minimum amount of padding for the stateless reset to look like a short-header packet
		const MIN_PADDING_LEN: usize = 5;

		// Prevent amplification attacks and reset loops by ensuring we pad to at most 1 byte
		// smaller than the inciting packet.
		let max_padding_len = match inciting_dgram_len.checked_sub(RESET_TOKEN_SIZE) {
			Some(headroom) if headroom > MIN_PADDING_LEN => headroom - 1,
			_ => {
				debug!(
					"ignoring unexpected {} byte packet: not larger than minimum stateless reset size",
					inciting_dgram_len
				);
				return None;
			}
		};

		debug!("sending stateless reset for {} to {}", dst_cid, addresses.remote);
		self.resets.record(addresses.remote.ip(), now);
		// Resets with at least this much padding can't possibly be distinguished from real packets
		const IDEAL_MIN_PADDING_LEN: usize = MIN_PADDING_LEN + MAX_CID_SIZE;
		let padding_len = if max_padding_len <= IDEAL_MIN_PADDING_LEN {
			max_padding_len
		} else {
			self.rng.random_range(IDEAL_MIN_PADDING_LEN..max_padding_len)
		};
		buf.clear();
		buf.reserve(padding_len + RESET_TOKEN_SIZE);
		buf.resize(padding_len, 0);
		self.rng.fill_bytes(&mut buf[0..padding_len]);
		buf[0] = 0b0100_0000 | (buf[0] >> 2);
		buf.extend_from_slice(&ResetToken::new(&*self.config.reset_key, dst_cid));

		debug_assert!(buf.len() < inciting_dgram_len);

		Some(Transmit {
			remote: addresses.remote,
			ecn: None,
			size: buf.len(),
			segment_size: None,
			local_ip: addresses.local_ip,
			local: None,
		})
	}

	/// Initiate a connection
	pub fn connect(&mut self, now: Instant, dial: Dial<'_>) -> Result<(ConnectionHandle, Connection), ConnectError> {
		let Dial {
			config,
			remote,
			server_name,
		} = dial;
		config.transport.validate()?;
		// RFC 10069 section 2: multipath needs non-empty connection IDs and per-path packet
		// protection. A client's receive timestamps go in its ClientHello before it knows whether
		// the server takes multipath, whose ACKs carry them in a frame this end does not send yet.
		// The provider is asked last, and only with a path limit, so it derives no keys otherwise.
		if config.transport.max_paths.is_some()
			&& (config.transport.receive_timestamps.is_some()
				|| self.local_cid_generator.cid_len() == 0
				|| !config.crypto.multipath())
		{
			return Err(ConfigError::Multipath.into());
		}
		if config
			.crypto
			.provider()
			.is_some_and(|provider| !Arc::ptr_eq(provider, &self.config.provider))
		{
			return Err(ConnectError::ProviderMismatch);
		}
		if self.cids_exhausted() {
			return Err(ConnectError::CidsExhausted);
		}
		if remote.port() == 0 || remote.ip().is_unspecified() {
			return Err(ConnectError::InvalidRemoteAddress(remote));
		}

		let remote_id = (config.initial_dst_cid_provider)();
		trace!(initial_dcid = %remote_id);

		let ch = ConnectionHandle(self.connections.vacant_key());
		let Some(loc_cid) = self.new_cid(RouteDatagramTo::Connection(ch)) else {
			return Err(ConnectError::CidsExhausted);
		};
		let params = TransportParameters::new(
			&config.transport,
			&self.config,
			self.local_cid_generator.as_ref(),
			loc_cid,
			None,
			&mut self.rng,
		);
		let tls = config
			.crypto
			.clone()
			.start_session(config.version, server_name, &params)
			.inspect_err(|_| {
				// Remove just issued connection id
				self.index.connection_ids.remove(&loc_cid);
			})?;

		let conn = self.add_connection(
			ch,
			config.version,
			remote_id,
			loc_cid,
			remote_id,
			FourTuple { remote, local_ip: None },
			now,
			tls,
			Arc::new(config.transport.clone()),
			SideArgs::Client {
				token_store: config.token_store.clone(),
				server_name: server_name.into(),
			},
		);
		Ok((ch, conn))
	}

	fn send_new_identifiers(&mut self, now: Instant, ch: ConnectionHandle, path: PathId, num: u64) -> ConnectionEvent {
		// Before anything is reserved, so a drained handle leaves no route behind, and fails even
		// when no ID is asked for or left, as every other event of a connection does
		assert!(
			self.connections.contains(ch.0),
			"identifiers for unknown connection {}",
			ch.0
		);
		let mut ids = vec![];
		for _ in 0..num {
			// Fewer IDs than asked for leave the peer with fewer to migrate to, which beats none left
			// for the connections still to start.
			let Some(id) = self.unused_cid(|index, cid| index.reserve_path(ch, path, cid)) else {
				break;
			};
			let meta = self.path_meta(ch, path);
			let sequence = meta.cids_issued;
			meta.cids_issued += 1;
			meta.loc_cids.insert(sequence, id);
			ids.push(IssuedCid {
				path,
				sequence,
				id,
				reset_token: ResetToken::new(&*self.config.reset_key, id),
			});
		}
		ConnectionEvent(ConnectionEventInner::Other(Box::new(OtherEvent::NewIdentifiers(
			path, ids, now, num,
		))))
	}

	/// Generate and reserve a local connection ID for path 0, or `None` once the generator's space
	/// is nearly held, where finding a free one could take arbitrarily long
	fn new_cid(&mut self, route_to: RouteDatagramTo) -> Option<ConnectionId> {
		self.unused_cid(|index, cid| index.reserve(cid, route_to))
	}

	/// A local connection ID no path of any connection held, which `reserve` routes unless one
	/// does, or `None` once the generator's space is nearly held, where finding a free one could
	/// take arbitrarily long, or once a bounded search found none free
	fn unused_cid(
		&mut self,
		mut reserve: impl FnMut(&mut ConnectionIndex, ConnectionId) -> bool,
	) -> Option<ConnectionId> {
		// A generator that overstates its `entropy_bits` can hold far fewer CIDs than `cids_full`
		// counts on, so the search is bounded too. An honest one, at most 7/8 held below
		// `cids_full`, misses all 64 tries with odds under (7/8)^64 (about 2e-4) at that edge,
		// and far less below it; the caller then issues fewer CIDs or refuses the connection.
		const MAX_CID_ATTEMPTS: usize = 64;
		if self.cids_full() {
			return None;
		}
		for _ in 0..MAX_CID_ATTEMPTS {
			let cid = self.local_cid_generator.generate_cid();
			if cid.is_empty() {
				// Zero-length CID; nothing to track
				debug_assert_eq!(self.local_cid_generator.cid_len(), 0);
				return Some(cid);
			}
			if reserve(&mut self.index, cid) {
				return Some(cid);
			}
		}
		None
	}

	/// What this end keeps for path `path` of connection `ch`, added for a path it has none for
	fn path_meta(&mut self, ch: ConnectionHandle, path: PathId) -> &mut PathMeta {
		// Indexed first, so a handle past its drain panics for every path alike
		let zero = &mut self.connections[ch].zero;
		match path {
			PathId::ZERO => zero,
			_ => self.other_paths.entry(ch).or_default().entry(path).or_default(),
		}
	}

	/// What this end keeps for path `path` of connection `ch`, if it keeps anything
	fn held_path_meta(&mut self, ch: ConnectionHandle, path: PathId) -> Option<&mut PathMeta> {
		let zero = &mut self.connections[ch].zero;
		match path {
			PathId::ZERO => Some(zero),
			_ => self.other_paths.get_mut(&ch)?.get_mut(&path),
		}
	}

	/// Stop routing path `path` of connection `ch`, and forget its reset token
	fn retire_path(&mut self, ch: ConnectionHandle, path: PathId) {
		let zero = &mut self.connections[ch].zero;
		let gone = match path {
			// Path 0's record is part of the connection's, which stays until it drains
			PathId::ZERO => PathMeta {
				cids_issued: zero.cids_issued,
				loc_cids: mem::take(&mut zero.loc_cids),
				reset_token: zero.reset_token.take(),
			},
			_ => {
				let Some(paths) = self.other_paths.get_mut(&ch) else {
					return;
				};
				let Some(gone) = paths.remove(&path) else {
					return;
				};
				if paths.is_empty() {
					self.other_paths.remove(&ch);
				}
				gone
			}
		};
		self.index.remove_path(ch, path, &gone);
	}

	fn handle_first_packet(
		&mut self,
		datagram_len: usize,
		mut event: DatagramConnectionEvent,
		addresses: FourTuple,
		buf: &mut Vec<u8>,
	) -> Option<DatagramEvent> {
		let dst_cid = event.first_decode.dst_cid();
		let header = event.first_decode.initial_header().unwrap();

		let Some(server_config) = &self.server_config else {
			debug!("packet for unrecognized connection {}", dst_cid);
			return self
				.stateless_reset(event.now, datagram_len, addresses, dst_cid, buf)
				.map(DatagramEvent::Response);
		};

		if datagram_len < MIN_INITIAL_SIZE as usize {
			debug!("ignoring short initial for connection {}", dst_cid);
			return None;
		}

		// Saturation only happens under heavy load, where deriving initial keys per Initial just to
		// reply with CONNECTION_REFUSED would starve packet processing for existing connections.
		// An attempt holds its first datagram until the application disposes of it, so the byte
		// budget bounds memory however large the datagrams are, and the count bounds the slots.
		let size = buffered_size(datagram_len);
		if self.cids_exhausted()
			|| self.incoming_buffers.len() >= server_config.max_incoming
			|| size > server_config.incoming_buffer_size
			|| self
				.all_incoming_buffers_total_bytes
				.checked_add(size)
				.is_none_or(|n| n > server_config.incoming_buffer_size_total)
		{
			debug!("ignoring initial for connection {} due to saturation", dst_cid);
			return None;
		}

		// Decoding refused every other version.
		let version = Version::from_wire(header.version)?;
		let Some(crypto) = server_config.crypto.initial_keys(version, dst_cid) else {
			// Without the suite there is no key to protect even a close with.
			warn!("dropping initial: the server's TLS provider lacks TLS13_AES_128_GCM_SHA256");
			return None;
		};
		if server_config.token_key.is_none() {
			// Every attempt may need a Retry or a NEW_TOKEN, which the server could not seal.
			warn!("dropping initial: the server's TLS provider lacks TLS13_AES_256_GCM_SHA384");
			return None;
		}

		// The attempt is charged for this datagram's length, so it must not pin the receive batch.
		event.detach();
		let mut packet = match event.first_decode.finish(Some(&*crypto.header.remote)) {
			Ok(packet) => packet,
			Err(e) => {
				trace!("unable to decode initial packet: {}", e);
				return None;
			}
		};

		if !packet.reserved_bits_valid() {
			debug!("dropping connection attempt with invalid reserved bits");
			return None;
		}

		#[expect(
			clippy::panic,
			reason = "dispatch checked the Initial header before completing the same decode"
		)]
		let Header::Initial(header) = packet.header else {
			panic!("non-initial packet in handle_first_packet()");
		};

		// Initial keys derive from the destination CID, so this does not prove who sent it, but it
		// keeps junk that merely looks like an Initial from holding a slot or earning a reply.
		let packet_number = header.number.expand(0);
		if crypto
			.packet
			.remote
			.decrypt(PathId::ZERO, packet_number, &packet.header_data, &mut packet.payload)
			.is_err()
		{
			debug!(packet_number, "dropping initial that fails authentication");
			return None;
		}

		if let Err(reason) = self.early_validate_first_packet(&header) {
			return Some(DatagramEvent::Response(self.initial_close(
				version,
				addresses,
				&crypto,
				header.src_cid,
				reason,
				buf,
			)));
		}

		let server_config = self.server_config.as_ref().unwrap().clone();

		let token = match IncomingToken::from_header(&header, &server_config, addresses.remote) {
			Ok(token) => token,
			Err(InvalidRetryTokenError) => {
				debug!("rejecting invalid retry token");
				return Some(DatagramEvent::Response(self.initial_close(
					version,
					addresses,
					&crypto,
					header.src_cid,
					TransportError::INVALID_TOKEN(""),
					buf,
				)));
			}
		};

		let incoming_idx = self.incoming_buffers.insert(IncomingBuffer {
			server_config,
			datagrams: Vec::new(),
			total_bytes: size,
		});
		self.all_incoming_buffers_total_bytes += size;
		self.index
			.insert_initial_incoming(addresses, header.dst_cid, incoming_idx);

		Some(DatagramEvent::NewConnection(Incoming {
			received_at: event.now,
			version,
			addresses,
			ecn: event.ecn,
			packet: InitialPacket {
				header,
				header_data: packet.header_data,
				payload: packet.payload,
			},
			rest: event.remaining,
			crypto,
			token,
			incoming_idx,
			improper_drop_warner: IncomingImproperDropWarner,
		}))
	}

	/// Attempt to accept this incoming connection (an error may still occur)
	///
	/// Equivalent to [`start_accept()`](Self::start_accept) followed by [`Accepting::accept()`] and
	/// [`finish_accept()`](Self::finish_accept).
	// box err to avoid clippy::result_large_err
	pub fn accept(
		&mut self,
		incoming: Incoming,
		now: Instant,
		buf: &mut Vec<u8>,
	) -> Result<(ConnectionHandle, Connection), Box<AcceptError>> {
		let accepting = self.start_accept(incoming, now, buf)?;
		self.finish_accept(accepting.accept(), buf)
	}

	/// Begin accepting this incoming connection, reserving endpoint state for it
	///
	/// This is the first of three phases which together are equivalent to
	/// [`accept()`](Self::accept). It does only the work that needs the endpoint: validating the
	/// attempt, issuing connection IDs, and arranging for datagrams addressed to the connection to
	/// be buffered. TLS session setup, connection construction, and first-packet handling are
	/// deferred to [`Accepting::accept()`], which does not need the endpoint and can therefore run
	/// concurrently with other operations on it, e.g. outside a lock guarding it. The result must
	/// then be passed to [`finish_accept()`](Self::finish_accept) on this endpoint, which registers
	/// the connection and delivers the buffered datagrams to it, or releases the reserved state if
	/// the handshake failed.
	///
	/// Until `finish_accept`, the attempt counts toward [`server::Config::max_incoming`]. Its datagrams,
	/// including the first, count toward the 10 MiB per-attempt buffer and the 100 MiB shared buffer.
	///
	/// On error, no endpoint state remains reserved for the attempt.
	// box err to avoid clippy::result_large_err
	pub fn start_accept(
		&mut self,
		incoming: Incoming,
		now: Instant,
		buf: &mut Vec<u8>,
	) -> Result<Accepting, Box<AcceptError>> {
		let remote_address_validated = incoming.remote_address_validated();

		let packet_number = incoming.packet.header.number.expand(0);
		let version = incoming.version;
		let InitialHeader { src_cid, dst_cid, .. } = incoming.packet.header;
		let server_config = self.incoming_buffers[incoming.incoming_idx].server_config.clone();

		// Still handshaking, so the handshake idle timeout applies, not the idle timeout.
		if incoming
			.received_at
			.checked_add(server_config.transport.handshake_timeout)
			.is_some_and(|deadline| deadline <= now)
		{
			debug!("abandoning accept of stale initial");
			self.ignore(incoming);
			return Err(Box::new(AcceptError {
				cause: ConnectionError::TimedOut,
				response: None,
			}));
		}

		if self.cids_exhausted() {
			return Err(self.refuse_cids_exhausted(incoming, buf));
		}

		let Some(loc_cid) = self.new_cid(RouteDatagramTo::Incoming(incoming.incoming_idx)) else {
			return Err(self.refuse_cids_exhausted(incoming, buf));
		};
		let mut params = TransportParameters::new(
			&server_config.transport,
			&self.config,
			self.local_cid_generator.as_ref(),
			loc_cid,
			Some(&server_config),
			&mut self.rng,
		);
		params.stateless_reset_token = Some(ResetToken::new(&*self.config.reset_key, loc_cid));
		// RFC 10069 section 2.1 has a client refuse the parameter with its own zero-length
		// connection ID, so it goes only to a client that can take it
		if src_cid.is_empty() {
			params.initial_max_path_id = None;
		}
		params.original_dst_cid = Some(incoming.token.orig_dst_cid);
		params.retry_src_cid = incoming.token.retry_src_cid;
		let mut pref_addr_cid = None;
		if server_config.has_preferred_address() {
			let Some(cid) = self.new_cid(RouteDatagramTo::Incoming(incoming.incoming_idx)) else {
				self.index.retire(loc_cid);
				return Err(self.refuse_cids_exhausted(incoming, buf));
			};
			pref_addr_cid = Some(cid);
			params.preferred_address = Some(PreferredAddress {
				address_v4: server_config.preferred_address_v4,
				address_v6: server_config.preferred_address_v6,
				connection_id: cid,
				stateless_reset_token: ResetToken::new(&*self.config.reset_key, cid),
			});
		}

		// The attempt is now committed: the `Incoming` is consumed, and the state reserved above is
		// released only by `finish_accept`.
		let Incoming {
			received_at,
			addresses,
			ecn,
			packet,
			rest,
			crypto,
			incoming_idx,
			improper_drop_warner,
			token,
			..
		} = incoming;
		improper_drop_warner.dismiss();

		let mut rng_seed = [0; 32];
		self.rng.fill_bytes(&mut rng_seed);
		let server_crypto = server_config.crypto.clone();
		let args = ConnectionArgs {
			grease_quic_bit: self.config.grease_quic_bit,
			transport_config: Arc::new(server_config.transport.clone()),
			init_cid: dst_cid,
			orig_dst_cid: token.orig_dst_cid,
			loc_cid,
			rem_cid: src_cid,
			remote: addresses.remote,
			local_ip: addresses.local_ip,
			local_cid_len: self.local_cid_generator.cid_len(),
			local_cid_lifetime: self.local_cid_generator.cid_lifetime(),
			now: received_at,
			version,
			allow_mtud: self.allow_mtud,
			rng_seed,
			side_args: SideArgs::Server {
				server_config,
				pref_addr_cid,
				path_validated: remote_address_validated,
			},
		};

		Ok(Accepting {
			incoming_idx,
			packet_number,
			packet,
			rest,
			ecn,
			crypto,
			server_crypto,
			params,
			args,
			guard: AcceptDropGuard,
		})
	}

	/// Refuse `incoming` for want of connection IDs, releasing everything it held
	fn refuse_cids_exhausted(&mut self, incoming: Incoming, buf: &mut Vec<u8>) -> Box<AcceptError> {
		debug!("refusing connection");
		let response = self.initial_close(
			incoming.version,
			incoming.addresses,
			&incoming.crypto,
			incoming.packet.header.src_cid,
			TransportError::CONNECTION_REFUSED(""),
			buf,
		);
		self.ignore(incoming);
		Box::new(AcceptError {
			cause: ConnectionError::CidsExhausted,
			response: Some(response),
		})
	}

	/// Complete acceptance of a connection begun by [`start_accept()`](Self::start_accept)
	///
	/// Must be called on the same endpoint. On success, the connection is registered with the
	/// endpoint and any datagrams for it that arrived since `start_accept` are delivered to it.
	/// On failure, the state reserved by `start_accept` is released, and `buf` may be populated
	/// with a close packet to send to the peer, as for [`accept()`](Self::accept).
	// box err to avoid clippy::result_large_err
	pub fn finish_accept(
		&mut self,
		accepted: Accepted,
		buf: &mut Vec<u8>,
	) -> Result<(ConnectionHandle, Connection), Box<AcceptError>> {
		let Accepted {
			incoming_idx,
			init_cid,
			loc_cid,
			pref_addr_cid,
			addresses,
			version,
			src_cid,
			crypto,
			result,
			guard,
		} = accepted;
		guard.dismiss();

		match result {
			Ok(conn) => {
				let incoming_buffer = self.remove_incoming_buffer(incoming_idx);
				if init_cid.is_empty() {
					self.index.incoming_attempt_remotes.remove(&addresses);
				}
				let ch = ConnectionHandle(self.connections.vacant_key());
				self.register_connection(ch, init_cid, loc_cid, pref_addr_cid, addresses, Side::Server);
				trace!(id = ch.0, icid = %init_cid, "new connection");
				let mut conn = *conn;
				// The driver may have rebound while this accept ran outside its endpoint lock.
				conn.set_allow_mtud(self.allow_mtud);
				for event in incoming_buffer.datagrams {
					conn.handle_event(ConnectionEvent(ConnectionEventInner::Datagram(event)))
				}
				Ok((ch, conn))
			}
			Err(cause) => self.finish_accept_error(
				incoming_idx,
				init_cid,
				loc_cid,
				pref_addr_cid,
				addresses,
				version,
				src_cid,
				crypto,
				cause,
				buf,
			),
		}
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "these values are the reserved accept state released together"
	)]
	fn finish_accept_error(
		&mut self,
		incoming_idx: usize,
		init_cid: ConnectionId,
		loc_cid: ConnectionId,
		pref_addr_cid: Option<ConnectionId>,
		addresses: FourTuple,
		version: Version,
		src_cid: ConnectionId,
		crypto: Keys,
		cause: ConnectionError,
		buf: &mut Vec<u8>,
	) -> Result<(ConnectionHandle, Connection), Box<AcceptError>> {
		debug!("handshake failed: {}", cause);
		let response = match &cause {
			ConnectionError::TransportError(e) => {
				Some(self.initial_close(version, addresses, &crypto, src_cid, e.clone(), buf))
			}
			_ => None,
		};
		self.index.remove_initial_incoming(&addresses, init_cid);
		self.index.retire(loc_cid);
		if let Some(cid) = pref_addr_cid {
			self.index.retire(cid);
		}
		self.remove_incoming_buffer(incoming_idx);
		Err(Box::new(AcceptError { cause, response }))
	}

	/// Check if we should refuse an authenticated connection attempt by its header alone
	fn early_validate_first_packet(&mut self, header: &InitialHeader) -> Result<(), TransportError> {
		// RFC9000 §7.2 dictates that initial (client-chosen) destination CIDs must be at least 8
		// bytes. If this is a Retry packet, then the length must instead match our usual CID
		// length. If we ever issue non-Retry address validation tokens via `NEW_TOKEN`, then we'll
		// also need to validate CID length for those after decoding the token.
		if header.dst_cid.len() < 8
			&& (header.token.is_empty() || header.dst_cid.len() != self.local_cid_generator.cid_len())
		{
			debug!(
				"rejecting connection due to invalid DCID length {}",
				header.dst_cid.len()
			);
			return Err(TransportError::PROTOCOL_VIOLATION("invalid destination CID length"));
		}

		Ok(())
	}

	/// Reject this incoming connection attempt
	pub fn refuse(&mut self, incoming: Incoming, buf: &mut Vec<u8>) -> Transmit {
		self.remove_incoming_state(&incoming);
		incoming.improper_drop_warner.dismiss();

		self.initial_close(
			incoming.version,
			incoming.addresses,
			&incoming.crypto,
			incoming.packet.header.src_cid,
			TransportError::CONNECTION_REFUSED(""),
			buf,
		)
	}

	/// Respond with a retry packet, requiring the client to retry with address validation
	///
	/// Errors if `incoming.may_retry()` is false.
	pub fn retry(&mut self, incoming: Incoming, buf: &mut Vec<u8>) -> Result<Transmit, RetryError> {
		if !incoming.may_retry() {
			return Err(RetryError(Box::new(incoming)));
		}

		let server_config = self.incoming_buffers[incoming.incoming_idx].server_config.clone();
		self.remove_incoming_state(&incoming);
		incoming.improper_drop_warner.dismiss();

		// First Initial
		// The peer will use this as the DCID of its following Initials. It is not reserved: an
		// Initial to an ID a connection holds routes to that connection, which drops it, so a
		// collision only fails this attempt, which the application may retry.
		let loc_cid = self.local_cid_generator.generate_cid();

		let payload = TokenPayload::Retry {
			address: incoming.addresses.remote,
			orig_dst_cid: incoming.packet.header.dst_cid,
			issued: kio::clock::wall(),
		};
		let token_key =
			(server_config.token_key.as_deref()).expect("an attempt only starts on a config with a token key");
		let token = Token::new(payload, &mut self.rng).encode(token_key);

		let header = Header::Retry {
			src_cid: loc_cid,
			dst_cid: incoming.packet.header.src_cid,
			version: incoming.packet.header.version,
		};

		// A Retry has no Length field
		buf.clear();
		let encode = header.encode(buf, 0);
		buf.put_slice(&token);
		buf.extend_from_slice(
			&server_config
				.crypto
				.retry_tag(incoming.version, incoming.packet.header.dst_cid, buf),
		);
		encode.finish(buf, &*incoming.crypto.header.local, None);

		Ok(Transmit {
			remote: incoming.addresses.remote,
			ecn: None,
			size: buf.len(),
			segment_size: None,
			local_ip: incoming.addresses.local_ip,
			local: None,
		})
	}

	/// Ignore this incoming connection attempt, not sending any packet in response
	///
	/// Doing this actively, rather than merely dropping the [`Incoming`], is necessary to prevent
	/// memory leaks due to state within [`Endpoint`] tracking the incoming connection.
	pub fn ignore(&mut self, incoming: Incoming) {
		self.remove_incoming_state(&incoming);
		incoming.improper_drop_warner.dismiss();
	}

	/// Remove endpoint state associated with an `Incoming`.
	fn remove_incoming_state(&mut self, incoming: &Incoming) {
		self.index
			.remove_initial_incoming(&incoming.addresses, incoming.packet.header.dst_cid);
		self.remove_incoming_buffer(incoming.incoming_idx);
	}

	fn remove_incoming_buffer(&mut self, incoming_idx: usize) -> IncomingBuffer {
		let incoming_buffer = self.incoming_buffers.remove(incoming_idx);
		self.all_incoming_buffers_total_bytes -= incoming_buffer.total_bytes;
		incoming_buffer
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "private plumbing; a single-use argument struct would only rename the parameters"
	)]
	fn add_connection(
		&mut self,
		ch: ConnectionHandle,
		version: Version,
		init_cid: ConnectionId,
		loc_cid: ConnectionId,
		rem_cid: ConnectionId,
		addresses: FourTuple,
		now: Instant,
		tls: Box<dyn crypto::Session>,
		transport_config: Arc<transport::Config>,
		side_args: SideArgs,
	) -> Connection {
		let mut rng_seed = [0; 32];
		self.rng.fill_bytes(&mut rng_seed);
		let side = side_args.side();
		let pref_addr_cid = side_args.pref_addr_cid();
		let conn = Connection::new(
			tls,
			ConnectionArgs {
				grease_quic_bit: self.config.grease_quic_bit,
				transport_config,
				init_cid,
				// Only a client's connection starts here, so no Retry came before it
				orig_dst_cid: init_cid,
				loc_cid,
				rem_cid,
				remote: addresses.remote,
				local_ip: addresses.local_ip,
				local_cid_len: self.local_cid_generator.cid_len(),
				local_cid_lifetime: self.local_cid_generator.cid_lifetime(),
				now,
				version,
				allow_mtud: self.allow_mtud,
				rng_seed,
				side_args,
			},
		);

		self.register_connection(ch, init_cid, loc_cid, pref_addr_cid, addresses, side);

		conn
	}

	/// Register endpoint-owned metadata and routes for an active connection.
	fn register_connection(
		&mut self,
		ch: ConnectionHandle,
		init_cid: ConnectionId,
		loc_cid: ConnectionId,
		pref_addr_cid: Option<ConnectionId>,
		addresses: FourTuple,
		side: Side,
	) {
		let mut zero = PathMeta::default();
		zero.loc_cids.insert(zero.cids_issued, loc_cid);
		zero.cids_issued += 1;

		if let Some(cid) = pref_addr_cid {
			debug_assert_eq!(zero.cids_issued, 1, "preferred address cid seq must be 1");
			zero.loc_cids.insert(zero.cids_issued, cid);
			zero.cids_issued += 1;
		}

		let id = self.connections.insert(ConnectionMeta {
			init_cid,
			zero,
			addresses,
			side,
		});
		debug_assert_eq!(id, ch.0, "connection handle allocation out of sync");

		let conn_meta = &self.connections[ch];
		if conn_meta.side.is_server() {
			self.index.insert_initial(conn_meta.init_cid, ch);
		}
		for cid in conn_meta.zero.loc_cids.values() {
			if cid.is_empty() {
				match conn_meta.side {
					Side::Server => {
						self.index.incoming_connection_remotes.insert(conn_meta.addresses, ch);
					}
					Side::Client => {
						self.index
							.outgoing_connection_remotes
							.insert(conn_meta.addresses.remote, ch);
					}
				}
			} else {
				self.index.connection_ids.insert(*cid, RouteDatagramTo::Connection(ch));
			}
		}
	}

	fn initial_close(
		&mut self,
		version: Version,
		addresses: FourTuple,
		crypto: &Keys,
		remote_id: ConnectionId,
		reason: TransportError,
		buf: &mut Vec<u8>,
	) -> Transmit {
		// We don't need to worry about CID collisions in initial closes because the peer
		// shouldn't respond, and if it does, and the CID collides, we'll just drop the
		// unexpected response.
		let local_id = self.local_cid_generator.generate_cid();
		let number = PacketNumber::U8(0);
		let header = Header::Initial(InitialHeader {
			dst_cid: remote_id,
			src_cid: local_id,
			number,
			token: Bytes::new(),
			version: version.wire(),
		});

		buf.clear();
		let partial_encode = header.encode(buf, INITIAL_MTU.into());
		let max_len = INITIAL_MTU as usize - partial_encode.header_len - crypto.packet.local.tag_len();
		frame::Close::from(reason).encode(buf, max_len);
		buf.resize(buf.len() + crypto.packet.local.tag_len(), 0);
		partial_encode.finish(
			buf,
			&*crypto.header.local,
			Some((PathId::ZERO, 0, &*crypto.packet.local)),
		);
		Transmit {
			remote: addresses.remote,
			ecn: None,
			size: buf.len(),
			segment_size: None,
			local_ip: addresses.local_ip,
			local: None,
		}
	}

	/// The largest UDP payload this endpoint accepts from peers
	#[cfg(test)]
	pub(crate) fn max_udp_payload_size(&self) -> u64 {
		self.config.max_udp_payload_size.into_inner()
	}

	/// The key this endpoint signs stateless reset tokens with
	#[cfg(test)]
	pub(crate) fn reset_key(&self) -> &dyn crypto::HmacKey {
		&*self.config.reset_key
	}

	/// The minimum interval between outgoing stateless resets this endpoint keeps
	#[cfg(test)]
	pub(crate) fn min_reset_interval(&self) -> crate::Duration {
		self.config.min_reset_interval
	}

	/// Number of connections that are currently open
	pub fn open_connections(&self) -> usize {
		self.connections.len()
	}

	/// Whether `datagram` from `remote` ends in the stateless reset token a connection's peer
	/// issued, so [`handle`](Self::handle) would route it to that connection
	///
	/// A stateless reset carries a random connection ID, so a caller that routes datagrams by
	/// connection ID before handing them over checks this first.
	pub fn is_stateless_reset(&self, remote: SocketAddr, datagram: &[u8]) -> bool {
		datagram.len().checked_sub(RESET_TOKEN_SIZE).is_some_and(|start| {
			self.index
				.connection_reset_tokens
				.get(remote, &datagram[start..])
				.is_some()
		})
	}

	/// Counter for the number of bytes currently used
	/// in the buffers for Initial messages for pending incoming connections
	/// and accepts that are still being finalized
	#[cfg(test)]
	pub(crate) fn incoming_buffer_bytes(&self) -> u64 {
		self.all_incoming_buffers_total_bytes
	}

	/// Datagrams buffered for pending attempts after their first
	#[cfg(test)]
	pub(crate) fn incoming_buffered_datagrams(&self) -> usize {
		self.incoming_buffers
			.iter()
			.map(|(_, buffer)| buffer.datagrams.len())
			.sum()
	}

	#[cfg(test)]
	pub(crate) fn known_connections(&self) -> usize {
		let x = self.connections.len();
		debug_assert_eq!(x, self.index.connection_ids_initial.len());
		// Not all connections have unique remotes, and 0-length CIDs might not be in use.
		debug_assert!(x >= self.index.incoming_connection_remotes.len());
		debug_assert!(x >= self.index.outgoing_connection_remotes.len());
		self.assert_routes();
		x
	}

	#[cfg(test)]
	pub(crate) fn known_cids(&self) -> usize {
		self.index.connection_ids.len() + self.index.path_cids.len()
	}

	/// The paths besides path 0 this end keeps anything for, over every connection
	#[cfg(test)]
	pub(crate) fn known_other_paths(&self) -> usize {
		self.other_paths.values().map(|paths| paths.len()).sum()
	}

	/// The reset tokens this end matches incoming datagrams against
	#[cfg(test)]
	pub(crate) fn known_reset_tokens(&self) -> usize {
		self.index
			.connection_reset_tokens
			.0
			.values()
			.map(|tokens| tokens.len())
			.sum()
	}

	/// Path `path`'s connection IDs of connection `ch`, by sequence number
	#[cfg(test)]
	pub(crate) fn path_cids(
		&self,
		ch: ConnectionHandle,
		path: PathId,
	) -> std::collections::BTreeMap<u64, ConnectionId> {
		let meta = match path {
			PathId::ZERO => self.connections.get(ch.0).map(|conn| &conn.zero),
			_ => self.other_paths.get(&ch).and_then(|paths| paths.get(&path)),
		};
		meta.into_iter()
			.flat_map(|meta| meta.loc_cids.iter().map(|(&seq, &cid)| (seq, cid)))
			.collect()
	}

	/// Check that the routes are exactly what the records of live connections hold, so none
	/// outlives the path or connection it names, or names a handle a later connection reuses
	///
	/// An attempt not yet a connection holds path 0's IDs too, which must name its live buffer.
	#[cfg(test)]
	pub(crate) fn assert_routes(&self) {
		use std::collections::{HashMap, HashSet};

		let mut held = HashMap::new();
		let mut tokens = HashSet::new();
		let mut record = |ch: ConnectionHandle, path: PathId, meta: &PathMeta| {
			for &cid in meta.loc_cids.values().filter(|cid| !cid.is_empty()) {
				assert!(held.insert(cid, (ch, path)).is_none(), "{cid} held twice");
			}
			if let Some((remote, token)) = meta.reset_token {
				tokens.insert((remote, token, (ch, path)));
			}
		};
		for (key, conn) in &self.connections {
			record(ConnectionHandle(key), PathId::ZERO, &conn.zero);
		}
		for (&ch, paths) in &self.other_paths {
			assert!(self.connections.contains(ch.0), "paths kept for drained {ch:?}");
			assert!(!paths.is_empty(), "empty path map kept for {ch:?}");
			for (&path, meta) in paths {
				assert_ne!(path, PathId::ZERO, "path 0 kept apart from its connection");
				record(ch, path, meta);
			}
		}

		for (&cid, &owner) in &self.index.path_cids {
			assert!(
				!self.index.connection_ids.contains_key(&cid),
				"{cid} routed by both maps"
			);
			assert_eq!(held.get(&cid), Some(&owner), "{cid} routed to {owner:?}");
		}
		for (&cid, &route) in &self.index.connection_ids {
			match route {
				RouteDatagramTo::Connection(ch) => {
					assert_eq!(held.get(&cid), Some(&(ch, PathId::ZERO)), "{cid} routed to {ch:?}")
				}
				RouteDatagramTo::Incoming(idx) => {
					assert!(
						self.incoming_buffers.contains(idx),
						"{cid} routed to finished attempt {idx}"
					)
				}
			}
		}
		for (cid, (ch, path)) in &held {
			match *path {
				PathId::ZERO => assert!(
					matches!(self.index.connection_ids.get(cid), Some(RouteDatagramTo::Connection(c)) if c == ch),
					"{cid} of {ch:?} not routed"
				),
				_ => assert_eq!(self.index.path_cids.get(cid), Some(&(*ch, *path)), "{cid} not routed"),
			}
		}

		// Duplicates leave one owner per token, which must still hold it
		for (&remote, entries) in &self.index.connection_reset_tokens.0 {
			assert!(!entries.is_empty(), "empty reset token map kept for {remote}");
			for (&token, &owner) in entries {
				assert!(
					tokens.contains(&(remote, token, owner)),
					"stale reset token for {owner:?}"
				);
			}
		}
	}

	/// Whether we've used up 3/4 of the available CID space
	///
	/// We leave a quarter unused for the IDs that handshakes and established connections still
	/// ask for, which [`new_cid`](Self::new_cid) draws on until [`cids_full`](Self::cids_full).
	fn cids_exhausted(&self) -> bool {
		self.cid_space_over(2)
	}

	/// Whether we've used up 7/8 of the available CID space, past which a free one is too costly to find
	fn cids_full(&self) -> bool {
		self.cid_space_over(3)
	}

	/// Whether more than `1 - 2^-shift` of the generator's IDs are held. We don't bother to check
	/// when the generator has more than 32 random bits because 2^32 connections is a lot.
	fn cid_space_over(&self, shift: u32) -> bool {
		let bits = self.local_cid_generator.entropy_bits();
		if bits == 0 || bits > 32 {
			return false;
		}

		let space = 1u64 << bits;
		// A search runs only while at least one ID is free, or it would never end in a space of 2 or 4
		let reserve = (space >> shift).max(1);
		let len = (self.index.connection_ids.len() + self.index.path_cids.len()) as u64;

		len > (space - reserve)
	}
}

impl fmt::Debug for Endpoint {
	fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt.debug_struct("Endpoint")
			.field("rng", &self.rng)
			.field("index", &self.index)
			.field("connections", &self.connections)
			.field("other_paths", &self.other_paths)
			.field("server_config", &self.server_config)
			// incoming_buffers too large
			.field("incoming_buffers.len", &self.incoming_buffers.len())
			.field(
				"all_incoming_buffers_total_bytes",
				&self.all_incoming_buffers_total_bytes,
			)
			.finish()
	}
}

/// Buffered Initial messages for a pending incoming connection
struct IncomingBuffer {
	server_config: Arc<server::Config>,
	datagrams: Vec<DatagramConnectionEvent>,
	/// What [`buffered_size`] charged for every datagram held, the first included
	total_bytes: u64,
}

/// What an attempt is charged for holding a datagram: its bytes plus the event that carries them
///
/// A datagram can be a single byte, so its length alone would let a byte budget hold millions of
/// events, each far larger than the bytes it was charged for.
fn buffered_size(datagram_len: usize) -> u64 {
	(datagram_len + mem::size_of::<DatagramConnectionEvent>()) as u64
}

/// Part of protocol state incoming datagrams can be routed to
#[derive(Copy, Clone, Debug)]
enum RouteDatagramTo {
	Incoming(usize),
	/// A connection, on path 0
	Connection(ConnectionHandle),
}

/// Where [`ConnectionIndex::find`] routes a datagram that no connection ID of path 0 does
enum Found {
	Incoming(usize),
	/// A connection, on a path of it
	Connection(ConnectionHandle, PathId),
}

impl From<RouteDatagramTo> for Found {
	fn from(route: RouteDatagramTo) -> Self {
		match route {
			RouteDatagramTo::Incoming(idx) => Self::Incoming(idx),
			RouteDatagramTo::Connection(ch) => Self::Connection(ch, PathId::ZERO),
		}
	}
}

/// Maps packets to existing connections
#[derive(Default, Debug)]
struct ConnectionIndex {
	/// Identifies connections based on the initial DCID the peer utilized
	///
	/// Uses a standard `HashMap` to protect against hash collision attacks.
	///
	/// Used by the server, not the client.
	connection_ids_initial: HashMap<ConnectionId, RouteDatagramTo>,
	/// Identifies connections based on locally created CIDs
	///
	/// Uses a cheaper hash function since keys are locally created
	connection_ids: FxHashMap<ConnectionId, RouteDatagramTo>,
	/// Identifies the paths besides path 0 by the CIDs issued for them, kept apart from
	/// `connection_ids` so path 0's datagrams route as they would without paths
	///
	/// No CID is in both: [`Self::reserve`] and [`Self::reserve_path`] take only one neither
	/// holds.
	path_cids: FxHashMap<ConnectionId, (ConnectionHandle, PathId)>,
	/// Identifies incoming connections with zero-length CIDs
	///
	/// Uses a standard `HashMap` to protect against hash collision attacks.
	incoming_connection_remotes: HashMap<FourTuple, ConnectionHandle>,
	/// Identifies connection attempts whose Initial has a zero-length destination CID, which is
	/// all a retransmit of it has to match on, until they become connections
	///
	/// Uses a standard `HashMap` to protect against hash collision attacks.
	incoming_attempt_remotes: HashMap<FourTuple, usize>,
	/// Identifies outgoing connections with zero-length CIDs
	///
	/// We don't yet support explicit source addresses for client connections, and zero-length CIDs
	/// require a unique four-tuple, so at most one client connection with zero-length local CIDs
	/// may be established per remote. We must omit the local address from the key because we don't
	/// necessarily know what address we're sending from, and hence receiving at.
	///
	/// Uses a standard `HashMap` to protect against hash collision attacks.
	outgoing_connection_remotes: HashMap<SocketAddr, ConnectionHandle>,
	/// Reset tokens provided by the peer for the CID each path of each connection is currently
	/// sending to
	///
	/// Incoming stateless resets do not have correct CIDs, so we need this to identify the correct
	/// recipient, if any.
	connection_reset_tokens: ResetTokenTable,
}

impl ConnectionIndex {
	/// Associate an incoming connection with its initial destination CID, or its four-tuple when
	/// that is empty
	fn insert_initial_incoming(&mut self, addresses: FourTuple, dst_cid: ConnectionId, incoming_key: usize) {
		if dst_cid.is_empty() {
			self.incoming_attempt_remotes.insert(addresses, incoming_key);
			return;
		}
		self.connection_ids_initial
			.insert(dst_cid, RouteDatagramTo::Incoming(incoming_key));
	}

	/// Remove what [`insert_initial_incoming`](Self::insert_initial_incoming) associated
	fn remove_initial_incoming(&mut self, addresses: &FourTuple, dst_cid: ConnectionId) {
		if dst_cid.is_empty() {
			self.incoming_attempt_remotes.remove(addresses);
			return;
		}
		self.remove_initial(dst_cid);
	}

	/// Remove an association with an initial destination CID
	fn remove_initial(&mut self, dst_cid: ConnectionId) {
		if dst_cid.is_empty() {
			return;
		}
		let removed = self.connection_ids_initial.remove(&dst_cid);
		debug_assert!(removed.is_some());
	}

	/// Associate a connection with its initial destination CID
	fn insert_initial(&mut self, dst_cid: ConnectionId, connection: ConnectionHandle) {
		if dst_cid.is_empty() {
			return;
		}
		self.connection_ids_initial
			.insert(dst_cid, RouteDatagramTo::Connection(connection));
	}

	/// Discard a connection ID of path 0, whatever it routes to
	fn retire(&mut self, dst_cid: ConnectionId) {
		self.connection_ids.remove(&dst_cid);
	}

	/// Route `cid` to `route_to` on path 0, returning whether no path's route held it already
	fn reserve(&mut self, cid: ConnectionId, route_to: RouteDatagramTo) -> bool {
		use std::collections::hash_map::Entry;
		// Empty unless a connection opened another path, and an empty map hashes nothing
		if self.path_cids.contains_key(&cid) {
			return false;
		}
		match self.connection_ids.entry(cid) {
			Entry::Vacant(e) => {
				e.insert(route_to);
				true
			}
			Entry::Occupied(_) => false,
		}
	}

	/// Route `cid` to path `path` of connection `ch`, returning whether no path's route held it
	/// already
	fn reserve_path(&mut self, ch: ConnectionHandle, path: PathId, cid: ConnectionId) -> bool {
		use std::collections::hash_map::Entry;
		if path == PathId::ZERO {
			return self.reserve(cid, RouteDatagramTo::Connection(ch));
		}
		if self.connection_ids.contains_key(&cid) {
			return false;
		}
		match self.path_cids.entry(cid) {
			Entry::Vacant(e) => {
				e.insert((ch, path));
				true
			}
			Entry::Occupied(_) => false,
		}
	}

	/// Stop routing `cid` of path `path` of connection `ch`, unless it routes elsewhere
	fn remove_cid(&mut self, ch: ConnectionHandle, path: PathId, cid: ConnectionId) {
		use std::collections::hash_map::Entry;
		if cid.is_empty() {
			return;
		}
		let removed = match path {
			PathId::ZERO => match self.connection_ids.entry(cid) {
				Entry::Occupied(e) if matches!(e.get(), RouteDatagramTo::Connection(c) if *c == ch) => {
					e.remove();
					true
				}
				_ => false,
			},
			_ => match self.path_cids.entry(cid) {
				Entry::Occupied(e) if *e.get() == (ch, path) => {
					e.remove();
					true
				}
				_ => false,
			},
		};
		debug_assert!(removed, "{cid} of {ch:?} on {path:?} was not routed to it");
	}

	/// Remove all references to a connection but its paths besides path 0
	fn remove(&mut self, ch: ConnectionHandle, conn: &ConnectionMeta) {
		if conn.side.is_server() {
			self.remove_initial(conn.init_cid);
		}
		// Without connection IDs, a later connection to the same address may hold these by now
		if self.incoming_connection_remotes.get(&conn.addresses) == Some(&ch) {
			self.incoming_connection_remotes.remove(&conn.addresses);
		}
		if self.outgoing_connection_remotes.get(&conn.addresses.remote) == Some(&ch) {
			self.outgoing_connection_remotes.remove(&conn.addresses.remote);
		}
		self.remove_path(ch, PathId::ZERO, &conn.zero);
	}

	/// Remove all references to path `path` of connection `ch`
	fn remove_path(&mut self, ch: ConnectionHandle, path: PathId, meta: &PathMeta) {
		for &cid in meta.loc_cids.values() {
			self.remove_cid(ch, path, cid);
		}
		if let Some((remote, token)) = meta.reset_token {
			self.connection_reset_tokens.remove(remote, token, (ch, path));
		}
	}

	/// The route of a datagram to one of path 0's connection IDs, which nearly every datagram is
	#[inline]
	fn get(&self, datagram: &PartialDecode) -> Option<RouteDatagramTo> {
		let cid = datagram.dst_cid();
		match cid.is_empty() {
			true => None,
			false => self.connection_ids.get(&cid).copied(),
		}
	}

	/// Find the existing connection that `datagram` should be routed to, if any, when
	/// [`Self::get`] found none
	fn find(&self, addresses: &FourTuple, datagram: &PartialDecode) -> Option<Found> {
		let cid = datagram.dst_cid();
		if !cid.is_empty()
			&& let Some(&(ch, path)) = self.path_cids.get(&cid)
		{
			return Some(Found::Connection(ch, path));
		}
		if datagram.is_initial()
			&& let Some(&route) = self.connection_ids_initial.get(&cid)
		{
			return Some(route.into());
		}
		if cid.is_empty() {
			// Multipath needs connection IDs, so only path 0 goes without
			if let Some(&ch) = self.incoming_connection_remotes.get(addresses) {
				return Some(Found::Connection(ch, PathId::ZERO));
			}
			if let Some(&idx) = self.incoming_attempt_remotes.get(addresses) {
				return Some(Found::Incoming(idx));
			}
			if let Some(&ch) = self.outgoing_connection_remotes.get(&addresses.remote) {
				return Some(Found::Connection(ch, PathId::ZERO));
			}
		}
		let data = datagram.data();
		if data.len() < RESET_TOKEN_SIZE {
			return None;
		}
		self.connection_reset_tokens
			.get(addresses.remote, &data[data.len() - RESET_TOKEN_SIZE..])
			.map(|&(ch, path)| Found::Connection(ch, path))
	}
}

#[derive(Debug)]
pub(crate) struct ConnectionMeta {
	init_cid: ConnectionId,
	/// Path 0's connection IDs and reset token; [`Endpoint::other_paths`] keeps any other path's
	zero: PathMeta,
	/// Remote/local addresses the connection began with
	///
	/// Only needed to support connections with zero-length CIDs, which cannot migrate, so we don't
	/// bother keeping it up to date.
	addresses: FourTuple,
	side: Side,
}

/// What the endpoint keeps for one path of a connection
#[derive(Debug, Default)]
struct PathMeta {
	/// Number of local connection IDs issued for the path, which numbers the next
	cids_issued: u64,
	/// Each local connection ID of the path the peer has not retired, by sequence number
	loc_cids: FxHashMap<u64, ConnectionId>,
	/// Reset token provided by the peer for the CID the path currently sends to, and the address
	/// it sends to
	reset_token: Option<(SocketAddr, ResetToken)>,
}

/// A UDP datagram for [`Endpoint::handle`]
#[derive(Debug)]
pub struct Received {
	/// The address the datagram came from
	pub remote: SocketAddr,
	/// The local IP address the datagram was sent to, if the socket reports it
	pub local_ip: Option<IpAddr>,
	/// The explicit congestion notification bits the datagram arrived with
	pub ecn: Option<EcnCodepoint>,
	/// The datagram's payload, which may hold several coalesced QUIC packets
	pub data: BytesMut,
	/// When the datagram arrived, or `None` if the socket doesn't know, which measures its ACK
	/// Delay from the `now` it is handled at and reports no receive timestamp for it
	pub arrival: Option<Arrival>,
}

/// When a [`Received`] datagram arrived
///
/// A GRO batch has one stamp for all its datagrams, so each carries the same `at`, and only the
/// first is one to `report`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Arrival {
	/// When it arrived, as precisely as the socket knows, which its ACK Delay counts from
	pub at: Instant,
	/// Whether to report `at` as its receive timestamp, to a peer that asks for them
	pub report: bool,
}

/// An outgoing connection for [`Endpoint::connect`]
#[derive(Debug, Clone, Copy)]
pub struct Dial<'a> {
	/// How to dial
	pub config: &'a client::Config,
	/// The address to dial
	pub remote: SocketAddr,
	/// The name the server's certificate must cover
	pub server_name: &'a str,
}

/// Identifies a `Connection` within its endpoint, which reuses it once the connection drains
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ConnectionHandle(pub(crate) usize);

impl fmt::Display for ConnectionHandle {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.0.fmt(f)
	}
}

impl Index<ConnectionHandle> for Slab<ConnectionMeta> {
	type Output = ConnectionMeta;
	fn index(&self, ch: ConnectionHandle) -> &ConnectionMeta {
		&self[ch.0]
	}
}

impl IndexMut<ConnectionHandle> for Slab<ConnectionMeta> {
	fn index_mut(&mut self, ch: ConnectionHandle) -> &mut ConnectionMeta {
		&mut self[ch.0]
	}
}

/// Event resulting from processing a single datagram
pub enum DatagramEvent {
	/// The datagram is redirected to its `Connection`
	ConnectionEvent(ConnectionHandle, ConnectionEvent),
	/// The datagram may result in starting a new `Connection`
	NewConnection(Incoming),
	/// Response generated directly by the endpoint
	Response(Transmit),
}

/// An incoming connection for which the server has not yet begun its part of the handshake.
pub struct Incoming {
	received_at: Instant,
	version: Version,
	addresses: FourTuple,
	ecn: Option<EcnCodepoint>,
	packet: InitialPacket,
	rest: Option<BytesMut>,
	crypto: Keys,
	token: IncomingToken,
	incoming_idx: usize,
	improper_drop_warner: IncomingImproperDropWarner,
}

impl Incoming {
	/// The local IP address which was used when the peer established the connection
	///
	/// Returns `None` when the receiving socket did not report a local address.
	pub fn local_ip(&self) -> Option<IpAddr> {
		self.addresses.local_ip
	}

	/// The peer's UDP address
	pub fn remote_address(&self) -> SocketAddr {
		self.addresses.remote
	}

	/// Whether the socket address that is initiating this connection has been validated
	///
	/// This means that the sender of the initial packet has proved that they can receive traffic
	/// sent to `self.remote_address()`.
	///
	/// If `self.remote_address_validated()` is false, `self.may_retry()` is guaranteed to be true.
	/// The inverse is not guaranteed.
	pub fn remote_address_validated(&self) -> bool {
		self.token.validated
	}

	/// Whether it is legal to respond with a retry packet
	///
	/// If `self.remote_address_validated()` is false, `self.may_retry()` is guaranteed to be true.
	/// The inverse is not guaranteed.
	pub fn may_retry(&self) -> bool {
		self.token.retry_src_cid.is_none()
	}
}

impl fmt::Debug for Incoming {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Incoming")
			.field("addresses", &self.addresses)
			.field("ecn", &self.ecn)
			// packet doesn't implement debug
			// rest is too big and not meaningful enough
			.field("token", &self.token)
			.field("incoming_idx", &self.incoming_idx)
			// improper drop warner contains no information
			.finish_non_exhaustive()
	}
}

struct IncomingImproperDropWarner;

impl IncomingImproperDropWarner {
	fn dismiss(self) {
		mem::forget(self);
	}
}

impl Drop for IncomingImproperDropWarner {
	fn drop(&mut self) {
		warn!(
			"kuic::endpoint::Incoming dropped without passing to Endpoint::accept/refuse/retry/ignore \
               (may cause memory leak and eventual inability to accept new connections)"
		);
	}
}

/// Warns when an [`Accepting`] or [`Accepted`] is dropped before [`Endpoint::finish_accept()`]
struct AcceptDropGuard;

impl AcceptDropGuard {
	fn dismiss(self) {
		mem::forget(self);
	}
}

impl Drop for AcceptDropGuard {
	fn drop(&mut self) {
		warn!(
			"kuic::Accepting or Accepted dropped before reaching Endpoint::finish_accept \
             (leaks connection IDs and buffered datagrams, and may cause eventual inability to \
             accept new connections)"
		);
	}
}

/// Errors in the parameters being used to create a new connection
///
/// These arise before any I/O has been performed.
#[derive(Debug, Error, Clone, PartialEq)]
#[non_exhaustive]
pub enum ConnectError {
	/// The endpoint can no longer create new connections
	///
	/// Indicates that a necessary component of the endpoint has been dropped or otherwise disabled.
	#[error("endpoint stopping")]
	EndpointStopping,
	/// The connection could not be created because not enough of the CID space is available
	///
	/// Try using longer connection IDs
	#[error("CIDs exhausted")]
	CidsExhausted,
	/// The given server name was malformed
	#[error("invalid server name: {0}")]
	InvalidServerName(String),
	/// The remote [`SocketAddr`] supplied was malformed
	///
	/// Examples include attempting to connect to port 0, or using an inappropriate address family.
	#[error("invalid remote address: {0}")]
	InvalidRemoteAddress(SocketAddr),
	/// The client configuration is invalid
	#[error("invalid client config: {0}")]
	Config(#[from] ConfigError),
	/// rustls refused the client config, such as one without TLS 1.3
	#[error("TLS config: {0}")]
	Tls(rustls::Error),
	/// The client config's crypto provider is not the endpoint's
	///
	/// Compared by handle: build the config on [`Endpoint::provider`].
	#[error("the client config's crypto provider is not the endpoint's")]
	ProviderMismatch,
}

/// Error type for attempting to accept an [`Incoming`]
#[derive(Debug)]
pub struct AcceptError {
	/// Underlying error describing reason for failure
	pub cause: ConnectionError,
	/// Optional response to transmit back
	pub response: Option<Transmit>,
}

/// An incoming connection whose acceptance has begun, see [`Endpoint::start_accept()`]
///
/// Call [`accept()`](Self::accept) to construct the connection, and pass the result to
/// [`Endpoint::finish_accept()`]. Dropping this instead leaks the endpoint state reserved for the
/// connection, which is reported with a warning.
#[must_use = "must be completed with `Accepting::accept` and `Endpoint::finish_accept`"]
pub struct Accepting {
	incoming_idx: usize,
	// The first packet, processed once the connection is constructed
	packet_number: u64,
	packet: InitialPacket,
	rest: Option<BytesMut>,
	ecn: Option<EcnCodepoint>,
	// Initial keys, retained to send a close if the handshake fails
	crypto: Keys,
	// Inputs to connection construction
	server_crypto: Arc<dyn crypto::ServerConfig>,
	params: TransportParameters,
	args: ConnectionArgs,
	guard: AcceptDropGuard,
}

impl Accepting {
	/// Construct the connection and process its first packet
	///
	/// This is the computationally expensive part of accepting a connection and requires no
	/// access to the [`Endpoint`]. The result must be passed to [`Endpoint::finish_accept()`]
	/// whether or not the first packet was processed successfully.
	pub fn accept(self) -> Accepted {
		let Self {
			incoming_idx,
			packet_number,
			packet,
			rest,
			ecn,
			crypto,
			server_crypto,
			params,
			args,
			guard,
		} = self;
		// Copy out what `finish_accept` needs before `args` is consumed
		let &ConnectionArgs {
			init_cid,
			loc_cid,
			rem_cid: src_cid,
			remote,
			local_ip,
			now,
			version,
			..
		} = &args;
		let pref_addr_cid = args.side_args.pref_addr_cid();

		let result = server_crypto
			.start_session(version, &params)
			.map_err(ConnectionError::TransportError)
			.and_then(|tls| {
				let mut conn = Connection::new(tls, args);
				conn.handle_first_packet(now, remote, ecn, packet_number, packet, rest)
					.map(|()| Box::new(conn))
			});

		Accepted {
			incoming_idx,
			init_cid,
			loc_cid,
			pref_addr_cid,
			addresses: FourTuple { remote, local_ip },
			version,
			src_cid,
			crypto,
			result,
			guard,
		}
	}
}

impl fmt::Debug for Accepting {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Accepting")
			.field("incoming_idx", &self.incoming_idx)
			.field("init_cid", &self.args.init_cid)
			.field("remote", &self.args.remote)
			.finish_non_exhaustive()
	}
}

/// The outcome of [`Accepting::accept()`], to be passed to [`Endpoint::finish_accept()`]
///
/// Dropping this leaks the endpoint state reserved for the connection, which is reported with a
/// warning.
#[must_use = "must be passed to `Endpoint::finish_accept`"]
pub struct Accepted {
	// Endpoint state reserved by `start_accept`, re-pointed at the connection or released by
	// `finish_accept`
	incoming_idx: usize,
	init_cid: ConnectionId,
	loc_cid: ConnectionId,
	pref_addr_cid: Option<ConnectionId>,
	addresses: FourTuple,
	// For the close response if the handshake failed
	version: Version,
	src_cid: ConnectionId,
	crypto: Keys,
	result: Result<Box<Connection>, ConnectionError>,
	guard: AcceptDropGuard,
}

impl fmt::Debug for Accepted {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Accepted")
			.field("incoming_idx", &self.incoming_idx)
			.field("init_cid", &self.init_cid)
			.field("remote", &self.addresses.remote)
			.field("result", &self.result)
			.finish_non_exhaustive()
	}
}

/// Error for attempting to retry an [`Incoming`] which already bears a token from a previous retry
#[derive(Debug, Error)]
#[error("retry() with validated Incoming")]
pub struct RetryError(Box<Incoming>);

impl RetryError {
	/// Get the [`Incoming`]
	pub fn into_incoming(self) -> Incoming {
		*self.0
	}
}

/// Reset Tokens which are associated with peer socket addresses
///
/// The standard `HashMap` is used since both `SocketAddr` and `ResetToken` are
/// peer generated and might be usable for hash collision attacks.
///
/// Each token is matched to the path of a connection that registered it last, until that path
/// lets it go. A peer that issues one token twice, from one address, can so lose resets to every
/// path that holds it, and only its own.
#[derive(Default, Debug)]
struct ResetTokenTable(HashMap<SocketAddr, HashMap<ResetToken, (ConnectionHandle, PathId)>>);

impl ResetTokenTable {
	/// Match `token` from `remote` to `owner`, returning whether it was another's
	fn insert(&mut self, remote: SocketAddr, token: ResetToken, owner: (ConnectionHandle, PathId)) -> bool {
		self.0
			.entry(remote)
			.or_default()
			.insert(token, owner)
			.is_some_and(|old| old != owner)
	}

	/// Stop matching `token` from `remote` to `owner`, leaving it matched to any other that took
	/// it over
	fn remove(&mut self, remote: SocketAddr, token: ResetToken, owner: (ConnectionHandle, PathId)) {
		use std::collections::hash_map::Entry;
		let Entry::Occupied(mut tokens) = self.0.entry(remote) else {
			return;
		};
		if let Entry::Occupied(held) = tokens.get_mut().entry(token)
			&& *held.get() == owner
		{
			held.remove();
		}
		if tokens.get().is_empty() {
			tokens.remove_entry();
		}
	}

	fn get(&self, remote: SocketAddr, token: &[u8]) -> Option<&(ConnectionHandle, PathId)> {
		let token = ResetToken::from(<[u8; RESET_TOKEN_SIZE]>::try_from(token).ok()?);
		self.0.get(&remote)?.get(&token)
	}
}

/// Identifies a connection by the combination of remote and local addresses
///
/// Including the local ensures good behavior when the host has multiple IP addresses on the same
/// subnet and zero-length connection IDs are in use.
#[derive(Hash, Eq, PartialEq, Debug, Copy, Clone)]
struct FourTuple {
	remote: SocketAddr,
	// A single socket can only listen on a single port, so no need to store it explicitly
	local_ip: Option<IpAddr>,
}
