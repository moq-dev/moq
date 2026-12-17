//! A one-shot measure of a source rendition's bitrate and frame rate, for a source catalog that
//! declares neither.
//!
//! A catalog lists only what its publisher declares. One that declares no rate leaves the ladder
//! nothing to undercut and no cadence to encode at, and leaves an HLS export nothing to list the
//! source at. The [shared feed](crate::feed) already reads the source's media while any rung is
//! live, so it times the whole groups it reads until a second of media has passed and reports once.
//! A declared value always wins over a measured one.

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
	/// Bits per second, averaged over the measured groups.
	pub bitrate: u64,
	/// Frames per second, when the cadence is a standard rate.
	pub framerate: Option<f64>,
}

impl Measured {
	/// Fill in what `config` leaves undeclared.
	pub(crate) fn fill(&self, config: &mut VideoConfig) {
		config.bitrate.get_or_insert(self.bitrate);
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
	bytes: u64,
	/// A frame without a time, such as a scale-less source's, times nothing.
	untimed: bool,
	/// Where the group's content ends, when it said.
	end: Option<u128>,
}

impl Sample {
	/// Count a frame of `bytes` presented at `timestamp`.
	pub(crate) fn frame(&mut self, timestamp: moq_net::Timestamp, bytes: usize) {
		let Ok(at) = timestamp.as_nanos() else {
			self.untimed = true;
			return;
		};
		self.span = Some(self.span.map_or((at, at), |(low, high)| (low.min(at), high.max(at))));
		self.frames += 1;
		self.bytes = self.bytes.saturating_add(bytes as u64);
	}

	/// The group ended whole, at `end` when it said.
	pub(crate) fn end(&mut self, end: Option<moq_net::Timestamp>) {
		self.end = end.and_then(|end| end.as_nanos().ok());
	}
}

/// Whole groups summed until they cover [`WINDOW`].
#[derive(Default)]
pub(crate) struct Measure {
	bytes: u64,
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
		self.bytes = self.bytes.saturating_add(sample.bytes);
		self.periods += periods;
		self.nanos += nanos;
		if self.nanos < WINDOW {
			return None;
		}

		// The bytes cover one period more than were timed when a group did not say where it ends,
		// which overstates the bitrate by a frame per group, as `moq-mux` did.
		let bitrate = u128::from(self.bytes) * 8 * 1_000_000_000 / self.nanos;
		let measured = self.periods as f64 * 1e9 / self.nanos as f64;
		let framerate = FRAMERATES
			.into_iter()
			.map(|rate| (rate, (measured - rate).abs() / rate))
			.filter(|(_, error)| *error <= TOLERANCE)
			.min_by(|a, b| a.1.total_cmp(&b.1))
			.map(|(rate, _)| rate);
		Some(Measured {
			bitrate: u64::try_from(bitrate).unwrap_or(u64::MAX),
			framerate,
		})
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A group of `frames` frames of `bytes` each, every `period` microseconds from `first`.
	fn group(first: u64, frames: u64, period: u64, bytes: usize, end: bool) -> Sample {
		let mut sample = Sample::default();
		for index in 0..frames {
			sample.frame(moq_net::Timestamp::from_micros(first + index * period).unwrap(), bytes);
		}
		sample.end(end.then(|| moq_net::Timestamp::from_micros(first + frames * period).unwrap()));
		sample
	}

	/// A 60 fps source at 1.5 Mb/s, in half-second groups: nothing until a second is covered.
	#[test]
	fn reports_once_a_second_is_covered() {
		let mut measure = Measure::default();
		// 3,125 bytes a frame at 60 fps is 1.5 Mb/s.
		assert_eq!(measure.add(&group(0, 30, 16_667, 3_125, true)), None);
		let measured = measure.add(&group(500_010, 30, 16_667, 3_125, true)).unwrap();
		assert_eq!(measured.framerate, Some(60.0));
		assert!(measured.bitrate.abs_diff(1_500_000) < 1_000, "{}", measured.bitrate);
	}

	/// A group without a stated end times one period fewer than it holds.
	#[test]
	fn an_unended_group_times_its_frame_periods() {
		let mut measure = Measure::default();
		let measured = measure.add(&group(0, 61, 33_333, 1_000, false)).unwrap();
		assert_eq!(measured.framerate, Some(30.0));

		let mut measure = Measure::default();
		let measured = measure.add(&group(0, 61, 33_367, 1_000, false)).unwrap();
		assert_eq!(measured.framerate, Some(30_000.0 / 1001.0));
	}

	/// A cadence that is no standard rate reports a bitrate alone, and frames without a time
	/// measure nothing.
	#[test]
	fn an_odd_cadence_or_no_time_reports_no_rate() {
		let mut measure = Measure::default();
		let measured = measure.add(&group(0, 40, 27_000, 1_000, true)).unwrap();
		assert_eq!(measured.framerate, None);
		assert!(measured.bitrate > 0);

		let mut untimed = Sample::default();
		untimed.frame(moq_net::Timestamp::unscaled(0), 1_000);
		untimed.frame(moq_net::Timestamp::unscaled(2_000_000), 1_000);
		assert_eq!(Measure::default().add(&untimed), None);
		assert_eq!(Measure::default().add(&Sample::default()), None);
	}

	/// What a publisher declares stays; only what it left out is measured.
	#[test]
	fn a_declared_rate_wins() {
		let measured = Measured {
			bitrate: 1_500_000,
			framerate: Some(60.0),
		};
		let mut config = VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x64,
			constraints: 0,
			level: 40,
		});
		measured.fill(&mut config);
		assert_eq!((config.bitrate, config.framerate), (Some(1_500_000), Some(60.0)));

		config.bitrate = Some(6_000_000);
		config.framerate = Some(30.0);
		measured.fill(&mut config);
		assert_eq!((config.bitrate, config.framerate), (Some(6_000_000), Some(30.0)));
	}
}
