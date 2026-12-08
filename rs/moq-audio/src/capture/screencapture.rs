//! System (desktop) audio capture via ScreenCaptureKit (macOS).
//!
//! macOS has no "loopback" input device, so everything the machine is playing is
//! captured through ScreenCaptureKit: the same API as screen capture, configured
//! with `capturesAudio` and an audio-only output. The video side of the stream is
//! still started (SCK has no audio-only mode), so it's pinned to a tiny frame at
//! a low rate and its samples are dropped.
//!
//! Like the mic path, buffers arrive on a dispatch queue and are forwarded to a
//! bounded async channel, so dropping the capture future releases the stream.
//!
//! The capture itself isn't covered by tests: it needs the Screen Recording
//! TCC grant and a real display, so it can't run headless.

use std::sync::Mutex;
use std::time::Duration;

use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use moq_net::clock::Instant;
use objc2::rc::Retained;
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_core_audio_types::{
	AudioBuffer, AudioBufferList, AudioStreamBasicDescription, kAudioFormatFlagIsBigEndian, kAudioFormatFlagIsFloat,
	kAudioFormatLinearPCM,
};
use objc2_core_media::{CMAudioFormatDescriptionGetStreamBasicDescription, CMSampleBuffer, CMTime};
use objc2_foundation::{NSArray, NSError, NSObject, NSObjectProtocol};
use objc2_screen_capture_kit::{
	SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
	SCStreamOutputType, SCWindow,
};
use tokio::sync::oneshot;

use crate::Error;

use super::{Layout, Samples, channel, unstamped};

/// SCK's audio defaults, used when the caller doesn't pin a format.
const DEFAULT_SAMPLE_RATE: u32 = 48_000;
const DEFAULT_CHANNELS: u32 = 2;

/// The stream still captures video, so ask for the smallest, slowest frame we
/// can and never read it.
const IDLE_VIDEO_SIZE: usize = 2;
const IDLE_VIDEO_FPS: i32 = 1;

const FIRST_BUFFER_TIMEOUT: Duration = Duration::from_secs(5);
const ASYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// One delivered buffer: interleaved `f32` PCM plus the channel count SCK
/// actually used, which `open` checks against the one we asked for.
struct Buffer {
	samples: Vec<f32>,
	channels: u32,
	/// When its first sample was captured, placed by [`unstamped`] to end when the handler
	/// received it. Stamped there rather than when read, so a buffer still queued when a
	/// publication unmutes reads as captured before the unmute.
	captured: Instant,
}

/// An open system-audio capture, read buffer-by-buffer via [`read`](Self::read).
pub(crate) struct SystemAudio {
	rx: channel::Receiver<Buffer>,
	/// The first buffer, captured during [`open`](Self::open) so a missing screen
	/// recording grant is an error rather than a silent hang.
	pending: Option<Buffer>,
	layout: Layout,
	_guard: StreamGuard,
}

impl SystemAudio {
	/// The format system audio will be captured at. SCK resamples to whatever we
	/// ask for, so this is exactly what `config` requested (or the defaults), and
	/// needs no open.
	pub(super) fn format(sample_rate: Option<u32>, channels: Option<u32>) -> Layout {
		Layout {
			sample_rate: sample_rate.unwrap_or(DEFAULT_SAMPLE_RATE),
			channels: channels.unwrap_or(DEFAULT_CHANNELS),
		}
	}

	/// Open (and start) system audio capture.
	pub(super) async fn open(sample_rate: Option<u32>, channels: Option<u32>) -> Result<Self, Error> {
		let layout = Self::format(sample_rate, channels);
		let (sample_rate, channels) = (layout.sample_rate, layout.channels);

		// Scoped so the listing, which is not `Send`, is released before the next await.
		let (guard, mut rx) = {
			let content = shareable_content().await?;
			build(&content, sample_rate, channels)?
		};
		start_capture(&guard.stream).await?;

		let pending = match kio::clock::timeout(FIRST_BUFFER_TIMEOUT, rx.recv()).await {
			Ok(Some(buffer)) => buffer,
			Ok(None) => {
				return Err(Error::Capture("system audio stopped before any samples".into()));
			}
			Err(_) => {
				return Err(Error::Capture(format!(
					"no system audio within {FIRST_BUFFER_TIMEOUT:?} (screen recording permission?)"
				)));
			}
		};

		// The catalog is built from the requested format before this opens, so a
		// backend that quietly picked a different layout would hand the encoder
		// wrong-shaped frames. Fail loudly instead.
		if pending.channels != channels {
			return Err(Error::Unsupported(format!(
				"system audio delivered {} channels, not the {channels} requested",
				pending.channels
			)));
		}

		tracing::info!(sample_rate, channels, "opened system audio (ScreenCaptureKit)");

		Ok(Self {
			rx,
			pending: Some(pending),
			layout,
			_guard: guard,
		})
	}

