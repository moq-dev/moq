//! A single QUIC connection: its state machine and why it ends.

use std::{
	cmp,
	collections::VecDeque,
	convert::TryFrom,
	fmt, io, mem,
	net::{IpAddr, SocketAddr},
	ops::RangeBounds,
	sync::Arc,
	task::Poll,
};

use bytes::{Bytes, BytesMut};
use frame::StreamMetaVec;

use rand::{RngExt, SeedableRng, rngs::StdRng};
use thiserror::Error;
use tracing::{debug, error, trace, trace_span};

use crate::{
	Dir, Duration, Frame, Instant, Limits, LimitsError, MAX_CID_SIZE, MAX_STREAM_COUNT, MAX_TRANSMIT_SIZE,
	MIN_INITIAL_SIZE, Rate, Side, StreamId, TIMER_GRANULARITY, TokenStore, Transmit, TransportError,
	TransportErrorCode, VarInt, Version,
	cid_queue::CidQueue,
	coding::BufMutExt,
	crypto::{self, KeyPair, Keys, PacketKey},
	frame::{self, Close, FrameStruct, NewConnectionId, NewToken},
	packet::{
		FixedLengthConnectionIdParser, Header, InitialHeader, InitialPacket, LongType, Packet, PacketNumber,
		PartialDecode, SpaceId,
	},
	path::Id as PathId,
	server,
	shared::{
		ConnectionEvent, ConnectionEventInner, ConnectionId, DatagramConnectionEvent, EcnCodepoint, EndpointEvent,
		EndpointEventInner, OtherEvent, PathDatagram,
	},
	token::{ResetToken, Token, TokenPayload},
	transport,
	transport_parameters::TransportParameters,
};

mod ack_frequency;
use ack_frequency::AckFrequencyState;

mod assembler;
use assembler::Assembler;

mod bandwidth_probe;
use bandwidth_probe::BandwidthProbe;

mod cid_state;
use cid_state::{CidState, Cids, Retirement};

pub(crate) mod datagram;
use datagram::DatagramState;
pub use datagram::Datagrams;

mod keep_alive;

mod lost_packets;

mod mtud;
mod multipath;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use multipath::PathFrameStats;
pub mod mux;

mod packet_builder;
use packet_builder::PacketBuilder;

mod packet_crypto;
use packet_crypto::PrevCrypto;

mod paths;
use paths::{Challenge, Path, PathData, PathState, Report, same_local};

pub(crate) mod qlog;
use qlog::QlogSink;

mod rate;

mod route;
use route::{Many, One, Paths, Route};

mod forward;

mod send_buffer;

mod receive_timestamps;

mod sent_packets;
#[cfg(feature = "_fuzz")]
pub use sent_packets::Bench as BenchSentPackets;
mod slots;
mod spaces;
mod state;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) use spaces::Retransmits;
use spaces::{
	NumberSpace, PacketNumberFilter, PacketSpace, PacketSpaces, SendableFrames, SentPacket, Spaces, ThinRetransmits,
};
use state::{Phase, State};

mod stats;
use stats::Counters;

/// Identifies one connection, so state handed out by it cannot be returned to another.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ConnectionTag(u64);

impl ConnectionTag {
	/// A tag no other connection in this process has.
	pub(crate) fn next() -> Self {
		static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
		Self(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
	}
}
pub use stats::{CreditStats, FrameStats, HeldStats, PathStats, SendCreditStats, Stats, UdpStats};

pub(crate) mod streams;
pub use streams::Streams;
pub(crate) use streams::{StreamsState, recv, send};

mod timer;

pub(crate) mod waits;
use crate::congestion;
use timer::{PathTimer, Timer, TimerTable};

/// Protocol state and logic for a single QUIC connection
///
/// Objects of this type receive [`ConnectionEvent`]s and emit [`EndpointEvent`]s to make
/// progress. To handle timeouts, a `Connection` returns timer updates and
/// expects timeouts through various methods. A number of simple getter methods are exposed
/// to allow callers to inspect some of the connection state.
///
/// `Connection` has roughly 4 types of methods:
///
/// - A. Simple getters, taking `&self`
/// - B. Handlers for incoming events from the network or system, named `handle_*`.
/// - C. State machine mutators, for incoming commands from the application. For convenience we
///   refer to this as "performing I/O" below, however as per the design of this library none of the
///   functions actually perform system-level I/O. Examples include releasing a [receive lease](recv::Stream::release)
///   and [resetting a send stream](send::Stream::reset).
/// - D. Polling functions for outgoing events or actions for the caller to
///   take, named `poll_*`.
///
/// The simplest way to use this API correctly is to call (B) and (C) whenever
/// appropriate, then after each of those calls, as soon as feasible call all
/// polling methods (D) and deal with their outputs appropriately, e.g. by
/// passing it to the application or by making a system-level I/O call. You
/// should call the polling functions in this order:
///
/// 1. [`poll_transmit`](Self::poll_transmit)
/// 2. [`poll_timeout`](Self::poll_timeout)
/// 3. [`poll_endpoint_events`](Self::poll_endpoint_events)
///
/// Currently the only actual dependency is from (2) to (1), however additional
/// dependencies may be added in future, so the above order is recommended.
///
/// (A) may be called whenever desired.
///
/// Care should be made to ensure that the input events represent monotonically
/// increasing time. Specifically, calling [`handle_timeout`](Self::handle_timeout)
/// with events of the same [`Instant`] may be interleaved in any order with a
/// call to [`handle_event`](Self::handle_event) at that same instant; however
/// events or timeouts with different instants must not be interleaved.
pub struct Connection {
	inner: Inner,
}

/// The connection compiled for its route
///
/// The one-path route sits inline, as the drivers hold [`Connection`] by value; the many-path
/// route is boxed, as only a connection that negotiated multipath pays for it.
#[expect(
	clippy::large_enum_variant,
	reason = "the one-path route stays inline (moq-dev/moq#10049): boxing it cost allocator time on seven counted rows"
)]
enum Inner {
	One(Conn<One>),
	Many(Box<Conn<Many>>),
}

/// A connection's state and logic, compiled once per [`Route`]
pub(crate) struct Conn<R: Route> {
	/// What only the route keeps for the whole connection
	route: R::State,
	/// Whether the endpoint accepts any value for the fixed bit
	grease_quic_bit: bool,
	config: Arc<transport::Config>,
	/// Where qlog events go, from [`transport::Config::qlog`]
	qlog: QlogSink,
	rng: StdRng,
	crypto: Box<dyn crypto::Session>,
	/// The CID we initially chose, for use during the handshake
	handshake_cid: ConnectionId,
	/// The CID the peer initially chose, for use during the handshake
	rem_handshake_cid: ConnectionId,
	/// Each path's state, behind the route
	paths: R::Paths<Path<R>>,
	/// Each path's connection IDs: only path 0's on the one-path route
	cids: R::Paths<Cids>,
	/// Incremented every time we see a new path
	///
	/// Stored separately from `path.generation` to account for aborted migrations
	path_counter: u64,
	/// Whether MTU detection is supported in this environment
	allow_mtud: bool,
	state: State,
	side: ConnectionSide,
	key_phase: bool,
	/// How many packets are in the current key phase. Used only for `Data` space.
	key_phase_size: u64,
	/// Transport parameters set by the peer
	peer_params: TransportParameters,
	/// Source ConnectionId of the first packet received from the peer
	orig_rem_cid: ConnectionId,
	/// Destination ConnectionId sent by the client on the first Initial
	initial_dst_cid: ConnectionId,
	/// The value that the server included in the Source Connection ID field of a Retry packet, if
	/// one was received
	retry_src_cid: Option<ConnectionId>,
	endpoint_events: VecDeque<EndpointEventInner>,
	/// Whether `EndpointEventInner::Draining` was emitted, which happens once.
	///
	/// Not derived from `state`: `Draining` is reached by more than one route, and the
	/// endpoint must hear of each connection once.
	draining_reported: bool,
	/// Whether the spin bit is in use for this connection
	spin_enabled: bool,
	/// What each encryption level keeps, whatever path its packets take: initial, handshake, 1-RTT.
	/// Each path numbers its packets in its own spaces.
	spaces: PacketSpaces,
	/// Highest usable packet number space
	highest_space: SpaceId,
	/// 1-RTT keys used prior to a key update
	prev_crypto: Option<PrevCrypto<R::Path>>,
	/// 1-RTT keys to be used for the next key update
	///
	/// These are generated in advance to prevent timing attacks and/or DoS by third-party attackers
	/// spoofing key updates.
	next_crypto: Option<KeyPair<Box<dyn PacketKey>>>,
	/// Whether the idle timer should be reset the next time an ack-eliciting packet is transmitted.
	permit_idle_reset: bool,
	/// Negotiated idle timeout
	idle_timeout: Option<Duration>,
	/// The configured PING interval, from [`Limits::ping_interval`]; see [`Self::probe_interval`]
	ping_interval: Option<Duration>,
	/// How much earlier than [`Self::probe_interval`] this connection probes
	keep_alive_jitter: keep_alive::Jitter,
	liveness: keep_alive::Liveness,
	timers: TimerTable,
	/// Number of packets received which could not be authenticated
	authentication_failures: u64,
	/// Authenticated 1-RTT packets that arrived before the handshake completed, to be processed
	/// once it has
	early_1rtt: Vec<EarlyPacket>,
	/// Packets that arrived before their keys, to be processed once those keys are available
	undecryptable: Vec<UndecryptablePacket>,

	//
	// ACK frequency
	//
	ack_frequency: AckFrequencyState,
	/// Sequence numbers span all paths, but the public view follows the handshake path alone.
	next_report: u64,
	observed: Option<frame::ObservedAddress>,

	/// When handshake CRYPTO was last recovered ahead of the PTO ([`Self::recover_crypto_early`])
	early_crypto_sent: Option<Instant>,

	//
	// Congestion Control
	//
	/// Reused to hand the congestion controller the packets an ACK acknowledged
	acked: Vec<congestion::Acked>,
	/// When received 1-RTT packets arrived, kept while the peer asks for receive timestamps
	receive_timestamps: Option<receive_timestamps::Log>,
	/// When the datagram being handled arrived, if the socket knows
	arrival: Option<Instant>,
	/// Resends in-flight data to probe for bandwidth while `app_limited`
	bandwidth_probe: BandwidthProbe,
	/// Holds sending to a cap below whatever the congestion controller allows
	send_rate: Option<rate::Bucket>,

	streams: StreamsState,
	/// State of the unreliable datagram extension
	datagrams: DatagramState,
	/// The counters kept for the whole connection; each path keeps its own
	stats: Counters,
	/// QUIC version used for the connection.
	version: Version,
}

impl<R: Route> Conn<R> {
	pub(crate) fn new(crypto: Box<dyn crypto::Session>, args: ConnectionArgs) -> Self {
		let ConnectionArgs {
			grease_quic_bit,
			transport_config: config,
			init_cid,
			loc_cid,
			rem_cid,
			remote,
			local_ip,
			local_cid_len,
			local_cid_lifetime,
			now,
			version,
			allow_mtud,
			rng_seed,
			side_args,
		} = args;
		let pref_addr_cid = side_args.pref_addr_cid();
		let path_validated = side_args.path_validated();
		let connection_side = ConnectionSide::from(side_args);
		let side = connection_side.side();
		let initial_space = PacketSpace {
			crypto: Some(crypto.initial_keys(init_cid, side)),
			..PacketSpace::new()
		};
		let state = State::new(state::Handshake {
			rem_cid_set: side.is_server(),
			expected_token: Bytes::new(),
			client_hello: None,
			ack_heard: false,
		});
		let mut rng = StdRng::from_seed(rng_seed);
		let path = PathData::new(remote, allow_mtud, None, 0, now, rng.random(), &config);
		// Drawn in this order, which the packets a connection sends depend on
		// A small initial key phase size ensures peers that don't handle key updates correctly
		// fail sooner rather than later. It's okay for both peers to do this, as the first one
		// to perform an update will reset the other's key phase size in `update_keys`, and a
		// simultaneous key update by both is just like a regular key update with a really fast
		// response. Inspired by quic-go's similar behavior of performing the first key update
		// at the 100th short-header packet.
		let key_phase_size = rng.random_range(10..1000);
		let spin_enabled = config.allow_spin && rng.random_ratio(7, 8);
		#[cfg(test)]
		let packet_number_filter = match config.deterministic_packet_numbers {
			false => PacketNumberFilter::new(&mut rng),
			true => PacketNumberFilter::disabled(),
		};
		#[cfg(not(test))]
		let packet_number_filter = PacketNumberFilter::new(&mut rng);
		let mut this = Self {
			route: R::state(),
			grease_quic_bit,
			qlog: config.qlog_sink(),
			crypto,
			handshake_cid: loc_cid,
			rem_handshake_cid: rem_cid,
			paths: R::Paths::new(Path::new(
				path,
				Spaces::with_handshake(now),
				packet_number_filter,
				R::PathState::new(now),
			)),
			cids: R::Paths::new(Cids {
				local: CidState::new(
					local_cid_len,
					local_cid_lifetime,
					now,
					if pref_addr_cid.is_some() { 2 } else { 1 },
				),
				remote: Some(CidQueue::new(rem_cid)),
			}),
			path_counter: 0,
			allow_mtud,
			state,
			side: connection_side,
			key_phase: false,
			key_phase_size,
			peer_params: TransportParameters::default(),
			orig_rem_cid: rem_cid,
			initial_dst_cid: init_cid,
			retry_src_cid: None,
			endpoint_events: VecDeque::new(),
			draining_reported: false,
			spin_enabled,
			spaces: PacketSpaces::new(initial_space),
			highest_space: SpaceId::Initial,
			prev_crypto: None,
			next_crypto: None,
			permit_idle_reset: true,
			idle_timeout: match config.max_idle_timeout() {
				None | Some(VarInt(0)) => None,
				Some(dur) => Some(Duration::from_millis(dur.0)),
			},
			ping_interval: config.limits.ping_interval,
			keep_alive_jitter: keep_alive::Jitter::new(&init_cid, side),
			liveness: keep_alive::Liveness::new(now),
			timers: TimerTable::default(),
			authentication_failures: 0,
			early_1rtt: Vec::new(),
			undecryptable: Vec::new(),

			next_report: 0,
			observed: None,
			ack_frequency: AckFrequencyState::new(
				get_max_ack_delay(&TransportParameters::default()),
				config.local_max_ack_delay(),
			),

			early_crypto_sent: None,

			send_rate: None,
			acked: Vec::new(),
			receive_timestamps: None,
			arrival: None,
			bandwidth_probe: BandwidthProbe::new(&config, now),

			streams: StreamsState::new(
				side,
				config.max_streams(),
				config.max_streams(),
				config.send_window(),
				config.receive_window(),
				config.stream_receive_window(),
			),
			datagrams: DatagramState::default(),
			config,
			rng,
			stats: Counters::default(),
			version,
		};
		this.streams.set_initial_bidi_window(this.config.initial_bidi_window());
		R::set_local_ip(&mut this, R::ZERO, local_ip);
		// The caps take the live path, so the initial window counts as credit already granted.
		let rates = Limits {
			receive_rate: this.config.limits.receive_rate,
			send_rate: this.config.limits.send_rate,
			..Limits::default()
		};
		this.set_limits(rates).expect("rate caps are always valid");
		if path_validated {
			this.on_path_validated(R::ZERO);
		}
		if side.is_client() {
			// Kick off the connection
			this.write_crypto();
		}
		this
	}

	#[must_use]
	pub fn poll_timeout(&self) -> Option<Instant> {
		let credit = match self.state.is_closed() {
			true => None,
			false => self
				.streams
				.receive_rate_deadline()
				.into_iter()
				.chain(self.streams.grant_deadline())
				.min(),
		};
		let paths = self
			.paths
			.fold(None, |next: Option<Instant>, p| match (next, p.next_timeout()) {
				(Some(next), Some(at)) => Some(next.min(at)),
				(next, at) => next.or(at),
			});
		let probe = self.bandwidth_probe.poll_timeout().filter(|_| !self.state.is_closed());
		[self.timers.next_timeout(), paths, credit, probe]
			.into_iter()
			.flatten()
			.min()
	}

	pub fn poll_handshake_data(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.streams.waits.poll_handshake_data(waiter)
	}

	pub fn poll_connected(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.streams.waits.poll_connected(waiter)
	}

