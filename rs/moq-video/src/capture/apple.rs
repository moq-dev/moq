//! What the macOS and iOS capture backends share: the main run loop their
//! notifications arrive through, the observers that follow them, and the pace
//! that lets a source's frames out at a lower rate than it delivers.

use std::ptr::NonNull;
use std::sync::Mutex;
use std::task::Poll;
use std::time::Duration;

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRunLoop, kCFRunLoopCommonModes};
use objc2_foundation::{NSNotification, NSNotificationName, NSObjectProtocol};

use crate::Error;

/// How long [`main_run_loop`] waits for the main run loop to take a turn.
const MAIN_RUN_LOOP: std::time::Duration = std::time::Duration::from_secs(5);

/// Fail unless the main run loop is running, naming `what` needs it.
///
/// AVFoundation, `NSWorkspace`, and CoreGraphics deliver their change
/// notifications through it, so without one a watch would stay silent. A loop
/// inside a turn passes at once, which includes a call from one of its own
/// callbacks. Otherwise, since an app's main thread spends part of each turn
/// outside the loop handling the event it took, this asks the loop to run a
/// block rather than refusing on one sample.
pub(super) async fn main_run_loop(what: &str) -> Result<(), Error> {
	let refused = || {
		Error::Unsupported(format!(
			"{what} needs the main run loop running, as an app's is, since the system reports those changes through it"
		))
	};
	let turned = match main_loop() {
		None => return Err(refused()),
		Some(MainLoop::Running) => return Ok(()),
		Some(MainLoop::Probe(turned)) => turned,
	};
	let turned = kio::wait(|waiter| {
		turned
			.poll(waiter, |ran| match **ran {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|ran| ran.is_ok())
	});
	match kio::clock::timeout(MAIN_RUN_LOOP, turned).await {
		Ok(true) => Ok(()),
		Ok(false) | Err(_) => Err(refused()),
	}
}

/// What [`main_loop`] found.
enum MainLoop {
	/// Inside a turn now, such as when asked from one of its callbacks.
	Running,
	/// Turns true once the loop runs the probe's block.
	Probe(kio::Consumer<bool>),
}

/// The probe still queued on the main run loop, shared by every watch waiting
/// on it, so a process whose loop never turns holds one block however often
/// it asks.
static PROBE: Mutex<Option<kio::Consumer<bool>>> = Mutex::new(None);

/// Whether the main run loop is turning now, else a probe of its next turn;
/// `None` without one. Synchronous, so no block or run loop is held across
/// the caller's wait.
fn main_loop() -> Option<MainLoop> {
	let main = CFRunLoop::main()?;
	if main.current_mode().is_some() {
		return Some(MainLoop::Running);
	}
	let mut probe = PROBE.lock().unwrap();
	// One that ran says only that the loop turned then, so ask again.
	if let Some(queued) = probe.as_ref().filter(|queued| !*queued.read()) {
		return Some(MainLoop::Probe(queued.clone()));
	}
	let ran = kio::Producer::new(false);
	let turned = ran.consume();
	let ran = Mutex::new(Some(ran));
	let block = block2::RcBlock::new(move || {
		if let Some(ran) = ran.lock().unwrap().take()
			&& let Ok(mut ran) = ran.write()
		{
			*ran = true;
		}
	});
	// SAFETY: kCFRunLoopCommonModes is a static CFString, and the run loop
	// copies the block, which captures only owned, thread-safe values.
	unsafe { main.perform_block(kCFRunLoopCommonModes.map(|mode| &**mode), Some(&block)) };
	main.wake_up();
	*probe = Some(turned.clone());
	Some(MainLoop::Probe(turned))
}

/// Notification observers, removed on drop.
#[derive(Default)]
pub(super) struct Observers(Vec<(Retained<objc2_foundation::NSNotificationCenter>, Token)>);

/// What `addObserverForName:object:queue:usingBlock:` hands back.
type Token = Retained<ProtocolObject<dyn NSObjectProtocol>>;

// SAFETY: NSNotificationCenter is thread-safe, including removeObserver:, and
// the tokens are only handed back to it.
unsafe impl Send for Observers {}

impl Observers {
	/// Call `changed` on each `name` posted to `center`, on the posting thread.
	pub fn observe(
		&mut self,
		center: &objc2_foundation::NSNotificationCenter,
		name: &NSNotificationName,
		changed: impl Fn() + 'static,
	) {
		let block = block2::RcBlock::new(move |_: NonNull<NSNotification>| changed());
		// SAFETY: the block is copied by the center and takes the declared argument.
		let token = unsafe { center.addObserverForName_object_queue_usingBlock(Some(name), None, None, &block) };
		self.0.push((center.retain(), token));
	}
}

impl Drop for Observers {
	fn drop(&mut self) {
		for (center, token) in self.0.drain(..) {
			// SAFETY: `token` came from this center's addObserverForName.
			unsafe { center.removeObserver(token.as_ref()) };
		}
	}
}

/// Lets frames out at most one per interval, for a capture asking a lower rate
/// than its source delivers. The source keeps its own rate: slowing a camera's
/// frame duration would slow every other capture of it in this process.
pub(super) struct Pace {
	interval: Duration,
	next: kio::clock::Instant,
}

impl Pace {
	/// A pace for `framerate`, or `None` to let every frame out.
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