	/// The PCM layout requested from ScreenCaptureKit.
	pub(super) fn layout(&self) -> Layout {
		self.layout
	}

	/// Await the next buffer, or `None` once the stream stops. Cancel-safe: drop
	/// the future to stop reading.
	pub(super) async fn read(&mut self) -> Option<Samples> {
		if let Some(buffer) = self.pending.take() {
			return Some(Samples::timed(buffer.samples, false, 0, buffer.captured));
		}

		let buffer = self.rx.recv().await?;
		let dropped = self.rx.gap();
		Some(Samples::timed(
			buffer.samples,
			dropped.is_some(),
			dropped.unwrap_or(0),
			buffer.captured,
		))
	}
}

/// Build the system-audio stream for the first display, without starting it.
fn build(
	content: &SCShareableContent,
	sample_rate: u32,
	channels: u32,
) -> Result<(StreamGuard, channel::Receiver<Buffer>), Error> {
	// The filter picks which audio is captured; a display filter means
	// "everything playing on that screen", i.e. the whole system.
	let displays = unsafe { content.displays() };
	if displays.count() == 0 {
		return Err(Error::Capture("no display to capture system audio from".into()));
	}
	let display = displays.objectAtIndex(0);
	let excluded = NSArray::<SCWindow>::new();
	let filter =
		unsafe { SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &excluded) };

	let configuration = unsafe { SCStreamConfiguration::new() };
	unsafe {
		configuration.setCapturesAudio(true);
		configuration.setSampleRate(sample_rate as isize);
		configuration.setChannelCount(channels as isize);
		// Otherwise anything we play back ourselves would feed straight back in.
		configuration.setExcludesCurrentProcessAudio(true);
		configuration.setWidth(IDLE_VIDEO_SIZE);
		configuration.setHeight(IDLE_VIDEO_SIZE);
		configuration.setMinimumFrameInterval(CMTime::new(1, IDLE_VIDEO_FPS));
	}

	let (tx, rx) = channel::bounded::<Buffer>();
	let delegate = Delegate::new(tx);
	let dispatch = DispatchQueue::new("dev.moq.audio.system", None);

	// Registered as the stream's delegate as well as its output, so a stream
	// that stops on its own (a revoked grant, a display going away) closes the
	// channel instead of leaving `read` parked forever.
	let stream = unsafe {
		SCStream::initWithFilter_configuration_delegate(
			SCStream::alloc(),
			&filter,
			&configuration,
			Some(ProtocolObject::from_ref(&*delegate)),
		)
	};
	unsafe {
		let proto = ProtocolObject::from_ref(&*delegate);
		stream
			.addStreamOutput_type_sampleHandlerQueue_error(proto, SCStreamOutputType::Audio, Some(&dispatch))
			.map_err(|e| Error::Capture(format!("add audio output: {e:?}")))?;
	}

	let guard = StreamGuard {
		stream,
		_delegate: delegate,
		_dispatch: dispatch,
	};
	Ok((guard, rx))
}

/// Stops the stream when the capture owner is dropped, which ends the delegate
/// callbacks and so closes the channel.
struct StreamGuard {
	stream: Retained<SCStream>,
	_delegate: Retained<Delegate>,
	_dispatch: DispatchRetained<DispatchQueue>,
}

// SAFETY: invariant: only two calls go through these fields. `SystemAudio::open`
// calls `startCapture` on `stream` synchronously, in the same poll that `build`
// created the guard (the returned future holds no reference to it), and `Drop`
// calls `stopCaptureWithCompletionHandler(None)`. Keep it that way: any new use
// of a field must itself be safe from any thread. Moving the guard to another
// thread then only moves the `stopCapture` call and the releases:
// - `stopCapture` is an asynchronous request that ScreenCaptureKit accepts from
//   any thread.
// - `Delegate` is already called on `_dispatch` while the guard lives elsewhere,
//   and its only state, a `Mutex<Option<Sender>>`, is `Send + Sync`, so its last
//   release (and dealloc) may happen on any thread.
// - `Retained`/`DispatchRetained` release via atomic reference counts.
// Only `Send` is claimed, not `Sync`. This keeps the capture future `Send`, so it
// can be spawned on a multi-threaded runtime.
unsafe impl Send for StreamGuard {}

