//! Connection statistics

use crate::{Dir, Duration, frame::Frame};

/// Statistics about UDP datagrams transmitted or received on a connection
///
/// All QUIC packets are carried by UDP datagrams. Hence, these statistics cover all traffic on a connection.
#[derive(Default, Debug, Copy, Clone)]
#[non_exhaustive]
pub struct UdpStats {
	/// The amount of UDP datagrams observed
	pub datagrams: u64,
	/// The total amount of bytes which have been transferred inside UDP datagrams
	pub bytes: u64,
	/// The amount of I/O operations executed
	///
	/// Can be less than `datagrams` when GSO, GRO, and/or batched system calls are in use.
	pub ios: u64,
}

impl UdpStats {
	pub(crate) fn on_sent(&mut self, datagrams: u64, bytes: usize) {
		self.datagrams += datagrams;
		self.bytes += bytes as u64;
		self.ios += 1;
	}
}

// Keep the common counters and their public snapshot in sync. Only the many-path route
// stores the five additional counters, even though every snapshot reports them.
macro_rules! frame_counters {
	($($field:ident: $ty:ty,)*) => {
		#[derive(Debug, Default, Copy, Clone)]
		pub(super) struct FrameCounters {
			$(pub(super) $field: $ty,)*
		}

		/// Number of frames transmitted or received of each frame type.
		///
		/// PATH_ACK and the path connection ID frames count with their RFC 9000 equivalents.
		/// The five multipath-only counters are zero unless multipath was negotiated.
		#[derive(Default, Copy, Clone)]
		#[non_exhaustive]
		#[expect(missing_docs, reason = "one counter per frame type")]
		pub struct FrameStats {
			$(pub $field: $ty,)*
			pub path_abandon: u64,
			pub path_status: u64,
			pub max_path_id: u64,
			pub paths_blocked: u64,
			pub path_cids_blocked: u64,
		}

		impl FrameCounters {
			pub(super) fn snapshot(self, paths: super::multipath::PathFrameStats) -> FrameStats {
				FrameStats {
					$($field: self.$field,)*
					path_abandon: paths.path_abandon,
					path_status: paths.path_status,
					max_path_id: paths.max_path_id,
					paths_blocked: paths.paths_blocked,
					path_cids_blocked: paths.path_cids_blocked,
				}
			}
		}
	};
}

frame_counters! {
	acks: u64,
	ack_frequency: u64,
	crypto: u64,
	connection_close: u64,
	data_blocked: u64,
	datagram: u64,
	handshake_done: u8,
	immediate_ack: u64,
	max_data: u64,
	max_stream_data: u64,
	max_streams_bidi: u64,
	max_streams_uni: u64,
	new_connection_id: u64,
	new_token: u64,
	observed_address: u64,
	path_challenge: u64,
	path_response: u64,
	ping: u64,
	reset_stream: u64,
	retire_connection_id: u64,
	stream_data_blocked: u64,
	streams_blocked_bidi: u64,
	streams_blocked_uni: u64,
	stop_sending: u64,
	stream: u64,
}

impl FrameCounters {
	pub(crate) fn record(&mut self, frame: &Frame) {
		match frame {
			Frame::Padding => {}
			Frame::Ping => self.ping += 1,
			Frame::Ack(_) | Frame::PathAck(_) => self.acks += 1,
			Frame::ResetStream(_) => self.reset_stream += 1,
			Frame::StopSending(_) => self.stop_sending += 1,
			Frame::Crypto(_) => self.crypto += 1,
			Frame::Datagram(_) => self.datagram += 1,
			Frame::NewToken(_) => self.new_token += 1,
			Frame::ObservedAddress(_) => self.observed_address += 1,
			Frame::MaxData(_) => self.max_data += 1,
			Frame::MaxStreamData { .. } => self.max_stream_data += 1,
			Frame::MaxStreams { dir, .. } => {
				if *dir == Dir::Bi {
					self.max_streams_bidi += 1;
				} else {
					self.max_streams_uni += 1;
				}
			}
			Frame::DataBlocked { .. } => self.data_blocked += 1,
			Frame::Stream(_) => self.stream += 1,
			Frame::StreamDataBlocked { .. } => self.stream_data_blocked += 1,
			Frame::StreamsBlocked { dir, .. } => {
				if *dir == Dir::Bi {
					self.streams_blocked_bidi += 1;
				} else {
					self.streams_blocked_uni += 1;
				}
			}
			Frame::NewConnectionId(_) => self.new_connection_id += 1,
			Frame::RetireConnectionId(_) => self.retire_connection_id += 1,
			Frame::PathChallenge(_) => self.path_challenge += 1,
			Frame::PathResponse(_) => self.path_response += 1,
			Frame::Close(_) => self.connection_close += 1,
			Frame::AckFrequency(_) => self.ack_frequency += 1,
			Frame::ImmediateAck => self.immediate_ack += 1,
			Frame::HandshakeDone => self.handshake_done = self.handshake_done.saturating_add(1),
			// Counted separately in ManyState::frame_tx and frame_rx.
			Frame::PathAbandon(_)
			| Frame::PathStatus(_)
			| Frame::MaxPathId(_)
			| Frame::PathsBlocked(_)
			| Frame::PathCidsBlocked { .. } => {}
		}
	}
}