	#[cfg(test)]
	pub(crate) fn poll_handshake_confirmed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.streams.waits.poll_confirmed(waiter)
	}

	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		self.streams.waits.poll_closed(waiter)
	}

	pub fn error(&self) -> Option<&Error> {
		self.streams.waits.lost()
	}

	#[must_use]
	pub fn poll_endpoint_events(&mut self) -> Option<EndpointEvent> {
		let event = self.endpoint_events.pop_front()?;
		debug_assert!(
			!matches!(event, EndpointEventInner::Drained) || self.endpoint_events.is_empty(),
			"the endpoint heard {:?} after the connection drained",
			self.endpoint_events,
		);
		Some(EndpointEvent(event))
	}

	#[must_use]
	pub fn streams(&mut self) -> Streams<'_> {
		Streams {
			state: &mut self.streams,
			pending: &mut self.spaces.data.pending,
			closed: self.state.is_closed(),
		}
	}

	#[must_use]
	pub fn send_groups(&mut self) -> send::Groups<'_> {
		send::Groups {
			state: &mut self.streams,
		}
	}

	#[cfg(feature = "_quiesce")]
	pub fn poll_quiesce(&mut self, waiter: &kio::Waiter, code: VarInt, keep: &[StreamId]) -> Poll<Result<(), Error>> {
		self.quiesce_poll(waiter, code, keep)
	}

	/// The body of `poll_quiesce`, compiled without the feature so the stream state it drives
	/// needs no gates of its own.
	#[cfg_attr(
		not(feature = "_quiesce"),
		expect(dead_code, reason = "only the _quiesce feature calls it")
	)]
	fn quiesce_poll(&mut self, waiter: &kio::Waiter, code: VarInt, keep: &[StreamId]) -> Poll<Result<(), Error>> {
		if let Some(err) = self.streams.waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		self.streams.begin_quiesce(code);
		// The peer's stalled streams can fill `keep`, so look it up in constant time.
		let keep: rustc_hash::FxHashSet<StreamId> = keep.iter().copied().collect();
		let sending = self.streams.sending(&keep);
		// The writers stop, and what they wrote reaches the peer before any stream ends, so it
		// reads that, such as a refusal, ahead of the resets and stops, whatever the packets do.
		let mut unacked = false;
		for &id in &sending {
			unacked |= self.streams.stop_for_writer(id, code);
		}
		if unacked {
			self.streams.waits.register_ended(waiter);
			return Poll::Pending;
		}
		self.reset_quiesced(sending.iter().map(|&id| (id, code)).collect());
		let pending = &mut self.spaces.data.pending;
		if !self.streams.quiesce(pending, code, &keep) && sending.is_empty() {
			return Poll::Ready(Ok(()));
		}
		// A stream the peer opens, or either half of one ending, may change the answer.
		self.streams.waits.register_ended(waiter);
		self.streams.waits.register_accept(Dir::Uni, waiter);
		self.streams.waits.register_accept(Dir::Bi, waiter);
		Poll::Pending
	}

	#[cfg(feature = "_quiesce")]
	pub fn abandon_quiesce(&mut self, code: VarInt, keep: &[StreamId]) {
		self.quiesce_abandon(code, keep)
	}

	#[cfg(feature = "_quiesce")]
	pub fn discard_unread(&mut self) {
		if self.state.is_closed() {
			self.datagrams = DatagramState::default();
			self.streams.discard_unread(&mut self.spaces.data.pending);
		}
	}

	/// The body of `abandon_quiesce`; see [`Self::quiesce_poll`].
	#[cfg_attr(
		not(feature = "_quiesce"),
		expect(dead_code, reason = "only the _quiesce feature calls it")
	)]
	fn quiesce_abandon(&mut self, code: VarInt, keep: &[StreamId]) {
		self.streams.begin_quiesce(code);
		let quiesced = self.streams.quiesced();
		self.reset_quiesced(quiesced);
		let keep: rustc_hash::FxHashSet<StreamId> = keep.iter().copied().collect();
		self.streams.quiesce(&mut self.spaces.data.pending, code, &keep);
	}

	/// Reset each of `streams` still open with its code, keeping what was written, which a peer
	/// with RESET_STREAM_AT still hands its reader unless it stopped the stream, and send those
	/// resets together with the ones writers of quiesced streams asked for meanwhile.
	fn reset_quiesced(&mut self, streams: Vec<(StreamId, VarInt)>) {
		for (id, code) in streams {
			if !self.streams.resettable(id) {
				continue;
			}
			let mut send = self.send_stream(id);
			let written = send.offset();
			send.reset_at(written, code).expect("a stream still sending resets");
		}
		self.streams.release_quiesced_resets(&mut self.spaces.data.pending);
	}

	#[must_use]
	pub fn recv_stream(&mut self, id: StreamId) -> recv::Stream<'_> {
		assert!(id.dir() == Dir::Bi || id.initiator() != self.side.side());
		recv::Stream {
			id,
			state: &mut self.streams,
			pending: &mut self.spaces.data.pending,
		}
	}

	#[must_use]
	pub fn send_stream(&mut self, id: StreamId) -> send::Stream<'_> {
		assert!(id.dir() == Dir::Bi || id.initiator() == self.side.side());
		send::Stream {
			id,
			state: &mut self.streams,
			pending: &mut self.spaces.data.pending,
			closed: self.state.is_closed(),
		}
	}

	pub fn poll_transmit(
		&mut self,
		waiter: &kio::Waiter,
		now: Instant,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
	) -> Poll<Transmit> {
		match self.transmit(now, max_datagrams, buf) {
			Some((transmit, _)) => Poll::Ready(transmit),
			None => {
				self.streams.waits.register_transmit(waiter);
				Poll::Pending
			}
		}
	}

	/// The packets to transmit now, if any, as [`Self::poll_transmit`] without the wait, with the
	/// local end of the path they leave from, which the driver maps to a socket and an interface
	#[must_use]
	pub(crate) fn transmit(
		&mut self,
		now: Instant,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
	) -> Option<(Transmit, Option<crate::path::Local>)> {
		assert!(max_datagrams != 0);
		// A write that blocked on the peer's credit, or the congestion controller, woke this call:
		// date its wait from here.
		let send_window_full = self.streams.prepare_transmit(now, self.state.is_closed());
		self.observe_waits(now);
		self.forget_retired_new_cids();
		if let Some(conn) = R::many(self) {
			conn.drop_stale_frames();
		}
		let data = R::data_path(self);
		// The other paths go first while one may owe frames of its own.
		if self.paths.len() == 1 || !R::others_may_owe(self) {
			debug_assert!(
				self.owing_path(data, None).is_none(),
				"a path owes frames nothing flagged"
			);
			// If the last usable path was abandoned, data may be waiting for a CID.
			if data != R::ZERO && !self.sends_on(data) {
				return None;
			}
			let transmit = self.transmit_data(now, data, max_datagrams, buf, send_window_full)?;
			return Some((transmit, R::local_handle(self, data)));
		}
		self.transmit_paths(now, data, max_datagrams, buf, send_window_full)
	}

	/// Path 0 starts with a handshake CID. Other paths wait for both confirmation and a
	/// destination CID. Abandoned paths acknowledge late packets over the data path.
	fn sends_on(&self, path: R::Path) -> bool {
		self.paths.get(path).is_some_and(Path::is_open)
			&& (path == R::ZERO
				|| (self.spaces[SpaceId::Handshake].crypto.is_none()
					&& self.cids.get(path).is_some_and(|cids| cids.remote.is_some())))
	}

	/// [`Self::transmit`] on a connection holding several paths, out of line, so a connection on
	/// one path pays nothing for it
	///
	/// The paths that carry no data send only their own frames, such as a challenge or a probe, so
	/// they go first and the data path cannot starve them. Each keeps its own pacing deadline,
	/// which [`Self::poll_timeout`] takes the earliest of.
	#[cold]
	#[inline(never)]
	fn transmit_paths(
		&mut self,
		now: Instant,
		data: R::Path,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
		send_window_full: bool,
	) -> Option<(Transmit, Option<crate::path::Local>)> {
		// Each path's pacer keeps its own deadline, so the order they send in moves none
		let mut next = self.owing_path(data, None);
		if next.is_none()
			&& let Some(conn) = R::many(self)
		{
			conn.route.others_owe = false;
		}
		while let Some(path) = next {
			if let Some(transmit) = self.transmit_on::<false>(now, path, max_datagrams, buf, send_window_full) {
				return Some((transmit, R::local_handle(self, path)));
			}
			next = self.owing_path(data, Some(path));
		}
		let transmit = match self.sends_on(data) {
			true => self.transmit_data(now, data, max_datagrams, buf, send_window_full),
			false => None,
		};
		Some((transmit?, R::local_handle(self, data)))
	}

	/// [`Self::transmit_on`] for `data`, the path that carries data
	///
	/// A packet refused at the AEAD's confidentiality limit closes the connection unsent. Its
	/// CONNECTION_CLOSE goes out in the same call, as the caller waits for a wake once told there
	/// is nothing to send.
	fn transmit_data(
		&mut self,
		now: Instant,
		data: R::Path,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
		send_window_full: bool,
	) -> Option<Transmit> {
		let transmit = self.transmit_on::<true>(now, data, max_datagrams, buf, send_window_full);
		if transmit.is_none() && self.state.owes_close() {
			return self.transmit_on::<true>(now, data, max_datagrams, buf, send_window_full);
		}
		transmit
	}

	/// The lowest path above `above`, or of all without it, besides `data`, that may send and owes
	/// frames of its own
	fn owing_path(&self, data: R::Path, above: Option<R::Path>) -> Option<R::Path> {
		self.paths.find(above, |path, p| {
			path != data && p.owes_own_frames() && self.sends_on(path)
		})
	}

	/// Note that `path` may owe frames of its own now, unless it carries data, which sends them
	/// anyway (`ManyState::others_owe`)
	#[inline]
	fn may_owe(&mut self, path: R::Path) {
		if let Some(conn) = R::many(self)
			&& R::id(path) != conn.route.data_path
		{
			conn.route.others_owe = true;
		}
	}

	/// The packets to transmit now on `path`, which carries the connection's data,
	/// retransmissions, and closes only when `data` is set: otherwise just its own
	/// acknowledgements, probes, challenges, and responses
	fn transmit_on<const DATA: bool>(
		&mut self,
		now: Instant,
		path: R::Path,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
		send_window_full: bool,
	) -> Option<Transmit> {
		debug_assert!(self.sends_on(path), "{path} may not send");
		let max_datagrams = match self.config.segmentation_offload {
			false => 1,
			true => max_datagrams,
		};
		let data = &self.paths[path].data;
		let mtu = data.current_mtu();
		// `C.send_quantum` bounds one aggregate scheduled and transmitted together as a unit,
		// which for a GSO batch is its datagram count. Controllers that don't compute one leave
		// the batch bounded only by what the caller offered.
		// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-06.html#section-5.6.3>
		let max_datagrams = match data.congestion.burst() {
			Some(send_quantum) => {
				let datagrams = send_quantum / u64::from(mtu);
				max_datagrams.min(usize::try_from(datagrams).unwrap_or(usize::MAX).max(1))
			}
			None => max_datagrams,
		};
		// Rechecked per call since MTU discovery can grow the segments. A lone datagram above the
		// limit is left to the socket: only an IPv6 path configured past it can carry one.
		let max_datagrams = max_datagrams.min((MAX_TRANSMIT_SIZE / usize::from(mtu)).max(1));

		let mut num_datagrams = 0;
		// Position in `buf` of the first byte of the current UDP datagram. When coalescing QUIC
		// packets, this can be earlier than the start of the current QUIC packet.
		let mut datagram_start = 0;
		let mut segment_size = usize::from(mtu);
		// No datagram may outgrow what the anti-amplification limit has left (RFC 9000 §8.1). A
		// smaller one still goes out, so a path MTU past the whole budget cannot stall the
		// handshake.
		if let Some(budget) = data.anti_amplification_budget() {
			segment_size = segment_size.min(usize::try_from(budget).unwrap_or(usize::MAX));
		}
		// The peer's maximum UDP payload size can reduce the path MTU below our configured minimum.
		let min_mtu = Ord::min(self.config.min_mtu, mtu);

		// A closing endpoint sends only CONNECTION_CLOSE (RFC 9000 §10.2.1), so a challenge the
		// previous path still owes stays unsent. Each is asked for here, inline, before its sender
		// is called, which a route compiling several copies of this function keeps out of line.
		let p = &self.paths[path];
		let challenge_due = p
			.prev
			.as_deref()
			.is_some_and(|(_, prev, _)| prev.challenge.is_some_and(|challenge| challenge.pending()));
		let keep_alive_probe_due = p.keep_alive_probe;
		if challenge_due
			&& !self.state.is_closed()
			&& let Some(challenge) = self.send_path_challenge(now, path, buf)
		{
			return Some(challenge);
		}
		if keep_alive_probe_due
			&& !self.state.is_closed()
			&& let Some(probe) = self.send_keep_alive_probe(now, path, buf)
		{
			return Some(probe);
		}
		let dst_cid = self.cids[path].remote.as_ref()?.active();

		// If we need to send a probe, make sure we have something to send.
		let has_handshake = self.paths[path].spaces.has(SpaceId::Initial);
		for space in SpaceId::iter().filter(|&space| has_handshake || space == SpaceId::Data) {
			// Only a probe timeout leaves one to send, which every other call skips
			if self.paths[path].spaces[space].loss_probes == 0 {
				continue;
			}
			if space != SpaceId::Data {
				// The path holds the handshake's spaces only while the connection does
				if let Some(packets) = self.spaces.get_mut(space) {
					let pending = &mut packets.pending;
					self.paths[path].spaces[space].maybe_queue_probe(pending, false, false, DATA, &mut self.streams);
				}
				continue;
			}

			let room = self.room_1rtt(path, dst_cid.len(), Ord::min(segment_size, usize::from(min_mtu)));
			let has_ack_eliciting_data = self.can_send_1rtt::<DATA>(&self.paths[path], room);
			let request_immediate_ack = self.peer_supports_ack_frequency();

			let pending = &mut self.spaces.data.pending;
			self.paths[path].spaces[space].maybe_queue_probe(
				pending,
				request_immediate_ack,
				has_ack_eliciting_data,
				DATA,
				&mut self.streams,
			);
			// A probe takes its frames from old packets, some maybe for paths gone since, the last
			// path left too, whose packets went out while others were held
			if DATA && let Some(conn) = R::many(self) {
				conn.drop_stale_probe_frames(R::id(path), room);
			}
		}

		// Check whether we need to send a close message
		let close = match *self.state.phase() {
			Phase::Drained => {
				self.paths[path].app_limited = true;
				return None;
			}
			Phase::Draining { send_close } | Phase::Closed { send_close, .. } => {
				// `send_close` is only reset once the associated packet had been
				// encoded successfully. The close goes on the data path alone.
				if !send_close || !DATA {
					self.paths[path].app_limited = true;
					return None;
				}
				true
			}
			_ => false,
		};

		// A client is `Connected` before the server has its Finished: it may still be queued
		// behind the pacer, or lost. A close that replaces it leaves the server unable to complete
		// its handshake, so it only reads an Initial or Handshake close, which carries no
		// application code (RFC 9000 §10.2.3). So the Handshake packet carries the unacknowledged
		// Finished instead, and the server reads the 1-RTT close behind it.
		// Only path 0 has the Handshake space, and only it sends before the handshake is confirmed.
		let finish_first = close
			&& self.side.is_client()
			&& self.highest_space == SpaceId::Data
			&& self.spaces[SpaceId::Handshake].crypto.is_some()
			&& self.paths[path]
				.spaces
				.get(SpaceId::Handshake)
				.is_some_and(|numbers| self.spaces[SpaceId::Handshake].unacked_crypto(numbers).next().is_some());

		// Reserving capacity can provide more capacity than we asked for. However, we are not
		// allowed to write more than `segment_size`. Therefore the maximum capacity is tracked
		// separately.
		let mut buf_capacity = 0;

		let mut coalesce = true;
		let mut builder_storage: Option<PacketBuilder<R::Path>> = None;
		let mut sent_frames = None;
		let mut pad_datagram = false;
		// Whether the datagram carries the current path's PATH_CHALLENGE
		let mut challenge_datagram = false;
		// Whether the datagram's room was cleared to go in flight: the window held it, or it
		// carries a loss probe or a close. A datagram opened by a bare ACK was not.
		let mut datagram_cleared = false;
		let mut pad_datagram_to_mtu = false;
		// Set when either the congestion window or the pacer held a send back; drives
		// `app_limited`, since neither case means the application ran dry.
		let mut send_blocked = false;
		// Set only when the congestion window itself was full. This is the spec's
		// `C.is_cwnd_limited`, which a pacing delay must not stand in for.
		let mut cwnd_blocked = false;
		// Set once the bandwidth probe sent a duplicate or held one back, which it only does once
		// the application ran dry
		let mut probe_filled = false;
		// Set when the send rate cap held a send back: a local policy, not the path, so the
		// controller hears it as application-limited.
		let mut rate_blocked = false;
		// When the pacer releases data ready to send it held back; a held bandwidth probe
		// resends data already in flight, so it is not one.
		let mut pacing_until = None;

		// Whatever still holds a send back sets the pacing timer again, so one that has since
		// cleared, as when the data it held was reset, wakes nobody
		R::set_pacing(self, path, None);

		// What the many-path route sends on the data path alone: its own frames, and the abandoned
		// paths' acknowledgements. Asked once a packet rather than at every check, as only building
		// a packet sends them.
		let mut route_due = match DATA {
			true => self.route_frames_due(),
			false => SendableFrames::empty(),
		};

		// A delayed ACK can wake the sender with just the data space left. Skip
		// packet sizing and send checks for the spaces this path no longer holds.
		let mut space_idx = if has_handshake { 0 } else { SpaceId::Data as usize };
		let spaces = [SpaceId::Initial, SpaceId::Handshake, SpaceId::Data];
		// This loop will potentially spend multiple iterations in the same `SpaceId`,
		// so we cannot trivially rewrite it to take advantage of `SpaceId::iter()`.
		while space_idx < spaces.len() {
			let space_id = spaces[space_idx];
			// Number of bytes available for frames if this is a 1-RTT packet. We're guaranteed to
			// be able to send an individual frame at least this large in the next 1-RTT
			// packet. This could be generalized to support every space, but it's only needed to
			// handle large fixed-size frames, which only exist in 1-RTT (application datagrams). We
			// don't account for coalesced packets potentially occupying space because frames can
			// always spill into the next datagram.
			let frame_space_1rtt = self.room_1rtt(path, dst_cid.len(), segment_size);

			// Is there data or a close message to send in this space?
			let mut can_send = self.space_can_send::<DATA>(path, space_id, frame_space_1rtt);
			if space_id == SpaceId::Data {
				can_send.acks |= route_due.acks;
				can_send.other |= route_due.other;
				// An endpoint only acknowledging needs evidence that its replies get through (RFC 9000
				// §13.2.4), and a PING riding an ACK saves the datagram the keep-alive timer would send
				if DATA && can_send.acks && !can_send.other && !close && self.wants_proof(now) {
					self.paths[path].spaces[space_id].ping_pending = true;
					can_send.other = true;
				}
			}
			// The packet still being built isn't in flight yet; assume it gets padded to fill
			// the segment
			let untracked_bytes = if let Some(builder) = &builder_storage {
				buf_capacity - builder.partial_encode.start
			} else {
				0
			} as u64;
			// With nothing else to send, resend in-flight data while the controller probes
			let bandwidth_probe =
				space_id == SpaceId::Data
					&& DATA && can_send.is_empty()
					&& !close && match self.bandwidth_probe_ready(now, path, untracked_bytes, segment_size as u64) {
					bandwidth_probe::Ready::Idle => false,
					bandwidth_probe::Ready::Blocked(until) => {
						if let Some(until) = until {
							R::set_pacing(self, path, Some(until));
						}
						send_blocked = true;
						probe_filled = true;
						false
					}
					bandwidth_probe::Ready::Send => {
						probe_filled = true;
						true
					}
				};
			if (can_send.is_empty() && !bandwidth_probe && (!close || self.spaces[space_id].crypto.is_none()))
				|| (finish_first && space_id == SpaceId::Initial)
			{
				space_idx += 1;
				continue;
			}

			// What the space has besides ACKs is all ack-eliciting, as is a bandwidth probe
			let mut ack_eliciting = can_send.other || bandwidth_probe;
			// ACKs due now go out alone when a limit holds back the data they would ride with:
			// an ACK-only packet is not congestion controlled (RFC 9002 §7), and holding it stalls
			// the peer's own sending. Not while an unvalidated path's challenge waits, though:
			// they would spend the anti-amplification budget it waits on, which a peer sending
			// only small packets refills slowly, so its ACKs wait for the window or the send rate
			// cap with it.
			let p = &self.paths[path];
			let acks_alone = space_id == SpaceId::Data
				&& can_send.acks
				&& (p.data.validated || !p.data.challenge.is_some_and(|challenge| challenge.pending()));
			// Set once a limit held this space's data back and its ACKs went out alone, after
			// which nothing ack-eliciting may follow in this call
			let mut held = false;

			pad_datagram_to_mtu |= space_id == SpaceId::Data && self.config.pad_to_mtu;

			// Can we append more data into the current buffer?
			// It is not safe to assume that `buf.len()` is the end of the data,
			// since the last packet might not have been finished.
			let buf_end = if let Some(builder) = &builder_storage {
				buf.len().max(builder.min_size) + builder.tag_len
			} else {
				buf.len()
			};

			let tag_len = self.spaces[space_id].crypto.as_ref().unwrap().packet.local.tag_len();
			// The least room this packet needs past the buffer's end, excluding its tag
			let mut packet_space = min_packet_space(space_id);
			if !coalesce || buf_capacity - buf_end < MIN_PACKET_SPACE + tag_len {
				// We need to send 1 more datagram and extend the buffer for that.

				// Is 1 more datagram allowed?
				if num_datagrams >= max_datagrams {
					// No more datagrams allowed
					break;
				}

				// Anti-amplification counts `total_sent`, which this method updates only at its
				// end, so the datagrams it already built count too: each is one segment. A
				// client's Initial, and a server's ack-eliciting one, is padded to `min_mtu`
				// (RFC 9000 §14.1); when the budget cannot carry that, a later space may still
				// fit.
				let padded = space_id == SpaceId::Initial && (self.side.is_client() || ack_eliciting);
				let built = (segment_size * num_datagrams) as u64;
				let mut datagram = segment_size.max(packet_space + tag_len);
				if padded
					&& self.paths[path]
						.data
						.anti_amplification_blocked(built + datagram.max(usize::from(min_mtu)) as u64)
				{
					trace!(budget = ?self.paths[path].data.anti_amplification_budget(), "Initial blocked by anti-amplification");
					self.defer_initial_probe();
					space_idx += 1;
					continue;
				}
				if self.paths[path]
					.data
					.anti_amplification_blocked(built + datagram as u64)
				{
					// A budget too small for the worst-case packet may still fit a Handshake probe
					// at this connection's actual sizes. Only a batch's first datagram, whose
					// segment the budget caps, may be one: a later one takes the batch's segment
					// size, which can exceed what is left.
					let owes_probe = num_datagrams == 0
						&& space_id == SpaceId::Handshake
						&& self.paths[path].spaces[SpaceId::Handshake].loss_probes > 0;
					let probe_space = owes_probe.then(|| self.handshake_probe_space());
					match probe_space {
						Some(space)
							if !self.paths[path]
								.data
								.anti_amplification_blocked(built + (space + tag_len) as u64) =>
						{
							packet_space = space;
							datagram = segment_size.max(space + tag_len);
						}
						_ => {
							trace!(budget = ?self.paths[path].data.anti_amplification_budget(), "blocked by anti-amplification");
							break;
						}
					}
				}

				// A split hello or certificate needs every datagram. The controller's
				// startup burst can lose the same tail on every PTO. Spread these datagrams
				// over the initial window (RFC 9002 §§7.2, 7.7), including probes, while
				// still coalescing packets. Keep later spaces behind the held CRYPTO
				// so they cannot fill the queue ahead of the keys needed to read them.
				if space_id != SpaceId::Data && !close && !self.spaces[space_id].pending.crypto.is_empty() {
					// The builder has not recorded the previous datagram of a GSO batch yet.
					if num_datagrams != 0 {
						break;
					}
					let last = p.spaces[SpaceId::Initial]
						.time_of_last_ack_eliciting_packet
						.max(p.spaces[SpaceId::Handshake].time_of_last_ack_eliciting_packet);
					if let Some(last) = last {
						let until = last.saturating_add(p.data.rtt.get() / 10);
						if now < until {
							R::set_pacing(self, path, Some(until));
							send_blocked = true;
							pacing_until = Some(until);
							break;
						}
					}
				}

				// Congestion control and pacing checks
				// Tail loss probes must not be blocked by congestion, or a deadlock could arise.
				// Close packets contain only ACKs and CONNECTION_CLOSE, neither of which is
				// congestion controlled, and must not be blocked either: `ack_eliciting` reflects
				// pending frames that will never be sent once closing, and a closed connection no
				// longer processes ACKs, so the window could never drain
				// (see https://github.com/quinn-rs/quinn/issues/2785)
				// A padded Initial counts in flight even when it carries only an ACK (RFC 9002
				// §2), so the window holds it too, though the pacer lets an ACK out at once.
				// The packet carrying a path's pending PATH_CHALLENGE skips the pacer, as a probe
				// does: one the pacer holds can miss the path's validation timeout. Writing the
				// challenge clears `pending`, so only that one datagram skips it.
				let challenge = space_id == SpaceId::Data
					&& self.paths[path]
						.data
						.challenge
						.is_some_and(|challenge| challenge.pending());
				if (ack_eliciting || padded) && self.paths[path].spaces[space_id].loss_probes == 0 && !close {
					debug_assert!(untracked_bytes <= segment_size as u64);

					// A bandwidth probe held back leaves the sender limited by the probe, as
					// `Ready::Blocked` does, not by the window or the pacer: only data it has to
					// send counts for those.
					let bytes_to_send = segment_size as u64 + untracked_bytes;
					// A sparse frame can be ACKed before a full segment earns credit. Let a
					// target-paced duplicate use positive credit, charging its actual size
					// on transmit. The pacer repays the overshoot before the next packet.
					let pace_bytes =
						if bandwidth_probe && !bandwidth_probe::paces_probe(&*self.paths[path].data.congestion) {
							untracked_bytes + 1
						} else {
							bytes_to_send
						};
					if self.paths[path].data.in_flight.bytes + bytes_to_send > self.paths[path].data.congestion.window()
					{
						send_blocked = true;
						cwnd_blocked |= !bandwidth_probe;
						trace!("blocked by congestion control");
						if !acks_alone {
							// We continue instead of breaking here in order to avoid
							// blocking loss probes queued for higher spaces.
							space_idx += 1;
							continue;
						}
						held = true;
					}
					// Check whether the next datagram is blocked by pacing
					else if ack_eliciting
						&& !challenge && let Some(delay) = self.paths[path].data.congestion.pace(now, pace_bytes)
					{
						R::set_pacing(self, path, Some(delay));
						send_blocked = true;
						if !bandwidth_probe {
							pacing_until = Some(delay);
						}
						// Loss probes should be subject to pacing, even though
						// they are not congestion controlled.
						trace!("blocked by pacing");
						if !acks_alone {
							break;
						}
						held = true;
					}
				}

				// Loss probes are held to the send rate cap too: it refills with time, unlike the
				// congestion window, so a probe only waits, and a peer faking loss cannot draw
				// probes past the cap.
				if ack_eliciting
					&& !held && !close
					&& let Some(delay) = self
						.send_rate
						.as_mut()
						.and_then(|cap| cap.delay(now, segment_size as u64 + untracked_bytes))
				{
					R::set_pacing(self, path, Some(delay));
					rate_blocked = true;
					trace!("blocked by the send rate cap");
					if !acks_alone {
						break;
					}
					held = true;
				}
				if held {
					trace!("sending ACKs alone");
					ack_eliciting = false;
				}
				// A datagram of ACKs alone too small for the newest range of one would go out with
				// no frame
				if space_id == SpaceId::Data
					&& !ack_eliciting
					&& !close && segment_size < MIN_ACKS_ALONE_SPACE
					&& !self.acks_fit_alone::<DATA>(now, path, self.room_1rtt(path, dst_cid.len(), segment_size))
				{
					break;
				}

				// Finish current packet
				if let Some(mut builder) = builder_storage.take() {
					if pad_datagram {
						self.pad_datagram(&mut builder, min_mtu, buf_capacity - datagram_start, challenge_datagram);
					}

					if num_datagrams > 1 || pad_datagram_to_mtu {
						// If too many padding bytes would be required to continue the GSO batch
						// after this packet, end the GSO batch here. Ensures that fixed-size frames
						// with heterogeneous sizes (e.g. application datagrams) won't inadvertently
						// waste large amounts of bandwidth. The exact threshold is a bit arbitrary
						// and might benefit from further tuning, though there's no universally
						// optimal value.
						//
						// Additionally, if this datagram is a loss probe and `segment_size` is
						// larger than `min_mtu`, then padding it to `segment_size` to continue
						// the GSO batch would risk failure to recover from a reduction in path
						// MTU. Loss probes are the only packets for which we might grow
						// `buf_capacity` by less than `segment_size`.
						const MAX_PADDING: usize = 16;
						let packet_len_unpadded =
							cmp::max(builder.min_size, buf.len()) - datagram_start + builder.tag_len;
						if (packet_len_unpadded + MAX_PADDING < segment_size && !pad_datagram_to_mtu)
							|| datagram_start + segment_size > buf_capacity
						{
							trace!(
								"GSO truncated by demand for {} padding bytes or loss probe",
								segment_size - packet_len_unpadded
							);
							builder_storage = Some(builder);
							break;
						}

						// Pad the current datagram to GSO segment size so it can be included in the
						// GSO batch.
						builder.pad_to(segment_size as u16);
					}

					builder.finish_and_track(now, self, sent_frames.take(), buf);

					if num_datagrams == 1 {
						// Set the segment size for this GSO batch to the size of the first UDP
						// datagram in the batch. Larger data that cannot be fragmented
						// (e.g. application datagrams) will be included in a future batch. When
						// sending large enough volumes of data for GSO to be useful, we expect
						// packet sizes to usually be consistent, e.g. populated by max-size STREAM
						// frames or uniformly sized datagrams.
						segment_size = buf.len();
						// Clip the unused capacity out of the buffer so future packets don't
						// overrun
						buf_capacity = buf.len();

						// Every later segment is capped at the first one's size. If that is
						// too small to be worth sending, end the batch so the rest goes out
						// at full size.
						if segment_size < MIN_PACKET_SPACE {
							break;
						}

						// Check whether the data we planned to send will fit in the reduced segment
						// size. If not, bail out and leave it for the next GSO batch so we don't
						// end up trying to send an empty packet. We can't easily compute the right
						// segment size before the original call to `space_can_send`, because at
						// that time we haven't determined whether we're going to coalesce with the
						// first datagram or potentially pad it to `min_mtu`.
						// A probe's duplicates split to fit any segment.
						if space_id == SpaceId::Data && !bandwidth_probe {
							// The number the next segment takes, which the iteration peeked too: read
							// again rather than keep that one live across the iteration, where it
							// costs the send loop a spill on every packet
							let frame_space_1rtt = self.room_1rtt(path, dst_cid.len(), segment_size);
							let can_send = self.space_can_send::<DATA>(path, space_id, frame_space_1rtt);
							// What was planned must still fit, or it waits for the next batch at full
							// size rather than leave the segment to ACKs and a PING; ACKs alone, as a
							// limit holding the data back leaves them, must fit their newest range,
							// or they too wait for a batch of their own
							let fits = (!held && (can_send.other || route_due.other))
								|| (!ack_eliciting
									&& (can_send.acks || route_due.acks)
									&& self.acks_fit_alone::<DATA>(now, path, frame_space_1rtt));
							if !fits {
								break;
							}
						}
					}
				}

				// ACKs going alone are no probe, so they leave the probe to a later datagram
				let probe = !held && self.paths[path].spaces[space_id].loss_probes > 0;
				datagram_cleared = ack_eliciting || padded || close || probe;

				// Allocate space for another datagram
				let next_datagram_size_limit = match probe {
					false => segment_size,
					true => {
						self.paths[path].spaces[space_id].loss_probes -= 1;
						// Clamp the datagram to at most the minimum MTU to ensure that loss probes
						// can get through and enable recovery even if the path MTU has shrank
						// unexpectedly.
						cmp::min(segment_size, usize::from(min_mtu))
					}
				};
				buf_capacity += next_datagram_size_limit;
				if buf.capacity() < buf_capacity {
					// We reserve the maximum space for sending `max_datagrams` upfront
					// to avoid any reallocations if more datagrams have to be appended later on.
					// Benchmarks have shown shown a 5-10% throughput improvement
					// compared to continuously resizing the datagram buffer.
					// While this will lead to over-allocation for small transmits
					// (e.g. purely containing ACKs), modern memory allocators
					// (e.g. mimalloc and jemalloc) will pool certain allocation sizes
					// and therefore this is still rather efficient.
					buf.reserve(max_datagrams * segment_size);
				}
				num_datagrams += 1;
				coalesce = true;
				pad_datagram = false;
				challenge_datagram = false;
				datagram_start = buf.len();

				debug_assert_eq!(
					datagram_start % segment_size,
					0,
					"datagrams in a GSO batch must be aligned to the segment size"
				);
			} else {
				// We can append/coalesce the next packet into the current
				// datagram, if the window holds it: one behind a bare ACK was never checked.
				if ack_eliciting
					&& !close && !datagram_cleared
					&& self.paths[path].spaces[space_id].loss_probes == 0
					&& self.paths[path].data.in_flight.bytes + untracked_bytes
						> self.paths[path].data.congestion.window()
				{
					send_blocked = true;
					cwnd_blocked |= !bandwidth_probe;
					trace!("blocked by congestion control");
					if !acks_alone {
						space_idx += 1;
						continue;
					}
					trace!("sending ACKs alone");
					held = true;
					ack_eliciting = false;
				}
				// As above, for a packet coalesced into what room the datagram has left: at least
				// `MIN_PACKET_SPACE` and a tag, which only a key with a tag under 12 bytes leaves too
				// small (every QUIC version 1 AEAD's is 16)
				let room = buf_capacity - buf_end;
				if space_id == SpaceId::Data
					&& !ack_eliciting
					&& !close && room < MIN_ACKS_ALONE_SPACE
					&& !self.acks_fit_alone::<DATA>(now, path, self.room_1rtt(path, dst_cid.len(), room))
				{
					break;
				}
				// Finish current packet without adding extra padding
				if let Some(builder) = builder_storage.take() {
					builder.finish_and_track(now, self, sent_frames.take(), buf);
				}
			}

			debug_assert!(buf_capacity - buf.len() >= packet_space);

			//
			// From here on, we've determined that a packet will definitely be sent.
			//

			if self.spaces[SpaceId::Initial].crypto.is_some() && space_id == SpaceId::Handshake && self.side.is_client()
			{
				// A client stops both sending and processing Initial packets when it
				// sends its first Handshake packet.
				self.discard_space(now, SpaceId::Initial);
			}
			if let Some(prev) = &mut self.prev_crypto {
				prev.update_unacked = false;
			}

			debug_assert!(
				builder_storage.is_none() && sent_frames.is_none(),
				"Previous packet must have been finished"
			);

			let builder = builder_storage.insert(PacketBuilder::new(
				now,
				path,
				space_id,
				dst_cid,
				buf,
				buf_capacity,
				datagram_start,
				ack_eliciting,
				self,
			)?);
			coalesce = coalesce && !builder.short_header;

			// https://tools.ietf.org/html/draft-ietf-quic-transport-34#section-14.1
			pad_datagram |= space_id == SpaceId::Initial && (self.side.is_client() || ack_eliciting);

			if close {
				trace!("sending CONNECTION_CLOSE");
				// Encode ACKs before the ConnectionClose message, to give the receiver
				// a better approximate on what data has been processed. This is
				// especially important with ack delay, since the peer might not
				// have gotten any other ACK for the data earlier on.
				let p = &mut self.paths[path];
				if !p.spaces[space_id].pending_acks.ranges().is_empty() {
					// Reserve room for CONNECTION_CLOSE even when an Initial token leaves
					// little space after the header.
					Self::try_populate_acks(
						now,
						Self::ack_path(path, space_id),
						p.receiving_ecn,
						None,
						&mut SentFrames::default(),
						&mut p.spaces[space_id],
						buf,
						&mut self.stats.frame_tx,
						builder.max_size - frame::ConnectionClose::SIZE_BOUND,
						0,
						false,
					);
				}

				// All or nothing: part of the flight would not complete the handshake. A flight
				// too big for one packet (a large client certificate chain) keeps the plain close.
				// It must also leave room to coalesce the 1-RTT close, or a one-datagram budget
				// resends this packet on every poll and never reaches the close. Both spaces share
				// the negotiated suite, so the 1-RTT tag is as long as this one.
				// Nothing is dequeued, so a close resent for a lost flight carries it again.
				let finished = &self.spaces[space_id];
				let finished_numbers = &self.paths[path].spaces[space_id];
				let carry_finished = finish_first
					&& space_id == SpaceId::Handshake
					&& buf.len()
						+ finished
							.unacked_crypto(finished_numbers)
							.map(|frame| frame::Crypto::SIZE_BOUND + frame.data.len())
							.sum::<usize>() + MIN_PACKET_SPACE
						+ builder.tag_len <= builder.max_size;
				if carry_finished {
					for frame in finished.unacked_crypto(finished_numbers) {
						trace!("CRYPTO: off {} len {}", frame.offset, frame.data.len());
						frame.encode(buf);
						self.stats.frame_tx.crypto += 1;
					}
				} else if buf.len() + frame::ConnectionClose::SIZE_BOUND <= builder.max_size {
					let max_frame_size = builder.max_size - buf.len();
					match self.state.phase() {
						Phase::Closed { reason, .. } => {
							if space_id == SpaceId::Data || reason.is_transport_layer() {
								reason.encode(buf, max_frame_size)
							} else {
								frame::ConnectionClose {
									error_code: TransportErrorCode::APPLICATION_ERROR,
									frame_type: None,
									reason: String::new(),
								}
								.encode(buf, max_frame_size)
							}
						}
						Phase::Draining { .. } => frame::ConnectionClose {
							error_code: TransportErrorCode::NO_ERROR,
							frame_type: None,
							reason: String::new(),
						}
						.encode(buf, max_frame_size),
						_ => unreachable!("tried to make a close packet when the connection wasn't closed"),
					}
				}
				if space_id == self.highest_space {
					// Don't send another close packet
					self.state.close_sent();
					// `CONNECTION_CLOSE` is the final packet
					break;
				} else {
					// Send a close frame in every possible space for robustness, per RFC9000
					// "Immediate Close during the Handshake". Don't bother trying to send anything
					// else.
					space_idx += 1;
					continue;
				}
			}

			// Send an off-path PATH_RESPONSE. Prioritized over on-path data to ensure that path
			// validation can occur while the link is saturated. Not in place of ACKs going alone,
			// as the response counts in flight.
			if space_id == SpaceId::Data
				&& !held && num_datagrams == 1
				&& let current_local_ip = R::local(self, path)
				&& let p = &mut self.paths[path]
				&& !p.responses.is_empty()
				// Padded to the smallest maximum datagram size only as far as that address's
				// anti-amplification limit lets (RFC 9000 section 8.2.2), unless it is the 4-tuple
				// the path left, which validated before
				&& let validated = p
					.prev
					.as_deref()
					.filter(|(_, prev, _)| prev.validated)
					.map(|(_, prev, ip)| (prev.remote, *ip))
				&& let Some((token, remote, local_ip, pad)) =
					p.responses.pop_off_path(p.data.remote, current_local_ip, validated)
			{
				// `unwrap` guaranteed to succeed because `builder_storage` was populated just
				// above.
				let mut builder = builder_storage.take().unwrap();
				trace!("PATH_RESPONSE {:08x} (off-path)", token);
				buf.write(frame::FrameType::PATH_RESPONSE);
				buf.write(token);
				self.stats.frame_tx.path_response += 1;
				builder.pad_to(pad);
				builder.finish_and_track(
					now,
					self,
					Some(SentFrames {
						non_retransmits: true,
						off_path: true,
						..SentFrames::default()
					}),
					buf,
				);
				self.stats.udp_tx.on_sent(1, buf.len());
				return Some(Transmit {
					remote,
					size: buf.len(),
					ecn: None,
					segment_size: None,
					local_ip,
				});
			}

			let payload_start = buf.len();
			let mut sent = self.populate_packet::<DATA>(now, space_id, buf, builder, bandwidth_probe);
			// Whether it elicits an acknowledgement follows what went in, not what was planned,
			// which may not fit the room left or may have gone stale (RFC 9002 section 7)
			if space_id == SpaceId::Data && builder.ack_eliciting && !sent.elicits {
				self.planned_frames_missing(&mut sent, buf, builder);
			}
			debug_assert!(buf.len() <= builder.max_size, "frames overflowed the packet");
			// Padding alone is no packet worth a number: every 1-RTT packet carries a frame
			debug_assert!(
				space_id != SpaceId::Data || buf.len() > payload_start,
				"1-RTT packet {} carried no frame: {can_send:?}",
				builder.exact_number
			);
			// Only building a packet sends them, so they can only have gone
			if DATA && space_id == SpaceId::Data && !route_due.is_empty() {
				route_due = self.route_frames_due();
			}

			// ACK-only packets should only be sent when explicitly allowed. If we write them due to
			// any other reason, there is a bug which leads to one component announcing write
			// readiness while not writing any data. This degrades performance. The condition is
			// only checked if the full MTU is available and when potentially large fixed-size
			// frames aren't queued, so that lack of space in the datagram isn't the reason for just
			// writing ACKs.
			debug_assert!(
				!(sent.is_ack_only(&self.streams)
					&& !can_send.acks
					&& can_send.other
					&& (buf_capacity - builder.datagram_start) == self.paths[path].data.current_mtu() as usize
					&& self.streams.datagram_bytes() == 0),
				"SendableFrames was {can_send:?}, but only ACKs have been written"
			);
			pad_datagram |= sent.requires_padding;
			challenge_datagram |= sent.path_challenge;

			if sent.largest_acked.is_some() {
				self.paths[path].spaces[space_id].pending_acks.acks_sent();
				// The timer and the bundling delay belong to 1-RTT ACKs alone
				if space_id == SpaceId::Data {
					self.paths[path].timers.stop(PathTimer::MaxAckDelay);
					self.paths[path].next_bundled_ack_time =
						Some(now.saturating_add(self.next_bundled_ack_delay(path)));
				}
			}

			// Keep information about the packet around until it gets finalized
			sent_frames = Some(sent);

			// The data a limit held back waits for it to clear, behind the ACKs that went alone
			if held {
				break;
			}

			// Don't increment space_idx.
			// We stay in the current space and check if there is more data to send.
		}

		// Finish the last packet
		if let Some(mut builder) = builder_storage {
			if pad_datagram {
				self.pad_datagram(&mut builder, min_mtu, buf_capacity - datagram_start, challenge_datagram);
			}

			// If this datagram is a loss probe and `segment_size` is larger than `min_mtu`,
			// then padding it to `segment_size` would risk failure to recover from a reduction in
			// path MTU.
			// Loss probes are the only packets for which we might grow `buf_capacity`
			// by less than `segment_size`.
			if pad_datagram_to_mtu && buf_capacity >= datagram_start + segment_size {
				builder.pad_to(segment_size as u16);
			}

			builder.finish_and_track(now, self, sent_frames, buf);

			let p = &mut self.paths[path];
			self.qlog
				.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_rem_cid);
		}

		// Exhausting the packet spaces also catches a partial poll that drains the source.
		// A full local send buffer, including reserved headroom, prevents writes from reaching
		// this queue even when the application has more data.
		let app_limited = rate_blocked || (space_idx == spaces.len() && !send_blocked && !send_window_full);
		let p = &mut self.paths[path];
		p.app_limited = app_limited;
		let data = &mut p.data;
		if app_limited {
			data.congestion.on_app_limited(data.in_flight.bytes, &mut data.delivery);
		} else if probe_filled {
			data.congestion
				.on_probe_filled(data.in_flight.bytes, &mut data.delivery);
		}

		if cwnd_blocked {
			data.congestion.on_cwnd_limited();
		}
		// A full window outranks the pacer: the pacer only matters once the window opens. The
		// check charged a packet still being built a whole segment, so the window is full only if
		// the finished packets left no room for another.
		let limit = match (cwnd_blocked && data.window_full(), pacing_until) {
			(true, _) => Some(CongestionLimit::Window),
			(false, Some(until)) => Some(CongestionLimit::Pacing { until }),
			(false, None) => None,
		};
		p.congestion_wait = limit.map(|limit| (now, limit));

		// Send MTU probe if necessary. Only probe validated paths: probes bypass the
		// anti-amplification check above, and until a migrated path is validated, its budget is
		// needed for PATH_CHALLENGE. One still challenged again after a short challenge has not
		// shown it carries `min_mtu`, let alone more. Whatever held this call's data back holds
		// the probe too. Only the path carrying data probes: a backup stays idle but for its
		// keep-alive, and a path that takes the data starts probing then.
		if DATA
			&& buf.is_empty()
			&& self.state.is_established()
			&& p.data.validated
			&& p.data.challenge.is_none()
			&& !send_blocked
			&& !rate_blocked
			&& let Some(probe_size) = p.data.mtud.poll_transmit(now)
			&& self.mtu_probe_cleared(now, path, probe_size)
		{
			let space_id = SpaceId::Data;
			let buf_capacity = probe_size as usize;
			buf.reserve(buf_capacity);

			let mut builder = PacketBuilder::new(now, path, space_id, dst_cid, buf, buf_capacity, 0, true, self)?;
			let pn = builder.exact_number;

			// We implement MTU probes as ping packets padded up to the probe size
			buf.write(frame::FrameType::PING);
			self.stats.frame_tx.ping += 1;

			// If supported by the peer, we want no delays to the probe's ACK
			if self.peer_supports_ack_frequency() {
				buf.write(frame::FrameType::IMMEDIATE_ACK);
				self.stats.frame_tx.immediate_ack += 1;
			}

			builder.pad_to(probe_size);
			let sent_frames = SentFrames {
				non_retransmits: true,
				..Default::default()
			};
			builder.finish_and_track(now, self, Some(sent_frames), buf);
			let p = &mut self.paths[path];
			p.data.mtud.on_probe_sent(pn, probe_size);
			p.stats.sent_plpmtud_probes += 1;
			num_datagrams = 1;

			trace!(?probe_size, "writing MTUD probe");
		}

		if buf.is_empty() {
			return None;
		}

		trace!("sending {} bytes in {} datagrams", buf.len(), num_datagrams);
		let data = &mut self.paths[path].data;
		data.total_sent = data.total_sent.saturating_add(buf.len() as u64);
		let (remote, sending_ecn) = (data.remote, data.sending_ecn);

		self.stats.udp_tx.on_sent(num_datagrams as u64, buf.len());

		Some(Transmit {
			remote,
			size: buf.len(),
			ecn: if sending_ecn { Some(EcnCodepoint::Ect0) } else { None },
			segment_size: match num_datagrams {
				1 => None,
				_ => Some(segment_size),
			},
			local_ip: R::local(self, path),
		})
	}

	/// Whether an MTU probe of `size` bytes may go now: it is ack-eliciting data like any other,
	/// so the congestion window, the pacer, and the send rate cap hold it back too
	fn mtu_probe_cleared(&mut self, now: Instant, path: R::Path, size: u16) -> bool {
		let size = u64::from(size);
		if self.paths[path].data.in_flight.bytes + size > self.paths[path].data.congestion.window() {
			return false;
		}
		let delay = self.paths[path]
			.data
			.congestion
			.pace(now, size)
			.or_else(|| self.send_rate.as_mut().and_then(|cap| cap.delay(now, size)));
		if let Some(delay) = delay {
			R::set_pacing(self, path, Some(delay));
			return false;
		}
		true
	}

	/// Pad a datagram to `min_mtu`, or to its `room` when the anti-amplification limit shrank it
	/// below that. RFC 9000 §8.2.1 exempts such a datagram from padding, and padding past its end
	/// would run into frames written to fill it; a challenge sent in one is marked short.
	fn pad_datagram(&mut self, builder: &mut PacketBuilder<R::Path>, min_mtu: u16, room: usize, challenge: bool) {
		let path = builder.path;
		let room = u16::try_from(room).unwrap_or(u16::MAX);
		if room < min_mtu
			&& challenge
			&& let Some(challenge) = &mut self.paths[path].data.challenge
		{
			challenge.short = true;
		}
		builder.pad_to(min_mtu.min(room));
	}

	/// Send PATH_CHALLENGE for a previous path if necessary
	fn send_path_challenge(&mut self, now: Instant, path: R::Path, buf: &mut Vec<u8>) -> Option<Transmit> {
		let (prev_cid, prev_path, ip) = self.paths[path].prev.as_deref_mut()?;
		let local_ip = *ip;
		let challenge = prev_path.challenge.as_mut().filter(|challenge| challenge.pending())?;
		challenge.repeat_at = Some(now);
		let token = challenge.token;
		let remote = prev_path.remote;
		debug_assert_eq!(
			self.highest_space,
			SpaceId::Data,
			"PATH_CHALLENGE queued without 1-RTT keys"
		);
		buf.reserve(MIN_INITIAL_SIZE as usize);

		let buf_capacity = buf.capacity();

		// Use the previous CID to avoid linking the new path with the previous path. We
		// don't bother accounting for possible retirement of that prev_cid because this is
		// sent once, immediately after migration, when the CID is known to be valid. Even
		// if a post-migration packet caused the CID to be retired, it's fair to pretend
		// this is sent first.
		let mut builder = PacketBuilder::new(now, path, SpaceId::Data, *prev_cid, buf, buf_capacity, 0, false, self)?;
		trace!("validating previous path with PATH_CHALLENGE {:08x}", token);
		buf.write(frame::FrameType::PATH_CHALLENGE);
		buf.write(token);
		self.stats.frame_tx.path_challenge += 1;

		// An endpoint MUST expand datagrams that contain a PATH_CHALLENGE frame
		// to at least the smallest allowed maximum datagram size of 1200 bytes,
		// unless the anti-amplification limit for the path does not permit
		// sending a datagram of this size
		builder.pad_to(MIN_INITIAL_SIZE);

		builder.finish(self, now, buf);
		self.stats.udp_tx.on_sent(1, buf.len());

		Some(Transmit {
			remote,
			size: buf.len(),
			ecn: None,
			segment_size: None,
			local_ip,
		})
	}

	/// Indicate what types of frames are ready to send for the given space
	///
	/// A path that carries no data (`DATA` unset) has only its own frames to send.
	fn space_can_send<const DATA: bool>(
		&mut self,
		path: R::Path,
		space_id: SpaceId,
		frame_space_1rtt: usize,
	) -> SendableFrames {
		if self.spaces[space_id].crypto.is_none() {
			// No keys available for this space
			return SendableFrames::empty();
		}
		// The path has the space: only path 0 sends while the handshake's keys are kept
		// (`Self::sends_on`)
		let path = &self.paths[path];
		let numbers = &path.spaces[space_id];
		let mut can_send = match (DATA, self.spaces.get_mut(space_id)) {
			// A space with keys is held
			(true, Some(packets)) => packets.can_send(numbers, &self.streams),
			(true, None) => SendableFrames::empty(),
			(false, _) => SendableFrames {
				acks: numbers.pending_acks.can_send(),
				other: numbers.ping_pending || numbers.immediate_ack_pending,
			},
		};
		if space_id == SpaceId::Data && !can_send.other {
			can_send.other = self.can_send_1rtt::<DATA>(path, frame_space_1rtt);
		}
		can_send
	}

	/// What the many-path route has for the data path alone: its own frames, and the abandoned
	/// paths' acknowledgements, as they send nothing more
	#[inline(always)]
	fn route_frames_due(&self) -> SendableFrames {
		match R::many_ref(self) {
			Some(conn) => SendableFrames {
				acks: conn.abandoned_acks_due(),
				other: conn.route.pending.due(),
			},
			None => SendableFrames::empty(),
		}
	}

	/// The delay to wait after sending an ACK before bundling the next one.
	///
	/// This delay prevents waste of peer's resources with processing bundled
	/// ACKs unnecessarily frequently.
	///
	/// If we receive an ack-eliciting packet while this delay is still pending,
	/// `next_bundled_ack_time` is reset to `now`, which means this delay will be ignored.
	/// So this delay only matters when we keep sending but stop receiving ack-eliciting
	/// packets for a while.
	///
	/// This should be at least `RTT + peer's max_ack_delay`: since a bundled ACK frame rides
	/// along with an ack-eliciting frame, the packet carrying it is itself ack-eliciting.
	/// We should give the peer enough time to acknowledge it.
	/// Otherwise, we risk bundling another ACK before the peer has even had a chance
	/// to acknowledge the previous one, which is a waste of remote peer's resources.
	fn next_bundled_ack_delay(&self, path: R::Path) -> Duration {
		self.paths[path].data.rtt.get() + self.ack_frequency.peer_max_ack_delay + TIMER_GRANULARITY
	}

	/// Handle an event from the endpoint, returning the rest of a datagram whose packet completed
	/// the handshake having negotiated multipath, which the many-path route handles
	pub(crate) fn handle_event(&mut self, event: ConnectionEvent) -> Option<Promote> {
		use ConnectionEventInner::*;
		let promote = match event.0 {
			// The endpoint routes this connection only path 0's datagrams as events of their own
			Datagram(datagram) => self.handle_datagram(R::ZERO, datagram),
			Other(event) => {
				self.handle_other(*event);
				None
			}
		};
		// The datagram may have retired connection IDs, or declared lost a packet carrying them
		self.forget_retired_new_cids();
		promote
	}

	/// Handle a datagram whose first packet named a connection ID of `path`
	fn handle_datagram(&mut self, path: R::Path, datagram: DatagramConnectionEvent) -> Option<Promote> {
		let DatagramConnectionEvent {
			now,
			arrival,
			remote,
			local_ip,
			ecn,
			first_decode,
			remaining,
		} = datagram;
		// A datagram read after the idle deadline, as one buffered while this process was stopped,
		// finds the connection already timed out: handling it first would restart the idle timer,
		// and its ACKs would fold the stop into the RTT and so into 3 * PTO.
		if self.timers.is_expired(Timer::Idle, now) {
			self.handle_timeout(now);
			return None;
		}
		// One the endpoint routed before it heard that the path was freed, path 0 included, is
		// dropped
		if self.paths.get(path).is_none() {
			Self::freed_path_datagram(path);
			return None;
		}
		// Its packets may leave it owing acknowledgements, or a response
		self.may_owe(path);
		// If this packet could initiate a migration and we're a client or a server that forbids
		// migration, drop the datagram. This could be relaxed to heuristically permit
		// NAT-rebinding-like migration.
		if remote != self.paths[path].data.remote && !self.side.remote_may_migrate() {
			trace!("discarding packet from unrecognized peer {}", remote);
			return None;
		}

		let was_anti_amplification_blocked = self.paths[path].data.anti_amplification_blocked(1);

		// The whole datagram counts here once, whichever route reads the packets it coalesces
		self.stats.udp_rx.datagrams += 1;
		self.stats.udp_rx.bytes += (first_decode.len() + remaining.as_ref().map_or(0, |rest| rest.len())) as u64;
		let data_len = first_decode.len();

		// Coalesced packets share the datagram's arrival
		self.arrival = arrival;
		let step = self.handle_decode(now, path, remote, local_ip, ecn, first_decode);
		// The path's current 4-tuple might have changed inside `handle_decode`, since the packet
		// could have triggered a migration. Make sure the data received is accounted for the most
		// recent one by reading it after `handle_decode`. A datagram from any other address, which
		// was dropped or answered there, raises no path's anti-amplification limit (RFC 9000
		// section 8.1). A validated path has no limit, and never will again, so it counts without
		// asking where the datagram came from.
		let data = &self.paths[path].data;
		let credited = data.validated || (data.remote == remote && same_local(local_ip, R::local(self, path)));
		if credited {
			let data = &mut self.paths[path].data;
			data.total_recvd = data.total_recvd.saturating_add(data_len as u64);
		}

		let rest = match step {
			Step::Promote => Some(remaining),
			Step::Next => {
				remaining.and_then(|data| self.handle_coalesced(now, path, remote, local_ip, ecn, data, credited))
			}
		};
		self.arrival = None;
		if let Some(rest) = rest {
			return Some(Promote {
				now,
				arrival,
				remote,
				local_ip,
				ecn,
				rest,
				was_anti_amplification_blocked,
			});
		}
		self.end_datagram(now, path, was_anti_amplification_blocked);
		None
	}

	#[cold]
	#[inline(never)]
	fn freed_path_datagram(path: R::Path) {
		trace!(%path, "discarding packet on a path no longer held");
	}

	/// The accounting after a datagram's packets, received on `path`
	fn end_datagram(&mut self, now: Instant, path: R::Path, was_anti_amplification_blocked: bool) {
		let p = &mut self.paths[path];
		self.qlog
			.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_rem_cid);

		if was_anti_amplification_blocked {
			// A prior attempt to set the loss detection timer may have failed due to
			// anti-amplification, so ensure it's set now. Prevents a handshake deadlock if the
			// server's first flight is lost.
			self.set_loss_detection_timer(now, path);
		}
		self.observe_waits(now);
	}

	/// Handle an event besides a datagram on path 0, out of line, as it is rare
	#[cold]
	#[inline(never)]
	fn handle_other(&mut self, event: OtherEvent) {
		match event {
			OtherEvent::NewIdentifiers(path, ids, now, asked) => {
				// A closed connection sends no more connection IDs, and needs no timer to retire them
				if self.state.is_closed() {
					return;
				}
				// This connection asks only for those of paths its route holds. The path ID may be
				// spent or abandoned since it asked, when it needs none: the endpoint routes them
				// until it hears the path is retired.
				let Some(path) = R::path(path) else {
					debug_assert!(false, "identifiers for {path:?}, which this connection never asked for");
					return;
				};
				let Some(cids) = self
					.cids
					.get_mut(path)
					.filter(|_| self.paths.get(path).is_none_or(Path::is_open))
				else {
					return;
				};
				cids.local.new_cids(asked, &ids, now);
				ids.into_iter().rev().for_each(|frame| {
					self.spaces.data.pending.new_cids.push(frame);
				});
				// Update Timer::PushNewCid
				if self.timers.get(Timer::PushNewCid).is_none_or(|x| x <= now) {
					self.reset_cid_retirement();
				}
			}
			// A one-path connection issued no connection ID for another path, so the endpoint
			// routes it none of their datagrams
			OtherEvent::PathDatagram(PathDatagram { path, datagram }) => match R::many(self) {
				Some(conn) => conn.handle_path_datagram(path, datagram),
				None => debug_assert!(false, "datagram for {path:?}, which this connection never opened"),
			},
		}
	}

	pub fn handle_timeout(&mut self, now: Instant) {
		if !self.state.is_closed()
			&& self
				.streams
				.receive_rate_deadline()
				.is_some_and(|deadline| deadline <= now)
			&& self.streams.grant_receive_rate(now)
		{
			self.spaces.data.pending.max_data = true;
		}
		self.bandwidth_probe.handle_timeout(now);
		// The idle timeout ends every path's timers, so it goes ahead of them
		if self.timers.is_expired(Timer::Idle, now) {
			self.timers.stop(Timer::Idle);
			trace!(timer = ?Timer::Idle, "timeout");
			self.kill(match self.state.is_handshake() {
				true => Error::HandshakeTimeout,
				false => Error::TimedOut,
			});
		}
		// A path's timer may open or close another, so each is found after the last one handled
		let mut next = Some(self.paths.lowest());
		while let Some(path) = next {
			self.handle_path_timeout(now, path);
			next = self.paths.after(path);
		}
		for &timer in &Timer::VALUES {
			if !self.timers.is_expired(timer, now) {
				continue;
			}
			self.timers.stop(timer);
			trace!(timer = ?timer, "timeout");
			match timer {
				Timer::Idle => unreachable!("handled ahead of the paths"),
				Timer::Close => self.drain(),
				Timer::Stale => {
					if let Some(interval) = self.stale_interval() {
						match self.liveness.stale_deadline(interval) {
							// Only ACK progress moves the timer, so it may fire early
							Some(at) if at > now => self.timers.set(Timer::Stale, at),
							Some(_) => {
								self.liveness.on_timeout(now, interval);
								debug!("peer is stale");
								self.streams.waits.wake_stale();
							}
							None => {}
						}
					}
				}
				Timer::KeyDiscard => {
					self.prev_crypto = None;
				}
				Timer::Pacing => trace!("pacing timer expired"),
				Timer::KeepAliveProbe => trace!("send rate cap allows the keep-alive probe"),
				Timer::PushNewCid => {
					// Update the `retire_prior_to` field in the NEW_CONNECTION_ID frames of each path
					// whose CIDs expired, but an abandoned one's, which the peer sends on no more
					let paths = &self.paths;
					for (path, cids) in self.cids.iter_mut() {
						if paths.get(path).is_some_and(|p| !p.is_open()) {
							continue;
						}
						let cids = &mut cids.local;
						if cids.next_timeout().is_none_or(|at| at > now) {
							continue;
						}
						let num_new_cid = cids.on_cid_timeout().into();
						if !self.state.is_closed() {
							cids.request(num_new_cid);
							trace!(
								"push a new cid to peer RETIRE_PRIOR_TO field {}",
								cids.retire_prior_to()
							);
							self.endpoint_events.push_back(EndpointEventInner::NeedIdentifiers(
								R::id(path),
								now,
								num_new_cid,
							));
						}
					}
					// The next expiry, of whichever path's CIDs expire next, which need not be the
					// one the timer was armed for
					self.reset_cid_retirement();
				}
			}
		}
		// A loss, or a probe of the packets in flight, may have queued a retired connection ID again
		self.forget_retired_new_cids();
		self.streams.settle_grants(now, self.state.is_closed());
		self.observe_waits(now);
	}

	/// Process the expired timers of `path`
	fn handle_path_timeout(&mut self, now: Instant, path: R::Path) {
		if self.paths[path].next_timeout().is_none_or(|at| at > now) {
			return;
		}
		// Its timers may leave it owing a probe, a challenge, or acknowledgements
		self.may_owe(path);
		for timer in PathTimer::VALUES {
			// A timer may abandon the path, or close the connection
			let Some(p) = self.paths.get_mut(path) else {
				return;
			};
			if !p.timers.is_expired(timer, now) {
				continue;
			}
			p.timers.stop(timer);
			trace!(?timer, %path, "timeout");
			match timer {
				PathTimer::LossDetection => {
					self.on_loss_detection_timeout(now, path);
					// A loss shrinks the window the request derives from
					self.check_ack_frequency(path);

					let p = &mut self.paths[path];
					self.qlog
						.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_rem_cid);
				}
				PathTimer::PathValidation => self.validation_timeout(now, path),
				PathTimer::KeepAlive => self.probe(now, path),
				PathTimer::MaxAckDelay => {
					trace!(%path, "max ack delay reached");
					// This timer is only armed in the Data space
					self.paths[path].spaces[SpaceId::Data]
						.pending_acks
						.on_max_ack_delay_timeout()
				}
			}
		}
		if let Some(conn) = R::many(self) {
			conn.handle_route_timeout(now, R::id(path));
		}
	}

	/// Accrue a writer's wait on the peer's credit or the congestion controller, and a hold on the
	/// spent receive window, up to `now`
	fn observe_waits(&mut self, now: Instant) {
		let closed = self.state.is_closed();
		self.streams.observe_credit(now, closed);
		// A closed connection sends nothing more, so its wait ends here.
		self.paths.for_each_mut(|p| p.observe_congestion(now, closed));
	}

	pub fn close(&mut self, now: Instant, error_code: VarInt, reason: String) {
		if !self.state.is_closed() {
			self.lose(Error::LocallyClosed {
				code: error_code,
				reason: reason.clone(),
			});
		}
		self.close_inner(now, Close::Application(frame::ApplicationClose { error_code, reason }));
		self.observe_waits(now);
	}

	pub fn handle_unreachable(&mut self) {
		if self.state.is_handshake() {
			self.kill(TransportError::NO_VIABLE_PATH("no route to the peer").into());
		}
	}

	fn close_inner(&mut self, now: Instant, reason: Close) {
		let was_closed = self.state.is_closed();
		if !was_closed {
			// A peer that never answered the handshake will not answer the close either, so
			// only the close timer would end the connection's activity. The closing period
			// still answers a late reply; it just no longer holds up a shutdown.
			let unanswered = matches!(self.state.phase(), Phase::Handshake(state) if !state.rem_cid_set);
			self.close_common();
			self.set_close_timer(now);
			self.state.close(reason, true);
			if unanswered {
				self.report_draining();
			}
		}
	}

	pub fn datagrams(&mut self) -> Datagrams<'_> {
		let path = R::data_path(self);
		Datagrams {
			config: &self.config,
			streams: &mut self.streams,
			incoming: &mut self.datagrams,
			path: &self.paths[path].data,
			rem_cids: self.cids[path].remote.as_ref(),
			data: &self.spaces.data,
			peer_params: &self.peer_params,
		}
	}

	pub fn stats(&self) -> Stats {
		let Counters {
			udp_tx,
			udp_rx,
			frame_tx,
			frame_rx,
		} = self.stats;
		let mut path = self.paths.fold(PathStats::default(), |mut sum, p| {
			sum.add_counters(&p.stats);
			sum
		});
		// The paths a multipath connection freed still count
		if let Some(mp) = R::many_ref(self).and_then(|conn| conn.route.multipath.as_ref()) {
			path.add_counters(&mp.freed_stats);
		}
		path.set_gauges(&self.paths[R::data_path(self)].data);
		Stats {
			udp_tx,
			udp_rx,
			frame_tx,
			frame_rx,
			path,
			credit: self.streams.credit_stats(),
			send_credit: self.streams.send_credit_stats(),
		}
	}

	#[cfg(test)]
	pub(crate) fn waiting_streams(&self) -> usize {
		self.streams.waits.stream_entries()
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn check_leases(&self) {
		self.streams.check_leases();
	}

	/// Ping the remote endpoint
	///
	/// Causes an ACK-eliciting packet to be transmitted.
	pub(crate) fn ping(&mut self) {
		let path = R::data_path(self);
		self.paths[path].spaces[self.highest_space].ping_pending = true;
	}

	/// Update traffic keys spontaneously
	///
	/// This can be useful for testing key updates, as they otherwise only happen infrequently.
	/// Returns whether the update started.
	pub(crate) fn force_key_update(&mut self) -> bool {
		if !self.state.is_established() {
			debug!("ignoring forced key update in illegal state");
			return false;
		}
		// HANDSHAKE_DONE confirms a client's handshake, which RFC 9001 section 6.1 has an update wait
		// for, and discards these keys. A server's is confirmed once established, without them.
		if self.spaces[SpaceId::Handshake].crypto.is_some() {
			debug!("ignoring key update before the handshake is confirmed");
			return false;
		}
		if self.prev_crypto.is_some() {
			// We already just updated, or are currently updating, the keys. Concurrent key updates
			// are illegal.
			debug!("ignoring redundant forced key update");
			return false;
		}
		self.update_keys(None, false);
		true
	}

	pub fn handshake_data(&self) -> Option<crypto::HandshakeData> {
		self.crypto.handshake_data()
	}

	pub fn peer_identity(&self) -> Option<Vec<rustls::pki_types::CertificateDer<'static>>> {
		self.crypto.peer_identity()
	}

	/// Whether the connection is in the process of being established
	///
	/// If this returns `false`, the connection may be either established or closed, as
	/// [`poll_connected`](Self::poll_connected) and [`poll_closed`](Self::poll_closed) report.
	pub(crate) fn is_handshaking(&self) -> bool {
		self.state.is_handshake()
	}

	pub fn is_closed(&self) -> bool {
		self.state.is_closed()
	}

	pub fn owes_close(&self) -> bool {
		self.state.owes_close()
	}

	pub fn is_drained(&self) -> bool {
		self.state.is_drained()
	}

	pub fn remote_address(&self) -> SocketAddr {
		let path = R::data_path(self);
		self.paths[path].data.remote
	}

	pub fn rtt(&self) -> Duration {
		let path = R::data_path(self);
		self.paths[path].data.rtt.get()
	}

	#[cfg(test)]
	pub fn congestion_state(&self) -> &dyn congestion::Controller {
		let path = R::data_path(self);
		self.paths[path].data.congestion.as_ref()
	}

	pub fn bandwidth_probes(&self) -> bool {
		let path = R::data_path(self);
		self.paths[path].data.congestion.probes()
	}

	pub fn set_probe_target(&mut self, bytes_per_second: u64) {
		if bytes_per_second == self.bandwidth_probe.target() {
			return;
		}
		self.bandwidth_probe.set_target(bytes_per_second);
		self.paths.for_each_mut(|p| {
			bandwidth_probe::report_target(&mut *p.data.congestion, bytes_per_second);
			if let Some((_, prev, _)) = p.prev.as_deref_mut() {
				bandwidth_probe::report_target(&mut *prev.congestion, bytes_per_second);
			}
		});
	}

	pub fn set_congestion(&mut self, now: Instant, factory: Arc<dyn congestion::Factory + Send + Sync>) {
		// Paths opened or migrated to later build from the config too.
		Arc::make_mut(&mut self.config).congestion = factory;
		let config = &self.config;
		let rng = &mut self.rng;
		let ack_frequency = &self.ack_frequency;
		let target = self.bandwidth_probe.target();
		self.paths.for_each_mut(|p| {
			p.rebuild_congestion(now, || rng.random(), config);
			ack_frequency.sync_controller(&mut p.data);
			bandwidth_probe::report_target(&mut *p.data.congestion, target);
			if let Some((_, prev, _)) = p.prev.as_deref_mut() {
				ack_frequency.sync_controller(prev);
				bandwidth_probe::report_target(&mut *prev.congestion, target);
			}
		});
		self.bandwidth_probe.restart();
		// The new window and pacer may allow what the old ones held back.
		self.streams.waits.wake_transmit();
	}

	#[cfg(test)]
	pub(crate) fn path_changed(&mut self, now: Instant) {
		let path = R::data_path(self);
		self.paths[path].data.reset(now, self.rng.random(), &self.config);
		self.ack_frequency.sync_controller(&mut self.paths[path].data);
		bandwidth_probe::report_target(&mut *self.paths[path].data.congestion, self.bandwidth_probe.target());
		// The rebuilt controller never sees state the old one gave packets still in flight.
		let spaces = &mut self.paths[path].spaces;
		let has_handshake = spaces.has(SpaceId::Initial);
		for space in SpaceId::iter().filter(|&space| has_handshake || space == SpaceId::Data) {
			for info in spaces[space].sent_packets.values_mut(0) {
				info.congestion = None;
			}
		}
		self.datagrams().drop_oversized();
	}

	/// Modify the number of streams each side may have concurrently open
	///
	/// Neither side opens another stream unless fewer than `count` of its own are open. Large
	/// `count`s increase both minimum and worst-case memory consumption.
	pub(crate) fn set_max_concurrent_streams(&mut self, dir: Dir, count: VarInt) {
		self.streams.set_max_concurrent(dir, count);
		// If the limit was reduced, then a flow control update previously deemed insignificant may
		// now be significant.
		let pending = &mut self.spaces.data.pending;
		self.streams.queue_max_stream_id(pending);
	}

	#[cfg(test)]
	pub(crate) fn max_concurrent_streams(&self, dir: Dir) -> u64 {
		self.streams.max_concurrent(dir)
	}

	/// See [`Limits::send_window`]
	pub(crate) fn set_send_window(&mut self, send_window: u64) {
		self.streams.set_send_window(send_window);
	}

	/// See [`Limits::receive_window`]
	pub(crate) fn set_receive_window(&mut self, receive_window: VarInt) {
		if self.streams.set_receive_window(receive_window) {
			self.spaces.data.pending.max_data = true;
		}
	}

	pub fn reset_stream_at(&self) -> bool {
		self.streams.peer_reset_stream_at()
	}

	pub fn receive_window(&self) -> std::num::NonZeroU64 {
		std::num::NonZeroU64::new(self.streams.receive_window()).expect("receive windows are non-zero limits")
	}

	pub fn stream_receive_window(&self) -> std::num::NonZeroU64 {
		std::num::NonZeroU64::new(self.streams.peak_stream_receive_window())
			.expect("stream receive windows are non-zero limits")
	}

	pub fn probes(&self) -> bool {
		true
	}

	pub fn is_stale(&self) -> bool {
		self.liveness.is_stale()
	}

	pub fn poll_stale(&mut self, waiter: &kio::Waiter, stale: bool) -> Poll<bool> {
		let now = self.is_stale();
		if now != stale {
			return Poll::Ready(now);
		}
		self.streams.waits.register_stale(waiter);
		Poll::Pending
	}

	pub fn set_limits(&mut self, limits: Limits) -> Result<(), LimitsError> {
		limits.validate()?;
		// The cap first, so a window opened with it is paced rather than granted at once.
		if let Some(rate) = limits.receive_rate
			&& self.streams.set_receive_rate(rate)
		{
			self.spaces.data.pending.max_data = true;
		}
		if let Some(window) = limits.receive_window {
			self.set_receive_window(VarInt::from_u64(window.get()).expect("validated"));
		}
		if let Some(window) = limits.stream_receive_window {
			self.streams.set_stream_receive_window(window.get());
		}
		if let Some(rate) = limits.send_rate {
			match (rate, &mut self.send_rate) {
				(Rate::Unlimited, bucket) => *bucket = None,
				(Rate::BytesPerSecond(rate), Some(bucket)) => bucket.set_rate(rate),
				(Rate::BytesPerSecond(rate), bucket @ None) => *bucket = Some(rate::Bucket::new(rate)),
			}
		}
		if let Some(window) = limits.send_window {
			self.set_send_window(window.get());
		}
		if let Some(streams) = limits.max_streams {
			let streams = VarInt::from_u64(streams.get()).expect("validated");
			self.set_max_concurrent_streams(Dir::Bi, streams);
			self.set_max_concurrent_streams(Dir::Uni, streams);
		}
		if let Some(interval) = limits.ping_interval {
			self.ping_interval = Some(interval);
			self.arm_keep_alive(None);
		}
		// MAX_DATA or MAX_STREAMS may be due, a new rate moves the pacing deadline, and a new PING
		// interval moves the probe and stale deadlines.
		self.streams.waits.wake_transmit();
		Ok(())
	}

	fn on_ack_received(
		&mut self,
		time: PacketTime,
		path: R::Path,
		space: SpaceId,
		ack: frame::Ack,
	) -> Result<(), TransportError> {
		let now = time.now;
		// An ACK of a path this end holds nothing for, path 0's included, is late, and ignored
		// (RFC 10069 section 4); one of a path not opened yet acknowledges nothing it sent, which
		// the check below refuses as for any unsent packet
		let Some(p) = self.paths.get(path) else {
			if R::many_ref(self).is_some_and(|conn| conn.is_retired(R::id(path))) {
				return Ok(());
			}
			return Err(TransportError::PROTOCOL_VIOLATION("unsent packet acked"));
		};
		if ack.largest >= p.spaces[space].next_packet_number {
			return Err(TransportError::PROTOCOL_VIOLATION("unsent packet acked"));
		}
		// A late ACK of an abandoned path credits what it acknowledges, but the path has no loss
		// to detect, as what it had in flight went again elsewhere, nor a controller to feed
		let open = p.is_open();
		// Receive times by packet number, in microseconds since the peer's basis, as we advertise
		// no exponent
		let mut received = Vec::new();
		if let Some(timestamps) = ack.receive_timestamps() {
			let max = self.config.receive_timestamps.map_or(0, |max| max.get() as usize);
			received.extend(timestamps.take(max + 1));
			if received.len() > max {
				return Err(TransportError::PROTOCOL_VIOLATION("too many receive timestamps"));
			}
			received.sort_unstable_by_key(|&(packet, _)| packet);
		}

		// Whether the largest acknowledged packet is new, and whether we still know when it was
		// sent. A forgotten ACK-only packet, or one declared lost, has no send time, so it yields
		// no RTT sample, nor does one sent to an address the peer left (RFC 9000 section 9.4).
		let largest_before = self.paths[path].spaces[space].largest_acked_packet;
		let generation = self.paths[path].data.generation();
		let (new_largest, largest_tracked, largest_on_path) = {
			let space = &mut self.paths[path].spaces[space];
			if space.largest_acked_packet.is_none_or(|pn| ack.largest > pn) {
				space.largest_acked_packet = Some(ack.largest);
				let info = space.sent_packets.get(ack.largest);
				if let Some(info) = info {
					space.largest_acked_packet_sent = info.time_sent;
				}
				let on_path = info.is_some_and(|info| info.path_generation == generation);
				(true, info.is_some(), on_path)
			} else {
				(false, false, false)
			}
		};

		let p = &mut self.paths[path];
		if open && p.spurious_loss(&ack, space, largest_before) {
			p.stats.spurious_congestion_events += 1;
			p.data.congestion.on_spurious_loss();
		}

		// Whether it first shows the peer validated the path, which may take over from those that
		// idled out once the ACK is handled. Checked against the ranges, not what is newly
		// acknowledged, so a late ACK of a response declared lost still counts.
		let response_heard =
			space == SpaceId::Data && R::many(self).is_some_and(|conn| conn.responses_acked(R::id(path), &ack));

		let p = &self.paths[path];
		let mut newly_acked = crate::range_set::ArrayRangeSet::new();
		p.spaces[space].newly_acked(&p.packet_number_filter, space, &ack, &mut newly_acked)?;

		if newly_acked.is_empty() {
			let numbers = &mut self.paths[path].spaces[space];
			if numbers.ecn_prior_forgotten != 0 {
				numbers.on_forgotten_marks(ack.ecn);
			}
			if response_heard && let Some(conn) = R::many(self) {
				conn.on_response_heard(now, R::id(path));
			}
			// An ACK of only forgotten keep-alive probes still raises the largest acknowledged, which
			// can reveal a loss: when `soft` is short against the round trip, probes roll out of the
			// sent history before their ACKs return, while each new one pushes the PTO back.
			if new_largest && open {
				self.detect_lost_packets(now, path, space, true);
				// It still shows the peer heard the path, as any ACK of something new does (RFC 9002
				// §6.2.1). The one-path route keeps its backoff, which would move its bytes.
				if space == SpaceId::Data
					&& let Some(conn) = R::many(self)
				{
					conn.on_forgotten_acked(now, R::id(path));
				}
				if space == SpaceId::Data && self.paths[path].forgot_probe(ack.largest) {
					self.on_ack_progress(now, path, now);
				}
				self.set_loss_detection_timer(now, path);
			}
			if open {
				self.check_ack_frequency(path);
			}
			return Ok(());
		}

		let mut ack_eliciting_acked = false;
		// Newly acknowledged packets sent marked, which the peer's ECN counts cover, on this path and
		// on an earlier one
		let mut ecn_acked = 0;
		let mut ecn_acked_prior = 0;
		let mut acked = mem::take(&mut self.acked);
		acked.clear();
		// This end's PATH_ABANDONs the peer now holds, whose path IDs may return their credit
		let mut abandons_heard = tinyvec::TinyVec::<[PathId; 2]>::new();
		for packet in newly_acked.elts() {
			// Only 1-RTT packets carry them, numbered apart from the handshake's
			if space == SpaceId::Data
				&& let Some(frames) = self.paths[path].route.take_sent(packet)
			{
				abandons_heard.extend(frames.abandon.iter().map(|&(path, _)| path));
			}
			if let Some(info) = self.paths[path].spaces[space].sent_packets.remove(packet) {
				if let Some(acked) = info.largest_acked {
					if let Some(state) = self.state.handshake_mut() {
						state.ack_heard |= space == SpaceId::Handshake;
					}
					// Assume ACKs for all packets below the largest acknowledged in `packet` have
					// been received. This can cause the peer to spuriously retransmit if some of
					// our earlier ACKs were lost, but allows for simpler state tracking. See
					// discussion at
					// https://www.rfc-editor.org/rfc/rfc9000.html#name-limiting-ranges-by-tracking
					self.paths[path].spaces[space].pending_acks.subtract_below(acked);
				}
				ack_eliciting_acked |= info.ack_eliciting;
				let this_path = info.path_generation == self.paths[path].data.generation();
				ecn_acked += u64::from(info.ecn && this_path);
				let numbers = &mut self.paths[path].spaces[space];
				// One an earlier path or controller sent may carry a mark that isn't this one's
				if info.ecn && (!this_path || packet < numbers.controller_since) {
					ecn_acked_prior += u64::from(!this_path);
					numbers.on_prior_path_acked(ack.ecn);
				}

				// Notify MTU discovery that a packet was acked, because it might be an MTU probe. One
				// the peer's previous path sent stays that path's, which it may return to.
				let data = self.paths[path].sent_data(info.path_generation);
				if data.mtud.on_acked(space, packet, info.size) {
					data.congestion.on_mtu_update(data.mtud.current_mtu());
				}

				// Packet numbers repeat across spaces, and only 1-RTT packets carry ACK_FREQUENCY. A
				// probe may have taken the packet's retransmits, so its own frames go unrecorded.
				if space == SpaceId::Data {
					self.ack_frequency.on_acked(R::id(path), packet);
				}

				let received = received
					.binary_search_by_key(&packet, |&(packet, _)| packet)
					.ok()
					.map(|i| Duration::from_micros(received[i].1));
				acked.extend(self.on_packet_acked(path, info, received));
			}
		}
		self.streams.end_ack_batch();

		if largest_on_path && ack_eliciting_acked {
			let ack_delay = match space {
				SpaceId::Data => Duration::from_micros(ack.delay_micros(self.peer_params.ack_delay_exponent.0)),
				_ => Duration::ZERO,
			};
			// An ACK answering a probe timeout, whose peer held the largest past one, spans that
			// holding or the loss of its earlier ACKs, as in an outage both ways, rather than the path:
			// the capped delay would leave nearly all of it in. Queueing delays the ACK, not the report.
			if self.paths[path].pto_count == 0 || ack_delay <= self.pto(path, space) {
				let ack_delay = cmp::min(self.ack_frequency.peer_max_ack_delay, ack_delay);
				let p = &mut self.paths[path];
				let rtt = time
					.received
					.saturating_duration_since(p.spaces[space].largest_acked_packet_sent);
				p.data.rtt.update(ack_delay, rtt);
				if p.data.first_packet_after_rtt_sample.is_none() {
					p.data.first_packet_after_rtt_sample = Some((space, p.spaces[space].next_packet_number));
				}
			}
		}

		// Must be called before crypto/pto_count are clobbered. The losses this ACK reveals reach
		// the controller before the ACK itself, as RFC 9002's OnAckReceived orders them.
		if open {
			self.detect_lost_packets(now, path, space, true);

			// After the RTT update and loss detection, as RFC 9002's OnAckReceived orders it.
			let p = &mut self.paths[path];
			let mut event = congestion::Ack::new(now, &acked, p.data.in_flight.bytes, p.data.rtt.get());
			event.app_limited = p.app_limited;
			p.data.delivery.on_ack(&event);
			p.data.congestion.on_ack(event, &mut p.data.delivery);
		}
		self.acked = acked;
		let validated = self.peer_completed_address_validation();
		let p = &mut self.paths[path];
		let up = space == SpaceId::Data && p.route.on_acked();
		if validated {
			p.pto_count = 0;
		}
		if up && let Some(conn) = R::many(self) {
			conn.on_path_up(now, R::id(path));
		}
		if response_heard && let Some(conn) = R::many(self) {
			conn.on_response_heard(now, R::id(path));
		}

		if open && space == SpaceId::Data {
			let p = &self.paths[path];
			if ack_eliciting_acked || (new_largest && !largest_tracked && p.forgot_probe(ack.largest)) {
				self.on_ack_progress(now, path, now);
			} else if new_largest && largest_tracked {
				// Nothing makes the peer acknowledge an ACK-only packet promptly, so its ACK proves only
				// that the peer heard us as that left
				self.on_ack_progress(now, path, p.spaces[space].largest_acked_packet_sent);
			}
		}

		// Explicit congestion notification
		let numbers = &mut self.paths[path].spaces[space];
		numbers.ecn_accounted += ecn_acked + ecn_acked_prior;
		if numbers.ecn_prior_forgotten != 0 {
			numbers.on_forgotten_marks(ack.ecn);
		}
		if open && self.paths[path].data.sending_ecn {
			if let Some(ecn) = ack.ecn {
				// We only examine ECN counters from ACKs that we are certain we received in transmit
				// order, allowing us to compute an increase in ECN counts to compare against the number
				// of newly acked packets that remains well-defined in the presence of arbitrary packet
				// reordering.
				if new_largest {
					self.process_ecn(now, path, space, ecn_acked, ecn);
				}
			} else if ecn_acked > 0 {
				// A marked packet acknowledged without counts means the marks went unseen
				// (RFC 9000 §13.4.2.1).
				debug!("ECN not acknowledged by peer");
				self.paths[path].data.sending_ecn = false;
			}
		}

		self.set_loss_detection_timer(now, path);
		if open {
			self.check_ack_frequency(path);
		}
		if !abandons_heard.is_empty()
			&& let Some(conn) = R::many(self)
		{
			for path in abandons_heard {
				conn.path_abandon_heard(now, path);
			}
		}
		Ok(())
	}

	/// Process a new ECN block from an in-order ACK
	fn process_ecn(&mut self, now: Instant, path: R::Path, space: SpaceId, newly_acked: u64, ecn: frame::EcnCounts) {
		let p = &mut self.paths[path];
		let numbers = &mut p.spaces[space];
		match numbers.detect_ecn(newly_acked, ecn) {
			Err(e) => {
				debug!("halting ECN due to verification failure: {}", e);
				p.data.sending_ecn = false;
				// Wipe out the existing value because it might be garbage and could interfere with
				// future attempts to use ECN on new paths.
				numbers.ecn_feedback = frame::EcnCounts::ZERO;
			}
			Ok(false) => {}
			// The marks may be the earlier path's, whose controller this path's never answers for
			Ok(true) if ecn.ce <= numbers.ecn_prior_ce => debug!("CE marks may belong to an earlier path"),
			// While the path validates, its controller hears no congestion signal, as it hears no
			// ACK (see `on_packet_acked`): BBR3 would leave Startup with no bandwidth sample and
			// pace at zero.
			Ok(true) if p.data.challenge.is_some() => {}
			Ok(true) => {
				let sent = numbers.largest_acked_packet_sent;
				p.stats.congestion_events += 1;
				p.data.congestion.on_ce(congestion::Ce::new(now, sent));
			}
		}
	}

	/// Account for `info` being acknowledged, returning what the congestion controller should hear
	/// about it.
	///
	/// Not timing-aware, so it's safe to call this for inferred acks, such as arise from
	/// high-latency handshakes.
	fn on_packet_acked(
		&mut self,
		path: R::Path,
		info: SentPacket,
		received: Option<Duration>,
	) -> Option<congestion::Acked> {
		let acked = self.paths[path].on_acked(&info, received);

		// Update state for confirmed delivery of frames
		if let Some(retransmits) = info.retransmits.get() {
			for (&id, &reliable_size) in &retransmits.reset_stream {
				self.streams
					.reset_acked(id, reliable_size, &mut self.spaces.data.pending);
			}
			for frame in &retransmits.stop_sending {
				self.streams.stop_sending_acked(frame.id);
			}
		}

		for frame in info.stream_frames {
			let id = frame.id;
			// A reset held for a peer without RESET_STREAM_AT goes out once it holds the data
			if let Some(reliable_size) = self.streams.received_ack_of(frame, &mut self.spaces.data.pending) {
				self.spaces.data.pending.reset_stream.insert(id, reliable_size);
			}
		}
		acked
	}

	fn set_key_discard_timer(&mut self, space: SpaceId) {
		let start = self
			.prev_crypto
			.as_ref()
			.expect("no previous keys")
			.end_packet
			.as_ref()
			.expect("update not acknowledged yet")
			.2;
		self.timers
			.set(Timer::KeyDiscard, start.saturating_add(self.max_pto(space) * 3));
	}

	fn on_loss_detection_timeout(&mut self, now: Instant, path: R::Path) {
		if let Some((_, pn_space)) = self.loss_time_and_space(path) {
			// Time threshold loss Detection
			self.detect_lost_packets(now, path, pn_space, false);
			self.set_loss_detection_timer(now, path);
			return;
		}

		let Some((due, space)) = self.pto_time_and_space(now, path) else {
			error!("PTO expired while unset");
			return;
		};
		trace!(
			in_flight = self.paths[path].data.in_flight.bytes,
			count = self.paths[path].pto_count,
			?space,
			"PTO fired"
		);

		// A PTO with nothing in flight before the peer completed address validation guards
		// against the handshake anti-amplification deadlock; any other is a conventional loss probe
		let count =
			match self.paths[path].data.in_flight.ack_eliciting == 0 && !self.peer_completed_address_validation() {
				true => 1,
				false => 2,
			};
		let p = &mut self.paths[path];
		// At its cap the timeout no longer backs off, so data-bearing probes to a peer that keeps
		// talking without acknowledging would grow the sent history without bound. A bare PING finds
		// a path that came back as fast, and only the latest `MAX_TRACKED_PROBES` stay tracked.
		match space == SpaceId::Data && p.pto_count >= MAX_DATA_BACKOFF_EXPONENT {
			true => p.keep_alive_probe = true,
			false => {
				let numbers = &mut p.spaces[space];
				numbers.loss_probes = numbers.loss_probes.saturating_add(count);
			}
		}
		if space != SpaceId::Data {
			// The whole unacknowledged handshake flight goes in the probe, both spaces coalesced
			// (RFC 9002 §6.2.4), rather than the fired space's oldest packet padded out: a server
			// held to three times what it heard otherwise spends that budget on a padded
			// ServerHello and a Handshake flight apart, and has none left when one is lost again.
			self.requeue_crypto(SpaceId::Initial);
			self.requeue_crypto(SpaceId::Handshake);
			// Initial CRYPTO already declared lost leaves that space nothing in flight to time out,
			// and Handshake packets the peer cannot open yet can fill the window ahead of it, so
			// one of the probes must be its own. Discarding the Initial keys emptied its queue.
			if space == SpaceId::Handshake
				&& !self.spaces[SpaceId::Initial].pending.crypto.is_empty()
				&& let Some((initial, handshake)) = self.paths[path].spaces.handshake_mut()
			{
				initial.loss_probes = initial.loss_probes.saturating_add(1);
				handshake.loss_probes -= count - 1;
			}
		}
		let p = &mut self.paths[path];
		p.probe_when_heard = space == SpaceId::Data
			&& p.spaces[space].time_of_last_ack_eliciting_packet.is_some()
			&& !p.heard_since_sent;
		p.pto_count = p.pto_count.saturating_add(1);
		p.pto_fired = Some(now);
		// The Data space's probe timeouts decide whether the path went silent
		if space == SpaceId::Data
			&& let Some(conn) = R::many(self)
		{
			conn.on_pto(R::id(path), due);
		}
		// After `on_pto`, whose verdict on the first decides what the next one counts from
		self.set_loss_detection_timer(now, path);
	}

	/// Queue an ACK_FREQUENCY frame if `path`'s state has moved the request the peer should hold
	///
	/// Called where that state changes, an ACK, a loss detection timeout, or a new 4-tuple, rather
	/// than on every transmit.
	fn check_ack_frequency(&mut self, path: R::Path) {
		// The shared request goes on the data path. A standby path's smaller window
		// must not keep triggering copies of the data path's unchanged request.
		if path == R::data_path(self) && self.highest_space == SpaceId::Data && self.peer_supports_ack_frequency() {
			let pending = &mut self.spaces.data.pending.ack_frequency;
			*pending = self.ack_frequency.should_send_ack_frequency(
				*pending,
				&self.paths[path].data,
				self.config.ack_frequency.as_ref(),
				&self.peer_params,
			);
		}
	}

	/// Act on a peer's packet showing handshake CRYPTO went missing, now rather than at a PTO
	/// (RFC 9002 §6.2.3): re-send ours that it has not acknowledged, or PING in our newest
	/// handshake space for a packet it answers by re-sending its own
	///
	/// A PTO backed off under heavy loss can be seconds out, past a peer's handshake timeout.
	/// At most once a round trip, so the peer's packets that prompted it, such as each datagram
	/// of a lost flight, cannot multiply into a flood; each still crosses the path at most once.
	fn recover_crypto_early(&mut self, now: Instant, path: R::Path, missing: Missing) {
		if self
			.early_crypto_sent
			.is_some_and(|sent| now.saturating_duration_since(sent) < self.paths[path].data.rtt.get())
		{
			return;
		}
		let sent = match missing {
			Missing::Ours => {
				let initial = self.requeue_crypto(SpaceId::Initial);
				self.requeue_crypto(SpaceId::Handshake) || initial
			}
			// A client without the ServerHello repeats its ClientHello if unacknowledged: the
			// RFC's server heuristic keys on duplicate Initial CRYPTO, and a server following
			// only that text just ACKs a PING. A server lacking the Finished only PINGs, since
			// the client already holds its whole flight.
			Missing::Theirs => {
				let space = match self.spaces[SpaceId::Handshake].crypto {
					Some(_) => SpaceId::Handshake,
					None => SpaceId::Initial,
				};
				if space == SpaceId::Initial && self.requeue_crypto(space) {
					true
				} else if self.spaces[space].crypto.is_some() {
					// Only path 0 runs the handshake
					self.paths[R::ZERO].spaces[space].ping_pending = true;
					true
				} else {
					false
				}
			}
		};
		if sent {
			trace!(?missing, "recovering handshake CRYPTO ahead of the PTO");
			self.early_crypto_sent = Some(now);
		}
	}

	/// Move a handshake space's unacknowledged CRYPTO back to pending, reporting whether there was any
	fn requeue_crypto(&mut self, space_id: SpaceId) -> bool {
		let Some(space) = self.spaces.get_mut(space_id).filter(|space| space.crypto.is_some()) else {
			return false;
		};
		let mut recovered = VecDeque::new();
		// Only path 0 runs the handshake
		for packet in self.paths[R::ZERO].spaces[space_id].sent_packets.values_mut(0) {
			if packet.retransmits.get().is_some_and(|x| !x.crypto.is_empty()) {
				recovered.extend(mem::take(&mut packet.retransmits.get_or_create().crypto));
			}
		}
		let any = !recovered.is_empty();
		spaces::queue_crypto(&mut space.pending.crypto, recovered);
		any
	}

	fn detect_lost_packets(&mut self, now: Instant, path: R::Path, pn_space: SpaceId, due_to_ack: bool) {
		// PTO computation must always include max ACK delay, i.e. operate as if in Data space (see
		// RFC9001 §7.6.1).
		let congestion_period = self
			.pto(path, SpaceId::Data)
			.saturating_mul(self.config.persistent_congestion_threshold);
		// Only spaces the path holds have packets to lose, and the path holds the handshake's only
		// while the connection does
		let Some(packets) = self.spaces.get_mut(pn_space) else {
			return;
		};
		let p = &mut self.paths[path];
		let black_hole = detect_lost_packets(LossContext {
			now,
			space_id: pn_space,
			due_to_ack,
			congestion_period,
			time_threshold: self.config.time_threshold,
			path: R::id(path),
			space: &mut p.spaces[pn_space],
			data: &mut p.data,
			prev: p.prev.as_deref_mut().map(|(_, prev, _)| prev),
			stats: &mut p.stats,
			pending: &mut packets.pending,
			streams: &mut self.streams,
			ack_frequency: &mut self.ack_frequency,
			qlog: &self.qlog,
			orig_rem_cid: self.orig_rem_cid,
		});
		if black_hole {
			self.datagrams().drop_oversized();
		}
		// What the many-path route's frames the lost packets carried go again
		if pn_space == SpaceId::Data
			&& let Some(conn) = R::many(self)
		{
			if matches!(conn.paths[R::id(path)].data.report, Report::Pending(_)) {
				conn.may_owe(R::id(path));
			}
			conn.requeue_lost_path_frames(R::id(path));
		}
	}

	fn loss_time_and_space(&self, path: R::Path) -> Option<(Instant, SpaceId)> {
		let spaces = &self.paths[path].spaces;
		// The earliest, and the lowest space of those tied
		let mut earliest: Option<(Instant, SpaceId)> = None;
		let mut consider = |time: Option<Instant>, space| {
			if let Some(time) = time
				&& earliest.is_none_or(|(at, _)| time < at)
			{
				earliest = Some((time, space));
			}
		};
		if let Some((initial, handshake)) = spaces.handshake() {
			consider(initial.loss_time, SpaceId::Initial);
			consider(handshake.loss_time, SpaceId::Handshake);
		}
		consider(spaces.data.loss_time, SpaceId::Data);
		earliest
	}

	fn pto_time_and_space(&self, now: Instant, path: R::Path) -> Option<(Instant, SpaceId)> {
		let p = &self.paths[path];
		let base = p.data.rtt.pto_base();
		// ApplicationData adds max_ack_delay, and backs off no further than its own cap.
		let duration = |space| match space {
			SpaceId::Data => {
				(base + self.ack_frequency.max_ack_delay_for_pto())
					* 2u32.pow(p.pto_count.min(MAX_DATA_BACKOFF_EXPONENT))
			}
			_ => base * 2u32.pow(p.pto_count.min(MAX_BACKOFF_EXPONENT)),
		};

		let spaces = &p.spaces;
		// A client with nothing in flight arms a PTO while the server may be held by its
		// anti-amplification limit (RFC 9002 section 6.2.2.1), which ends once the server
		// validated its address. The path still holds the handshake's spaces until then.
		if p.data.in_flight.ack_eliciting == 0 && !self.peer_completed_address_validation() {
			let space = match self.highest_space {
				SpaceId::Handshake => SpaceId::Handshake,
				_ => SpaceId::Initial,
			};
			if spaces.has(space) {
				return Some((now.saturating_add(duration(space)), space));
			}
		}

		let mut result = None;
		for (space, numbers) in spaces.held() {
			if !numbers.has_in_flight() {
				continue;
			}
			if space == SpaceId::Data {
				// Skip ApplicationData until the handshake is confirmed (RFC 9002 §6.2.1), which
				// discards the Handshake keys: a client's 1-RTT probe before then would back off
				// the PTO that re-sends its Finished.
				if self.is_handshaking() || self.spaces[SpaceId::Handshake].crypto.is_some() {
					return result;
				}
			}
			let Some(mut since) = numbers.time_of_last_ack_eliciting_packet else {
				continue;
			};
			// While another open path could take over, a probe timeout that decides whether the path
			// went silent counts from the oldest packet the peer has not answered, which later sends
			// would otherwise push back. An abandoned path still draining takes over nothing.
			if space == SpaceId::Data
				&& R::many_ref(self).is_some_and(|conn| conn.paths.len() > 1 + usize::from(conn.route.abandoned))
				&& let Some(oldest) = p.route.unacked_since()
			{
				since = since.min(oldest);
			}
			// A fired PTO must always re-arm after the instant it fired. Apply this clamp after
			// the multipath oldest-unanswered adjustment so it cannot be moved back into the past.
			if p.pto_count > 0
				&& let Some(fired) = p.pto_fired
			{
				since = since.max(fired);
			}
			let pto = since.saturating_add(duration(space));
			// A PTO fired at the current instant must re-arm in the future. This is limited to
			// the re-arm path, rather than every loss-detection timer update.
			let pto = if p.pto_fired.is_some() {
				pto.max(now.saturating_add(TIMER_GRANULARITY))
			} else {
				pto
			};
			if result.is_none_or(|(earliest_pto, _)| pto < earliest_pto) {
				result = Some((pto, space));
			}
		}
		result
	}

	fn peer_completed_address_validation(&self) -> bool {
		if self.side.is_server() || self.state.is_closed() {
			return true;
		}
		// The server is guaranteed to have validated our address if any of our handshake or 1-RTT
		// packets are acknowledged or we've seen HANDSHAKE_DONE and discarded handshake keys. Only
		// path 0 runs while the client cannot tell yet, and it is abandoned only once it can.
		let Some(numbers) = self.paths.get(R::ZERO).map(|p| &p.spaces) else {
			return true;
		};
		numbers
			.get(SpaceId::Handshake)
			.is_some_and(|space| space.largest_acked_packet.is_some())
			|| numbers[SpaceId::Data].largest_acked_packet.is_some()
			|| (self.spaces.data.crypto.is_some() && self.spaces[SpaceId::Handshake].crypto.is_none())
	}

	/// Moves a loss probe the Initial space owes to the Handshake space, when the
	/// anti-amplification budget cannot carry the padded Initial datagram it needs
	///
	/// A smaller Handshake probe stands in, and as a probe it is not held to the congestion
	/// window. Without it, a server that lost the client's Finished and its ACKs waits for a
	/// client probe that may never come. Only path 0 runs the handshake.
	fn defer_initial_probe(&mut self) {
		let Some((initial, handshake)) = self.paths[R::ZERO].spaces.handshake_mut() else {
			return;
		};
		// The path holds the handshake's spaces only while the connection does
		let Some(packets) = self.spaces.get_mut(SpaceId::Handshake) else {
			return;
		};
		if initial.loss_probes == 0 || packets.crypto.is_none() || handshake.loss_probes > 0 {
			return;
		}
		initial.loss_probes -= 1;
		handshake.loss_probes = 1;
		// Probes were queued before this one moved, so it may have nothing to carry yet
		handshake.maybe_queue_probe(&mut packets.pending, false, false, true, &mut self.streams);
	}

	/// The least room a Handshake probe needs at this connection's actual sizes, excluding its
	/// tag: the header and a PING padded for header protection sampling
	fn handshake_probe_space(&self) -> usize {
		// Only path 0 runs the handshake
		let numbers = &self.paths[R::ZERO].spaces[SpaceId::Handshake];
		let crypto = self.spaces[SpaceId::Handshake].crypto.as_ref().unwrap();
		// A number too far ahead to encode closes the connection before it is sent
		let pn = PacketNumber::new(numbers.next_packet_number, numbers.largest_acked_packet.unwrap_or(0))
			.map_or(4, PacketNumber::len);
		// flags + version + dcid len + dcid + scid len + scid + length + pn
		let header = 1 + 4 + 1 + self.cids[R::ZERO].remote().active().len() + 1 + self.handshake_cid.len() + 2 + pn;
		let frames = (crypto.header.local.sample_size() + 4)
			.saturating_sub(pn + crypto.packet.local.tag_len())
			.max(1);
		header + frames
	}

	fn set_loss_detection_timer(&mut self, now: Instant, path: R::Path) {
		if self.state.is_closed() || !self.paths[path].is_open() {
			// No loss detection takes place on closed connections, or on an abandoned path, whose
			// in-flight data went out again on the others; both stopped the timer already. Ensure
			// we don't restart it inadvertently, e.g. in response to a reordered packet being
			// handled by state-insensitive code.
			return;
		}

		if let Some((loss_time, _)) = self.loss_time_and_space(path) {
			// Time threshold loss detection.
			self.paths[path].timers.set(PathTimer::LossDetection, loss_time);
			return;
		}

		if self.paths[path].data.anti_amplification_blocked(1) {
			// We wouldn't be able to send anything, so don't bother.
			self.paths[path].timers.stop(PathTimer::LossDetection);
			return;
		}

		if self.paths[path].data.in_flight.ack_eliciting == 0 && self.peer_completed_address_validation() {
			// There is nothing to detect lost, so no timer is set. However, the client needs to arm
			// the timer if the server might be blocked by the anti-amplification limit.
			self.paths[path].timers.stop(PathTimer::LossDetection);
			return;
		}

		// Determine which PN space to arm PTO for.
		// Calculate PTO duration
		if let Some((timeout, _)) = self.pto_time_and_space(now, path) {
			self.paths[path].timers.set(PathTimer::LossDetection, timeout);
		} else {
			self.paths[path].timers.stop(PathTimer::LossDetection);
		}
	}

	/// Probe Timeout
	fn pto(&self, path: R::Path, space: SpaceId) -> Duration {
		self.paths[path].data.rtt.pto_base() + self.pto_ack_delay(space)
	}

	/// How long `path` gets to validate: three probe timeouts (RFC 9000 section 8.2.4), floored
	/// while it has no RTT sample ([`RttEstimator::validation_pto_base`])
	fn validation_window(&self, path: R::Path) -> Duration {
		3 * (self.paths[path].data.rtt.validation_pto_base() + self.pto_ack_delay(SpaceId::Data))
	}

	/// The longest probe timeout of the open paths, which a deadline that is the connection's
	/// takes, as packets in flight on the slowest path still count (RFC 10069 sections 2.5 and
	/// 2.6); on one path, that path's
	///
	/// An abandoned path counts only for its own drain (`Conn::abandon`): it carries nothing more,
	/// and one waiting on the peer's PATH_ABANDON keeps its last RTT for as long as it waits.
	fn max_pto(&self, space: SpaceId) -> Duration {
		let base = self.paths.fold(Duration::ZERO, |max, p| match p.is_open() {
			true => max.max(p.data.rtt.pto_base()),
			false => max,
		});
		base + self.pto_ack_delay(space)
	}

	/// What a probe timeout in `space` allows the peer to delay its acknowledgements
	fn pto_ack_delay(&self, space: SpaceId) -> Duration {
		match space {
			SpaceId::Initial | SpaceId::Handshake => Duration::ZERO,
			SpaceId::Data => self.ack_frequency.max_ack_delay_for_pto(),
		}
	}

	fn on_packet_authenticated(
		&mut self,
		time: PacketTime,
		path: R::Path,
		space_id: SpaceId,
		ecn: Option<EcnCodepoint>,
		packet: Option<u64>,
		spin: bool,
	) {
		let now = time.now;
		// Only a protected packet is the peer's word: anyone on the path can send a Retry or a
		// Version Negotiation packet.
		if packet.is_some() {
			self.liveness.heard = self.liveness.heard.max(now);
			self.paths[path].route.on_heard(now);
			if self.liveness.is_stale()
				&& let Some(interval) = self.stale_interval()
				&& self.liveness.on_heard(now, interval)
			{
				debug!("peer is live again");
				self.streams.waits.wake_stale();
				self.arm_stale();
			}
			// Only a packet on the path itself keeps it from idling out
			if let Some(conn) = R::many(self) {
				conn.reset_path_idle(now, R::id(path));
			}
		}
		let Some(packet) = packet else {
			return;
		};
		self.reset_idle_timeout(now, space_id);
		self.permit_idle_reset = true;
		// ECN counts are kept per packet number space (RFC 9000 section 13.4.1), which a Retry or
		// Version Negotiation packet has none of, and, unprotected, could come from anyone
		self.paths[path].receiving_ecn |= ecn.is_some();
		if let Some(x) = ecn {
			self.paths[path].spaces[space_id].ecn_counters += x;
		}
		if self.side.is_server() && self.spaces[SpaceId::Initial].crypto.is_some() && space_id == SpaceId::Handshake {
			// A server stops sending and processing Initial packets when it receives its first Handshake packet.
			self.discard_space(now, SpaceId::Initial);
		}
		let p = &mut self.paths[path];
		let space = &mut p.spaces[space_id];
		// The ACK Delay field measures from arrival, so event-loop lag isn't folded into the peer's RTT
		space
			.pending_acks
			.insert_one(packet, self.arrival.unwrap_or(time.received));
		if space_id == SpaceId::Data
			&& let (Some(log), Some(arrival)) = (&mut self.receive_timestamps, self.arrival)
		{
			log.received(packet, arrival, usize::from(p.data.current_mtu()));
		}
		if packet >= space.rx_packet {
			space.rx_packet = packet;
			// Update outgoing spin bit, inverting iff we're the client
			p.spin = self.side.is_client() ^ spin;
		}

		self.qlog.emit_packet_received(packet, space_id, now, self.orig_rem_cid);
	}

	fn reset_idle_timeout(&mut self, now: Instant, space: SpaceId) {
		let timeout = match self.state.phase() {
			// This end's own bound, taken as configured
			Phase::Handshake(_) => Some(self.config.handshake_timeout),
			// At least three probe timeouts, so a lost probe can be repaired (RFC 9000 section 10.1)
			Phase::Established => self
				.idle_timeout
				.map(|timeout| cmp::max(timeout, 3 * self.max_pto(space))),
			Phase::Closed { .. } | Phase::Draining { .. } | Phase::Drained => None,
		};
		// A deadline too far out to represent never fires.
		let deadline = timeout.and_then(|timeout| now.checked_add(timeout));
		match deadline {
			Some(deadline) => self.timers.set(Timer::Idle, deadline),
			None => self.timers.stop(Timer::Idle),
		}
	}

	/// An ACK of `path` proved the peer heard us at `heard_us` or later. Count only flight left after
	/// this ACK's loss detection, on the current data path.
	fn on_ack_progress(&mut self, now: Instant, path: R::Path, heard_us: Instant) {
		let data_path = R::data_path(self);
		let p = &self.paths[data_path];
		let remaining = p.data.in_flight.ack_eliciting > 0 && p.spaces[SpaceId::Data].has_in_flight();
		if self
			.liveness
			.on_ack_progress(now, heard_us, R::id(path) == R::id(data_path), remaining)
		{
			self.streams.waits.wake_stale();
		}
		self.arm_keep_alive(Some(path));
	}

	/// Whether an ACK about to go out should ask for one back, see [`keep_alive::Liveness::wants_proof`]
	///
	/// Out of line, as `transmit_on` runs for every packet but asks only for one that is all ACKs.
	#[inline(never)]
	fn wants_proof(&self, now: Instant) -> bool {
		self.probe_interval()
			.is_some_and(|interval| self.liveness.wants_proof(now, interval))
	}

	/// The interval to probe an unheard peer at, once established: the configured
	/// [`Limits::ping_interval`] if it is shorter than the effective idle timeout, else one
	/// derived from that timeout (see [`transport::ping_interval`])
	///
	/// The peer can only shorten it: never longer than [`Self::stale_interval`], or a healthy idle
	/// peer would turn stale before its probe.
	fn probe_interval(&self) -> Option<Duration> {
		let interval = self.interval_within(self.idle_timeout)?;
		match self.config.idle_timeout {
			// The negotiated timeout is no longer than ours, so neither is the interval
			Some(_) => Some(interval),
			None => self.stale_interval().map(|stale| interval.min(stale)),
		}
	}

	/// The interval the peer turns stale after twice of, once established: what
	/// [`Self::probe_interval`] would be if the peer advertised no idle timeout
	///
	/// A peer advertising a short one is probed sooner, but doesn't decide when it counts as stale.
	fn stale_interval(&self) -> Option<Duration> {
		self.interval_within(self.config.idle_timeout)
	}

	/// The interval to probe at under `idle_timeout`
	fn interval_within(&self, idle_timeout: Option<Duration>) -> Option<Duration> {
		match self.state.phase() {
			Phase::Established => {
				// The deadline the idle timer keeps (see `reset_idle_timeout`), never under three
				// probe timeouts, so a peer advertising a tiny idle timeout can't set the probe rate.
				// Our PTO counts the peer's max_ack_delay while its idle timer counts ours, so a peer
				// pairing a tiny idle timeout with a far larger max_ack_delay can time out between our
				// probes. Left as is: only a peer that sends nothing itself is hit, it closes only its own
				// connection, and RFC 9000 section 10.1.2 leaves keep-alive to the end that wants it.
				let idle_timeout = idle_timeout.map(|timeout| cmp::max(timeout, 3 * self.max_pto(SpaceId::Data)));
				Some(transport::ping_interval(self.ping_interval, idle_timeout))
			}
			_ => None,
		}
	}

	/// When `path` is next due a probe: once the peer has been unheard on it for the jittered
	/// interval or, on the data path, once [`keep_alive::Liveness::outbound_due`] says so, and no
	/// sooner than the jittered interval after the last ack-eliciting send
	///
	/// `None` for a deadline too far out to represent, which never fires.
	fn keep_alive_due(&self, path: R::Path, interval: Duration) -> Option<Instant> {
		let after = self.keep_alive_jitter.probe_after(interval);
		let p = &self.paths[path];
		let mut due = p.route.heard(self.liveness.heard).checked_add(after)?;
		if R::id(path) == R::id(R::data_path(self))
			&& let Some(outbound) = self.liveness.outbound_due(interval)
		{
			due = due.min(outbound);
		}
		match p.spaces[SpaceId::Data].time_of_last_ack_eliciting_packet {
			Some(sent) => Some(due.max(sent.checked_add(after)?)),
			None => Some(due),
		}
	}

	/// Arm the probe timer of `path`, or of every path when `None`, and the connection's stale timer
	///
	/// Called when ACK progress or the probe interval changes them. Packets heard or sent since only
	/// put the deadlines off, so neither pays for a timer: each is checked again when it fires, which
	/// is also when a path that took over the data picks up the probe it now owes.
	fn arm_keep_alive(&mut self, path: Option<R::Path>) {
		let Some(interval) = self.probe_interval() else {
			self.paths.for_each_mut(|p| p.timers.stop(PathTimer::KeepAlive));
			self.timers.stop(Timer::Stale);
			return;
		};
		let arm = |conn: &mut Self, path| {
			if path != R::ZERO && !conn.sends_on(path) {
				return;
			}
			let due = conn.keep_alive_due(path, interval);
			let p = &mut conn.paths[path];
			match due.filter(|_| p.is_open()) {
				Some(at) => p.timers.set(PathTimer::KeepAlive, at),
				None => p.timers.stop(PathTimer::KeepAlive),
			}
		};
		match path {
			Some(path) => arm(self, path),
			None => {
				let mut next = Some(self.paths.lowest());
				while let Some(path) = next {
					arm(self, path);
					next = self.paths.after(path);
				}
			}
		}
		self.arm_stale();
	}

	fn arm_stale(&mut self) {
		let deadline = self
			.stale_interval()
			.and_then(|interval| self.liveness.stale_deadline(interval));
		match deadline {
			Some(at) => self.timers.set(Timer::Stale, at),
			_ => self.timers.stop(Timer::Stale),
		}
	}

	/// Probe `path` if it is due by now ([`Self::keep_alive_due`]), then check again when it next is
	///
	/// Even a capped PTO can exceed the probe interval on a long path. Keep probing at the
	/// requested interval when the congestion window is full or nothing is in flight.
	fn probe(&mut self, now: Instant, path: R::Path) {
		let Some(interval) = self.probe_interval() else {
			return;
		};
		let mut due = self.keep_alive_due(path, interval);
		if due.is_some_and(|at| at <= now) {
			trace!("queueing keep-alive probe");
			// See `send_keep_alive_probe` for why it skips the congestion window and pacer.
			self.paths[path].keep_alive_probe = true;
			due = now.checked_add(self.keep_alive_jitter.probe_after(interval));
		}
		if let Some(at) = due {
			self.paths[path].timers.set(PathTimer::KeepAlive, at);
		}
	}

	/// Send the PING probe [`Self::probe`] or a probe timeout at its backoff cap queued, ahead of
	/// anything the congestion window or pacer holds back
	///
	/// A dead path leaves the window full of packets nothing acknowledges, and the handshake's
	/// backed-off PTO can fall past the idle timeout, so the probe skips both, as a PTO's probe
	/// skips the window; the send rate cap, a local policy rather than the path's, still holds it.
	/// It carries a PING and, when negotiated, IMMEDIATE_ACK. Without stream data it adds only a
	/// few dozen bytes per probe until the idle timeout closes the connection. Probes stay tracked
	/// so an outage's losses count toward persistent congestion, but only the latest
	/// [`MAX_TRACKED_PROBES`]: nothing would ever remove them from a peer that keeps talking
	/// without acknowledging. An ACK of a forgotten one still proves the peer heard.
	fn send_keep_alive_probe(&mut self, now: Instant, path: R::Path, buf: &mut Vec<u8>) -> Option<Transmit> {
		if !self.paths[path].keep_alive_probe || self.spaces.data.crypto.is_none() {
			return None;
		}
		// A path not yet validated gets its probe once it can afford one.
		if self.paths[path]
			.data
			.anti_amplification_blocked(u64::from(self.config.min_mtu))
		{
			return None;
		}
		let dst_cid = self.cids[path].remote.as_ref()?.active();
		// The send rate cap holds it as it holds a PTO's probe: the cap refills with time, so the
		// probe only waits.
		if let Some(at) = self
			.send_rate
			.as_mut()
			.and_then(|cap| cap.delay(now, KEEP_ALIVE_PROBE_SIZE))
		{
			self.timers.set(Timer::KeepAliveProbe, at);
			return None;
		}
		self.paths[path].keep_alive_probe = false;
		// Another path's probe the cap held back still waits on the timer
		if !self.paths.fold(false, |held, p| held || p.keep_alive_probe) {
			self.timers.stop(Timer::KeepAliveProbe);
		}
		let p = &mut self.paths[path];
		if p.keep_alive_probes_sent.len() >= MAX_TRACKED_PROBES
			&& let Some(old) = p.keep_alive_probes_sent.pop_front()
			&& let Some(packet) = p.spaces[SpaceId::Data].sent_packets.remove(old)
		{
			p.remove_in_flight(&packet);
		}

		let buf_capacity = usize::from(self.paths[path].data.current_mtu());
		buf.reserve(buf_capacity);
		let builder = PacketBuilder::new(now, path, SpaceId::Data, dst_cid, buf, buf_capacity, 0, true, self)?;
		trace!("sending keep-alive probe");
		buf.write(frame::FrameType::PING);
		self.stats.frame_tx.ping += 1;
		// The peer's ACK delay can outlast the interval until we would mark it stale.
		if self.peer_supports_ack_frequency() {
			buf.write(frame::FrameType::IMMEDIATE_ACK);
			self.stats.frame_tx.immediate_ack += 1;
		}
		self.paths[path].keep_alive_probes_sent.push_back(builder.exact_number);
		builder.finish_and_track(
			now,
			self,
			Some(SentFrames {
				non_retransmits: true,
				..SentFrames::default()
			}),
			buf,
		);
		self.paths[path].data.total_sent = self.paths[path].data.total_sent.saturating_add(buf.len() as u64);
		self.stats.udp_tx.on_sent(1, buf.len());
		Some(Transmit {
			remote: self.paths[path].data.remote,
			size: buf.len(),
			ecn: self.paths[path].data.sending_ecn.then_some(EcnCodepoint::Ect0),
			segment_size: None,
			local_ip: R::local(self, path),
		})
	}

	/// Arm the CID retirement timer for the path whose CIDs expire first, or stop it while none can
	///
	/// An abandoned path's own CIDs stay routed until it is freed, but no longer rotate.
	fn reset_cid_retirement(&mut self) {
		let paths = &self.paths;
		let next = self
			.cids
			.iter_mut()
			.filter(|&(path, _)| paths.get(path).is_none_or(Path::is_open))
			.filter_map(|(_, cids)| cids.local.next_timeout())
			.min();
		match next {
			Some(at) => self.timers.set(Timer::PushNewCid, at),
			None => self.timers.stop(Timer::PushNewCid),
		}
	}

	pub(crate) fn handle_first_packet(
		&mut self,
		now: Instant,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		packet_number: u64,
		packet: InitialPacket,
		remaining: Option<BytesMut>,
	) -> Result<Option<Promote>, Error> {
		let span = trace_span!("first recv");
		let _guard = span.enter();
		debug_assert!(self.side.is_server());
		// The endpoint already decrypted the payload, which cost it the AEAD tag the client sent
		let tag_len = self.spaces[SpaceId::Initial]
			.crypto
			.as_ref()
			.unwrap()
			.packet
			.remote
			.tag_len();
		let len = packet.header_data.len() + packet.payload.len() + tag_len;
		// The handshake runs on path 0
		let path = R::ZERO;
		self.paths[path].data.total_recvd = len as u64;

		self.state
			.handshake_mut()
			.expect("first packet must be delivered in Handshake state")
			.expected_token = packet.header.token.clone();

		self.on_packet_authenticated(
			PacketTime::live(now),
			path,
			SpaceId::Initial,
			ecn,
			Some(packet_number),
			false,
		);

		self.process_decrypted_packet(
			PacketTime::live(now),
			path,
			remote,
			R::local(self, path),
			Some(packet_number),
			packet.into(),
		)?;
		// The first packet can already close the connection, as a client's close sent before
		// its first flight reached us, which needs the bookkeeping of any other packet.
		self.finish_packet(now, path, remote, Ok(()), false);
		// A packet coalesced behind may complete the handshake, as a peer's Finished can, which
		// moves the connection with the rest of the datagram. The path took this datagram's
		// address, so all of it counts.
		if let Some(data) = remaining
			&& let Some(rest) = self.handle_coalesced(now, path, remote, R::local(self, path), ecn, data, true)
		{
			return Ok(Some(Promote {
				now,
				arrival: None,
				remote,
				local_ip: R::local(self, path),
				ecn,
				rest,
				was_anti_amplification_blocked: false,
			}));
		}

		let p = &mut self.paths[path];
		self.qlog
			.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_rem_cid);

		Ok(None)
	}

	fn read_crypto(&mut self, space: SpaceId, crypto: &frame::Crypto) -> Result<(), TransportError> {
		let expected = if !self.state.is_handshake() {
			SpaceId::Data
		} else if self.highest_space == SpaceId::Initial {
			SpaceId::Initial
		} else {
			// On the server, self.highest_space can be Data after receiving the client's first
			// flight, but we expect Handshake CRYPTO until the handshake is complete.
			SpaceId::Handshake
		};
		// Handshake keys follow Initial keys, and 1-RTT payloads wait for the handshake,
		// so CRYPTO data cannot arrive from a later-than-expected space.
		debug_assert!(space <= expected, "received out-of-order CRYPTO data");

		let end = crypto.offset + crypto.data.len() as u64;
		if space < expected && end > self.spaces[space].crypto_stream.bytes_read() {
			debug!("received new {:?} CRYPTO data when expecting {:?}", space, expected);
			return Err(TransportError::PROTOCOL_VIOLATION(
				"new data at unexpected encryption level",
			));
		}

		let space_id = space;
		// A freed space reads as empty, so only empty CRYPTO data passed the check above
		let Some(space) = self.spaces.get_mut(space) else {
			return Ok(());
		};
		let max = end.saturating_sub(space.crypto_stream.bytes_read());
		if max > self.config.crypto_buffer_size as u64 {
			return Err(TransportError::CRYPTO_BUFFER_EXCEEDED(""));
		}

		space.crypto_stream.insert(crypto.offset, &crypto.data);

		while let Some(chunk) = space.crypto_stream.read(usize::MAX) {
			trace!("consumed {} CRYPTO bytes", chunk.len());
			if self.crypto.read_handshake(space_id, &chunk)? {
				self.streams.waits.handshake_data();
			}
		}

		Ok(())
	}

	fn write_crypto(&mut self) {
		loop {
			let space = self.highest_space;
			let mut outgoing = Vec::new();
			if let Some(crypto) = self.crypto.write_handshake(&mut outgoing) {
				match space {
					SpaceId::Initial => {
						self.upgrade_crypto(SpaceId::Handshake, crypto);
					}
					SpaceId::Handshake => {
						self.upgrade_crypto(SpaceId::Data, crypto);
					}
					_ => unreachable!("got updated secrets during 1-RTT"),
				}
			}
			if outgoing.is_empty() {
				if space == self.highest_space {
					break;
				} else {
					// Keys updated, check for more data to send
					continue;
				}
			}
			let offset = self.spaces[space].crypto_offset;
			let outgoing = Bytes::from(outgoing);
			if let Some(state) = self.state.handshake_mut()
				&& space == SpaceId::Initial
				&& offset == 0
				&& self.side.is_client()
			{
				state.client_hello = Some(outgoing.clone());
			}
			trace!("wrote {} {:?} CRYPTO bytes", outgoing.len(), space);
			// TLS writes only at a level whose keys it just gave, which no discard has freed
			if let Some(packets) = self.spaces.get_mut(space) {
				packets.crypto_offset += outgoing.len() as u64;
				packets
					.pending
					.crypto
					.push_back(frame::Crypto { offset, data: outgoing });
			}
		}
	}

	/// Switch to stronger cryptography during handshake
	fn upgrade_crypto(&mut self, space: SpaceId, crypto: Keys) {
		debug_assert!(
			self.spaces[space].crypto.is_none(),
			"already reached packet space {space:?}"
		);
		trace!("{:?} keys ready", space);
		if space == SpaceId::Data {
			// Precompute the first key update
			self.next_crypto = Some(self.crypto.next_1rtt_keys().expect("handshake should be complete"));
		}

		// Keys arrive for a level before it can be discarded
		if let Some(packets) = self.spaces.get_mut(space) {
			packets.crypto = Some(crypto);
		}
		debug_assert!(space as usize > self.highest_space as usize);
		self.highest_space = space;
	}

	fn discard_space(&mut self, now: Instant, space_id: SpaceId) {
		debug_assert!(space_id != SpaceId::Data);
		trace!("discarding {:?} keys", space_id);
		if space_id == SpaceId::Initial {
			// No longer needed
			if let ConnectionSide::Client { token, .. } = &mut self.side {
				*token = Bytes::new();
			}
		}
		if let Some(packets) = self.spaces.get_mut(space_id) {
			packets.discard();
		}
		// Only path 0 ran the handshake
		let path = R::ZERO;
		let p = &mut self.paths[path];
		let sent_packets = p.spaces[space_id].discard();
		for packet in sent_packets.into_values() {
			p.remove_in_flight(&packet);
		}
		// Once the handshake is confirmed, which discards its keys after the Initial ones, the path
		// keeps only its 1-RTT space. A Retry discards the Initial keys alone, and starts again.
		if space_id == SpaceId::Handshake && self.spaces[SpaceId::Initial].crypto.is_none() {
			self.spaces.end_handshake();
			p.spaces.end_handshake();
		}
		// Discarding keys is progress, so the backoff from probing the old space
		// must not delay the next one (RFC 9002 A.11). A client never resets it on
		// an Initial ACK, so this is where its handshake backoff ends.
		p.pto_count = 0;
		self.set_loss_detection_timer(now, path);
		// Paths besides path 0 may send once the handshake is confirmed, and carry data, as path 0
		// answers again: its backoff just ended
		if space_id == SpaceId::Handshake
			&& let Some(conn) = R::many(self)
		{
			conn.route.others_owe = true;
			conn.on_path_up(now, PathId::ZERO);
		}
	}

	/// Handle the packets coalesced after a datagram's first, returning what follows the one that
	/// completed the handshake having negotiated multipath, which the many-path route handles
	///
	/// `credited` is whether the datagram's bytes count toward the path's anti-amplification
	/// limit: whether it came from the path's address, after any migration its first packet made,
	/// while the path still has a limit.
	#[expect(
		clippy::too_many_arguments,
		reason = "the datagram metadata is passed unchanged to each coalesced packet"
	)]
	fn handle_coalesced(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		data: BytesMut,
		credited: bool,
	) -> Option<Option<BytesMut>> {
		if credited {
			self.paths[path].data.total_recvd = self.paths[path].data.total_recvd.saturating_add(data.len() as u64);
		}
		let mut remaining = Some(data);
		while let Some(data) = remaining {
			match PartialDecode::new(
				data,
				&FixedLengthConnectionIdParser::new(self.cid_len()),
				self.grease_quic_bit,
			) {
				Ok((partial_decode, rest)) => {
					remaining = rest;
					if let Step::Promote = self.handle_decode(now, path, remote, local_ip, ecn, partial_decode) {
						// What follows counts once the new route reads it
						if credited && let Some(tail) = &remaining {
							let data = &mut self.paths[path].data;
							data.total_recvd = data.total_recvd.saturating_sub(tail.len() as u64);
						}
						return Some(remaining);
					}
				}
				Err(e) => {
					trace!("malformed header: {}", e);
					return None;
				}
			}
		}
		None
	}

	fn handle_decode(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		mut partial_decode: PartialDecode,
	) -> Step {
		// Keep established traffic on the direct path (wire_decode).
		if !self.state.is_handshake() || !self.side.is_client() {
			return self.handle_packet(PacketTime::live(now), path, remote, local_ip, ecn, partial_decode);
		}
		if partial_decode.space().is_some_and(|space| space > self.highest_space) {
			// The ServerHello may be lost instead of delayed, even when the buffer is full.
			if self.highest_space == SpaceId::Initial {
				self.recover_crypto_early(now, path, Missing::Theirs);
			}
			if self.undecryptable.len() < MAX_UNDECRYPTABLE_PACKETS {
				// The limit counts packets, so each holds only its own bytes
				partial_decode.detach();
				self.undecryptable.push(UndecryptablePacket {
					received: now,
					arrival: self.arrival,
					path: R::id(path),
					remote,
					local_ip,
					ecn,
					packet: partial_decode,
				});
			}
			return Step::Next;
		}
		let step = self.handle_packet(PacketTime::live(now), path, remote, local_ip, ecn, partial_decode);
		if matches!(step, Step::Next) && !self.undecryptable.is_empty() {
			return self.replay_undecryptable(now);
		}
		step
	}

	fn handle_packet(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		partial_decode: PartialDecode,
	) -> Step {
		let Some(packet_crypto::UnprotectHeaderResult {
			packet,
			stateless_reset,
		}) = packet_crypto::unprotect_header(partial_decode, &self.spaces, self.path_reset_token(path))
		else {
			return Step::Next;
		};
		let now = time.now;
		self.stats.udp_rx.ios += 1;
		if let Some(packet) = &packet {
			trace!(
				"got {:?} packet ({} bytes) from {} using id {}",
				packet.header.space(),
				packet.payload.len() + packet.header_data.len(),
				remote,
				packet.header.dst_cid(),
			);
		}

		if self.is_handshaking() && remote != self.paths[path].data.remote {
			debug!("discarding packet with unexpected remote during handshake");
			return Step::Next;
		}

		let handshaking = self.state.is_handshake();
		let was_closed = self.state.is_closed();
		if was_closed {
			if self.state.is_draining() {
				// The connection reads nothing more, but the peer's reset ends the draining period early
				if stateless_reset {
					self.drain();
				}
				return Step::Next;
			}
			// A closed connection reads and answers only protected packets (RFC 9000 section 10.2.1):
			// a Retry or a Version Negotiation packet carries no frames, its payload least of all a
			// peer's CONNECTION_CLOSE
			if !stateless_reset && packet.as_ref().is_some_and(|packet| !packet.header.is_protected()) {
				trace!("discarding unprotected packet on a closed connection");
				return Step::Next;
			}
		}

		let decrypted = match packet {
			None => Err(None),
			Some(mut packet) => self
				.decrypt_packet(now, path, &mut packet)
				.map(move |number| (packet, number)),
		};
		let result = match decrypted {
			_ if stateless_reset => {
				debug!("got stateless reset");
				Err(Error::Reset)
			}
			Err(Some(e)) => {
				debug!("illegal packet: {}", e);
				// A closed connection answers only the packets it accepts
				if was_closed {
					return Step::Next;
				}
				Err(e.into())
			}
			Err(None) => {
				debug!("failed to authenticate packet");
				self.authentication_failures += 1;
				let integrity_limit = self.spaces[self.highest_space]
					.crypto
					.as_ref()
					.unwrap()
					.packet
					.local
					.integrity_limit();
				if self.authentication_failures > integrity_limit {
					Err(TransportError::AEAD_LIMIT_REACHED("integrity limit violated").into())
				} else {
					return Step::Next;
				}
			}
			Ok((mut packet, number)) => {
				let span = match number {
					Some(pn) => trace_span!("recv", space = ?packet.header.space(), pn),
					None => trace_span!("recv", space = ?packet.header.space()),
				};
				let _guard = span.enter();

				// Before the packet's number is recorded or the handshake's timeout restarts, as a
				// discarded packet was not processed (RFC 9000 sections 10.1 and 12.3)
				if self.state.is_handshake() && self.is_foreign(&packet.header) {
					return Step::Next;
				}

				let is_duplicate = |n| self.paths[path].spaces[packet.header.space()].dedup.insert(n);
				if number.is_some_and(is_duplicate) {
					debug!("discarding possible duplicate packet");
					return Step::Next;
				} else if self.state.is_handshake() && packet.header.is_short() {
					// A server has 1-RTT keys before the handshake completes, but must not
					// process 1-RTT packets until it does (RFC 9001 section 5.7). A client's
					// first 1-RTT packets, such as a request sent right after its Finished, can
					// overtake the Finished, so keep a few instead of making the client wait for
					// a retransmission.
					if let Some(number) = number
						&& self.early_1rtt.len() < MAX_EARLY_1RTT_PACKETS
					{
						trace!("buffering short packet during handshake");
						// The client sent this after its Finished, which we lack, so it already
						// holds our whole flight
						if self.side.is_server() {
							self.recover_crypto_early(now, path, Missing::Theirs);
						}
						// The limit counts packets, so each holds only its own bytes. Not
						// `Bytes::copy_from_slice`, whose second caller here would move it out of
						// line for every received DATAGRAM frame.
						packet.header_data = packet.header_data.to_vec().into();
						packet.payload = BytesMut::from(&packet.payload[..]);
						self.early_1rtt.push(EarlyPacket {
							received: time.received,
							arrival: self.arrival,
							remote,
							local_ip,
							ecn,
							number,
							packet,
						});
					} else {
						trace!("dropping short packet during handshake");
					}
					return Step::Next;
				} else {
					self.process_authenticated_packet(time, path, remote, local_ip, ecn, number, packet)
				}
			}
		};

		self.finish_packet(now, path, remote, result, was_closed);

		// The handshake completed on this packet, which is authenticated: the one place a
		// connection becomes established
		if handshaking && !self.state.is_handshake() {
			if self.state.is_established() && self.negotiated_multipath() {
				match R::many(self) {
					// The rest waits for the many-path route, so this one never sees a multipath frame
					None => return Step::Promote,
					Some(conn) => conn.start_multipath(now),
				}
			}
			self.replay_early_1rtt(now);
		}
		Step::Next
	}

	/// Whether a handshake packet names another token or source connection ID than the peer's first
	/// ones, and so is discarded: Initial packets can be spoofed, so it doesn't end the connection
	#[cold]
	#[inline(never)]
	fn is_foreign(&self, header: &Header) -> bool {
		let Phase::Handshake(state) = self.state.phase() else {
			return false;
		};
		let src_cid = match header {
			Header::Initial(InitialHeader { src_cid, token, .. }) => {
				// Clients must send the same retry token in every Initial
				if self.side.is_server() && token != &state.expected_token {
					debug!("discarding Initial with invalid retry token");
					return true;
				}
				src_cid
			}
			Header::Long {
				ty: LongType::Handshake,
				src_cid,
				..
			} => src_cid,
			_ => return false,
		};
		// The server's first Initial is what sets the connection ID the rest are held to
		if state.rem_cid_set && *src_cid != self.rem_handshake_cid {
			debug!(
				"discarding packet with mismatched remote CID: {} != {}",
				self.rem_handshake_cid, src_cid
			);
			return true;
		}
		false
	}

	/// Recheck from the front after each packet since a Handshake can unlock an earlier 1-RTT.
	#[cold]
	fn replay_undecryptable(&mut self, now: Instant) -> Step {
		while !self.state.is_closed() {
			let Some(index) = self
				.undecryptable
				.iter()
				.position(|early| early.packet.space() <= Some(self.highest_space))
			else {
				break;
			};
			let early = self.undecryptable.remove(index);
			let path = R::path(early.path).expect("the handshake path exists on both routes");
			let arrival = mem::replace(&mut self.arrival, early.arrival);
			let time = PacketTime {
				now,
				received: early.received,
			};
			let step = self.handle_packet(time, path, early.remote, early.local_ip, early.ecn, early.packet);
			self.arrival = arrival;
			if let Step::Promote = step {
				// resume drains the rest after the route changes.
				return Step::Promote;
			}
		}
		if self.state.is_closed() || self.undecryptable.is_empty() {
			self.undecryptable = Vec::new();
		}
		Step::Next
	}

	/// Process the 1-RTT packets that arrived during the handshake, in order, now it is over
	fn replay_early_1rtt(&mut self, now: Instant) {
		for early in mem::take(&mut self.early_1rtt) {
			if self.state.is_closed() {
				break;
			}
			let _guard = trace_span!("recv", space = ?SpaceId::Data, pn = early.number).entered();
			trace!("processing short packet buffered during handshake");
			let was_closed = self.state.is_closed();
			// Only path 0 runs during the handshake
			let arrival = mem::replace(&mut self.arrival, early.arrival);
			let result = self.process_authenticated_packet(
				PacketTime {
					now,
					received: early.received,
				},
				R::ZERO,
				early.remote,
				early.local_ip,
				early.ecn,
				Some(early.number),
				early.packet,
			);
			self.arrival = arrival;
			self.finish_packet(now, R::ZERO, early.remote, result, was_closed);
		}
	}

	/// Whether both ends set a path limit, so the connection runs the many-path route once the
	/// handshake completes
	fn negotiated_multipath(&self) -> bool {
		self.config.max_paths.is_some() && self.peer_params.initial_max_path_id.is_some()
	}

	/// Whether RFC 10069's frames decode, which they do once the extension started
	#[inline(always)]
	fn multipath_frames(&self) -> bool {
		R::many_ref(self).is_some_and(|conn| conn.route.multipath.is_some())
	}

	/// The path a frame names, which only decodes on the many-path route: any path ID this end
	/// allows, held or not, which the frame's handler checks
	fn path_named(&self, id: VarInt) -> Result<R::Path, TransportError> {
		let conn = R::many_ref(self).ok_or(TransportError::PROTOCOL_VIOLATION("multipath frame without multipath"))?;
		Ok(R::path(conn.frame_path(id)?).expect("the many-path route names every path"))
	}

	/// The connection a multipath frame arrived on, which only decodes on the many-path route
	fn multipath_conn(conn: Option<&mut Conn<Many>>) -> Result<&mut Conn<Many>, TransportError> {
		conn.ok_or(TransportError::PROTOCOL_VIOLATION("multipath frame without multipath"))
	}

	/// Handle what a datagram held past the packet that completed the handshake, now the
	/// connection moved to this route, finishing as [`Self::handle_datagram`] would have
	pub(crate) fn resume(&mut self, promote: Promote) {
		let Promote {
			now,
			arrival,
			remote,
			local_ip,
			ecn,
			rest,
			was_anti_amplification_blocked,
		} = promote;
		// Only packets coalesced with the Finished share its arrival
		self.arrival = arrival;
		self.replay_early_1rtt(now);
		let step = self.replay_undecryptable(now);
		debug_assert!(matches!(step, Step::Next));
		if let Some(data) = rest {
			// The packet that completed the handshake came from path 0's address, as the
			// handshake accepts no other
			let promoted = self.handle_coalesced(now, R::ZERO, remote, local_ip, ecn, data, true);
			debug_assert!(promoted.is_none(), "the handshake completes once");
		}
		self.arrival = None;
		self.end_datagram(now, R::ZERO, was_anti_amplification_blocked);
	}

	/// Process a packet that has been decrypted and authenticated
	#[expect(
		clippy::too_many_arguments,
		reason = "the datagram metadata is passed unchanged to authenticated processing"
	)]
	fn process_authenticated_packet(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		ecn: Option<EcnCodepoint>,
		number: Option<u64>,
		packet: Packet,
	) -> Result<(), Error> {
		let now = time.now;
		if !self.state.is_closed() {
			let spin = match packet.header {
				Header::Short { spin, .. } => spin,
				_ => false,
			};
			self.on_packet_authenticated(time, path, packet.header.space(), ecn, number, spin);
		}
		let marked = ecn.is_some_and(EcnCodepoint::is_ce) && packet.header.space() == SpaceId::Data;
		let result = self.process_decrypted_packet(time, path, remote, local_ip, number, packet);
		if marked {
			self.on_ce_mark(path);
		}
		// Only a protected packet is the peer's word: anyone on the path can send a Retry or a
		// Version Negotiation packet. One from another address, such as a probe of a new path,
		// says nothing of the active one.
		if number.is_some() && remote == self.paths[path].data.remote {
			let silent = self.state.is_closed() || !self.paths[path].is_open();
			self.paths[path].on_heard(now, silent);
		}
		result
	}

	/// Report a CE mark on a 1-RTT packet of `path` at once, but only while a packet that asked for
	/// an ACK waits for one: no ACK answers a packet that asked for none (RFC 9000 section 13.2.1)
	///
	/// The handshake's spaces acknowledge every packet that asks at once, marked or not. Out of
	/// line, as marks are rare.
	#[cold]
	#[inline(never)]
	fn on_ce_mark(&mut self, path: R::Path) {
		let acks = &mut self.paths[path].spaces[SpaceId::Data].pending_acks;
		if acks.heard_since_sent() {
			acks.set_immediate_ack_required();
		}
	}

	/// Apply the state transitions that follow processing a packet
	#[inline(always)]
	fn finish_packet(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		result: Result<(), Error>,
		was_closed: bool,
	) {
		// Almost every packet leaves the connection open, which keeps the rest out of line
		if result.is_err() || self.state.is_closed() {
			self.finish_closing(now, path, remote, result, was_closed);
		}
	}

	/// [`Self::finish_packet`] for one that closes the connection, or arrived on a closed one
	#[cold]
	#[inline(never)]
	fn finish_closing(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		result: Result<(), Error>,
		was_closed: bool,
	) {
		// State transitions for error cases
		if let Err(conn_err) = result {
			self.lose(conn_err.clone());
			match conn_err {
				Error::ApplicationClosed(reason) => self.state.close(reason, false),
				Error::ConnectionClosed(reason) => self.state.close(reason, false),
				Error::Reset
				| Error::TransportError(TransportError {
					code: TransportErrorCode::AEAD_LIMIT_REACHED,
					..
				}) => self.drain(),
				Error::TimedOut | Error::HandshakeTimeout => {
					unreachable!("timeouts aren't generated by packet processing");
				}
				Error::TransportError(err) => {
					debug!("closing connection due to transport error: {}", err);
					self.state.close(err, false);
				}
				Error::VersionMismatch => self.state.start_draining(false),
				Error::LocallyClosed { .. } => {
					unreachable!("LocallyClosed isn't generated by packet processing");
				}
				Error::CidsExhausted => {
					unreachable!("CidsExhausted isn't generated by packet processing");
				}
			}
		}

		if !was_closed {
			self.close_common();
			if !self.state.is_drained() {
				self.set_close_timer(now);
			}
		}
		if self.state.is_draining() {
			self.report_draining();
		}

		// Transmit CONNECTION_CLOSE if necessary
		let on_path = self.paths.get(path).is_some_and(|p| remote == p.data.remote);
		self.state.answer(on_path);
		// The close goes on the data path alone, which may be silent: the path this packet came
		// on is heard, so the close goes there
		if on_path
			&& self.state.owes_close()
			&& let Some(conn) = R::many(self)
		{
			conn.close_on(R::id(path));
		}
	}

	fn process_decrypted_packet(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		number: Option<u64>,
		packet: Packet,
	) -> Result<(), Error> {
		let now = time.now;
		if self.state.is_established() {
			match packet.header.space() {
				SpaceId::Data => self.process_payload(time, path, remote, local_ip, number.unwrap(), packet)?,
				_ if packet.header.has_frames() => self.process_early_payload(time, path, packet)?,
				_ => {
					trace!("discarding unexpected pre-handshake packet");
				}
			}
			return Ok(());
		}
		let Some(state) = self.state.handshake_mut() else {
			return self.process_closed_packet(packet);
		};
		// Whether a server Initial was processed or a Retry accepted. Packets the client discards
		// never count, or a forged Retry would make it ignore the genuine one.
		let processed_server_packet = state.rem_cid_set || self.retry_src_cid.is_some();

		match packet.header {
			Header::Retry { src_cid: rem_cid, .. } => {
				// Only servers send one, and nothing shows it came from the client, so it is discarded
				// as inconsistent with the connection's state (RFC 9000 section 5.2)
				if self.side.is_server() {
					trace!("discarding Retry sent to a server");
					return Ok(());
				}

				if processed_server_packet
                            || packet.payload.len() <= 16 // token + 16 byte tag
                            || !self.crypto.is_valid_retry(
                                self.cids[R::ZERO].remote().active(),
                                &packet.header_data,
                                &packet.payload,
                            )
                            || rem_cid == self.initial_dst_cid
				{
					trace!("discarding invalid Retry");
					// - After the client has received and processed an Initial or Retry
					//   packet from the server, it MUST discard any subsequent Retry
					//   packets that it receives.
					// - A client MUST discard a Retry packet with a zero-length Retry Token
					//   field.
					// - Clients MUST discard Retry packets that have a Retry Integrity Tag
					//   that cannot be validated
					return Ok(());
				}

				trace!("retrying with CID {}", rem_cid);
				let client_hello = state.client_hello.take().unwrap();
				// The server answered, which restarts the handshake's timeout, and so does the
				// Initial that answers it (RFC 9000 section 10.1). A connection takes one Retry.
				self.reset_idle_timeout(now, SpaceId::Initial);
				self.permit_idle_reset = true;
				self.retry_src_cid = Some(rem_cid);
				self.cids[R::ZERO].remote_mut().update_initial_cid(rem_cid);
				self.rem_handshake_cid = rem_cid;

				// Only path 0 runs the handshake
				if let Some(info) = self.paths[R::ZERO].spaces[SpaceId::Initial].sent_packets.remove(0)
					&& let Some(acked) = self.on_packet_acked(path, info, None)
				{
					let acked = [acked];
					let p = &mut self.paths[path];
					let mut event = congestion::Ack::new(now, &acked, p.data.in_flight.bytes, p.data.rtt.get());
					event.app_limited = p.app_limited;
					p.data.delivery.on_ack(&event);
					p.data.congestion.on_ack(event, &mut p.data.delivery);
				};

				self.discard_space(now, SpaceId::Initial); // Make sure we clean up after any retransmitted Initials
				// A Retry comes before any Handshake keys, so the handshake's spaces are still held
				let initial_keys = self.crypto.initial_keys(rem_cid, self.side.side());
				if let Some(initial) = self.spaces.get_mut(SpaceId::Initial) {
					*initial = PacketSpace {
						crypto: Some(initial_keys),
						crypto_offset: client_hello.len() as u64,
						pending: spaces::Retransmits {
							crypto: VecDeque::from([frame::Crypto {
								offset: 0,
								data: client_hello,
							}]),
							..spaces::Retransmits::default()
						},
						..PacketSpace::new()
					};
				}
				// Packet numbers keep counting up past the Retry
				let numbers = &mut self.paths[R::ZERO].spaces[SpaceId::Initial];
				*numbers = NumberSpace {
					next_packet_number: numbers.next_packet_number,
					..NumberSpace::new(now)
				};

				let token_len = packet.payload.len() - 16;
				let ConnectionSide::Client { token, .. } = &mut self.side else {
					unreachable!("we already short-circuited if we're server");
				};
				// Kept past the packet, so it holds only its own bytes
				*token = packet.payload[..token_len].to_vec().into();
				if let Some(state) = self.state.handshake_mut() {
					*state = state::Handshake {
						expected_token: Bytes::new(),
						rem_cid_set: false,
						client_hello: None,
						ack_heard: false,
					};
				}
				Ok(())
			}
			Header::Long {
				ty: LongType::Handshake,
				..
			} => {
				self.on_path_validated(path);

				self.process_early_payload(time, path, packet)?;
				if self.state.is_closed() {
					return Ok(());
				}

				if self.crypto.is_handshaking() {
					trace!("handshake ongoing");
					return Ok(());
				}

				if self.side.is_client() {
					// Client-only because server params were set from the client's Initial
					let params = self.crypto.transport_parameters()?.ok_or_else(|| {
						TransportError::new(
							TransportErrorCode::crypto(0x6d),
							"transport parameters missing".to_owned(),
						)
					})?;

					if let Some(token) = params.stateless_reset_token {
						self.endpoint_events.push_back(EndpointEventInner::ResetToken(
							PathId::ZERO,
							self.paths[path].data.remote,
							token,
						));
					}
					self.handle_peer_params(params)?;
					self.issue_first_cids(now);
				} else {
					// Server-only
					self.spaces.data.pending.handshake_done = true;
					self.discard_space(now, SpaceId::Handshake);
					self.crypto.confirmed();
					self.streams.waits.confirmed();
					trace!("handshake confirmed");
				}

				self.streams.waits.connected();
				self.state.establish();
				self.liveness = keep_alive::Liveness::new(now);
				self.report_address(path);
				// Swap the handshake idle timeout for the negotiated one.
				self.reset_idle_timeout(now, SpaceId::Data);
				self.arm_keep_alive(None);
				trace!("established");
				Ok(())
			}
			Header::Initial(InitialHeader { src_cid: rem_cid, .. }) => {
				if !state.rem_cid_set {
					trace!("switching remote CID to {}", rem_cid);
					self.cids[R::ZERO].remote_mut().update_initial_cid(rem_cid);
					self.rem_handshake_cid = rem_cid;
					self.orig_rem_cid = rem_cid;
					state.rem_cid_set = true;
				}

				let starting_space = self.highest_space;
				self.process_early_payload(time, path, packet)?;

				if self.side.is_server() && starting_space == SpaceId::Initial && self.highest_space != SpaceId::Initial
				{
					let params = self.crypto.transport_parameters()?.ok_or_else(|| {
						TransportError::new(
							TransportErrorCode::crypto(0x6d),
							"transport parameters missing".to_owned(),
						)
					})?;
					self.handle_peer_params(params)?;
					self.issue_first_cids(now);
				}
				Ok(())
			}
			Header::VersionNegotiate { src_cid, .. } => {
				// RFC 9000 6.2: discard once any other packet was processed
				if processed_server_packet {
					return Ok(());
				}
				// It answers our first Initial, whose destination connection ID it echoes as its
				// source (RFC 9000 section 17.2.1)
				if src_cid != self.initial_dst_cid {
					trace!("discarding Version Negotiation packet with mismatched source CID");
					return Ok(());
				}
				// RFC 8999 section 6: ignore an empty list or one with a truncated version
				let (versions, truncated) = packet.payload.as_chunks::<4>();
				if versions.is_empty() || !truncated.is_empty() {
					trace!("discarding Version Negotiation packet with a malformed version list");
					return Ok(());
				}
				if versions.contains(&self.version.wire().to_be_bytes()) {
					return Ok(());
				}
				debug!("remote doesn't support our version");
				Err(Error::VersionMismatch)
			}
			Header::Short { .. } => {
				unreachable!("short packets received during handshake are discarded in handle_packet")
			}
		}
	}

	#[cold]
	#[inline(never)]
	fn process_closed_packet(&mut self, packet: Packet) -> Result<(), Error> {
		let send_close = self.state.owes_close();
		for result in frame::Iter::new(packet.payload.freeze(), self.multipath_frames())? {
			let frame = match result {
				Ok(frame) => frame,
				Err(err) => {
					debug!("frame decoding error: {err:?}");
					continue;
				}
			};
			if let Frame::Padding = frame {
				continue;
			}
			self.stats.frame_rx.record(&frame);
			if let Some(conn) = R::many(self) {
				conn.route.frame_rx.record(&frame);
			}
			if let Frame::Close(_) = frame {
				trace!("draining");
				self.state.start_draining(send_close);
				break;
			}
		}
		Ok(())
	}

	/// Process an Initial or Handshake packet payload
	fn process_early_payload(&mut self, time: PacketTime, path: R::Path, packet: Packet) -> Result<(), TransportError> {
		debug_assert_ne!(packet.header.space(), SpaceId::Data);
		let space = packet.header.space();
		let read = self.spaces[space].crypto_stream.bytes_read();
		let mut ack_eliciting = false;
		// RFC 10069 section 4 refuses its frames outside 1-RTT packets: decoded, they fall to the
		// catch-all below, rather than read as unknown types
		for result in frame::Iter::new(packet.payload.freeze(), self.multipath_frames())? {
			let frame = result?;
			let span = match frame {
				Frame::Padding => continue,
				_ => Some(trace_span!("frame", ty = %frame.ty())),
			};

			self.stats.frame_rx.record(&frame);
			if let Some(conn) = R::many(self) {
				conn.route.frame_rx.record(&frame);
			}

			let _guard = span.as_ref().map(|x| x.enter());
			ack_eliciting |= frame.is_ack_eliciting();

			// Process frames
			match frame {
				Frame::Padding | Frame::Ping => {}
				Frame::Crypto(frame) => {
					self.read_crypto(packet.header.space(), &frame)?;
				}
				Frame::Ack(ack) if ack.timestamps.is_none() => {
					self.on_ack_received(time, path, packet.header.space(), ack)?;
				}
				// Per RFC 9000 §12.4 Table 3, only a CONNECTION_CLOSE frame of type 0x1c may
				// appear in Initial or Handshake packets. An application close (0x1d) falls
				// through to the catch-all arm below.
				Frame::Close(reason @ Close::Connection(_)) => {
					self.lose(reason.into());
					self.state.start_draining(false);
					return Ok(());
				}
				_ => {
					let mut err = TransportError::PROTOCOL_VIOLATION("illegal frame type in handshake");
					err.frame = Some(frame.ty());
					return Err(err);
				}
			}
		}

		if ack_eliciting {
			// In the initial and handshake spaces, ACKs must be sent immediately
			self.paths[path].spaces[space].pending_acks.set_immediate_ack_required();
			// A peer probing without moving its handshake forward, by repeating its CRYPTO or
			// with a PING, is missing some of ours (RFC 9002 §6.2.3)
			if self.spaces[space].crypto_stream.bytes_read() == read {
				self.recover_crypto_early(time.now, path, Missing::Ours);
			}
		} else if space == SpaceId::Handshake
			&& self.side.is_server()
			&& let Phase::Handshake(state) = self.state.phase()
			&& !state.ack_heard
			&& !self.paths[path].spaces[space].has_in_flight()
			&& self.spaces[space].pending.crypto.is_empty()
		{
			// A client's ACK-only packet before its Finished, leaving it holding our whole flight,
			// such as its answer to our PING. We have nothing left to send that would carry an
			// ACK, and until we acknowledge one of its Handshake packets it cannot declare a lost
			// Finished lost, and keeps its PTO backed off as if we had not validated its address
			// (RFC 9002 §6.2.1, §6.2.2.1), which can hold the Finished past a handshake timeout.
			// RFC 9000 §13.2.1 forbids answering a non-ack-eliciting packet with another, so the
			// ACK rides with a PING; the exchange ends once the client acknowledges one.
			let numbers = &mut self.paths[path].spaces[space];
			numbers.pending_acks.set_immediate_ack_required();
			numbers.ping_pending = true;
		}

		self.write_crypto();
		Ok(())
	}

	fn process_payload(
		&mut self,
		time: PacketTime,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		number: u64,
		packet: Packet,
	) -> Result<(), TransportError> {
		let now = time.now;
		let payload = packet.payload.freeze();
		// Earned before anything this packet carries is charged against the cap, and granted now:
		// the refill retires the credit deadline, so a later timeout would not grant it.
		if self.streams.grant_receive_rate(now) {
			self.spaces.data.pending.max_data = true;
		}
		let mut is_probing_packet = true;
		let mut close = None;
		// No larger than the datagram that carried it, all its address is known to have sent:
		// credited to the first PATH_CHALLENGE alone, so more of them in one packet earn no more
		let mut packet_len = (packet.header_data.len() + payload.len()) as u64;
		let mut ack_eliciting = false;
		let mut frames = frame::Iter::new(payload, self.multipath_frames())?;
		while let Some((result, frame_size)) = frames.next_with_size() {
			let frame = result?;
			let span = match frame {
				Frame::Padding => continue,
				_ => Some(trace_span!("frame", ty = %frame.ty())),
			};

			self.stats.frame_rx.record(&frame);
			// Crypto, Stream and Datagram frames are special cased in order no pollute
			// the log with payload data
			match &frame {
				Frame::Crypto(f) => {
					trace!(offset = f.offset, len = f.data.len(), "got crypto frame");
				}
				Frame::Stream(f) => {
					trace!(id = %f.id, offset = f.offset, len = f.data.len(), fin = f.fin, "got stream frame");
				}
				Frame::Datagram(f) => {
					trace!(len = f.data.len(), "got datagram frame");
				}
				f => {
					trace!("got frame {:?}", f);
				}
			}

			let _guard = span.as_ref().map(|x| x.enter());
			ack_eliciting |= frame.is_ack_eliciting();
			// Check whether this could be a probing packet
			match frame {
				Frame::Padding
				| Frame::PathChallenge(_)
				| Frame::PathResponse(_)
				| Frame::NewConnectionId(_)
				| Frame::ObservedAddress(_) => {}
				_ => {
					is_probing_packet = false;
				}
			}
			match frame {
				Frame::Crypto(frame) => {
					self.read_crypto(SpaceId::Data, &frame)?;
				}
				Frame::Stream(frame) => {
					if self.streams.received(frame, &mut self.spaces.data.pending)? {
						self.spaces.data.pending.max_data = true;
					}
				}
				Frame::Ack(ack) => {
					// Only 1-RTT packets carry receive timestamps, and only to a peer that asked
					if ack.timestamps.is_some()
						&& (!packet.header.is_short() || self.config.receive_timestamps.is_none())
					{
						return Err(TransportError::PROTOCOL_VIOLATION("unexpected receive timestamps"));
					}
					// Path 0's, whichever path it came on (RFC 10069 section 2.3)
					self.on_ack_received(time, R::ZERO, SpaceId::Data, ack)?;
				}
				Frame::Padding | Frame::Ping => {}
				Frame::Close(reason) => {
					close = Some(reason);
				}
				Frame::PathChallenge(token) => {
					let current_local_ip = R::local(self, path);
					let p = &mut self.paths[path];
					p.responses.push(
						number,
						token,
						remote,
						local_ip,
						p.data.remote,
						current_local_ip,
						mem::take(&mut packet_len),
					);
					if remote == p.data.remote && same_local(local_ip, current_local_ip) {
						// PATH_CHALLENGE on active path, possible off-path packet forwarding
						// attack. Send a non-probing packet on it to recover it.
						let ack_frequency = self.peer_supports_ack_frequency();
						let numbers = &mut self.paths[path].spaces[self.highest_space];
						match ack_frequency {
							true => numbers.immediate_ack_pending = true,
							false => numbers.ping_pending = true,
						}
					}
				}
				Frame::PathResponse(token) => self.received_path_response(now, path, remote, local_ip, token),
				Frame::MaxData(bytes) => {
					self.streams.received_max_data(bytes);
				}
				Frame::MaxStreamData { id, offset } => {
					self.streams
						.received_max_stream_data(id, offset, &mut self.spaces.data.pending)?;
				}
				Frame::MaxStreams { dir, count } => {
					self.streams.received_max_streams(dir, count)?;
				}
				Frame::ResetStream(frame) => {
					if frame.reliable_size.is_some() && !self.config.reset_stream_at {
						// We never advertised it, so it is an unknown frame type
						let mut err = TransportError::FRAME_ENCODING_ERROR("unsupported RESET_STREAM_AT");
						err.frame = Some(frame::FrameType::RESET_STREAM_AT);
						return Err(err);
					}
					if self.streams.received_reset(frame, &mut self.spaces.data.pending)? {
						self.spaces.data.pending.max_data = true;
					}
				}
				Frame::DataBlocked { offset } => {
					debug!(offset, "peer claims to be blocked at connection level");
				}
				Frame::StreamDataBlocked { id, offset } => {
					if id.initiator() == self.side.side() && id.dir() == Dir::Uni {
						debug!("got STREAM_DATA_BLOCKED on send-only {}", id);
						return Err(TransportError::STREAM_STATE_ERROR(
							"STREAM_DATA_BLOCKED on send-only stream",
						));
					}
					debug!(
						stream = %id,
						offset, "peer claims to be blocked at stream level"
					);
				}
				Frame::StreamsBlocked { dir, limit } => {
					if limit > MAX_STREAM_COUNT {
						return Err(TransportError::FRAME_ENCODING_ERROR("unrepresentable stream limit"));
					}
					debug!("peer claims to be blocked opening more than {} {} streams", limit, dir);
				}
				Frame::StopSending(frame::StopSending { id, error_code }) => {
					if let Some(reliable_size) =
						self.streams
							.received_stop_sending(id, error_code, &mut self.spaces.data.pending)?
					{
						self.spaces.data.pending.reset_stream.insert(id, reliable_size);
					}
				}
				// RFC 10069's PATH_ forms name the path, which ours never do for path 0 but a peer's
				// may; the RFC 9000 forms are path 0's (section 3.2)
				Frame::RetireConnectionId(frame::RetireConnectionId { path, sequence }) => {
					let retired = match path {
						None => R::ZERO,
						Some(id) => self.path_named(id)?,
					};
					self.received_retire_cid(now, retired, sequence)?;
				}
				Frame::NewConnectionId(frame) => {
					trace!(
						path = ?frame.path,
						sequence = frame.sequence,
						id = %frame.id,
						retire_prior_to = frame.retire_prior_to,
					);
					// RFC 9000 section 9.1 counts NEW_CONNECTION_ID as probing, not RFC 10069's
					// PATH_NEW_CONNECTION_ID, which names a path of its own
					let issued = match frame.path {
						None => R::ZERO,
						Some(id) => {
							is_probing_packet = false;
							self.path_named(id)?
						}
					};
					self.received_new_cid(now, issued, frame)?;
				}
				Frame::NewToken(NewToken { token }) => {
					let ConnectionSide::Client {
						token_store,
						server_name,
						..
					} = &self.side
					else {
						return Err(TransportError::PROTOCOL_VIOLATION("client sent NEW_TOKEN"));
					};
					if token.is_empty() {
						return Err(TransportError::FRAME_ENCODING_ERROR("empty token"));
					}
					trace!("got new token");
					// Kept past the connection, so it holds only its own bytes
					token_store.insert(server_name, token.to_vec().into());
				}
				Frame::Datagram(datagram) => {
					// Refused before the rate cap is asked, which would otherwise drop it as if
					// lost once spent (RFC 9221 section 3)
					let Some(window) = self.config.datagram.receive_buffer else {
						return Err(TransportError::PROTOCOL_VIOLATION("unexpected DATAGRAM frame"));
					};
					// The transport parameter limits the encoded frame size, not its heap usage.
					if frame_size > window.min(u16::MAX.into()) {
						return Err(TransportError::PROTOCOL_VIOLATION("oversized datagram"));
					}
					if !self.streams.admit_datagram(datagram.data.len()) {
						debug!("dropping datagram past the receive rate cap");
						continue;
					}
					if self.datagrams.received(&datagram.data, window) {
						self.streams.waits.wake_datagram();
					}
				}
				Frame::ObservedAddress(report) => {
					use crate::transport_parameters::AddressDiscovery;
					if !matches!(
						self.config.address_discovery.resolve(self.side.is_server()),
						Some(AddressDiscovery::Receive | AddressDiscovery::Both)
					) {
						return Err(TransportError::PROTOCOL_VIOLATION("unsolicited OBSERVED_ADDRESS"));
					}
					if path == R::ZERO && self.observed.is_none_or(|prev| report.sequence > prev.sequence) {
						let previous = self.observed.replace(report);
						if previous.is_none_or(|prev| prev.address != report.address) {
							self.streams.waits.observed_address.wake();
						}
					}
				}
				Frame::AckFrequency(ack_frequency) => {
					if !self.ack_frequency.ack_frequency_received(&ack_frequency)? {
						// The AckFrequency frame is stale (we have already received a more recent one)
						continue;
					}

					// It governs every path's acknowledgements, which this frame, only ever in the Data
					// space, names none of, and our `max_ack_delay` has been updated, so each path's
					// associated timeout may need adjusting
					let max_ack_delay = self.ack_frequency.max_ack_delay;
					self.paths.for_each_mut(|p| {
						let pending_acks = &mut p.spaces[SpaceId::Data].pending_acks;
						pending_acks.set_ack_frequency_params(&ack_frequency);
						if let Some(timeout) = pending_acks.max_ack_delay_timeout(max_ack_delay) {
							p.timers.set(PathTimer::MaxAckDelay, timeout);
						}
					});
				}
				Frame::ImmediateAck => {
					// This frame can only be sent in the Data space
					self.paths[path].spaces[SpaceId::Data]
						.pending_acks
						.set_immediate_ack_required();
					// A probe's prompt answer asks for one too when we need proof the peer hears us,
					// so an idle link settles both directions within a round trip
					if R::id(path) == R::id(R::data_path(self))
						&& self.peer_supports_ack_frequency()
						&& self.wants_proof(now)
					{
						self.paths[path].spaces[SpaceId::Data].immediate_ack_pending = true;
					}
				}
				Frame::HandshakeDone => {
					if self.side.is_server() {
						return Err(TransportError::PROTOCOL_VIOLATION("client sent HANDSHAKE_DONE"));
					}
					// The client discards its Initial keys when it first sends a Handshake packet (RFC
					// 9001 section 4.9.1), which it never does once the Handshake keys go here, so a
					// server that sends this first must not leave them held for the connection's life
					if self.spaces[SpaceId::Initial].crypto.is_some() {
						self.discard_space(now, SpaceId::Initial);
					}
					if self.spaces[SpaceId::Handshake].crypto.is_some() {
						self.discard_space(now, SpaceId::Handshake);
						if let Some(conn) = R::many(self) {
							let mut path = PathId::ZERO;
							while let Some(id) = conn.paths.after(path) {
								conn.start_path(now, id);
								path = id;
							}
						}
					}
					self.streams.waits.confirmed();
					// A path opened before now may send at last (`Self::sends_on`)
					if self.paths.len() > 1 {
						self.streams.waits.wake_transmit();
					}
					trace!("handshake confirmed");
				}
				// `frame::Iter` decodes RFC 10069's frames only on a connection that negotiated
				// multipath, which runs the many-path route by then. PATH_ACK needs dropping, so its
				// arm moves it out (see `Frame`).
				Frame::PathAck(ack) => {
					// Its receive timestamps, like an ACK's, only to an end that asked for them, and
					// no more than it asked for. Their deltas are dropped until per-path timestamps
					// land.
					if let Some(count) = ack.timestamps {
						let Some(max) = self.config.receive_timestamps else {
							return Err(TransportError::PROTOCOL_VIOLATION("unexpected receive timestamps"));
						};
						if count > max.get() {
							return Err(TransportError::PROTOCOL_VIOLATION("too many receive timestamps"));
						}
					}
					let acked = self.path_named(ack.path)?;
					self.on_ack_received(time, acked, SpaceId::Data, ack.into())?;
				}
				Frame::PathAbandon(frame) => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.path_abandon += 1;
					let abandoned = conn.frame_path(frame.path)?;
					conn.received_path_abandon(now, abandoned, frame.error_code)?;
				}
				Frame::PathStatus(frame) => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.path_status += 1;
					let path = conn.frame_path(frame.path)?;
					conn.received_path_status(path, frame.sequence, frame.status);
				}
				Frame::MaxPathId(max) => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.max_path_id += 1;
					conn.received_max_path_id(now, max)?;
				}
				Frame::PathsBlocked(max) => {
					// Informational: this end raises its limit as it frees paths,
					// whatever the peer asks (RFC 10069 section 4.7)
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.paths_blocked += 1;
					conn.frame_path(max)?;
					debug!(%max, "peer is blocked opening paths");
				}
				Frame::PathCidsBlocked { path: blocked, next } => {
					let conn = Self::multipath_conn(R::many(self))?;
					conn.route.frame_rx.path_cids_blocked += 1;
					let blocked = conn.frame_path(blocked)?;
					conn.received_path_cids_blocked(blocked, next)?;
				}
			}
		}

		let p = &mut self.paths[path];
		let space = &mut p.spaces[SpaceId::Data];
		if space
			.pending_acks
			.packet_received(now, number, ack_eliciting, &space.dedup)
		{
			p.timers.set(
				PathTimer::MaxAckDelay,
				now.saturating_add(self.ack_frequency.max_ack_delay),
			);
			p.next_bundled_ack_time = Some(now);
		}

		// Issue stream ID credit due to ACKs of outgoing finish/resets and incoming finish/resets
		// on stopped streams. Incoming finishes/resets on open streams are not handled here as they
		// are only freed, and hence only issue credit, once the application has been notified
		// during a read on the stream.
		let pending = &mut self.spaces.data.pending;
		self.streams.queue_max_stream_id(pending);

		if let Some(reason) = close {
			self.lose(reason.into());
			// Reply with a close of our own, the one packet draining allows (RFC 9000 §10.2.2)
			self.state.start_draining(true);
		}

		// The packet may have abandoned its own path, which then migrates nowhere
		let on_path = remote == self.paths[path].data.remote && same_local(local_ip, R::local(self, path));
		if self.side.remote_may_migrate()
			&& !on_path
			&& !is_probing_packet
			&& number == self.paths[path].spaces[SpaceId::Data].rx_packet
			&& self.paths[path].is_open()
		{
			self.migrate(now, path, remote, local_ip.or(R::local(self, path)));
			// Break linkability, if possible
			self.update_rem_cid(path)?;
			self.paths[path].spin = false;
		}

		Ok(())
	}

	/// Handle a PATH_RESPONSE received on `path` from `remote`
	fn received_path_response(
		&mut self,
		now: Instant,
		path: R::Path,
		remote: SocketAddr,
		local_ip: Option<IpAddr>,
		token: u64,
	) {
		let timeout = self.validation_window(path);
		let current_local_ip = R::local(self, path);
		let p = &mut self.paths[path];
		if let Some(challenge) = p.data.challenge.filter(|challenge| challenge.token == token)
			&& remote == p.data.remote
			&& same_local(local_ip, current_local_ip)
		{
			p.data.validated = true;
			if let Some((_, prev, _)) = p.prev.as_deref_mut() {
				prev.challenge = None;
			}
			if challenge.short {
				// RFC 9000 §8.2.1: the address is validated, but the path is not yet shown to carry
				// `min_mtu`, so validate it again at full size.
				trace!("path validated through a short datagram, challenging again");
				p.data.challenge = Some(Challenge::new(self.rng.random()));
				p.timers.set(PathTimer::PathValidation, now.saturating_add(timeout));
			} else {
				trace!(%path, "new path validated");
				self.finish_validation(now, path);
			}
		} else if let Some((_, prev, ip)) = p.prev.as_deref_mut()
			&& remote == prev.remote
			&& same_local(local_ip, *ip)
			&& prev.challenge.is_some_and(|challenge| challenge.token == token)
		{
			// The previous path still works, so a migration back to it skips validation
			trace!("previous path validated");
			prev.challenge = None;
		} else {
			debug!(token, "ignoring invalid PATH_RESPONSE");
		}
	}

	#[cold]
	fn validation_timeout(&mut self, now: Instant, path: R::Path) {
		let p = &mut self.paths[path];
		// Only a server's outstanding challenge on a validated address is an MTU
		// re-check. A client starts a new path free of amplification limits.
		if self.side.is_server() && p.data.validated {
			debug!(%path, "full-size path challenge timed out");
			let min = self.config.min_mtu;
			p.data.mtud = if self.allow_mtud && self.config.mtu_discovery {
				mtud::MtuDiscovery::new(min, min, Default::default())
			} else {
				mtud::MtuDiscovery::disabled(min, min)
			};
			p.data.mtud.on_peer_max_udp_payload_size_received(
				u16::try_from(self.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX),
			);
			p.data.congestion.on_mtu_update(p.data.current_mtu());
			self.datagrams().drop_oversized();
			self.finish_validation(now, path);
			return;
		}

		debug!(%path, "path validation failed");
		match p.prev.take() {
			Some(prev) => self.fall_back(now, path, prev.1, prev.2),
			None if path == R::ZERO => p.data.challenge = None,
			// A path of its own, which never validated
			None => {
				if let Some(conn) = R::many(self) {
					conn.path_validation_failed(now, R::id(path));
				}
			}
		}
	}

	/// Only the handshake and completed validation get here. A candidate that falls back
	/// never consumes amplification credit or supersedes the previous tuple's report.
	fn report_address(&mut self, path: R::Path) {
		use crate::transport_parameters::AddressDiscovery;
		if matches!(
			self.config.address_discovery.resolve(self.side.is_server()),
			Some(AddressDiscovery::Send | AddressDiscovery::Both)
		) && matches!(
			self.peer_params.address_discovery,
			Some(AddressDiscovery::Receive | AddressDiscovery::Both)
		) && let Ok(sequence) = VarInt::from_u64(self.next_report)
		{
			debug_assert!(self.paths[path].data.validated);
			self.next_report += 1;
			self.paths[path].data.report = Report::Pending(sequence);
			self.may_owe(path);
		}
	}

	fn finish_validation(&mut self, now: Instant, path: R::Path) {
		self.report_address(path);
		let p = &mut self.paths[path];
		p.timers.stop(PathTimer::PathValidation);
		p.data.challenge = None;
		// What went to the previous 4-tuple stays tracked, as the ACKs of a healthy flight follow the
		// peer here, and the ACK of the challenge that validated this one finds the rest lost. The
		// next migration takes any still left, so no more than one 4-tuple's ever waits.
		p.prev = None;
		if let Some(conn) = R::many(self) {
			conn.report(R::id(path));
			conn.on_path_up(now, R::id(path));
		}
	}

	/// Handle a NEW_CONNECTION_ID, or a PATH_NEW_CONNECTION_ID, for `path`
	fn received_new_cid(&mut self, now: Instant, path: R::Path, frame: NewConnectionId) -> Result<(), TransportError> {
		// The many-path route takes a path ID's first itself, and ignores one for an abandoned
		// path or a spent ID, leaving only a queue the path already holds to fill here
		if let Some(conn) = R::many(self)
			&& !conn.received_path_cid(now, R::id(path), &frame)?
		{
			return Ok(());
		}
		let queue = self.cids[path].remote_mut();
		if queue.active().is_empty() {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"NEW_CONNECTION_ID when CIDs aren't in use",
			));
		}
		if frame.retire_prior_to > frame.sequence {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"NEW_CONNECTION_ID retiring unissued CIDs",
			));
		}

		use crate::cid_queue::Inserted;
		let inserted = queue
			.insert(frame)
			.map_err(|_| TransportError::CONNECTION_ID_LIMIT_ERROR(""))?;
		let paths = self.retiring_paths();
		match inserted {
			Inserted::Queued => {}
			Inserted::Advanced { retired, reset_token } => {
				self.spaces.data.pending.retire_cids(R::id(path), retired, paths)?;
				self.set_reset_token(path, reset_token);
			}
			Inserted::Stale => {
				trace!("discarding already-retired");
				// RETIRE_CONNECTION_ID might not have been previously sent if e.g. a
				// range of connection IDs larger than the active connection ID limit
				// was retired all at once via retire_prior_to.
				return self.spaces.data.pending.retire_cids(
					R::id(path),
					frame.sequence..frame.sequence.saturating_add(1),
					paths,
				);
			}
		};

		// A server still on the client's initial CID switches at once, to enable
		// client-side stateless resets, but only to sequence 1: jumping to a later
		// one would retire the CIDs before it, still in flight, without using them.
		if path == R::ZERO
			&& self.side.is_server()
			&& let queue = self.cids[path].remote_mut()
			&& queue.active_seq() == 0
			&& let Some((reset_token, retired)) = queue.next_in_order()
		{
			self.spaces.data.pending.retire_cids(R::id(path), retired, paths)?;
			self.set_reset_token(path, reset_token);
		}
		Ok(())
	}

	/// How many paths' worth of retirements of the peer's connection IDs may be queued: every path
	/// the connection may keep holds the peer's connection IDs, so may queue as many
	fn retiring_paths(&self) -> u64 {
		R::many_ref(self)
			.and_then(Conn::path_limit)
			.map_or(1, |paths| u64::from(paths.get()))
	}

	/// Drop the queued NEW_CONNECTION_ID frames of connection IDs the peer has retired, whether it
	/// retired them before they were sent or a lost packet carrying one queued it again, so the
	/// queue holds no more than the peer's limit per path once a datagram, timeout, or send is
	/// handled
	#[inline]
	fn forget_retired_new_cids(&mut self) {
		if !self.spaces.data.pending.new_cids.is_empty() {
			self.forget_retired_new_cids_now();
		}
	}

	#[cold]
	#[inline(never)]
	fn forget_retired_new_cids_now(&mut self) {
		let cids = &self.cids;
		self.spaces.data.pending.new_cids.retain(|issued| {
			R::path(issued.path)
				.and_then(|path| cids.get(path))
				.is_some_and(|cids| cids.local.is_active(issued.sequence))
		});
	}

	/// Handle a RETIRE_CONNECTION_ID, or a PATH_RETIRE_CONNECTION_ID, of one of `path`'s
	/// connection IDs
	fn received_retire_cid(&mut self, now: Instant, path: R::Path, sequence: u64) -> Result<(), TransportError> {
		// A path ID not opened yet keeps the one connection ID it was issued, as rotation replaces
		// it, and gets the rest when its path opens; an abandoned path needs no replacement
		let (limit, replace) = match R::many_ref(self).map(|conn| conn.paths.get(R::id(path))) {
			None => (self.peer_params.issue_cids_limit(), true),
			Some(Some(p)) => (self.peer_params.issue_cids_limit(), p.is_open()),
			Some(None) => (1, true),
		};
		let Some(cids) = self.cids.get_mut(path) else {
			// A spent path ID's are gone already, but one this end never issued any for retires a
			// sequence never issued (RFC 9000 section 19.16)
			return match R::many_ref(self).is_some_and(|conn| conn.is_retired(R::id(path))) {
				true => Ok(()),
				false => Err(TransportError::PROTOCOL_VIOLATION(
					"RETIRE_CONNECTION_ID for unissued sequence number",
				)),
			};
		};
		let allow_more_cids = match cids.local.on_cid_retirement(sequence, limit)? {
			// The endpoint heard of it the first time
			Retirement::Repeat => return Ok(()),
			Retirement::Retired { replace: room } => room && replace,
		};
		if allow_more_cids {
			cids.local.request(1);
		}
		self.endpoint_events.push_back(EndpointEventInner::RetireConnectionId(
			R::id(path),
			now,
			sequence,
			allow_more_cids,
		));
		// The peer catching up on a Retire Prior To lets the next expiry proceed, and a
		// retirement may drop the batch the timer was armed for
		self.reset_cid_retirement();
		Ok(())
	}

	fn migrate(&mut self, now: Instant, path: R::Path, remote: SocketAddr, local_ip: Option<IpAddr>) {
		trace!(%remote, "migration initiated");
		// The peer is back on the address validated before an apparent migration, which was
		// spurious, as when an attacker forwards a copy of its packet (RFC 9000 §9.3.3). Return to
		// that path, skipping validation and keeping its loss detection and congestion state (§9.3).
		if let Some(prev) = self.paths[path]
			.prev
			.take_if(|prev| prev.1.remote == remote && same_local(local_ip, prev.2))
		{
			trace!("returning to the previous path");
			self.fall_back(now, path, prev.1, prev.2);
			return;
		}
		self.path_counter = self.path_counter.wrapping_add(1);
		// Reset rtt/congestion state for new path unless it looks like a NAT rebinding: only the
		// port changed (RFC 9000 §9.4). A dual-stack socket reports an IPv4 peer as IPv4-mapped
		// IPv6, so compare canonical addresses.
		// Note that the congestion window will not grow until validation terminates. Helps mitigate
		// amplification attacks performed by spoofing source addresses.
		let mut new_path = if remote.ip().to_canonical() == self.paths[path].data.remote.ip().to_canonical() {
			PathData::from_previous(remote, &self.paths[path].data, self.path_counter)
		} else {
			let peer_max_udp_payload_size =
				u16::try_from(self.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX);
			PathData::new(
				remote,
				self.allow_mtud,
				Some(peer_max_udp_payload_size),
				self.path_counter,
				now,
				self.rng.random(),
				&self.config,
			)
		};
		bandwidth_probe::report_target(&mut *new_path.congestion, self.bandwidth_probe.target());
		new_path.challenge = Some(Challenge::new(self.rng.random()));
		new_path.first_packet = self.paths[path].spaces.data.next_packet_number;
		let prev_timeout = self.validation_window(path);

		let previous_local_ip = R::local(self, path);
		let mut prev = self.replace_path(now, path, new_path);
		R::set_local_ip(self, path, local_ip);
		self.datagrams().drop_oversized();
		// A path's state reads from its 4-tuple, which validates anew
		let was_live = prev.validated && prev.challenge.is_none();

		// Don't clobber the original path if the previous one hasn't been validated yet. We haven't
		// updated the remote CID yet, so this captures the one the previous 4-tuple used; a path
		// the peer's connection IDs have not reached yet has none to fall back with. One a short
		// challenge validated is the last validated address too (RFC 9000 §9.3.2), and still owes its
		// full-size check, which the probe below does not stand in for.
		if prev.validated
			&& let Some(cid) = self.cids[path].remote.as_ref().map(CidQueue::active)
		{
			let first_packet = prev.first_packet;
			prev.full_size_due = prev.challenge.is_some();
			prev.challenge = Some(Challenge::new(self.rng.random()));
			self.paths[path].prev = Some(Box::new((cid, prev, previous_local_ip)));
			// What the one before it left (`finish_validation`)
			self.requeue_sent(path, ..first_packet);
		} else {
			// The path keeps the 4-tuple it validated before this one, if any, and gives this one up.
			// With neither kept, nothing counts any packet in flight.
			let kept = self.paths[path].prev.is_some();
			self.requeue_sent(path, if kept { prev.first_packet } else { 0 }..);
		}

		// A path still waiting for the peer's first connection ID cannot challenge the address yet:
		// `Conn::start_path` starts its window once that arrives
		if self.sends_on(path) {
			let timeout = cmp::max(self.validation_window(path), prev_timeout);
			self.paths[path]
				.timers
				.set(PathTimer::PathValidation, now.saturating_add(timeout));
		}
		// The loss detection timer was armed for the 4-tuple the peer left, whose counters went
		// with it (moq-dev/moq#11210). Set for the new one, which has not yet been credited the
		// datagram that moved here, it stops until a send there arms it again.
		self.set_loss_detection_timer(now, path);
		// Validating anew, it ranks below a live path, which carries data meanwhile
		if was_live && let Some(conn) = R::many(self) {
			conn.report(R::id(path));
			conn.rank_paths();
		}
	}

	/// Return to the path the peer left, abandoning the ones it moved to, and resume the full-size
	/// challenge the peer left open there, if any
	fn fall_back(&mut self, now: Instant, path: R::Path, prev: PathData, previous_local_ip: Option<IpAddr>) {
		let abandoned_ip = R::local(self, path);
		let abandoned = self.replace_path(now, path, prev);
		R::set_local_ip(self, path, previous_local_ip);
		let window = self.validation_window(path);
		let p = &mut self.paths[path];
		// Even one a short challenge validated: what came from there was credited to it, so an answer
		// still queued to it has none to go off the path with
		p.responses.forget(abandoned.remote, abandoned_ip);
		let full_size_due = mem::take(&mut p.data.full_size_due);
		if full_size_due {
			debug_assert!(p.data.validated, "only a validated address is kept");
			trace!("resuming the full-size challenge");
			p.data.challenge = Some(Challenge::new(self.rng.random()));
			p.timers.set(PathTimer::PathValidation, now.saturating_add(window));
		} else {
			p.data.challenge = None;
			p.timers.stop(PathTimer::PathValidation);
		}

		// No path counts what went out on the abandoned ones in flight, so loss detection would
		// never find it lost: requeue it, as those addresses may never have reached the peer. A
		// late ACK of it then goes unmatched, as one of a packet already declared lost may.
		self.requeue_sent(path, abandoned.first_packet..);

		self.datagrams().drop_oversized();
		// Its oldest unacknowledged packet may have gone with the 4-tuples it gave up
		if let Some(conn) = R::many(self) {
			conn.recount_unacked(R::id(path));
		}
		self.set_loss_detection_timer(now, path);
		// The path's state reads from its 4-tuple, which went back to the one it left: live again,
		// or once the full-size challenge ends (`finish_validation`)
		if !full_size_due && let Some(conn) = R::many(self) {
			conn.report(R::id(path));
			conn.on_path_up(now, R::id(path));
		}
	}

	/// Forget the 1-RTT packets numbered in `range` that `path` sent on a 4-tuple it gave up, and
	/// queue what they carried to go out again
	#[cold]
	#[inline(never)]
	fn requeue_sent(&mut self, path: R::Path, range: impl RangeBounds<u64>) {
		let space = &mut self.paths[path].spaces[SpaceId::Data];
		debug_assert!(
			space
				.sent_packets
				.range(..)
				.is_sorted_by_key(|(_, info)| info.path_generation),
			"each 4-tuple's packets form one run"
		);
		for (packet, info) in space.sent_packets.take_range(range) {
			let space = &mut self.paths[path].spaces[SpaceId::Data];
			space.ecn_prior_forgotten += u64::from(info.ecn);
			// A probe's duplicates leave the loss of their data to the originals
			if !info.bandwidth_probe {
				for frame in info.stream_frames {
					self.streams.retransmit(frame);
				}
			}
			self.ack_frequency.on_lost(R::id(path), packet);
			self.spaces.data.pending.requeue(info.retransmits, &self.streams);
			if let Some(frames) = self.paths[path].route.take_sent(packet)
				&& let Some(conn) = R::many(self)
			{
				conn.requeue_path_frames(frames);
			}
		}
	}

	/// Make `data` the 4-tuple `path` runs on, returning the one it replaces
	fn replace_path(&mut self, now: Instant, path: R::Path, data: PathData) -> PathData {
		let old_ip = R::local(self, path);
		let p = &mut self.paths[path];
		// The old 4-tuple's congestion wait ends with it.
		p.observe_congestion(now, true);
		let old = mem::replace(&mut p.data, data);
		// What the path left unacknowledged went to the old 4-tuple, so a probe timeout of the new
		// one counts from what goes there. Falling back counts the old one's again.
		p.route.on_moved();
		self.ack_frequency.sync_controller(&mut p.data);
		// What an address left unvalidated sent counted toward its own anti-amplification limit, so
		// the answers still queued to it have no credit left to go off the path with
		if !old.validated {
			p.responses.forget(old.remote, old_ip);
		}
		// The endpoint matches a stateless reset by the address it comes from, which this one
		// changed, whether or not a new connection ID with its own token follows
		self.register_reset_token(path);
		self.check_ack_frequency(path);
		old
	}

	pub fn local_address_changed(&mut self) {
		// A closed connection migrates nowhere, and past Drained it must emit no endpoint event.
		if self.state.is_closed() {
			return;
		}
		let path = R::data_path(self);
		// Rebinding is this end's doing, so it closes nothing: it switches only while the queue has
		// room for every retirement a switch makes, at most a queue's worth, and otherwise keeps
		// the peer's connection ID it sends to
		if self.spaces.data.pending.retire_room(self.retiring_paths()) >= CidQueue::LEN as u64 {
			let switched = self.update_rem_cid(path);
			debug_assert!(switched.is_ok(), "the queue had room");
		}
		self.ping();
		// The PING and any RETIRE_CONNECTION_ID are due now.
		self.streams.waits.wake_transmit();
	}

	/// Switch `path` to a previously unused remote connection ID, if possible
	///
	/// Fails once the retirements it queues would pass the cap, as when a peer keeps migrating and
	/// issuing connection IDs while this end cannot send.
	fn update_rem_cid(&mut self, path: R::Path) -> Result<(), TransportError> {
		let Some((reset_token, retired)) = self.cids[path].remote.as_mut().and_then(CidQueue::next) else {
			return Ok(());
		};

		// Retire the current remote CID and any CIDs we had to skip.
		let paths = self.retiring_paths();
		self.spaces.data.pending.retire_cids(R::id(path), retired, paths)?;
		self.set_reset_token(path, reset_token);
		Ok(())
	}

	/// The stateless reset token of the peer's CID `path` sends to; none once it is abandoned, so
	/// a reset the peer sends for it closes nothing (RFC 10069 section 3.4.2)
	///
	/// Path 0's lives in the peer's transport parameters, which carried the first; another path's
	/// beside the CID in its queue, which an abandoned path drops.
	fn path_reset_token(&self, path: R::Path) -> Option<ResetToken> {
		match path == R::ZERO {
			true => self.peer_params.stateless_reset_token,
			false => self.cids.get(path)?.remote.as_ref()?.active_reset_token(),
		}
	}

	/// Switch `path` to the stateless reset token of the peer's CID it now sends to, and tell the
	/// endpoint to expect it from the path's address
	fn set_reset_token(&mut self, path: R::Path, reset_token: ResetToken) {
		if path == R::ZERO {
			self.peer_params.stateless_reset_token = Some(reset_token);
		}
		self.register_reset_token(path);
	}

	/// Tell the endpoint which stateless reset token `path` expects from which address
	///
	/// A path ID the peer issued CIDs for before its path opened has no address yet: it registers
	/// once it opens, so a reset from its own address, not another path's, reaches the connection.
	pub(super) fn register_reset_token(&mut self, path: R::Path) {
		if let (Some(p), Some(token)) = (self.paths.get(path), self.path_reset_token(path)) {
			self.endpoint_events
				.push_back(EndpointEventInner::ResetToken(R::id(path), p.data.remote, token));
		}
	}

	/// The length of this end's connection IDs, the same on every path, which decodes short headers
	fn cid_len(&self) -> usize {
		self.cids[self.cids.lowest()].local.cid_len()
	}

	/// Issue an initial set of connection IDs to the peer upon connection
	fn issue_first_cids(&mut self, now: Instant) {
		if self.cid_len() == 0 {
			return;
		}

		// Subtract 1 to account for the CID we supplied while handshaking
		let mut n = self.peer_params.issue_cids_limit() - 1;
		if let ConnectionSide::Server { server_config } = &self.side
			&& server_config.has_preferred_address()
		{
			// We also sent a CID in the transport parameters
			n -= 1;
		}
		self.cids[R::ZERO].local.request(n);
		self.endpoint_events
			.push_back(EndpointEventInner::NeedIdentifiers(PathId::ZERO, now, n));
	}

	/// Write the frames due into the packet `builder` builds, the connection's own only when its
	/// path carries data (`DATA`)
	fn populate_packet<const DATA: bool>(
		&mut self,
		now: Instant,
		space_id: SpaceId,
		buf: &mut Vec<u8>,
		builder: &PacketBuilder<R::Path>,
		bandwidth_probe: bool,
	) -> SentFrames {
		let (max_size, pn, path) = (builder.max_size, builder.exact_number, builder.path);
		let mut sent = SentFrames::default();
		// A probe can fill its inflight allowance before reaching the peer's ACK threshold.
		// Waiting for the ACK timer would then measure the timer instead of the link.
		let probe_feedback = DATA
			&& space_id == SpaceId::Data
			&& self
				.bandwidth_probe
				.sampling(self.paths[path].spaces[space_id].largest_acked_packet)
			&& self.peer_supports_ack_frequency();
		// The ACK_FREQUENCY this packet carries, which every path's controller hears once the path
		// is no longer borrowed
		let mut ack_frequency_update = None;
		// A packet is built only in a space with keys, which no discard has freed
		let Some(space) = self.spaces.get_mut(space_id) else {
			return sent;
		};
		let p = &mut self.paths[path];
		let numbers = &mut p.spaces[space_id];

		let pre_payload_len = buf.len();
		// A packet planned as ACK-only skipped the limits on ack-eliciting packets, so it must
		// stay that way (RFC 9002 §7): every other frame waits for a packet the limits let through.
		let ack_eliciting = builder.ack_eliciting;

		// HANDSHAKE_DONE
		if DATA && ack_eliciting && mem::replace(&mut space.pending.handshake_done, false) {
			buf.write(frame::FrameType::HANDSHAKE_DONE);
			sent.retransmits.get_or_create().handshake_done = true;
			// This is just a u8 counter and the frame is typically just sent once
			self.stats.frame_tx.handshake_done = self.stats.frame_tx.handshake_done.saturating_add(1);
		}

		// A probe whose anti-amplification budget cannot carry the queued CRYPTO pings instead, or
		// it would go in flight eliciting nothing
		if ack_eliciting
			&& space_id != SpaceId::Data
			&& !space.pending.crypto.is_empty()
			&& max_size.saturating_sub(buf.len()) <= frame::Crypto::SIZE_BOUND
		{
			numbers.ping_pending = true;
		}

		// PING
		if ack_eliciting && mem::replace(&mut numbers.ping_pending, false) {
			trace!("PING");
			buf.write(frame::FrameType::PING);
			sent.non_retransmits = true;
			self.stats.frame_tx.ping += 1;
		}

		// IMMEDIATE_ACK
		if ack_eliciting && (mem::replace(&mut numbers.immediate_ack_pending, false) || probe_feedback) {
			trace!("IMMEDIATE_ACK");
			buf.write(frame::FrameType::IMMEDIATE_ACK);
			sent.non_retransmits = true;
			self.stats.frame_tx.immediate_ack += 1;
		}

		// ACK_FREQUENCY, ahead of the ACK, whose receive timestamps fill the space left
		if DATA
			&& ack_eliciting
			&& mem::replace(&mut space.pending.ack_frequency, false)
			&& let Some(request) =
				self.ack_frequency
					.request(&p.data, self.config.ack_frequency.as_ref(), &self.peer_params)
		{
			let sequence_number = self.ack_frequency.ack_frequency_sent(R::id(path), pn, request);
			trace!(?request, "ACK_FREQUENCY");

			// Each field is bounded well below 2^62: the thresholds by the configured VarInts,
			// MAX_THRESHOLD, or MAX_REORDERING, and the delay below 2^14 ms
			frame::AckFrequency {
				sequence: sequence_number,
				ack_eliciting_threshold: VarInt(request.ack_eliciting_threshold),
				request_max_ack_delay: VarInt(request.max_ack_delay.as_micros() as u64),
				reordering_threshold: VarInt(request.reordering_threshold),
			}
			.encode(buf);

			sent.retransmits.get_or_create().ack_frequency = true;

			ack_frequency_update = Some(request);
			self.stats.frame_tx.ack_frequency += 1;
		}

		// Only 1-RTT ACKs carry receive timestamps, and the Data space sends no 0-RTT ACK
		let timestamps = self.receive_timestamps.as_mut().filter(|_| space_id == SpaceId::Data);

		// After half the delay or enough non-eliciting packets, bundle an ACK ahead of STREAM
		// frames that would fill the packet. Reserve room for the first scheduled frame so a
		// full DATAGRAM never gives way to just an optional ACK and a PING.
		let acks_start = buf.len();
		let acks_end = if numbers.pending_acks.can_send() {
			Some(max_size)
		} else if space_id == SpaceId::Data
			&& ack_eliciting
			&& (numbers.pending_acks.maybe_ack_non_eliciting()
				|| numbers
					.pending_acks
					.held_since(now, self.ack_frequency.max_ack_delay / 2))
			&& numbers.pending_acks.can_send_with_other_frames()
		{
			let behind = self
				.streams
				.next_datagram()
				.unwrap_or(0)
				.max(frame::Stream::SIZE_BOUND + 1);
			max_size.checked_sub(behind).filter(|&end| end > buf.len())
		} else {
			None
		};
		if let Some(acks_end) = acks_end {
			let reserve = if ack_eliciting { (acks_end - buf.len()) / 2 } else { 0 };
			Self::try_populate_acks(
				now,
				Self::ack_path(path, space_id),
				p.receiving_ecn,
				timestamps,
				&mut sent,
				numbers,
				buf,
				&mut self.stats.frame_tx,
				acks_end,
				reserve,
				// A packet of ACKs alone has nothing else to carry
				space_id == SpaceId::Data && !ack_eliciting,
			);
		}

		// The abandoned paths send nothing more, so the data path acknowledges for them (RFC 10069
		// section 3.4.3): those due here, within half the room the frames that follow have left,
		// and the rest only bundled behind those frames
		if DATA
			&& space_id == SpaceId::Data
			&& let Some(conn) = R::many(self)
			&& conn.route.abandoned > 0
		{
			let reserve = if ack_eliciting { (max_size - buf.len()) / 2 } else { 0 };
			conn.populate_abandoned_acks(now, buf, max_size - reserve, true);
		}
		// What the acknowledgements took, which leaves the packet ACK-only if nothing else goes in
		let acks_len = buf.len() - acks_start;

		// A frame that rides along, such as the challenge an unvalidated path repeats, waits too
		if !ack_eliciting {
			return sent;
		}

		// PATH_CHALLENGE, repeated in every packet with other frames on an unvalidated path
		if buf.len() + 9 < max_size
			&& space_id == SpaceId::Data
			&& let Some(challenge) = self.paths[path].data.challenge
		{
			self.write_challenge::<DATA>(now, path, challenge, &mut sent, buf, max_size);
		}

		// PATH_RESPONSE, one for each challenge received on this path
		while buf.len() + 9 < max_size
			&& space_id == SpaceId::Data
			&& let current_local_ip = R::local(self, path)
			&& let p = &mut self.paths[path]
			&& let Some(token) = p.responses.pop_on_path(p.data.remote, current_local_ip)
		{
			sent.non_retransmits = true;
			sent.requires_padding = true;
			p.route.on_response_sent(pn);
			trace!("PATH_RESPONSE {:08x}", token);
			buf.write(frame::FrameType::PATH_RESPONSE);
			buf.write(token);
			self.stats.frame_tx.path_response += 1;
		}

		// This is path-local even on a backup. All application data here uses 1-RTT keys.
		if space_id == SpaceId::Data
			&& let data = &mut self.paths[path].data
			&& let Report::Pending(sequence) = data.report
			&& buf.len() + frame::ObservedAddress::SIZE_BOUND <= max_size
		{
			frame::ObservedAddress {
				sequence,
				// A dual-stack listener receives IPv4 peers as mapped IPv6 addresses.
				address: SocketAddr::new(data.remote.ip().to_canonical(), data.remote.port()),
			}
			.encode(buf);
			data.report = Report::Sent { sequence, packet: pn };
			sent.non_retransmits = true;
			self.stats.frame_tx.observed_address += 1;
		}

		// Everything that follows belongs to the connection, and goes on the data path alone, but
		// for the path's own ACK, which rides along when the path sends anyway
		if !DATA {
			let any_frames_sent = buf.len() - acks_len > pre_payload_len;
			sent.elicits = any_frames_sent;
			self.bundle_ack(now, path, space_id, any_frames_sent, &mut sent, buf, max_size);
			return sent;
		}
		let Some(space) = self.spaces.get_mut(space_id) else {
			return sent;
		};

		// CRYPTO
		while buf.len() + frame::Crypto::SIZE_BOUND < max_size {
			let Some(mut frame) = space.pending.crypto.pop_front() else {
				break;
			};

			// Calculate the maximum amount of crypto data we can store in the buffer.
			// Since the offset is known, we can reserve the exact size required to encode it.
			// For length we reserve 2bytes which allows to encode up to 2^14,
			// which is more than what fits into normally sized QUIC frames.
			let max_crypto_data_size = max_size
                - buf.len()
                - 1 // Frame Type
				- {
					debug_assert!(frame.offset <= VarInt::MAX.into_inner());
					VarInt::size(unsafe { VarInt::from_u64_unchecked(frame.offset) })
				}
                - 2; // Maximum encoded length for frame size, given we send less than 2^14 bytes

			let len = frame.data.len().min(2usize.pow(14) - 1).min(max_crypto_data_size);

			let data = frame.data.split_to(len);
			let truncated = frame::Crypto {
				offset: frame.offset,
				data,
			};
			trace!("CRYPTO: off {} len {}", truncated.offset, truncated.data.len());
			truncated.encode(buf);
			self.stats.frame_tx.crypto += 1;
			sent.retransmits.get_or_create().crypto.push_back(truncated);
			if !frame.data.is_empty() {
				frame.offset += len as u64;
				space.pending.crypto.push_front(frame);
			}
		}

		if space_id == SpaceId::Data {
			self.streams.write_control_frames(
				buf,
				&mut space.pending,
				&mut sent.retransmits,
				&mut self.stats.frame_tx,
				max_size,
			);
		}

		// NEW_CONNECTION_ID, and PATH_NEW_CONNECTION_ID for the other paths
		while let Some(&issued) = space.pending.new_cids.last() {
			// A path ID spent or abandoned since needs none, nor a connection ID the peer retired
			// since a lost packet carrying it queued it again
			let Some(cids) = R::path(issued.path)
				.filter(|&path| self.paths.get(path).is_none_or(Path::is_open))
				.and_then(|path| self.cids.get(path))
				.filter(|cids| cids.local.is_active(issued.sequence))
			else {
				space.pending.new_cids.pop();
				continue;
			};
			let frame = NewConnectionId {
				path: (issued.path != PathId::ZERO).then(|| issued.path.into()),
				sequence: issued.sequence,
				// A resend of one lost while its CIDs expired asks no more than its own sequence,
				// as RFC 9000 section 19.15 requires, and the peer retires it on receipt
				retire_prior_to: cids.local.retire_prior_to().min(issued.sequence),
				id: issued.id,
				reset_token: issued.reset_token,
			};
			if buf.len() + frame.size_bound() >= max_size {
				break;
			}
			space.pending.new_cids.pop();
			trace!(
				sequence = issued.sequence,
				id = %issued.id,
				"NEW_CONNECTION_ID"
			);
			frame.encode(buf);
			sent.retransmits.get_or_create().new_cids.push(issued);
			self.stats.frame_tx.new_connection_id += 1;
		}

		// RETIRE_CONNECTION_ID, and PATH_RETIRE_CONNECTION_ID for the other paths
		while let Some(&(retired, sequence)) = space.pending.retire_cids.last() {
			// An abandoned path's connection IDs of the peer's went with it, and a freed one's too
			if !R::path(retired).is_some_and(|path| {
				self.paths.get(path).is_none_or(Path::is_open)
					&& self.cids.get(path).is_some_and(|cids| cids.remote.is_some())
			}) {
				space.pending.retire_cids.pop();
				continue;
			}
			let frame = frame::RetireConnectionId {
				path: (retired != PathId::ZERO).then(|| retired.into()),
				sequence,
			};
			if buf.len() + frame.size_bound() >= max_size {
				break;
			}
			space.pending.retire_cids.pop();
			trace!(sequence, "RETIRE_CONNECTION_ID");
			frame.encode(buf);
			sent.retransmits.get_or_create().retire_cids.push((retired, sequence));
			self.stats.frame_tx.retire_connection_id += 1;
		}

		// NEW_TOKEN
		while let Some(remote_addr) = space.pending.new_tokens.pop() {
			debug_assert_eq!(space_id, SpaceId::Data);
			#[expect(clippy::panic, reason = "only servers enqueue NEW_TOKEN frames")]
			let ConnectionSide::Server { server_config } = &self.side else {
				panic!("NEW_TOKEN frames should not be enqueued by clients");
			};

			if !self
				.paths
				.fold(false, |any, p| any || (p.is_open() && p.data.remote == remote_addr))
			{
				// NEW_TOKEN frames contain tokens bound to a client's IP address, and are only
				// useful if used from the same IP address.  Thus, we abandon enqueued NEW_TOKEN
				// frames upon an path change. Instead, when the new path becomes validated,
				// NEW_TOKEN frames may be enqueued for the new path instead.
				continue;
			}

			let token = Token::new(
				TokenPayload::Validation {
					ip: remote_addr.ip(),
					issued: kio::clock::wall(),
				},
				&mut self.rng,
			);
			// The connection only started on a config with a token key.
			let Some(token_key) = server_config.token_key.as_deref() else {
				break;
			};
			let new_token = NewToken {
				token: token.encode(token_key).into(),
			};

			if buf.len() + new_token.size() >= max_size {
				space.pending.new_tokens.push(remote_addr);
				break;
			}

			new_token.encode(buf);
			sent.retransmits.get_or_create().new_tokens.push(remote_addr);
			self.stats.frame_tx.new_token += 1;
		}

		// The multipath frames (RFC 10069 section 4), which the many-path route keeps apart from
		// `sent` until the packet is acknowledged or lost
		if space_id == SpaceId::Data
			&& let Some(conn) = R::many(self)
			&& conn.route.pending.due()
		{
			sent.non_retransmits |= conn.populate_multipath(R::id(path), pn, buf, max_size);
		}

		// STREAM and DATAGRAM, interleaved in schedule order
		if space_id == SpaceId::Data {
			let datagrams = self.streams.write_frames(
				buf,
				pre_payload_len..max_size,
				self.config.send_fairness,
				&mut sent.stream_frames,
			);
			sent.non_retransmits |= datagrams > 0;
			// Only a packet with nothing new to send probes, so its STREAM frames are all
			// duplicates
			if bandwidth_probe {
				debug_assert!(sent.stream_frames.is_empty());
				sent.stream_frames = self.bandwidth_probe.write(
					&self.paths[path].spaces[space_id].sent_packets,
					&self.streams,
					buf,
					max_size,
				);
				debug_assert!(
					!sent.stream_frames.is_empty(),
					"a probe found no in-flight data to resend"
				);
				sent.bandwidth_probe = true;
			}
			self.stats.frame_tx.stream += sent.stream_frames.len() as u64;
			self.stats.frame_tx.datagram += datagrams;
		}

		// Bundle the ACK with the other frames when there is room for it
		let any_frames_sent = buf.len() - acks_len > pre_payload_len;
		sent.elicits = any_frames_sent;
		self.bundle_ack(now, path, space_id, any_frames_sent, &mut sent, buf, max_size);
		if DATA
			&& any_frames_sent
			&& space_id == SpaceId::Data
			&& let Some(conn) = R::many(self)
			&& conn.route.abandoned > 0
		{
			conn.populate_abandoned_acks(now, buf, max_size, false);
		}

		if let Some(request) = ack_frequency_update {
			self.paths.for_each_mut(|p| request.apply(&mut p.data));
		}
		sent
	}

	/// The path a packet on `path` in `space` acknowledges with a PATH_ACK, or `None` for an ACK
	///
	/// Path 0 keeps acknowledging with ACK, which RFC 10069 section 2.3 still lets it, so a
	/// connection that negotiated multipath sends what it would without until it opens a path.
	#[inline(always)]
	fn ack_path(path: R::Path, space: SpaceId) -> Option<PathId> {
		(space == SpaceId::Data && path != R::ZERO).then(|| R::id(path))
	}

	/// Write `path`'s PATH_CHALLENGE, for which the packet has room, unless a DATAGRAM goes first
	///
	/// Out of line, as only an unvalidated path has one.
	#[cold]
	#[inline(never)]
	fn write_challenge<const DATA: bool>(
		&mut self,
		now: Instant,
		path: R::Path,
		challenge: Challenge,
		sent: &mut SentFrames,
		buf: &mut Vec<u8>,
		max_size: usize,
	) {
		// Even without one: a batch's first datagram sets the size of the rest, and a challenge in
		// one shorter than `min_mtu` would not validate the path's MTU
		sent.requires_padding = true;
		// The anti-amplification budget still counts nothing of the batch in `buf`, which this
		// packet ends at `max_size` and its tag
		let tag_len = self.spaces[SpaceId::Data]
			.crypto
			.as_ref()
			.unwrap()
			.packet
			.local
			.tag_len();
		let batch = (max_size + tag_len) as u64;
		// A repeat gives way to a DATAGRAM, which cannot be split, that fits only without it, but
		// not with the last the address may be sent: the challenge before could be lost
		if DATA
			&& challenge.repeat_at.is_some_and(|at| now < at)
			&& !self.paths[path]
				.data
				.anti_amplification_blocked(batch + u64::from(self.config.min_mtu))
			&& self
				.streams
				.next_datagram()
				.is_some_and(|frame| (max_size - 8..=max_size).contains(&(buf.len() + frame)))
		{
			return;
		}
		self.paths[path].data.challenge = Some(Challenge {
			// No longer due, so a packet goes out solely for it at most once
			repeat_at: Some(now.saturating_add(self.pto(path, SpaceId::Data))),
			..challenge
		});
		sent.non_retransmits = true;
		sent.path_challenge = true;
		trace!("PATH_CHALLENGE {:08x}", challenge.token);
		buf.write(frame::FrameType::PATH_CHALLENGE);
		buf.write(challenge.token);
		self.stats.frame_tx.path_challenge += 1;
	}

	/// Bundle `path`'s ACK with the other frames of its packet, when `any_frames_sent` and there
	/// is room
	///
	/// This reuses the encryption and protocol overhead, but an ACK for each incoming packet would
	/// waste the peer's resources, so `next_bundled_ack_time` spaces out 1-RTT ACKs sent this way:
	/// the handshake spaces acknowledge every packet at once anyway.
	#[inline(always)]
	#[expect(clippy::too_many_arguments, reason = "the packet being built, passed through")]
	fn bundle_ack(
		&mut self,
		now: Instant,
		path: R::Path,
		space_id: SpaceId,
		any_frames_sent: bool,
		sent: &mut SentFrames,
		buf: &mut Vec<u8>,
		max_size: usize,
	) {
		let timestamps = self.receive_timestamps.as_mut().filter(|_| space_id == SpaceId::Data);
		let p = &mut self.paths[path];
		if any_frames_sent
			&& sent.largest_acked.is_none()
			&& (space_id != SpaceId::Data || p.next_bundled_ack_time.is_some_and(|time| time <= now))
			&& p.spaces[space_id].pending_acks.can_send_with_other_frames()
		{
			Self::try_populate_acks(
				now,
				Self::ack_path(path, space_id),
				p.receiving_ecn,
				timestamps,
				sent,
				&mut p.spaces[space_id],
				buf,
				&mut self.stats.frame_tx,
				max_size,
				0,
				false,
			);
		}
	}

	/// An ack-eliciting packet in which none of the frames planned for it went, but ACKs maybe: it
	/// carries a PING when one fits, and otherwise goes as the packet of ACKs alone it is
	#[cold]
	#[inline(never)]
	fn planned_frames_missing(
		&mut self,
		sent: &mut SentFrames,
		buf: &mut Vec<u8>,
		builder: &mut PacketBuilder<R::Path>,
	) {
		if buf.len() < builder.max_size {
			trace!("PING, as nothing planned went in");
			buf.write(frame::FrameType::PING);
			sent.non_retransmits = true;
			sent.elicits = true;
			self.stats.frame_tx.ping += 1;
		} else {
			trace!("ACKs alone, as nothing planned went in");
			builder.ack_eliciting = false;
		}
	}

	/// Whether `path`'s own acknowledgement in `space_id` fits `room` bytes of frames: its newest
	/// range at least, which is what it leaves out its oldest to fit as
	fn ack_fits(&self, now: Instant, path: R::Path, space_id: SpaceId, room: usize) -> bool {
		let p = &self.paths[path];
		let numbers = &p.spaces[space_id];
		let Some(newest) = numbers.pending_acks.ranges().iter().next_back() else {
			return false;
		};
		let ecn = p.receiving_ecn.then_some(&numbers.ecn_counters);
		let delay = Self::ack_delay_field(now, numbers);
		frame::Ack::newest_size(Self::ack_path(path, space_id), delay, newest, ecn) <= room
	}

	/// The room for frames in a 1-RTT packet on `path` of `size` bytes, given its header and tag
	fn room_1rtt(&self, path: R::Path, cid_len: usize, size: usize) -> usize {
		size.saturating_sub(self.predict_1rtt_overhead(path, cid_len))
	}

	/// Whether a packet of ACKs alone on `path` with `room` bytes of frames carries one of the
	/// acknowledgements due there, its own or, on the data path, an abandoned path's, which only
	/// the data path writes, so it never goes out empty
	#[cold]
	#[inline(never)]
	fn acks_fit_alone<const DATA: bool>(&self, now: Instant, path: R::Path, room: usize) -> bool {
		let numbers = &self.paths[path].spaces[SpaceId::Data];
		(numbers.pending_acks.can_send() && self.ack_fits(now, path, SpaceId::Data, room))
			|| (DATA
				&& R::many_ref(self).is_some_and(|conn| conn.route.abandoned > 0 && conn.abandoned_acks_fit(now, room)))
	}

	/// Write an ACK, or a PATH_ACK of `path`, of the most of `ranges`, the newest, that end by
	/// `max_size`, and whether even the newest one did
	#[cold]
	#[inline(never)]
	fn write_newest_acks(
		path: Option<PathId>,
		delay: u64,
		ranges: &crate::range_set::ArrayRangeSet,
		ecn: Option<&frame::EcnCounts>,
		buf: &mut Vec<u8>,
		max_size: usize,
	) -> bool {
		let start = buf.len();
		let write = |keep: usize, buf: &mut Vec<u8>| {
			let mut newest = crate::range_set::ArrayRangeSet::new();
			for range in ranges.iter().rev().take(keep) {
				newest.insert(range);
			}
			match path {
				Some(path) => frame::PathAck::encode(path, delay, &newest, ecn, buf),
				None => frame::Ack::encode(delay, &newest, ecn, false, buf),
			}
			buf.len() <= max_size
		};
		// The most that fit, by bisection, as each range adds bytes
		let (mut fits, mut over) = (0, ranges.len() + 1);
		while over - fits > 1 {
			let keep = (fits + over) / 2;
			let fit = write(keep, buf);
			buf.truncate(start);
			match fit {
				true => fits = keep,
				false => over = keep,
			}
		}
		fits > 0 && write(fits, buf)
	}

	/// The ACK Delay field for `space`'s acknowledgements now, scaled by the exponent advertised
	#[inline(always)]
	fn ack_delay_field(now: Instant, space: &NumberSpace) -> u64 {
		let delay_micros = space.pending_acks.ack_delay(now).as_micros() as u64;
		// TODO: This should come from `transport::Config` if that gets configurable.
		let ack_delay_exp = TransportParameters::default().ack_delay_exponent;
		delay_micros >> ack_delay_exp.into_inner()
	}

	/// Tries to write pending ACKs into a buffer if there is enough space.
	///
	/// If the ACK frame does not fit into the buffer, the ACK frame will not
	/// be sent at all.
	///
	/// This method assumes ACKs are pending, and should only be called if
	/// `!PendingAcks::ranges().is_empty()` returns `true`.
	///
	/// Receive timestamps leave `reserve` bytes free for the frames that follow. With `trim`, as for
	/// a packet of ACKs alone or an abandoned path's due PATH_ACK, it leaves out its oldest ranges
	/// to fit rather than go missing.
	#[expect(
		clippy::too_many_arguments,
		reason = "an associated function, so a caller can lend it disjoint fields of the connection"
	)]
	fn try_populate_acks(
		now: Instant,
		path: Option<PathId>,
		receiving_ecn: bool,
		timestamps: Option<&mut receive_timestamps::Log>,
		sent: &mut SentFrames,
		space: &mut NumberSpace,
		buf: &mut Vec<u8>,
		stats: &mut FrameStats,
		max_size: usize,
		reserve: usize,
		trim: bool,
	) {
		debug_assert!(!space.pending_acks.ranges().is_empty());

		let ecn = if receiving_ecn { Some(&space.ecn_counters) } else { None };

		let delay_micros = space.pending_acks.ack_delay(now).as_micros() as u64;
		// TODO: This should come from `transport::Config` if that gets configurable.
		let delay = delay_micros >> TransportParameters::default().ack_delay_exponent.into_inner();

		trace!("ACK {:?}, Delay = {}us", space.pending_acks.ranges(), delay_micros);

		let no_acks_len = buf.len();
		let ranges = space.pending_acks.ranges();
		// Timestamps fill the space left after the ranges, rather than a packet of their own
		let mut report = timestamps.as_deref().is_some_and(|log| log.any(ranges));
		match path {
			// Only path 0's ACKs carry receive timestamps, as this end sends no
			// PATH_ACK_RECEIVE_TIMESTAMPS
			Some(path) => frame::PathAck::encode(path, delay as _, ranges, ecn, buf),
			None => frame::Ack::encode(delay as _, ranges, ecn, report, buf),
		}
		// The Receive Timestamps field takes a byte for its count at least; with no room for it,
		// the ACK goes without the field
		let room = max_size.saturating_sub(reserve).saturating_sub(buf.len());
		if report && room == 0 {
			// Only path 0's plain ACK reports them, which this re-encodes as one
			debug_assert!(path.is_none(), "receive timestamps on a PATH_ACK");
			report = false;
			buf.truncate(no_acks_len);
			frame::Ack::encode(delay as _, ranges, ecn, false, buf);
		}
		if buf.len() > max_size {
			// Too many ranges for the room: the newest that fit go alone (RFC 9000 section 13.2.4),
			// unless not even the newest does, so a peer's gaps never keep an ACK from its packet
			buf.truncate(no_acks_len);
			if !trim || !Self::write_newest_acks(path, delay, ranges, ecn, buf, max_size) {
				return;
			}
			if let Some(log) = timestamps {
				log.clear();
			}
			sent.largest_acked = space.pending_acks.ranges().max();
			stats.acks += 1;
			return;
		}
		if let Some(log) = timestamps {
			if report {
				log.encode(ranges, room, buf);
			}
			log.clear();
		}
		sent.largest_acked = space.pending_acks.ranges().max();
		stats.acks += 1;
	}

	fn close_common(&mut self) {
		self.streams.observations = None;
		trace!("connection closed");
		for &timer in &Timer::VALUES {
			self.timers.stop(timer);
		}
		self.paths.for_each_mut(Path::stop_timers);
		// Only this connection read these, and a closed one reads nothing but a close. What the
		// application reads stays until it lets go.
		self.undecryptable = Vec::new();
		self.early_1rtt = Vec::new();
		for space in SpaceId::iter() {
			if let Some(space) = self.spaces.get_mut(space) {
				space.crypto_stream = Assembler::new();
			}
		}
	}

	/// Bound the closing period: three probe timeouts (RFC 9000 section 10.2), but no longer than
	/// this end's own timeout for a silent peer
	fn set_close_timer(&mut self, now: Instant) {
		let limit = match self.streams.waits.is_connected() {
			true => self.config.idle_timeout.unwrap_or(self.config.handshake_timeout),
			false => self.config.handshake_timeout,
		};
		let period = cmp::min(3 * self.max_pto(self.highest_space), limit);
		self.timers.set(Timer::Close, now.saturating_add(period));
	}

	/// Handle transport parameters received from the peer
	fn handle_peer_params(&mut self, params: TransportParameters) -> Result<(), TransportError> {
		if Some(self.orig_rem_cid) != params.initial_src_cid
			|| (self.side.is_client()
				&& (Some(self.initial_dst_cid) != params.original_dst_cid
					|| self.retry_src_cid != params.retry_src_cid))
		{
			return Err(TransportError::TRANSPORT_PARAMETER_ERROR("CID authentication failure"));
		}
		// RFC 10069 section 2.1: paths need connection IDs to tell them apart. An end that keeps
		// one path ignores the parameter, as it would any unknown one.
		if self.config.max_paths.is_some()
			&& params.initial_max_path_id.is_some()
			&& params.initial_src_cid.is_none_or(|cid| cid.is_empty())
		{
			return Err(TransportError::PROTOCOL_VIOLATION(
				"initial_max_path_id with an empty connection ID",
			));
		}

		self.set_peer_params(params);

		Ok(())
	}

	fn set_peer_params(&mut self, params: TransportParameters) {
		// Only path 0 runs the handshake that carries them
		let path = R::ZERO;
		self.streams.set_params(&params);
		self.idle_timeout = negotiate_max_idle_timeout(self.config.max_idle_timeout(), Some(params.max_idle_timeout));
		trace!("negotiated max idle timeout {:?}", self.idle_timeout);
		if let Some(info) = params.preferred_address {
			self.cids[path]
				.remote_mut()
				.insert(NewConnectionId {
					path: None,
					sequence: 1,
					id: info.connection_id,
					reset_token: info.stateless_reset_token,
					retire_prior_to: 0,
				})
				.expect("preferred address CID is the first received, and hence is guaranteed to be legal");
		}
		self.ack_frequency.peer_max_ack_delay = get_max_ack_delay(&params);
		// A timestamp costs at least a byte, so the MTU bounds how many one ACK can carry
		self.receive_timestamps = (params.max_receive_timestamps_per_ack.0 != 0).then(|| {
			receive_timestamps::Log::new(
				params.max_receive_timestamps_per_ack.0,
				params.receive_timestamps_exponent.0,
			)
		});
		self.peer_params = params;
		let data = &mut self.paths[path].data;
		let mtu = data.mtud.current_mtu();
		data.mtud.on_peer_max_udp_payload_size_received(
			u16::try_from(self.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX),
		);
		// A peer limit below the initial MTU shrinks the datagrams the controller sizes its
		// minimum window and pacing burst by
		if data.mtud.current_mtu() != mtu {
			data.congestion.on_mtu_update(data.mtud.current_mtu());
		}
	}

	fn decrypt_packet(
		&mut self,
		now: Instant,
		path: R::Path,
		packet: &mut Packet,
	) -> Result<Option<u64>, Option<TransportError>> {
		let result = packet_crypto::decrypt_packet_body::<R>(
			packet,
			path,
			&self.spaces,
			&self.paths[path].spaces,
			self.key_phase,
			self.prev_crypto.as_ref(),
			self.next_crypto.as_ref(),
			R::phase_start(self, path),
		)?;

		let Some(result) = result else {
			return Ok(None);
		};
		// While the previous keys are kept, where each path began the current phase tells its
		// later packets of the other phase apart from its earlier ones
		if result.current
			&& self.prev_crypto.is_some()
			&& let Some(conn) = R::many(self)
		{
			let p = &mut conn.paths[R::id(path)];
			p.route.phase_start = Some(
				p.route
					.phase_start
					.map_or(result.number, |start| start.min(result.number)),
			);
		}

		if result.outgoing_key_update_acked
			&& let Some(prev) = self.prev_crypto.as_mut()
		{
			prev.end_packet = Some((path, result.number, now));
			self.set_key_discard_timer(packet.header.space());
		}

		if result.incoming_key_update {
			trace!("key update authenticated");
			self.update_keys(Some((path, result.number, now)), true);
			self.set_key_discard_timer(packet.header.space());
		}

		Ok(Some(result.number))
	}

	fn update_keys(&mut self, end_packet: Option<(R::Path, u64, Instant)>, remote: bool) {
		trace!("executing key update");
		// Generate keys for the key phase after the one we're switching to, store them in
		// `next_crypto`, make the contents of `next_crypto` current, and move the current keys into
		// `prev_crypto`.
		let new = self.crypto.next_1rtt_keys().expect("only called for `Data` packets");
		self.key_phase_size = new.local.confidentiality_limit().saturating_sub(KEY_UPDATE_MARGIN);
		let old = mem::replace(
			&mut self
				.spaces
				.data
				.crypto
				.as_mut()
				.unwrap() // safe because update_keys() can only be triggered by short packets
				.packet,
			mem::replace(self.next_crypto.as_mut().unwrap(), new),
		);
		self.spaces.data.sent_with_keys = 0;
		self.prev_crypto = Some(PrevCrypto {
			crypto: old,
			end_packet,
			update_unacked: remote,
		});
		self.key_phase = !self.key_phase;
		if let Some(conn) = R::many(self) {
			conn.paths.for_each_mut(|p| p.route.phase_start = None);
		}
	}

	fn peer_supports_ack_frequency(&self) -> bool {
		self.peer_params.min_ack_delay.is_some()
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn disable_peer_ack_frequency(&mut self) {
		self.peer_params.min_ack_delay = None;
	}

	#[cfg(test)]
	pub(crate) fn set_reordering(&mut self, packets: u32) {
		self.paths[R::ZERO].data.reordering = packets;
	}

	/// The `max_ack_delay` transport parameter the peer advertised
	#[cfg(test)]
	pub(crate) fn peer_max_ack_delay(&self) -> VarInt {
		self.peer_params.max_ack_delay
	}

	#[cfg(test)]
	pub(crate) fn set_peer_min_ack_delay(&mut self, delay: Duration) {
		self.peer_params.min_ack_delay = Some(VarInt::from_u64(delay.as_micros() as u64).unwrap());
	}

	/// Send an IMMEDIATE_ACK frame to the remote endpoint
	///
	/// According to the spec, this will result in an error if the remote endpoint does not support
	/// the Acknowledgement Frequency extension
	#[cfg(test)]
	pub(crate) fn immediate_ack(&mut self) {
		let path = R::data_path(self);
		self.paths[path].spaces[self.highest_space].immediate_ack_pending = true;
	}

	#[cfg(test)]
	pub(crate) fn decode_packet(&self, event: &ConnectionEvent) -> Option<Vec<u8>> {
		let ConnectionEventInner::Datagram(DatagramConnectionEvent {
			first_decode,
			remaining,
			..
		}) = &event.0
		else {
			return None;
		};

		if remaining.is_some() {
			panic!("Packets should never be coalesced in tests");
		}

		let decrypted_header = packet_crypto::unprotect_header(
			first_decode.clone(),
			&self.spaces,
			self.peer_params.stateless_reset_token,
		)?;

		let mut packet = decrypted_header.packet?;
		let path = R::data_path(self);
		packet_crypto::decrypt_packet_body::<R>(
			&mut packet,
			path,
			&self.spaces,
			&self.paths[path].spaces,
			self.key_phase,
			self.prev_crypto.as_ref(),
			self.next_crypto.as_ref(),
			R::phase_start(self, path),
		)
		.ok()?;

		Some(packet.payload.to_vec())
	}

	#[cfg(test)]
	pub(crate) fn largest_received(&self, space: SpaceId) -> Option<u64> {
		Some(self.paths[R::data_path(self)].spaces.get(space)?.rx_packet)
	}

	#[cfg(test)]
	pub(crate) fn forge_packet(&mut self, now: Instant, space: SpaceId, payload: &[u8]) -> Vec<u8> {
		let mut buf = Vec::new();
		let path = R::data_path(self);
		let builder = PacketBuilder::new(
			now,
			path,
			space,
			self.cids[path].remote().active(),
			&mut buf,
			usize::MAX,
			0,
			true,
			self,
		)
		.expect("connection can still send");
		buf.extend_from_slice(payload);
		builder.finish(self, now, &mut buf);
		buf
	}

	/// Packet numbers taken with the current keys of `space`
	#[cfg(test)]
	pub(crate) fn sent_with_keys(&mut self, space: SpaceId) -> &mut u64 {
		&mut self.spaces.get_mut(space).expect("a space not freed").sent_with_keys
	}

	#[cfg(test)]
	pub(crate) fn packet_numbers(&self, space: SpaceId) -> (u64, Option<u64>) {
		let space = &self.paths[R::data_path(self)].spaces[space];
		(space.next_packet_number, space.largest_acked_packet)
	}

	#[cfg(test)]
	pub(crate) fn tracked_packets(&self) -> (usize, usize) {
		let space = &self.paths[R::data_path(self)].spaces[SpaceId::Data];
		(space.sent_packets.range(..).count(), space.lost_packets.len())
	}

	#[cfg(test)]
	pub(crate) fn ecn_counters(&self, space: SpaceId) -> frame::EcnCounts {
		self.paths[R::data_path(self)].spaces[space].ecn_counters
	}

	#[cfg(test)]
	pub(crate) fn has_prev_path(&self) -> bool {
		let path = R::data_path(self);
		self.paths[path].prev.is_some()
	}

	#[cfg(test)]
	pub(crate) fn in_flight_and_window(&self) -> (u64, u64) {
		let path = R::data_path(self);
		(
			self.paths[path].data.in_flight.bytes,
			self.paths[path].data.congestion.window(),
		)
	}

	#[cfg(test)]
	pub(crate) fn pacing_release(&mut self, now: Instant) -> Option<Instant> {
		let path = R::data_path(self);
		// The pacer caps what it waits for at its bucket, so asking for the most it could send
		// waits for a full one
		self.paths[path].data.congestion.pace(now, u64::MAX)
	}

	#[cfg(test)]
	pub(crate) fn bytes_in_flight(&self) -> u64 {
		let path = R::data_path(self);
		self.paths[path].data.in_flight.bytes
	}

	#[cfg(test)]
	pub(crate) fn forget_newest_sent_packet(&mut self) {
		let path = R::data_path(self);
		let sent = &mut self.paths[path].spaces[SpaceId::Data].sent_packets;
		let packet = sent.remove(sent.last().expect("a packet sent")).unwrap();
		self.paths[path].data.remove_in_flight(&packet);
	}

	#[cfg(test)]
	pub(crate) fn window_state(&self) -> WindowState {
		let path = R::data_path(self);
		WindowState {
			window: self.paths[path].data.congestion.window(),
			in_flight: self.paths[path].data.in_flight.bytes,
			probing: self.paths[path].keep_alive_probe
				|| SpaceId::iter()
					.filter_map(|space| self.paths[path].spaces.get(space))
					.any(|space| space.loss_probes > 0),
			probes: self.paths[path].stats.sent_plpmtud_probes + self.paths[path].stats.sent_bandwidth_probes,
		}
	}

	#[cfg(test)]
	pub(crate) fn congestion_window(&self) -> u64 {
		let path = R::data_path(self);
		self.paths[path]
			.data
			.congestion
			.window()
			.saturating_sub(self.paths[path].data.in_flight.bytes)
	}

	#[cfg(test)]
	pub(crate) fn receive_rate_deadline(&self) -> Option<Instant> {
		self.streams.receive_rate_deadline()
	}

	#[cfg(test)]
	pub(crate) fn is_idle(&self) -> bool {
		if self.streams.receive_rate_deadline().is_some() {
			return false;
		}
		// The timers that keep no connection busy, which the idle timer outlasts if nothing else
		let conn = Timer::VALUES
			.into_iter()
			.filter(|t| !matches!(t, Timer::Idle | Timer::PushNewCid | Timer::KeyDiscard | Timer::Stale))
			.filter_map(|t| self.timers.get(t));
		// A path's own idle timer keeps nothing busy, but freeing an abandoned path does
		let paths = self.paths.fold(None, |next: Option<Instant>, p| {
			PathTimer::VALUES
				.into_iter()
				.filter(|&t| t != PathTimer::KeepAlive)
				.filter_map(|t| p.timers.get(t))
				.chain(p.route.next_timeout().filter(|_| !p.is_open()))
				.chain(p.route.pacing())
				.chain(next)
				.min()
		});
		let busy = conn.chain(paths).min();
		busy.is_none_or(|busy| self.timers.get(Timer::Idle).is_some_and(|idle| idle <= busy))
	}

	#[cfg(test)]
	pub(crate) fn using_ecn(&self) -> bool {
		let path = R::data_path(self);
		self.paths[path].data.sending_ecn
	}

	#[cfg(test)]
	pub(crate) fn set_anti_amplification_budget(&mut self, budget: u64) {
		let path = R::data_path(self);
		assert!(
			!self.paths[path].data.validated,
			"a validated path has no anti-amplification limit"
		);
		self.paths[path].data.total_sent = self.paths[path].data.total_recvd * 3 - budget;
	}

	#[cfg(test)]
	pub(crate) fn total_recvd(&self) -> u64 {
		let path = R::data_path(self);
		self.paths[path].data.total_recvd
	}

	#[cfg(test)]
	pub(crate) fn active_local_cid_seq(&self) -> (u64, u64) {
		self.cids[R::ZERO].local.active_seq()
	}

	#[cfg(test)]
	pub(crate) fn rotate_local_cid(&mut self, v: u64, now: Instant) {
		let n = self.cids[R::ZERO].local.assign_retire_seq(v);
		self.cids[R::ZERO].local.request(n);
		self.endpoint_events
			.push_back(EndpointEventInner::NeedIdentifiers(PathId::ZERO, now, n));
		// Moving Retire Prior To can leave no expiry due, which `Timer::PushNewCid` must follow
		self.reset_cid_retirement();
	}

	#[cfg(test)]
	pub(crate) fn active_rem_cid_seq(&self) -> u64 {
		self.cids[R::ZERO].remote().active_seq()
	}

	#[cfg(test)]
	pub(crate) fn path_mtu(&self) -> u16 {
		let path = R::data_path(self);
		self.paths[path].data.current_mtu()
	}

	/// Whether we have 1-RTT data to send
	///
	/// See also `self.space(SpaceId::Data).can_send()`
	#[inline]
	fn can_send_1rtt<const DATA: bool>(&self, path: &Path<R>, max_size: usize) -> bool {
		(DATA && (self.streams.can_send_frames(max_size) || self.streams.owes_streams_blocked())) || path.probes_due()
	}

	/// Record why the connection was lost, failing every wait once it drains what it can
	///
	/// The first reason sticks, as [`Self::error`] and [`Self::poll_closed`] report it.
	fn lose(&mut self, reason: Error) {
		self.streams.waits.lose(reason);
		R::lost(self);
	}

	/// Terminate the connection instantly, without sending a close packet
	fn kill(&mut self, reason: Error) {
		self.close_common();
		self.lose(reason);
		self.drain();
	}

	/// Finish the connection, telling the endpoint to free its handle
	///
	/// The one place that does, so the endpoint hears it once.
	fn drain(&mut self) {
		if !self.state.drain() {
			return;
		}
		// A close sent earlier may have started it
		self.timers.stop(Timer::Close);
		self.report_draining();
		self.endpoint_events.push_back(EndpointEventInner::Drained);
	}

	/// Tell the endpoint the connection is no longer active, the first time it stops being so
	fn report_draining(&mut self) {
		if !mem::replace(&mut self.draining_reported, true) {
			self.endpoint_events.push_back(EndpointEventInner::Draining);
		}
	}

	pub fn current_mtu(&self) -> u16 {
		let path = R::data_path(self);
		self.paths[path].data.current_mtu()
	}

	/// Size of non-frame data for a 1-RTT packet naming a `cid_len`-byte connection ID
	///
	/// Quantifies space consumed by the QUIC header and AEAD tag. All other bytes in a packet are
	/// frames. Changes if the length of the remote connection ID changes, which is expected to be
	/// rare. Also changes unpredictably with the encoding of `path`'s next packet number, which
	/// follows its latency and packet loss.
	fn predict_1rtt_overhead(&self, path: R::Path, cid_len: usize) -> usize {
		let p = &self.paths[path];
		let numbers = &p.spaces[SpaceId::Data];
		let pn = p.packet_number_filter.peek(numbers);
		// A number too far ahead to encode closes the connection before it is sent
		let pn_len = PacketNumber::new(pn, numbers.largest_acked_packet.unwrap_or(0)).map_or(4, PacketNumber::len);
		self.spaces.data.overhead_1rtt(cid_len, pn_len)
	}

	/// Mark the path as validated, and enqueue NEW_TOKEN frames to be sent as appropriate
	fn on_path_validated(&mut self, path: R::Path) {
		// Every Handshake packet proves the same address. Issue its tokens only once.
		if mem::replace(&mut self.paths[path].data.validated, true) {
			return;
		}
		let ConnectionSide::Server { server_config } = &self.side else {
			return;
		};
		let new_tokens = &mut self.spaces.data.pending.new_tokens;
		for _ in 0..server_config.validation_token.sent {
			new_tokens.push(self.paths[path].data.remote);
		}
	}
}

