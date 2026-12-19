use std::collections::VecDeque;

use super::paths::PathData;
use crate::Duration;
use crate::frame::AckFrequency;
use crate::path::Id as PathId;
use crate::transport_parameters::TransportParameters;
use crate::{TIMER_GRANULARITY, TransportError, VarInt, transport::ack_frequency};

/// What an ACK_FREQUENCY frame asks of the peer
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Request {
	pub(super) ack_eliciting_threshold: u64,
	pub(super) max_ack_delay: Duration,
	pub(super) reordering_threshold: u64,
}

impl Request {
	/// Keep the controller's offload budget in step with the peer's ACK policy.
	pub(super) fn apply(self, path: &mut PathData) {
		path.congestion
			.on_ack_frequency_update(self.ack_eliciting_threshold, self.max_ack_delay);
	}
}

/// The most recent request outlives its packet, even after acknowledgement or loss.
struct Latest {
	sequence: VarInt,
	request: Request,
}

/// State associated to ACK frequency
pub(super) struct AckFrequencyState {
	//
	// Sending ACK_FREQUENCY frames
	//
	/// The packet (by path and number) carrying each frame sent after the newest one acknowledged
	/// and not declared lost, with its sequence number and requested `max_ack_delay`, oldest first
	///
	/// Only packets in flight hold one, so the congestion windows bound it.
	in_flight: VecDeque<(PathId, u64, u64, Duration)>,
	/// The longest delay requested by a frame declared lost after the newest one acknowledged,
	/// with the newest such frame's sequence number
	///
	/// The peer may have received it, so it binds until a later frame is acknowledged.
	lost: Option<(u64, Duration)>,
	/// Only senders that leave initial discovery need to remember a request.
	latest: Option<Box<Latest>>,
	pub(super) peer_max_ack_delay: Duration,

	//
	// Receiving ACK_FREQUENCY frames
	//
	last_ack_frequency_frame: Option<u64>,
	pub(super) max_ack_delay: Duration,
}

impl AckFrequencyState {
	/// Assume the peer delays by `peer_max_ack_delay`, RFC 9000's default until its transport
	/// parameters say otherwise, and delay local ACKs by `max_ack_delay`, which this side
	/// advertises
	pub(super) fn new(peer_max_ack_delay: Duration, max_ack_delay: Duration) -> Self {
		Self {
			in_flight: VecDeque::new(),
			lost: None,
			latest: None,
			peer_max_ack_delay,

			last_ack_frequency_frame: None,
			max_ack_delay,
		}
	}

	/// A new controller inherits the last request even when hysteresis suppresses an update.
	pub(super) fn sync_controller(&self, path: &mut PathData) {
		if let Some(latest) = &self.latest {
			latest.request.apply(path);
		}
	}

	/// Returns the `max_ack_delay` that should be requested of the peer when sending an
	/// ACK_FREQUENCY frame
	pub(super) fn candidate_max_ack_delay(
		&self,
		rtt: Duration,
		config: &ack_frequency::Config,
		peer_params: &TransportParameters,
	) -> Duration {
		let min_ack_delay = Duration::from_micros(peer_params.min_ack_delay.map_or(0, |x| x.into()));

		// Use the peer's max_ack_delay transport parameter if no custom max_ack_delay was provided
		// in the config, rather than the delay last requested, which would only ever shrink. A
		// configured one is capped below the protocol limit, which the peer's own `max_ack_delay`
		// and `min_ack_delay` transport parameters were already validated against.
		let candidate = config
			.max_ack_delay
			.map_or(Duration::from_millis(peer_params.max_ack_delay.into_inner()), |delay| {
				Ord::min(delay, MAX_ACK_DELAY_LIMIT - Duration::from_micros(1))
			});

		// Must be no smaller than the `min_ack_delay` advertised by the peer
		Ord::max(
			// Should be less than the RTT (itself at least `MIN_AUTOMATIC_ACK_DELAY`)
			Ord::min(candidate, Ord::max(rtt, MIN_AUTOMATIC_ACK_DELAY)),
			min_ack_delay,
		)
	}

	/// Returns the `max_ack_delay` for the purposes of calculating the PTO
	///
	/// This `max_ack_delay` is defined as the maximum of the peer's current `max_ack_delay` and all
	/// unacknowledged `max_ack_delay`s (i.e. proposed values that the peer might already use).
	pub(super) fn max_ack_delay_for_pto(&self) -> Duration {
		self.in_flight
			.iter()
			.map(|&(_, _, _, delay)| delay)
			.chain(self.lost.map(|(_, delay)| delay))
			.fold(self.peer_max_ack_delay, Ord::max)
	}

