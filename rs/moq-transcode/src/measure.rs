//! A one-shot measure of a source rendition's frame rate, for a source catalog that declares none.
//!
//! A catalog lists only what its publisher declares. One that declares no frame rate leaves the
//! rungs no cadence to encode at, and leaves the derivative nothing to list the source at. The
//! [shared feed](crate::feed) already reads the source's media while any rung is live, so it times
//! the whole groups it reads until a second of media has passed and reports once. A declared value
//! always wins over a measured one.
//!
//! The bitrate is not measured. A source's opening seconds (a static slate, a fade in) can average
//! far below what it sends later, and a ladder sized against that would drop rungs for good; an
//! unknown bitrate keeps every rung below the source picture instead.

use hang::catalog::VideoConfig;

/// How much media a measure covers before it reports.
const WINDOW: u128 = 1_000_000_000;

/// The frame rates a measure snaps to, as `moq-mux` measured them. Anything else (a variable-rate
/// source's average) reports no frame rate, since an encoder and an fMP4 timescale are sized from it.
const FRAMERATES: [f64; 11] = [
	24_000.0 / 1001.0,
	24.0,
	25.0,
	30_000.0 / 1001.0,
	30.0,
	48.0,
	50.0,
	60_000.0 / 1001.0,
	60.0,
	100.0,
	120.0,
];

/// How far a measure may sit from the rate it snaps to: half the 0.1% gap between an NTSC rate and
/// its integer neighbour.
const TOLERANCE: f64 = 0.0005;

/// A source's measured rate.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Measured {
	/// Frames per second, when the cadence is a standard rate.
	pub framerate: Option<f64>,
}

impl Measured {
	/// Fill in what `config` leaves undeclared.
	pub(crate) fn fill(&self, config: &mut VideoConfig) {
		if config.framerate.is_none() {
			config.framerate = self.framerate;
		}
	}
}

/// The frames of one source group, timed in scale-free nanoseconds.
#[derive(Default)]
pub(crate) struct Sample {
	/// The earliest and latest presentation time read.
	span: Option<(u128, u128)>,
	frames: u64,
	/// A frame without a time, such as a scale-less source's, times nothing.
	untimed: bool,
	/// Where the group's content ends, when it said.
	end: Option<u128>,
}

impl Sample {
	/// Count a frame presented at `timestamp`.
	pub(crate) fn frame(&mut self, timestamp: moq_net::Timestamp) {
		let Ok(at) = timestamp.as_nanos() else {
			self.untimed = true;
			return;
		};
		self.span = Some(self.span.map_or((at, at), |(low, high)| (low.min(at), high.max(at))));
		self.frames += 1;
	}

	/// The group ended whole, at `end` when it said.
	pub(crate) fn end(&mut self, end: Option<moq_net::Timestamp>) {
		self.end = end.and_then(|end| end.as_nanos().ok());
	}
}

/// Whole groups summed until they cover [`WINDOW`].
#[derive(Default)]
pub(crate) struct Measure {
	/// Frame periods covered: a group's frames up to its stated end, or one fewer without one.
	periods: u64,
	nanos: u128,
}

impl Measure {
	/// Add a whole group, reporting once the groups so far cover [`WINDOW`].
	pub(crate) fn add(&mut self, sample: &Sample) -> Option<Measured> {
		let (low, high) = sample.span.filter(|_| !sample.untimed)?;
		let (periods, nanos) = match sample.end.filter(|end| *end > high) {
			Some(end) => (sample.frames, end - low),
			// The last frame's own period is unknown, so it times nothing.
			None => (sample.frames - 1, high - low),
		};
		if periods == 0 || nanos == 0 {
			return None;
		}
		self.periods += periods;
		self.nanos += nanos;
		if self.nanos < WINDOW {
			return None;
		}

		let measured = self.periods as f64 * 1e9 / self.nanos as f64;
		let framerate = FRAMERATES
			.into_iter()
			.map(|rate| (rate, (measured - rate).abs() / rate))
			.filter(|(_, error)| *error <= TOLERANCE)
			.min_by(|a, b| a.1.total_cmp(&b.1))
			.map(|(rate, _)| rate);
		Some(Measured { framerate })
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A group of `frames` frames every `period` microseconds from `first`.
	fn group(first: u64, frames: u64, period: u64, end: bool) -> Sample {
		let mut sample = Sample::default();
		for index in 0..frames {
			sample.frame(moq_net::Timestamp::from_micros(first + index * period).unwrap());
		}
		sample.end(end.then(|| moq_net::Timestamp::from_micros(first + frames * period).unwrap()));
		sample
	}

	/// A 60 fps source in half-second groups: nothing until a second is covered.
	#[test]
	fn reports_once_a_second_is_covered() {
		let mut measure = Measure::default();
		assert_eq!(measure.add(&group(0, 30, 16_667, true)), None);
		let measured = measure.add(&group(500_010, 30, 16_667, true)).unwrap();
		assert_eq!(measured.framerate, Some(60.0));
	}

	/// A group without a stated end times one period fewer than it holds.
	#[test]
	fn an_unended_group_times_its_frame_periods() {
		let mut measure = Measure::default();
		let measured = measure.add(&group(0, 61, 33_333, false)).unwrap();
		assert_eq!(measured.framerate, Some(30.0));

		let mut measure = Measure::default();
		let measured = measure.add(&group(0, 61, 33_367, false)).unwrap();
		assert_eq!(measured.framerate, Some(30_000.0 / 1001.0));
	}

	/// A cadence that is no standard rate reports none, and frames without a time measure nothing.
	#[test]
	fn an_odd_cadence_or_no_time_reports_no_rate() {
		let mut measure = Measure::default();
		let measured = measure.add(&group(0, 40, 27_000, true)).unwrap();
		assert_eq!(measured.framerate, None);

		let mut untimed = Sample::default();
		untimed.frame(moq_net::Timestamp::unscaled(0));
		untimed.frame(moq_net::Timestamp::unscaled(2_000_000));
		assert_eq!(Measure::default().add(&untimed), None);
		assert_eq!(Measure::default().add(&Sample::default()), None);
	}

	/// What a publisher declares stays; only what it left out is measured, and never a bitrate.
	#[test]
	fn a_declared_rate_wins() {
		let measured = Measured { framerate: Some(60.0) };
		let mut config = VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x64,
			constraints: 0,
			level: 40,
		});
		measured.fill(&mut config);
		assert_eq!((config.bitrate, config.framerate), (None, Some(60.0)));

		config.framerate = Some(30.0);
		measured.fill(&mut config);
		assert_eq!(config.framerate, Some(30.0));
	}
}