impl<R: Route> fmt::Debug for Conn<R> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		let state = match self.state.phase() {
			Phase::Handshake(_) => "handshake",
			Phase::Established => "established",
			Phase::Closed { .. } => "closed",
			Phase::Draining { .. } => "draining",
			Phase::Drained => "drained",
		};
		f.debug_struct("Connection")
			.field("handshake_cid", &self.handshake_cid)
			.field("side", &self.side.side())
			.field("state", &state)
			.field("draining_reported", &self.draining_reported)
			.finish()
	}
}

/// What the congestion controller held data back on
#[derive(Debug, Clone, Copy)]
enum CongestionLimit {
	/// The congestion window had no room for another datagram
	Window,
	/// The pacer holds the next send until then
	Pacing { until: Instant },
}

/// Fields of `Connection` specific to it being client-side or server-side
enum ConnectionSide {
	Client {
		/// Sent in every outgoing Initial packet. Always empty after Initial keys are discarded
		token: Bytes,
		token_store: Arc<dyn TokenStore>,
		server_name: String,
	},
	Server {
		server_config: Arc<server::Config>,
	},
}

impl ConnectionSide {
	fn remote_may_migrate(&self) -> bool {
		match self {
			Self::Server { server_config } => server_config.migration,
			Self::Client { .. } => false,
		}
	}