	/// What to ask of the peer now, given the path the frame leaves on, or `None` to leave it on
	/// RFC 9000's defaults
	///
	/// Unless a test pins the request, target roughly four ACKs per congestion window
	/// (draft-ietf-quic-ack-frequency-14 section 8). A small window keeps the peer's default
	/// until the first request, then targets 2. A threshold of 1 would make quicly ACK every
	/// packet. Match the path's packet threshold so a gap elicits feedback at loss detection.
	pub(super) fn request(
		&self,
		path: &PathData,
		config: Option<&ack_frequency::Config>,
		peer_params: &TransportParameters,
	) -> Option<Request> {
		let rtt = path.rtt.get();
		let reordering = u64::from(path.reordering);
		if let Some(config) = config {
			return Some(Request {
				ack_eliciting_threshold: config.ack_eliciting_threshold.into_inner(),
				max_ack_delay: self.candidate_max_ack_delay(rtt, config, peer_params),
				// 0 asks the peer to ignore reordering, which a path's packet threshold never raises
				reordering_threshold: match config.reordering_threshold.into_inner() {
					0 => 0,
					configured => configured.max(reordering),
				},
			});
		}
		// Keep dense feedback during initial discovery. Once the peer has a request,
		// even a fresh controller after migration adapts the policy it inherited.
		if self.latest.is_none() && path.congestion.needs_dense_acks() {
			return None;
		}
		let ack_eliciting_threshold = match path.congestion.window() / (4 * u64::from(path.mtud.current_mtu())) {
			packets @ 2.. => packets.min(MAX_THRESHOLD),
			_ => self.latest.as_ref().map(|_| 2)?,
		};
		Some(Request {
			ack_eliciting_threshold,
			max_ack_delay: adaptive_max_ack_delay(rtt, peer_params),
			reordering_threshold: reordering,
		})
	}

	/// Whether to send the peer a new [`Self::request`]
	///
	/// An adaptive request changes with hysteresis, so the peer is not sent a frame every round
	/// trip: the threshold must move by 2, or the delay by more than
	/// [`MAX_DELAY_ERROR`]. Any change of the Reordering Threshold is sent.
	pub(super) fn should_send_ack_frequency(
		&self,
		pending: bool,
		path: &PathData,
		config: Option<&ack_frequency::Config>,
		peer_params: &TransportParameters,
	) -> bool {
		// A lost frame already queued its retransmission. Before the first send,
		// a change of data path can put a queued request back behind the dense ACK gate.
		if pending && self.latest.is_some() {
			return true;
		}
		let Some(desired) = self.request(path, config, peer_params) else {
			return false;
		};
		let Some(latest) = &self.latest else {
			return true;
		};
		let current = latest.request;
		let (from, to) = (current.ack_eliciting_threshold, desired.ack_eliciting_threshold);
		let error = (desired.max_ack_delay.as_secs_f32() / current.max_ack_delay.as_secs_f32()) - 1.0;
		desired.reordering_threshold != current.reordering_threshold
			|| from.abs_diff(to) >= 2
			|| error.abs() > MAX_DELAY_ERROR
	}

	/// Record the request carried by packet `pn` on `path` and return its sequence number.
	pub(super) fn ack_frequency_sent(&mut self, path: PathId, pn: u64, request: Request) -> VarInt {
		let sequence = match &mut self.latest {
			Some(latest) => {
				latest.sequence =
					VarInt::from_u64(latest.sequence.into_inner() + 1).expect("ACK_FREQUENCY sequence exhausted");
				latest.request = request;
				latest.sequence
			}
			None => {
				self.latest = Some(Box::new(Latest {
					sequence: VarInt(0),
					request,
				}));
				VarInt(0)
			}
		};
		self.in_flight
			.push_back((path, pn, sequence.into_inner(), request.max_ack_delay));
		sequence
	}

	/// Notifies the [`AckFrequencyState`] that the 1-RTT packet `pn` on `path`, which may have
	/// carried an ACK_FREQUENCY frame, was acknowledged
	///
	/// The peer ignores a frame older than one it has seen, so every older request is void.
	// Forced inline for `wire_ack[packets_256/ranges_1]`: a per-packet leaf the one-path
	// route inlined as its only caller, which the many-path route's second call moves out of line
	#[inline(always)]
	pub(super) fn on_acked(&mut self, path: PathId, pn: u64) {
		// Absent when a newer frame was acknowledged first
		let Some(i) = self
			.in_flight
			.iter()
			.position(|&(p, number, _, _)| p == path && number == pn)
		else {
			return;
		};
		let (_, _, sequence, delay) = self.in_flight[i];
		self.peer_max_ack_delay = delay;
		self.in_flight.drain(..=i);
		if self.lost.is_some_and(|(lost, _)| lost < sequence) {
			self.lost = None;
		}
	}

