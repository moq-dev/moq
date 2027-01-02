//! The sans-IO QMux connection
//!
//! [`Connection`] multiplexes QUIC streams, flow control, and datagrams over one reliable,
//! ordered transport such as TCP, TLS, or a WebSocket (draft-ietf-quic-qmux). It drives the
//! same stream state machine as a QUIC [`crate::connection::Connection`], through the same receive and
//! write entry points. The draft has acknowledgment happen "as soon as data is passed to the
//! underlying transport", so every frame counts as acknowledged the moment it is serialized
//! into a record, and nothing is retransmitted.
//!
//! Like [`crate::connection::Connection`], it performs no I/O. Feed it each record (each frame on
//! draft-00) the transport delimits with [`Connection::handle_record`], write out what
//! [`Connection::poll_transmit`] returns, run [`Connection::handle_timeout`] at
//! [`Connection::poll_timeout`], and wait on its `poll_*` forms as on QUIC.

use std::{collections::VecDeque, num::NonZeroU64, task::Poll};

use bytes::{Buf, Bytes, BytesMut};
use tracing::{debug, trace};

use super::{
	Error as ConnectionError, ThinRetransmits,
	datagram::{self, DatagramState},
	spaces::Retransmits,
	stats::FrameCounters,
	streams::{Streams, StreamsState, recv, send},
};
use crate::{
	ApplicationClose, Dir, Duration, Instant, Limits, MAX_STREAM_COUNT, Side, TransportError, VarInt,
	frame::{self, Close, Datagram, OutgoingDatagram},
	transport_parameters::TransportParameters,
};

mod params;
mod timer;
mod wire;

#[cfg(any(test, feature = "_fuzz"))]
pub(crate) mod fuzz;

#[cfg(test)]
mod tests;

pub use wire::Version;

use params::{DEFAULT_MAX_RECORD_SIZE, Params};
use timer::Timer;
use wire::MAX_FRAME_SIZE;

/// The largest STREAM payload sent: released peers reject a larger one on receive
const MAX_STREAM_PAYLOAD: usize = MAX_FRAME_SIZE - 32;

/// The frame space of one record, capped so a STREAM frame that fills it, whose header is at
/// least 2 bytes, stays within [`MAX_STREAM_PAYLOAD`]
const MAX_RECORD_BUDGET: usize = MAX_STREAM_PAYLOAD + 2;

/// How a QMux connection behaves
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Config {
	/// The wire format
	pub version: Version,
	/// Flow-control windows and stream counts; each `None` takes its default: 100 streams of
	/// each direction, a 1 MiB connection window, a 256 KiB stream window, and 8 MiB of
	/// outgoing data held until acknowledged
	pub limits: Limits,
	/// Whether streams of equal priority take turns frame by frame, rather than one finishing
	/// first
	pub send_fairness: bool,
	/// How long a silent peer is kept, or `None` for forever; record versions only
	pub idle_timeout: Option<Duration>,
	/// The largest record Size field the peer may send, at least 16382
	pub max_record_size: VarInt,
	/// The largest DATAGRAM frame the peer may send, or `None` to refuse datagrams; record
	/// versions only
	pub max_datagram_frame_size: Option<VarInt>,
	/// Bytes of received datagrams buffered before the oldest is dropped
	pub datagram_receive_buffer_size: usize,
	/// Bytes of outgoing datagrams queued before the oldest is dropped
	pub datagram_send_buffer_size: usize,
	/// How long to wait for the peer's transport parameters, or `None` for forever
	pub handshake_timeout: Option<Duration>,
	/// RTT probe interval for QX_PING, or `None` to disable. Probes can fire up to an eighth
	/// early on record versions, the only versions supporting probes.
	pub rtt_interval: Option<Duration>,
	/// Application protocols to negotiate in-band, in preference order, for transports
	/// without ALPN; `None` when it was negotiated out of band or not at all, which makes a
	/// peer's offer a protocol error; a peer that offers none of them fails the
	/// handshake
	pub protocols: Option<Vec<String>>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			version: Version::QMux02,
			limits: Limits::default(),
			send_fairness: true,
			idle_timeout: Some(Duration::from_secs(30)),
			max_record_size: VarInt::from_u64(DEFAULT_MAX_RECORD_SIZE).unwrap(),
			max_datagram_frame_size: Some(VarInt::from_u64(DEFAULT_MAX_RECORD_SIZE).unwrap()),
			datagram_receive_buffer_size: 1 << 20,
			datagram_send_buffer_size: 1 << 20,
			handshake_timeout: Some(Duration::from_secs(10)),
			rtt_interval: Some(Duration::from_secs(1)),
			protocols: None,
		}
	}
}

impl Config {
	fn max_streams(&self) -> VarInt {
		limit(self.limits.max_streams, 100)
	}

	fn receive_window(&self) -> VarInt {
		limit(self.limits.receive_window, 1 << 20)
	}

	fn stream_receive_window(&self) -> VarInt {
		limit(self.limits.stream_receive_window, 256 << 10)
	}

	fn initial_bidi_window(&self) -> VarInt {
		let window = self.stream_receive_window();
		limit(self.limits.initial_bidi_window, window.into_inner()).min(window)
	}

