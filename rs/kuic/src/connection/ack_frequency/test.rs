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
	let state = AckFrequencyState::new(Duration::from_millis(100), Duration::from_millis(100));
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
	let state = AckFrequencyState::new(Duration::from_millis(100), Duration::from_millis(100));
	let delay = state.candidate_max_ack_delay(Duration::from_millis(5), &ack_frequency::Config::default(), &params);
	assert_eq!(delay, Duration::from_millis(100));
}

/// A configured delay on a long RTT is requested just below the protocol limit
#[test]
fn configured_max_ack_delay_stays_below_limit() {
	let state = AckFrequencyState::new(Duration::from_millis(25), Duration::from_millis(25));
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
	let state = AckFrequencyState::new(Duration::from_millis(25), Duration::from_millis(25));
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
	let mut state = AckFrequencyState::new(Duration::from_millis(100), Duration::from_millis(100));
	let short = state.candidate_max_ack_delay(Duration::from_millis(30), &config, &params);
	assert_eq!(short, Duration::from_millis(30));
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 1, delay(short)), VarInt(0));
	state.on_acked(PathId::ZERO, 1);
	let long = state.candidate_max_ack_delay(Duration::from_millis(300), &config, &params);
	assert_eq!(long, Duration::from_millis(100));
}

/// The PTO counts every delay the peer may be using: the one acknowledged last and each
/// requested since, sent or lost, until a later request is acknowledged
#[test]
fn pto_counts_every_unacknowledged_request() {
	let ms = Duration::from_millis;
	let mut state = AckFrequencyState::new(ms(25), ms(25));
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 1, delay(ms(100))), VarInt(0));
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 2, delay(ms(40))), VarInt(1));
	assert_eq!(state.max_ack_delay_for_pto(), ms(100));
	// The newer request settles the older one
	state.on_acked(PathId::ZERO, 2);
	assert_eq!(state.peer_max_ack_delay, ms(40));
	assert_eq!(state.max_ack_delay_for_pto(), ms(40));
	state.on_acked(PathId::ZERO, 1);
	assert_eq!(state.peer_max_ack_delay, ms(40));

	// A lost request may still have arrived
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 3, delay(ms(200))), VarInt(2));
	state.on_lost(PathId::ZERO, 3);
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 4, delay(ms(30))), VarInt(3));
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
	let mut state = AckFrequencyState::new(ms(25), ms(25));
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 7, delay(ms(100))), VarInt(0));
	assert_eq!(state.ack_frequency_sent(other, 7, delay(ms(40))), VarInt(1));

	// The other path's packet 7 settles only its own frame and those sent before it
	state.on_acked(other, 7);
	assert_eq!(state.peer_max_ack_delay, ms(40));
	assert_eq!(state.max_ack_delay_for_pto(), ms(40));
	// Path 0's packet 7 carried the older frame, already void
	state.on_acked(PathId::ZERO, 7);
	assert_eq!(state.peer_max_ack_delay, ms(40));

	// A frame lost on path 0 with a higher packet number than one acknowledged later on the
	// other path is still the older request, so that acknowledgement voids it
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 9, delay(ms(200))), VarInt(2));
	assert_eq!(state.ack_frequency_sent(other, 3, delay(ms(30))), VarInt(3));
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
	assert_eq!(state.ack_frequency_sent(PathId::ZERO, 11, delay(ms(50))), VarInt(4));
	assert_eq!(state.ack_frequency_sent(other, 11, delay(ms(60))), VarInt(5));
	state.on_acked(PathId::ZERO, 11);
	assert_eq!(state.peer_max_ack_delay, ms(50));
	assert_eq!(state.max_ack_delay_for_pto(), ms(60));
	state.on_acked(other, 11);
	assert_eq!(state.peer_max_ack_delay, ms(60));
	assert_eq!(state.max_ack_delay_for_pto(), ms(60));
}

/// The adaptive delay is a quarter RTT, floored at 25 ms so a 50 pps flow still draws an ACK per
/// two packets, within the peer's own `max_ack_delay` unless its `min_ack_delay` is larger
#[test]
fn adaptive_max_ack_delay_bounds() {
	let ms = Duration::from_millis;
	for (min, max, rtt, requested) in [
		// kuic and most stacks: 25 ms both ways
		(Some(1), 25, 40, 25),
		(Some(1), 25, 400, 25),
		// A larger peer maximum lets a long path wait a quarter RTT
		(Some(1), 100, 40, 25),
		(Some(1), 100, 200, 50),
		(Some(1), 100, 1000, 100),
		// A peer advertising less than 25 ms keeps its bound
		(Some(1), 10, 40, 10),
		// quicly's 25 ms minimum
		(Some(25), 25, 4, 25),
	] {
		let params = TransportParameters {
			min_ack_delay: min.map(|min: u32| (min * 1000).into()),
			max_ack_delay: VarInt(max),
			..TransportParameters::default()
		};
		assert_eq!(
			adaptive_max_ack_delay(ms(rtt), &params),
			ms(requested),
			"min {min:?} ms, max {max} ms, RTT {rtt} ms"
		);
	}
}

/// The peer can still be using any request after the latest confirmed one, including
/// one whose packet was declared lost or whose path disappeared.
#[test]
fn pto_covers_every_possible_peer_delay() {
	let ms = Duration::from_millis;
	let requests = [
		(PathId(0), 1, 90),
		(PathId(1), 1, 10),
		(PathId(0), 2, 60),
		(PathId(1), 2, 15),
	];
	for mut schedule in 0..10u32.pow(4) {
		let mut state = AckFrequencyState::new(ms(25), ms(25));
		for (seq, &(path, pn, d)) in requests.iter().enumerate() {
			assert_eq!(
				state.ack_frequency_sent(path, pn, delay(ms(d))).into_inner(),
				seq as u64
			);
		}
		let mut confirmed = None;
		let mut lost = [false; 4];
		for _ in 0..4 {
			let action = (schedule % 10) as usize;
			schedule /= 10;
			if action >= 8 {
				let path = PathId((action - 8) as u32);
				state.forget_path(path);
				for (i, r) in requests.iter().enumerate() {
					lost[i] |= r.0 == path;
				}
			} else {
				let i = action / 2;
				let (path, pn, _) = requests[i];
				if action.is_multiple_of(2) {
					state.on_acked(path, pn);
					if !lost[i] {
						confirmed = confirmed.max(Some(i));
					}
				} else {
					state.on_lost(path, pn);
					lost[i] = true;
				}
			}
			let possible = requests[confirmed.unwrap_or(0)..].iter().map(|r| r.2).max().unwrap();
			assert!(state.max_ack_delay_for_pto() >= ms(possible));
			if confirmed == Some(3) {
				assert_eq!(state.max_ack_delay_for_pto(), ms(15));
			}
		}
	}
}