	/// Notifies the [`AckFrequencyState`] that the 1-RTT packet `pn` on `path`, which may have
	/// carried an ACK_FREQUENCY frame, was declared lost
	pub(super) fn on_lost(&mut self, path: PathId, pn: u64) {
		let Some(i) = self
			.in_flight
			.iter()
			.position(|&(p, number, _, _)| p == path && number == pn)
		else {
			return;
		};
		let (_, _, sequence, delay) = self.in_flight.remove(i).expect("found above");
		self.lost = Some(self.lost.map_or((sequence, delay), |(lost, longest)| {
			(lost.max(sequence), longest.max(delay))
		}));
	}

	/// Forget the frames in flight on `path`, which is gone, as if they were lost: the peer may
	/// have received them
	pub(super) fn forget_path(&mut self, path: PathId) {
		while let Some(&(_, pn, ..)) = self.in_flight.iter().find(|&&(p, ..)| p == path) {
			self.on_lost(path, pn);
		}
	}

	/// Notifies the [`AckFrequencyState`] that an ACK_FREQUENCY frame was received
	///
	/// Updates the endpoint's params according to the payload of the ACK_FREQUENCY frame, or
	/// returns an error in case the requested `max_ack_delay` is invalid. The caller hands its
	/// thresholds to the `PendingAcks` it governs.
	///
	/// Returns `true` if the frame was processed and `false` if it was ignored because of being
	/// stale.
	pub(super) fn ack_frequency_received(&mut self, frame: &AckFrequency) -> Result<bool, TransportError> {
		if self
			.last_ack_frequency_frame
			.is_some_and(|highest_sequence_nr| frame.sequence.into_inner() <= highest_sequence_nr)
		{
			return Ok(false);
		}

		self.last_ack_frequency_frame = Some(frame.sequence.into_inner());

		// Update max_ack_delay
		let max_ack_delay = Duration::from_micros(frame.request_max_ack_delay.into_inner());
		if max_ack_delay < TIMER_GRANULARITY {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"Requested Max Ack Delay in ACK_FREQUENCY frame is less than min_ack_delay",
			));
		}
		// As for the max_ack_delay transport parameter (RFC 9000 section 18.2), 2^14 ms or more
		// is invalid
		// https://www.ietf.org/archive/id/draft-ietf-quic-ack-frequency-14.html#section-4
		if max_ack_delay >= MAX_ACK_DELAY_LIMIT {
			return Err(TransportError::PROTOCOL_VIOLATION(
				"Requested Max Ack Delay in ACK_FREQUENCY frame is 2^14 ms or more",
			));
		}
		self.max_ack_delay = max_ack_delay;

		Ok(true)
	}
}

/// Maximum proportion difference between the most recently requested max ACK delay and the
/// currently desired one before a new request is sent
const MAX_DELAY_ERROR: f32 = 0.25;

/// The highest adaptive Ack-Eliciting Threshold, as QUICHE and mvfst cap theirs: past it, fewer
/// ACKs save little and each one carries a larger burst of the sender's clock
const MAX_THRESHOLD: u64 = 10;

/// Exclusive upper bound on a Requested Max Ack Delay, as for the `max_ack_delay` transport
/// parameter
const MAX_ACK_DELAY_LIMIT: Duration = Duration::from_millis(1 << 14);

/// Minimum value to request the peer set max ACK delay to when the peer supports the ACK frequency
/// extension and an explicit max ACK delay is not configured.
// Keep in sync with `ack_frequency::Config::max_ack_delay` documentation
const MIN_AUTOMATIC_ACK_DELAY: Duration = Duration::from_millis(25);

/// The adaptive request's `max_ack_delay`: a quarter RTT, so a sparse flow still hears back
/// several times a round trip, but never below [`MIN_AUTOMATIC_ACK_DELAY`], which keeps a 50 pps
/// audio flow at one ACK per two packets, nor above the peer's own `max_ack_delay` unless its
/// `min_ack_delay` demands it
fn adaptive_max_ack_delay(rtt: Duration, peer_params: &TransportParameters) -> Duration {
	let min_ack_delay = Duration::from_micros(peer_params.min_ack_delay.map_or(0, |x| x.into()));
	let peer_max_ack_delay = Duration::from_millis(peer_params.max_ack_delay.into_inner());
	Ord::max(
		min_ack_delay,
		Ord::min(peer_max_ack_delay, Ord::max(MIN_AUTOMATIC_ACK_DELAY, rtt / 4)),
	)
}

#[cfg(test)]
mod test;
