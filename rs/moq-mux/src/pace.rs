//! Pacing of media frames onto the wall clock.

use kio::clock::Instant;
use std::time::Duration;

use moq_net::Timestamp;

/// Maps each export frame's media timestamp to the wall-clock instant it should
/// be delivered at, re-anchored to the live edge.
///
/// The exporters stamp every [`Frame`](crate::container::Frame) with its media
/// timestamp on the contract that the caller delivers the bytes at the time the
/// stamp asserts. That matters most for MPEG-TS, where the byte stream itself
/// carries no per-frame timing: [`ts::Export`](crate::container::ts::Export)
/// stamps each run at its position on the PCR grid. Pace TS runs on
/// [`ts::Export::clock`](crate::container::ts::Export::clock) instead of the stamp:
/// a stream presenting from zero sends its first runs before the media's zero,
/// which all stamp at zero, while the clock keeps counting through them. With a
/// delay, the TS export already hands each run over at its time on a clock that
/// follows the source's.
///
/// The returned instant is never later than the frame's arrival, so it is a stamp rather than a
/// deadline to sleep until: a transport whose receiver buffers (e.g. SRT's TSBPD) stamps the payload
/// with it and sends immediately, and the receiver reconstructs the spacing.
///
/// `send_at = anchor + (ts - base)` maps the frame's media time onto the wall
/// clock, where `base`'s media time and `anchor`'s wall instant were pinned to
/// each other at the last re-anchor. Offsets are computed in nanoseconds, so the
/// frames may change [`Timescale`](moq_net::Timescale) mid-stream: each exporter
/// picks its own, and the TS one stamps runs in microseconds whatever
/// scale the source's frames carry.
///
/// When `send_at` would lead `now`, the media clock has outrun the wall clock: a tune-in burst, a
/// group skip, or producer drift. The pacer re-anchors instead, making this newest frame the live
/// edge (delivered at `now`), and later frames pace relative to it. Re-anchoring only ever moves
/// the anchor *forward*: a frame that merely arrives late (network or CPU jitter, or a reordered
/// B-frame whose timestamp trails the edge) keeps its earlier media instant instead of collapsing
/// to its arrival instant.
#[derive(Default)]
pub struct Pacer {
	/// The wall instant and media time (in nanoseconds) pinned to each other at
	/// the last re-anchor; every frame paces relative to this pair.
	anchor: Option<(Instant, u128)>,
}

impl Pacer {
	/// The wall-clock instant `ts` should be delivered at, given that it is
	/// being scheduled at `now`.
	///
	/// The first call pins `ts` to `now` and returns `now`; later calls pace
	/// relative to that anchor, re-anchoring whenever the result would pass `now`
	/// (see the type docs). The result is never later than `now`, but may be
	/// arbitrarily far in the past for a frame that arrived late.
	///
	/// An [unscaled](Timestamp::unscaled) `ts` has no media time to pace, so it goes out at
	/// `now` and leaves the anchor alone.
	pub fn pace(&mut self, ts: Timestamp, now: Instant) -> Instant {
		let Ok(nanos) = ts.as_nanos() else {
			return now;
		};
		let (anchor, base) = *self.anchor.get_or_insert((now, nanos));
		match send_at(anchor, base, nanos) {
			Some(at) if at <= now => at,
			// Media outran wall-clock (or overflowed the platform clock).
			_ => self.hurry(ts, now),
		}
	}

	/// Deliver `ts` at `now` and make it the live edge: later frames pace
	/// relative to this pair.
	///
	/// This is the re-anchor [`pace`](Self::pace) applies when a frame outruns the
	/// wall clock, exposed for callers whose own lag detection is stricter than
	/// `pace`'s. An [unscaled](Timestamp::unscaled) `ts` has no media time to pin, so the
	/// anchor stays.
	pub fn hurry(&mut self, ts: Timestamp, now: Instant) -> Instant {
		if let Ok(nanos) = ts.as_nanos() {
			self.anchor = Some((now, nanos));
		}
		now
	}
}

/// The instant `nanos` maps to under the anchor pinned at (`anchor`,
/// `base`), or `None` when the platform clock can't express it.
fn send_at(anchor: Instant, base: u128, nanos: u128) -> Option<Instant> {
	if nanos >= base {
		anchor.checked_add(duration(nanos - base))
	} else {
		// A reordered (B-frame) timestamp can trail the anchor: pace it at that
		// earlier instant instead of collapsing it onto the anchor, falling back
		// to the anchor if the platform clock can't express it.
		Some(anchor.checked_sub(duration(base - nanos)).unwrap_or(anchor))
	}
}

