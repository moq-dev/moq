//! The pace that lets a source's frames out at a lower rate than it delivers.

use std::sync::Mutex;
use std::time::Duration;

/// Lets frames out at most one per interval, for a capture asking a lower rate
/// than its source delivers. The source keeps its own rate: slowing a camera's
/// frame duration would slow every other capture of it in this process.
pub(super) struct Pace {
	interval: Duration,
	next: kio::clock::Instant,
}

impl Pace {
	/// A pace for `framerate`, or `None` to let every frame out.
	#[cfg_attr(
		not(ios_capture),
		allow(dead_code, reason = "only ReplayKit paces; tests build the pace directly")
	)]
	pub fn new(framerate: Option<crate::FrameRate>) -> Option<Mutex<Self>> {
		framerate.map(|rate| {
			Mutex::new(Self {
				interval: Duration::from_secs_f64(1.0 / rate.as_f64()),
				next: kio::clock::Instant::now(),
			})
		})
	}

	/// Whether a frame arriving at `now` may go out, taking its slot if so.
	pub fn take(&mut self, now: kio::clock::Instant) -> bool {
		// A frame up to this far either side of its slot keeps to the
		// schedule, so the camera's timing jitter cannot halve the rate.
		let jitter = self.interval / 8;
		if now.saturating_add(jitter) < self.next {
			return false;
		}
		// A late frame keeps its slot, carrying up to a whole interval of
		// lateness, so a rate that doesn't divide the camera's keeps its
		// average and one late callback costs no frame. A rate just under the
		// camera's carries nearly that much, so a smaller bound loses frames
		// (half an interval gives 24 of an asked 25 from 30 fps). Lateness
		// beyond it is dropped, so after a stall at most one frame goes out
		// early rather than a burst taking every missed slot.
		let slot = self.next.max(now.saturating_sub(self.interval));
		self.next = slot.saturating_add(self.interval);
		true
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_paced_camera_keeps_the_asked_rate_through_jitter_and_restarts_after_a_gap() {
		let start = kio::clock::Instant::now();
		let at = |millis: u64| start.saturating_add(Duration::from_millis(millis));
		let mut pace = Pace {
			interval: Duration::from_secs(1),
			next: start,
		};
		// Nine and a half seconds of a 30 fps camera, whose frames land either
		// side of each slot: one frame per second goes out, never two.
		let taken: Vec<u64> = (0..285u64)
			.map(|frame| frame * 1000 / 30)
			.filter(|&millis| pace.take(at(millis)))
			.collect();
		assert_eq!(taken.len(), 10, "{taken:?}");
		assert!(taken.windows(2).all(|pair| pair[1] - pair[0] >= 875), "{taken:?}");
		// After the camera stalls, the next frame goes out and the schedule
		// resumes an interval before it, so one more frame catches up and the
		// rest keep to the asked rate.
		assert!(pace.take(at(20_000)));
		assert!(pace.take(at(20_033)));
		assert!(!pace.take(at(20_066)));
		assert!(!pace.take(at(20_866)));
		assert!(pace.take(at(21_000)));
	}

	/// The frames a `rate` fps pace lets out of `seconds` of a `camera` fps
	/// camera, with the camera's frame `late` milliseconds late.
	fn paced(rate: u64, camera: u64, seconds: u64, late: Option<u64>) -> Vec<u64> {
		let start = kio::clock::Instant::now();
		let mut pace = Pace {
			interval: Duration::from_micros(1_000_000 / rate),
			next: start,
		};
		(0..camera * seconds)
			.map(|frame| frame * 1_000_000 / camera)
			.map(|micros| match late {
				Some(late) if micros == 1_000_000 => micros + late * 1000,
				_ => micros,
			})
			.filter(|&micros| pace.take(start.saturating_add(Duration::from_micros(micros))))
			.collect()
	}

	#[test]
	fn a_paced_camera_keeps_a_rate_that_does_not_divide_its_own() {
		// 25 fps from a 30 fps camera takes five frames of every six.
		assert_eq!(paced(25, 30, 6, None).len(), 150);
		assert_eq!(paced(24, 30, 5, None).len(), 120);
		assert_eq!(paced(29, 30, 10, None).len(), 290);
		assert_eq!(paced(20, 30, 6, None).len(), 120);
	}

	#[test]
	fn a_late_callback_at_the_cameras_own_rate_costs_no_frame() {
		// A frame 10 ms late at an equal rate still goes out, and so does every
		// frame after it.
		assert_eq!(paced(30, 30, 3, Some(10)).len(), 90);
	}
}
