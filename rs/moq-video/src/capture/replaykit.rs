//! This app's own screen through ReplayKit (iOS), the zero-copy path.
//!
//! `RPScreenRecorder`'s in-app capture hands each picture the app draws to a
//! block as an IOSurface-backed `CMSampleBuffer`, which goes out as a
//! [`Surface::PixelBuffer`](crate::frame::Surface::PixelBuffer) with no copy.
//! The recorder delivers only when the picture changes, so the channel repeats
//! the last one through a still screen, as ScreenCaptureKit's does on macOS. A
//! requested frame rate paces the changes in the channel, which keeps the
//! newest of those arriving early, since the recorder has no rate to set.
//!
//! Pictures arrive upright, sized to the app's orientation when recording
//! started, which the system holds while it records, so the stream reports no
//! turn.
//!
//! The lifecycle is the recorder's, one per process. Starting asks the user
//! through a system prompt; refusing ends the capture with
//! [`Error::PermissionDenied`]. Pictures stop while the app is in the
//! background, and so do the repeats, so an encoder the system suspends there
//! is not fed; they resume on return, which the reader sees as a pause. A
//! recorder that stops on its own for a reason that passes (a phone call, the
//! system going dormant) pauses the same way until the app is active and the
//! recorder available again, then ends the stream with the recoverable `None`,
//! so a publish reopens it. Dropping the stream stops the recorder, and the
//! next open waits for that stop to finish before starting again; a stream
//! dropped while the prompt is up stops the recorder once the prompt is
//! answered.
//!
//! The whole device's screen, the other apps included, needs a broadcast upload
//! extension, a separate process this module does not cover.

use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, MainThreadMarker, define_class, msg_send, sel};
use objc2_core_media::CMSampleBuffer;
use objc2_foundation::{NSError, NSNotification, NSNotificationCenter};
use objc2_replay_kit::{
	RPRecordingErrorCode, RPRecordingErrorDomain, RPSampleBufferType, RPScreenRecorder, RPScreenRecorderDelegate,
};
use objc2_ui_kit::{
	UIApplication, UIApplicationDidBecomeActiveNotification, UIApplicationDidEnterBackgroundNotification,
	UIApplicationState, UIApplicationWillResignActiveNotification,
};

use super::surface::surface_frame;
use super::{Config, FrameChannel, Source, Stream};
use crate::Error;

/// How long to wait for the user to answer the screen-recording prompt.
const ACCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Where this process's one recorder is in its life.
enum Recorder {
	/// Not capturing: free to start.
	Idle,
	/// A stream asked it to start and awaits the answer, such as at the prompt.
	Starting,
	/// A stream holds it, started.
	Capturing,
	/// A stream holds it, but its start was refused, so nothing of ours is
	/// recording and a drop stops nothing, such as the host app's own recording.
	Refused,
	/// Its stream was dropped while the start was still pending, such as at the
	/// prompt: the start's answer stops it, then turns the flag true.
	Abandoned(kio::Producer<bool>, kio::Consumer<bool>),
	/// A dropped stream asked it to stop, which turns true once it has.
	Stopping(kio::Consumer<bool>),
}

static RECORDER: Mutex<Recorder> = Mutex::new(Recorder::Idle);

/// Capture this app's screen, the only display iOS has.
pub(super) async fn open(config: &Config, id: Option<&str>) -> Result<Stream, Error> {
	if let Some(id) = id {
		return Err(Error::SourceUnavailable(format!(
			"no display with id {id}; iOS captures this app's own screen, the default display"
		)));
	}
	// Before taking the recorder, since a claim dropped before its start was
	// issued would wait for that start's answer.
	if !recorder_available() {
		return Err(Error::SourceUnavailable(
			"screen recording is unavailable, such as during AirPlay or a screen mirror".to_string(),
		));
	}
	let claim = Claim::take().await?;

	let chan = match config.framerate {
		Some(rate) => FrameChannel::paced(Duration::from_secs_f64(1.0 / rate.as_f64())),
		None => FrameChannel::repeating(Duration::ZERO),
	};
	let started = start(chan.clone());
	let (lifecycle, started) = match kio::clock::timeout(ACCESS_TIMEOUT, started).await {
		Ok(Ok((lifecycle, result))) => (Some(lifecycle), result),
		Ok(Err(_)) => (
			None,
			Err(Error::SourceUnavailable(
				"screen recorder never answered the start".to_string(),
			)),
		),
		Err(_) => (
			None,
			Err(Error::PermissionDenied(format!(
				"timed out after {ACCESS_TIMEOUT:?} waiting for the screen-recording prompt"
			))),
		),
	};
	started?;

	// The first picture gives the size. None arrives while the app is in the
	// background, which a capture rides out like any pause, so this waits for
	// as long as the caller does.
	let first = match chan.recv().await? {
		Some(frame) => frame,
		None => {
			return Err(Error::SourceUnavailable(
				"the screen recorder stopped before its first picture".to_string(),
			));
		}
	};
	let crate::Size { width, height } = first.size();
	tracing::info!(width, height, "opened screen (ReplayKit)");

	let label = Source::Display(super::DisplaySelection::default()).label();
	// The lifecycle drops first, so it no longer follows the recorder the claim stops.
	let backend = Box::new((lifecycle, claim));
	Ok(Stream::new(chan, width, height, None, label, Some(first), backend))
}