	fn send_window(&self) -> u64 {
		self.limits.send_window.map_or(8 << 20, NonZeroU64::get)
	}
}

/// A limit on the wire, or its default when unset; one [`Limits::validate`] refused saturates
fn limit(limit: Option<NonZeroU64>, default: u64) -> VarInt {
	VarInt::from_u64(limit.map_or(default, NonZeroU64::get)).unwrap_or(VarInt::MAX)
}

/// What one record carries that counts as acknowledged once the transport takes it
#[derive(Default)]
struct Sent {
	streams: frame::StreamMetaVec,
	/// Each reset frame's stream and Reliable Size
	resets: Vec<(crate::StreamId, u64)>,
	/// Each STOP_SENDING frame's stream
	stops: Vec<crate::StreamId>,
}

/// How a [`Connection`] ended, if it has, during the handshake or after it
enum End {
	/// Not ended
	Open,
	/// Ended with `error`; `frame` is the close still to write, if any
	Closing {
		error: ConnectionError,
		frame: Option<Close>,
	},
	/// Ended with `error`, having written everything it will
	Closed(ConnectionError),
}

/// A QMux connection over a reliable, ordered transport
pub struct Connection {
	side: Side,
	config: Config,
	streams: StreamsState,
	/// Control frames waiting to be written
	pending: Retransmits,
	stats: FrameCounters,

	/// Our transport parameters went out: the first record carries them, whether the peer's
	/// arrived first or the connection already ended
	params_sent: bool,
	/// The peer's transport parameters, once they arrive; they stay in force after the end
	peer: Option<Params>,
	end: End,
	protocol: Option<String>,
	timer: Timer,

	next_ping: u64,
	greatest_ping_received: Option<u64>,
	ping_request: bool,
	/// The largest request to answer; one response covers every request up to it
	ping_response: Option<VarInt>,

	datagrams: DatagramState,

	/// Draft-00 frames already serialized, one per transport message, each with what it carries
	queued: VecDeque<(Bytes, Sent)>,
	/// What each record handed out carries, oldest first, until the transport takes it
	unconfirmed: VecDeque<Sent>,
	/// Where records are serialized. Each one handed out is split off, so the allocation is
	/// reused once the transport drops the records it holds.
	out: BytesMut,
}

impl Connection {
	/// Start a connection; `side` decides which stream IDs are ours
	pub fn new(mut config: Config, side: Side, now: Instant) -> Self {
		if !config.version.uses_records() {
			config.idle_timeout = None;
			config.max_datagram_frame_size = None;
			config.rtt_interval = None;
		}
		let mut streams = StreamsState::new(
			side,
			config.max_streams(),
			config.max_streams(),
			config.send_window(),
			config.receive_window(),
			config.stream_receive_window(),
		);
		streams.set_ordered();
		streams.set_initial_bidi_window(config.initial_bidi_window());
		if let Some(count) = config.limits.max_local_streams {
			streams.set_max_local(count);
		}
		let timer = Timer::new(config.handshake_timeout, config.limits.ping_interval, now);
		Self {
			side,
			config,
			streams,
			pending: Retransmits::default(),
			stats: FrameCounters::default(),
			params_sent: false,
			peer: None,
			end: End::Open,
			protocol: None,
			timer,
			next_ping: 0,
			greatest_ping_received: None,
			ping_request: false,
			ping_response: None,
			datagrams: DatagramState::default(),
			queued: VecDeque::new(),
			unconfirmed: VecDeque::new(),
			out: BytesMut::new(),
		}
	}

	/// Which side of the connection this is
	pub fn side(&self) -> Side {
		self.side
	}

	/// The wire format
	pub fn version(&self) -> Version {
		self.config.version
	}

	/// Whether the peer's transport parameters arrived and the connection is still up
	pub fn is_established(&self) -> bool {
		self.peer.is_some() && !self.is_closed()
	}

	/// Whether the connection ended
	pub fn is_closed(&self) -> bool {
		!matches!(self.end, End::Open)
	}

	/// Whether the connection ended and has nothing left to write, so the transport can be
	/// shut down
	pub fn is_drained(&self) -> bool {
		match self.end {
			End::Closing { frame: None, .. } | End::Closed(_) => self.queued.is_empty(),
			End::Open | End::Closing { frame: Some(_), .. } => false,
		}
	}

	/// Why the connection ended, if it has
	pub fn error(&self) -> Option<&ConnectionError> {
		match &self.end {
			End::Closing { error, .. } | End::Closed(error) => Some(error),
			End::Open => None,
		}
	}

	/// Wait for the peer's transport parameters
	///
	/// Ready once they arrived, even if the connection ended since, or with the reason the
	/// connection ended first.
	pub fn poll_connected(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), ConnectionError>> {
		self.streams.waits.poll_connected(waiter)
	}

	/// Wait for the connection to end, returning why
	pub fn poll_closed(&mut self, waiter: &kio::Waiter) -> Poll<ConnectionError> {
		self.streams.waits.poll_closed(waiter)
	}

	/// The application protocol negotiated in-band, once the peer's parameters arrive
	pub fn protocol(&self) -> Option<&str> {
		self.protocol.as_deref()
	}

