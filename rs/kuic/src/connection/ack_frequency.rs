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
	next_outgoing_sequence_number: VarInt,
	/// What the newest frame sent asked for, which the peer holds once it arrives
	requested: Option<Request>,
	pub(super) peer_max_ack_delay: Duration,

	//
	// Receiving ACK_FREQUENCY frames
	//
	last_ack_frequency_frame: Option<u64>,
	pub(super) max_ack_delay: Duration,
}

impl AckFrequencyState {
	pub(super) fn new(default_max_ack_delay: Duration) -> Self {
		Self {
			in_flight: VecDeque::new(),
			lost: None,
			next_outgoing_sequence_number: VarInt(0),
			requested: None,
			peer_max_ack_delay: default_max_ack_delay,

			last_ack_frequency_frame: None,
			max_ack_delay: default_max_ack_delay,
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

	/// Returns the next sequence number for an ACK_FREQUENCY frame
	pub(super) fn next_sequence_number(&mut self) -> VarInt {
		assert!(self.next_outgoing_sequence_number <= VarInt::MAX);

		let seq = self.next_outgoing_sequence_number;
		self.next_outgoing_sequence_number.0 += 1;
		seq
	}

	/// What to ask of the peer now, given the path the frame leaves on, or `None` to leave it on
	/// RFC 9000's defaults
	///
	/// An explicit `config` asks for its own thresholds. Otherwise the request adapts once the
	/// path's controller leaves its initial Startup, so bandwidth and RTT discovery keep RFC 9000's
	/// ACK every other packet: about four ACKs per congestion window (draft-ietf-quic-ack-frequency-14
	/// section 8), from 2 to [`MAX_THRESHOLD`] packets. It never asks for 1 then, which quicly,
	/// following draft-00, reads as every packet, doubling its ACK rate: a window too small for 2
	/// leaves the peer as it is, and one that shrinks after raising it asks for 2. Only a fresh
	/// controller in Startup, after a migration, asks for 1 again, so the new path's discovery
	/// gets dense feedback. The Reordering Threshold follows the path's packet threshold, so the
	/// ACK a gap elicits arrives when loss detection can act on it.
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
		let requested = self.requested.map(|requested| requested.ack_eliciting_threshold);
		let ack_eliciting_threshold = if path.congestion.in_startup() {
			requested.map(|_| 1)?
		} else {
			match path.congestion.window() / (4 * u64::from(path.mtud.current_mtu())) {
				packets @ 2.. => packets.min(MAX_THRESHOLD),
				_ => requested?.clamp(1, 2),
			}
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
	/// trip: the threshold must move by 2 (or to or from 1), or the delay by more than
	/// [`MAX_DELAY_ERROR`]. Any change of the Reordering Threshold is sent.
	pub(super) fn should_send_ack_frequency(
		&self,
		path: &PathData,
		config: Option<&ack_frequency::Config>,
		peer_params: &TransportParameters,
	) -> bool {
		let Some(desired) = self.request(path, config, peer_params) else {
			return false;
		};
		let Some(current) = self.requested else {
			return true;
		};
		let (from, to) = (current.ack_eliciting_threshold, desired.ack_eliciting_threshold);
		let error = (desired.max_ack_delay.as_secs_f32() / current.max_ack_delay.as_secs_f32()) - 1.0;
		desired.reordering_threshold != current.reordering_threshold
			|| (from != to && (from.min(to) < 2 || from.abs_diff(to) >= 2))
			|| error.abs() > MAX_DELAY_ERROR
	}

	/// Notifies the [`AckFrequencyState`] that a packet containing an ACK_FREQUENCY frame was sent
	/// as packet `pn` on `path`, with `sequence`
	pub(super) fn ack_frequency_sent(&mut self, path: PathId, pn: u64, sequence: VarInt, request: Request) {
		self.in_flight
			.push_back((path, pn, sequence.into_inner(), request.max_ack_delay));
		self.requested = Some(request);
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
mod tests {
	use super::*;
	use crate::Side;

	/// A request for `max_ack_delay` with the default thresholds
	fn delay(max_ack_delay: Duration) -> Request {
		Request {
			ack_eliciting_threshold: 1,
			max_ack_delay,
			reordering_threshold: 3,
		}
	}

	#[test]
	fn peer_min_ack_delay_can_exceed_rtt() {
		let params = TransportParameters {
			min_ack_delay: Some(100_000u32.into()),
			max_ack_delay: 100u32.into(),
			..TransportParameters::default()
		};
		let mut encoded = Vec::new();
		params.write(&mut encoded);
		let params = TransportParameters::read(Side::Client, &mut encoded.as_slice())
			.expect("peer parameters must pass wire-level validation");
		let state = AckFrequencyState::new(Duration::from_millis(100));
		let delay = state.candidate_max_ack_delay(Duration::from_millis(5), &ack_frequency::Config::default(), &params);
		assert_eq!(delay, Duration::from_millis(100));
	}

	#[test]
	fn peer_min_ack_delay_can_exceed_rtt_with_large_max() {
		let params = TransportParameters {
			min_ack_delay: Some(100_000u32.into()),
			max_ack_delay: 200u32.into(),
			..TransportParameters::default()
		};
		let mut encoded = Vec::new();
		params.write(&mut encoded);
		let params = TransportParameters::read(Side::Client, &mut encoded.as_slice())
			.expect("peer parameters must pass wire-level validation");
		let state = AckFrequencyState::new(Duration::from_millis(100));
		let delay = state.candidate_max_ack_delay(Duration::from_millis(5), &ack_frequency::Config::default(), &params);
		assert_eq!(delay, Duration::from_millis(100));
	}

	/// A configured delay on a long RTT is requested just below the protocol limit
	#[test]
	fn configured_max_ack_delay_stays_below_limit() {
		let state = AckFrequencyState::new(Duration::from_millis(25));
		let config = ack_frequency::Config {
			max_ack_delay: Some(MAX_ACK_DELAY_LIMIT),
			..ack_frequency::Config::default()
		};
		let delay = state.candidate_max_ack_delay(MAX_ACK_DELAY_LIMIT * 2, &config, &TransportParameters::default());
		assert_eq!(delay, MAX_ACK_DELAY_LIMIT - Duration::from_micros(1));
	}

	/// Against quicly's max_ack_delay and min_ack_delay, both 25 ms, the request is never below
	/// 25 ms, and a longer configured delay is still capped at the RTT
	#[test]
	fn peer_min_ack_delay_of_25ms() {
		let params = TransportParameters {
			min_ack_delay: Some(25_000u32.into()),
			max_ack_delay: 25u32.into(),
			..TransportParameters::default()
		};
		let state = AckFrequencyState::new(Duration::from_millis(25));
		let ms = Duration::from_millis;
		for (configured, rtt, requested) in [
			(None, 0, 25),
			(None, 200, 25),
			(Some(1), 0, 25),
			(Some(1), 200, 25),
			(Some(100), 0, 25),
			(Some(100), 50, 50),
			(Some(100), 200, 100),
		] {
			let config = ack_frequency::Config {
				max_ack_delay: configured.map(ms),
				..ack_frequency::Config::default()
			};
			let delay = state.candidate_max_ack_delay(ms(rtt), &config, &params);
			assert_eq!(delay, ms(requested), "configured {configured:?} ms, RTT {rtt} ms");
		}
	}

	/// Without a configured delay, a request starts from the peer's `max_ack_delay` transport
	/// parameter, not the delay last requested, so a request shrunk by a short RTT grows back with
	/// a longer one
	#[test]
	fn request_grows_back_with_the_rtt() {
		let params = TransportParameters {
			max_ack_delay: 100u32.into(),
			..TransportParameters::default()
		};
		let config = ack_frequency::Config::default();
		let mut state = AckFrequencyState::new(Duration::from_millis(100));
		let short = state.candidate_max_ack_delay(Duration::from_millis(30), &config, &params);
		assert_eq!(short, Duration::from_millis(30));
		state.ack_frequency_sent(PathId::ZERO, 1, VarInt(0), delay(short));
		state.on_acked(PathId::ZERO, 1);
		let long = state.candidate_max_ack_delay(Duration::from_millis(300), &config, &params);
		assert_eq!(long, Duration::from_millis(100));
	}

	/// The PTO counts every delay the peer may be using: the one acknowledged last and each
	/// requested since, sent or lost, until a later request is acknowledged
	#[test]
	fn pto_counts_every_unacknowledged_request() {
		let ms = Duration::from_millis;
		let mut state = AckFrequencyState::new(ms(25));
		state.ack_frequency_sent(PathId::ZERO, 1, VarInt(0), delay(ms(100)));
		state.ack_frequency_sent(PathId::ZERO, 2, VarInt(1), delay(ms(40)));
		assert_eq!(state.max_ack_delay_for_pto(), ms(100));
		// The newer request settles the older one
		state.on_acked(PathId::ZERO, 2);
		assert_eq!(state.peer_max_ack_delay, ms(40));
		assert_eq!(state.max_ack_delay_for_pto(), ms(40));
		state.on_acked(PathId::ZERO, 1);
		assert_eq!(state.peer_max_ack_delay, ms(40));

		// A lost request may still have arrived
		state.ack_frequency_sent(PathId::ZERO, 3, VarInt(2), delay(ms(200)));
		state.on_lost(PathId::ZERO, 3);
		state.ack_frequency_sent(PathId::ZERO, 4, VarInt(3), delay(ms(30)));
		assert_eq!(state.max_ack_delay_for_pto(), ms(200));
		state.on_acked(PathId::ZERO, 4);
		assert_eq!(state.max_ack_delay_for_pto(), ms(30));
	}

	/// Each path numbers its packets from zero, so a frame is found by its path as well as its
	/// packet number, and frames are ordered by their sequence numbers, not their packet numbers
	#[test]
	fn paths_number_packets_apart() {
		let ms = Duration::from_millis;
		let other = PathId(1);
		let mut state = AckFrequencyState::new(ms(25));
		state.ack_frequency_sent(PathId::ZERO, 7, VarInt(0), delay(ms(100)));
		state.ack_frequency_sent(other, 7, VarInt(1), delay(ms(40)));

		// The other path's packet 7 settles only its own frame and those sent before it
		state.on_acked(other, 7);
		assert_eq!(state.peer_max_ack_delay, ms(40));
		assert_eq!(state.max_ack_delay_for_pto(), ms(40));
		// Path 0's packet 7 carried the older frame, already void
		state.on_acked(PathId::ZERO, 7);
		assert_eq!(state.peer_max_ack_delay, ms(40));

		// A frame lost on path 0 with a higher packet number than one acknowledged later on the
		// other path is still the older request, so that acknowledgement voids it
		state.ack_frequency_sent(PathId::ZERO, 9, VarInt(2), delay(ms(200)));
		state.ack_frequency_sent(other, 3, VarInt(3), delay(ms(30)));
		state.on_lost(PathId::ZERO, 9);
		assert_eq!(state.max_ack_delay_for_pto(), ms(200));
		// Losing path 0's packet 3 leaves the other path's packet 3 in flight
		state.on_lost(PathId::ZERO, 3);
		assert_eq!(state.max_ack_delay_for_pto(), ms(200));
		state.on_acked(other, 3);
		assert_eq!(state.peer_max_ack_delay, ms(30));
		assert_eq!(state.max_ack_delay_for_pto(), ms(30));

		// Acknowledging the older frame first leaves the newer one, with the same packet number on
		// the other path, in flight
		state.ack_frequency_sent(PathId::ZERO, 11, VarInt(4), delay(ms(50)));
		state.ack_frequency_sent(other, 11, VarInt(5), delay(ms(60)));
		state.on_acked(PathId::ZERO, 11);
		assert_eq!(state.peer_max_ack_delay, ms(50));
		assert_eq!(state.max_ack_delay_for_pto(), ms(60));
		state.on_acked(other, 11);
		assert_eq!(state.peer_max_ack_delay, ms(60));
		assert_eq!(state.max_ack_delay_for_pto(), ms(60));
	}
}
