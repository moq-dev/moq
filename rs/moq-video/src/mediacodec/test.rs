use super::*;

const WAIT: Duration = Duration::from_millis(10);

/// Waits as the backends do, for at most `looks` looks, on a codec that gives
/// `found` at each. Returns how many it took to be called stuck, or `None` if
/// it never was.
fn looks_until_stuck(looks: u32, found: impl Fn(u32) -> Drained) -> Option<u32> {
	let mut stall = Stall::new(STUCK);
	for look in 0..looks {
		if stall.stuck() {
			return Some(look);
		}
		stall.waited(WAIT, found(look));
	}
	None
}

/// The looks that add up to the whole limit.
fn limit() -> u32 {
	STUCK.div_duration_f64(WAIT) as u32
}

#[test]
fn a_silent_codec_is_stuck_after_the_limit() {
	assert_eq!(looks_until_stuck(100 * limit(), |_| Drained::Nothing), Some(limit()));
}

/// However long the whole wait gets, a codec that still answers is only slow.
#[test]
fn a_slow_codec_is_never_stuck() {
	let slowest = limit();
	let found = |look| match look % slowest {
		last if last == slowest - 1 => Drained::Output,
		_ => Drained::Nothing,
	};
	assert_eq!(looks_until_stuck(100 * slowest, found), None);
}

#[test]
fn a_codec_that_goes_silent_gets_the_whole_limit_from_its_last_answer() {
	let last = 5 * limit();
	let found = |look| {
		if look <= last {
			Drained::Output
		} else {
			Drained::Nothing
		}
	};
	assert_eq!(looks_until_stuck(100 * limit(), found), Some(last + 1 + limit()));
}

/// End of stream is an answer, but nothing can follow it.
#[test]
fn a_codec_past_its_end_is_stuck() {
	assert_eq!(looks_until_stuck(100 * limit(), |_| Drained::Ended), Some(limit()));
}

const SPS: &[u8] = &[0, 0, 0, 1, 0x67, 0x42, 0xc0, 0x1e];
const IDR: &[u8] = &[0, 0, 0, 1, 0x65, 0x88, 0x84];

fn timestamp(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

#[test]
fn a_cut_requests_only_one_sync_frame_while_its_picture_is_in_flight() {
	let mut key = Keyframe::Idle.request(true, 4).unwrap();
	key.observe(3, true);
	for sample in 5..9 {
		assert!(key.request(false, sample).is_none());
	}
	key.observe(4, true);
	assert!(matches!(key, Keyframe::Idle));
}

#[test]
fn a_missed_cut_retries_once_and_a_delayed_keyframe_still_counts() {
	let mut key = Keyframe::Idle.request(true, 4).unwrap();
	key.observe(4, false);
	assert!(key.request(false, 8).is_none());
	key.observe(5, false);
	key = key.request(false, 8).unwrap();
	assert!(key.request(false, 9).is_none());
	key.observe(6, true);
	assert!(matches!(key, Keyframe::Idle));
}

#[test]
fn a_new_cut_supersedes_an_outstanding_request() {
	let key = Keyframe::Idle.request(true, 4).unwrap();
	let mut key = key.request(true, 6).unwrap();
	key.observe(4, true);
	key.observe(6, false);
	assert!(key.request(false, 7).is_none());
	key.observe(7, false);
	assert!(key.request(false, 8).is_some());
	key.observe(8, true);
	assert!(key.request(false, 9).is_none());
}

#[test]
fn a_keyframe_without_parameter_sets_gets_them() {
	let sets = Bytes::from_static(SPS);
	let unit = Bytes::from_static(IDR);
	let out = with_parameter_sets(Some(&sets), Codec::H264, unit);
	assert_eq!(&out[..SPS.len()], SPS);
	assert_eq!(&out[SPS.len()..], IDR);
}

#[test]
fn a_keyframe_that_already_carries_them_is_left_alone() {
	let sets = Bytes::from_static(SPS);
	let mut unit = Vec::from(SPS);
	unit.extend_from_slice(IDR);
	let unit = Bytes::from(unit);

	let out = with_parameter_sets(Some(&sets), Codec::H264, unit.clone());
	assert_eq!(out, unit);
}

#[test]
fn h265_parameter_sets_are_recognized_by_their_own_header() {
	// A two-byte H.265 header: VPS is type 32, an IDR_W_RADL slice type 19.
	let vps = [0, 0, 0, 1, 0x40, 0x01];
	let idr = [0, 0, 0, 1, 0x26, 0x01];
	assert!(opens_with_parameter_set(&vps, Codec::H265));
	assert!(!opens_with_parameter_set(&idr, Codec::H265));
}

#[test]
fn output_is_paired_with_the_frame_it_was_encoded_from() {
	let mut pending = VecDeque::from(vec![(0, timestamp(1_000)), (33_333, timestamp(34_333))]);
	let mut last = None;

	// The codec is a frame behind, so the first output carries the first
	// frame's sample time while the second frame is already in.
	assert_eq!(take_timestamp(&mut pending, &mut last, 0), timestamp(1_000));
	assert_eq!(take_timestamp(&mut pending, &mut last, 33_333), timestamp(34_333));
	assert!(pending.is_empty());
}

#[test]
fn an_unmatched_sample_time_falls_back_to_the_oldest_frame() {
	let mut pending = VecDeque::from(vec![(0, timestamp(1_000))]);
	let mut last = None;
	assert_eq!(take_timestamp(&mut pending, &mut last, 12_345), timestamp(1_000));

	// Nothing outstanding: repeat rather than jump back to zero.
	assert_eq!(take_timestamp(&mut pending, &mut last, 12_345), timestamp(1_000));
}
