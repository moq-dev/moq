//! A single QUIC connection: its state machine and why it ends.

use std::{
	cmp,
	collections::VecDeque,
	convert::TryFrom,
	fmt, io, mem,
	net::{IpAddr, SocketAddr},
	sync::Arc,
	task::Poll,
};

use bytes::{Bytes, BytesMut};
use frame::StreamMetaVec;

use rand::{RngExt, SeedableRng, rngs::StdRng};
use thiserror::Error;
use tracing::{debug, error, trace, trace_span, warn};

use crate::{
	Dir, Duration, Frame, Instant, Limits, LimitsError, MAX_CID_SIZE, MAX_STREAM_COUNT, MAX_TRANSMIT_SIZE,
	MIN_INITIAL_SIZE, Rate, Side, StreamId, TIMER_GRANULARITY, TokenStore, Transmit, TransportError,
	TransportErrorCode, VarInt, Version,
	cid_queue::CidQueue,
	coding::BufMutExt,
	connection::spaces::LostPacket,
	crypto::{self, KeyPair, Keys, PacketKey},
	frame::{self, Close, FrameStruct, NewConnectionId, NewToken},
	packet::{
		FixedLengthConnectionIdParser, Header, InitialHeader, InitialPacket, LongType, Packet, PacketNumber,
		PartialDecode, SpaceId,
	},
	path::Id as PathId,
	range_set::ArrayRangeSet,
	server,
	shared::{
		ConnectionEvent, ConnectionEventInner, ConnectionId, DatagramConnectionEvent, EcnCodepoint, EndpointEvent,
		EndpointEventInner,
	},
	token::{ResetToken, Token, TokenPayload},
	transport,
	transport_parameters::TransportParameters,
};

mod ack_frequency;
use ack_frequency::AckFrequencyState;

mod assembler;

mod bandwidth_probe;
use bandwidth_probe::BandwidthProbe;

mod cid_state;
use cid_state::CidState;

mod datagrams;
use datagrams::DatagramState;
pub use datagrams::Datagrams;

mod keep_alive;
use keep_alive::Liveness;
pub use keep_alive::{KeepAlive, KeepAliveError};

mod mtud;
pub mod mux;

mod packet_builder;
use packet_builder::PacketBuilder;

mod packet_crypto;
use packet_crypto::PrevCrypto;

mod paths;
use paths::{Challenge, Lifecycle, Others, Path, PathData, PathMap};

mod multipath;
use multipath::{Cids, Multipath};

pub(crate) mod qlog;
use qlog::QlogSink;

mod rate;

mod send_buffer;

mod receive_timestamps;

mod sent_packets;
#[cfg(feature = "fuzz")]
pub use sent_packets::Bench as BenchSentPackets;
mod slots;
mod spaces;
pub(crate) use spaces::Retransmits;
use spaces::{NumberSpace, PacketNumberFilter, PacketSpace, SendableFrames, SentPacket, ThinRetransmits};

mod stats;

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
use stats::Counters;
pub use stats::{CreditStats, FrameStats, HeldStats, PathStats, SendCreditStats, Stats, UdpStats};

pub(crate) mod streams;
pub use streams::Streams;
pub(crate) use streams::{StreamsState, recv, send};

mod timer;

pub(crate) mod waits;
use crate::congestion::{self, Controller};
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
///   functions actually perform system-level I/O. For example, [`read`](recv::Stream::read),
///   but also things like [`reset`](send::Stream::reset).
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
	/// Everything but the paths, which each step of a packet borrows apart from it
	core: Core,
	/// Each path, in ID order: only path 0 without multipath
	paths: PathMap<Path>,
}

/// A connection's state besides its paths
///
/// Apart from the paths, so a packet's send and receive steps hold their path's state
/// borrowed beside the connection's instead of looking it up by ID at each step.
pub(crate) struct Core {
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
	/// Each path's connection IDs, for every path ID either end may open next as well as the open
	/// ones
	cids: PathMap<Cids>,
	/// The path carrying data, which the scheduler moves to another as this one stops answering
	data_path: PathId,
	/// The multipath extension, once both ends negotiated it (RFC 10069), boxed so a connection
	/// without it carries only a pointer
	multipath: Option<Box<Multipath>>,
	/// Incremented every time we see a new 4-tuple on a path
	///
	/// Stored separately from `data.generation` to account for aborted migrations
	path_counter: u64,
	/// Whether MTU detection is supported in this environment
	allow_mtud: bool,
	/// Length of local Connection IDs, which decodes short headers
	cid_len: usize,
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
	/// Not derived from `state`: a server's first Initial can carry a CONNECTION_CLOSE, which
	/// reaches `Draining` without reporting it, since that packet skips `finish_packet`.
	draining_reported: bool,
	/// Whether the spin bit is in use for this connection
	spin_enabled: bool,
	/// Packet number spaces: initial, handshake, 1-RTT
	spaces: [PacketSpace; 3],
	/// Highest usable packet number space
	highest_space: SpaceId,
	/// 1-RTT keys used prior to a key update
	prev_crypto: Option<PrevCrypto>,
	/// 1-RTT keys to be used for the next key update
	///
	/// These are generated in advance to prevent timing attacks and/or DoS by third-party attackers
	/// spoofing key updates.
	next_crypto: Option<KeyPair<Box<dyn PacketKey>>>,
	/// Whether the idle timer should be reset the next time an ack-eliciting packet is transmitted.
	permit_idle_reset: bool,
	/// Negotiated idle timeout
	idle_timeout: Option<Duration>,
	/// PING interval, derived from [`Self::idle_timeout`] unless configured
	ping_interval: Option<Duration>,
	/// The keep-alive [`Self::set_keep_alive`] started, which replaces [`Self::ping_interval`]
	liveness: Option<Liveness>,
	/// When the peer was last heard on any path: the latest authenticated packet
	heard: Instant,
	timers: TimerTable,
	/// Number of packets received which could not be authenticated
	authentication_failures: u64,
	/// Authenticated 1-RTT packets that arrived before the handshake completed, to be processed
	/// once it has
	early_1rtt: Vec<EarlyPacket>,

	//
	// ACK frequency
	//
	ack_frequency: AckFrequencyState,

	/// When handshake CRYPTO was last recovered ahead of the PTO ([`Self::recover_crypto_early`])
	early_crypto_sent: Option<Instant>,

	//
	// Congestion Control
	//
	/// Reused to hand the congestion controller the packets an ACK acknowledged
	acked: Vec<congestion::Acked>,
	/// When path 0's received 1-RTT packets arrived, kept while the peer asks for receive
	/// timestamps, which only ACK frames carry
	receive_timestamps: Option<receive_timestamps::Log>,
	/// When the datagram being handled arrived, if the socket knows
	arrival: Option<Instant>,
	/// Resends in-flight data to probe for bandwidth on the path carrying data while it is
	/// application-limited
	bandwidth_probe: BandwidthProbe,
	/// Holds sending to a cap below whatever the congestion controller allows
	send_rate: Option<rate::Bucket>,

	streams: StreamsState,
	/// State of the unreliable datagram extension
	datagrams: DatagramState,
	/// Connection level statistics; `path` holds what the paths since freed counted
	stats: Counters,
	/// QUIC version used for the connection.
	version: Version,
}