/// Ask the recorder to start capturing into `chan`, resolving to the observer
/// following the app's lifecycle for it and whether it started.
///
/// On the main queue, where ReplayKit shows its prompt and UIKit reports the
/// app's state. The blocks are made there too, since a block is not `Send`.
fn start(chan: Arc<FrameChannel>) -> tokio::sync::oneshot::Receiver<(Lifecycle, Result<(), Error>)> {
	let (tx, rx) = tokio::sync::oneshot::channel();
	DispatchQueue::main().exec_async(move || {
		let mtm = MainThreadMarker::new().expect("the main queue runs on the main thread");
		let active = UIApplication::sharedApplication(mtm).applicationState() == UIApplicationState::Active;
		let resume = Arc::new(Resume::new(chan.clone(), active));
		let pending = Mutex::new(Some((tx, Lifecycle::observe(resume.clone()))));
		let completed = RcBlock::new(move |error: *mut NSError| {
			// SAFETY: ReplayKit passes a valid error or null.
			let result = match unsafe { error.as_ref() } {
				None => Ok(()),
				Some(error) => Err(start_error(error)),
			};
			let Some((tx, lifecycle)) = pending.lock().unwrap().take() else {
				return;
			};
			let mut recorder = RECORDER.lock().unwrap();
			match std::mem::replace(&mut *recorder, Recorder::Capturing) {
				Recorder::Abandoned(done, stopping) => {
					// Unregistered ahead of the stop, both on the main queue.
					drop(lifecycle);
					if result.is_ok() {
						*recorder = Recorder::Stopping(stopping);
						drop(recorder);
						stop(done);
					} else {
						*recorder = Recorder::Idle;
						drop(recorder);
						finish(done);
					}
				}
				_ => {
					if result.is_err() {
						*recorder = Recorder::Refused;
					}
					drop(recorder);
					let _ = tx.send((lifecycle, result));
				}
			}
		});
		let captured = RcBlock::new(
			move |sample: NonNull<CMSampleBuffer>, kind: RPSampleBufferType, error: *mut NSError| {
				// SAFETY: ReplayKit passes a valid error or null.
				if let Some(error) = unsafe { error.as_ref() } {
					stopped(&resume, error, recorder_available());
					return;
				}
				if kind != RPSampleBufferType::Video {
					return;
				}
				// SAFETY: the buffer is valid for the duration of this call.
				if let Some(surface) = surface_frame(unsafe { sample.as_ref() }) {
					chan.push(surface);
				}
			},
		);
		// SAFETY: both blocks take the declared arguments, and the recorder
		// copies them.
		unsafe {
			RPScreenRecorder::sharedRecorder()
				.startCaptureWithHandler_completionHandler(Some(&captured), Some(&completed));
		}
	});
	rx
}

/// Whether the shared recorder can record now: not during AirPlay, a screen
/// mirror, or a call.
fn recorder_available() -> bool {
	// SAFETY: the shared recorder is valid for the life of the process.
	unsafe { RPScreenRecorder::sharedRecorder().isAvailable() }
}

/// The error a recorder that refused to start reports.
fn start_error(error: &NSError) -> Error {
	let reason = error.localizedDescription().to_string();
	match recording_code(error) {
		Some(RPRecordingErrorCode::UserDeclined) => Error::PermissionDenied(format!("screen recording: {reason}")),
		Some(RPRecordingErrorCode::Disabled) => Error::PermissionDenied(format!(
			"screen recording is disabled, such as by Screen Time: {reason}"
		)),
		_ => Error::SourceUnavailable(format!("screen recording: {reason}")),
	}
}