	fn is_client(&self) -> bool {
		self.side().is_client()
	}

	fn is_server(&self) -> bool {
		self.side().is_server()
	}

	fn side(&self) -> Side {
		match *self {
			Self::Client { .. } => Side::Client,
			Self::Server { .. } => Side::Server,
		}
	}
}

impl From<SideArgs> for ConnectionSide {
	fn from(side: SideArgs) -> Self {
		match side {
			SideArgs::Client {
				token_store,
				server_name,
			} => Self::Client {
				token: token_store.take(&server_name).unwrap_or_default(),
				token_store,
				server_name,
			},
			SideArgs::Server {
				server_config,
				pref_addr_cid: _,
				path_validated: _,
			} => Self::Server { server_config },
		}
	}
}

/// Parameters to `Connection::new` other than the TLS session
pub(crate) struct ConnectionArgs {
	pub(crate) grease_quic_bit: bool,
	pub(crate) transport_config: Arc<transport::Config>,
	/// Destination CID of the first Initial packet sent by the client
	pub(crate) init_cid: ConnectionId,
	/// CID initially issued to the peer for addressing this connection
	pub(crate) loc_cid: ConnectionId,
	/// CID initially issued by the peer for addressing it
	pub(crate) rem_cid: ConnectionId,
	pub(crate) remote: SocketAddr,
	pub(crate) local_ip: Option<IpAddr>,
	pub(crate) local_cid_len: usize,
	pub(crate) local_cid_lifetime: Option<Duration>,
	pub(crate) now: Instant,
	pub(crate) version: Version,
	pub(crate) allow_mtud: bool,
	pub(crate) rng_seed: [u8; 32],
	pub(crate) side_args: SideArgs,
}