impl Drop for StreamGuard {
	fn drop(&mut self) {
		unsafe { self.stream.stopCaptureWithCompletionHandler(None) };
	}
}

/// Pull the PCM out of an audio `CMSampleBuffer` as interleaved `f32`, plus the
/// channel count it actually carried.
///
/// SCK hands back non-interleaved (planar) float samples: one buffer per
/// channel. Opus wants them interleaved, so weave them here. Returns `None` if
/// the buffer isn't the float layout we asked for.
fn samples(sample_buffer: &CMSampleBuffer) -> Option<Buffer> {
	let received = Instant::now();
	// The bytes are read as `f32` below, so refuse anything the format
	// description doesn't say is native-endian 32-bit float.
	let format = unsafe { sample_buffer.format_description() }?;
	let asbd = unsafe { CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref() }?;
	if !is_f32(asbd) {
		return None;
	}

	// An AudioBufferList is variable-length (a flexible array of AudioBuffer), so
	// ask how big it needs to be, then hand back a buffer of exactly that size.
	let mut needed = 0usize;
	let status = unsafe {
		sample_buffer.audio_buffer_list_with_retained_block_buffer(
			&mut needed,
			std::ptr::null_mut(),
			0,
			None,
			None,
			0,
			std::ptr::null_mut(),
		)
	};
	if status != 0 || needed == 0 {
		return None;
	}

	// Backed by u64, not u8: an AudioBufferList holds a pointer and so needs
	// 8-byte alignment, which a Vec<u8> only guarantees by accident of the
	// allocator.
	let mut storage = vec![0u64; needed.div_ceil(size_of::<u64>())];
	let list = storage.as_mut_ptr().cast::<AudioBufferList>();
	// The block buffer owns the sample data, so it has to outlive the reads below.
	let mut block = std::ptr::null_mut();
	let status = unsafe {
		sample_buffer.audio_buffer_list_with_retained_block_buffer(
			std::ptr::null_mut(),
			list,
			needed,
			None,
			None,
			0,
			&mut block,
		)
	};
	if status != 0 {
		return None;
	}
	// Retained by the call above; take ownership so it's released on return.
	let _block = unsafe { Retained::from_raw(block) };

	let count = unsafe { (*list).mNumberBuffers } as usize;
	// The list CoreMedia filled has to fit the storage it was sized for.
	let end =
		std::mem::offset_of!(AudioBufferList, mBuffers).checked_add(count.checked_mul(size_of::<AudioBuffer>())?)?;
	if count == 0 || end > needed {
		return None;
	}
	// `mBuffers` is declared as a 1-element array standing in for a C flexible
	// array member, so walk it as a slice of the real length.
	let buffers =
		unsafe { std::slice::from_raw_parts(std::ptr::addr_of!((*list).mBuffers).cast::<AudioBuffer>(), count) };

	let planes: Vec<&[f32]> = buffers.iter().map(plane).collect::<Option<_>>()?;

	// One buffer means it's already interleaved, and that buffer's own
	// mNumberChannels says how many are woven in; otherwise it's one plane per
	// channel and we weave them.
	let sample_rate = asbd.mSampleRate as u32;
	if let [only] = buffers {
		let frames = planes[0].len() / (only.mNumberChannels as usize).max(1);
		return Some(Buffer {
			samples: planes[0].to_vec(),
			channels: only.mNumberChannels,
			captured: unstamped(received, None, frames, sample_rate),
		});
	}

	let frames = planes.iter().map(|plane| plane.len()).min().unwrap_or(0);
	let mut out = Vec::with_capacity(frames * planes.len());
	for frame in 0..frames {
		for plane in &planes {
			out.push(plane[frame]);
		}
	}
	Some(Buffer {
		samples: out,
		channels: planes.len() as u32,
		captured: unstamped(received, None, frames, sample_rate),
	})
}

