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