/// Settle a recorder that stopped mid-capture: when the cause passes on its
/// own, pause until it can start again, then end the stream for a reopen; else
/// end it with the error.
fn stopped(resume: &Resume, error: &NSError, available: bool) {
	match recording_code(error) {
		Some(code) if transient(code) => {
			tracing::warn!(
				code = code.0,
				"screen recorder stopped; reopening once it can start again"
			);
			resume.stopped(available);
		}
		_ => {
			let error = start_error(error);
			tracing::warn!(%error, "screen recorder failed");
			resume.chan.fail(error);
		}
	}
}

/// Whether a recorder that stopped with `code` would start again once the
/// cause passes: a call, the device sleeping, CarPlay, or the media server.
fn transient(code: RPRecordingErrorCode) -> bool {
	[
		RPRecordingErrorCode::Interrupted,
		RPRecordingErrorCode::SystemDormancy,
		RPRecordingErrorCode::ActivePhoneCall,
		RPRecordingErrorCode::CarPlay,
		RPRecordingErrorCode::FailedApplicationConnectionInterrupted,
		RPRecordingErrorCode::FailedMediaServicesFailure,
	]
	.contains(&code)
}

/// The ReplayKit code an error carries, or `None` from another domain.
fn recording_code(error: &NSError) -> Option<RPRecordingErrorCode> {
	// SAFETY: a framework-provided static string.
	let domain = unsafe { RPRecordingErrorDomain };
	(*error.domain() == *domain).then(|| RPRecordingErrorCode(error.code()))
}

/// What brings a paused capture back: the app active again and the recorder
/// available. Its events come from the main queue and ReplayKit's own.
struct Resume {
	chan: Arc<FrameChannel>,
	active: AtomicBool,
	/// The recorder stopped for a passing cause and waits to reopen.
	waiting: AtomicBool,
}

impl Resume {
	fn new(chan: Arc<FrameChannel>, active: bool) -> Self {
		Self {
			chan,
			active: AtomicBool::new(active),
			waiting: AtomicBool::new(false),
		}
	}

	/// The app went to the background, where its pictures stop: stop repeating
	/// the last too, so nothing feeds an encoder the system suspends there.
	fn backgrounded(&self) {
		self.chan.forget();
	}

	fn set_active(&self, active: bool, available: bool) {
		self.active.store(active, Ordering::SeqCst);
		self.check(available);
	}

	/// The recorder stopped for a passing cause: pause until it can start again.
	fn stopped(&self, available: bool) {
		self.chan.forget();
		self.waiting.store(true, Ordering::SeqCst);
		self.check(available);
	}

	/// End the stream for a reopen once a stopped recorder can start again.
	fn check(&self, available: bool) {
		if available && self.active.load(Ordering::SeqCst) && self.waiting.swap(false, Ordering::SeqCst) {
			self.chan.close();
		}
	}
}

define_class!(
	#[unsafe(super(NSObject))]
	#[name = "MoqVideoScreenLifecycle"]
	#[ivars = Arc<Resume>]
	struct LifecycleObserver;

	unsafe impl NSObjectProtocol for LifecycleObserver {}

	unsafe impl RPScreenRecorderDelegate for LifecycleObserver {
		#[unsafe(method(screenRecorderDidChangeAvailability:))]
		fn did_change_availability(&self, recorder: &RPScreenRecorder) {
			// SAFETY: ReplayKit passes the shared recorder.
			self.ivars().check(unsafe { recorder.isAvailable() });
		}
	}

	impl LifecycleObserver {
		#[unsafe(method(moqDidEnterBackground:))]
		fn did_enter_background(&self, _notification: &NSNotification) {
			self.ivars().backgrounded();
		}

		#[unsafe(method(moqWillResignActive:))]
		fn will_resign_active(&self, _notification: &NSNotification) {
			self.ivars().set_active(false, recorder_available());
		}

		#[unsafe(method(moqDidBecomeActive:))]
		fn did_become_active(&self, _notification: &NSNotification) {
			self.ivars().set_active(true, recorder_available());
		}
	}
);

/// One capture's observer of the app's lifecycle and the recorder's
/// availability, registered on the main queue and unregistered there on drop.
struct Lifecycle(Retained<LifecycleObserver>);