impl std::fmt::Debug for FrameStats {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("FrameStats")
			.field("ACK", &self.acks)
			.field("ACK_FREQUENCY", &self.ack_frequency)
			.field("OBSERVED_ADDRESS", &self.observed_address)
			.field("CONNECTION_CLOSE", &self.connection_close)
			.field("CRYPTO", &self.crypto)
			.field("DATA_BLOCKED", &self.data_blocked)
			.field("DATAGRAM", &self.datagram)
			.field("HANDSHAKE_DONE", &self.handshake_done)
			.field("IMMEDIATE_ACK", &self.immediate_ack)
			.field("MAX_DATA", &self.max_data)
			.field("MAX_PATH_ID", &self.max_path_id)
			.field("MAX_STREAM_DATA", &self.max_stream_data)
			.field("MAX_STREAMS_BIDI", &self.max_streams_bidi)
			.field("MAX_STREAMS_UNI", &self.max_streams_uni)
			.field("NEW_CONNECTION_ID", &self.new_connection_id)
			.field("NEW_TOKEN", &self.new_token)
			.field("PATH_ABANDON", &self.path_abandon)
			.field("PATH_CHALLENGE", &self.path_challenge)
			.field("PATH_CIDS_BLOCKED", &self.path_cids_blocked)
			.field("PATH_RESPONSE", &self.path_response)
			.field("PATH_STATUS", &self.path_status)
			.field("PATHS_BLOCKED", &self.paths_blocked)
			.field("PING", &self.ping)
			.field("RESET_STREAM", &self.reset_stream)
			.field("RETIRE_CONNECTION_ID", &self.retire_connection_id)
			.field("STREAM_DATA_BLOCKED", &self.stream_data_blocked)
			.field("STREAMS_BLOCKED_BIDI", &self.streams_blocked_bidi)
			.field("STREAMS_BLOCKED_UNI", &self.streams_blocked_uni)
			.field("STOP_SENDING", &self.stop_sending)
			.field("STREAM", &self.stream)
			.finish()
	}
}

/// Statistics related to a transmission path
#[derive(Debug, Default, Copy, Clone)]
#[non_exhaustive]
pub struct PathStats {
	/// Current best estimate of this connection's latency (round-trip-time)
	pub rtt: Duration,
	/// Minimum RTT seen on this path, ignoring ack delay
	pub min_rtt: Duration,
	/// Current congestion window of the connection
	pub cwnd: u64,
	/// Congestion controller's estimate of sustainable path bandwidth, in bytes per second
	///
	/// `None` when the congestion controller does not provide an estimate.
	pub bandwidth_estimate: Option<u64>,
	/// Congestion events on the connection
	pub congestion_events: u64,
	/// Spurious congestion events on the connection
	pub spurious_congestion_events: u64,
	/// The amount of packets lost on this path
	pub lost_packets: u64,
	/// The amount of bytes lost on this path
	pub lost_bytes: u64,
	/// The amount of packets sent on this path
	pub sent_packets: u64,
	/// The amount of PLPMTUD probe packets sent on this path (also counted by `sent_packets`)
	pub sent_plpmtud_probes: u64,
	/// The amount of PLPMTUD probe packets lost on this path (ignored by `lost_packets` and
	/// `lost_bytes`)
	pub lost_plpmtud_probes: u64,
	/// The amount of packets sent on this path that resend in-flight stream data to probe for
	/// bandwidth (also counted by `sent_packets`); see
	/// [`Connection::set_probe_target`](crate::connection::Connection::set_probe_target)
	pub sent_bandwidth_probes: u64,
	/// The bytes of those packets, which carry no new data
	pub sent_bandwidth_probe_bytes: u64,
	/// The number of times a black hole was detected in the path
	pub black_holes_detected: u64,
	/// Time data ready to send waited on a full congestion window
	///
	/// A wait ends once the window has room or the pacer's deadline passes, even if no transmit
	/// follows. Time accrues as the connection is driven (receiving, timers, transmitting), so a
	/// wait in progress counts up to the latest of those.
	pub cwnd_blocked: Duration,
	/// Time data ready to send waited on the pacer, which spreads sends at the congestion
	/// controller's rate; accrues like `cwnd_blocked`
	pub pacing_blocked: Duration,
	/// Largest UDP payload size the path currently supports
	pub current_mtu: u16,
}

impl PathStats {
	/// Take the RTT, window, estimate, and MTU of the 4-tuple `data` a path runs on now
	pub(super) fn set_gauges(&mut self, data: &super::PathData) {
		self.rtt = data.rtt.get();
		self.min_rtt = data.rtt.min();
		self.cwnd = data.congestion.window();
		self.bandwidth_estimate = data.congestion.metrics().bandwidth_estimate;
		self.current_mtu = data.mtud.current_mtu();
	}