	/// The smoothed round-trip time measured with QX_PING, once a probe is answered
	pub fn rtt(&self) -> Option<Duration> {
		self.timer.rtt()
	}

	/// Minimum QX_PING round trip over the last 60 seconds, once a probe is answered.
	pub fn min_rtt(&self) -> Option<Duration> {
		self.timer.rtt_window.min_rtt_at(self.timer.last_seen())
	}

	/// Process one record's frames, or one frame on draft-00
	///
	/// A protocol violation ends the connection with a CONNECTION_CLOSE from the next
	/// [`Self::poll_transmit`].
	pub fn handle_record(&mut self, payload: Bytes, now: Instant) {
		if self.is_closed() {
			return;
		}
		if self.timer.on_recv(now) {
			debug!("qmux peer is live again");
			self.streams.waits.wake_stale();
		}
		if let Err(err) = self.process(payload, now) {
			self.fail(err);
		}
		self.streams.observe_credit(now, self.is_closed());
	}

	/// The transport found the peer violating its framing, such as overrunning a buffer it
	/// bounds itself, so close with `err`
	pub fn handle_violation(&mut self, err: TransportError) {
		self.fail(err);
	}

	/// The transport failed, or ended without a close frame
	pub fn transport_closed(&mut self) {
		self.lost(ConnectionError::Reset);
	}

	/// Whether the transport is refusing writes, which defers the idle timeout by at most one
	/// more window: the peer is evidently there, just slow to read
	pub fn set_backpressured(&mut self, backpressured: bool) {
		self.timer.set_backpressured(backpressured);
	}

	/// Close the connection with an APPLICATION_CLOSE, unless it already ended
	///
	/// The frame comes from [`Self::poll_transmit`], in a record of its own if the transport
	/// parameters still go first; keep transmitting until [`Self::is_drained`], then flush
	/// before shutting down the transport.
	pub fn close(&mut self, error_code: VarInt, reason: String) {
		if self.is_closed() {
			return;
		}
		let frame = Close::Application(ApplicationClose {
			error_code,
			reason: reason.clone(),
		});
		self.terminate(
			ConnectionError::LocallyClosed {
				code: error_code,
				reason,
			},
			Some(frame),
		);
	}

	/// The next record to write, without its Size field, or the next frame on draft-00, or wait
	/// for one
	///
	/// Its stream data, resets, and stops count as acknowledged only once [`Self::transmitted`] reports
	/// the transport took it. Pending registers `waiter` until the application queues something, as
	/// on QUIC. Poll again after [`Self::handle_record`] and at [`Self::poll_timeout`].
	pub fn poll_transmit(&mut self, waiter: &kio::Waiter, now: Instant) -> Poll<Bytes> {
		match self.take(now) {
			Some(record) => Poll::Ready(record),
			None => {
				self.streams.waits.register_transmit(waiter);
				Poll::Pending
			}
		}
	}

	/// The transport took the oldest record [`Self::poll_transmit`] handed out, so its stream
	/// data, resets, and stops are acknowledged, which a reliable transport delivers
	///
	/// Report it once the record left the process, such as after a flush to the socket, not
	/// when a user-space buffer took it. A record the transport never takes, as when it fails,
	/// stays unacknowledged.
	pub fn transmitted(&mut self) {
		let Some(sent) = self.unconfirmed.pop_front() else {
			return;
		};
		for (id, reliable_size) in sent.resets {
			self.streams.reset_acked(id, reliable_size, &mut self.pending);
		}
		for id in sent.stops {
			self.streams.stop_sending_acked(id);
		}
		let mut queued = false;
		for meta in sent.streams {
			let id = meta.id;
			// A reset held until the peer has the data below its Reliable Size goes out now
			if let Some(reliable_size) = self.streams.received_ack_of(meta, &mut self.pending) {
				self.pending.reset_stream.insert(id, reliable_size);
				queued = true;
			}
		}
		self.streams.end_ack_batch();
		// Freed streams may grant the peer more
		queued |= self.streams.queue_max_stream_id(&mut self.pending);
		if queued {
			self.streams.waits.wake_transmit();
		}
	}

	/// The next record to write, if any, as [`Self::poll_transmit`] without the wait, and taken
	/// by the transport at once
	#[cfg(any(test, feature = "_fuzz"))]
	pub(crate) fn transmit(&mut self, now: Instant) -> Option<Bytes> {
		let record = self.take(now)?;
		self.transmitted();
		Some(record)
	}

	/// The next record to write, if any, what it carries waiting on [`Self::transmitted`]
	fn take(&mut self, now: Instant) -> Option<Bytes> {
		// A write that blocked on the peer's credit woke this call: date its wait from here.
		self.observe_credit(now);
		if let Some((frame, sent)) = self.queued.pop_front() {
			self.unconfirmed.push_back(sent);
			return Some(frame);
		}
		let (buf, sent) = self.fill(now)?;
		if self.config.version.uses_records() {
			self.unconfirmed.push_back(sent);
			return Some(buf);
		}
		self.split(buf, sent);
		let (frame, sent) = self.queued.pop_front()?;
		self.unconfirmed.push_back(sent);
		Some(frame)
	}

	/// The instant [`Self::handle_timeout`] should run next
	pub fn poll_timeout(&self) -> Option<Instant> {
		match self.is_closed() {
			true => None,
			false => self.timer.next().into_iter().chain(self.streams.grant_deadline()).min(),
		}
	}