// SAFETY: the observer is registered and unregistered only on the main queue;
// elsewhere it is only held, and its ivars are `Sync`.
unsafe impl Send for Lifecycle {}

impl Lifecycle {
	/// Follow the app and the recorder for `resume`. On the main queue.
	fn observe(resume: Arc<Resume>) -> Self {
		let observer: Retained<LifecycleObserver> = {
			let this = LifecycleObserver::alloc().set_ivars(resume);
			unsafe { msg_send![super(this), init] }
		};
		let center = NSNotificationCenter::defaultCenter();
		let target: &AnyObject = &observer;
		// SAFETY: `Drop` removes the observer before it is released, and every
		// selector is defined on its class taking the notification. The recorder
		// holds its delegate weakly, and `Drop` clears it.
		unsafe {
			center.addObserver_selector_name_object(
				target,
				sel!(moqDidEnterBackground:),
				Some(UIApplicationDidEnterBackgroundNotification),
				None,
			);
			center.addObserver_selector_name_object(
				target,
				sel!(moqWillResignActive:),
				Some(UIApplicationWillResignActiveNotification),
				None,
			);
			center.addObserver_selector_name_object(
				target,
				sel!(moqDidBecomeActive:),
				Some(UIApplicationDidBecomeActiveNotification),
				None,
			);
			RPScreenRecorder::sharedRecorder().setDelegate(Some(ProtocolObject::from_ref(&*observer)));
		}
		Self(observer)
	}
}

impl Drop for Lifecycle {
	fn drop(&mut self) {
		struct Teardown(Retained<LifecycleObserver>);
		// SAFETY: as `Lifecycle`'s.
		unsafe impl Send for Teardown {}
		let teardown = Teardown(self.0.clone());
		// Queued ahead of the claim's stop, so the next capture's start, which
		// waits for that stop, finds the delegate cleared.
		DispatchQueue::main().exec_async(move || {
			let Teardown(observer) = teardown;
			// SAFETY: registered on this queue in `observe`.
			unsafe {
				NSNotificationCenter::defaultCenter().removeObserver(&observer);
				RPScreenRecorder::sharedRecorder().setDelegate(None);
			}
		});
	}
}

/// A stream's hold on the recorder, which stops it on drop.
struct Claim;

impl Claim {
	/// Take the recorder, once a stop a dropped stream asked for has finished.
	async fn take() -> Result<Self, Error> {
		loop {
			let stopping = {
				let mut recorder = RECORDER.lock().unwrap();
				match &*recorder {
					Recorder::Idle => {
						*recorder = Recorder::Starting;
						return Ok(Self);
					}
					Recorder::Starting | Recorder::Capturing | Recorder::Refused => {
						return Err(Error::SourceUnavailable(
							"this app's screen is already being captured".to_string(),
						));
					}
					Recorder::Abandoned(_, done) | Recorder::Stopping(done) => done.clone(),
				}
			};
			let _ = stopping
				.wait(|done| match **done {
					true => std::task::Poll::Ready(()),
					false => std::task::Poll::Pending,
				})
				.await;
		}
	}
}

impl Drop for Claim {
	fn drop(&mut self) {
		let done = kio::Producer::new(false);
		let mut recorder = RECORDER.lock().unwrap();
		match *recorder {
			// The start's answer stops it.
			Recorder::Starting => {
				let stopping = done.consume();
				*recorder = Recorder::Abandoned(done, stopping);
			}
			Recorder::Refused => *recorder = Recorder::Idle,
			_ => {
				*recorder = Recorder::Stopping(done.consume());
				drop(recorder);
				stop(done);
			}
		}
	}
}

/// Stop the recorder on the main queue, then mark it idle and `done`.
fn stop(done: kio::Producer<bool>) {
	DispatchQueue::main().exec_async(move || {
		let done = Mutex::new(Some(done));
		let stopped = RcBlock::new(move |error: *mut NSError| {
			// SAFETY: ReplayKit passes a valid error or null.
			if let Some(error) = unsafe { error.as_ref() } {
				tracing::debug!(error = %error.localizedDescription(), "screen recorder stop");
			}
			// Idle again whether the stop succeeded or found nothing to stop.
			let mut recorder = RECORDER.lock().unwrap();
			if matches!(*recorder, Recorder::Stopping(_)) {
				*recorder = Recorder::Idle;
			}
			drop(recorder);
			if let Some(done) = done.lock().unwrap().take() {
				finish(done);
			}
		});
		// SAFETY: the block takes the declared argument, and the recorder copies it.
		unsafe { RPScreenRecorder::sharedRecorder().stopCaptureWithHandler(Some(&stopped)) };
	});
}