	/// Add `other`'s counters to these, leaving the RTT, window, estimate, and MTU
	pub(crate) fn add_counters(&mut self, other: &Self) {
		// Named in full, so a counter added later cannot be left out of the sum unnoticed
		let Self {
			rtt: _,
			min_rtt: _,
			cwnd: _,
			bandwidth_estimate: _,
			congestion_events,
			spurious_congestion_events,
			lost_packets,
			lost_bytes,
			sent_packets,
			sent_plpmtud_probes,
			lost_plpmtud_probes,
			sent_bandwidth_probes,
			sent_bandwidth_probe_bytes,
			black_holes_detected,
			cwnd_blocked,
			pacing_blocked,
			current_mtu: _,
		} = *other;
		self.congestion_events += congestion_events;
		self.spurious_congestion_events += spurious_congestion_events;
		self.lost_packets += lost_packets;
		self.lost_bytes += lost_bytes;
		self.sent_packets += sent_packets;
		self.sent_plpmtud_probes += sent_plpmtud_probes;
		self.lost_plpmtud_probes += lost_plpmtud_probes;
		self.sent_bandwidth_probes += sent_bandwidth_probes;
		self.sent_bandwidth_probe_bytes += sent_bandwidth_probe_bytes;
		self.black_holes_detected += black_holes_detected;
		self.cwnd_blocked += cwnd_blocked;
		self.pacing_blocked += pacing_blocked;
	}
}

/// The counters a connection keeps itself, which [`Stats`] reports beside its paths' and its
/// streams'
#[derive(Debug, Default, Copy, Clone)]
pub(super) struct Counters {
	pub(super) udp_tx: UdpStats,
	pub(super) udp_rx: UdpStats,
	pub(super) frame_tx: FrameCounters,
	pub(super) frame_rx: FrameCounters,
}

/// Connection statistics
#[derive(Debug, Default, Copy, Clone)]
#[non_exhaustive]
pub struct Stats {
	/// Statistics about UDP datagrams transmitted on a connection
	pub udp_tx: UdpStats,
	/// Statistics about UDP datagrams received on a connection
	pub udp_rx: UdpStats,
	/// Statistics about frames transmitted on a connection
	pub frame_tx: FrameStats,
	/// Statistics about frames received on a connection
	pub frame_rx: FrameStats,
	/// The paths' statistics: every path's counters summed, those of paths a multipath connection
	/// has since freed included, with the RTT, window, bandwidth estimate, and MTU of the path
	/// carrying data. For one path, see [`Connection::path_stats`](super::Connection::path_stats).
	pub path: PathStats,
	/// The data path's 60-second minimum, distinct from the recovery minimum in [`PathStats`].
	pub min_rtt: Option<Duration>,
	/// Connection-level receive flow control
	pub credit: CreditStats,
	/// Connection-level send flow control
	pub send_credit: SendCreditStats,
}

/// Connection-level receive flow control, from the receiver's side
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CreditStats {
	/// Bytes leased with [`recv::Stream::poll_lease()`](crate::recv::Stream::poll_lease) and not consumed yet,
	/// which keep their credit
	pub leased: u64,
	/// Bytes the peer may still send before it needs more credit, including credit not yet
	/// advertised
	pub available: u64,
	/// Streams evicted so far because incomplete leases filled the window; see
	/// [`recv::Stream::poll_lease()`](crate::recv::Stream::poll_lease)
	pub evicted: u64,
	/// The most credit the peer has had spent at once, leased or not yet read: how close the
	/// connection came to filling its receive window
	pub peak_spent: u64,
	/// How long the peer had the whole window spent while eviction was held off
	pub held: HeldStats,
}

/// Time the receive window stayed spent, the peer out of credit, while eviction waited, by what
/// it waited on; see [`recv::Stream::poll_lease()`](crate::recv::Stream::poll_lease)
///
/// Time accrues as the connection is driven (receiving, timers, transmitting), so a hold in
/// progress counts up to the latest of those.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct HeldStats {
	/// A reader had data it had not looked at yet, waited behind a gap, or had a lease out, as a
	/// dropped lease leaves its stream until stopped
	pub readers: Duration,
	/// An evicted reader had not stopped its stream, keeping the credit of bytes it took
	pub evicted: Duration,
}

/// Connection-level send flow control: how long writers waited on the peer's credit
///
/// An episode starts when a write blocks with every byte the peer's `MAX_DATA` allows already
/// sent, and ends once the peer raises it, no writer waits, or the connection closes. A write
/// held only by the local send window is not one. Time accrues as the connection is driven
/// (receiving, timers, transmitting), so a wait in progress counts up to the latest of those.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SendCreditStats {
	/// Episodes so far, the one in progress included
	pub stalls: u64,
	/// Time spent blocked across them
	pub stalled: Duration,
}