	/// Run the handshake, idle, keep-alive, and RTT timers
	pub fn handle_timeout(&mut self, now: Instant) {
		if self.is_closed() {
			return;
		}
		let due = self.timer.poll(now);
		self.timer.rtt_window.expire(now);
		if due.handshake {
			debug!("qmux handshake timed out");
			self.lost(ConnectionError::HandshakeTimeout);
		} else if due.idle {
			// The idle timeout closes silently, as on QUIC
			debug!("qmux idle timeout");
			self.lost(ConnectionError::TimedOut);
		} else if due.ping {
			self.ping_request = true;
			self.streams.waits.wake_transmit();
		}
		if due.stale {
			debug!("qmux peer is stale");
			self.streams.waits.wake_stale();
		}
		self.observe_credit(now);
	}

	/// Whether the connection can probe a quiet peer: on the drafts that carry QX_PING (01 and
	/// later). With neither side's idle timeout nor a configured PING interval it never does, and
	/// the peer stays live; the session is silent only with [`Config::rtt_interval`] off too.
	pub fn probes(&self) -> bool {
		self.config.version.uses_records()
	}

	/// Whether the peer went unheard for twice the probe interval
	pub fn is_stale(&self) -> bool {
		self.timer.is_stale()
	}

	/// Wait until [`Self::is_stale`] differs from `stale`, returning the new value
	pub fn poll_stale(&mut self, waiter: &kio::Waiter, stale: bool) -> Poll<bool> {
		let now = self.is_stale();
		if now != stale {
			return Poll::Ready(now);
		}
		self.streams.waits.register_stale(waiter);
		Poll::Pending
	}

	/// Accrue a writer's wait on the peer's credit, and a hold on the spent receive window, up to `now`
	fn observe_credit(&mut self, now: Instant) {
		let closed = self.is_closed();
		self.streams.settle_grants(now, closed);
		self.streams.observe_credit(now, closed);
	}