/// Mark a stop finished, waking a stream waiting to take the recorder.
fn finish(done: kio::Producer<bool>) {
	if let Ok(mut done) = done.write() {
		*done = true;
	}
}

/// The recorder's errors, posted the way ReplayKit hands them over, sorted into
/// a reopen or an end; no device, prompt, or recorder involved.
#[cfg(test)]
mod tests {
	use objc2::rc::Retained;

	use super::*;

	fn recording(code: RPRecordingErrorCode) -> Retained<NSError> {
		// SAFETY: a framework-provided static string.
		let domain = unsafe { RPRecordingErrorDomain };
		unsafe { NSError::errorWithDomain_code_userInfo(domain, code.0, None) }
	}

	#[test]
	fn a_declined_or_disabled_recorder_is_a_permission_error() {
		assert!(matches!(
			start_error(&recording(RPRecordingErrorCode::UserDeclined)),
			Error::PermissionDenied(_)
		));
		assert!(matches!(
			start_error(&recording(RPRecordingErrorCode::Disabled)),
			Error::PermissionDenied(_)
		));
		assert!(matches!(
			start_error(&recording(RPRecordingErrorCode::FailedToStart)),
			Error::SourceUnavailable(_)
		));
	}

	#[test]
	fn an_error_from_another_domain_is_no_recording_code() {
		let domain = objc2_foundation::NSString::from_str("SomeOtherDomain");
		let error =
			unsafe { NSError::errorWithDomain_code_userInfo(&domain, RPRecordingErrorCode::UserDeclined.0, None) };
		assert_eq!(recording_code(&error), None);
		assert!(matches!(start_error(&error), Error::SourceUnavailable(_)));
	}

	/// A call or a dormant device stops the recorder for a while, so once the
	/// app is active and the recorder available the stream ends cleanly and a
	/// publish reopens it.
	#[tokio::test]
	async fn a_passing_stop_ends_the_stream_for_a_reopen() {
		for code in [
			RPRecordingErrorCode::ActivePhoneCall,
			RPRecordingErrorCode::SystemDormancy,
			RPRecordingErrorCode::Interrupted,
		] {
			let resume = Resume::new(FrameChannel::new(), true);
			stopped(&resume, &recording(code), true);
			assert!(matches!(resume.chan.recv().await, Ok(None)), "{code:?}");
		}
	}

	/// A recorder stopped while the app is in the background or the recorder is
	/// unavailable, as during the call that stopped it, reopens only once both
	/// pass, since a start then would fail for good.
	#[tokio::test]
	async fn a_passing_stop_waits_for_the_app_and_the_recorder() {
		let resume = Resume::new(FrameChannel::new(), false);
		stopped(&resume, &recording(RPRecordingErrorCode::ActivePhoneCall), false);
		assert!(futures::poll!(std::pin::pin!(resume.chan.recv())).is_pending());
		resume.set_active(true, false);
		assert!(futures::poll!(std::pin::pin!(resume.chan.recv())).is_pending());
		resume.check(true);
		assert!(matches!(resume.chan.recv().await, Ok(None)));
	}

	/// An app that merely turns active, with no stopped recorder, keeps its stream.
	#[tokio::test]
	async fn becoming_active_keeps_a_running_stream() {
		let resume = Resume::new(FrameChannel::new(), false);
		resume.set_active(true, true);
		assert!(futures::poll!(std::pin::pin!(resume.chan.recv())).is_pending());
	}

	#[tokio::test]
	async fn a_lasting_stop_ends_the_stream_with_its_error() {
		let resume = Resume::new(FrameChannel::new(), true);
		stopped(&resume, &recording(RPRecordingErrorCode::UserDeclined), true);
		assert!(matches!(resume.chan.recv().await, Err(Error::PermissionDenied(_))));
		let resume = Resume::new(FrameChannel::new(), true);
		stopped(&resume, &recording(RPRecordingErrorCode::Entitlements), true);
		assert!(matches!(resume.chan.recv().await, Err(Error::SourceUnavailable(_))));
	}
}
