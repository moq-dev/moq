//! Main-run-loop checks and notification observers shared by macOS capture watches.

use std::ptr::NonNull;
use std::sync::Mutex;
use std::task::Poll;

use objc2::Message;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CFRunLoop, kCFRunLoopCommonModes};
use objc2_foundation::{NSNotification, NSNotificationName, NSObjectProtocol};

use crate::Error;

/// How long [`main_run_loop`] waits for the main run loop to take a turn.
const MAIN_RUN_LOOP: std::time::Duration = std::time::Duration::from_secs(5);

/// Fail unless the main run loop is running, naming `what` needs it.
pub(super) async fn main_run_loop(what: &str) -> Result<(), Error> {
	let refused = || {
		Error::Unsupported(format!(
			"{what} on macOS needs the main run loop running, as an app's is, since the system reports those changes through it"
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

enum MainLoop {
	Running,
	Probe(kio::Consumer<bool>),
}

static PROBE: Mutex<Option<kio::Consumer<bool>>> = Mutex::new(None);

fn main_loop() -> Option<MainLoop> {
	let main = CFRunLoop::main()?;
	if main.current_mode().is_some() {
		return Some(MainLoop::Running);
	}
	let mut probe = PROBE.lock().unwrap();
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

type Token = Retained<ProtocolObject<dyn NSObjectProtocol>>;

// SAFETY: NSNotificationCenter is thread-safe, including removeObserver:, and
// the tokens are only handed back to it.
unsafe impl Send for Observers {}

impl Observers {
	/// Call `changed` on each `name` posted to `center`, on the posting thread.
	pub(super) fn observe(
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