	/// Open and accept streams
	pub fn streams(&mut self) -> Streams<'_> {
		Streams {
			closed: self.is_closed(),
			state: &mut self.streams,
			pending: &mut self.pending,
		}
	}

	/// Schedule outgoing streams in send groups
	pub fn send_groups(&mut self) -> send::Groups<'_> {
		send::Groups {
			state: &mut self.streams,
		}
	}

	/// The send half of stream `id`
	pub fn send_stream(&mut self, id: crate::StreamId) -> send::Stream<'_> {
		send::Stream {
			id,
			closed: self.is_closed(),
			state: &mut self.streams,
			pending: &mut self.pending,
		}
	}

	/// The connection-wide receive window now in force; see [`Limits::receive_window`]
	pub fn receive_window(&self) -> std::num::NonZeroU64 {
		std::num::NonZeroU64::new(self.streams.receive_window()).expect("receive windows are non-zero limits")
	}

	/// The most receive credit one stream may hold: the largest per-stream window ever in force,
	/// since credit already granted outlives a shrink; see [`Limits::stream_receive_window`]
	pub fn stream_receive_window(&self) -> std::num::NonZeroU64 {
		std::num::NonZeroU64::new(self.streams.peak_stream_receive_window())
			.expect("stream receive windows are non-zero limits")
	}

	/// Whether [`send::Stream::reset_at`] still delivers its prefix to the peer's reader: the peer
	/// accepts RESET_STREAM_AT, which only qmux-02 negotiates. Otherwise it sends a plain
	/// RESET_STREAM immediately. False until the peer's parameters arrive.
	pub fn reset_stream_at(&self) -> bool {
		self.streams.peer_reset_stream_at()
	}

	/// Receive flow control as the receiver sees it, evictions included
	pub fn credit_stats(&self) -> super::CreditStats {
		self.streams.credit_stats()
	}

	/// Send flow control: how long writers waited on the peer's `MAX_DATA`
	pub fn send_credit_stats(&self) -> super::SendCreditStats {
		self.streams.send_credit_stats()
	}

	/// Change the windows and stream counts `limits` sets, leaving the others as they are
	///
	/// Errors, changing nothing, on limits [`Limits::validate`] refuses. QMux never paces, so
	/// the rates are ignored.
	pub fn set_limits(&mut self, limits: Limits) -> Result<(), crate::LimitsError> {
		limits.validate()?;
		if let Some(window) = limits.receive_window
			&& self
				.streams
				.set_receive_window(VarInt::from_u64(window.get()).expect("validated"))
		{
			self.pending.max_data = true;
		}
		if let Some(window) = limits.stream_receive_window {
			self.streams.set_stream_receive_window(window.get());
		}
		if let Some(window) = limits.send_window {
			self.streams.set_send_window(window.get());
		}
		if let Some(streams) = limits.max_local_streams {
			self.streams.set_max_local(streams);
		}
		if let Some(streams) = limits.max_streams {
			let streams = VarInt::from_u64(streams.get()).expect("validated");
			for dir in [Dir::Bi, Dir::Uni] {
				self.streams.set_max_concurrent(dir, streams);
			}
			// A lower limit can make a credit update once deemed insignificant significant.
			self.streams.queue_max_stream_id(&mut self.pending);
		}
		if let Some(interval) = limits.ping_interval {
			self.timer.set_ping_interval(interval);
		}
		// MAX_DATA or MAX_STREAMS may be due, and a new PING interval moves the timer's deadline.
		self.streams.waits.wake_transmit();
		Ok(())
	}

	/// The receive half of stream `id`
	pub fn recv_stream(&mut self, id: crate::StreamId) -> recv::Stream<'_> {
		recv::Stream {
			id,
			state: &mut self.streams,
			pending: &mut self.pending,
		}
	}

	/// Send and receive datagrams
	pub fn datagrams(&mut self) -> Datagrams<'_> {
		Datagrams { conn: self }
	}

	/// The frame space of a record: the peer's `max_record_size`, under the STREAM ceiling
	fn budget(&self) -> usize {
		let peer = self
			.peer
			.as_ref()
			.map_or(DEFAULT_MAX_RECORD_SIZE, |p| p.max_record_size.into_inner());
		usize::try_from(peer).map_or(MAX_RECORD_BUDGET, |peer| peer.min(MAX_RECORD_BUDGET))
	}

	fn local_params(&self) -> Params {
		let config = &self.config;
		let mut tp = TransportParameters::default();
		tp.max_idle_timeout = config.idle_timeout.map_or(VarInt::from_u32(0), |timeout| {
			VarInt::from_u64(timeout.as_millis() as u64).unwrap_or(VarInt::MAX)
		});
		tp.initial_max_data = config.receive_window();
		tp.initial_max_stream_data_bidi_local = config.initial_bidi_window();
		tp.initial_max_stream_data_bidi_remote = config.initial_bidi_window();
		tp.initial_max_stream_data_uni = config.stream_receive_window();
		tp.initial_max_streams_bidi = config.max_streams();
		tp.initial_max_streams_uni = config.max_streams();
		// A datagram must fit one record
		tp.max_datagram_frame_size = config
			.max_datagram_frame_size
			.map(|size| size.min(config.max_record_size));
		tp.reset_stream_at = config.version == Version::QMux02;
		Params {
			tp,
			max_record_size: config.max_record_size,
			protocols: config.protocols.clone(),
		}
	}

	/// Serialize the next batch of frames
	fn fill(&mut self, now: Instant) -> Option<(Bytes, Sent)> {
		if matches!(self.end, End::Closed(_)) {
			return None;
		}
		let budget = self.budget();
		let mut buf = std::mem::take(&mut self.out);
		// Reuses the allocation in place once every record split from it was dropped.
		buf.reserve(budget);
		let sent = self.fill_into(&mut buf, budget, now);
		let record = sent.map(|sent| (buf.split().freeze(), sent));
		self.out = buf;
		record
	}

	/// Serialize the next batch of frames into the empty `buf`, returning what it carries, or
	/// `None` if it wrote nothing
	fn fill_into(&mut self, buf: &mut BytesMut, budget: usize, now: Instant) -> Option<Sent> {
		// The transport parameters go first
		if !self.params_sent {
			let mut blob = Vec::new();
			self.local_params().encode(&mut blob);
			self.params_sent = true;
			// Only a very long protocol list overflows a record, which no peer would accept
			if wire::transport_parameters_size(&blob) > budget {
				self.lost(ConnectionError::TransportError(TransportError::INTERNAL_ERROR(
					"transport parameters exceed one record",
				)));
				return None;
			}
			wire::encode_transport_parameters(buf, &blob);
		}

		if let End::Closing { error, frame } = &mut self.end {
			let room = budget.saturating_sub(buf.len());
			if frame.is_some() && !buf.is_empty() && room < Close::SIZE_BOUND {
				// The transport parameters left no room, so the close goes in the next record
				self.timer.on_send(now);
				return Some(Default::default());
			}
			// Write the close frame, if any, and go quiet
			if let Some(close) = frame.take() {
				close.encode(buf, room);
			}
			self.end = End::Closed(error.clone());
			if buf.is_empty() {
				return None;
			}
			self.timer.on_send(now);
			return Some(Default::default());
		}

		// A ping that does not fit behind the transport parameters waits for the next record
		if let Some(seq) = self.ping_response
			&& buf.len() + wire::PING_SIZE_BOUND <= budget
		{
			wire::encode_ping(buf, true, seq);
			self.ping_response = None;
		}
		if self.ping_request && buf.len() + wire::PING_SIZE_BOUND <= budget {
			let seq = VarInt::from_u64(self.next_ping).expect("QX_PING sequence overflow");
			wire::encode_ping(buf, false, seq);
			self.timer.ping_sent(self.next_ping, now);
			self.next_ping += 1;
			self.ping_request = false;
		}

		let mut written = ThinRetransmits::default();
		self.streams
			.write_control_frames(buf, &mut self.pending, &mut written, &mut self.stats, budget);
		let (resets, stops) = written
			.get()
			.map(|written| {
				(
					written.reset_stream.iter().map(|(&id, &size)| (id, size)).collect(),
					written.stop_sending.iter().map(|frame| frame.id).collect(),
				)
			})
			.unwrap_or_default();

		// Stream data and datagrams last, so a STREAM frame without a Length field runs to the
		// end of the record
		let mut streams = frame::StreamMetaVec::new();
		self.streams
			.write_frames(buf, 0..budget, self.config.send_fairness, &mut streams);

		if buf.is_empty() {
			return None;
		}
		self.timer.on_send(now);
		Some(Sent { streams, resets, stops })
	}

	/// Queue a draft-00 batch one frame per message, each STREAM frame with its Length field, the
	/// `batch`'s resets and stops acknowledged with its last frame
	fn split(&mut self, mut buf: Bytes, batch: Sent) {
		let first = self.queued.len();
		while !buf.is_empty() {
			let before = buf.clone();
			let ty = before[0];
			let frame = wire::next_frame(&mut buf)
				.expect("serialized a valid frame")
				.expect("not empty");
			let len = before.len() - buf.len();
			let stream = match frame {
				wire::Frame::Quic(frame::Frame::Stream(stream)) | wire::Frame::Continue(stream) => stream,
				_ => {
					self.queued.push_back((before.slice(..len), Sent::default()));
					continue;
				}
			};
			let meta = frame::StreamMeta {
				id: stream.id,
				offsets: stream.offset..stream.offset + stream.data.len() as u64,
				fin: stream.fin,
			};
			let frame = match ty & 0x02 != 0 {
				true => before.slice(..len),
				false => {
					let mut frame = Vec::with_capacity(len + 2);
					meta.encode(true, &mut frame);
					frame.extend_from_slice(&stream.data);
					frame.into()
				}
			};
			let sent = Sent {
				streams: std::iter::once(meta).collect(),
				..Default::default()
			};
			self.queued.push_back((frame, sent));
		}
		if self.queued.len() > first
			&& let Some((_, last)) = self.queued.back_mut()
		{
			last.resets = batch.resets;
			last.stops = batch.stops;
		}
	}

	fn process(&mut self, mut payload: Bytes, now: Instant) -> Result<(), TransportError> {
		let size = payload.len();
		let (limit, oversized) = match self.config.version.uses_records() {
			true => (
				self.config.max_record_size.into_inner(),
				"record exceeds max_record_size",
			),
			false => (MAX_FRAME_SIZE as u64, "frame exceeds max_frame_size"),
		};
		if size as u64 > limit {
			return Err(TransportError::FRAME_ENCODING_ERROR(oversized));
		}

		let mut frames = 0;
		loop {
			let before = payload.len();
			let Some(frame) = wire::next_frame(&mut payload)? else {
				break;
			};
			let frame_len = before - payload.len();
			// A PADDING run decodes as one frame but is a frame per byte on the wire
			frames += match frame {
				wire::Frame::Quic(frame::Frame::Padding) => frame_len,
				_ => 1,
			};
			if frames > 1 && !self.config.version.uses_records() {
				return Err(TransportError::FRAME_ENCODING_ERROR(
					"draft-00 message carries more than one frame",
				));
			}
			self.on_frame(frame, frame_len, now)?;
			if self.is_closed() {
				// The peer closed; ignore the rest
				return Ok(());
			}
		}
		if frames == 0 {
			return Err(TransportError::FRAME_ENCODING_ERROR("record carries no frames"));
		}
		self.streams.queue_max_stream_id(&mut self.pending);
		Ok(())
	}

	/// End the connection over a violation, telling the peer with a CONNECTION_CLOSE, unless it
	/// already ended
	fn fail(&mut self, err: TransportError) {
		if self.is_closed() {
			return;
		}
		debug!(%err, "qmux protocol error");
		let frame = Close::from(err.clone());
		self.terminate(ConnectionError::TransportError(err), Some(frame));
	}

	fn on_frame(&mut self, frame: wire::Frame, frame_len: usize, now: Instant) -> Result<(), TransportError> {
		let params = matches!(frame, wire::Frame::TransportParameters(_));
		let padding = matches!(frame, wire::Frame::Quic(frame::Frame::Padding));
		if params && self.peer.is_some() {
			return Err(TransportError::PROTOCOL_VIOLATION("duplicate QX_TRANSPORT_PARAMETERS"));
		}
		// Draft-02 requires the parameters first
		if self.config.version == Version::QMux02 && !params && !padding && self.peer.is_none() {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"first frame was not QX_TRANSPORT_PARAMETERS",
			));
		}

		let frame = match frame {
			wire::Frame::TransportParameters(blob) => return self.on_params(blob, now),
			wire::Frame::PingRequest(_) | wire::Frame::PingResponse(_) if !self.config.version.uses_records() => {
				return Err(TransportError::FRAME_ENCODING_ERROR("QX_PING on draft-00"));
			}
			wire::Frame::PingRequest(seq) => {
				let strict = self.config.version == Version::QMux02;
				if strict
					&& self
						.greatest_ping_received
						.is_some_and(|greatest| seq.into_inner() <= greatest)
				{
					return Err(TransportError::PROTOCOL_VIOLATION(
						"QX_PING sequence number did not increase",
					));
				}
				self.greatest_ping_received = Some(seq.into_inner());
				self.ping_response = self.ping_response.max(Some(seq));
				return Ok(());
			}
			wire::Frame::PingResponse(seq) => {
				if self.config.version == Version::QMux02 && seq.into_inner() >= self.next_ping {
					return Err(TransportError::PROTOCOL_VIOLATION(
						"QX_PING response to a request never sent",
					));
				}
				self.timer.pong(seq.into_inner(), now);
				return Ok(());
			}
			wire::Frame::Continue(mut stream) => {
				if let Some(offset) = self.streams.rx_offset(stream.id) {
					stream.offset = offset;
				}
				return self.on_stream(stream);
			}
			wire::Frame::Quic(frame) => frame,
		};

		match frame {
			frame::Frame::Padding => {}
			frame::Frame::Stream(stream) => {
				// The transport is ordered, so a gap can only be a peer bug
				if self
					.streams
					.rx_offset(stream.id)
					.is_some_and(|expected| stream.offset != expected)
				{
					return Err(TransportError::PROTOCOL_VIOLATION("stream data out of order"));
				}
				self.on_stream(stream)?;
			}
			frame::Frame::ResetStream(reset) => {
				if reset.reliable_size.is_some() && self.config.version != Version::QMux02 {
					let mut err = TransportError::FRAME_ENCODING_ERROR("unsupported RESET_STREAM_AT");
					err.frame = Some(frame::FrameType::RESET_STREAM_AT);
					return Err(err);
				}
				if self.streams.received_reset(reset, &mut self.pending)? {
					self.pending.max_data = true;
				}
			}
			frame::Frame::StopSending(frame::StopSending { id, error_code }) => {
				if let Some(reliable_size) = self.streams.received_stop_sending(id, error_code, &mut self.pending)? {
					self.pending.reset_stream.insert(id, reliable_size);
				}
			}
			frame::Frame::MaxData(max) => self.streams.received_max_data(max),
			frame::Frame::MaxStreamData { id, offset } => {
				self.streams.received_max_stream_data(id, offset, &mut self.pending)?;
			}
			frame::Frame::MaxStreams { dir, count } => {
				self.streams.received_max_streams(dir, count)?;
			}
			frame::Frame::DataBlocked { offset } => {
				trace!(offset, "peer is blocked at the connection level");
			}
			frame::Frame::StreamDataBlocked { id, offset } => {
				self.streams.validate_receive_id(id)?;
				trace!(stream = %id, offset, "peer is blocked at the stream level");
			}
			frame::Frame::StreamsBlocked { dir, limit } => {
				if limit > MAX_STREAM_COUNT {
					return Err(TransportError::FRAME_ENCODING_ERROR("unrepresentable stream limit"));
				}
				trace!(%dir, limit, "peer is blocked opening streams");
			}
			frame::Frame::Close(Close::Application(close)) => {
				self.lost(ConnectionError::ApplicationClosed(close));
			}
			frame::Frame::Close(Close::Connection(close)) => {
				self.lost(ConnectionError::ConnectionClosed(close));
			}
			frame::Frame::Datagram(datagram) => {
				let Some(max) = self.config.max_datagram_frame_size else {
					return Err(TransportError::PROTOCOL_VIOLATION("unexpected DATAGRAM frame"));
				};
				// The limit is on the frame as encoded, with or without its Length field
				if frame_len as u64 > max.into_inner() {
					return Err(TransportError::PROTOCOL_VIOLATION("oversized datagram"));
				}
				if self
					.datagrams
					.received(&datagram.data, self.config.datagram_receive_buffer_size)
				{
					self.streams.waits.wake_datagram();
				}
			}
			// ACK, PING, CRYPTO, NEW_TOKEN, connection ID and path management, ACK_FREQUENCY,
			// IMMEDIATE_ACK, and HANDSHAKE_DONE have no place on a reliable transport
			frame => {
				let mut err = TransportError::FRAME_ENCODING_ERROR("frame prohibited in QMux");
				err.frame = Some(frame.ty());
				return Err(err);
			}
		}
		Ok(())
	}

	fn on_stream(&mut self, stream: frame::Stream) -> Result<(), TransportError> {
		if self.streams.received(stream, &mut self.pending)? {
			self.pending.max_data = true;
		}
		Ok(())
	}

	fn on_params(&mut self, blob: Bytes, now: Instant) -> Result<(), TransportError> {
		let mut peer = Params::decode(!self.side, self.config.version, blob)?;
		self.protocol = match (&self.config.protocols, &peer.protocols) {
			(Some(ours), theirs) => {
				let theirs = theirs.as_deref().unwrap_or_default();
				// The server's preference wins, as with ALPN
				let (server, client) = match self.side {
					Side::Server => (ours.as_slice(), theirs),
					Side::Client => (theirs, ours.as_slice()),
				};
				let agreed = server.iter().find(|p| client.contains(p)).cloned();
				// As with ALPN, asking for a protocol and agreeing on none fails the handshake
				if agreed.is_none() {
					return Err(TransportError::TRANSPORT_PARAMETER_ERROR(
						"no common application protocol",
					));
				}
				agreed
			}
			(None, Some(_)) => {
				return Err(TransportError::TRANSPORT_PARAMETER_ERROR(
					"unexpected application_protocols",
				));
			}
			(None, None) => None,
		};
		// RESET_STREAM_AT is a draft-02 extension
		peer.tp.reset_stream_at &= self.config.version == Version::QMux02;
		self.streams.set_params(&peer.tp);

		let idle = match self.config.version.uses_records() {
			true => super::negotiate_max_idle_timeout(
				self.config
					.idle_timeout
					.map(|timeout| VarInt::from_u64(timeout.as_millis() as u64).unwrap_or(VarInt::MAX)),
				Some(peer.tp.max_idle_timeout),
			),
			false => None,
		};
		let probing = self.config.version.uses_records();
		self.timer
			.established(idle, self.config.idle_timeout, self.config.rtt_interval, probing, now);
		self.peer = Some(peer);
		self.streams.waits.connected();
		Ok(())
	}

	/// End the connection with `reason` without a close frame, unless it already ended
	fn lost(&mut self, reason: ConnectionError) {
		self.terminate(reason, None);
	}

	/// End the connection with `error`, writing `frame` if any, unless it already ended: the
	/// first close wins
	fn terminate(&mut self, error: ConnectionError, frame: Option<Close>) {
		if self.is_closed() {
			return;
		}
		self.streams.observations = None;
		self.streams.waits.lose(error.clone());
		self.end = End::Closing { error, frame };
	}
}