/// Parameters to `Connection::new` specific to it being client-side or server-side
pub(crate) enum SideArgs {
	Client {
		token_store: Arc<dyn TokenStore>,
		server_name: String,
	},
	Server {
		server_config: Arc<server::Config>,
		pref_addr_cid: Option<ConnectionId>,
		path_validated: bool,
	},
}

impl SideArgs {
	pub(crate) fn pref_addr_cid(&self) -> Option<ConnectionId> {
		match *self {
			Self::Client { .. } => None,
			Self::Server { pref_addr_cid, .. } => pref_addr_cid,
		}
	}

	pub(crate) fn path_validated(&self) -> bool {
		match *self {
			Self::Client { .. } => true,
			Self::Server { path_validated, .. } => path_validated,
		}
	}

	pub(crate) fn side(&self) -> Side {
		match *self {
			Self::Client { .. } => Side::Client,
			Self::Server { .. } => Side::Server,
		}
	}
}

/// Reasons why a connection might be lost
#[derive(Debug, Error, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
	/// The peer doesn't implement any supported version
	#[error("peer doesn't implement any supported version")]
	VersionMismatch,
	/// The peer violated the QUIC specification as understood by this implementation
	#[error(transparent)]
	TransportError(#[from] TransportError),
	/// The peer's QUIC stack aborted the connection automatically
	#[error("aborted by peer: {0}")]
	ConnectionClosed(frame::ConnectionClose),
	/// The peer closed the connection
	#[error("closed by peer: {0}")]
	ApplicationClosed(frame::ApplicationClose),
	/// The peer is unable to continue processing this connection, usually due to having restarted
	#[error("reset by peer")]
	Reset,
	/// Communication with the peer has lapsed for longer than the negotiated idle timeout
	///
	/// A reachable peer answers our PINGs, so this means the path or the peer went away. See also
	/// [`transport::Config::idle_timeout`] and [`Limits::ping_interval`](crate::Limits::ping_interval).
	#[error("timed out")]
	TimedOut,
	/// The handshake did not finish within [`transport::Config::handshake_timeout`]
	#[error("handshake timed out")]
	HandshakeTimeout,
	/// The local application closed the connection
	#[error("closed locally: {reason} (code {code})")]
	LocallyClosed {
		/// The application error code the close sent
		code: VarInt,
		/// The reason the close sent
		reason: String,
	},
	/// The connection could not be created because not enough of the CID space is available
	///
	/// Try using longer connection IDs.
	#[error("CIDs exhausted")]
	CidsExhausted,
}

