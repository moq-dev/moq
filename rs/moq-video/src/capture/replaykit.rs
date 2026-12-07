//! This app's own screen through ReplayKit (iOS), the zero-copy path.
//!
//! `RPScreenRecorder`'s in-app capture hands each picture the app draws to a
//! block as an IOSurface-backed `CMSampleBuffer`, which goes out as a
//! [`Surface::PixelBuffer`](crate::frame::Surface::PixelBuffer) with no copy.
//! The recorder delivers only when the picture changes, so the channel repeats
//! the last one through a still screen, as ScreenCaptureKit's does on macOS.
//!
//! The lifecycle is the recorder's, one per process. Starting asks the user
//! through a system prompt; refusing ends the capture with
//! [`Error::PermissionDenied`]. Pictures stop while the app is in the
//! background and resume on return, which the reader sees as a pause. A
//! recorder that stops on its own for a reason that passes (a phone call, the
//! system going dormant) ends the stream with the recoverable `None`, so a
//! publish reopens it. Dropping the stream stops the recorder, and the next
//! open waits for that stop to finish before starting again.
//!
//! The whole device's screen, the other apps included, needs a broadcast upload
//! extension, a separate process this module does not cover.

use std::ptr::NonNull;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2_core_foundation::{CFNumber, CFString};
use objc2_core_media::{CMGetAttachment, CMSampleBuffer};
use objc2_foundation::NSError;
use objc2_replay_kit::{
	RPRecordingErrorCode, RPRecordingErrorDomain, RPSampleBufferType, RPScreenRecorder, RPVideoSampleOrientationKey,
};

use super::apple::Pace;
use super::surface::surface_frame;
use super::{Config, FrameChannel, Rotation, Source, Stream};
use crate::Error;

/// How long to wait for the user to answer the screen-recording prompt.
const ACCESS_TIMEOUT: Duration = Duration::from_secs(60);

/// Where this process's one recorder is in its life.
enum Recorder {
	/// Not capturing: free to start.
	Idle,
	/// A stream holds it, from the moment it asked to start.
	Capturing,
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
	let claim = Claim::take().await?;

	// SAFETY: the shared recorder is valid for the life of the process.
	if !unsafe { RPScreenRecorder::sharedRecorder().isAvailable() } {
		return Err(Error::SourceUnavailable(
			"screen recording is unavailable, such as during AirPlay or a screen mirror".to_string(),
		));
	}