impl std::fmt::Debug for Connection {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Connection")
			.field("side", &self.side)
			.field("version", &self.config.version)
			.field("established", &self.peer.is_some())
			.field("error", &self.error())
			.finish_non_exhaustive()
	}
}

/// Datagrams on a QMux connection, which the transport delivers reliably and in order
pub struct Datagrams<'a> {
	conn: &'a mut Connection,
}

impl Datagrams<'_> {
	/// Queue a datagram scheduled by `options`, like one of its group's streams
	///
	/// Sending never blocks: while queued datagrams overflow
	/// [`Config::datagram_send_buffer_size`], the oldest of the lowest-priority group is
	/// dropped. Fails with [`datagram::Error::ConnectionLost`] once the connection ended, even
	/// while its close is still being written.
	///
	/// # Panics
	/// - when `options.group` was opened on another connection
	pub fn send(&mut self, data: impl Buf, options: send::Options<'_>) -> Result<(), datagram::Error> {
		if self.conn.is_closed() {
			return Err(datagram::Error::ConnectionLost);
		}
		if self.conn.config.max_datagram_frame_size.is_none() {
			return Err(datagram::Error::Unsupported);
		}
		let max = self.max_size().ok_or(datagram::Error::Unsupported)?;
		let budget = self.conn.config.datagram_send_buffer_size;
		// Checked before taking the payload, which copies whatever is not already `Bytes`.
		let len = data.remaining();
		if len > max || OutgoingDatagram::frame_size(len) > budget {
			return Err(datagram::Error::TooLarge);
		}
		let datagram = OutgoingDatagram::new(data);
		if !self.conn.streams.queue_datagram(datagram, options, budget) {
			trace!("dropping outgoing datagram");
		}
		Ok(())
	}

	/// The largest payload [`Self::send`] takes, or `None` when either side refuses datagrams
	/// or the peer's parameters have not arrived
	pub fn max_size(&self) -> Option<usize> {
		let peer = self.conn.peer.as_ref()?.tp.max_datagram_frame_size?;
		self.conn.config.max_datagram_frame_size?;
		let frame = peer.into_inner().min(self.conn.budget() as u64);
		Datagram::max_payload(frame).map(|payload| payload as usize)
	}

	/// Receive the next datagram, if one arrived
	pub(crate) fn recv(&mut self) -> Option<Bytes> {
		self.conn.datagrams.recv()
	}

	/// Receive the next datagram, or wait for one to arrive
	///
	/// Datagrams that arrived stay receivable after the connection ends, and only then does
	/// this fail. Use `&kio::Waiter::noop()` to poll without waiting.
	pub fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes, ConnectionError>> {
		if let Some(datagram) = self.recv() {
			return Poll::Ready(Ok(datagram));
		}
		let waits = &mut self.conn.streams.waits;
		if let Some(err) = waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		waits.register_datagram(waiter);
		Poll::Pending
	}

	/// Wait until a datagram sent with `options` would find little queued ahead of it
	///
	/// Ready while the datagrams of its group, or the ungrouped ones, hold less than one
	/// transmit of a QUIC connection carries at most, since the transport paces what it takes.
	/// Other groups do not count, however much they queue, so none holds up another here.
	/// Pending registers `waiter` until enough of them were sent or dropped.
	///
	/// [`send`](Self::send) takes a datagram either way. This is for a sender with a queue of
	/// its own, which chooses there what to send next and what to drop. Fails once the
	/// connection is lost. Use `&kio::Waiter::noop()` to poll without waiting.
	///
	/// # Panics
	/// - when `options.group` was opened on another connection
	pub fn poll_ready(
		&mut self,
		waiter: &kio::Waiter,
		options: send::Options<'_>,
	) -> Poll<Result<(), ConnectionError>> {
		let streams = &mut self.conn.streams;
		if let Some(err) = streams.waits.lost() {
			return Poll::Ready(Err(err.clone()));
		}
		let limit = datagram::ready_limit(None, self.conn.config.datagram_send_buffer_size);
		streams.poll_datagram_room(waiter, options, limit).map(Ok)
	}
}