/// Whether `asbd` describes the samples [`samples`] reads: linear PCM of
/// native-endian 32-bit floats.
fn is_f32(asbd: &AudioStreamBasicDescription) -> bool {
	let big_endian = asbd.mFormatFlags & kAudioFormatFlagIsBigEndian != 0;
	asbd.mFormatID == kAudioFormatLinearPCM
		&& asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0
		&& asbd.mBitsPerChannel == 32
		&& big_endian == cfg!(target_endian = "big")
}

/// One buffer's samples, or `None` if its data isn't aligned for `f32`.
fn plane(buffer: &AudioBuffer) -> Option<&[f32]> {
	let data = buffer.mData.cast::<f32>();
	if data.is_null() {
		return Some(&[]);
	}
	if !data.is_aligned() {
		return None;
	}
	// SAFETY: the block buffer the caller holds owns `mDataByteSize` bytes at
	// `mData`, now known to be `f32`-aligned and of the float format.
	Some(unsafe { std::slice::from_raw_parts(data, buffer.mDataByteSize as usize / size_of::<f32>()) })
}

struct DelegateIvars {
	/// Dropped when the stream stops, which closes the channel and lets a parked
	/// `read` return `None` instead of hanging. Behind a lock because the stop and
	/// the sample callbacks arrive on different queues.
	tx: Mutex<Option<channel::Sender<Buffer>>>,
}

define_class!(
	#[unsafe(super(NSObject))]
	#[name = "MoqAudioSystemDelegate"]
	#[ivars = DelegateIvars]
	struct Delegate;

	unsafe impl NSObjectProtocol for Delegate {}

	unsafe impl SCStreamDelegate for Delegate {
		#[unsafe(method(stream:didStopWithError:))]
		unsafe fn did_stop(&self, _stream: &SCStream, error: &NSError) {
			tracing::warn!(error = %error.localizedDescription(), "system audio capture stopped");
			// Dropping the sender closes the channel, so a parked read returns.
			self.ivars().tx.lock().unwrap().take();
		}
	}

	unsafe impl SCStreamOutput for Delegate {
		#[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
		unsafe fn did_output(&self, _stream: &SCStream, sample_buffer: &CMSampleBuffer, kind: SCStreamOutputType) {
			// The stream also delivers the (unwanted) video frames; ignore them.
			if kind.0 != SCStreamOutputType::Audio.0 {
				return;
			}
			// `try_lock` so a delivery never parks: the only contender is the stop
			// callback, and a buffer that arrives while the stream is stopping is
			// one we'd drop anyway.
			if let Some(buffer) = samples(sample_buffer)
				&& let Ok(tx) = self.ivars().tx.try_lock()
				&& let Some(tx) = tx.as_ref()
			{
				let len = buffer.samples.len() as u64;
				tx.push(buffer, len);
			}
		}
	}
);

impl Delegate {
	fn new(tx: channel::Sender<Buffer>) -> Retained<Self> {
		let this = Self::alloc().set_ivars(DelegateIvars {
			tx: Mutex::new(Some(tx)),
		});
		unsafe { msg_send![super(this), init] }
	}
}

/// Await the async `getShareableContent` to find a display to attach to.
async fn shareable_content() -> Result<Retained<SCShareableContent>, Error> {
	let (tx, rx) = oneshot::channel::<Result<SendObj<SCShareableContent>, String>>();
	// The completion block is not `Send`; scope it so it is released before the await.
	{
		let tx = std::sync::Mutex::new(Some(tx));
		let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
			let result = match unsafe { Retained::retain(content) } {
				Some(content) => Ok(SendObj(content)),
				None => Err(error_message(error)),
			};
			if let Some(tx) = tx.lock().unwrap().take() {
				let _ = tx.send(result);
			}
		});
		unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
	}

	match kio::clock::timeout(ASYNC_TIMEOUT, rx).await {
		Ok(Ok(Ok(content))) => Ok(content.0),
		// Let ScreenCaptureKit handle consent first. Only diagnose the permission after it fails.
		Ok(Ok(Err(msg))) if !objc2_core_graphics::CGPreflightScreenCaptureAccess() => Err(Error::Capture(format!(
			"allow system audio capture in System Settings > Privacy & Security > Screen & System Audio Recording (Screen Recording on older macOS) ({msg})"
		))),
		Ok(Ok(Err(msg))) => Err(Error::Capture(format!("shareable content: {msg}"))),
		Ok(Err(_)) => Err(Error::Capture("shareable content handler dropped".into())),
		Err(_) => Err(Error::Capture(
			"timed out listing shareable content (screen recording permission?)".into(),
		)),
	}
}

