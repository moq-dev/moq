//! A single QUIC connection: its state machine and why it ends.

use std::{collections::VecDeque, fmt, net::SocketAddr, sync::Arc, task::Poll};

use bytes::{Bytes, BytesMut};

use rand::{RngExt, SeedableRng, rngs::StdRng};
use thiserror::Error;
use tracing::debug;

use crate::{
	Dir, Duration, Instant, Limits, LimitsError, Rate, StreamId, Transmit, TransportError, VarInt, Version,
	cid_queue::CidQueue,
	crypto::{self, KeyPair, PacketKey},
	endpoint::Arrival,
	frame::{self, Close},
	packet::{InitialPacket, SpaceId},
	shared::{ConnectionEvent, ConnectionId, EcnCodepoint, EndpointEvent, EndpointEventInner},
	transport,
	transport_parameters::TransportParameters,
};

mod ack_frequency;
use ack_frequency::AckFrequencyState;

mod args;
use args::ConnectionSide;
pub(crate) use args::{ConnectionArgs, SideArgs};

mod assembler;

mod bandwidth_probe;
use bandwidth_probe::BandwidthProbe;

mod cid_state;
use cid_state::{CidState, Cids};

mod cids;
mod close;

pub(crate) mod datagram;
use datagram::DatagramState;
pub use datagram::Datagrams;

mod error;
pub use error::Error;

mod handshake;
pub(crate) use handshake::Promote;
use handshake::{get_max_ack_delay, negotiate_max_idle_timeout};

mod keep_alive;

mod lost_packets;

mod migration;
mod mtud;
mod multipath;
pub mod mux;
mod rtt_window;
pub use rtt_window::RttWindow;

mod packet_builder;

mod packet_crypto;
use packet_crypto::PrevCrypto;

mod paths;
use paths::{Challenge, Path, PathData, PathState};

mod payload;
mod populate;
use populate::SentFrames;

pub(crate) mod qlog;
use qlog::QlogSink;

mod rate;
mod receive;
use receive::{EarlyPacket, UndecryptablePacket};

mod recovery;
use recovery::MAX_TRACKED_PROBES;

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
use spaces::{PacketNumberFilter, PacketSpace, PacketSpaces, SentPacket, Spaces, ThinRetransmits};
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

#[cfg(test)]
mod testing;
#[cfg(test)]
pub(crate) use testing::WindowState;

mod timeout;
mod timer;
mod transmit;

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
	/// Destination ConnectionId sent by the client on its first Initial, before any Retry
	orig_dst_cid: ConnectionId,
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
	arrival: Option<Arrival>,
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
			orig_dst_cid,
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
		let path = PathData::new(remote, None, 0, now, rng.random(), &config);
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
			orig_dst_cid,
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
		if let Some(streams) = this.config.limits.max_local_streams {
			this.streams.set_max_local(streams);
		}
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

	/// Accrue a writer's wait on the peer's credit or the congestion controller, and a hold on the
	/// spent receive window, up to `now`
	fn observe_waits(&mut self, now: Instant) {
		let closed = self.state.is_closed();
		self.streams.observe_credit(now, closed);
		// A closed connection sends nothing more, so its wait ends here.
		self.paths.for_each_mut(|p| p.observe_congestion(now, closed));
	}

	pub fn datagrams(&mut self) -> Datagrams<'_> {
		let path = R::data_path(self);
		Datagrams {
			config: &self.config,
			streams: &mut self.streams,
			incoming: &mut self.datagrams,
			path: &self.paths[path].data,
			send_rate: self.send_rate.as_ref(),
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
		let (tx, rx) = match R::many_ref(self) {
			Some(conn) => {
				// The paths a multipath connection freed still count.
				if let Some(mp) = &conn.route.multipath {
					path.add_counters(&mp.freed_stats);
				}
				(conn.route.frame_tx, conn.route.frame_rx)
			}
			None => Default::default(),
		};
		path.set_gauges(&self.paths[R::data_path(self)].data);
		Stats {
			udp_tx,
			udp_rx,
			frame_tx: frame_tx.snapshot(tx),
			frame_rx: frame_rx.snapshot(rx),
			path,
			min_rtt: self.min_rtt(),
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

	pub fn orig_dst_cid(&self) -> ConnectionId {
		self.orig_dst_cid
	}

	pub fn remote_address(&self) -> SocketAddr {
		let path = R::data_path(self);
		self.paths[path].data.remote
	}

	pub fn rtt(&self) -> Duration {
		let path = R::data_path(self);
		self.paths[path].data.rtt.get()
	}

	pub fn min_rtt(&self) -> Option<Duration> {
		self.paths[R::data_path(self)]
			.data
			.rtt_window
			.min_rtt_at(self.liveness.heard)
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
	/// Neither side opens another stream unless fewer than `count` of its own are open, except
	/// that [`Limits::max_local_streams`] takes its place for ours. Large `count`s increase both
	/// minimum and worst-case memory consumption.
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
		if let Some(streams) = limits.max_local_streams {
			self.streams.set_max_local(streams);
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

	fn peer_supports_ack_frequency(&self) -> bool {
		self.peer_params.min_ack_delay.is_some()
	}

	pub fn current_mtu(&self) -> u16 {
		let path = R::data_path(self);
		self.paths[path].data.current_mtu()
	}

	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn disable_peer_ack_frequency(&mut self) {
		self.peer_params.min_ack_delay = None;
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

#[cfg(test)]
mod tests;