impl From<Close> for Error {
	fn from(x: Close) -> Self {
		match x {
			Close::Connection(reason) => Self::ConnectionClosed(reason),
			Close::Application(reason) => Self::ApplicationClosed(reason),
		}
	}
}

// For compatibility with API consumers
impl From<Error> for io::Error {
	fn from(x: Error) -> Self {
		use Error::*;
		let kind = match x {
			TimedOut | HandshakeTimeout => io::ErrorKind::TimedOut,
			Reset => io::ErrorKind::ConnectionReset,
			ApplicationClosed(_) | ConnectionClosed(_) => io::ErrorKind::ConnectionAborted,
			TransportError(_) | VersionMismatch | LocallyClosed { .. } | CidsExhausted => io::ErrorKind::Other,
		};
		Self::new(kind, x)
	}
}

/// Whose handshake CRYPTO a peer's packet showed is missing
#[derive(Debug, Clone, Copy)]
enum Missing {
	/// Ours: the peer probed without moving its handshake forward
	Ours,
	/// The peer's: it sent what follows CRYPTO we never got
	Theirs,
}

/// What loss detection reads and changes, borrowed apart from a connection on either route
///
/// Both routes call one [`detect_lost_packets`] with it, so that body stays in one place out of
/// line: inlined into each route, every helper it calls on the sent and lost history would have a
/// second caller, which LLVM moves out of line for the one-path route too. What a route keeps per
/// lost packet beyond this joins it here.
struct LossContext<'a> {
	now: Instant,
	/// The encryption level whose packets are judged
	space_id: SpaceId,
	/// Whether an ACK prompted detection, which only then judges persistent congestion
	due_to_ack: bool,
	/// How far apart two lost ack-eliciting packets show persistent congestion
	congestion_period: Duration,
	/// How many RTTs after it was sent a packet below the largest acknowledged counts as lost
	time_threshold: f32,
	/// The path the packets were sent on, as the ACK frequency state knows it
	path: PathId,
	space: &'a mut NumberSpace,
	/// The path's current 4-tuple
	data: &'a mut PathData,
	/// The 4-tuple before it, while what it sent may still be in flight
	prev: Option<&'a mut PathData>,
	stats: &'a mut PathStats,
	/// What the connection sends again at this encryption level
	pending: &'a mut spaces::Retransmits,
	streams: &'a mut StreamsState,
	ack_frequency: &'a mut AckFrequencyState,
	qlog: &'a QlogSink,
	orig_rem_cid: ConnectionId,
}