impl Connection {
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
		let state = State::Handshake(state::Handshake {
			rem_cid_set: side.is_server(),
			expected_token: Bytes::new(),
			client_hello: None,
			ack_heard: false,
		});
		let mut rng = StdRng::from_seed(rng_seed);
		#[cfg(test)]
		let packet_number_filter = match config.deterministic_packet_numbers {
			false => PacketNumberFilter::new(&mut rng),
			true => PacketNumberFilter::disabled(),
		};
		#[cfg(not(test))]
		let packet_number_filter = PacketNumberFilter::new(&mut rng);
		let mut this = Self {
			// Built in place: a path is kilobytes, which every move copies
			paths: PathMap::new(
				PathId::ZERO,
				Path::new(
					PathId::ZERO,
					PathData::new(remote, allow_mtud, None, 0, now, rng.random(), &config),
					now,
					packet_number_filter,
				),
			),
			core: Core {
				grease_quic_bit,
				qlog: config.qlog_sink(),
				crypto,
				handshake_cid: loc_cid,
				rem_handshake_cid: rem_cid,
				cids: PathMap::new(
					PathId::ZERO,
					Cids::new(
						CidState::new(
							local_cid_len,
							local_cid_lifetime,
							now,
							if pref_addr_cid.is_some() { 2 } else { 1 },
						),
						Some(CidQueue::new(rem_cid)),
					),
				),
				data_path: PathId::ZERO,
				multipath: None,
				path_counter: 0,
				allow_mtud,
				cid_len: local_cid_len,
				state,
				side: connection_side,
				key_phase: false,
				// A small initial key phase size ensures peers that don't handle key updates correctly
				// fail sooner rather than later. It's okay for both peers to do this, as the first one
				// to perform an update will reset the other's key phase size in `update_keys`, and a
				// simultaneous key update by both is just like a regular key update with a really fast
				// response. Inspired by quic-go's similar behavior of performing the first key update
				// at the 100th short-header packet.
				key_phase_size: rng.random_range(10..1000),
				peer_params: TransportParameters::default(),
				orig_rem_cid: rem_cid,
				initial_dst_cid: init_cid,
				retry_src_cid: None,
				endpoint_events: VecDeque::new(),
				draining_reported: false,
				spin_enabled: config.allow_spin && rng.random_ratio(7, 8),
				spaces: [initial_space, PacketSpace::new(), PacketSpace::new()],
				highest_space: SpaceId::Initial,
				prev_crypto: None,
				next_crypto: None,
				permit_idle_reset: true,
				idle_timeout: match config.max_idle_timeout() {
					None | Some(VarInt(0)) => None,
					Some(dur) => Some(Duration::from_millis(dur.0)),
				},
				// Armed only once established, after the peer's parameters set it.
				ping_interval: None,
				liveness: None,
				heard: now,
				timers: TimerTable::default(),
				authentication_failures: 0,
				early_1rtt: Vec::new(),

				ack_frequency: AckFrequencyState::new(get_max_ack_delay(&TransportParameters::default())),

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
			},
		};
		// The caps take the live path, so the initial window counts as credit already granted.
		let rates = Limits {
			receive_rate: this.core.config.limits.receive_rate,
			send_rate: this.core.config.limits.send_rate,
			..Limits::default()
		};
		this.paths[PathId::ZERO].local_ip = local_ip;
		this.set_limits(rates).expect("rate caps are always valid");
		if path_validated {
			this.on_path_validated(PathId::ZERO);
		}
		if side.is_client() {
			// Kick off the connection
			this.write_crypto();
		}
		this
	}

	/// Returns the next time at which `handle_timeout` should be called
	///
	/// The value returned may change after:
	/// - the application performed some I/O on the connection
	/// - a call was made to `handle_event`
	/// - a call to `poll_transmit` returned `Some`
	/// - a call was made to `handle_timeout`
	#[must_use]
	pub fn poll_timeout(&self) -> Option<Instant> {
		let credit = match self.core.state.is_closed() {
			true => None,
			false => self.core.streams.receive_rate_deadline(),
		};
		let paths = self
			.paths
			.fold(None, |next: Option<Instant>, p| match (next, p.next_timeout()) {
				(Some(a), Some(b)) => Some(a.min(b)),
				(a, b) => a.or(b),
			});
		[self.core.timers.next_timeout(), credit, paths]
			.into_iter()
			.flatten()
			.min()
	}

	/// Wait for the handshake's negotiated parameters, which
	/// [`handshake_data`](Self::handshake_data) then returns
	///
	/// Ready once they arrived, even if the connection was lost since, or with the reason the
	/// connection was lost first.
	pub fn poll_handshake_data(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.core.streams.waits.poll_handshake_data(waiter)
	}

	/// Wait for the handshake to complete
	///
	/// Ready once it did, even if the connection was lost since, or with the reason the
	/// connection was lost first.
	pub fn poll_connected(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.core.streams.waits.poll_connected(waiter)
	}

	/// Wait for the handshake to be confirmed, as [`poll_connected`](Self::poll_connected) does
	#[cfg(test)]
	pub(crate) fn poll_handshake_confirmed(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.core.streams.waits.poll_confirmed(waiter)
	}

	/// Wait for the connection to be lost, returning why
	///
	/// A local [`close()`](Self::close) reports [`Error::LocallyClosed`].
	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<Error> {
		self.core.streams.waits.poll_closed(waiter)
	}

	/// Why the connection was lost, if it was, as [`poll_closed`](Self::poll_closed) reports it
	pub fn error(&self) -> Option<&Error> {
		self.core.streams.waits.lost()
	}

	/// Return endpoint-facing events
	#[must_use]
	pub fn poll_endpoint_events(&mut self) -> Option<EndpointEvent> {
		self.core.endpoint_events.pop_front().map(EndpointEvent)
	}

	/// Provide control over streams
	#[must_use]
	pub fn streams(&mut self) -> Streams<'_> {
		Streams {
			state: &mut self.core.streams,
			closed: self.core.state.is_closed(),
		}
	}

	/// Provide control over the send groups that schedule outgoing streams
	#[must_use]
	pub fn send_groups(&mut self) -> send::Groups<'_> {
		send::Groups {
			state: &mut self.core.streams,
		}
	}

	/// End every stream either side may still send on, except `keep`, and wait until both ends are
	/// through
	///
	/// Each stream the application opened or accepted first stops taking writes, and once the peer
	/// acknowledged everything written to them, each is reset with `code` and gets one
	/// STOP_SENDING with it, so the peer reads what was written ahead of any end. A stream is done
	/// once the peer acknowledged the reset, or every byte of a finish, and its final size arrived
	/// with a reset or FIN. A stream waiting to be accepted is left alone but keeps this waiting:
	/// accept it, and keep it by passing it in `keep` or let the next poll end it. The readers and
	/// writers keep their streams, and learn of the ends by using them: a writer sees its stream
	/// stopped with `code`, as if the peer had stopped it, and its own reset is held with the
	/// others. Ready once none is left open, or with the reason the connection was lost first. A
	/// peer that keeps opening streams keeps this waiting, so bound the wait, and call
	/// [`Self::abandon_quiesce`] when it runs out.
	///
	/// Behind the private `_quiesce` feature, outside semver: a WebTransport close's workaround
	/// for a Chromium crash, which any release may remove once a shipping Chrome carries the fix.
	#[cfg(feature = "_quiesce")]
	pub fn poll_quiesce(&mut self, waiter: &kio::Waiter, code: VarInt, keep: &[StreamId]) -> Poll<Result<(), Error>> {
		self.quiesce_poll(waiter, code, keep)
	}

	/// The body of `poll_quiesce`, compiled without the feature so the stream state it drives
	/// needs no gates of its own.
	#[cfg_attr(
		not(feature = "_quiesce"),
		allow(dead_code, reason = "only the _quiesce feature calls it")
	)]
	fn quiesce_poll(&mut self, waiter: &kio::Waiter, code: VarInt, keep: &[StreamId]) -> Poll<Result<(), Error>> {
		if let Some(err) = self.core.streams.waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		// The peer's stalled streams can fill `keep`, so look it up in constant time.
		let keep: rustc_hash::FxHashSet<StreamId> = keep.iter().copied().collect();
		let sending = self.core.streams.sending(&keep);
		// The writers stop, and what they wrote reaches the peer before any stream ends, so it
		// reads that, such as a refusal, ahead of the resets and stops, whatever the packets do.
		let mut unacked = false;
		for &id in &sending {
			unacked |= self.core.streams.stop_for_writer(id, code);
		}
		if unacked {
			self.core.streams.waits.register_ended(waiter);
			return Poll::Pending;
		}
		self.reset_quiesced(sending.iter().map(|&id| (id, code)).collect());
		let pending = &mut self.core.spaces[SpaceId::Data].pending;
		if !self.core.streams.quiesce(pending, code, &keep) && sending.is_empty() {
			return Poll::Ready(Ok(()));
		}
		// A stream the peer opens, or either half of one ending, may change the answer.
		self.core.streams.waits.register_ended(waiter);
		self.core.streams.waits.register_accept(Dir::Uni, waiter);
		self.core.streams.waits.register_accept(Dir::Bi, waiter);
		Poll::Pending
	}

	/// Give up a [`Self::poll_quiesce`] that is not ready, with the same `code` and `keep`: reset
	/// now the streams it stopped, send the writers' resets it held, and ask the peer to end the
	/// streams it sends on, without waiting for the peer to acknowledge what was written. Until
	/// this or a ready poll, those resets and stops stay held.
	///
	/// Behind the private `_quiesce` feature, like [`Self::poll_quiesce`].
	#[cfg(feature = "_quiesce")]
	pub fn abandon_quiesce(&mut self, code: VarInt, keep: &[StreamId]) {
		self.quiesce_abandon(code, keep)
	}

	/// The body of `abandon_quiesce`; see [`Self::quiesce_poll`].
	#[cfg_attr(
		not(feature = "_quiesce"),
		allow(dead_code, reason = "only the _quiesce feature calls it")
	)]
	fn quiesce_abandon(&mut self, code: VarInt, keep: &[StreamId]) {
		let quiesced = self.core.streams.quiesced();
		self.reset_quiesced(quiesced);
		let keep: rustc_hash::FxHashSet<StreamId> = keep.iter().copied().collect();
		self.core
			.streams
			.quiesce(&mut self.core.spaces[SpaceId::Data].pending, code, &keep);
	}

	/// Reset each of `streams` still open with its code, keeping what was written, which a peer
	/// with RESET_STREAM_AT still hands its reader unless it stopped the stream, and send those
	/// resets together with the ones writers of quiesced streams asked for meanwhile.
	fn reset_quiesced(&mut self, streams: Vec<(StreamId, VarInt)>) {
		for (id, code) in streams {
			if !self.core.streams.resettable(id) {
				continue;
			}
			let mut send = self.send_stream(id);
			let written = send.offset();
			send.reset_at(written, code).expect("a stream still sending resets");
		}
		self.core
			.streams
			.release_quiesced_resets(&mut self.core.spaces[SpaceId::Data].pending);
	}

	/// Provide control over streams
	#[must_use]
	pub fn recv_stream(&mut self, id: StreamId) -> recv::Stream<'_> {
		assert!(id.dir() == Dir::Bi || id.initiator() != self.core.side.side());
		recv::Stream {
			id,
			state: &mut self.core.streams,
			pending: &mut self.core.spaces[SpaceId::Data].pending,
		}
	}

	/// Provide control over streams
	#[must_use]
	pub fn send_stream(&mut self, id: StreamId) -> send::Stream<'_> {
		assert!(id.dir() == Dir::Bi || id.initiator() == self.core.side.side());
		send::Stream {
			id,
			state: &mut self.core.streams,
			pending: &mut self.core.spaces[SpaceId::Data].pending,
			closed: self.core.state.is_closed(),
		}
	}

	/// Returns packets to transmit, or waits for something to send
	///
	/// Pending registers `waiter` until the application queues something: a write, a finish, a
	/// reset or stop, a refused open, returned credit, a datagram, new limits, a local address
	/// change, or a close. Only the application's calls wake it. Poll again after a call to
	/// `handle_event` or `handle_timeout`, and at [`Self::poll_timeout`], which covers pacing and
	/// loss recovery. A new probe target waits for the next poll, since probing only resends data
	/// in flight.
	///
	/// `max_datagrams` specifies how many datagrams can be returned inside a
	/// single Transmit using GSO. This must be at least 1.
	pub fn poll_transmit(
		&mut self,
		waiter: &kio::Waiter,
		now: Instant,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
	) -> Poll<Transmit> {
		match self.transmit(now, max_datagrams, buf) {
			Some(transmit) => Poll::Ready(transmit),
			None => {
				self.core.streams.waits.register_transmit(waiter);
				Poll::Pending
			}
		}
	}

	/// The packets to transmit now, if any, as [`Self::poll_transmit`] without the wait
	#[must_use]
	pub(crate) fn transmit(&mut self, now: Instant, max_datagrams: usize, buf: &mut Vec<u8>) -> Option<Transmit> {
		assert!(max_datagrams != 0);
		// A write that blocked on the peer's credit, or the congestion controller, woke this call:
		// date its wait from here.
		self.observe_waits(now);
		let data = self.choose_data_path();
		if self.paths.len() == 1 {
			let (p, mut others) = self.paths.split(data);
			return self.core.transmit_on(now, p, &mut others, true, max_datagrams, buf);
		}
		// The paths that carry no data send only their own frames, such as a challenge or a probe,
		// so they go first and the data path cannot starve them. Each wakes the connection when its
		// own pacer would, so the earliest of their pacing times stands.
		let others: Vec<PathId> = self.paths.ids().filter(|&id| id != data).collect();
		let mut pacing = None;
		for path in others {
			let (p, mut others) = self.paths.split(path);
			let transmit = self.core.transmit_on(now, p, &mut others, false, max_datagrams, buf);
			pacing = [pacing, self.core.timers.get(Timer::Pacing)]
				.into_iter()
				.flatten()
				.min();
			self.core.timers.stop(Timer::Pacing);
			if transmit.is_some() {
				if let Some(at) = pacing {
					self.core.timers.set(Timer::Pacing, at);
				}
				return transmit;
			}
		}
		let (p, mut others) = self.paths.split(data);
		let transmit = self.core.transmit_on(now, p, &mut others, true, max_datagrams, buf);
		if let Some(at) = [pacing, self.core.timers.get(Timer::Pacing)]
			.into_iter()
			.flatten()
			.min()
		{
			self.core.timers.set(Timer::Pacing, at);
		}
		transmit
	}

	/// Process `ConnectionEvent`s generated by the associated `Endpoint`
	///
	/// Will execute protocol logic upon receipt of a connection event, in turn preparing signals
	/// (including `EndpointEvent`s and outgoing datagrams) that should be extracted through the
	/// relevant methods.
	pub fn handle_event(&mut self, event: ConnectionEvent) {
		use ConnectionEventInner::*;
		match event.0 {
			Datagram(datagram) => self.handle_datagram(PathId::ZERO, datagram),
			PathDatagram(datagram) => {
				let crate::shared::PathDatagram {
					path,
					local_ip,
					datagram,
				} = *datagram;
				// A packet on a path this end holds nothing for opens it, when the peer may open one
				// (RFC 10069 section 3.1)
				if !self.paths.contains(path) && !self.accept_path(datagram.now, path, datagram.remote, local_ip) {
					trace!("discarding packet on {path}, which is not open");
					return;
				}
				self.handle_datagram(path, datagram);
			}
			NewIdentifiers(path, ids, now) => {
				// The path may be gone since it asked
				let Some(cids) = self.core.cids.get_mut(path) else {
					return;
				};
				cids.local.new_cids(&ids, now);
				ids.into_iter().rev().for_each(|frame| {
					self.core.spaces[SpaceId::Data].pending.new_cids.push(frame);
				});
				// Update Timer::PushNewCid
				if self.core.timers.get(Timer::PushNewCid).is_none_or(|x| x <= now) {
					self.reset_cid_retirement();
				}
			}
		}
	}

	/// Handle a datagram whose first packet named a connection ID of `path`, which is open
	// Inlined into each arm of `handle_event`, so path 0's event is read where it lies rather than
	// moved first
	#[inline(always)]
	fn handle_datagram(&mut self, path: PathId, datagram: DatagramConnectionEvent) {
		let DatagramConnectionEvent {
			now,
			arrival,
			remote,
			ecn,
			first_decode,
			remaining,
		} = datagram;
		// A datagram read after the idle deadline, as one buffered while this process was stopped,
		// finds the connection already timed out: handling it first would restart the idle timer,
		// and its ACKs would fold the stop into the RTT and so into 3 * PTO.
		if self.core.timers.is_expired(Timer::Idle, now) || self.core.timers.is_expired(Timer::Silent, now) {
			self.handle_timeout(now);
			return;
		}
		// If this packet could initiate a migration and we're a client or a server that forbids
		// migration, drop the datagram. This could be relaxed to heuristically permit
		// NAT-rebinding-like migration.
		let p = &self.paths[path];
		if remote != p.data.remote && !self.core.side.remote_may_migrate() {
			trace!("discarding packet from unrecognized peer {}", remote);
			return;
		}

		let was_anti_amplification_blocked = p.data.anti_amplification_blocked(1);

		self.core.stats.udp_rx.datagrams += 1;
		self.core.stats.udp_rx.bytes += first_decode.len() as u64;
		let data_len = first_decode.len();

		// Coalesced packets share the datagram's arrival
		self.core.arrival = arrival;
		self.handle_decode(now, path, remote, ecn, first_decode);
		if let Some(data) = remaining {
			self.core.stats.udp_rx.bytes += data.len() as u64;
			self.handle_coalesced(now, path, remote, ecn, data);
		}
		self.core.arrival = None;

		// The path's 4-tuple might have changed while handling the packets, since one could have
		// triggered a migration, which its coalesced packets share. Make sure the data received is
		// accounted for the most recent one by accessing it afterwards. The packets may also have
		// closed the path, or the connection.
		if let Some(p) = self.paths.get_mut(path) {
			p.data.total_recvd = p.data.total_recvd.saturating_add(data_len as u64);
			self.core
				.qlog
				.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.core.orig_rem_cid);
			if was_anti_amplification_blocked {
				// A prior attempt to set the loss detection timer may have failed due to
				// anti-amplification, so ensure it's set now. Prevents a handshake deadlock if the
				// server's first flight is lost.
				self.set_loss_detection_timer(now, path);
			}
		}
		self.observe_waits(now);
	}

	/// Process timer expirations
	///
	/// Executes protocol logic, potentially preparing signals (including `EndpointEvent`s and
	/// outgoing datagrams) that should be extracted through the relevant methods.
	///
	/// It is most efficient to call this immediately after the system clock reaches the latest
	/// `Instant` that was output by `poll_timeout`; however spurious extra calls will simply
	/// no-op and therefore are safe.
	pub fn handle_timeout(&mut self, now: Instant) {
		if !self.core.state.is_closed()
			&& self
				.core
				.streams
				.receive_rate_deadline()
				.is_some_and(|deadline| deadline <= now)
			&& self.core.streams.grant_receive_rate(now)
		{
			self.core.spaces[SpaceId::Data].pending.max_data = true;
		}
		// The idle timeout ends every path's timers, so it goes ahead of them
		if self.core.timers.is_expired(Timer::Idle, now) {
			self.core.timers.stop(Timer::Idle);
			trace!(timer = ?Timer::Idle, "timeout");
			self.kill(match self.core.state.is_handshake() {
				true => Error::HandshakeTimeout,
				false => Error::TimedOut,
			});
		}
		// One path, the usual case, needs no list of IDs that its timers could change
		if self.paths.len() == 1 {
			self.handle_path_timeout(now, self.paths.lowest());
		} else {
			for path in self.path_ids() {
				self.handle_path_timeout(now, path);
			}
		}
		for &timer in &Timer::VALUES {
			if !self.core.timers.is_expired(timer, now) {
				continue;
			}
			self.core.timers.stop(timer);
			trace!(timer = ?timer, "timeout");
			match timer {
				Timer::Close => {
					self.core.state = State::Drained;
					self.core.report_draining();
					self.core.endpoint_events.push_back(EndpointEventInner::Drained);
				}
				Timer::Idle => unreachable!("handled ahead of the paths"),
				Timer::Stale => {
					if self.core.liveness.as_mut().is_some_and(|liveness| liveness.expire(now)) {
						debug!("peer is stale");
						self.core.streams.waits.wake_stale();
					}
				}
				Timer::Silent => {
					debug!("keep-alive closing on a silent peer");
					self.kill(Error::TimedOut);
				}
				Timer::KeyDiscard => {
					self.core.prev_crypto = None;
				}
				Timer::Pacing => trace!("pacing timer expired"),
				Timer::KeepAliveProbe => trace!("send rate cap allows the keep-alive probe"),
				Timer::PushNewCid => {
					// Update the `retire_prior_to` field in each path's NEW_CONNECTION_ID frames
					for path in self.path_ids_with_cids() {
						let cids = &mut self.core.cids[path].local;
						if cids.next_timeout().is_none_or(|at| at > now) {
							continue;
						}
						let num_new_cid = cids.on_cid_timeout().into();
						if !self.core.state.is_closed() {
							trace!(
								"push a new cid to peer RETIRE_PRIOR_TO field {}",
								cids.retire_prior_to()
							);
							self.core.endpoint_events.push_back(EndpointEventInner::NeedIdentifiers(
								path,
								now,
								num_new_cid,
							));
						}
					}
					self.reset_cid_retirement();
				}
			}
		}
		self.observe_waits(now);
	}

	/// Process the expired timers of `path`
	fn handle_path_timeout(&mut self, now: Instant, path: PathId) {
		if self.paths[path].next_timeout().is_none_or(|at| at > now) {
			return;
		}
		for timer in PathTimer::VALUES {
			// A timer may close or free the path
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

					let p = &mut self.paths[path];
					self.core
						.qlog
						.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.core.orig_rem_cid);
				}
				PathTimer::PathValidation => {
					debug!(%path, "path validation failed");
					if let Some(prev) = p.prev.take() {
						self.fall_back(now, path, prev.1);
					} else if path == PathId::ZERO {
						p.data.challenge = None;
					} else if self.last_open(path) {
						// A path of its own that never validated is of no use, and with no other
						// path left, neither is the connection (RFC 10069 section 3.1)
						self.close_inner(
							now,
							Close::Connection(TransportError::NO_VIABLE_PATH("no path validated").into()),
						);
					} else {
						self.abandon(
							now,
							path,
							crate::path::Reason::ValidationFailed,
							TransportErrorCode::PATH_UNSTABLE_OR_POOR,
						);
					}
				}
				PathTimer::KeepAlive if self.core.liveness.is_some() => self.probe(now, path),
				PathTimer::KeepAlive => {
					trace!(%path, "sending keep-alive");
					self.ping_path(path);
				}
				PathTimer::MaxAckDelay => {
					trace!(%path, "max ack delay reached");
					// This timer is only armed in the Data space
					p.spaces[SpaceId::Data].pending_acks.on_max_ack_delay_timeout()
				}
				PathTimer::Idle => self.on_path_idle(now, path),
				PathTimer::Discard => self.discard_path(now, path),
			}
		}
	}

	/// The ID of every path, as of now, in order
	fn path_ids(&self) -> tinyvec::TinyVec<[PathId; 2]> {
		self.paths.ids().collect()
	}

	/// The ID of every path with connection IDs, as of now, in order
	fn path_ids_with_cids(&self) -> tinyvec::TinyVec<[PathId; 2]> {
		self.core.cids.ids().collect()
	}

	/// Accrue a writer's wait on the peer's credit or the congestion controller, and a hold on the
	/// spent receive window, up to `now`
	fn observe_waits(&mut self, now: Instant) {
		let closed = self.core.state.is_closed();
		self.core.streams.observe_credit(now, closed);
		// A closed connection sends nothing more, so its wait ends here.
		self.paths.for_each_mut(|path| path.observe_congestion(now, closed));
	}

	/// Close a connection immediately
	///
	/// This does not ensure delivery of outstanding data. It is the application's responsibility to
	/// call this only when all important communications have been completed, e.g. by calling
	/// [`send::Stream::finish`] on outstanding streams and waiting for
	/// [`send::Stream::poll_stopped`].
	///
	/// If [`Streams::send_streams`] returns 0, all outstanding stream data has been
	/// delivered. There may still be data from the peer that has not been received.
	///
	/// A connection not already closed reports [`Error::LocallyClosed`] with `error_code` and
	/// `reason` from [`poll_closed`](Self::poll_closed), and fails every other wait.
	pub fn close(&mut self, now: Instant, error_code: VarInt, reason: String) {
		if !self.core.state.is_closed() {
			self.core.lose(Error::LocallyClosed {
				code: error_code,
				reason: reason.clone(),
			});
		}
		self.close_inner(now, Close::Application(frame::ApplicationClose { error_code, reason }));
		self.observe_waits(now);
	}

	/// Report that a send to the peer found no route, such as `ENETUNREACH`
	///
	/// A handshake can never finish, so it fails at once with `NO_VIABLE_PATH`, sending no
	/// CONNECTION_CLOSE the peer could not receive anyway. An established connection is left
	/// alone, since a route that drops for a moment (a client switching networks) comes back, so
	/// the datagram is just lost.
	pub fn handle_unreachable(&mut self) {
		if self.core.state.is_handshake() {
			self.kill(TransportError::NO_VIABLE_PATH("no route to the peer").into());
		}
	}

	fn close_inner(&mut self, now: Instant, reason: Close) {
		let (p, mut others) = self.paths.split(self.paths.lowest());
		self.core.close_inner(now, p, &mut others, reason);
	}

	/// Control datagrams
	pub fn datagrams(&mut self) -> Datagrams<'_> {
		Datagrams { conn: self }
	}

	/// Returns connection statistics
	pub fn stats(&self) -> Stats {
		let Counters {
			udp_tx,
			udp_rx,
			frame_tx,
			frame_rx,
		} = self.core.stats;
		// The freed paths' counters, which the live ones join
		let mut path = self
			.core
			.multipath
			.as_ref()
			.map(|mp| mp.freed_stats)
			.unwrap_or_default();
		self.paths.values().for_each(|p| path.add_counters(&p.stats));
		let data = &self.paths[self.core.data_path].data;
		path.rtt = data.rtt.get();
		path.min_rtt = data.rtt.min();
		path.cwnd = data.congestion.window();
		path.bandwidth_estimate = data.congestion.metrics().bandwidth_estimate;
		path.current_mtu = data.mtud.current_mtu();
		Stats {
			udp_tx,
			udp_rx,
			frame_tx,
			frame_rx,
			path,
			credit: self.core.streams.credit_stats(),
			send_credit: self.core.streams.send_credit_stats(),
		}
	}

	/// The statistics of path `id`, or `None` once it is freed
	pub fn path_stats(&self, id: PathId) -> Option<PathStats> {
		let path = self.paths.get(id)?;
		let mut stats = path.stats;
		stats.rtt = path.data.rtt.get();
		stats.min_rtt = path.data.rtt.min();
		stats.cwnd = path.data.congestion.window();
		stats.bandwidth_estimate = path.data.congestion.metrics().bandwidth_estimate;
		stats.current_mtu = path.data.mtud.current_mtu();
		Some(stats)
	}

	/// The streams with a waiter entry, to prove the map stays bounded
	#[cfg(test)]
	pub(crate) fn waiting_streams(&self) -> usize {
		self.core.streams.waits.stream_entries()
	}

	/// Assert that the receive lease books balance, for the fuzz target.
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn check_leases(&self) {
		self.core.streams.check_leases();
	}

	/// Ping the remote endpoint
	///
	/// Causes an ACK-eliciting packet to be transmitted.
	pub(crate) fn ping(&mut self) {
		self.ping_path(self.core.data_path);
	}

	/// Cause an ACK-eliciting packet to be transmitted on `path`
	fn ping_path(&mut self, path: PathId) {
		self.paths[path].spaces[self.core.highest_space].ping_pending = true;
	}

	/// Update traffic keys spontaneously
	///
	/// This can be useful for testing key updates, as they otherwise only happen infrequently.
	#[cfg(any(test, feature = "fuzz"))]
	pub(crate) fn force_key_update(&mut self) {
		self.core.force_key_update();
	}

	/// What the handshake negotiated, once [`poll_handshake_data`](Self::poll_handshake_data) is ready
	pub fn handshake_data(&self) -> Option<crypto::HandshakeData> {
		self.core.crypto.handshake_data()
	}

	/// The certificate chain the peer presented, end entity first, if it presented one
	///
	/// Complete only once the handshake finishes, when [`poll_connected`](Self::poll_connected) is
	/// ready.
	pub fn peer_identity(&self) -> Option<Vec<rustls::pki_types::CertificateDer<'static>>> {
		self.core.crypto.peer_identity()
	}

	/// Whether the connection is in the process of being established
	///
	/// If this returns `false`, the connection may be either established or closed, as
	/// [`poll_connected`](Self::poll_connected) and [`poll_closed`](Self::poll_closed) report.
	pub(crate) fn is_handshaking(&self) -> bool {
		self.core.state.is_handshake()
	}

	/// Whether the connection is closed
	///
	/// Closed connections cannot transport any further data. A connection becomes closed when
	/// either peer application intentionally closes it, or when either transport layer detects an
	/// error such as a time-out or certificate validation failure.
	///
	/// [`poll_closed`](Self::poll_closed) reports why however the connection closes, with
	/// [`Error::LocallyClosed`] when the local application closed it via [`close()`](Self::close).
	pub fn is_closed(&self) -> bool {
		self.core.state.is_closed()
	}

	/// Whether a CONNECTION_CLOSE is due that [`poll_transmit`](Self::poll_transmit) has yet to hand
	/// over
	///
	/// Closing owes the peer one, as does each packet the peer sends on the current path during
	/// the closing period; a loss with nothing to answer, such as an idle timeout or a stateless
	/// reset, owes none. Once a closed connection owes none, everything it had to send is out.
	pub fn owes_close(&self) -> bool {
		self.core.state.owes_close()
	}

	/// Whether there is no longer any need to keep the connection around
	///
	/// Closed connections become drained after a brief timeout to absorb any remaining in-flight
	/// packets from the peer. All drained connections have been closed.
	pub fn is_drained(&self) -> bool {
		self.core.state.is_drained()
	}

	/// The latest socket address for this connection's peer, on the path carrying data
	pub fn remote_address(&self) -> SocketAddr {
		self.paths[self.core.data_path].data.remote
	}

	/// Current best estimate of this connection's latency (round-trip-time), on the path
	/// carrying data
	pub fn rtt(&self) -> Duration {
		self.paths[self.core.data_path].data.rtt.get()
	}

	/// Current state of the congestion controller of the path carrying data, for debugging
	/// purposes
	pub fn congestion_state(&self) -> &dyn Controller {
		self.paths[self.core.data_path].data.congestion.as_ref()
	}

	/// Probe the path's bandwidth up to `bytes_per_second` while the application sends less
	///
	/// A congestion controller stops raising its estimate once the application sends less than
	/// the path carries. While the controller probes for bandwidth below this target, the sender
	/// fills the inflight it allows
	/// ([`probe_inflight`](crate::congestion::Metrics::probe_inflight)) with duplicates
	/// of STREAM data still in flight, sending no more than the target in all, so the probe
	/// measures the path. A controller that paces its own probe cluster, which only the `lab`
	/// feature's GoogCC does, gets it filled at its pace instead, and may aim its probes at the
	/// target. Duplicates count against congestion control,
	/// as [`PathStats::sent_bandwidth_probe_bytes`]. A reset stream's data is never sent again. An
	/// attempt that misses the target sits out a few seconds before retrying it, and a changed
	/// target is retried at once. A controller that never probes ([`Controller::probes`])
	/// ignores the target, and zero, the default, never probes.
	pub fn set_probe_target(&mut self, bytes_per_second: u64) {
		if bytes_per_second == self.core.bandwidth_probe.target() {
			return;
		}
		self.core.bandwidth_probe.set_target(bytes_per_second);
		for path in self.paths.values_mut() {
			bandwidth_probe::report_target(&mut *path.data.congestion, bytes_per_second);
			if let Some((_, prev)) = path.prev.as_deref_mut() {
				bandwidth_probe::report_target(&mut *prev.congestion, bytes_per_second);
			}
		}
	}

	/// Resets path-specific settings.
	///
	/// This will force-reset several subsystems related to a specific network path.
	/// Currently this is the congestion controller, round-trip estimator, pacer, and MTU
	/// discovery.
	///
	/// This is useful when it is known the underlying network path has changed and the old
	/// state of these subsystems is no longer valid or optimal. In this case it might be
	/// faster or reduce loss to settle on optimal values by restarting from the initial
	/// configuration in the [`transport::Config`].
	#[cfg(test)]
	pub(crate) fn path_changed(&mut self, now: Instant) {
		let seed = self.core.rng.random();
		let path = &mut self.paths[self.core.data_path];
		path.data.reset(now, seed, &self.core.config);
		bandwidth_probe::report_target(&mut *path.data.congestion, self.core.bandwidth_probe.target());
		// The rebuilt controller never sees state the old one gave packets still in flight.
		let has_handshake = path.spaces.has(SpaceId::Initial);
		for space in SpaceId::iter().filter(|&space| has_handshake || space == SpaceId::Data) {
			for info in path.spaces[space].sent_packets.values_mut() {
				info.congestion = None;
			}
		}
		self.core.drop_oversized_datagrams(&self.paths[self.core.data_path]);
	}

	/// Modify the number of remotely initiated streams that may be concurrently open
	///
	/// No streams may be opened by the peer unless fewer than `count` are already open. Large
	/// `count`s increase both minimum and worst-case memory consumption.
	pub(crate) fn set_max_concurrent_streams(&mut self, dir: Dir, count: VarInt) {
		self.core.streams.set_max_concurrent(dir, count);
		// If the limit was reduced, then a flow control update previously deemed insignificant may
		// now be significant.
		let pending = &mut self.core.spaces[SpaceId::Data].pending;
		self.core.streams.queue_max_stream_id(pending);
	}

	/// Current number of remotely initiated streams that may be concurrently open
	///
	/// If the target for this limit is reduced using [`set_max_concurrent_streams`](Self::set_max_concurrent_streams),
	/// it will not change immediately, even if fewer streams are open. Instead, it will
	/// decrement by one for each time a remotely initiated stream of matching directionality is closed.
	#[cfg(test)]
	pub(crate) fn max_concurrent_streams(&self, dir: Dir) -> u64 {
		self.core.streams.max_concurrent(dir)
	}

	/// See [`Limits::send_window`]
	pub(crate) fn set_send_window(&mut self, send_window: u64) {
		self.core.streams.set_send_window(send_window);
	}

	/// See [`Limits::receive_window`]
	pub(crate) fn set_receive_window(&mut self, receive_window: VarInt) {
		if self.core.streams.set_receive_window(receive_window) {
			self.core.spaces[SpaceId::Data].pending.max_data = true;
		}
	}

	/// Whether [`send::Stream::reset_at`] still delivers its prefix to the peer's reader: the peer
	/// accepts RESET_STREAM_AT. Otherwise it sends a RESET_STREAM once the prefix is acknowledged,
	/// which lets the peer discard any of it not yet read. False until the peer's parameters arrive.
	pub fn reset_stream_at(&self) -> bool {
		self.core.streams.peer_reset_stream_at()
	}

	/// The connection-wide receive window now in force; see [`Limits::receive_window`]
	pub fn receive_window(&self) -> std::num::NonZeroU64 {
		std::num::NonZeroU64::new(self.core.streams.receive_window()).expect("receive windows are non-zero limits")
	}

	/// The most receive credit one stream may hold: the largest per-stream window ever in force,
	/// since credit already granted outlives a shrink; see [`Limits::stream_receive_window`]
	pub fn stream_receive_window(&self) -> u64 {
		self.core.streams.peak_stream_receive_window()
	}

	/// Start `keep_alive` at `now`, replacing any running, measured from when the peer was last
	/// heard
	///
	/// It replaces the PING [`transport::Config::ping_interval`] derives: a PING goes out each
	/// half of `soft` the peer stays unheard and nothing else ack-eliciting went out, the peer turns stale
	/// once all of `soft` passes (see [`Self::poll_stale`]), at once if it already has, and the
	/// connection closes as [`Error::TimedOut`] once `hard` does. Errors, changing nothing, on a
	/// `hard` longer than the negotiated idle timeout, which stays in force as a backstop.
	pub fn set_keep_alive(&mut self, now: Instant, keep_alive: KeepAlive) -> Result<(), KeepAliveError> {
		let liveness = Liveness::new(keep_alive, self.core.idle_timeout, self.core.heard, now)?;
		let stale = liveness.is_stale();
		if self
			.core
			.liveness
			.replace(liveness)
			.map_or(stale, |old| old.is_stale() != stale)
		{
			self.core.streams.waits.wake_stale();
		}
		self.arm_liveness(None);
		// The driver reads the new deadlines when it next polls.
		self.core.streams.waits.wake_transmit();
		Ok(())
	}

	/// Whether a [`KeepAlive`] found the peer unheard for its `soft` limit
	pub fn is_stale(&self) -> bool {
		self.core.liveness.as_ref().is_some_and(Liveness::is_stale)
	}

	/// Wait until [`Self::is_stale`] differs from `stale`, returning the new value
	pub fn poll_stale(&mut self, waiter: &kio::Waiter, stale: bool) -> Poll<bool> {
		let now = self.is_stale();
		if now != stale {
			return Poll::Ready(now);
		}
		self.core.streams.waits.register_stale(waiter);
		Poll::Pending
	}

	/// Change every limit `limits` sets, leaving the others as they are
	///
	/// Errors, changing nothing, on limits [`Limits::validate`] refuses.
	pub fn set_limits(&mut self, limits: Limits) -> Result<(), LimitsError> {
		limits.validate()?;
		// The cap first, so a window opened with it is paced rather than granted at once.
		if let Some(rate) = limits.receive_rate
			&& self.core.streams.set_receive_rate(rate)
		{
			self.core.spaces[SpaceId::Data].pending.max_data = true;
		}
		if let Some(window) = limits.receive_window {
			self.set_receive_window(VarInt::from_u64(window.get()).expect("validated"));
		}
		if let Some(window) = limits.stream_receive_window {
			self.core.streams.set_stream_receive_window(window.get());
		}
		if let Some(rate) = limits.send_rate {
			match (rate, &mut self.core.send_rate) {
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
		// MAX_DATA or MAX_STREAMS may be due, and a new rate moves the pacing deadline.
		self.core.streams.waits.wake_transmit();
		Ok(())
	}

	fn set_key_discard_timer(&mut self, space: SpaceId) {
		let start = self
			.core
			.prev_crypto
			.as_ref()
			.expect("no previous keys")
			.end_packet
			.as_ref()
			.expect("update not acknowledged yet")
			.2;
		// Late packets on the slowest path still need the old keys (RFC 10069 section 2.5)
		self.core
			.timers
			.set(Timer::KeyDiscard, start.saturating_add(self.max_pto(space) * 3));
	}

	fn on_loss_detection_timeout(&mut self, now: Instant, path: PathId) {
		if let Some((_, pn_space)) = Core::loss_time_and_space(&self.paths[path]) {
			// Time threshold loss Detection
			self.detect_lost_packets(now, path, pn_space, false);
			self.set_loss_detection_timer(now, path);
			return;
		}

		let Some((_, space)) = self.core.pto_time_and_space(now, &self.paths[path]) else {
			error!(%path, "PTO expired while unset");
			return;
		};
		let p = &self.paths[path];
		trace!(
			%path,
			in_flight = p.data.in_flight.bytes,
			count = p.pto_count,
			?space,
			"PTO fired"
		);

		let count = match p.data.in_flight.ack_eliciting {
			// A PTO when we're not expecting any ACKs must be due to handshake anti-amplification
			// deadlock preventions
			0 => {
				debug_assert!(!self.peer_completed_address_validation());
				1
			}
			// Conventional loss probe
			_ => 2,
		};
		let numbers = &mut self.paths[path].spaces[space];
		numbers.loss_probes = numbers.loss_probes.saturating_add(count);
		if space != SpaceId::Data {
			// The whole unacknowledged handshake flight goes in the probe, both spaces coalesced
			// (RFC 9002 §6.2.4), rather than the fired space's oldest packet padded out: a server
			// held to three times what it heard otherwise spends that budget on a padded
			// ServerHello and a Handshake flight apart, and has none left when one is lost again.
			self.requeue_crypto(SpaceId::Initial);
			self.requeue_crypto(SpaceId::Handshake);
		}
		let p = &mut self.paths[path];
		p.probe_when_heard = space == SpaceId::Data
			&& p.spaces[space].time_of_last_ack_eliciting_packet.is_some()
			&& !p.heard_since_sent;
		let first = p.pto_count == 0;
		p.pto_count = p.pto_count.saturating_add(1);
		// The first probe timeout of the path carrying data also sends its data on another path
		// that answers (RFC 10069 section 5.7), which the scheduler now prefers to this one
		if first && space == SpaceId::Data && path == self.core.data_path && self.choose_data_path() != path {
			debug!(%path, "path stopped answering, resending its data on another");
			let pending = &mut self.core.spaces[SpaceId::Data].pending;
			self.paths[path].spaces[SpaceId::Data].resend_in_flight(pending, &mut self.core.streams);
		}
		self.set_loss_detection_timer(now, path);
	}

	/// Act on a peer's packet showing handshake CRYPTO went missing, now rather than at a PTO
	/// (RFC 9002 §6.2.3): re-send ours that it has not acknowledged, or PING in our newest
	/// handshake space for a packet it answers by re-sending its own
	///
	/// A PTO backed off under heavy loss can be seconds out, past a peer's handshake timeout.
	/// At most once a round trip, so the peer's packets that prompted it, such as each datagram
	/// of a lost flight, cannot multiply into a flood; each still crosses the path at most once.
	fn recover_crypto_early(&mut self, now: Instant, missing: Missing) {
		if self
			.core
			.early_crypto_sent
			.is_some_and(|sent| now.saturating_duration_since(sent) < self.paths[PathId::ZERO].data.rtt.get())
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
				let space = match self.core.spaces[SpaceId::Handshake].crypto {
					Some(_) => SpaceId::Handshake,
					None => SpaceId::Initial,
				};
				if space == SpaceId::Initial && self.requeue_crypto(space) {
					true
				} else if self.core.spaces[space].crypto.is_some() {
					self.paths[PathId::ZERO].spaces[space].ping_pending = true;
					true
				} else {
					false
				}
			}
		};
		if sent {
			trace!(?missing, "recovering handshake CRYPTO ahead of the PTO");
			self.core.early_crypto_sent = Some(now);
		}
	}

	/// Move a handshake space's unacknowledged CRYPTO back to pending, reporting whether there was any
	fn requeue_crypto(&mut self, space_id: SpaceId) -> bool {
		let space = &mut self.core.spaces[space_id];
		if space.crypto.is_none() {
			return false;
		}
		let mut recovered = VecDeque::new();
		// Only path 0 ran the handshake
		for packet in self.paths[PathId::ZERO].spaces[space_id].sent_packets.values_mut() {
			if packet.retransmits.get().is_some_and(|x| !x.crypto.is_empty()) {
				recovered.extend(mem::take(&mut packet.retransmits.get_or_create().crypto));
			}
		}
		let any = !recovered.is_empty();
		spaces::queue_crypto(&mut space.pending.crypto, recovered);
		any
	}

	/// Set `path`'s loss detection timer, for a step that does not hold it
	fn set_loss_detection_timer(&mut self, now: Instant, path: PathId) {
		self.core.set_loss_detection_timer(now, &mut self.paths[path]);
	}

	/// Find `path`'s packets in `pn_space` lost, for a step that does not hold it
	fn detect_lost_packets(&mut self, now: Instant, path: PathId, pn_space: SpaceId, due_to_ack: bool) {
		self.core
			.detect_lost_packets(now, &mut self.paths[path], pn_space, due_to_ack);
	}

	/// Whether the peer validated our address; see [`Core::peer_completed_address_validation`]
	fn peer_completed_address_validation(&self) -> bool {
		// Path 0 goes only once the handshake is confirmed long before
		self.paths
			.get(PathId::ZERO)
			.is_none_or(|p| self.core.peer_completed_address_validation(p))
	}

	/// Probe Timeout of `path`
	fn pto(&self, path: PathId, space: SpaceId) -> Duration {
		self.core.pto(&self.paths[path], space)
	}

	/// Restart the idle timer, for a step that holds no path
	fn reset_idle_timeout(&mut self, now: Instant, space: SpaceId) {
		let paths = &self.paths;
		self.core.reset_idle_timeout(now, |core| core.max_pto_of(paths, space));
	}

	/// Discard `space_id`'s keys, and what path 0 sent with them
	fn discard_space(&mut self, now: Instant, space_id: SpaceId) {
		self.core.discard_space(now, &mut self.paths[PathId::ZERO], space_id);
	}

	/// The longest probe timeout of the connection's paths, which the waits for late packets of
	/// every path take (RFC 10069 sections 2.5 and 2.6)
	#[inline]
	fn max_pto(&self, space: SpaceId) -> Duration {
		self.core.max_pto_of(&self.paths, space)
	}

	fn reset_keep_alive(&mut self, now: Instant, path: PathId) {
		if let Some(at) = self.core.keep_alive_at(now) {
			self.paths[path].reset_keep_alive(at);
		}
	}

	/// Probe a path unheard under a keep-alive, unless something ack-eliciting went out on it
	/// within half of its `soft`, then check again half a `soft` after the latest
	///
	/// Ack-eliciting packets on a dead path stay in flight, and PTO probes back off exponentially,
	/// so this bounds the gap between probes: a path that heals is heard within half a `soft`, even
	/// with the congestion window full.
	fn probe(&mut self, now: Instant, path: PathId) {
		let Some(liveness) = &self.core.liveness else {
			return;
		};
		let after = liveness.probe_after();
		let p = &mut self.paths[path];
		let sent = p.spaces[SpaceId::Data].time_of_last_ack_eliciting_packet;
		match sent.map(|sent| sent.saturating_add(after)).filter(|&at| at > now) {
			Some(at) => p.timers.set(PathTimer::KeepAlive, at),
			None => {
				trace!(%path, "queueing keep-alive probe");
				// See `send_keep_alive_probe` for why it skips the congestion window and pacer.
				p.keep_alive_probe = true;
				p.timers.set(PathTimer::KeepAlive, now.saturating_add(after));
			}
		}
	}

	/// Arm the keep-alive's stale and silent timers from when the peer was last heard on any path,
	/// and the probe timer of `path`, or of every path, from when the peer was last heard on it
	fn arm_liveness(&mut self, path: Option<PathId>) {
		let Some(liveness) = &self.core.liveness else {
			return;
		};
		if self.core.state.is_closed() {
			return;
		}
		let after = liveness.probe_after();
		for p in self.paths.values_mut() {
			if path.is_none_or(|id| id == p.id) && p.is_open() {
				p.timers.set(PathTimer::KeepAlive, p.heard.saturating_add(after));
			}
		}
		match liveness.stale_at() {
			Some(at) => self.core.timers.set(Timer::Stale, at),
			None => self.core.timers.stop(Timer::Stale),
		}
		self.core.timers.set(Timer::Silent, liveness.silent_at());
	}

	fn reset_cid_retirement(&mut self) {
		let mut next: Option<Instant> = None;
		self.core.cids.for_each_mut(|cids| {
			if let Some(at) = cids.local.next_timeout() {
				next = Some(next.map_or(at, |next| next.min(at)));
			}
		});
		match next {
			Some(t) => self.core.timers.set(Timer::PushNewCid, t),
			None => self.core.timers.stop(Timer::PushNewCid),
		}
	}

	/// Handle the already-decrypted first packet from the client
	///
	/// Decrypting the first packet in the `Endpoint` allows stateless packet handling to be more
	/// efficient.
	pub(crate) fn handle_first_packet(
		&mut self,
		now: Instant,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		packet_number: u64,
		packet: InitialPacket,
		remaining: Option<BytesMut>,
	) -> Result<(), Error> {
		let span = trace_span!("first recv");
		let _guard = span.enter();
		debug_assert!(self.core.side.is_server());
		let len = packet.header_data.len() + packet.payload.len();
		self.paths[PathId::ZERO].data.total_recvd = len as u64;

		match &mut self.core.state {
			State::Handshake(state) => {
				state.expected_token = packet.header.token.clone();
			}
			_ => unreachable!("first packet must be delivered in Handshake state"),
		}

		let (p, others) = self.paths.split(PathId::ZERO);
		self.core
			.on_packet_authenticated(now, p, &others, SpaceId::Initial, ecn, Some(packet_number), false);

		self.process_decrypted_packet(now, PathId::ZERO, remote, Some(packet_number), packet.into())?;
		if let Some(data) = remaining {
			self.handle_coalesced(now, PathId::ZERO, remote, ecn, data);
		}

		let p = &mut self.paths[PathId::ZERO];
		self.core
			.qlog
			.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.core.orig_rem_cid);

		Ok(())
	}

	fn read_crypto(
		&mut self,
		space: SpaceId,
		crypto: &frame::Crypto,
		payload_len: usize,
	) -> Result<(), TransportError> {
		let expected = if !self.core.state.is_handshake() {
			SpaceId::Data
		} else if self.core.highest_space == SpaceId::Initial {
			SpaceId::Initial
		} else {
			// On the server, self.core.highest_space can be Data after receiving the client's first
			// flight, but we expect Handshake CRYPTO until the handshake is complete.
			SpaceId::Handshake
		};
		// Handshake keys follow Initial keys, and 1-RTT payloads wait for the handshake,
		// so CRYPTO data cannot arrive from a later-than-expected space.
		debug_assert!(space <= expected, "received out-of-order CRYPTO data");

		let end = crypto.offset + crypto.data.len() as u64;
		if space < expected && end > self.core.spaces[space].crypto_stream.bytes_read() {
			warn!("received new {:?} CRYPTO data when expecting {:?}", space, expected);
			return Err(TransportError::PROTOCOL_VIOLATION(
				"new data at unexpected encryption level",
			));
		}

		let space = &mut self.core.spaces[space];
		let max = end.saturating_sub(space.crypto_stream.bytes_read());
		if max > self.core.config.crypto_buffer_size as u64 {
			return Err(TransportError::CRYPTO_BUFFER_EXCEEDED(""));
		}

		space
			.crypto_stream
			.insert(crypto.offset, crypto.data.clone(), payload_len)
			.map_err(|_| TransportError::INTERNAL_ERROR("too many gaps in crypto stream buffer"))?;

		while let Some(chunk) = space.crypto_stream.read(usize::MAX) {
			trace!("consumed {} CRYPTO bytes", chunk.bytes.len());
			if self.core.crypto.read_handshake(&chunk.bytes)? {
				self.core.streams.waits.handshake_data();
			}
		}

		Ok(())
	}

	fn write_crypto(&mut self) {
		loop {
			let space = self.core.highest_space;
			let mut outgoing = Vec::new();
			if let Some(crypto) = self.core.crypto.write_handshake(&mut outgoing) {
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
				if space == self.core.highest_space {
					break;
				} else {
					// Keys updated, check for more data to send
					continue;
				}
			}
			let offset = self.core.spaces[space].crypto_offset;
			let outgoing = Bytes::from(outgoing);
			if let State::Handshake(state) = &mut self.core.state
				&& space == SpaceId::Initial
				&& offset == 0
				&& self.core.side.is_client()
			{
				state.client_hello = Some(outgoing.clone());
			}
			self.core.spaces[space].crypto_offset += outgoing.len() as u64;
			trace!("wrote {} {:?} CRYPTO bytes", outgoing.len(), space);
			self.core.spaces[space]
				.pending
				.crypto
				.push_back(frame::Crypto { offset, data: outgoing });
		}
	}

	/// Switch to stronger cryptography during handshake
	fn upgrade_crypto(&mut self, space: SpaceId, crypto: Keys) {
		debug_assert!(
			self.core.spaces[space].crypto.is_none(),
			"already reached packet space {space:?}"
		);
		trace!("{:?} keys ready", space);
		if space == SpaceId::Data {
			// Precompute the first key update
			self.core.next_crypto = Some(self.core.crypto.next_1rtt_keys().expect("handshake should be complete"));
		}

		self.core.spaces[space].crypto = Some(crypto);
		debug_assert!(space as usize > self.core.highest_space as usize);
		self.core.highest_space = space;
	}

	fn handle_coalesced(
		&mut self,
		now: Instant,
		path: PathId,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		data: BytesMut,
	) {
		if let Some(p) = self.paths.get_mut(path) {
			p.data.total_recvd = p.data.total_recvd.saturating_add(data.len() as u64);
		}
		let mut remaining = Some(data);
		while let Some(data) = remaining {
			// A packet may close the path, or the connection
			if !self.paths.contains(path) {
				return;
			}
			match PartialDecode::new(
				data,
				&FixedLengthConnectionIdParser::new(self.core.cid_len),
				self.core.grease_quic_bit,
			) {
				Ok((partial_decode, rest)) => {
					remaining = rest;
					self.handle_decode(now, path, remote, ecn, partial_decode);
				}
				Err(e) => {
					trace!("malformed header: {}", e);
					return;
				}
			}
		}
	}

	fn handle_decode(
		&mut self,
		now: Instant,
		path: PathId,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		partial_decode: PartialDecode,
	) {
		// A server's Handshake or 1-RTT packet before its ServerHello means an Initial of its was
		// lost
		if self.core.side.is_client()
			&& self.core.state.is_handshake()
			&& remote == self.paths[path].data.remote
			&& matches!(partial_decode.space(), Some(SpaceId::Handshake | SpaceId::Data))
			&& self.core.spaces[SpaceId::Handshake].crypto.is_none()
		{
			self.recover_crypto_early(now, Missing::Theirs);
		}
		// A stateless reset carries the token of the peer's connection ID the path sends to; an
		// abandoned path's are retired (RFC 10069 section 3.4.2)
		let reset_token = self.core.cids.get(path).and_then(|cids| cids.reset_token);
		if let Some(decoded) = packet_crypto::unprotect_header(partial_decode, &self.core.spaces, reset_token) {
			self.handle_packet(now, path, remote, ecn, decoded.packet, decoded.stateless_reset);
		}
	}

	fn handle_packet(
		&mut self,
		now: Instant,
		path: PathId,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		packet: Option<Packet>,
		stateless_reset: bool,
	) {
		self.core.stats.udp_rx.ios += 1;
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
			return;
		}

		let was_closed = self.core.state.is_closed();
		let was_drained = self.core.state.is_drained();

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
				warn!("illegal packet: {}", e);
				Err(e.into())
			}
			Err(None) => {
				debug!("failed to authenticate packet");
				self.core.authentication_failures += 1;
				let integrity_limit = self.core.spaces[self.core.highest_space]
					.crypto
					.as_ref()
					.unwrap()
					.packet
					.local
					.integrity_limit();
				if self.core.authentication_failures > integrity_limit {
					Err(TransportError::AEAD_LIMIT_REACHED("integrity limit violated").into())
				} else {
					return;
				}
			}
			Ok((packet, number)) => {
				let span = match number {
					Some(pn) => trace_span!("recv", space = ?packet.header.space(), pn),
					None => trace_span!("recv", space = ?packet.header.space()),
				};
				let _guard = span.enter();

				let is_duplicate = |n| self.paths[path].spaces[packet.header.space()].dedup.insert(n);
				if number.is_some_and(is_duplicate) {
					debug!("discarding possible duplicate packet");
					return;
				} else if self.core.state.is_handshake() && packet.header.is_short() {
					// A server has 1-RTT keys before the handshake completes, but must not
					// process 1-RTT packets until it does (RFC 9001 section 5.7). A client's
					// first 1-RTT packets, such as a request sent right after its Finished, can
					// overtake the Finished, so keep a few instead of making the client wait for
					// a retransmission.
					if let Some(number) = number
						&& self.core.early_1rtt.len() < MAX_EARLY_1RTT_PACKETS
					{
						trace!("buffering short packet during handshake");
						// The client sent this after its Finished, which we lack, so it already
						// holds our whole flight
						if self.core.side.is_server() {
							self.recover_crypto_early(now, Missing::Theirs);
						}
						self.core.early_1rtt.push(EarlyPacket {
							remote,
							ecn,
							number,
							packet,
						});
					} else {
						trace!("dropping short packet during handshake");
					}
					return;
				} else {
					if let Header::Initial(InitialHeader { token, .. }) = &packet.header
						&& let State::Handshake(hs) = &self.core.state
						&& self.core.side.is_server()
						&& token != &hs.expected_token
					{
						// Clients must send the same retry token in every Initial. Initial
						// packets can be spoofed, so we discard rather than killing the
						// connection.
						warn!("discarding Initial with invalid retry token");
						return;
					}

					self.process_authenticated_packet(now, path, remote, ecn, number, packet)
				}
			}
		};

		self.finish_packet(now, path, remote, result, was_closed, was_drained);

		if !self.core.state.is_handshake() {
			// The handshake is over. Process the 1-RTT packets that arrived during it, in order.
			for early in mem::take(&mut self.core.early_1rtt) {
				if self.core.state.is_closed() {
					break;
				}
				let _guard = trace_span!("recv", space = ?SpaceId::Data, pn = early.number).entered();
				trace!("processing short packet buffered during handshake");
				let was_closed = self.core.state.is_closed();
				let was_drained = self.core.state.is_drained();
				// Only path 0 runs during the handshake
				let result = self.process_authenticated_packet(
					now,
					PathId::ZERO,
					early.remote,
					early.ecn,
					Some(early.number),
					early.packet,
				);
				self.finish_packet(now, PathId::ZERO, early.remote, result, was_closed, was_drained);
			}
		}
	}

	/// Process a packet that has been decrypted and authenticated
	fn process_authenticated_packet(
		&mut self,
		now: Instant,
		path: PathId,
		remote: SocketAddr,
		ecn: Option<EcnCodepoint>,
		number: Option<u64>,
		packet: Packet,
	) -> Result<(), Error> {
		if !self.core.state.is_closed() {
			let spin = match packet.header {
				Header::Short { spin, .. } => spin,
				_ => false,
			};
			let (p, others) = self.paths.split(path);
			self.core
				.on_packet_authenticated(now, p, &others, packet.header.space(), ecn, number, spin);
		}
		let result = self.process_decrypted_packet(now, path, remote, number, packet);
		// Only a protected packet is the peer's word: anyone on the path can send a Retry or a
		// Version Negotiation packet. One from another address, such as a probe of a new path,
		// says nothing of the active one.
		// The packet may have closed the path
		let closed = self.core.state.is_closed();
		if number.is_some()
			&& let Some(p) = self.paths.get_mut(path)
			&& remote == p.data.remote
		{
			p.on_heard(now, closed);
		}
		result
	}

	/// Apply the state transitions that follow processing a packet
	fn finish_packet(
		&mut self,
		now: Instant,
		path: PathId,
		remote: SocketAddr,
		result: Result<(), Error>,
		was_closed: bool,
		was_drained: bool,
	) {
		// State transitions for error cases
		if let Err(Error::Reset) = result
			&& matches!(
				self.core.state,
				State::Closed(_) | State::Draining { .. } | State::Drained
			) {
			// Preserve the original close reason once the connection has closed.
			self.core.state = State::Drained;
		} else if let Err(conn_err) = result {
			self.core.lose(conn_err.clone());
			self.core.state = match conn_err {
				Error::ApplicationClosed(reason) => State::closed(reason),
				Error::ConnectionClosed(reason) => State::closed(reason),
				Error::Reset
				| Error::TransportError(TransportError {
					code: TransportErrorCode::AEAD_LIMIT_REACHED,
					..
				}) => State::Drained,
				Error::TimedOut | Error::HandshakeTimeout => {
					unreachable!("timeouts aren't generated by packet processing");
				}
				Error::TransportError(err) => {
					debug!("closing connection due to transport error: {}", err);
					State::closed(err)
				}
				Error::VersionMismatch => State::Draining { send_close: false },
				Error::LocallyClosed { .. } => {
					unreachable!("LocallyClosed isn't generated by packet processing");
				}
				Error::CidsExhausted => {
					unreachable!("CidsExhausted isn't generated by packet processing");
				}
			};
		}

		if !was_closed && self.core.state.is_closed() {
			self.close_common();
			if !self.core.state.is_drained() {
				self.set_close_timer(now);
			}
		}
		if matches!(self.core.state, State::Draining { .. } | State::Drained) {
			self.core.report_draining();
		}
		if !was_drained && self.core.state.is_drained() {
			self.core.endpoint_events.push_back(EndpointEventInner::Drained);
			// Close timer may have been started previously, e.g. if we sent a close and got a
			// stateless reset in response
			self.core.timers.stop(Timer::Close);
		}

		// Transmit CONNECTION_CLOSE if necessary
		if let State::Closed(closed) = &mut self.core.state {
			closed.send_close = self.paths.get(path).is_some_and(|p| remote == p.data.remote);
		}
	}

	fn process_decrypted_packet(
		&mut self,
		now: Instant,
		path: PathId,
		remote: SocketAddr,
		number: Option<u64>,
		packet: Packet,
	) -> Result<(), Error> {
		let state = match &mut self.core.state {
			State::Established => {
				match packet.header.space() {
					SpaceId::Data => self.process_payload(now, path, remote, number.unwrap(), packet)?,
					_ if packet.header.has_frames() => self.process_early_payload(now, packet)?,
					_ => {
						trace!("discarding unexpected pre-handshake packet");
					}
				}
				return Ok(());
			}
			State::Closed(closed) => {
				let send_close = closed.send_close;
				for result in frame::Iter::new(packet.payload.freeze(), self.core.multipath.is_some())? {
					let frame = match result {
						Ok(frame) => frame,
						Err(err) => {
							debug!("frame decoding error: {err:?}");
							continue;
						}
					};

					if let Frame::Padding = frame {
						continue;
					};

					self.core.stats.frame_rx.record(&frame);

					if let Frame::Close(_) = frame {
						trace!("draining");
						// A close still due goes out once more, as the draining state's one reply.
						self.core.state = State::Draining { send_close };
						break;
					}
				}
				return Ok(());
			}
			State::Draining { .. } | State::Drained => return Ok(()),
			State::Handshake(state) => state,
		};
		// Whether a server Initial was processed or a Retry accepted. Packets the client discards
		// never count, or a forged Retry would make it ignore the genuine one.
		let processed_server_packet = state.rem_cid_set || self.core.retry_src_cid.is_some();

		match packet.header {
			Header::Retry { src_cid: rem_cid, .. } => {
				if self.core.side.is_server() {
					return Err(TransportError::PROTOCOL_VIOLATION("client sent Retry").into());
				}

				if processed_server_packet
                            || packet.payload.len() <= 16 // token + 16 byte tag
                            || !self.core.crypto.is_valid_retry(
                                self.core.cids[PathId::ZERO].remote().active(),
                                &packet.header_data,
                                &packet.payload,
                            )
                            || rem_cid == self.core.initial_dst_cid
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
				self.core.retry_src_cid = Some(rem_cid);
				self.core.cids[PathId::ZERO].remote_mut().update_initial_cid(rem_cid);
				self.core.rem_handshake_cid = rem_cid;

				let p = &mut self.paths[PathId::ZERO];
				if let Some(info) = p.spaces[SpaceId::Initial].sent_packets.remove(0) {
					if let Some(acked) = p.on_acked(&info, None) {
						p.data.congestion.on_ack(congestion::Ack {
							now,
							packets: &[acked],
							in_flight: p.data.in_flight.bytes,
							app_limited: p.app_limited,
							rtt: p.data.rtt.get(),
						});
					}
					Core::on_frames_acked(
						&mut self.core.streams,
						&mut self.core.spaces[SpaceId::Data].pending,
						info,
					);
				}

				self.discard_space(now, SpaceId::Initial); // Make sure we clean up after any retransmitted Initials
				self.core.spaces[SpaceId::Initial] = PacketSpace {
					crypto: Some(self.core.crypto.initial_keys(rem_cid, self.core.side.side())),
					crypto_offset: client_hello.len() as u64,
					..PacketSpace::new()
				};
				// Packet numbers keep counting up past the Retry
				let numbers = &mut self.paths[PathId::ZERO].spaces[SpaceId::Initial];
				*numbers = NumberSpace {
					next_packet_number: numbers.next_packet_number,
					..NumberSpace::new(now)
				};
				self.core.spaces[SpaceId::Initial]
					.pending
					.crypto
					.push_back(frame::Crypto {
						offset: 0,
						data: client_hello,
					});

				let token_len = packet.payload.len() - 16;
				let ConnectionSide::Client { token, .. } = &mut self.core.side else {
					unreachable!("we already short-circuited if we're server");
				};
				*token = packet.payload.freeze().split_to(token_len);
				self.core.state = State::Handshake(state::Handshake {
					expected_token: Bytes::new(),
					rem_cid_set: false,
					client_hello: None,
					ack_heard: false,
				});
				Ok(())
			}
			Header::Long {
				ty: LongType::Handshake,
				src_cid: rem_cid,
				..
			} => {
				if rem_cid != self.core.rem_handshake_cid {
					debug!(
						"discarding packet with mismatched remote CID: {} != {}",
						self.core.rem_handshake_cid, rem_cid
					);
					return Ok(());
				}
				self.on_path_validated(PathId::ZERO);

				self.process_early_payload(now, packet)?;
				if self.core.state.is_closed() {
					return Ok(());
				}

				if self.core.crypto.is_handshaking() {
					trace!("handshake ongoing");
					return Ok(());
				}

				if self.core.side.is_client() {
					// Client-only because server params were set from the client's Initial
					let params = self.core.crypto.transport_parameters()?.ok_or_else(|| {
						TransportError::new(
							TransportErrorCode::crypto(0x6d),
							"transport parameters missing".to_owned(),
						)
					})?;

					if let Some(token) = params.stateless_reset_token {
						self.set_reset_token(PathId::ZERO, token);
					}
					self.handle_peer_params(params)?;
					self.issue_first_cids(now);
				} else {
					// Server-only
					self.core.spaces[SpaceId::Data].pending.handshake_done = true;
					self.discard_space(now, SpaceId::Handshake);
					self.core.crypto.confirmed();
					self.core.streams.waits.confirmed();
					trace!("handshake confirmed");
				}

				self.core.streams.waits.connected();
				self.core.state = State::Established;
				// Swap the handshake idle timeout for the negotiated one.
				self.reset_idle_timeout(now, SpaceId::Data);
				trace!("established");
				Ok(())
			}
			Header::Initial(InitialHeader { src_cid: rem_cid, .. }) => {
				if !state.rem_cid_set {
					trace!("switching remote CID to {}", rem_cid);
					let mut state = state.clone();
					self.core.cids[PathId::ZERO].remote_mut().update_initial_cid(rem_cid);
					self.core.rem_handshake_cid = rem_cid;
					self.core.orig_rem_cid = rem_cid;
					state.rem_cid_set = true;
					self.core.state = State::Handshake(state);
				} else if rem_cid != self.core.rem_handshake_cid {
					debug!(
						"discarding packet with mismatched remote CID: {} != {}",
						self.core.rem_handshake_cid, rem_cid
					);
					return Ok(());
				}

				let starting_space = self.core.highest_space;
				self.process_early_payload(now, packet)?;

				if self.core.side.is_server()
					&& starting_space == SpaceId::Initial
					&& self.core.highest_space != SpaceId::Initial
				{
					let params = self.core.crypto.transport_parameters()?.ok_or_else(|| {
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
			Header::VersionNegotiate { .. } => {
				// RFC 9000 6.2: discard once any other packet was processed
				if processed_server_packet {
					return Ok(());
				}
				let supported = packet.payload.chunks(4).any(|x| match <[u8; 4]>::try_from(x) {
					Ok(version) => self.core.version.wire() == u32::from_be_bytes(version),
					Err(_) => false,
				});
				if supported {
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

	/// Process an Initial or Handshake packet payload
	fn process_early_payload(&mut self, now: Instant, packet: Packet) -> Result<(), TransportError> {
		debug_assert_ne!(packet.header.space(), SpaceId::Data);
		let space = packet.header.space();
		let read = self.core.spaces[space].crypto_stream.bytes_read();
		let payload_len = packet.payload.len();
		let mut ack_eliciting = false;
		for result in frame::Iter::new(packet.payload.freeze(), self.core.multipath.is_some())? {
			let frame = result?;
			let span = match frame {
				Frame::Padding => continue,
				_ => Some(trace_span!("frame", ty = %frame.ty())),
			};

			self.core.stats.frame_rx.record(&frame);

			let _guard = span.as_ref().map(|x| x.enter());
			ack_eliciting |= frame.is_ack_eliciting();

			// Process frames
			match frame {
				Frame::Padding | Frame::Ping => {}
				Frame::Crypto(frame) => {
					self.read_crypto(packet.header.space(), &frame, payload_len)?;
				}
				Frame::Ack(ack) if ack.timestamps.is_none() && ack.path.is_none() => {
					let p = &mut self.paths[PathId::ZERO];
					self.core.on_ack_received(now, p, packet.header.space(), ack)?;
				}
				// Per RFC 9000 §12.4 Table 3, only a CONNECTION_CLOSE frame of type 0x1c may
				// appear in Initial or Handshake packets. An application close (0x1d) falls
				// through to the catch-all arm below.
				Frame::Close(reason @ Close::Connection(_)) => {
					self.core.lose(reason.into());
					self.core.state = State::Draining { send_close: false };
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
			self.paths[PathId::ZERO].spaces[space]
				.pending_acks
				.set_immediate_ack_required();
			// A peer probing without moving its handshake forward, by repeating its CRYPTO or
			// with a PING, is missing some of ours (RFC 9002 §6.2.3)
			if self.core.spaces[space].crypto_stream.bytes_read() == read {
				self.recover_crypto_early(now, Missing::Ours);
			}
		} else if space == SpaceId::Handshake
			&& self.core.side.is_server()
			&& let State::Handshake(state) = &self.core.state
			&& !state.ack_heard
			&& !self.paths[PathId::ZERO].spaces[space].has_in_flight()
			&& self.core.spaces[space].pending.crypto.is_empty()
		{
			// A client's ACK-only packet before its Finished, leaving it holding our whole flight,
			// such as its answer to our PING. We have nothing left to send that would carry an
			// ACK, and until we acknowledge one of its Handshake packets it cannot declare a lost
			// Finished lost, and keeps its PTO backed off as if we had not validated its address
			// (RFC 9002 §6.2.1, §6.2.2.1), which can hold the Finished past a handshake timeout.
			// RFC 9000 §13.2.1 forbids answering a non-ack-eliciting packet with another, so the
			// ACK rides with a PING; the exchange ends once the client acknowledges one.
			let numbers = &mut self.paths[PathId::ZERO].spaces[space];
			numbers.pending_acks.set_immediate_ack_required();
			numbers.ping_pending = true;
		}

		self.write_crypto();
		Ok(())
	}

	fn process_payload(
		&mut self,
		now: Instant,
		path: PathId,
		remote: SocketAddr,
		number: u64,
		packet: Packet,
	) -> Result<(), TransportError> {
		let payload = packet.payload.freeze();
		// Earned before anything this packet carries is charged against the cap, and granted now:
		// the refill retires the credit deadline, so a later timeout would not grant it.
		if self.core.streams.grant_receive_rate(now) {
			self.core.spaces[SpaceId::Data].pending.max_data = true;
		}
		let mut is_probing_packet = true;
		let mut close = None;
		let payload_len = payload.len();
		let mut ack_eliciting = false;
		let mut frames = frame::Iter::new(payload, self.core.multipath.is_some())?;
		while let Some((result, frame_size)) = frames.next_with_size() {
			let frame = result?;
			let span = match frame {
				Frame::Padding => continue,
				_ => Some(trace_span!("frame", ty = %frame.ty())),
			};

			self.core.stats.frame_rx.record(&frame);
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
				Frame::Padding | Frame::PathChallenge(_) | Frame::PathResponse(_) | Frame::NewConnectionId(_) => {}
				_ => {
					is_probing_packet = false;
				}
			}
			match frame {
				Frame::Crypto(frame) => {
					self.read_crypto(SpaceId::Data, &frame, payload_len)?;
				}
				Frame::Stream(frame) => {
					if self.core.streams.received(frame, payload_len)? {
						self.core.spaces[SpaceId::Data].pending.max_data = true;
					}
				}
				Frame::Ack(ack) => {
					// Only 1-RTT packets carry receive timestamps, and only to a peer that asked
					if ack.timestamps.is_some()
						&& (!packet.header.is_short() || self.core.config.receive_timestamps.is_none())
					{
						return Err(TransportError::PROTOCOL_VIOLATION("unexpected receive timestamps"));
					}
					let acked = match ack.path {
						None => PathId::ZERO,
						Some(id) => self.frame_path(id)?,
					};
					// A PATH_ACK of a path this end already freed is late, and ignored (RFC 10069
					// section 4)
					if let Some(p) = self.paths.get_mut(acked) {
						self.core.on_ack_received(now, p, SpaceId::Data, ack)?;
					}
				}
				Frame::Padding | Frame::Ping => {}
				Frame::Close(reason) => {
					close = Some(reason);
				}
				Frame::PathChallenge(token) => {
					// Answered on the path it came in on (RFC 10069 section 3.1)
					let p = &mut self.paths[path];
					let current = p.data.remote;
					p.responses.push(number, token, remote, current);
					if remote == current {
						// PATH_CHALLENGE on active path, possible off-path packet forwarding
						// attack. Send a non-probing packet to recover the active path.
						match self.core.peer_supports_ack_frequency() {
							true => self.immediate_ack(path),
							false => self.ping_path(path),
						}
					}
				}
				Frame::PathResponse(token) => self.received_path_response(now, path, remote, token),
				Frame::MaxData(bytes) => {
					self.core.streams.received_max_data(bytes);
				}
				Frame::MaxStreamData { id, offset } => {
					self.core.streams.received_max_stream_data(id, offset)?;
				}
				Frame::MaxStreams { dir, count } => {
					self.core.streams.received_max_streams(dir, count)?;
				}
				Frame::ResetStream(frame) => {
					if frame.reliable_size.is_some() && !self.core.config.reset_stream_at {
						// We never advertised it, so it is an unknown frame type
						let mut err = TransportError::FRAME_ENCODING_ERROR("unsupported RESET_STREAM_AT");
						err.frame = Some(frame::FrameType::RESET_STREAM_AT);
						return Err(err);
					}
					if self.core.streams.received_reset(frame)? {
						self.core.spaces[SpaceId::Data].pending.max_data = true;
					}
				}
				Frame::DataBlocked { offset } => {
					debug!(offset, "peer claims to be blocked at connection level");
				}
				Frame::StreamDataBlocked { id, offset } => {
					if id.initiator() == self.core.side.side() && id.dir() == Dir::Uni {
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
					if let Some(reliable_size) = self.core.streams.received_stop_sending(id, error_code)? {
						self.core.spaces[SpaceId::Data]
							.pending
							.reset_stream
							.push((id, reliable_size));
					}
				}
				Frame::RetireConnectionId {
					path: retired,
					sequence,
				} => {
					let retired = match retired {
						None => PathId::ZERO,
						Some(id) => self.frame_path(id)?,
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
					let issued = match frame.path {
						None => PathId::ZERO,
						Some(id) => self.frame_path(id)?,
					};
					if !self.received_new_cid(issued, frame)? {
						continue;
					}
				}
				Frame::NewToken(NewToken { token }) => {
					let ConnectionSide::Client {
						token_store,
						server_name,
						..
					} = &self.core.side
					else {
						return Err(TransportError::PROTOCOL_VIOLATION("client sent NEW_TOKEN"));
					};
					if token.is_empty() {
						return Err(TransportError::FRAME_ENCODING_ERROR("empty token"));
					}
					trace!("got new token");
					token_store.insert(server_name, token);
				}
				Frame::Datagram(datagram) => {
					// The transport parameter limits the encoded frame size, not its heap usage.
					if self
						.core
						.config
						.datagram
						.receive_buffer
						.is_some_and(|window| frame_size > window.min(u16::MAX.into()))
					{
						return Err(TransportError::PROTOCOL_VIOLATION("oversized datagram"));
					}
					if !self.core.streams.admit_datagram(datagram.data.len()) {
						debug!("dropping datagram past the receive rate cap");
						continue;
					}
					if self
						.core
						.datagrams
						.received(datagram, &self.core.config.datagram.receive_buffer)?
					{
						self.core.streams.waits.wake_datagram();
					}
				}
				Frame::AckFrequency(ack_frequency) => {
					if !self.core.ack_frequency.ack_frequency_received(&ack_frequency)? {
						// The AckFrequency frame is stale (we have already received a more recent one)
						continue;
					}

					// It governs every path's acknowledgements, and our `max_ack_delay` has been
					// updated, so we may need to adjust each path's associated timeout
					for p in self.paths.values_mut() {
						let pending_acks = &mut p.spaces[SpaceId::Data].pending_acks;
						pending_acks.set_ack_frequency_params(&ack_frequency);
						if let Some(timeout) = pending_acks.max_ack_delay_timeout(self.core.ack_frequency.max_ack_delay)
						{
							p.timers.set(PathTimer::MaxAckDelay, timeout);
						}
					}
				}
				Frame::ImmediateAck => {
					// This frame can only be sent in the Data space
					self.paths[path].spaces[SpaceId::Data]
						.pending_acks
						.set_immediate_ack_required();
				}
				Frame::HandshakeDone => {
					if self.core.side.is_server() {
						return Err(TransportError::PROTOCOL_VIOLATION("client sent HANDSHAKE_DONE"));
					}
					if self.core.spaces[SpaceId::Handshake].crypto.is_some() {
						self.discard_space(now, SpaceId::Handshake);
					}
					self.core.streams.waits.confirmed();
					trace!("handshake confirmed");
				}
				Frame::PathAbandon(frame) => {
					let abandoned = self.frame_path(frame.path)?;
					self.received_path_abandon(now, abandoned, frame.error_code)?;
				}
				Frame::PathStatus(frame) => {
					let id = self.frame_path(frame.path)?;
					self.received_path_status(id, frame.sequence, frame.status);
				}
				Frame::MaxPathId(max) => self.received_max_path_id(now, max)?,
				Frame::PathsBlocked(max) => {
					// Informational: this end raises its limit as paths are freed, whatever the
					// peer asks (RFC 10069 section 4.7)
					self.frame_path(max)?;
					debug!(%max, "peer is blocked opening paths");
				}
				Frame::PathCidsBlocked { path: blocked, next } => {
					let blocked = self.frame_path(blocked)?;
					self.received_path_cids_blocked(blocked, next)?;
				}
			}
		}

		// The packet may have abandoned its own path, which still acknowledges what it received
		let p = &mut self.paths[path];
		let space = &mut p.spaces[SpaceId::Data];
		if space
			.pending_acks
			.packet_received(now, number, ack_eliciting, &space.dedup)
		{
			p.timers.set(
				PathTimer::MaxAckDelay,
				now.saturating_add(self.core.ack_frequency.max_ack_delay),
			);
			p.next_bundled_ack_time = Some(now);
		}
		let migrating =
			remote != p.data.remote && !is_probing_packet && number == p.spaces[SpaceId::Data].rx_packet && p.is_open();

		// Issue stream ID credit due to ACKs of outgoing finish/resets and incoming finish/resets
		// on stopped streams. Incoming finishes/resets on open streams are not handled here as they
		// are only freed, and hence only issue credit, once the application has been notified
		// during a read on the stream.
		let pending = &mut self.core.spaces[SpaceId::Data].pending;
		self.core.streams.queue_max_stream_id(pending);

		if let Some(reason) = close {
			self.core.lose(reason.into());
			// Reply with a close of our own, the one packet draining allows (RFC 9000 §10.2.2)
			self.core.state = State::Draining { send_close: true };
		}

		if migrating {
			let ConnectionSide::Server { server_config } = &self.core.side else {
				panic!("packets from unknown remote should be dropped by clients");
			};
			debug_assert!(
				server_config.migration,
				"migration-initiating packets should have been dropped immediately"
			);
			self.migrate(now, path, remote);
			// Break linkability, if possible
			self.update_rem_cid(path);
			self.paths[path].spin = false;
		}

		Ok(())
	}

	fn migrate(&mut self, now: Instant, path: PathId, remote: SocketAddr) {
		trace!(%path, %remote, "migration initiated");
		// The peer is back on the address validated before an apparent migration, which was
		// spurious, as when an attacker forwards a copy of its packet (RFC 9000 §9.3.3). Return to
		// that 4-tuple, skipping validation and keeping its loss detection and congestion state
		// (§9.3).
		if let Some(prev) = self.paths[path].prev.take_if(|prev| prev.1.remote == remote) {
			trace!("returning to the previous path");
			self.fall_back(now, path, prev.1);
			return;
		}
		self.core.path_counter = self.core.path_counter.wrapping_add(1);
		// Reset rtt/congestion state for new path unless it looks like a NAT rebinding: only the
		// port changed (RFC 9000 §9.4). A dual-stack socket reports an IPv4 peer as IPv4-mapped
		// IPv6, so compare canonical addresses.
		// Note that the congestion window will not grow until validation terminates. Helps mitigate
		// amplification attacks performed by spoofing source addresses.
		let current = &self.paths[path].data;
		let mut new_path = if remote.ip().to_canonical() == current.remote.ip().to_canonical() {
			PathData::from_previous(remote, current, self.core.path_counter)
		} else {
			let peer_max_udp_payload_size =
				u16::try_from(self.core.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX);
			PathData::new(
				remote,
				self.core.allow_mtud,
				Some(peer_max_udp_payload_size),
				self.core.path_counter,
				now,
				self.core.rng.random(),
				&self.core.config,
			)
		};
		bandwidth_probe::report_target(&mut *new_path.congestion, self.core.bandwidth_probe.target());
		new_path.challenge = Some(Challenge::new(self.core.rng.random()));
		let prev_pto = self.pto(path, SpaceId::Data);

		let mut prev = self.replace_path(now, path, new_path);
		self.core.drop_oversized_datagrams(&self.paths[self.core.data_path]);

		// Don't clobber the original path if the previous one hasn't been validated yet
		if prev.challenge.is_none() {
			prev.challenge = Some(Challenge::new(self.core.rng.random()));
			// We haven't updated the remote CID yet, this captures the remote CID we were using on
			// the previous path.
			let cid = self.core.cids[path].remote().active();
			self.paths[path].prev = Some(Box::new((cid, prev)));
		}

		let pto = cmp::max(self.pto(path, SpaceId::Data), prev_pto);
		self.paths[path]
			.timers
			.set(PathTimer::PathValidation, now.saturating_add(3 * pto));
		self.report(path);
	}

	/// Return `path` to the 4-tuple the peer left, abandoning the unvalidated ones it moved to
	fn fall_back(&mut self, now: Instant, path: PathId, prev: PathData) {
		self.replace_path(now, path, prev);
		let p = &mut self.paths[path];
		p.data.challenge = None;
		p.timers.stop(PathTimer::PathValidation);

		// No 4-tuple counts what went out on the abandoned ones in flight, so loss detection would
		// never find it lost: requeue it, as those addresses may never have reached the peer. A
		// late ACK of it then goes unmatched, as one of a packet already declared lost may.
		let generation = p.data.generation();
		let space = &mut p.spaces[SpaceId::Data];
		let sent: Vec<u64> = space
			.sent_packets
			.range(..)
			.filter(|(_, info)| info.path_generation != generation)
			.map(|(pn, _)| pn)
			.collect();
		for packet in sent {
			let info = self.paths[path].spaces[SpaceId::Data]
				.sent_packets
				.remove(packet)
				.expect("listed above");
			// A probe's duplicates leave the loss of their data to the originals
			if !info.bandwidth_probe {
				for frame in info.stream_frames {
					self.core.streams.retransmit(frame);
				}
			}
			self.core.ack_frequency.on_lost(path, packet);
			self.core.spaces[SpaceId::Data].pending |= info.retransmits;
		}

		self.core.drop_oversized_datagrams(&self.paths[self.core.data_path]);
		self.set_loss_detection_timer(now, path);
		self.report(path);
	}

	/// Make `data` the current 4-tuple of `path`, returning the one it replaces
	fn replace_path(&mut self, now: Instant, path: PathId, data: PathData) -> PathData {
		let p = &mut self.paths[path];
		// The old 4-tuple's congestion wait ends with it.
		p.observe_congestion(now, true);
		let old = mem::replace(&mut p.data, data);
		// A reset now comes from the new address, even while the path keeps its CID
		self.register_reset_token(path);
		old
	}

	/// Handle a change in the local address, i.e. an active migration of the path carrying data
	pub fn local_address_changed(&mut self) {
		self.update_rem_cid(self.core.data_path);
		self.ping();
		// The PING and any RETIRE_CONNECTION_ID are due now.
		self.core.streams.waits.wake_transmit();
	}

	/// Switch `path` to a previously unused remote connection ID, if possible
	fn update_rem_cid(&mut self, path: PathId) {
		let Some(cids) = self.core.cids.get_mut(path).and_then(|cids| cids.remote.as_mut()) else {
			return;
		};
		let Some((reset_token, retired)) = cids.next() else {
			return;
		};

		// Retire the current remote CID and any CIDs we had to skip.
		self.core.spaces[SpaceId::Data]
			.pending
			.retire_cids
			.extend(retired.map(|seq| (path, seq)));
		self.set_reset_token(path, reset_token);
	}

	/// Switch `path` to the stateless reset token of the peer's CID it now sends to
	fn set_reset_token(&mut self, path: PathId, reset_token: ResetToken) {
		if let Some(cids) = self.core.cids.get_mut(path) {
			cids.reset_token = Some(reset_token);
		}
		self.register_reset_token(path);
	}

	/// Tell the endpoint which stateless reset token `path` expects from which address
	///
	/// A path the peer issued CIDs for before it opened has no address yet: it registers once it
	/// opens, so a reset from its own address, not another path's, reaches the connection.
	pub(super) fn register_reset_token(&mut self, path: PathId) {
		if let (Some(p), Some(token)) = (
			self.paths.get(path),
			self.core.cids.get(path).and_then(|cids| cids.reset_token),
		) {
			self.core
				.endpoint_events
				.push_back(EndpointEventInner::ResetToken(path, p.data.remote, token));
		}
	}

	/// The stateless reset token `path` expects from the peer
	#[cfg(test)]
	pub(crate) fn reset_token(&self, path: PathId) -> Option<ResetToken> {
		self.core.cids.get(path)?.reset_token
	}

	/// Issue an initial set of connection IDs to the peer upon connection, for every path either
	/// end may open as well as the first
	fn issue_first_cids(&mut self, now: Instant) {
		if self.core.cid_len == 0 {
			return;
		}

		// Subtract 1 to account for the CID we supplied while handshaking
		let mut n = self.core.peer_params.issue_cids_limit() - 1;
		if let ConnectionSide::Server { server_config } = &self.core.side
			&& server_config.has_preferred_address()
		{
			// We also sent a CID in the transport parameters
			n -= 1;
		}
		self.core
			.endpoint_events
			.push_back(EndpointEventInner::NeedIdentifiers(PathId::ZERO, now, n));
		self.issue_path_cids(now);
	}

	/// Stop every timer, as the connection closes
	fn close_common(&mut self) {
		let (p, mut others) = self.paths.split(self.paths.lowest());
		self.core.close_common(p, &mut others);
	}

	fn set_close_timer(&mut self, now: Instant) {
		self.core.set_close_timer(now, self.max_pto(self.core.highest_space));
	}

	/// Handle transport parameters received from the peer
	fn handle_peer_params(&mut self, params: TransportParameters) -> Result<(), TransportError> {
		if Some(self.core.orig_rem_cid) != params.initial_src_cid
			|| (self.core.side.is_client()
				&& (Some(self.core.initial_dst_cid) != params.original_dst_cid
					|| self.core.retry_src_cid != params.retry_src_cid))
		{
			return Err(TransportError::TRANSPORT_PARAMETER_ERROR("CID authentication failure"));
		}
		// RFC 10069 section 2.1: paths need connection IDs to tell them apart
		if params.initial_max_path_id.is_some() && params.initial_src_cid.is_none_or(|cid| cid.is_empty()) {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"initial_max_path_id with an empty connection ID",
			));
		}

		self.set_peer_params(params);

		Ok(())
	}

	fn set_peer_params(&mut self, params: TransportParameters) {
		self.core.streams.set_params(&params);
		self.core.idle_timeout =
			negotiate_max_idle_timeout(self.core.config.max_idle_timeout(), Some(params.max_idle_timeout));
		self.core.ping_interval = Some(transport::ping_interval(
			self.core.config.ping_interval,
			self.core.idle_timeout,
		));
		trace!(
			"negotiated max idle timeout {:?}, ping interval {:?}",
			self.core.idle_timeout, self.core.ping_interval
		);
		if let Some(info) = params.preferred_address {
			// Path 0's, as RFC 10069 section 2.2 has it
			self.core.cids[PathId::ZERO]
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
		// Both ends set a path limit, so both speak multipath
		if let (Some(paths), Some(remote_max)) = (self.core.config.max_paths, params.initial_max_path_id) {
			// Path 0 is still the 4-tuple the handshake reached, and holds this end's own CIDs
			let handshake_remote = self.paths[PathId::ZERO].data.remote;
			let cid_lifetime = self.core.cids[PathId::ZERO].local.lifetime();
			self.core.multipath = Some(Box::new(Multipath::new(
				paths,
				remote_max,
				handshake_remote,
				cid_lifetime,
			)));
		}
		self.core.ack_frequency.peer_max_ack_delay = get_max_ack_delay(&params);
		// A timestamp costs at least a byte, so the MTU bounds how many one ACK can carry
		self.core.receive_timestamps = (params.max_receive_timestamps_per_ack.0 != 0).then(|| {
			receive_timestamps::Log::new(
				params.max_receive_timestamps_per_ack.0,
				params.receive_timestamps_exponent.0,
			)
		});
		self.core.peer_params = params;
		// Only path 0 exists until the handshake completes
		let path = &mut self.paths[PathId::ZERO].data;
		let mtu = path.mtud.current_mtu();
		path.mtud.on_peer_max_udp_payload_size_received(
			u16::try_from(self.core.peer_params.max_udp_payload_size.into_inner()).unwrap_or(u16::MAX),
		);
		// A peer limit below the initial MTU shrinks the datagrams the controller sizes its
		// minimum window and pacing burst by
		if path.mtud.current_mtu() != mtu {
			path.congestion.on_mtu_update(path.mtud.current_mtu());
		}
	}

	fn decrypt_packet(
		&mut self,
		now: Instant,
		path: PathId,
		packet: &mut Packet,
	) -> Result<Option<u64>, Option<TransportError>> {
		let result = packet_crypto::decrypt_packet_body(
			packet,
			path,
			&self.core.spaces,
			&self.paths[path].spaces,
			self.core.key_phase,
			self.core.prev_crypto.as_ref(),
			self.core.next_crypto.as_ref(),
		)?;

		let Some(result) = result else {
			return Ok(None);
		};

		if result.outgoing_key_update_acked
			&& let Some(prev) = self.core.prev_crypto.as_mut()
		{
			prev.end_packet = Some((path, result.number, now));
			self.set_key_discard_timer(packet.header.space());
		}

		if result.incoming_key_update {
			trace!("key update authenticated");
			self.core.update_keys(Some((path, result.number, now)), true);
			self.set_key_discard_timer(packet.header.space());
		}

		Ok(Some(result.number))
	}

	#[cfg(test)]
	pub(crate) fn disable_peer_ack_frequency(&mut self) {
		self.core.peer_params.min_ack_delay = None;
	}

	/// Pretends the peer advertised `delay` as its min_ack_delay, as a stack with a coarser timer
	/// does
	#[cfg(test)]
	pub(crate) fn set_peer_min_ack_delay(&mut self, delay: Duration) {
		self.core.peer_params.min_ack_delay = Some(VarInt::from_u64(delay.as_micros() as u64).unwrap());
	}

	/// Send an IMMEDIATE_ACK frame to the remote endpoint
	///
	/// According to the spec, this will result in an error if the remote endpoint does not support
	/// the Acknowledgement Frequency extension
	pub(crate) fn immediate_ack(&mut self, path: PathId) {
		self.paths[path].spaces[self.core.highest_space].immediate_ack_pending = true;
	}

	/// Decodes a packet, returning its decrypted payload, so it can be inspected in tests
	#[cfg(test)]
	pub(crate) fn decode_packet(&self, event: &ConnectionEvent) -> Option<Vec<u8>> {
		let (
			path,
			DatagramConnectionEvent {
				first_decode,
				remaining,
				..
			},
		) = match &event.0 {
			ConnectionEventInner::Datagram(datagram) => (PathId::ZERO, datagram),
			ConnectionEventInner::PathDatagram(datagram) => (datagram.path, &datagram.datagram),
			ConnectionEventInner::NewIdentifiers(..) => return None,
		};

		if remaining.is_some() {
			panic!("Packets should never be coalesced in tests");
		}

		let reset_token = self.core.cids.get(path).and_then(|cids| cids.reset_token);
		let decrypted_header = packet_crypto::unprotect_header(first_decode.clone(), &self.core.spaces, reset_token)?;

		let mut packet = decrypted_header.packet?;
		packet_crypto::decrypt_packet_body(
			&mut packet,
			path,
			&self.core.spaces,
			&self.paths.get(path)?.spaces,
			self.core.key_phase,
			self.core.prev_crypto.as_ref(),
			self.core.next_crypto.as_ref(),
		)
		.ok()?;

		Some(packet.payload.to_vec())
	}

	/// The largest packet number received in `space` on path 0
	#[cfg(test)]
	pub(crate) fn largest_received(&self, space: SpaceId) -> u64 {
		self.paths[PathId::ZERO].spaces[space].rx_packet
	}

	/// Encrypts `payload` as this connection's next packet in `space` on path 0, untracked, so
	/// tests can send frames a correct peer never would
	#[cfg(test)]
	pub(crate) fn forge_packet(&mut self, now: Instant, space: SpaceId, payload: &[u8]) -> Vec<u8> {
		let mut buf = Vec::new();
		let dst_cid = self.core.cids[PathId::ZERO].remote().active();
		let (p, mut others) = self.paths.split(PathId::ZERO);
		let builder = PacketBuilder::new(
			now,
			space,
			dst_cid,
			&mut buf,
			usize::MAX,
			0,
			true,
			&mut self.core,
			p,
			&mut others,
		)
		.expect("connection can still send");
		buf.extend_from_slice(payload);
		builder.finish(&mut self.core, now, &mut buf);
		buf
	}

	/// The packet number this connection sends next in `space` on path 0, and the largest the
	/// peer acknowledged
	#[cfg(test)]
	pub(crate) fn packet_numbers(&self, space: SpaceId) -> (u64, Option<u64>) {
		let space = &self.paths[PathId::ZERO].spaces[space];
		(space.next_packet_number, space.largest_acked_packet)
	}

	/// The ECN codepoints counted on packets received in `space` on path 0, as this connection's
	/// ACKs report
	#[cfg(test)]
	pub(crate) fn ecn_counters(&self, space: SpaceId) -> frame::EcnCounts {
		self.paths[PathId::ZERO].spaces[space].ecn_counters
	}

	/// Whether the 4-tuple the peer moved away from on path 0 is still kept to fall back to
	#[cfg(test)]
	pub(crate) fn has_prev_path(&self) -> bool {
		self.paths[PathId::ZERO].prev.is_some()
	}

	/// Bytes in flight on the path carrying data, and its congestion window
	#[cfg(test)]
	pub(crate) fn in_flight_and_window(&self) -> (u64, u64) {
		let data = &self.paths[self.core.data_path].data;
		(data.in_flight.bytes, data.congestion.window())
	}

	/// When the pacer's bucket of the path carrying data is full again, or `None` if it is now
	#[cfg(test)]
	pub(crate) fn pacing_release(&mut self, now: Instant) -> Option<Instant> {
		// The pacer caps what it waits for at its bucket, so asking for the most it could send
		// waits for a full one
		self.paths[self.core.data_path].data.congestion.pace(now, u64::MAX)
	}

	/// The number of bytes of packets containing retransmittable frames that have not been
	/// acknowledged or declared lost, on the path carrying data
	#[cfg(test)]
	pub(crate) fn bytes_in_flight(&self) -> u64 {
		self.paths[self.core.data_path].data.in_flight.bytes
	}

	/// Forget the newest packet sent in path 0's Data space, as making room for an ACK-only packet
	/// does.
	#[cfg(test)]
	pub(crate) fn forget_newest_sent_packet(&mut self) {
		let path = &mut self.paths[PathId::ZERO];
		let sent = &mut path.spaces[SpaceId::Data].sent_packets;
		let packet = sent.remove(sent.last().expect("a packet sent")).unwrap();
		path.remove_in_flight(&packet);
	}

	/// What a test's observer reads to check that bytes in flight stay within the congestion
	/// window of the path carrying data
	#[cfg(test)]
	pub(crate) fn window_state(&self) -> WindowState {
		let path = &self.paths[self.core.data_path];
		WindowState {
			window: path.data.congestion.window(),
			in_flight: path.data.in_flight.bytes,
			probing: path.keep_alive_probe || path.spaces.iter().any(|space| space.loss_probes > 0),
			probes: path.stats.sent_plpmtud_probes + path.stats.sent_bandwidth_probes,
		}
	}

	/// Number of bytes worth of non-ack-only packets that may be sent on the path carrying data
	#[cfg(test)]
	pub(crate) fn congestion_window(&self) -> u64 {
		let data = &self.paths[self.core.data_path].data;
		data.congestion.window().saturating_sub(data.in_flight.bytes)
	}

	/// When the receive rate cap next grants credit
	#[cfg(test)]
	pub(crate) fn receive_rate_deadline(&self) -> Option<Instant> {
		self.core.streams.receive_rate_deadline()
	}

	/// Whether no timers but keep-alive, idle, CID rotation, key discard, stale, and silent are
	/// running
	#[cfg(test)]
	pub(crate) fn is_idle(&self) -> bool {
		if self.core.streams.receive_rate_deadline().is_some() {
			return false;
		}
		let connection = Timer::VALUES
			.iter()
			.filter(|&&t| !matches!(t, Timer::PushNewCid | Timer::KeyDiscard | Timer::Stale | Timer::Silent))
			.filter_map(|&t| Some((Some(t), self.core.timers.get(t)?)));
		let paths = self.paths.values().flat_map(|path| {
			PathTimer::VALUES
				.iter()
				.filter(|&&t| !matches!(t, PathTimer::KeepAlive | PathTimer::Idle))
				.filter_map(|&t| Some((None, path.timers.get(t)?)))
		});
		connection
			.chain(paths)
			.min_by_key(|&(_, time)| time)
			.is_none_or(|(timer, _)| timer == Some(Timer::Idle))
	}

	/// Whether explicit congestion notification is in use on outgoing packets of the path carrying
	/// data
	#[cfg(test)]
	pub(crate) fn using_ecn(&self) -> bool {
		self.paths[self.core.data_path].data.sending_ecn
	}

	/// The number of received bytes on path 0's current 4-tuple
	#[cfg(test)]
	pub(crate) fn total_recvd(&self) -> u64 {
		self.paths[PathId::ZERO].data.total_recvd
	}

	#[cfg(test)]
	pub(crate) fn active_local_cid_seq(&self) -> (u64, u64) {
		self.core.cids[PathId::ZERO].local.active_seq()
	}

	/// Instruct the peer to replace previously issued CIDs by sending a NEW_CONNECTION_ID frame
	/// with updated `retire_prior_to` field set to `v`
	#[cfg(test)]
	pub(crate) fn rotate_local_cid(&mut self, v: u64, now: Instant) {
		let n = self.core.cids[PathId::ZERO].local.assign_retire_seq(v);
		self.core
			.endpoint_events
			.push_back(EndpointEventInner::NeedIdentifiers(PathId::ZERO, now, n));
	}

	/// Check the current active remote CID sequence of path 0
	#[cfg(test)]
	pub(crate) fn active_rem_cid_seq(&self) -> u64 {
		self.core.cids[PathId::ZERO].remote().active_seq()
	}

	/// Returns the detected maximum udp payload size for path 0
	#[cfg(test)]
	pub(crate) fn path_mtu(&self) -> u16 {
		self.paths[PathId::ZERO].data.current_mtu()
	}

	/// Terminate the connection instantly, without sending a close packet
	fn kill(&mut self, reason: Error) {
		let (p, mut others) = self.paths.split(self.paths.lowest());
		self.core.kill(p, &mut others, reason);
	}

	/// Storage size required for the largest packet known to be supported by the path carrying
	/// data
	///
	/// Buffers passed to [`Connection::poll_transmit`] should be at least this large.
	pub fn current_mtu(&self) -> u16 {
		self.paths[self.core.data_path].data.current_mtu()
	}

	/// Mark `path`'s address as validated, and enqueue NEW_TOKEN frames to be sent as appropriate
	fn on_path_validated(&mut self, path: PathId) {
		let p = &mut self.paths[path];
		p.data.validated = true;
		let remote = p.data.remote;
		let ConnectionSide::Server { server_config } = &self.core.side else {
			return;
		};
		let new_tokens = &mut self.core.spaces[SpaceId::Data as usize].pending.new_tokens;
		new_tokens.clear();
		for _ in 0..server_config.validation_token.sent {
			new_tokens.push(remote);
		}
	}
}

/// The steps of one path's packets, which hold that path borrowed apart from the connection's
/// other state, so none looks it up again
impl Core {
	/// Handle an ACK, or a PATH_ACK, of `p`'s packets in `space`
	fn on_ack_received(
		&mut self,
		now: Instant,
		p: &mut Path,
		space: SpaceId,
		ack: frame::Ack,
	) -> Result<(), TransportError> {
		if ack.largest >= p.spaces[space].next_packet_number {
			return Err(TransportError::PROTOCOL_VIOLATION("unsent packet acked"));
		}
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
		// no RTT sample.
		let numbers = &mut p.spaces[space];
		let (new_largest, largest_tracked) = if numbers.largest_acked_packet.is_none_or(|pn| ack.largest > pn) {
			numbers.largest_acked_packet = Some(ack.largest);
			let info = numbers.sent_packets.get(ack.largest);
			if let Some(info) = info {
				numbers.largest_acked_packet_sent = info.time_sent;
			}
			(true, info.is_some())
		} else {
			(false, false)
		};

		if p.spurious_loss(&ack, space) {
			p.stats.spurious_congestion_events += 1;
			p.data.congestion.on_spurious_loss();
		}

		// Avoid DoS from unreasonably huge ack ranges by filtering out just the new acks.
		let mut newly_acked = ArrayRangeSet::new();
		for range in ack.iter() {
			p.packet_number_filter.check_ack(space, range.clone())?;
			for (pn, _) in p.spaces[space].sent_packets.range(range) {
				newly_acked.insert_one(pn);
			}
		}

		if newly_acked.is_empty() {
			// An ACK of only forgotten keep-alive probes still raises the largest acknowledged, which
			// can reveal a loss: when `soft` is short against the round trip, probes roll out of the
			// sent history before their ACKs return, while each new one pushes the PTO back.
			if new_largest {
				self.detect_lost_packets(now, p, space, true);
				self.set_loss_detection_timer(now, p);
			}
			return Ok(());
		}

		let mut ack_eliciting_acked = false;
		// Newly acknowledged packets sent marked on this path, which the peer's ECN counts cover
		let mut ecn_acked = 0;
		let mut acked = mem::take(&mut self.acked);
		acked.clear();
		for packet in newly_acked.elts() {
			let numbers = &mut p.spaces[space];
			let Some(info) = numbers.sent_packets.remove(packet) else {
				continue;
			};
			if let Some(largest) = info.largest_acked {
				if let State::Handshake(state) = &mut self.state {
					state.ack_heard |= space == SpaceId::Handshake;
				}
				// Assume ACKs for all packets below the largest acknowledged in `packet` have
				// been received. This can cause the peer to spuriously retransmit if some of
				// our earlier ACKs were lost, but allows for simpler state tracking. See
				// discussion at
				// https://www.rfc-editor.org/rfc/rfc9000.html#name-limiting-ranges-by-tracking
				numbers.pending_acks.subtract_below(largest);
			}
			ack_eliciting_acked |= info.ack_eliciting;
			let this_path = info.path_generation == p.data.generation();
			ecn_acked += u64::from(info.ecn && this_path);
			if info.ecn && !this_path {
				numbers.on_prior_path_acked(ack.ecn);
			}

			// Notify MTU discovery that a packet was acked, because it might be an MTU probe. One
			// the peer's previous 4-tuple sent stays that tuple's, which it may return to.
			let data = p.sent_data(info.path_generation);
			if data.mtud.on_acked(space, packet, info.size) {
				data.congestion.on_mtu_update(data.mtud.current_mtu());
			}

			// Packet numbers repeat across spaces and paths, and only 1-RTT packets carry
			// ACK_FREQUENCY. A probe may have taken the packet's retransmits, so its own frames
			// go unrecorded.
			if space == SpaceId::Data {
				self.ack_frequency.on_acked(p.id, packet);
			}

			let received = received
				.binary_search_by_key(&packet, |&(packet, _)| packet)
				.ok()
				.map(|i| Duration::from_micros(received[i].1));
			acked.extend(p.on_acked(&info, received));
			Self::on_frames_acked(&mut self.streams, &mut self.spaces[SpaceId::Data].pending, info);
		}

		if largest_tracked && ack_eliciting_acked {
			let ack_delay = if space != SpaceId::Data {
				Duration::from_micros(0)
			} else {
				cmp::min(
					self.ack_frequency.peer_max_ack_delay,
					Duration::from_micros(ack.delay_micros(self.peer_params.ack_delay_exponent.0)),
				)
			};
			let rtt = now.saturating_duration_since(p.spaces[space].largest_acked_packet_sent);
			p.data.rtt.update(ack_delay, rtt);
			if p.data.first_packet_after_rtt_sample.is_none() {
				p.data.first_packet_after_rtt_sample = Some((space, p.spaces[space].next_packet_number));
			}
		}

		// Must be called before crypto/pto_count are clobbered. The losses this ACK reveals reach
		// the controller before the ACK itself, as RFC 9002's OnAckReceived orders them.
		self.detect_lost_packets(now, p, space, true);

		// After the RTT update and loss detection, as RFC 9002's OnAckReceived orders it.
		p.data.congestion.on_ack(congestion::Ack {
			now,
			packets: &acked,
			in_flight: p.data.in_flight.bytes,
			app_limited: p.app_limited,
			rtt: p.data.rtt.get(),
		});
		let (backed_off, sending_ecn) = (p.pto_count != 0, p.data.sending_ecn);
		self.acked = acked;

		if backed_off && self.peer_completed_address_validation(p) {
			p.pto_count = 0;
		}

		// Explicit congestion notification
		if sending_ecn {
			if let Some(ecn) = ack.ecn {
				// We only examine ECN counters from ACKs that we are certain we received in transmit
				// order, allowing us to compute an increase in ECN counts to compare against the number
				// of newly acked packets that remains well-defined in the presence of arbitrary packet
				// reordering.
				if new_largest {
					Self::process_ecn(now, p, space, ecn_acked, ecn);
				}
			} else if ecn_acked > 0 {
				// A marked packet acknowledged without counts means the marks went unseen
				// (RFC 9000 §13.4.2.1).
				debug!("ECN not acknowledged by peer");
				p.data.sending_ecn = false;
			}
		}

		self.set_loss_detection_timer(now, p);
		Ok(())
	}

	/// Process a new ECN block from an in-order ACK
	fn process_ecn(now: Instant, p: &mut Path, space: SpaceId, newly_acked: u64, ecn: frame::EcnCounts) {
		match p.spaces[space].detect_ecn(newly_acked, ecn) {
			Err(e) => {
				debug!("halting ECN due to verification failure: {}", e);
				p.data.sending_ecn = false;
				// Wipe out the existing value because it might be garbage and could interfere with
				// future attempts to use ECN on new paths.
				p.spaces[space].ecn_feedback = frame::EcnCounts::ZERO;
			}
			Ok(false) => {}
			// The marks may be the earlier 4-tuple's, whose controller this one's never answers for
			Ok(true) if ecn.ce <= p.spaces[space].ecn_prior_ce => debug!("CE marks may belong to an earlier path"),
			// While the path validates, its controller hears no congestion signal, as it hears no
			// ACK (see `on_packet_acked`): BBR3 would leave Startup with no bandwidth sample and
			// pace at zero.
			Ok(true) if p.data.challenge.is_some() => {}
			Ok(true) => {
				p.stats.congestion_events += 1;
				p.data.congestion.on_ce(congestion::Ce {
					now,
					sent: p.spaces[space].largest_acked_packet_sent,
				});
			}
		}
	}

	/// Update the streams for the frames of `info`, which the peer acknowledged
	fn on_frames_acked(streams: &mut StreamsState, pending: &mut Retransmits, info: SentPacket) {
		if let Some(retransmits) = info.retransmits.get() {
			for &(id, reliable_size) in retransmits.reset_stream.iter() {
				streams.reset_acked(id, reliable_size);
			}
		}

		for frame in info.stream_frames {
			let id = frame.id;
			// A reset held for a peer without RESET_STREAM_AT goes out once it holds the data
			if let Some(reliable_size) = streams.received_ack_of(frame) {
				pending.reset_stream.push((id, reliable_size));
			}
		}
	}

	fn detect_lost_packets(&mut self, now: Instant, p: &mut Path, pn_space: SpaceId, due_to_ack: bool) {
		let mut lost_packets = Vec::<u64>::new();
		let mut lost_mtu_probes = [None; 2];
		// InPersistentCongestion: Determine if all packets in the time period before the newest
		// lost packet, including the edges, are marked lost. PTO computation must always
		// include max ACK delay, i.e. operate as if in Data space (see RFC9001 §7.6.1).
		let pto_ack_delay = self.pto_ack_delay(SpaceId::Data);
		// The previous 4-tuple's probe too, which stays that tuple's
		let in_flight_mtu_probes = [
			p.data.mtud.in_flight_mtu_probe(pn_space),
			p.prev
				.as_deref()
				.and_then(|(_, prev)| prev.mtud.in_flight_mtu_probe(pn_space)),
		];
		let rtt = p.data.rtt.conservative();
		let loss_delay = cmp::max(rtt.mul_f32(self.config.time_threshold), TIMER_GRANULARITY);

		let largest_acked_packet = p.spaces[pn_space].largest_acked_packet.unwrap();
		let packet_threshold = self.config.packet_threshold as u64;
		let mut size_of_lost_packets = 0u64;

		let congestion_period =
			(p.data.rtt.pto_base() + pto_ack_delay).saturating_mul(self.config.persistent_congestion_threshold);
		let mut persistent_congestion_start: Option<Instant> = None;
		let mut prev_packet = None;
		let mut in_persistent_congestion = false;

		let first_packet_after_rtt_sample = p.data.first_packet_after_rtt_sample;
		let space = &mut p.spaces[pn_space];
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
					if info.ack_eliciting && due_to_ack {
						match persistent_congestion_start {
							// Two ACK-eliciting packets lost more than congestion_period apart, with no
							// ACKed packets in between
							Some(start) if info.time_sent.saturating_duration_since(start) > congestion_period => {
								in_persistent_congestion = true;
							}
							// Persistent congestion must start after the first RTT sample
							None if first_packet_after_rtt_sample.is_some_and(|x| x < (pn_space, packet)) => {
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

		p.drain_lost(now, pn_space);

		// OnPacketsLost
		if !lost_packets.is_empty() {
			let mut lost = Vec::new();
			p.stats.lost_packets += lost_packets.len() as u64;
			p.stats.lost_bytes += size_of_lost_packets;
			trace!(path = %p.id, "packets lost: {:?}, bytes lost: {}", lost_packets, size_of_lost_packets);

			for &packet in &lost_packets {
				let info = p.spaces[pn_space].sent_packets.remove(packet).unwrap(); // safe: lost_packets is populated just above
				// A packet from another 4-tuple carries another controller's state. While the path
				// validates, its controller hears no loss, as it hears no ACK (see
				// `on_packet_acked`): losses alone read as a path that delivers nothing.
				let generation = p.data.generation();
				let state = info
					.congestion
					.filter(|_| p.data.challenge.is_none() && info.path_generation == generation);
				if let Some(state) = state {
					lost.push(congestion::Lost {
						sent: info.time_sent,
						bytes: info.size,
						packet: state,
					});
				}
				self.qlog
					.emit_packet_lost(packet, &info, loss_delay, pn_space, now, self.orig_rem_cid);

				p.remove_in_flight(&info);
				// Judged against the ACKs of the 4-tuple that sent it, which `on_ack` feeds the same
				// way
				p.sent_data(info.path_generation)
					.mtud
					.on_non_probe_lost(pn_space, packet, info.size);
				// A probe's duplicates leave the loss of their data to the originals
				if !info.bandwidth_probe {
					for frame in info.stream_frames {
						self.streams.retransmit(frame);
					}
				}
				if pn_space == SpaceId::Data {
					self.ack_frequency.on_lost(p.id, packet);
				}
				self.spaces[pn_space].pending |= info.retransmits;

				p.spaces[pn_space].lost_packets.insert(
					packet,
					LostPacket {
						time_sent: info.time_sent,
						ecn_path: info.ecn.then_some(info.path_generation),
						congestion_path: state.is_some().then_some(generation),
					},
				);
			}

			if p.data.mtud.black_hole_detected(now) {
				p.stats.black_holes_detected += 1;
				p.data.congestion.on_mtu_update(p.data.mtud.current_mtu());
				self.drop_oversized_datagrams(p);
			}
			// The previous 4-tuple's losses close their burst there, and judge only its own MTU
			if let Some((_, prev)) = p.prev.as_deref_mut()
				&& prev.mtud.black_hole_detected(now)
			{
				p.stats.black_holes_detected += 1;
				prev.congestion.on_mtu_update(prev.mtud.current_mtu());
			}

			// Don't apply congestion penalty for lost ack-only packets
			if !lost.is_empty() {
				p.stats.congestion_events += 1;
				p.data.congestion.on_loss(congestion::Loss {
					now,
					packets: &lost,
					in_flight: p.data.in_flight.bytes,
					persistent: in_persistent_congestion,
				});
			}
		}

		// Handle a lost MTU probe
		for packet in lost_mtu_probes.into_iter().flatten() {
			let info = p.spaces[SpaceId::Data].sent_packets.remove(packet).unwrap(); // safe: lost_mtu_probes is omitted from lost_packets, and therefore must not have been removed yet
			p.remove_in_flight(&info);
			p.sent_data(info.path_generation).mtud.on_probe_lost();
			p.stats.lost_plpmtud_probes += 1;
		}
	}

	fn loss_time_and_space(p: &Path) -> Option<(Instant, SpaceId)> {
		SpaceId::iter()
			.filter_map(|id| Some((p.spaces.get(id)?.loss_time?, id)))
			.min_by_key(|&(time, _)| time)
	}

	fn pto_time_and_space(&self, now: Instant, p: &Path) -> Option<(Instant, SpaceId)> {
		let backoff = 2u32.pow(p.pto_count.min(MAX_BACKOFF_EXPONENT));
		let mut duration = p.data.rtt.pto_base() * backoff;

		if p.data.in_flight.ack_eliciting == 0 {
			debug_assert!(!self.peer_completed_address_validation(p));
			let space = match self.highest_space {
				SpaceId::Handshake => SpaceId::Handshake,
				_ => SpaceId::Initial,
			};
			return Some((now.saturating_add(duration), space));
		}

		let mut result = None;
		for space in SpaceId::iter() {
			let Some(numbers) = p.spaces.get(space).filter(|numbers| numbers.has_in_flight()) else {
				continue;
			};
			if space == SpaceId::Data {
				// Skip ApplicationData until the handshake is confirmed (RFC 9002 §6.2.1), which
				// discards the Handshake keys: a client's 1-RTT probe before then would back off
				// the PTO that re-sends its Finished.
				if self.state.is_handshake() || self.spaces[SpaceId::Handshake].crypto.is_some() {
					return result;
				}
				// Include max_ack_delay and backoff for ApplicationData.
				duration += self.ack_frequency.max_ack_delay_for_pto() * backoff;
			}
			let Some(last_ack_eliciting) = numbers.time_of_last_ack_eliciting_packet else {
				continue;
			};
			let pto = last_ack_eliciting.saturating_add(duration);
			if result.is_none_or(|(earliest_pto, _)| pto < earliest_pto) {
				result = Some((pto, space));
			}
		}
		result
	}

	/// Whether the peer validated our address, as `p`'s packets would tell
	fn peer_completed_address_validation(&self, p: &Path) -> bool {
		if self.side.is_server() || self.state.is_closed() {
			return true;
		}
		// The server is guaranteed to have validated our address if any of our handshake or 1-RTT
		// packets are acknowledged or we've seen HANDSHAKE_DONE and discarded handshake keys.
		// No path but 0 opens before the handshake is confirmed, so until then `p` is path 0.
		let confirmed = self.spaces[SpaceId::Data].crypto.is_some() && self.spaces[SpaceId::Handshake].crypto.is_none();
		confirmed || {
			debug_assert_eq!(p.id, PathId::ZERO);
			p.spaces
				.get(SpaceId::Handshake)
				.is_some_and(|space| space.largest_acked_packet.is_some())
				|| p.spaces[SpaceId::Data].largest_acked_packet.is_some()
		}
	}

	fn set_loss_detection_timer(&self, now: Instant, p: &mut Path) {
		if self.state.is_closed() {
			// No loss detection takes place on closed connections, and `close_common` already
			// stopped time timer. Ensure we don't restart it inadvertently, e.g. in response to a
			// reordered packet being handled by state-insensitive code.
			return;
		}

		let deadline = if !p.is_open() {
			// An abandoned path recovers nothing more: what it had in flight went to the others
			None
		} else if let Some((loss_time, _)) = Self::loss_time_and_space(p) {
			// Time threshold loss detection.
			Some(loss_time)
		} else if p.data.anti_amplification_blocked(1) {
			// We wouldn't be able to send anything, so don't bother.
			None
		} else if p.data.in_flight.ack_eliciting == 0 && self.peer_completed_address_validation(p) {
			// There is nothing to detect lost, so no timer is set. However, the client needs to arm
			// the timer if the server might be blocked by the anti-amplification limit.
			None
		} else {
			// Determine which PN space to arm PTO for.
			self.pto_time_and_space(now, p).map(|(timeout, _)| timeout)
		};
		match deadline {
			Some(at) => p.timers.set(PathTimer::LossDetection, at),
			None => p.timers.stop(PathTimer::LossDetection),
		}
	}

	/// Probe Timeout of `p`
	fn pto(&self, p: &Path, space: SpaceId) -> Duration {
		p.data.rtt.pto_base() + self.pto_ack_delay(space)
	}

	/// The longest probe timeout of `p` and the `others`, which the waits for late packets of
	/// every path take (RFC 10069 sections 2.5 and 2.6)
	#[inline]
	fn max_pto(&self, p: &Path, others: &Others<'_, Path>, space: SpaceId) -> Duration {
		let base = others.fold(p.data.rtt.pto_base(), |max, p| max.max(p.data.rtt.pto_base()));
		base + self.pto_ack_delay(space)
	}

	/// [`Self::max_pto`] of every path in `paths`
	fn max_pto_of(&self, paths: &PathMap<Path>, space: SpaceId) -> Duration {
		let base = paths.fold(Duration::ZERO, |max, p| max.max(p.data.rtt.pto_base()));
		base + self.pto_ack_delay(space)
	}

	/// The peer's ACK delay a probe timeout in `space` allows for
	#[inline]
	fn pto_ack_delay(&self, space: SpaceId) -> Duration {
		match space {
			SpaceId::Initial | SpaceId::Handshake => Duration::ZERO,
			SpaceId::Data => self.ack_frequency.max_ack_delay_for_pto(),
		}
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "private plumbing; a single-use argument struct would only rename the parameters"
	)]
	fn on_packet_authenticated(
		&mut self,
		now: Instant,
		p: &mut Path,
		others: &Others<'_, Path>,
		space_id: SpaceId,
		ecn: Option<EcnCodepoint>,
		packet: Option<u64>,
		spin: bool,
	) {
		let keep_alive = self.keep_alive_at(now);
		// Update outgoing spin bit, inverting iff we're the client
		let spin = self.side.is_client() ^ spin;
		// Only a protected packet is the peer's word: anyone on the path can send a Retry or a
		// Version Negotiation packet.
		if packet.is_some() {
			p.heard = p.heard.max(now);
		}
		if let Some(at) = keep_alive {
			p.reset_keep_alive(at);
		}
		p.receiving_ecn |= ecn.is_some();
		// An unprotected packet, such as a late Version Negotiation, may name a handshake space
		// already discarded
		if let Some(space) = p.spaces.get_mut(space_id) {
			if let Some(x) = ecn {
				space.ecn_counters += x;
				if x.is_ce() {
					space.pending_acks.set_immediate_ack_required();
				}
			}
			if let Some(packet) = packet {
				space.pending_acks.insert_one(packet, now);
				if packet >= space.rx_packet {
					space.rx_packet = packet;
					p.spin = spin;
				}
				// Only path 0's ACK frames carry receive timestamps
				if space_id == SpaceId::Data
					&& p.id == PathId::ZERO
					&& let (Some(log), Some(arrival)) = (&mut self.receive_timestamps, self.arrival)
				{
					log.received(packet, arrival, usize::from(p.data.current_mtu()));
				}
			}
		}

		self.reset_idle_timeout(now, |core| core.max_pto(p, others, space_id));
		self.permit_idle_reset = true;
		let Some(packet) = packet else {
			return;
		};
		self.heard = self.heard.max(now);
		if let Some(liveness) = &mut self.liveness {
			if liveness.heard(now) {
				debug!("peer is live again");
				self.streams.waits.wake_stale();
			}
			self.arm_liveness_on(p);
		}
		// Without multipath, the connection's idle timer covers its one path
		if self.multipath.is_some() {
			self.reset_path_idle(now, p);
		}
		if self.side.is_server() && self.spaces[SpaceId::Initial].crypto.is_some() && space_id == SpaceId::Handshake {
			// A server stops sending and processing Initial packets when it receives its first Handshake packet.
			self.discard_space(now, p, SpaceId::Initial);
		}

		self.qlog.emit_packet_received(packet, space_id, now, self.orig_rem_cid);
	}

	/// Restart the idle timer, which lasts at least three of the longest probe timeout of the
	/// connection's paths, `max_pto`, worked out only when there is an idle timeout
	fn reset_idle_timeout(&mut self, now: Instant, max_pto: impl FnOnce(&Self) -> Duration) {
		let timeout = match &self.state {
			state if state.is_closed() => None,
			State::Handshake(_) => Some(self.config.handshake_timeout),
			_ => self.idle_timeout,
		};
		// A deadline too far out to represent never fires.
		let deadline = timeout.and_then(|timeout| now.checked_add(cmp::max(timeout, 3 * max_pto(self))));
		match deadline {
			Some(deadline) => self.timers.set(Timer::Idle, deadline),
			None => self.timers.stop(Timer::Idle),
		}
	}

	/// Restart `p`'s own idle timer, after which a multipath connection abandons it
	fn reset_path_idle(&self, now: Instant, p: &mut Path) {
		let Some(timeout) = self.idle_timeout else {
			return;
		};
		let pto = self.pto(p, SpaceId::Data);
		if !p.is_open() {
			return;
		}
		match now.checked_add(cmp::max(timeout, 3 * pto)) {
			Some(deadline) => p.timers.set(PathTimer::Idle, deadline),
			None => p.timers.stop(PathTimer::Idle),
		}
	}

	/// The keep-alive deadline something sent or heard at `now` sets, if keep-alive PINGs are on
	///
	/// A [`KeepAlive`] counts only what the peer sends; see [`Self::arm_liveness`]. A peer may
	/// advertise an idle timeout whose derived interval is too far out to represent: that
	/// keep-alive never fires, so its deadline is `Some(None)`.
	fn keep_alive_at(&self, now: Instant) -> Option<Option<Instant>> {
		if self.liveness.is_some() {
			return None;
		}
		match self.ping_interval {
			Some(interval) if self.state.is_established() => Some(now.checked_add(interval)),
			_ => None,
		}
	}

	/// [`Connection::arm_liveness`] on `p` alone, which a packet heard on it restarts
	fn arm_liveness_on(&mut self, p: &mut Path) {
		let Some(liveness) = &self.liveness else {
			return;
		};
		if self.state.is_closed() {
			return;
		}
		if p.is_open() {
			p.timers
				.set(PathTimer::KeepAlive, p.heard.saturating_add(liveness.probe_after()));
		}
		match liveness.stale_at() {
			Some(at) => self.timers.set(Timer::Stale, at),
			None => self.timers.stop(Timer::Stale),
		}
		self.timers.set(Timer::Silent, liveness.silent_at());
	}

	/// Discard `space_id`'s keys, and what path 0, `p`, sent with them
	fn discard_space(&mut self, now: Instant, p: &mut Path, space_id: SpaceId) {
		debug_assert!(space_id != SpaceId::Data);
		// Only path 0 ran the handshake, and the handshake is discarded before path 0 can be freed
		debug_assert_eq!(p.id, PathId::ZERO);
		trace!("discarding {:?} keys", space_id);
		if space_id == SpaceId::Initial {
			// No longer needed
			if let ConnectionSide::Client { token, .. } = &mut self.side {
				*token = Bytes::new();
			}
		}
		self.spaces[space_id].discard();
		let sent_packets = p.spaces[space_id].discard();
		for packet in sent_packets.into_values() {
			p.remove_in_flight(&packet);
		}
		// Once the handshake is confirmed, which discards its keys after the Initial ones, the path
		// keeps only its 1-RTT space. A Retry discards the Initial keys alone, and starts again.
		if space_id == SpaceId::Handshake && self.spaces[SpaceId::Initial].crypto.is_none() {
			p.spaces.end_handshake();
		}
		// Discarding keys is progress, so the backoff from probing the old space
		// must not delay the next one (RFC 9002 A.11). A client never resets it on
		// an Initial ACK, so this is where its handshake backoff ends.
		p.pto_count = 0;
		self.set_loss_detection_timer(now, p)
	}

	/// Discard queued datagrams that no longer fit `p`, if it carries the data
	fn drop_oversized_datagrams(&mut self, p: &Path) {
		if p.id != self.data_path {
			return;
		}
		if let Some(max_datagram_size) = self.max_datagram_size(p) {
			self.streams.drop_oversized_datagrams(max_datagram_size);
		}
	}

	/// The largest datagram the application may send on `p`, the data path; see
	/// [`Datagrams::max_size`]
	fn max_datagram_size(&self, p: &Path) -> Option<usize> {
		// Disabling datagrams locally disables both directions.
		self.config.datagram.receive_buffer?;
		// We use the conservative overhead bound for any packet number, reducing the budget by at
		// most 3 bytes, so that PN size fluctuations don't cause users sending maximum-size
		// datagrams to suffer avoidable packet loss.
		let max_size = frame::Datagram::max_payload(
			(usize::from(p.data.current_mtu()) - self.predict_1rtt_overhead(p, None)) as u64,
		)?;
		let limit = frame::Datagram::max_payload(self.peer_params.max_datagram_frame_size?.into_inner())?;
		Some(limit.min(max_size) as usize)
	}

	/// Size of non-frame data for a 1-RTT packet on `p`
	///
	/// Quantifies space consumed by the QUIC header and AEAD tag. All other bytes in a packet are
	/// frames. Changes if the length of the remote connection ID changes, which is expected to be
	/// rare. If `pn` is specified, may additionally change unpredictably due to variations in
	/// latency and packet loss.
	fn predict_1rtt_overhead(&self, p: &Path, pn: Option<u64>) -> usize {
		let cid_len = self
			.cids
			.get(p.id)
			.and_then(|cids| cids.remote.as_ref())
			.map_or(MAX_CID_SIZE, |cids| cids.active().len());
		self.overhead_1rtt(p, cid_len, pn)
	}

	/// [`Self::predict_1rtt_overhead`] on a path whose packets name a `cid_len`-byte connection ID
	fn overhead_1rtt(&self, p: &Path, cid_len: usize, pn: Option<u64>) -> usize {
		let pn_len = match pn {
			Some(pn) => PacketNumber::new(pn, p.spaces[SpaceId::Data].largest_acked_packet.unwrap_or(0)).len(),
			// Upper bound
			None => 4,
		};
		// 1 byte for flags
		1 + cid_len + pn_len + self.tag_len_1rtt()
	}

	fn tag_len_1rtt(&self) -> usize {
		// All supported cipher suites use 16-byte tags before negotiation chooses one.
		self.spaces[SpaceId::Data]
			.crypto
			.as_ref()
			.map_or(16, |keys| keys.packet.local.tag_len())
	}

	/// The packets to transmit now on `p`, which carries the connection's data, retransmissions,
	/// and closes only when `data` is set: otherwise just its own acknowledgements, probes,
	/// challenges, and responses
	fn transmit_on(
		&mut self,
		now: Instant,
		p: &mut Path,
		others: &mut Others<'_, Path>,
		data: bool,
		max_datagrams: usize,
		buf: &mut Vec<u8>,
	) -> Option<Transmit> {
		// An abandoned path sends nothing more (RFC 10069 section 3.4); its acknowledgements ride
		// the data path
		if !p.is_open() {
			return None;
		}
		// Neither can a path without a connection ID of the peer's to send to yet
		let dst_cid = self.cids.get(p.id)?.remote.as_ref()?.active();
		let mtu = p.data.current_mtu();
		let max_datagrams = match self.config.segmentation_offload {
			false => 1,
			true => max_datagrams,
		};
		// `C.send_quantum` bounds one aggregate scheduled and transmitted together as a unit,
		// which for a GSO batch is its datagram count. Controllers that don't compute one leave
		// the batch bounded only by what the caller offered.
		// <https://www.ietf.org/archive/id/draft-ietf-ccwg-bbr-06.html#section-5.6.3>
		let max_datagrams = match p.data.congestion.burst() {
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
		if let Some(budget) = p.data.anti_amplification_budget() {
			segment_size = segment_size.min(usize::try_from(budget).unwrap_or(usize::MAX));
		}
		// The peer's maximum UDP payload size can reduce the path MTU below our configured minimum.
		let min_mtu = Ord::min(self.config.min_mtu, mtu);
		// What this path owes besides the connection's frames, read while it is at hand
		let challenge_due = p
			.prev
			.as_deref()
			.is_some_and(|(_, prev)| prev.challenge.is_some_and(|challenge| challenge.pending));
		let keep_alive_probe_due = p.keep_alive_probe;
		let loss_probes_due = p.spaces.iter().any(|space| space.loss_probes > 0);

		// A closing endpoint sends only CONNECTION_CLOSE (RFC 9000 §10.2.1), so a challenge the
		// previous path still owes stays unsent.
		if challenge_due
			&& !self.state.is_closed()
			&& let Some(challenge) = self.send_path_challenge(now, p, others, buf)
		{
			return Some(challenge);
		}
		if keep_alive_probe_due
			&& !self.state.is_closed()
			&& let Some(probe) = self.send_keep_alive_probe(now, p, others, buf)
		{
			return Some(probe);
		}

		// If we need to send a probe, make sure we have something to send.
		let has_handshake = p.spaces.has(SpaceId::Initial);
		for space in SpaceId::iter().filter(|&space| loss_probes_due && (has_handshake || space == SpaceId::Data)) {
			if p.spaces[space].loss_probes == 0 {
				continue;
			}
			if space != SpaceId::Data {
				let pending = &mut self.spaces[space].pending;
				p.spaces[space].maybe_queue_probe(pending, false, false, data, &mut self.streams);
				continue;
			}

			let pn = p.packet_number_filter.peek(&p.spaces[SpaceId::Data]);
			let overhead = self.overhead_1rtt(p, dst_cid.len(), Some(pn));
			let has_ack_eliciting_data = self.can_send_1rtt(
				p,
				data,
				Ord::min(segment_size, usize::from(min_mtu)).saturating_sub(overhead),
			);
			let request_immediate_ack = self.peer_supports_ack_frequency();

			let pending = &mut self.spaces[space].pending;
			p.spaces[space].maybe_queue_probe(
				pending,
				request_immediate_ack,
				has_ack_eliciting_data,
				data,
				&mut self.streams,
			);
		}

		// Check whether we need to send a close message
		let close = match self.state {
			State::Drained => {
				p.app_limited = true;
				return None;
			}
			State::Draining { send_close } | State::Closed(state::Closed { send_close, .. }) => {
				// `send_close` is only reset once the associated packet had been
				// encoded successfully. The close goes on the data path alone.
				if !send_close || !data {
					p.app_limited = true;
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
		let finish_first = close
			&& self.side.is_client()
			&& self.highest_space == SpaceId::Data
			&& self.spaces[SpaceId::Handshake].crypto.is_some()
			&& self.spaces[SpaceId::Handshake]
				.unacked_crypto(&p.spaces[SpaceId::Handshake])
				.next()
				.is_some();

		// Check whether we need to send an ACK_FREQUENCY frame
		// A lost frame already queued its retransmission, which this must not clear
		if data && let Some(config) = &self.config.ack_frequency {
			self.spaces[SpaceId::Data].pending.ack_frequency |=
				self.ack_frequency
					.should_send_ack_frequency(p.data.rtt.get(), config, &self.peer_params)
					&& self.highest_space == SpaceId::Data
					&& self.peer_supports_ack_frequency();
		}

		// Reserving capacity can provide more capacity than we asked for. However, we are not
		// allowed to write more than `segment_size`. Therefore the maximum capacity is tracked
		// separately.
		let mut buf_capacity = 0;

		let mut coalesce = true;
		let mut builder_storage: Option<PacketBuilder> = None;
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
		// cleared, as when the data it held was reset, wakes nobody. `transmit` keeps the earliest
		// of the paths'.
		self.timers.stop(Timer::Pacing);

		// Iterate over all spaces and find data to send
		let mut space_idx = 0;
		let spaces = [SpaceId::Initial, SpaceId::Handshake, SpaceId::Data];
		// This loop will potentially spend multiple iterations in the same `SpaceId`,
		// so we cannot trivially rewrite it to take advantage of `SpaceId::iter()`.
		while space_idx < spaces.len() {
			let space_id = spaces[space_idx];
			// Only path 0 ever ran the handshake
			if space_id != SpaceId::Data && p.id != PathId::ZERO {
				space_idx += 1;
				continue;
			}
			// Number of bytes available for frames if this is a 1-RTT packet. We're guaranteed to
			// be able to send an individual frame at least this large in the next 1-RTT
			// packet. This could be generalized to support every space, but it's only needed to
			// handle large fixed-size frames, which only exist in 1-RTT (application datagrams). We
			// don't account for coalesced packets potentially occupying space because frames can
			// always spill into the next datagram.
			let (pn, frame_space_1rtt) = match space_id {
				SpaceId::Data => {
					let pn = p.packet_number_filter.peek(&p.spaces[SpaceId::Data]);
					let overhead = self.overhead_1rtt(p, dst_cid.len(), Some(pn));
					(Some(pn), segment_size.saturating_sub(overhead))
				}
				_ => (None, 0),
			};

			// Is there data or a close message to send in this space?
			let can_send = self.space_can_send(p, others, data, space_id, frame_space_1rtt);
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
					&& data && can_send.is_empty()
					&& !close && match self.bandwidth_probe_ready(now, p, untracked_bytes, segment_size as u64) {
					bandwidth_probe::Ready::Idle => false,
					bandwidth_probe::Ready::Blocked(until) => {
						if let Some(until) = until {
							self.timers.set(Timer::Pacing, until);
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

			let numbers = &p.spaces[space_id];
			let mut ack_eliciting = (data && !self.spaces[space_id].pending.is_empty(&self.streams))
				|| numbers.ping_pending
				|| numbers.immediate_ack_pending;
			if space_id == SpaceId::Data {
				ack_eliciting |= self.can_send_1rtt(p, data, frame_space_1rtt) || bandwidth_probe;
			}
			// ACKs due now go out alone when a limit holds back the data they would ride with:
			// an ACK-only packet is not congestion controlled (RFC 9002 §7), and holding it stalls
			// the peer's own sending.
			let acks_alone = space_id == SpaceId::Data && can_send.acks;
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
				let datagram = segment_size.max(min_packet_space(space_id) + tag_len);
				let built = (segment_size * num_datagrams) as u64;
				if p.data.anti_amplification_blocked(built + datagram as u64) {
					trace!("blocked by anti-amplification");
					break;
				}
				if padded
					&& p.data
						.anti_amplification_blocked(built + datagram.max(usize::from(min_mtu)) as u64)
				{
					trace!("Initial blocked by anti-amplification");
					space_idx += 1;
					continue;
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
				if (ack_eliciting || padded) && p.spaces[space_id].loss_probes == 0 && !close {
					debug_assert!(untracked_bytes <= segment_size as u64);

					// A bandwidth probe held back leaves the sender limited by the probe, as
					// `Ready::Blocked` does, not by the window or the pacer: only data it has to
					// send counts for those.
					let bytes_to_send = segment_size as u64 + untracked_bytes;
					if p.data.in_flight.bytes + bytes_to_send > p.data.congestion.window() {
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
					else if ack_eliciting && let Some(delay) = p.data.congestion.pace(now, bytes_to_send) {
						self.timers.set(Timer::Pacing, delay);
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
					self.timers.set(Timer::Pacing, delay);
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

				// Finish current packet
				if let Some(mut builder) = builder_storage.take() {
					if pad_datagram {
						Self::pad_datagram(
							p,
							&mut builder,
							min_mtu,
							buf_capacity - datagram_start,
							challenge_datagram,
						);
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

					builder.finish_and_track(now, self, p, others, sent_frames.take(), buf);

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
							let overhead = self.overhead_1rtt(p, dst_cid.len(), pn);
							let frame_space_1rtt = segment_size.saturating_sub(overhead);
							if self
								.space_can_send(p, others, data, space_id, frame_space_1rtt)
								.is_empty()
							{
								break;
							}
						}
					}
				}

				// ACKs going alone are no probe, so they leave the probe to a later datagram
				let probe = !held && p.spaces[space_id].loss_probes > 0;
				datagram_cleared = ack_eliciting || padded || close || probe;

				// Allocate space for another datagram
				let next_datagram_size_limit = match probe {
					false => segment_size,
					true => {
						p.spaces[space_id].loss_probes -= 1;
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
					&& p.spaces[space_id].loss_probes == 0
					&& p.data.in_flight.bytes + untracked_bytes > p.data.congestion.window()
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
				// Finish current packet without adding extra padding
				if let Some(builder) = builder_storage.take() {
					builder.finish_and_track(now, self, p, others, sent_frames.take(), buf);
				}
			}

			debug_assert!(buf_capacity - buf.len() >= min_packet_space(space_id));

			//
			// From here on, we've determined that a packet will definitely be sent.
			//

			if self.spaces[SpaceId::Initial].crypto.is_some() && space_id == SpaceId::Handshake && self.side.is_client()
			{
				// A client stops both sending and processing Initial packets when it
				// sends its first Handshake packet.
				self.discard_space(now, p, SpaceId::Initial);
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
				space_id,
				dst_cid,
				buf,
				buf_capacity,
				datagram_start,
				ack_eliciting,
				self,
				p,
				others,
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
				if !p.spaces[space_id].pending_acks.ranges().is_empty() {
					// Reserve room for CONNECTION_CLOSE even when an Initial token leaves
					// little space after the header.
					Self::try_populate_acks(
						now,
						// Path 0 acknowledges with ACK, as `populate_packet` does
						(space_id == SpaceId::Data && p.id != PathId::ZERO).then_some(p.id),
						p.receiving_ecn,
						None,
						&mut SentFrames::default(),
						&mut p.spaces[space_id],
						buf,
						&mut self.stats,
						builder.max_size - frame::ConnectionClose::SIZE_BOUND,
						0,
					);
				}

				// All or nothing: part of the flight would not complete the handshake. A flight
				// too big for one packet (a large client certificate chain) keeps the plain close.
				// It must also leave room to coalesce the 1-RTT close, or a one-datagram budget
				// resends this packet on every poll and never reaches the close. Both spaces share
				// the negotiated suite, so the 1-RTT tag is as long as this one.
				// Nothing is dequeued, so a close resent for a lost flight carries it again.
				let finished = &self.spaces[space_id];
				let finished_numbers = &p.spaces[space_id];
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
					match &self.state {
						State::Closed(state::Closed { reason, .. }) => {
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
						State::Draining { .. } => frame::ConnectionClose {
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
				&& let current = p.data.remote
				&& let Some((token, remote)) = p.responses.pop_off_path(current)
			{
				// `unwrap` guaranteed to succeed because `builder_storage` was populated just
				// above.
				let mut builder = builder_storage.take().unwrap();
				trace!("PATH_RESPONSE {:08x} (off-path)", token);
				buf.write(frame::FrameType::PATH_RESPONSE);
				buf.write(token);
				self.stats.frame_tx.path_response += 1;
				builder.pad_to(MIN_INITIAL_SIZE);
				builder.finish_and_track(
					now,
					self,
					p,
					others,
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
					local_ip: p.local_ip,
					local: p.local,
				});
			}

			let sent = self.populate_packet(now, p, others, data, space_id, buf, builder, bandwidth_probe);
			debug_assert!(buf.len() <= builder.max_size, "frames overflowed the packet");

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
					&& (buf_capacity - builder.datagram_start) == p.data.current_mtu() as usize
					&& self.streams.datagram_bytes() == 0),
				"SendableFrames was {can_send:?}, but only ACKs have been written"
			);
			pad_datagram |= sent.requires_padding;
			challenge_datagram |= sent.path_challenge;

			if sent.largest_acked.is_some() {
				p.spaces[space_id].pending_acks.acks_sent();
				// The timer and the bundling delay belong to 1-RTT ACKs alone
				if space_id == SpaceId::Data {
					let delay = self.next_bundled_ack_delay(p);
					p.timers.stop(PathTimer::MaxAckDelay);
					p.next_bundled_ack_time = Some(now.saturating_add(delay));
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
				Self::pad_datagram(
					p,
					&mut builder,
					min_mtu,
					buf_capacity - datagram_start,
					challenge_datagram,
				);
			}

			// If this datagram is a loss probe and `segment_size` is larger than `min_mtu`,
			// then padding it to `segment_size` would risk failure to recover from a reduction in
			// path MTU.
			// Loss probes are the only packets for which we might grow `buf_capacity`
			// by less than `segment_size`.
			if pad_datagram_to_mtu && buf_capacity >= datagram_start + segment_size {
				builder.pad_to(segment_size as u16);
			}

			builder.finish_and_track(now, self, p, others, sent_frames, buf);

			self.qlog
				.emit_recovery_metrics(p.pto_count, &mut p.data, now, self.orig_rem_cid);
		}

		// Exhausting the packet spaces also catches a partial poll that drains the source.
		// A full local send buffer prevents writes from reaching this queue; it is a sender
		// limit, not evidence that the application has no more data.
		// A path that carries no data is never limited by anything else
		let app_limited =
			!data || rate_blocked || (space_idx == spaces.len() && !send_blocked && !self.streams.send_window_full());
		p.app_limited = app_limited;
		if app_limited {
			p.data.congestion.on_app_limited(p.data.in_flight.bytes);
		} else if probe_filled {
			p.data.congestion.on_probe_filled(p.data.in_flight.bytes);
		}

		if cwnd_blocked {
			p.data.congestion.on_cwnd_limited();
		}
		// A full window outranks the pacer: the pacer only matters once the window opens. The
		// check charged a packet still being built a whole segment, so the window is full only if
		// the finished packets left no room for another.
		let limit = match (cwnd_blocked && p.data.window_full(), pacing_until) {
			(true, _) => Some(CongestionLimit::Window),
			(false, Some(until)) => Some(CongestionLimit::Pacing { until }),
			(false, None) => None,
		};
		p.congestion_wait = limit.map(|limit| (now, limit));

		// Send MTU probe if necessary. Only probe validated paths: probes bypass the
		// anti-amplification check above, and until a migrated path is validated, its budget is
		// needed for PATH_CHALLENGE. One still challenged again after a short challenge has not
		// shown it carries `min_mtu`, let alone more. Whatever held this call's data back holds
		// the probe too.
		if buf.is_empty()
			&& self.state.is_established()
			&& p.data.validated
			&& p.data.challenge.is_none()
			&& !send_blocked
			&& !rate_blocked
			&& let Some(probe_size) = p.data.mtud.poll_transmit(now)
			&& self.mtu_probe_cleared(now, p, probe_size)
		{
			let space_id = SpaceId::Data;
			let buf_capacity = probe_size as usize;
			buf.reserve(buf_capacity);

			let mut builder = PacketBuilder::new(now, space_id, dst_cid, buf, buf_capacity, 0, true, self, p, others)?;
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
			builder.finish_and_track(now, self, p, others, Some(sent_frames), buf);
			p.data.mtud.on_probe_sent(pn, probe_size);
			p.stats.sent_plpmtud_probes += 1;
			num_datagrams = 1;

			trace!(?probe_size, "writing MTUD probe");
		}

		if buf.is_empty() {
			return None;
		}

		trace!("sending {} bytes in {} datagrams", buf.len(), num_datagrams);
		self.stats.udp_tx.on_sent(num_datagrams as u64, buf.len());

		p.data.total_sent = p.data.total_sent.saturating_add(buf.len() as u64);
		Some(Transmit {
			remote: p.data.remote,
			size: buf.len(),
			ecn: if p.data.sending_ecn {
				Some(EcnCodepoint::Ect0)
			} else {
				None
			},
			segment_size: match num_datagrams {
				1 => None,
				_ => Some(segment_size),
			},
			local_ip: p.local_ip,
			local: p.local,
		})
	}

	/// Whether an MTU probe of `size` bytes may go now: it is ack-eliciting data like any other,
	/// so the congestion window, the pacer, and the send rate cap hold it back too
	fn mtu_probe_cleared(&mut self, now: Instant, p: &mut Path, size: u16) -> bool {
		let size = u64::from(size);
		if p.data.in_flight.bytes + size > p.data.congestion.window() {
			return false;
		}
		let delay = p
			.data
			.congestion
			.pace(now, size)
			.or_else(|| self.send_rate.as_mut().and_then(|cap| cap.delay(now, size)));
		if let Some(delay) = delay {
			self.timers.set(Timer::Pacing, delay);
			return false;
		}
		true
	}

	/// Pad a datagram to `min_mtu`, or to its `room` when the anti-amplification limit shrank it
	/// below that. RFC 9000 §8.2.1 exempts such a datagram from padding, and padding past its end
	/// would run into frames written to fill it; a challenge sent in one is marked short.
	fn pad_datagram(p: &mut Path, builder: &mut PacketBuilder, min_mtu: u16, room: usize, challenge: bool) {
		let room = u16::try_from(room).unwrap_or(u16::MAX);
		if room < min_mtu
			&& challenge
			&& let Some(challenge) = &mut p.data.challenge
		{
			challenge.short = true;
		}
		builder.pad_to(min_mtu.min(room));
	}

	/// Send PATH_CHALLENGE for a previous path if necessary
	fn send_path_challenge(
		&mut self,
		now: Instant,
		p: &mut Path,
		others: &mut Others<'_, Path>,
		buf: &mut Vec<u8>,
	) -> Option<Transmit> {
		let (prev_cid, prev_path) = p.prev.as_deref_mut()?;
		let challenge = prev_path.challenge.as_mut().filter(|challenge| challenge.pending)?;
		challenge.pending = false;
		let token = challenge.token;
		let remote = prev_path.remote;
		let prev_cid = *prev_cid;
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
		let mut builder = PacketBuilder::new(
			now,
			SpaceId::Data,
			prev_cid,
			buf,
			buf_capacity,
			0,
			false,
			self,
			p,
			others,
		)?;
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
			local_ip: p.local_ip,
			local: p.local,
		})
	}

	/// Indicate what types of frames are ready to send for the given space
	///
	/// A path that carries no `data` has only its own frames to send.
	fn space_can_send(
		&mut self,
		p: &Path,
		others: &Others<'_, Path>,
		data: bool,
		space_id: SpaceId,
		frame_space_1rtt: usize,
	) -> SendableFrames {
		if self.spaces[space_id].crypto.is_none() {
			// No keys available for this space
			return SendableFrames::empty();
		}
		let numbers = &p.spaces[space_id];
		let mut can_send = match data {
			true => self.spaces[space_id].can_send(numbers, &self.streams),
			false => SendableFrames {
				acks: numbers.pending_acks.can_send(),
				other: numbers.ping_pending || numbers.immediate_ack_pending,
			},
		};
		if space_id == SpaceId::Data {
			can_send.other |= self.can_send_1rtt(p, data, frame_space_1rtt);
			// The data path acknowledges for the abandoned paths, which send nothing more
			can_send.acks |= data
				&& !others.is_empty()
				&& others
					.values()
					.any(|p| !p.is_open() && p.spaces[SpaceId::Data].pending_acks.can_send());
		}
		can_send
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
	fn next_bundled_ack_delay(&self, p: &Path) -> Duration {
		p.data.rtt.get() + self.ack_frequency.peer_max_ack_delay + TIMER_GRANULARITY
	}

	/// Send the PING-only probe [`Self::probe`] queued on `path`, ahead of anything the
	/// congestion window or pacer holds back
	///
	/// A dead path leaves the window full of packets nothing acknowledges, and the backed-off PTO
	/// can fall past `hard`, so the probe skips both, as a PTO's probe skips the window; the send
	/// rate cap, a local policy rather than the path's, still holds it. It carries
	/// only a PING, never stream data, so what it adds is a few dozen bytes per half `soft` until
	/// `hard` closes the connection. They stay tracked, so an outage's probes are declared lost
	/// with the rest and count toward persistent congestion, but only the latest
	/// [`MAX_TRACKED_PROBES`]: nothing would ever remove them from a peer that keeps talking
	/// without acknowledging. An ACK of a forgotten one still proves the peer heard.
	fn send_keep_alive_probe(
		&mut self,
		now: Instant,
		p: &mut Path,
		others: &mut Others<'_, Path>,
		buf: &mut Vec<u8>,
	) -> Option<Transmit> {
		if !p.keep_alive_probe || self.spaces[SpaceId::Data].crypto.is_none() {
			return None;
		}
		// A path not yet validated gets its probe once it can afford one.
		if p.data.anti_amplification_blocked(u64::from(self.config.min_mtu)) {
			return None;
		}
		let dst_cid = self.cids.get(p.id)?.remote.as_ref()?.active();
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
		// Another path's probe the cap held back still needs its wake
		if !others.values().any(|p| p.keep_alive_probe) {
			self.timers.stop(Timer::KeepAliveProbe);
		}
		p.keep_alive_probe = false;
		if p.keep_alive_probes_sent.len() >= MAX_TRACKED_PROBES
			&& let Some(old) = p.keep_alive_probes_sent.pop_front()
			&& let Some(packet) = p.spaces[SpaceId::Data].sent_packets.remove(old)
		{
			p.remove_in_flight(&packet);
		}

		let buf_capacity = usize::from(p.data.current_mtu());
		buf.reserve(buf_capacity);
		let builder = PacketBuilder::new(now, SpaceId::Data, dst_cid, buf, buf_capacity, 0, true, self, p, others)?;
		trace!(path = %p.id, "sending keep-alive probe");
		buf.write(frame::FrameType::PING);
		self.stats.frame_tx.ping += 1;
		p.keep_alive_probes_sent.push_back(builder.exact_number);
		builder.finish_and_track(
			now,
			self,
			p,
			others,
			Some(SentFrames {
				non_retransmits: true,
				..SentFrames::default()
			}),
			buf,
		);
		p.data.total_sent = p.data.total_sent.saturating_add(buf.len() as u64);
		self.stats.udp_tx.on_sent(1, buf.len());
		Some(Transmit {
			remote: p.data.remote,
			size: buf.len(),
			ecn: p.data.sending_ecn.then_some(EcnCodepoint::Ect0),
			segment_size: None,
			local_ip: p.local_ip,
			local: p.local,
		})
	}

	#[expect(
		clippy::too_many_arguments,
		reason = "private plumbing; a single-use argument struct would only rename the parameters"
	)]
	fn populate_packet(
		&mut self,
		now: Instant,
		p: &mut Path,
		others: &mut Others<'_, Path>,
		data: bool,
		space_id: SpaceId,
		buf: &mut Vec<u8>,
		builder: &PacketBuilder,
		bandwidth_probe: bool,
	) -> SentFrames {
		let (max_size, pn) = (builder.max_size, builder.exact_number);
		let mut sent = SentFrames::default();
		// The data path acknowledges for the abandoned paths, which send nothing more
		let abandoned_acks = data && space_id == SpaceId::Data && !others.is_empty();
		// The ACK_FREQUENCY this packet carries, which every path's controller hears once the
		// path is no longer borrowed
		let mut ack_frequency_update = None;
		let space = &mut self.spaces[space_id];
		let numbers = &mut p.spaces[space_id];
		numbers.pending_acks.maybe_ack_non_eliciting();

		let pre_payload_len = buf.len();
		// A packet planned as ACK-only skipped the limits on ack-eliciting packets, so it must
		// stay that way (RFC 9002 §7): every other frame waits for a packet the limits let through.
		let ack_eliciting = builder.ack_eliciting;

		// HANDSHAKE_DONE
		if data && ack_eliciting && mem::replace(&mut space.pending.handshake_done, false) {
			buf.write(frame::FrameType::HANDSHAKE_DONE);
			sent.retransmits.get_or_create().handshake_done = true;
			// This is just a u8 counter and the frame is typically just sent once
			self.stats.frame_tx.handshake_done = self.stats.frame_tx.handshake_done.saturating_add(1);
		}

		// PING
		if ack_eliciting && mem::replace(&mut numbers.ping_pending, false) {
			trace!("PING");
			buf.write(frame::FrameType::PING);
			sent.non_retransmits = true;
			self.stats.frame_tx.ping += 1;
		}

		// IMMEDIATE_ACK
		if ack_eliciting && mem::replace(&mut numbers.immediate_ack_pending, false) {
			trace!("IMMEDIATE_ACK");
			buf.write(frame::FrameType::IMMEDIATE_ACK);
			sent.non_retransmits = true;
			self.stats.frame_tx.immediate_ack += 1;
		}

		// ACK_FREQUENCY, ahead of the ACK, whose receive timestamps fill the space left
		if data && ack_eliciting && mem::replace(&mut space.pending.ack_frequency, false) {
			let sequence_number = self.ack_frequency.next_sequence_number();

			// Safe to unwrap because this is always provided when ACK frequency is enabled
			let config = self.config.ack_frequency.as_ref().unwrap();

			// Ensure the delay is within bounds to avoid a PROTOCOL_VIOLATION error
			let max_ack_delay = self
				.ack_frequency
				.candidate_max_ack_delay(p.data.rtt.get(), config, &self.peer_params);

			trace!(?max_ack_delay, "ACK_FREQUENCY");

			frame::AckFrequency {
				sequence: sequence_number,
				ack_eliciting_threshold: config.ack_eliciting_threshold,
				request_max_ack_delay: max_ack_delay.as_micros().try_into().unwrap_or(VarInt::MAX),
				reordering_threshold: config.reordering_threshold,
			}
			.encode(buf);

			sent.retransmits.get_or_create().ack_frequency = true;

			self.ack_frequency
				.ack_frequency_sent(p.id, pn, sequence_number, max_ack_delay);
			ack_frequency_update = Some((config.ack_eliciting_threshold.into_inner(), max_ack_delay));
			self.stats.frame_tx.ack_frequency += 1;
		}
		let numbers = &mut p.spaces[space_id];

		// Only path 0's 1-RTT ACKs carry receive timestamps, and the Data space sends no 0-RTT ACK
		let mut timestamps = self
			.receive_timestamps
			.as_mut()
			.filter(|_| space_id == SpaceId::Data && p.id == PathId::ZERO);
		// Path 0 keeps acknowledging with ACK, which RFC 10069 section 2.3 still lets it, so a
		// connection that negotiated multipath sends what it would without until it opens a path
		let ack_path = (space_id == SpaceId::Data && p.id != PathId::ZERO).then_some(p.id);

		// ACK, its receive timestamps leaving half the room to the frames that follow
		if numbers.pending_acks.can_send() {
			let reserve = if ack_eliciting { (max_size - buf.len()) / 2 } else { 0 };
			Self::try_populate_acks(
				now,
				ack_path,
				p.receiving_ecn,
				timestamps.as_deref_mut(),
				&mut sent,
				numbers,
				buf,
				&mut self.stats,
				max_size,
				reserve,
			);
		}

		// The abandoned paths send nothing more, so the data path acknowledges for them
		// (RFC 10069 section 3.4.3)
		if abandoned_acks {
			for abandoned in others.values_mut() {
				if abandoned.is_open() {
					continue;
				}
				let numbers = &mut abandoned.spaces[SpaceId::Data];
				if !numbers.pending_acks.can_send_with_other_frames() {
					continue;
				}
				let mut ack = SentFrames::default();
				Self::try_populate_acks(
					now,
					Some(abandoned.id),
					abandoned.receiving_ecn,
					None,
					&mut ack,
					numbers,
					buf,
					&mut self.stats,
					max_size,
					0,
				);
				if ack.largest_acked.is_some() {
					numbers.pending_acks.acks_sent();
				}
			}
		}

		// A frame that rides along, such as the challenge an unvalidated path repeats, waits too
		if !ack_eliciting {
			Self::ack_frequency_heard(p, others, ack_frequency_update);
			return sent;
		}

		// PATH_CHALLENGE
		if buf.len() + 9 < max_size && space_id == SpaceId::Data {
			// Transmit challenges with every outgoing frame on an unvalidated path
			if let Some(challenge) = &mut p.data.challenge {
				// But only send a packet solely for that purpose at most once
				challenge.pending = false;
				let token = challenge.token;
				sent.non_retransmits = true;
				sent.requires_padding = true;
				sent.path_challenge = true;
				trace!("PATH_CHALLENGE {:08x}", token);
				buf.write(frame::FrameType::PATH_CHALLENGE);
				buf.write(token);
				self.stats.frame_tx.path_challenge += 1;
			}
		}

		// PATH_RESPONSE, one for each challenge received on this path
		let remote = p.data.remote;
		while buf.len() + 9 < max_size
			&& space_id == SpaceId::Data
			&& let Some(token) = p.responses.pop_on_path(remote)
		{
			sent.non_retransmits = true;
			sent.requires_padding = true;
			trace!("PATH_RESPONSE {:08x}", token);
			buf.write(frame::FrameType::PATH_RESPONSE);
			buf.write(token);
			self.stats.frame_tx.path_response += 1;
		}

		// Everything that follows belongs to the connection, and goes on the data path alone
		if !data {
			return sent;
		}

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
                - VarInt::size(unsafe { VarInt::from_u64_unchecked(frame.offset) })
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
		while buf.len() + NewConnectionId::SIZE_BOUND < max_size {
			let Some(issued) = space.pending.new_cids.pop() else {
				break;
			};
			// A path freed since needs none
			let Some(cids) = self.cids.get(issued.path) else {
				continue;
			};
			trace!(
				path = %issued.path,
				sequence = issued.sequence,
				id = %issued.id,
				"NEW_CONNECTION_ID"
			);
			NewConnectionId {
				path: (issued.path != PathId::ZERO).then(|| issued.path.into()),
				sequence: issued.sequence,
				retire_prior_to: cids.local.retire_prior_to(),
				id: issued.id,
				reset_token: issued.reset_token,
			}
			.encode(buf);
			sent.retransmits.get_or_create().new_cids.push(issued);
			self.stats.frame_tx.new_connection_id += 1;
		}

		// RETIRE_CONNECTION_ID, and PATH_RETIRE_CONNECTION_ID for the other paths
		while buf.len() + frame::RETIRE_CONNECTION_ID_SIZE_BOUND < max_size {
			let Some((retired, seq)) = space.pending.retire_cids.pop() else {
				break;
			};
			trace!(path = %retired, sequence = seq, "RETIRE_CONNECTION_ID");
			frame::encode_retire_connection_id((retired != PathId::ZERO).then(|| retired.into()), seq, buf);
			sent.retransmits.get_or_create().retire_cids.push((retired, seq));
			self.stats.frame_tx.retire_connection_id += 1;
		}

		// NEW_TOKEN
		while let Some(remote_addr) = space.pending.new_tokens.pop() {
			debug_assert_eq!(space_id, SpaceId::Data);
			let ConnectionSide::Server { server_config } = &self.side else {
				panic!("NEW_TOKEN frames should not be enqueued by clients");
			};

			if !(p.is_open() && p.data.remote == remote_addr)
				&& !others.values().any(|p| p.is_open() && p.data.remote == remote_addr)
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
			let new_token = NewToken {
				token: token.encode(&*server_config.token_key).into(),
			};

			if buf.len() + new_token.size() >= max_size {
				space.pending.new_tokens.push(remote_addr);
				break;
			}

			new_token.encode(buf);
			sent.retransmits.get_or_create().new_tokens.push(remote_addr);
			self.stats.frame_tx.new_token += 1;
		}

		// The multipath frames (RFC 10069 section 4)
		if space_id == SpaceId::Data && self.multipath.is_some() {
			Connection::populate_multipath(
				multipath::Frames {
					pending: &mut self.spaces[SpaceId::Data].pending,
					multipath: self.multipath.as_deref(),
					held: p,
					others,
					cids: &self.cids,
					stats: &mut self.stats.frame_tx,
				},
				&mut sent,
				buf,
				max_size,
			);
		}

		// STREAM and DATAGRAM, interleaved in schedule order
		if space_id == SpaceId::Data {
			let written = self
				.streams
				.write_frames(buf, pre_payload_len..max_size, self.config.send_fairness);
			sent.stream_frames = written.streams;
			sent.non_retransmits |= written.datagrams > 0;
			// Only a packet with nothing new to send probes, so its STREAM frames are all
			// duplicates
			if bandwidth_probe {
				debug_assert!(sent.stream_frames.is_empty());
				sent.stream_frames =
					self.bandwidth_probe
						.write(&p.spaces[SpaceId::Data].sent_packets, &self.streams, buf, max_size);
				debug_assert!(
					!sent.stream_frames.is_empty(),
					"a probe found no in-flight data to resend"
				);
				sent.bandwidth_probe = true;
			}
			self.stats.frame_tx.stream += sent.stream_frames.len() as u64;
			self.stats.frame_tx.datagram += written.datagrams;
		}

		// Bundle ACK with other frames when there is room for them.
		// We want to reuse encryption and underlying protocol overhead,
		// but sending multiple ACKs for a single incoming packet is a waste of peer's resources,
		// so we have next_bundled_ack_time to control when to send ACKs. It spaces out 1-RTT ACKs
		// alone: the handshake spaces acknowledge every packet at once anyway.
		let any_frames_sent = buf.len() > pre_payload_len;
		let numbers = &mut p.spaces[space_id];
		if any_frames_sent
			&& sent.largest_acked.is_none()
			&& (space_id != SpaceId::Data || p.next_bundled_ack_time.is_some_and(|time| time <= now))
			&& numbers.pending_acks.can_send_with_other_frames()
		{
			Self::try_populate_acks(
				now,
				ack_path,
				p.receiving_ecn,
				timestamps,
				&mut sent,
				numbers,
				buf,
				&mut self.stats,
				max_size,
				0,
			);
		}

		Self::ack_frequency_heard(p, others, ack_frequency_update);
		sent
	}

	/// The peer's acknowledgements of every path follow an ACK_FREQUENCY, so every path's
	/// controller hears the one a packet carried, as `(threshold, max_ack_delay)`
	fn ack_frequency_heard(p: &mut Path, others: &mut Others<'_, Path>, update: Option<(u64, Duration)>) {
		if let Some((threshold, max_ack_delay)) = update {
			p.data.congestion.on_ack_frequency_update(threshold, max_ack_delay);
			others
				.values_mut()
				.for_each(|p| p.data.congestion.on_ack_frequency_update(threshold, max_ack_delay));
		}
	}

	/// Tries to write pending ACKs into a buffer if there is enough space: a PATH_ACK when it
	/// names a `path`
	///
	/// If the ACK frame does not fit into the buffer, the ACK frame will not
	/// be sent at all.
	///
	/// This method assumes ACKs are pending, and should only be called if
	/// `!PendingAcks::ranges().is_empty()` returns `true`.
	///
	/// Receive timestamps leave `reserve` bytes free for the frames that follow.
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
		stats: &mut Counters,
		max_size: usize,
		reserve: usize,
	) {
		debug_assert!(!space.pending_acks.ranges().is_empty());

		let ecn = if receiving_ecn { Some(&space.ecn_counters) } else { None };

		let delay_micros = space.pending_acks.ack_delay(now).as_micros() as u64;

		// TODO: This should come from `transport::Config` if that gets configurable.
		let ack_delay_exp = TransportParameters::default().ack_delay_exponent;
		let delay = delay_micros >> ack_delay_exp.into_inner();

		trace!(
			?path,
			"ACK {:?}, Delay = {}us",
			space.pending_acks.ranges(),
			delay_micros
		);

		let no_acks_len = buf.len();
		let ranges = space.pending_acks.ranges();
		// Timestamps fill the space left after the ranges, rather than a packet of their own
		let mut report = timestamps.as_deref().is_some_and(|log| log.any(ranges));
		frame::Ack::encode(path, delay as _, ranges, ecn, report, buf);
		// The Receive Timestamps field takes a byte for its count at least; with no room for it,
		// the ACK goes without the field
		let room = max_size.saturating_sub(reserve).saturating_sub(buf.len());
		if report && room == 0 {
			report = false;
			buf.truncate(no_acks_len);
			frame::Ack::encode(path, delay as _, ranges, ecn, false, buf);
		}
		if buf.len() > max_size {
			// The ACK frame is too large. Remove it.
			buf.truncate(no_acks_len);
			return;
		}
		if let Some(log) = timestamps {
			if report {
				log.encode(ranges, room, buf);
			}
			log.clear();
		}
		sent.largest_acked = space.pending_acks.ranges().max();
		stats.frame_tx.acks += 1;
	}

	/// Whether `path` has 1-RTT frames to send: the connection's data when it carries `data`, and
	/// its own challenges and responses
	///
	/// See also `self.space(SpaceId::Data).can_send()`
	#[inline]
	fn can_send_1rtt(&self, p: &Path, data: bool, max_size: usize) -> bool {
		(data && (self.streams.can_send_frames(max_size) || self.streams.owes_streams_blocked()))
			|| p.data.challenge.is_some_and(|challenge| challenge.pending)
			|| p.prev
				.as_deref()
				.is_some_and(|(_, prev)| prev.challenge.is_some_and(|challenge| challenge.pending))
			|| !p.responses.is_empty()
	}

	fn peer_supports_ack_frequency(&self) -> bool {
		self.peer_params.min_ack_delay.is_some()
	}

	fn update_keys(&mut self, end_packet: Option<(PathId, u64, Instant)>, remote: bool) {
		trace!("executing key update");
		// Generate keys for the key phase after the one we're switching to, store them in
		// `next_crypto`, make the contents of `next_crypto` current, and move the current keys into
		// `prev_crypto`.
		let new = self.crypto.next_1rtt_keys().expect("only called for `Data` packets");
		self.key_phase_size = new.local.confidentiality_limit().saturating_sub(KEY_UPDATE_MARGIN);
		let old = mem::replace(
			&mut self.spaces[SpaceId::Data]
				.crypto
				.as_mut()
				.unwrap() // safe because update_keys() can only be triggered by short packets
				.packet,
			mem::replace(self.next_crypto.as_mut().unwrap(), new),
		);
		self.spaces[SpaceId::Data].sent_with_keys = 0;
		self.prev_crypto = Some(PrevCrypto {
			crypto: old,
			end_packet,
			update_unacked: remote,
		});
		self.key_phase = !self.key_phase;
	}

	/// Update traffic keys before the peer asks, as the confidentiality limit nears
	fn force_key_update(&mut self) {
		if !self.state.is_established() {
			debug!("ignoring forced key update in illegal state");
			return;
		}
		if self.prev_crypto.is_some() {
			// We already just updated, or are currently updating, the keys. Concurrent key updates
			// are illegal.
			debug!("ignoring redundant forced key update");
			return;
		}
		self.update_keys(None, false);
	}

	/// Stop every timer, `p`'s and the `others`' too, as the connection closes
	fn close_common(&mut self, p: &mut Path, others: &mut Others<'_, Path>) {
		trace!("connection closed");
		for &timer in &Timer::VALUES {
			self.timers.stop(timer);
		}
		p.stop_timers();
		others.values_mut().for_each(Path::stop_timers);
	}

	/// Start the closing period, which outlasts the slowest path's late packets (RFC 10069
	/// section 2.6): `max_pto` is the longest of the paths' in the highest space
	fn set_close_timer(&mut self, now: Instant, max_pto: Duration) {
		self.timers.set(Timer::Close, now.saturating_add(3 * max_pto));
	}

	fn close_inner(&mut self, now: Instant, p: &mut Path, others: &mut Others<'_, Path>, reason: Close) {
		let was_closed = self.state.is_closed();
		if !was_closed {
			// A peer that never answered the handshake will not answer the close either, so
			// only the close timer would end the connection's activity. The closing period
			// still answers a late reply; it just no longer holds up a shutdown.
			let unanswered = matches!(&self.state, State::Handshake(state) if !state.rem_cid_set);
			self.close_common(p, others);
			self.set_close_timer(now, self.max_pto(p, others, self.highest_space));
			self.state = State::Closed(state::Closed {
				reason,
				send_close: true,
			});
			if unanswered {
				self.report_draining();
			}
		}
	}

	/// Terminate the connection instantly, without sending a close packet
	fn kill(&mut self, p: &mut Path, others: &mut Others<'_, Path>, reason: Error) {
		self.close_common(p, others);
		self.lose(reason);
		self.state = State::Drained;
		self.report_draining();
		self.endpoint_events.push_back(EndpointEventInner::Drained);
	}

	/// Tell the endpoint the connection is no longer active, the first time it stops being so
	fn report_draining(&mut self) {
		if !mem::replace(&mut self.draining_reported, true) {
			self.endpoint_events.push_back(EndpointEventInner::Draining);
		}
	}

	/// Record why the connection was lost, failing every wait once it drains what it can
	///
	/// The first reason sticks, as [`Connection::error`] and [`Connection::poll_closed`] report it.
	fn lose(&mut self, reason: Error) {
		self.streams.waits.lose(reason);
	}
}

impl fmt::Debug for Connection {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Connection")
			.field("handshake_cid", &self.core.handshake_cid)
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
	/// If neither side is sending keep-alives, a connection will time out after a long enough idle
	/// period even if the peer is still reachable. See also [`transport::Config::idle_timeout`]
	/// and [`transport::Config::ping_interval`].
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

#[derive(Clone)]
pub(crate) enum State {
	Handshake(state::Handshake),
	Established,
	Closed(state::Closed),
	Draining {
		/// A packet with a CONNECTION_CLOSE is due
		send_close: bool,
	},
	/// Waiting for application to call close so we can dispose of the resources
	Drained,
}

impl State {
	fn closed<R: Into<Close>>(reason: R) -> Self {
		Self::Closed(state::Closed {
			reason: reason.into(),
			send_close: false,
		})
	}

	/// A CONNECTION_CLOSE went out, so none is due until another packet asks for one
	fn close_sent(&mut self) {
		match self {
			Self::Closed(state::Closed { send_close, .. }) | Self::Draining { send_close } => *send_close = false,
			Self::Handshake(_) | Self::Established | Self::Drained => {}
		}
	}

	fn is_handshake(&self) -> bool {
		matches!(*self, Self::Handshake(_))
	}

	fn is_established(&self) -> bool {
		matches!(*self, Self::Established)
	}

	fn is_closed(&self) -> bool {
		matches!(*self, Self::Closed(_) | Self::Draining { .. } | Self::Drained)
	}

	fn is_drained(&self) -> bool {
		matches!(*self, Self::Drained)
	}

	fn owes_close(&self) -> bool {
		match self {
			Self::Closed(state::Closed { send_close, .. }) | Self::Draining { send_close } => *send_close,
			Self::Handshake(_) | Self::Established | Self::Drained => false,
		}
	}
}

mod state {
	use super::*;

	#[derive(Clone)]
	pub(crate) struct Handshake {
		/// Whether the remote CID has been set by the peer yet
		///
		/// Always set for servers
		pub(super) rem_cid_set: bool,
		/// Stateless retry token received in the first Initial by a server.
		///
		/// Must be present in every Initial. Always empty for clients.
		pub(super) expected_token: Bytes,
		/// First cryptographic message
		///
		/// Only set for clients
		pub(super) client_hello: Option<Bytes>,
		/// The peer acknowledged a Handshake packet carrying our ACK, so it knows we validated its
		/// address and which of its Handshake packets we lack
		pub(super) ack_heard: bool,
	}

	#[derive(Clone)]
	pub(crate) struct Closed {
		pub(super) reason: Close,
		/// A packet with a CONNECTION_CLOSE is due: set on closing, and again by each packet the
		/// peer sends on the current path meanwhile
		pub(super) send_close: bool,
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

fn get_max_ack_delay(params: &TransportParameters) -> Duration {
	Duration::from_micros(params.max_ack_delay.0 * 1000)
}

// Prevents overflow and improves behavior in extreme circumstances
const MAX_BACKOFF_EXPONENT: u32 = 16;

/// Maximum number of 1-RTT packets buffered while the handshake completes
const MAX_EARLY_1RTT_PACKETS: usize = 16;

/// An authenticated 1-RTT packet received before the handshake completed
struct EarlyPacket {
	remote: SocketAddr,
	ecn: Option<EcnCodepoint>,
	number: u64,
	packet: Packet,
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

/// [`MIN_PACKET_SPACE`] for a 1-RTT packet starting its own datagram, whose short header leaves
/// the same room for frames
///
/// An unvalidated path's datagram may be this small, as one answering a migrated peer's PING.
const MIN_SHORT_PACKET_SPACE: usize = 1 + MAX_CID_SIZE + 4 + 32;

/// The most keep-alive probes kept in the sent history: every probe of an outage up to `hard`
/// unless `soft` is under a sixteenth of it, and under 1.5 KB past the congestion
/// window from a peer that keeps talking without acknowledging
const MAX_TRACKED_PROBES: usize = 32;

/// The most a keep-alive probe takes, which the send rate cap must allow before it goes: a short
/// header, a PING with the padding header protection may need, and a 16-byte AEAD tag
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

	#[test]
	fn large_initial_token_leaves_room_for_close() {
		let cert = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap();
		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert.cert.der().clone()).unwrap();
		let config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();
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
			let keys = conn.core.crypto.initial_keys(conn.core.initial_dst_cid, Side::Server);
			let space = &mut conn.paths[PathId::ZERO].spaces[SpaceId::Initial];
			for pn in (0..32).step_by(2) {
				space.pending_acks.insert_one(pn, now);
				space.dedup.insert(pn);
				space.pending_acks.packet_received(now, pn, true, &space.dedup);
			}
			conn.close(now, 0u32.into(), String::new());
			let mut buf = Vec::new();
			assert!(conn.transmit(now, 1, &mut buf).is_some());
			assert!(buf.len() <= 1200);
			assert!(matches!(
				conn.core.state,
				State::Closed(state::Closed { send_close: false, .. })
			));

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
			frame::Ack::encode(None, 0, &ranges, None, timestamps, &mut buf);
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
			Core::try_populate_acks(
				now,
				None,
				false,
				Some(&mut log),
				&mut sent,
				&mut space,
				&mut buf,
				&mut Counters::default(),
				room,
				reserve,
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