/// A nanosecond span as a [`Duration`], saturating at ~584 years.
fn duration(nanos: u128) -> Duration {
	Duration::from_nanos(nanos.try_into().unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn ms(m: u64) -> Timestamp {
		Timestamp::from_micros(m * 1_000).unwrap()
	}

	#[test]
	fn re_anchors_to_live_edge() {
		// Tune-in burst: the live edge (4132ms of media) is produced ~8ms after the
		// first frame (1400ms). It must re-anchor to `now` rather than schedule
		// ~2.7s into the future.
		let start = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let mut pacer = Pacer::default();
		assert_eq!(pacer.pace(ms(1_400), start), start, "the first frame anchors at now");

		let now = start.saturating_add(Duration::from_millis(8));
		assert_eq!(pacer.pace(ms(4_132), now), now, "the live edge paces to now");

		// The re-anchor moved the base up to the live edge (4132ms <-> now). A frame
		// 33ms newer in MEDIA that arrives 80ms later in WALL-clock (jitter) paces
		// from that carried-forward anchor: its media instant (+33ms off the edge),
		// not its 80ms arrival instant.
		let jittered = pacer.pace(ms(4_165), now.saturating_add(Duration::from_millis(80)));
		assert_eq!(
			jittered,
			now.saturating_add(Duration::from_millis(33)),
			"a late frame keeps its media instant, not its arrival instant"
		);

		// A reordered B-frame can carry a timestamp before the re-anchored live
		// edge. Keep that earlier media instant instead of flattening it onto the
		// anchor.
		let reordered = pacer.pace(ms(4_099), now.saturating_add(Duration::from_millis(100)));
		assert_eq!(
			reordered,
			now.saturating_sub(Duration::from_millis(33)),
			"a reordered frame can pace before the anchor"
		);
	}

	/// Regression for #2984: the TS exporter stamps PCR frames in microseconds and
	/// media frames at the source's own timescale (90 kHz for a TS import), so the
	/// pacer must compare timestamps across scales. A scale-strict subtraction
	/// (`Timestamp::checked_sub`) errors on the mix and collapsed every media
	/// frame onto the anchor.
	#[test]
	fn paces_across_timescales() {
		let start = kio::clock::now();
		let mut pacer = Pacer::default();

		// A PCR slot at microsecond scale anchors the stream.
		assert_eq!(pacer.pace(ms(0), start), start);
		let now = start.saturating_add(Duration::from_millis(50));

		// A media frame 40ms later at 90 kHz (3600 ticks) paces on the same clock.
		let media = Timestamp::from_scale(3_600, 90_000).unwrap();
		assert_eq!(pacer.pace(media, now), start.saturating_add(Duration::from_millis(40)));

		// The next PCR slot, back at microsecond scale, lands on its own boundary.
		assert_eq!(pacer.pace(ms(50), now), start.saturating_add(Duration::from_millis(50)));
	}

	#[test]
	fn a_late_frame_leaves_the_anchor_alone() {
		let start = kio::clock::now();
		let mut pacer = Pacer::default();
		assert_eq!(pacer.pace(ms(0), start), start);

		let now = start.saturating_add(Duration::from_millis(80));
		assert_eq!(pacer.pace(ms(40), now), start.saturating_add(Duration::from_millis(40)));
		assert_eq!(pacer.pace(ms(80), now), start.saturating_add(Duration::from_millis(80)));
	}

	#[test]
	fn hurry_makes_the_frame_the_live_edge() {
		let start = kio::clock::now();
		let mut pacer = Pacer::default();
		assert_eq!(pacer.pace(ms(0), start), start);

		// A caller's stricter lag detection can force the re-anchor `pace` alone
		// would not apply: the late frame goes out at `now` and becomes the new base.
		let now = start.saturating_add(Duration::from_millis(100));
		assert_eq!(pacer.hurry(ms(40), now), now);
		let later = now.saturating_add(Duration::from_millis(60));
		assert_eq!(pacer.pace(ms(80), later), now.saturating_add(Duration::from_millis(40)));
	}
}