/// Declare lost the packets of `cx.space` that RFC 9002 section 6.1 counts as lost, arming the
/// time threshold for the rest, and answer each loss
///
/// Returns whether the current 4-tuple's MTU discovery found a black hole, after which the
/// datagrams queued over its new MTU are to be dropped.
#[inline(never)]
fn detect_lost_packets(cx: LossContext<'_>) -> bool {
	let LossContext {
		now,
		space_id: pn_space,
		due_to_ack,
		congestion_period,
		time_threshold,
		path,
		space,
		data,
		mut prev,
		stats,
		pending,
		streams,
		ack_frequency,
		qlog,
		orig_rem_cid,
	} = cx;
	let mut lost_packets = Vec::<u64>::new();
	let mut lost_mtu_probes = [None; 2];
	// The previous path's probe too, which stays that path's
	let in_flight_mtu_probes = [
		data.mtud.in_flight_mtu_probe(pn_space),
		prev.as_deref().and_then(|prev| prev.mtud.in_flight_mtu_probe(pn_space)),
	];
	let rtt = data.rtt.conservative();
	let loss_delay = cmp::max(rtt.mul_f32(time_threshold), TIMER_GRANULARITY);

	let largest_acked_packet = space.largest_acked_packet.unwrap();
	let packet_threshold = u64::from(data.reordering);
	let mut size_of_lost_packets = 0u64;

	// InPersistentCongestion: Determine if all packets in the time period before the newest
	// lost packet, including the edges, are marked lost.
	let mut persistent_congestion_start: Option<Instant> = None;
	let mut prev_packet = None;
	let mut in_persistent_congestion = false;
	space.loss_time = None;

	for (packet, info) in space.sent_packets.range(0..largest_acked_packet) {
		if prev_packet != Some(packet.wrapping_sub(1)) {
			// An intervening packet was acknowledged
			persistent_congestion_start = None;
		}

		// Packets sent before now - loss_delay are deemed lost.
		// However, we avoid this subtraction as it can panic and there's no
		// saturating equivalent of this substraction operation with a Duration.
		let packet_too_old = now.saturating_duration_since(info.time_sent) >= loss_delay;
		if packet_too_old || largest_acked_packet >= packet + packet_threshold {
			if let Some(i) = in_flight_mtu_probes.iter().position(|&probe| probe == Some(packet)) {
				// Lost MTU probes are not included in `lost_packets`, because they should not
				// trigger a congestion control response
				lost_mtu_probes[i] = Some(packet);
			} else {
				lost_packets.push(packet);
				size_of_lost_packets += info.size as u64;
				// A packet sent before a swap, its stamp cleared, takes no part: the controller
				// swapped in hears nothing of a blackout that began before it
				if info.ack_eliciting && due_to_ack && info.congestion.is_some() {
					match persistent_congestion_start {
						// Two ACK-eliciting packets lost more than congestion_period apart, with no
						// ACKed packets in between
						Some(start) if info.time_sent.saturating_duration_since(start) > congestion_period => {
							in_persistent_congestion = true;
						}
						// Persistent congestion must start after the first RTT sample
						None if data
							.first_packet_after_rtt_sample
							.is_some_and(|x| x < (pn_space, packet)) =>
						{
							persistent_congestion_start = Some(info.time_sent);
						}
						_ => {}
					}
				}
			}
		} else {
			let next_loss_time = info.time_sent.saturating_add(loss_delay);
			space.loss_time = Some(space.loss_time.map_or(next_loss_time, |x| cmp::min(x, next_loss_time)));
			persistent_congestion_start = None;
		}

		prev_packet = Some(packet);
	}

	// Forget the losses we reasonably think will never arrive late, by `msquic`'s criterion: two
	// probe timeouts after the packet was sent.
	space.lost_packets.expire(now, 2 * data.rtt.pto_base());

	// The 4-tuple a packet was sent on: the previous one if it went there, otherwise the current
	// one
	fn sent_on<'a>(data: &'a mut PathData, prev: Option<&'a mut PathData>, generation: u64) -> &'a mut PathData {
		match prev {
			Some(prev) if prev.generation() == generation => prev,
			_ => data,
		}
	}

	let mut black_hole = false;
	// OnPacketsLost
	if !lost_packets.is_empty() {
		let mut lost = Vec::new();
		stats.lost_packets += lost_packets.len() as u64;
		stats.lost_bytes += size_of_lost_packets;
		trace!("packets lost: {:?}, bytes lost: {}", lost_packets, size_of_lost_packets);

		// A packet from another path carries another controller's state. While the path
		// validates, its controller hears no loss, as it hears no ACK (see `on_packet_acked`):
		// losses alone read as a path that delivers nothing.
		let generation = data.generation();
		let controller = data.challenge.is_none();
		// Older records make room before these, so a detection's own losses are always recorded
		let (prev_window, prev_in_flight) = prev
			.as_deref()
			.map_or((0, 0), |prev| (prev.congestion.window(), prev.in_flight.bytes));
		let window = data.congestion.window().saturating_add(prev_window);
		let in_flight = data.in_flight.bytes.saturating_add(prev_in_flight);
		// Whether a packet may carry a mark that isn't the running controller's
		let since = space.controller_since;
		let prior = |path_generation: u64, packet: u64| path_generation != generation || packet < since;
		let mut prior_forgotten = 0;
		space.lost_packets.make_room(now, window, in_flight, |lost| {
			prior_forgotten += u64::from(lost.ecn && prior(lost.path_generation, lost.number));
		});
		for &packet in &lost_packets {
			let info = space.sent_packets.remove(packet).unwrap(); // safe: lost_packets is populated just above
			let state = info
				.congestion
				.filter(|_| controller && info.path_generation == generation);
			if let Some(state) = state {
				lost.push(congestion::Lost::new(info.time_sent, info.size, state));
			}
			qlog.emit_packet_lost(packet, &info, loss_delay, pn_space, now, orig_rem_cid);

			// Visit the 4-tuples from newest to oldest to find the one `packet` was sent on
			if !data.remove_in_flight(&info)
				&& let Some(prev) = prev.as_deref_mut()
			{
				prev.remove_in_flight(&info);
			}
			// A probe's duplicates leave the loss of their data to the originals
			if !info.bandwidth_probe {
				for frame in info.stream_frames {
					streams.retransmit(frame);
				}
			}
			let tuple = sent_on(data, prev.as_deref_mut(), info.path_generation);
			if pn_space == SpaceId::Data {
				ack_frequency.on_lost(path, packet);
				if let Report::Sent { sequence, packet: sent } = tuple.report
					&& sent == packet
				{
					tuple.report = Report::Pending(sequence);
				}
			}
			pending.requeue(info.retransmits, streams);
			// Judged against the ACKs of the path that sent it, which `on_ack` feeds the same way
			tuple.mtud.on_non_probe_lost(pn_space, packet, info.size);

			// A packet that never counted in flight, such as one of ACKs alone, has no loss to answer
			if info.size != 0 {
				space.lost_packets.insert(lost_packets::LostPacket {
					number: packet,
					time_sent: info.time_sent,
					path_generation: info.path_generation,
					size: info.size,
					ecn: info.ecn,
					answered: state.is_some(),
				});
			} else {
				prior_forgotten += u64::from(info.ecn && prior(info.path_generation, packet));
			}
		}
		space.ecn_prior_forgotten += prior_forgotten;

		if data.mtud.black_hole_detected(now) {
			stats.black_holes_detected += 1;
			data.congestion.on_mtu_update(data.mtud.current_mtu());
			black_hole = true;
		}
		// The previous path's losses close their burst there, and judge only its own MTU
		if let Some(prev) = prev.as_deref_mut()
			&& prev.mtud.black_hole_detected(now)
		{
			stats.black_holes_detected += 1;
			prev.congestion.on_mtu_update(prev.mtud.current_mtu());
		}

		// Don't apply congestion penalty for lost ack-only packets
		if !lost.is_empty() {
			stats.congestion_events += 1;
			let mut event = congestion::Loss::new(now, &lost, data.in_flight.bytes);
			event.persistent = in_persistent_congestion;
			data.delivery.on_loss(&event);
			data.congestion.on_loss(event, &data.delivery);
		}
	}

	// Handle a lost MTU probe, which only the Data space carries
	for packet in lost_mtu_probes.into_iter().flatten() {
		let info = space.sent_packets.remove(packet).unwrap(); // safe: lost_mtu_probes is omitted from lost_packets, and therefore must not have been removed yet
		if !data.remove_in_flight(&info)
			&& let Some(prev) = prev.as_deref_mut()
		{
			prev.remove_in_flight(&info);
		}
		sent_on(data, prev.as_deref_mut(), info.path_generation)
			.mtud
			.on_probe_lost();
		stats.lost_plpmtud_probes += 1;
	}
	black_hole
}