/// Request `startCapture`, returning a future that resolves once it has started.
///
/// A plain fn so the future holds only the reply channel, not the stream,
/// which is not `Sync`.
fn start_capture(stream: &SCStream) -> impl Future<Output = Result<(), Error>> + Send + use<> {
	let (tx, rx) = oneshot::channel::<Option<String>>();
	// The completion block is not `Send`; scope it so it is released before the await.
	{
		let tx = std::sync::Mutex::new(Some(tx));
		let handler = RcBlock::new(move |error: *mut NSError| {
			let result = (!error.is_null()).then(|| error_message(error));
			if let Some(tx) = tx.lock().unwrap().take() {
				let _ = tx.send(result);
			}
		});
		unsafe { stream.startCaptureWithCompletionHandler(Some(&handler)) };
	}

	async move {
		match kio::clock::timeout(ASYNC_TIMEOUT, rx).await {
			Ok(Ok(None)) => Ok(()),
			Ok(Ok(Some(msg))) => Err(Error::Capture(format!("start system audio: {msg}"))),
			Ok(Err(_)) => Err(Error::Capture("start-capture handler dropped".into())),
			Err(_) => Err(Error::Capture("timed out starting system audio".into())),
		}
	}
}

fn error_message(error: *mut NSError) -> String {
	match unsafe { error.as_ref() } {
		Some(error) => error.localizedDescription().to_string(),
		None => "unknown error".to_string(),
	}
}

/// Carries a `Retained` from the completion handler's queue to the awaiting
/// task. The objc object is reference-counted and safe to move between threads.
struct SendObj<T>(Retained<T>);
unsafe impl<T> Send for SendObj<T> {}

#[cfg(test)]
mod tests {
	use super::*;

	fn asbd(format: u32, flags: u32, bits: u32) -> AudioStreamBasicDescription {
		AudioStreamBasicDescription {
			mSampleRate: 48_000.0,
			mFormatID: format,
			mFormatFlags: flags,
			mBytesPerPacket: bits / 8,
			mFramesPerPacket: 1,
			mBytesPerFrame: bits / 8,
			mChannelsPerFrame: 2,
			mBitsPerChannel: bits,
			mReserved: 0,
		}
	}

	/// Only native-endian 32-bit float PCM is read as `f32`; integer, 64-bit,
	/// byte-swapped, or compressed audio is refused rather than misread.
	#[test]
	fn reads_only_native_f32() {
		use objc2_core_audio_types::{
			kAudioFormatFlagIsNonInterleaved, kAudioFormatFlagIsPacked, kAudioFormatMPEG4AAC,
		};

		let float = kAudioFormatFlagIsFloat | kAudioFormatFlagIsPacked;
		assert!(is_f32(&asbd(kAudioFormatLinearPCM, float, 32)));
		assert!(is_f32(&asbd(
			kAudioFormatLinearPCM,
			float | kAudioFormatFlagIsNonInterleaved,
			32
		)));
		assert!(!is_f32(&asbd(kAudioFormatLinearPCM, kAudioFormatFlagIsPacked, 32)));
		assert!(!is_f32(&asbd(kAudioFormatLinearPCM, float, 64)));
		assert!(!is_f32(&asbd(kAudioFormatLinearPCM, float, 16)));
		assert!(!is_f32(&asbd(
			kAudioFormatLinearPCM,
			float | kAudioFormatFlagIsBigEndian,
			32
		)));
		assert!(!is_f32(&asbd(kAudioFormatMPEG4AAC, float, 32)));
	}

	/// A buffer whose data is not `f32`-aligned is refused rather than cast.
	#[test]
	fn refuses_misaligned_data() {
		let samples = [0.25f32, -0.5, 1.0];
		let buffer = |data: *const u8, bytes: usize| AudioBuffer {
			mNumberChannels: 1,
			mDataByteSize: bytes as u32,
			mData: data.cast_mut().cast(),
		};

		let aligned = buffer(samples.as_ptr().cast(), size_of_val(&samples));
		assert_eq!(plane(&aligned), Some(&samples[..]));

		let misaligned = buffer(samples.as_ptr().cast::<u8>().wrapping_add(1), 8);
		assert_eq!(plane(&misaligned), None);

		assert_eq!(plane(&buffer(std::ptr::null(), 0)), Some(&[][..]));
	}
}