	let chan = FrameChannel::repeating(
		config
			.framerate
			.map(|rate| Duration::from_secs_f64(1.0 / rate.as_f64()))
			.unwrap_or_default(),
	);
	let rotation = Arc::new(Rotation::default());
	let started = start(chan.clone(), rotation.clone(), Pace::new(config.framerate));
	let started = match kio::clock::timeout(ACCESS_TIMEOUT, started).await {
		Ok(Ok(result)) => result,
		Ok(Err(_)) => Err(Error::SourceUnavailable(
			"screen recorder never answered the start".to_string(),
		)),
		Err(_) => Err(Error::PermissionDenied(format!(
			"timed out after {ACCESS_TIMEOUT:?} waiting for the screen-recording prompt"
		))),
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
	let stream = Stream::new(chan, width, height, None, label, Some(first), Box::new(claim));
	Ok(stream.with_rotation(rotation))
}

/// Ask the recorder to start capturing into `chan`, resolving to whether it did.
///
/// On the main queue, where ReplayKit shows its prompt. The blocks are made
/// there too, since a block is not `Send`.
fn start(
	chan: Arc<FrameChannel>,
	rotation: Arc<Rotation>,
	pace: Option<Mutex<Pace>>,
) -> tokio::sync::oneshot::Receiver<Result<(), Error>> {
	let (tx, rx) = tokio::sync::oneshot::channel();
	DispatchQueue::main().exec_async(move || {
		let tx = Mutex::new(Some(tx));
		let completed = RcBlock::new(move |error: *mut NSError| {
			// SAFETY: ReplayKit passes a valid error or null.
			let result = match unsafe { error.as_ref() } {
				None => Ok(()),
				Some(error) => Err(start_error(error)),
			};
			if let Some(tx) = tx.lock().unwrap().take() {
				let _ = tx.send(result);
			}
		});
		let pace = pace.map(Arc::new);
		let captured = RcBlock::new(
			move |sample: NonNull<CMSampleBuffer>, kind: RPSampleBufferType, error: *mut NSError| {
				// SAFETY: ReplayKit passes a valid error or null.
				if let Some(error) = unsafe { error.as_ref() } {
					stopped(&chan, error);
					return;
				}
				if kind != RPSampleBufferType::Video {
					return;
				}
				if let Some(pace) = &pace
					&& !pace.lock().unwrap().take(kio::clock::Instant::now())
				{
					return;
				}
				// SAFETY: the buffer is valid for the duration of this call.
				let sample = unsafe { sample.as_ref() };
				if let Some(orientation) = orientation(sample) {
					rotation.set_orientation(orientation);
				}
				if let Some(surface) = surface_frame(sample) {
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

/// The `CGImagePropertyOrientation` ReplayKit attached to a picture, if any.
fn orientation(sample: &CMSampleBuffer) -> Option<i32> {
	// SAFETY: a framework-provided static string.
	let key: &CFString = unsafe { RPVideoSampleOrientationKey }.as_ref();
	// SAFETY: a sample buffer is an attachment bearer, and a null mode pointer
	// is allowed.
	let value = unsafe { CMGetAttachment(sample, key, std::ptr::null_mut()) }?;
	value.downcast_ref::<CFNumber>()?.as_i32()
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

/// End `chan` for a recorder that stopped mid-capture: cleanly, for a reopen,
/// when the cause passes on its own, else with the error.
fn stopped(chan: &FrameChannel, error: &NSError) {
	match recording_code(error) {
		Some(code) if transient(code) => {
			tracing::warn!(code = code.0, "screen recorder stopped; reopening it");
			chan.close();
		}
		_ => {
			let error = start_error(error);
			tracing::warn!(%error, "screen recorder failed");
			chan.fail(error);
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
						*recorder = Recorder::Capturing;
						return Ok(Self);
					}
					Recorder::Capturing => {
						return Err(Error::SourceUnavailable(
							"this app's screen is already being captured".to_string(),
						));
					}
					Recorder::Stopping(done) => done.clone(),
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
		*RECORDER.lock().unwrap() = Recorder::Stopping(done.consume());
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
				if let Some(done) = done.lock().unwrap().take()
					&& let Ok(mut done) = done.write()
				{
					*done = true;
				}
			});
			// SAFETY: the block takes the declared argument, and the recorder copies it.
			unsafe { RPScreenRecorder::sharedRecorder().stopCaptureWithHandler(Some(&stopped)) };
		});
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

	/// A call or a dormant device stops the recorder for a while, so the stream
	/// ends cleanly and a publish reopens it.
	#[tokio::test]
	async fn a_passing_stop_ends_the_stream_for_a_reopen() {
		for code in [
			RPRecordingErrorCode::ActivePhoneCall,
			RPRecordingErrorCode::SystemDormancy,
			RPRecordingErrorCode::Interrupted,
		] {
			let chan = FrameChannel::new();
			stopped(&chan, &recording(code));
			assert!(matches!(chan.recv().await, Ok(None)), "{code:?}");
		}
	}

	#[tokio::test]
	async fn a_lasting_stop_ends_the_stream_with_its_error() {
		let chan = FrameChannel::new();
		stopped(&chan, &recording(RPRecordingErrorCode::UserDeclined));
		assert!(matches!(chan.recv().await, Err(Error::PermissionDenied(_))));
		let chan = FrameChannel::new();
		stopped(&chan, &recording(RPRecordingErrorCode::Entitlements));
		assert!(matches!(chan.recv().await, Err(Error::SourceUnavailable(_))));
	}
}