fn get_max_ack_delay(params: &TransportParameters) -> Duration {
	Duration::from_micros(params.max_ack_delay.0 * 1000)
}

// Prevents overflow and improves behavior in extreme circumstances
const MAX_BACKOFF_EXPONENT: u32 = 16;

/// The most an established connection's probe timeout backs off, 2^this times its base
///
/// RFC 9002 §6.2.1 doubles it without bound, but nothing arrives during an outage, so only a
/// probe finds a path that came back: unbounded, a 5 s outage leaves the path unused for about
/// 2 s after its return, which costs a trunk under a short playout delay. Persistent congestion
/// still collapses the window, and the idle timeout still closes a path that stays dead. A probe
/// timeout at the cap sends a keep-alive's bare PING rather than data.
const MAX_DATA_BACKOFF_EXPONENT: u32 = 2;

/// Maximum number of 1-RTT packets buffered while the handshake completes
const MAX_EARLY_1RTT_PACKETS: usize = 16;

/// Maximum number of packets buffered until the keys of their packet number space are available
const MAX_UNDECRYPTABLE_PACKETS: usize = 4;

/// What a packet's handling leaves for the datagram it came in
#[must_use]
enum Step {
	/// Its next packet, if any
	Next,
	/// This packet completed the handshake having negotiated multipath: the rest waits until the
	/// connection moves to the many-path route
	Promote,
}

/// The rest of a datagram whose packet completed the handshake having negotiated multipath,
/// which [`Connection`] hands the connection once it moved to the many-path route
#[must_use]
pub(crate) struct Promote {
	now: Instant,
	arrival: Option<Instant>,
	remote: SocketAddr,
	local_ip: Option<IpAddr>,
	ecn: Option<EcnCodepoint>,
	/// The packets coalesced after that one
	rest: Option<BytesMut>,
	was_anti_amplification_blocked: bool,
}

/// Recovery and timers run at processing time, but an ACK's round trip ended at receipt,
/// even when the packet had to wait for the client's Finished.
#[derive(Clone, Copy)]
struct PacketTime {
	now: Instant,
	received: Instant,
}

impl PacketTime {
	fn live(now: Instant) -> Self {
		Self { now, received: now }
	}
}

/// An authenticated 1-RTT packet received before the handshake completed
struct EarlyPacket {
	received: Instant,
	arrival: Option<Instant>,
	remote: SocketAddr,
	local_ip: Option<IpAddr>,
	ecn: Option<EcnCodepoint>,
	number: u64,
	packet: Packet,
}

/// A packet received before the keys of its packet number space were available
struct UndecryptablePacket {
	received: Instant,
	arrival: Option<Instant>,
	path: PathId,
	remote: SocketAddr,
	local_ip: Option<IpAddr>,
	ecn: Option<EcnCodepoint>,
	packet: PartialDecode,
}

/// A connection's congestion window as a test's observer sees it
#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowState {
	pub(crate) window: u64,
	pub(crate) in_flight: u64,
	/// Whether a loss probe is owed, which may cross the window
	pub(crate) probing: bool,
	/// The MTU and bandwidth probes sent so far, which the window does not bound
	pub(crate) probes: u64,
}

/// Minimal remaining size to allow packet coalescing, excluding cryptographic tag
///
/// This must be at least as large as the header for a well-formed empty packet to be coalesced,
/// plus some space for frames. We only care about handshake headers because short header packets
/// necessarily have smaller headers, and initial packets are only ever the first packet in a
/// datagram (because we coalesce in ascending packet space order and the only reason to split a
/// packet is when packet space changes).
const MIN_PACKET_SPACE: usize = MAX_HANDSHAKE_HEADER_SIZE + 32;

/// A 1-RTT packet of at least this size has room for the newest range of any acknowledgement:
/// the largest header and tag, and a PATH_ACK_ECN of one range with every field at its widest
const MIN_ACKS_ALONE_SPACE: usize = 1 + MAX_CID_SIZE + 4 + 16 + 1 + 8 + 8 + 8 + 1 + 8 + 3 * 8;

/// [`MIN_PACKET_SPACE`] for a 1-RTT packet starting its own datagram, whose short header leaves
/// the same room for frames
///
/// An unvalidated path's datagram may be this small, as one answering a migrated peer's PING.
const MIN_SHORT_PACKET_SPACE: usize = 1 + MAX_CID_SIZE + 4 + 32;

/// The most bare PING probes, keep-alive or past the PTO backoff cap, kept in the sent history:
/// only the latest 32 of a path's, however many an outage sends, so about 1.5 KB past the
/// congestion window from a peer that keeps talking without acknowledging
const MAX_TRACKED_PROBES: usize = 32;

/// The most a keep-alive probe takes, which the send rate cap must allow before it goes: a short
/// header, a PING, optional IMMEDIATE_ACK, header protection padding, and a 16-byte AEAD tag
const KEEP_ALIVE_PROBE_SIZE: u64 = (1 + MAX_CID_SIZE + 4 + 6 + 16) as u64;

/// The least room a packet in `space` needs, excluding its tag
fn min_packet_space(space: SpaceId) -> usize {
	match space {
		SpaceId::Data => MIN_SHORT_PACKET_SPACE,
		SpaceId::Initial | SpaceId::Handshake => MIN_PACKET_SPACE,
	}
}

/// Largest amount of space that could be occupied by a Handshake packet's header
///
/// Excludes packet-type-specific fields such as packet number or Initial token
// https://www.rfc-editor.org/rfc/rfc9000.html#name-handshake-packet: flags + version + dcid len + dcid +
// scid len + scid + length + pn
const MAX_HANDSHAKE_HEADER_SIZE: usize =
	1 + 4 + 1 + MAX_CID_SIZE + 1 + MAX_CID_SIZE + VarInt::from_u32(u16::MAX as u32).size() + 4;

/// Perform key updates this many packets before the AEAD confidentiality limit.
///
/// Chosen arbitrarily, intended to be large enough to prevent spurious connection loss.
const KEY_UPDATE_MARGIN: u64 = 10_000;

#[derive(Default)]
struct SentFrames {
	retransmits: ThinRetransmits,
	largest_acked: Option<u64>,
	stream_frames: StreamMetaVec,
	/// Whether `stream_frames` only resend in-flight data, to probe for bandwidth
	bandwidth_probe: bool,
	/// Whether the packet contains non-retransmittable frames (like datagrams)
	non_retransmits: bool,
	requires_padding: bool,
	/// Whether the packet carries the current path's PATH_CHALLENGE
	path_challenge: bool,
	/// Whether the packet goes to an address off the path, unmarked for ECN
	off_path: bool,
	/// Whether it carries a frame besides acknowledgements, as [`Conn::populate_packet`] wrote it
	elicits: bool,
}

impl SentFrames {
	/// Returns whether the packet contains only ACKs
	fn is_ack_only(&self, streams: &StreamsState) -> bool {
		self.largest_acked.is_some()
			&& !self.non_retransmits
			&& self.stream_frames.is_empty()
			&& self.retransmits.is_empty(streams)
	}
}

/// Compute the negotiated idle timeout based on local and remote max_idle_timeout transport parameters.
///
/// According to the definition of max_idle_timeout, a value of `0` means the timeout is disabled; see <https://www.rfc-editor.org/rfc/rfc9000#section-18.2-4.4.1.>
///
/// According to the negotiation procedure, either the minimum of the timeouts or one specified is used as the negotiated value; see <https://www.rfc-editor.org/rfc/rfc9000#section-10.1-2.>
///
/// Returns the negotiated idle timeout as a `Duration`, or `None` when both endpoints have opted out of idle timeout.
fn negotiate_max_idle_timeout(x: Option<VarInt>, y: Option<VarInt>) -> Option<Duration> {
	match (x, y) {
		(Some(VarInt(0)) | None, Some(VarInt(0)) | None) => None,
		(Some(VarInt(0)) | None, Some(y)) => Some(Duration::from_millis(y.0)),
		(Some(x), Some(VarInt(0)) | None) => Some(Duration::from_millis(x.0)),
		(Some(x), Some(y)) => Some(Duration::from_millis(cmp::min(x, y).0)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		client,
		endpoint::{self, Dial, Endpoint},
	};

	fn client_config() -> client::Config {
		let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
		let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&key).unwrap();
		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert.der().clone()).unwrap();
		client::Config::with_root_certificates(Arc::new(roots)).unwrap()
	}

	#[test]
	fn unnumbered_packets_do_not_extend_idle() {
		let config = client_config();
		let mut endpoint = Endpoint::new(endpoint::Config::default(), true).unwrap();
		let now = Instant::ZERO;
		let (_, mut conn) = endpoint
			.connect(
				now,
				Dial {
					config: &config,
					remote: "[::1]:4433".parse().unwrap(),
					server_name: "localhost",
				},
			)
			.unwrap();
		let conn = conn.one();
		let later = Duration::from_secs(1);

		let handshake_deadline = conn.timers.get(Timer::Idle);
		let now = now.saturating_add(later);
		conn.on_packet_authenticated(
			PacketTime::live(now),
			route::OnlyPath,
			SpaceId::Initial,
			None,
			None,
			false,
		);
		assert_eq!(conn.timers.get(Timer::Idle), handshake_deadline);

		conn.state.establish();
		conn.idle_timeout = Some(Duration::from_secs(10));
		conn.on_packet_authenticated(
			PacketTime::live(now),
			route::OnlyPath,
			SpaceId::Data,
			None,
			Some(0),
			false,
		);
		let deadline = conn.timers.get(Timer::Idle).unwrap();
		conn.permit_idle_reset = false;

		// Version Negotiation and Retry go through the receive accounting without a packet number.
		conn.on_packet_authenticated(
			PacketTime::live(now.saturating_add(later)),
			route::OnlyPath,
			SpaceId::Initial,
			None,
			None,
			false,
		);
		assert_eq!(conn.timers.get(Timer::Idle), Some(deadline));
		assert!(!conn.permit_idle_reset);
		conn.handle_timeout(deadline);
		assert!(matches!(conn.error(), Some(Error::TimedOut)));
	}

	#[test]
	fn large_initial_token_leaves_room_for_close() {
		let config = client_config();
		// With 40 bytes of header overhead, a 16-byte tag, and a 35-byte ACK,
		// a 1084-byte token leaves exactly ConnectionClose::SIZE_BOUND bytes.
		for (token_len, ack_fits) in [
			(1083, true),
			(1084, true),
			(1085, false),
			(1100, false),
			// Exactly enough frame space for CONNECTION_CLOSE alone.
			(1119, false),
		] {
			config.token_store.insert("localhost", vec![0; token_len].into());
			let mut endpoint = Endpoint::new(endpoint::Config::default(), true).unwrap();
			let now = Instant::now();
			let (_, mut conn) = endpoint
				.connect(
					now,
					Dial {
						config: &config,
						remote: "[::1]:4433".parse().unwrap(),
						server_name: "localhost",
					},
				)
				.unwrap();
			let conn = conn.one();
			let keys = conn.crypto.initial_keys(conn.initial_dst_cid, Side::Server);
			let space = &mut conn.paths[route::OnlyPath].spaces[SpaceId::Initial];
			for pn in (0..32).step_by(2) {
				space.pending_acks.insert_one(pn, now);
				space.dedup.insert(pn);
				space.pending_acks.packet_received(now, pn, true, &space.dedup);
			}
			conn.close(now, 0u32.into(), String::new());
			let mut buf = Vec::new();
			assert!(conn.transmit(now, 1, &mut buf).is_some());
			assert!(buf.len() <= 1200);
			assert!(matches!(conn.state.phase(), Phase::Closed { send_close: false, .. }));

			let (packet, rest) =
				PartialDecode::new(buf.as_slice().into(), &FixedLengthConnectionIdParser::new(0), false).unwrap();
			assert!(rest.is_none());
			let mut packet = packet.finish(Some(&*keys.header.remote)).unwrap();
			assert_eq!(packet.header_data.len(), 40 + token_len);
			keys.packet
				.remote
				.decrypt(crate::path::Id::ZERO, 0, &packet.header_data, &mut packet.payload)
				.unwrap();
			let mut frames = frame::Iter::new(packet.payload.freeze(), false)
				.unwrap()
				.map(Result::unwrap)
				.filter(|frame| !matches!(frame, Frame::Padding));
			if ack_fits {
				assert!(matches!(frames.next(), Some(Frame::Ack(_))), "token {token_len}");
			}
			assert!(
				matches!(
					frames.next(),
					Some(Frame::Close(Close::Connection(frame::ConnectionClose {
						error_code: TransportErrorCode::APPLICATION_ERROR,
						..
					})))
				),
				"token {token_len}"
			);
			assert!(frames.next().is_none());
		}
	}

	#[test]
	fn negotiate_max_idle_timeout_commutative() {
		let test_params = [
			(None, None, None),
			(None, Some(VarInt(0)), None),
			(None, Some(VarInt(2)), Some(Duration::from_millis(2))),
			(Some(VarInt(0)), Some(VarInt(0)), None),
			(Some(VarInt(2)), Some(VarInt(0)), Some(Duration::from_millis(2))),
			(Some(VarInt(1)), Some(VarInt(4)), Some(Duration::from_millis(1))),
		];

		for (left, right, result) in test_params {
			assert_eq!(negotiate_max_idle_timeout(left, right), result);
			assert_eq!(negotiate_max_idle_timeout(right, left), result);
		}
	}

	/// An ACK whose ranges leave no room for the Receive Timestamps field, or only room reserved for
	/// other frames, goes out plain rather than not at all, one with room reports what fits, and
	/// either way the log forgets every arrival the ACK covered
	#[test]
	fn ack_fits_receive_timestamps_to_its_room() {
		let now = Instant::now();
		let mut space = NumberSpace::new(now);
		for pn in [0, 2, 4] {
			space.pending_acks.insert_one(pn, now);
		}
		let ranges = space.pending_acks.ranges().clone();
		let header = |timestamps| {
			let mut buf = Vec::new();
			frame::Ack::encode(0, &ranges, None, timestamps, &mut buf);
			buf.len()
		};
		for (room, reserve, ty, reported) in [
			(header(true), 0, frame::FrameType::ACK, 0),
			(header(true) + 1, 0, frame::FrameType::ACK_RECEIVE_TIMESTAMPS, 0),
			(1200, 0, frame::FrameType::ACK_RECEIVE_TIMESTAMPS, 3),
			(1200, 1200 - header(true), frame::FrameType::ACK, 0),
		] {
			let mut log = receive_timestamps::Log::new(32, 0);
			for pn in [0, 2, 4] {
				log.received(pn, now, usize::MAX);
			}
			let mut sent = SentFrames::default();
			let mut buf = Vec::new();
			Conn::<One>::try_populate_acks(
				now,
				None,
				false,
				Some(&mut log),
				&mut sent,
				&mut space,
				&mut buf,
				&mut FrameStats::default(),
				room,
				reserve,
				false,
			);
			assert_eq!(sent.largest_acked, Some(4), "room {room}, reserve {reserve}");
			assert!(buf.len() <= room, "room {room}, reserve {reserve}");
			let frames = frame::Iter::new(buf.into(), false)
				.unwrap()
				.collect::<Result<Vec<_>, _>>()
				.unwrap();
			let [Frame::Ack(ack)] = &frames[..] else {
				panic!("incorrect frames {frames:?}");
			};
			assert_eq!(frames[0].ty(), ty, "room {room}, reserve {reserve}");
			assert_eq!(
				ack.receive_timestamps().map_or(0, Iterator::count),
				reported,
				"room {room}, reserve {reserve}"
			);
			assert!(!log.any(&ranges), "room {room}, reserve {reserve}");
		}
	}
}
