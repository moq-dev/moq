//! Hardware H.264 / H.265 / AV1 decode backend via Android MediaCodec
//! (`AMediaCodec`).
//!
//! The inverse of the encode MediaCodec backend, and the one place the two
//! differ in shape: the decoder is configured with an `ImageReader`'s surface as
//! its output rather than with CPU output buffers. A decoded picture is then an
//! `AHardwareBuffer` a GL or Vulkan consumer imports directly, which is what
//! [`Surface::HardwareBuffer`] carries, and the read-back to I420 takes the row
//! and pixel strides off the image instead of guessing at the device's padding.
//! The ByteBuffer output path offers neither.
//!
//! Access units arrive Annex-B with the parameter sets inline ahead of each
//! keyframe (the front end converts avc1 / hvc1 for us), which MediaCodec takes
//! as-is, so no `csd-0` / `csd-1` configuration is needed and nothing here parses
//! an avcC record.
//!
//! The codec is fed access units and hands back output buffers in display order.
//! Releasing one for rendering propagates its presentation time to the image in
//! nanoseconds, so each acquired image carries its own timestamp even if the
//! surface drops an excessive frame.
//!
//! Frames hold slots in the reader's queue, so a consumer that hoards them
//! stalls decoding. That is the same trade the VideoToolbox and NVDEC backends
//! make: draw and drop. A hardware decoder may count every image a consumer
//! holds against an output budget smaller than the queue, so a flush hands its
//! tail out one picture per `receive` rather than collecting it all first.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use bytes::Bytes;
use moq_net::Timestamp;
use ndk::hardware_buffer::HardwareBufferUsage;
use ndk::media::image_reader::{AcquireResult, ImageFormat, ImageReader};
use ndk::media::media_codec::{self, DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodecDirection};
use ndk::media::media_format::MediaFormat;
use ndk::media_error::MediaError;

use super::submitted::Submitted;
use super::{Backend, Codec, Config, Stream};
use crate::frame::{
	Surface,
	android::{HardwareBuffer, Reader},
};
use crate::{Error, Frame};

pub(crate) const NAME: &str = "mediacodec";

/// The MIME types MediaCodec names the codecs by.
const MIME_H264: &str = "video/avc";
const MIME_H265: &str = "video/hevc";
const MIME_AV1: &str = "video/av01";

// `AMediaFormat` keys. The NDK ships them as `AMEDIAFORMAT_KEY_*` string
// constants that the `ndk` crate does not re-export; they are the same strings
// `android.media.MediaFormat` documents.
const KEY_MIME: &str = "mime";
const KEY_WIDTH: &str = "width";
const KEY_HEIGHT: &str = "height";
const KEY_ALLOW_FRAME_DROP: &str = "allow-frame-drop";
const KEY_LOW_LATENCY: &str = "low-latency";
const KEY_PRIORITY: &str = "priority";

/// `PRIORITY_REALTIME`: this is a live stream, not a file being played back.
const PRIORITY_REALTIME: i32 = 0;

/// `AMEDIACODEC_BUFFER_FLAG_CODEC_CONFIG`, likewise not re-exported by the `ndk`
/// crate.
const FLAG_CODEC_CONFIG: u32 = 2;
const FLAG_END_OF_STREAM: u32 = 4;

/// The size the reader's queue is created at.
///
/// Only a default: MediaCodec sets the real geometry on the window once it has
/// parsed the stream, and each image reports what it actually got, which is what
/// a frame's size comes from. Sized for the common case so the queue usually
/// does not have to reallocate.
const DEFAULT_SIZE: (i32, i32) = (1920, 1080);

/// How many decoded pictures the reader's queue holds.
///
/// It has to cover the decoder's reference pictures (4 or so for H.264), the
/// consumer's playout buffer, and whatever is in flight between them; anything
/// less and the decoder stalls waiting for a slot that a consumer holding two
/// frames could have freed.
const QUEUE_DEPTH: i32 = 8;

/// How long to wait for a free input buffer on each round.
const INPUT_TIMEOUT: Duration = Duration::from_millis(10);

/// Poll for decoded pictures without waiting. [`MediaCodec::decode`] drains on
/// both sides of every submission, so a picture that is not ready yet is
/// collected on the next access unit rather than waited for here.
const OUTPUT_TIMEOUT: Duration = Duration::ZERO;

/// How long each round of an end-of-stream drain waits for codec output or a
/// rendered image.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

/// How many rounds in a row a tail drain waits without the codec handing over
/// anything before giving up on a wedged codec.
const DRAIN_ROUNDS: u32 = 20;

/// How many rounds a submission spends freeing an input buffer before giving up.
const SUBMIT_ROUNDS: u32 = 20;

pub(crate) struct MediaCodec {
	/// Declared first so it is dropped first: the codec writes into the reader's
	/// queue, so it has to stop before the reader can go.
	codec: media_codec::MediaCodec,
	/// Shared with every frame handed out, since deleting the reader invalidates
	/// images already acquired from it.
	reader: Arc<Reader>,
	/// Woken by the reader when a rendered output becomes available. Rendering to
	/// a surface is asynchronous with respect to releasing the codec buffer, so
	/// the end-of-stream drain needs this rather than polling or sleeping.
	images: Arc<ImageSignal>,
	/// Last image-listener generation already observed by `collect`.
	image_generation: u64,
	/// Codec output buffers released for rendering but not yet acquired as images.
	pending_images: usize,
	/// Whether the codec holds a stream to drain, or failed for good.
	input: Input,
	/// Whether the last acquire found every slot held, so the stall is reported
	/// once on the way in rather than on every poll.
	stalled: bool,
	/// Access units the codec has taken, for the timestamp to give their
	/// pictures: it carries whole microseconds, which would change a
	/// [`Timestamp`] at its own scale.
	submitted: Submitted,
	/// Pictures acquired from the reader, waiting for `receive`.
	ready: VecDeque<Frame>,
}

/// Where the codec's input stands between flushes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
	/// Nothing has gone in since the codec started or was last flushed, so
	/// there is no tail to drain.
	Idle,
	/// Access units have gone in, so a flush signals end of stream.
	Fed,
	/// A flush signalled end of stream, and `receive` hands the tail out until
	/// the codec has returned all of it and is flushed for new input.
	Draining {
		/// The codec has handed back its end-of-stream buffer, so only images
		/// already released for rendering are still to come.
		ended: bool,
	},
	/// A drain failed, which may leave a render queued on the reader that the
	/// next stream would take for its own, so it refuses input for good.
	Failed,
}

impl Input {
	/// Fails once the codec can take no more input.
	fn check(self) -> Result<(), Error> {
		match self {
			Input::Failed => Err(Error::CodecGone(
				"the MediaCodec decoder failed a drain and takes no more input".into(),
			)),
			Input::Idle | Input::Fed | Input::Draining { .. } => Ok(()),
		}
	}
}

/// What one look at the codec's output found.
enum Dequeued {
	/// An output buffer or a format change, so there may be more.
	More,
	/// The end-of-stream buffer, released like any other.
	Ended,
	/// Nothing within the timeout.
	Empty,
}

/// How far [`MediaCodec::drain_tail`] goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Until {
	/// Until a picture is ready for `receive`, or the tail is done.
	Picture,
	/// Until the tail is done, every picture left queued for `receive`.
	Done,
}

#[derive(Default)]
struct ImageSignal {
	generation: Mutex<u64>,
	ready: Condvar,
}

impl ImageSignal {
	fn notify(&self) {
		let mut generation = self.generation.lock().unwrap_or_else(|e| e.into_inner());
		*generation = generation.wrapping_add(1);
		self.ready.notify_one();
	}

	fn current(&self) -> u64 {
		*self.generation.lock().unwrap_or_else(|e| e.into_inner())
	}

	fn wait(&self, generation: u64, timeout: Duration) -> u64 {
		let current = self.generation.lock().unwrap_or_else(|e| e.into_inner());
		let (current, _) = self
			.ready
			.wait_timeout_while(current, timeout, |current| *current == generation)
			.unwrap_or_else(|e| e.into_inner());
		*current
	}
}

impl MediaCodec {
	/// Open a decoder for `codec`.
	///
	/// `config` is accepted for signature parity: MediaCodec decodes at the
	/// stream's native size and has no scaler to point
	/// [`Config::scale_hint`](crate::decode::Config) at.
	pub(crate) fn open(stream: &Stream, _config: &Config) -> Result<Box<dyn Backend>, Error> {
		let codec = stream.codec;
		let mime = match codec {
			Codec::H264 => MIME_H264,
			Codec::H265 => MIME_H265,
			Codec::Av1 => MIME_AV1,
			other => {
				return Err(Error::codec(anyhow::anyhow!(
					"MediaCodec {} decode is not wired",
					other.label()
				)));
			}
		};

		// `GPU_SAMPLED_IMAGE` is what a consumer importing the buffer as a texture
		// needs; `CPU_READ_OFTEN` is what makes the read-back in
		// `Surface::into_i420` work at all, at the cost of a layout the device may
		// otherwise have tiled.
		let (width, height) = DEFAULT_SIZE;
		let mut reader = ImageReader::new_with_usage(
			width,
			height,
			ImageFormat::YUV_420_888,
			HardwareBufferUsage::GPU_SAMPLED_IMAGE | HardwareBufferUsage::CPU_READ_OFTEN,
			QUEUE_DEPTH,
		)
		.map_err(|e| reader_err("create an ImageReader", e))?;
		let images = Arc::new(ImageSignal::default());
		let ready = images.clone();
		reader
			.set_image_listener(Box::new(move |_| ready.notify()))
			.map_err(|e| reader_err("register the image listener", e))?;
		// A consumer may `AHardwareBuffer_acquire` the handle `HardwareBuffer::buffer`
		// lends, and Android requires a removal listener whenever that can happen.
		// The consumer's reference already keeps the allocation alive, so there is
		// no cleanup to perform in the notification itself.
		reader
			.set_buffer_removed_listener(Box::new(|_, _| {}))
			.map_err(|e| reader_err("register the buffer removal listener", e))?;
		let surface = reader.window().map_err(|e| reader_err("get the reader's window", e))?;

		let decoder = media_codec::MediaCodec::from_decoder_type(mime)
			.ok_or_else(|| Error::codec(anyhow::anyhow!("no MediaCodec decoder for {mime}")))?;
		let format = decoder_format(mime, width, height);
		decoder
			.configure(&format, Some(&surface), MediaCodecDirection::Decoder)
			.map_err(|e| codec_err("configure", e))?;
		decoder.start().map_err(|e| codec_err("start", e))?;

		tracing::info!(decoder = NAME, codec = codec.label(), "opened video decoder");
		Ok(Box::new(Self {
			codec: decoder,
			reader: Reader::shared(reader),
			images,
			image_generation: 0,
			pending_images: 0,
			input: Input::Idle,
			stalled: false,
			submitted: Submitted::default(),
			ready: VecDeque::new(),
		}))
	}

	/// Copy one access unit into a free input buffer.
	///
	/// Waits for a buffer rather than dropping the access unit when the codec has
	/// none free: a decoder that skips one produces a broken picture until the
	/// next keyframe, which is a far worse trade than the wait.
	fn submit(&mut self, access_unit: &[u8], timestamp: Timestamp) -> Result<(), Error> {
		let time = self.submitted.key(timestamp)?;

		for _ in 0..SUBMIT_ROUNDS {
			let queued = match self
				.codec
				.dequeue_input_buffer(INPUT_TIMEOUT)
				.map_err(|e| codec_err("dequeue an input buffer", e))?
			{
				DequeuedInputBufferResult::Buffer(mut buffer) => {
					let target = buffer.buffer_mut();
					if target.len() < access_unit.len() {
						let capacity = target.len();
						// Handed back empty: a dequeued buffer the codec never gets back
						// is one fewer for the rest of the stream.
						self.codec
							.queue_input_buffer(buffer, 0, 0, time, 0)
							.map_err(|e| codec_err("return an unused input buffer", e))?;
						return Err(Error::codec(anyhow::anyhow!(
							"MediaCodec input buffer is {capacity} bytes, needs {} for this access unit",
							access_unit.len()
						)));
					}
					// SAFETY: `target` is at least `access_unit.len()` bytes (checked
					// just above), the two are distinct allocations (a codec input buffer
					// and the caller's payload), and `MaybeUninit<u8>` shares the layout
					// of `u8`, so copying initialized bytes over it is what initializes
					// it.
					unsafe {
						std::ptr::copy_nonoverlapping(
							access_unit.as_ptr(),
							target.as_mut_ptr().cast::<u8>(),
							access_unit.len(),
						);
					}
					self.codec
						.queue_input_buffer(buffer, 0, access_unit.len(), time, 0)
						.map_err(|e| codec_err("queue an input buffer", e))?;
					self.submitted.remember(time, timestamp);
					self.input = Input::Fed;
					true
				}
				DequeuedInputBufferResult::TryAgainLater => false,
			};
			if queued {
				return Ok(());
			}

			// Every input buffer is still with the codec; collecting its output is
			// what frees one.
			self.drain(OUTPUT_TIMEOUT)?;
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec never freed an input buffer for an access unit"
		)))
	}

	/// Render every decoded picture the codec has ready and queue the images
	/// they turn into.
	fn drain(&mut self, timeout: Duration) -> Result<bool, Error> {
		loop {
			let dequeued = self.dequeue(timeout)?;
			// Eagerly, because releasing for rendering queues the picture into the
			// reader before it returns, so the image is normally there already and
			// waiting for the next access unit would add a frame of latency.
			self.collect()?;
			match dequeued {
				Dequeued::More => {}
				Dequeued::Ended => return Ok(true),
				Dequeued::Empty => return Ok(false),
			}
		}
	}

	/// Take one output buffer from the codec, releasing a picture to render.
	fn dequeue(&mut self, timeout: Duration) -> Result<Dequeued, Error> {
		match self
			.codec
			.dequeue_output_buffer(timeout)
			.map_err(|e| codec_err("dequeue an output buffer", e))?
		{
			DequeuedOutputBufferInfoResult::Buffer(buffer) => {
				let info = *buffer.info();
				// Never `OutputBuffer::buffer`: a codec configured with a surface has
				// no CPU-visible output buffer, and asking for one panics. An empty
				// buffer is the codec's own marker rather than a picture, and a
				// codec-config one is the parameter sets echoed back.
				let render = info.flags() & FLAG_CODEC_CONFIG == 0 && info.size() > 0;
				self.codec
					.release_output_buffer(buffer, render)
					.map_err(|e| codec_err("release an output buffer", e))?;
				if render {
					self.pending_images += 1;
				}
				Ok(match info.flags() & FLAG_END_OF_STREAM {
					0 => Dequeued::More,
					_ => Dequeued::Ended,
				})
			}
			DequeuedOutputBufferInfoResult::TryAgainLater => Ok(Dequeued::Empty),
			// The stream's geometry is read off each image rather than off the
			// format, and the parameter sets are inline, so neither of these
			// changes anything here.
			DequeuedOutputBufferInfoResult::OutputFormatChanged
			| DequeuedOutputBufferInfoResult::OutputBuffersChanged => Ok(Dequeued::More),
		}
	}

	/// Acquire every rendered picture the reader has ready.
	fn collect(&mut self) -> Result<(), Error> {
		loop {
			match self
				.reader
				.acquire_next_image()
				.map_err(|e| reader_err("acquire an image", e))?
			{
				AcquireResult::Image(image) => {
					self.pending_images = self.pending_images.saturating_sub(1);
					// MediaCodec propagates the output buffer's presentation time to a
					// rendered surface in nanoseconds. Read it from the image itself so a
					// surface-dropped frame cannot shift every later timestamp.
					let nanos = image
						.timestamp()
						.map_err(|e| reader_err("read an image's timestamp", e))?;
					// The codec's microseconds, scaled to nanoseconds, name the access
					// unit whose exact timestamp the picture gets back.
					let timestamp = self.submitted.restore(nanos.max(0) as u64 / 1_000)?;
					let buffer = HardwareBuffer::new(self.reader.clone(), image)?;
					self.ready
						.push_back(Frame::new(timestamp, Surface::HardwareBuffer(buffer)));
				}
				// The picture is on its way but not queued yet, so it comes out on the
				// next round rather than being lost.
				AcquireResult::NoBufferAvailable => {
					self.image_generation = self.images.current();
					self.stalled = false;
					break;
				}
				// Every slot in the queue is held by a consumer, so there is nowhere
				// for this picture to go until one is dropped. Decoding is stalled
				// behind whoever is hoarding frames, which is worth saying out loud.
				AcquireResult::MaxImagesAcquired => {
					// Once, on the way into the stall. `collect` runs two or three
					// times per access unit, so warning on every poll would log at
					// frame rate for as long as the consumer holds its frames.
					if !self.stalled {
						self.stalled = true;
						tracing::warn!(
							decoder = NAME,
							depth = QUEUE_DEPTH,
							"every decoded frame is still held by a consumer; decoding is stalled"
						);
					}
					break;
				}
			}
		}
		Ok(())
	}

	/// Advance a flush: wait for the codec's next tail picture, or, once it has
	/// returned its end of stream and every picture rendered before it, flush it
	/// for new input.
	///
	/// Stops at the first picture for `Until::Picture`, so a caller that drops
	/// each one frees the slot the codec renders the next into. A no-op unless a
	/// flush is draining.
	fn drain_tail(&mut self, until: Until) -> Result<(), Error> {
		let mut idle = 0;
		while let Input::Draining { ended } = self.input {
			self.collect()?;
			if until == Until::Picture && !self.ready.is_empty() {
				return Ok(());
			}
			if ended && self.pending_images == 0 {
				return self.restart();
			}
			if idle == DRAIN_ROUNDS {
				if !ended {
					return Err(Error::codec(anyhow::anyhow!(
						"MediaCodec did not reach end of stream within {:?} of its last output",
						DRAIN_TIMEOUT * DRAIN_ROUNDS
					)));
				}
				// Android before Q may drop a surface frame despite
				// `allow-frame-drop`, and its image never comes.
				tracing::warn!(
					decoder = NAME,
					dropped = self.pending_images,
					"rendered decoder outputs never arrived at the ImageReader"
				);
				self.pending_images = 0;
				continue;
			}

			// A picture already released to render is the quicker wait, so the codec
			// is only waited on when nothing is on its way to the reader.
			let mut progressed = false;
			if !ended {
				let timeout = match self.pending_images {
					0 => DRAIN_TIMEOUT,
					_ => Duration::ZERO,
				};
				progressed = match self.dequeue(timeout)? {
					Dequeued::Ended => {
						self.input = Input::Draining { ended: true };
						true
					}
					Dequeued::More => true,
					Dequeued::Empty => false,
				};
			}
			if !progressed && self.pending_images > 0 {
				// Releasing an output buffer only schedules the render, so wait for the
				// reader's callback rather than polling it.
				let generation = self.images.wait(self.image_generation, DRAIN_TIMEOUT);
				progressed = generation != self.image_generation;
				self.image_generation = generation;
			}
			idle = if progressed { 0 } else { idle + 1 };
		}
		Ok(())
	}

	/// The tail is out: flush the codec out of end of stream for the next input.
	/// Synchronous MediaCodec resumes after it without another start call, and
	/// the front end requires the next access unit to be a keyframe.
	fn restart(&mut self) -> Result<(), Error> {
		self.submitted.clear();
		self.codec.flush().map_err(|e| codec_err("flush", e))?;
		self.input = Input::Idle;
		Ok(())
	}

	/// Run `drain_tail`, giving the decoder up if it fails.
	fn advance(&mut self, until: Until) -> Result<(), Error> {
		let advanced = self.drain_tail(until);
		if advanced.is_err() {
			self.fail();
		}
		advanced
	}

	/// Refuse input for good. The pictures already acquired still go out.
	fn fail(&mut self) {
		self.pending_images = 0;
		self.submitted.clear();
		self.input = Input::Failed;
	}

	/// Queue the empty input buffer that marks the end of a ByteBuffer stream.
	fn signal_end_of_input(&mut self) -> Result<(), Error> {
		for _ in 0..DRAIN_ROUNDS {
			let queued = match self
				.codec
				.dequeue_input_buffer(INPUT_TIMEOUT)
				.map_err(|e| codec_err("dequeue an input buffer", e))?
			{
				DequeuedInputBufferResult::Buffer(buffer) => {
					self.codec
						.queue_input_buffer(buffer, 0, 0, 0, FLAG_END_OF_STREAM)
						.map_err(|e| codec_err("queue end of stream", e))?;
					true
				}
				DequeuedInputBufferResult::TryAgainLater => false,
			};
			if queued {
				return Ok(());
			}
			self.drain(OUTPUT_TIMEOUT)?;
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec never freed an input buffer for the end of stream"
		)))
	}
}

impl Backend for MediaCodec {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, _keyframe: bool) -> Result<(), Error> {
		self.input.check()?;
		// New input after a flush whose tail was not all received: the rest of it
		// queues ahead of this stream's pictures.
		self.advance(Until::Done)?;
		// Collect what the codec finished while the caller was elsewhere, which is
		// also what frees the input buffer the submission below needs.
		self.drain(OUTPUT_TIMEOUT)?;
		self.submit(&access_unit, timestamp)?;
		self.drain(OUTPUT_TIMEOUT)?;
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Frame>, Error> {
		if self.ready.is_empty() {
			self.advance(Until::Picture)?;
		}
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.input.check()?;
		if self.input != Input::Fed {
			return Ok(());
		}
		// Only signalled here: `receive` hands the tail out as the codec renders it.
		if let Err(err) = self.signal_end_of_input() {
			self.fail();
			return Err(err);
		}
		self.input = Input::Draining { ended: false };
		Ok(())
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// The `AMediaFormat` describing the stream to decode.
///
/// The dimensions are a starting guess that the first keyframe's parameter sets
/// correct, since nothing upstream of a backend knows the coded size. The
/// parameter sets ride the bitstream, so there is no `csd-0` / `csd-1` to set.
fn decoder_format(mime: &str, width: i32, height: i32) -> MediaFormat {
	let mut format = MediaFormat::new();
	format.set_str(KEY_MIME, mime);
	format.set_i32(KEY_WIDTH, width);
	format.set_i32(KEY_HEIGHT, height);
	// ImageReader is part of the decoded stream rather than a presentation sink.
	// Keep backpressure explicit through its acquired-image limit instead of
	// letting Android Q+ silently discard a surface frame. Older versions ignore
	// this key, and image timestamps still keep later frames correctly paired.
	format.set_i32(KEY_ALLOW_FRAME_DROP, 0);
	// Ask the decoder to hold as little as it can, which is the difference
	// between a live stream and a file. A hint an older device drops.
	format.set_i32(KEY_LOW_LATENCY, 1);
	format.set_i32(KEY_PRIORITY, PRIORITY_REALTIME);
	format
}

/// Wrap an NDK media error from the codec, naming the call that produced it.
fn codec_err(what: &str, error: MediaError) -> Error {
	Error::codec(anyhow::anyhow!("failed to {what} on the MediaCodec decoder: {error}"))
}

/// Wrap an NDK media error from the reader, naming the call that produced it.
fn reader_err(what: &str, error: MediaError) -> Error {
	Error::codec(anyhow::anyhow!(
		"failed to {what} on the decoder's ImageReader: {error}"
	))
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::encode::{Backend as EncodeBackend, Config as EncodeConfig, Encoded, Encoder};

	/// A MediaCodec encoder at `size`, 30 fps.
	fn encoder(size: crate::Size) -> Encoder {
		let mut config = EncodeConfig::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap());
		config.backend = EncodeBackend::Named(NAME.to_owned());
		Encoder::new(&config).expect("a MediaCodec encoder")
	}

	fn decoder() -> Box<dyn Backend> {
		MediaCodec::open(&Codec::H264.into(), &Config::new()).expect("a MediaCodec decoder")
	}

	/// Decode `unit`, handing each picture it readies to `each` as it comes. A
	/// `Vec` of them would hold every one's slot in the decoder's queue at once.
	fn decode_each(decoder: &mut dyn Backend, unit: Encoded, mut each: impl FnMut(Frame)) {
		decoder.decode(unit.payload, unit.timestamp, unit.keyframe).unwrap();
		while let Some(frame) = decoder.receive().unwrap() {
			each(frame);
		}
	}

	/// Flush, handing each tail picture to `each` before receiving the next.
	fn flush_each(decoder: &mut dyn Backend, mut each: impl FnMut(Frame)) {
		decoder.flush().unwrap();
		while let Some(frame) = decoder.receive().unwrap() {
			each(frame);
		}
	}

	/// The round trip: encode a picture with the MediaCodec encoder and
	/// decode it back, which is the only way to see that the surface output path
	/// produces a frame at all.
	#[test]
	#[ignore = "needs an Android device or emulator: just rs android-test"]
	fn decodes_what_the_encoder_produced() {
		crate::frame::android::binder_thread_pool();

		let size = crate::Size::new(320, 240);
		let mut encoder = encoder(size);
		let i420 = crate::I420::new(size, vec![0x80; crate::I420::len(size).unwrap()]).unwrap();
		let mut decoder = decoder();

		// Only the first picture is kept: each one holds a slot in the decoder's
		// queue, which stalls once a consumer holds them all.
		let mut first = None;
		let mut keep = |frame: Frame| {
			first.get_or_insert(frame);
		};
		for index in 0..30u64 {
			let timestamp = Timestamp::from_micros(index * 33_333).unwrap();
			let frame = Frame::new(timestamp, Surface::I420(i420.clone()));
			encoder.cut().unwrap();
			for encoded in encoder.encode_all(&frame).unwrap() {
				decode_each(decoder.as_mut(), encoded, &mut keep);
			}
		}
		for encoded in encoder.flush_all().unwrap() {
			decode_each(decoder.as_mut(), encoded, &mut keep);
		}
		flush_each(decoder.as_mut(), &mut keep);

		// A flush drains the previous stream and leaves the same decoder reusable.
		let timestamp = Timestamp::from_micros(1_000_000).unwrap();
		let frame = Frame::new(timestamp, Surface::I420(i420.clone()));
		encoder.cut().unwrap();
		let mut after = 0;
		let mut count = |_: Frame| after += 1;
		for encoded in encoder.encode_all(&frame).unwrap() {
			decode_each(decoder.as_mut(), encoded, &mut count);
		}
		for encoded in encoder.flush_all().unwrap() {
			decode_each(decoder.as_mut(), encoded, &mut count);
		}
		flush_each(decoder.as_mut(), &mut count);
		assert_eq!(after, 1, "the stream after a flush decodes its one picture");

		let frame = first.expect("at least one decoded frame");
		assert_eq!(frame.size(), size);
		assert!(
			matches!(frame.surface, Surface::HardwareBuffer(_)),
			"a decoded picture should stay in its hardware buffer",
		);

		// And it has to survive the read-back, which is the arm every CPU
		// consumer takes and the only exercise `download_i420`'s stride walking
		// gets. Mid-gray in, mid-gray out.
		let i420 = frame.surface.into_i420().expect("read back to I420");
		assert_eq!(i420.data().len(), crate::I420::len(size).unwrap());
		let luma = i420.y();
		assert!(
			luma.iter().all(|byte| byte.abs_diff(0x80) <= 8),
			"the read-back luma plane should still be mid-gray",
		);
	}

	/// A flush tail longer than a hardware decoder's output budget (4 images on
	/// a Pixel 10 Pro's `c2.google.avc.decoder`) comes out whole when each
	/// picture is dropped as it is received, and the decoder takes the next
	/// stream after it.
	#[test]
	#[ignore = "needs an Android device or emulator: just rs android-test"]
	fn flushes_a_backlog_one_picture_at_a_time() {
		crate::frame::android::binder_thread_pool();

		// Twice the budget that device was seen to hold.
		const BACKLOG: u64 = 8;
		let size = crate::Size::new(320, 240);
		let mut encoder = encoder(size);
		let i420 = crate::I420::new(size, vec![0x80; crate::I420::len(size).unwrap()]).unwrap();
		let mut units = Vec::new();
		encoder.cut().unwrap();
		for index in 0..BACKLOG {
			let timestamp = Timestamp::from_micros(index * 33_333).unwrap();
			units.extend(
				encoder
					.encode_all(&Frame::new(timestamp, Surface::I420(i420.clone())))
					.unwrap(),
			);
		}
		units.extend(encoder.flush_all().unwrap());
		let sent: Vec<Timestamp> = units.iter().map(|unit| unit.timestamp).collect();
		assert!(sent.len() > 4, "too short a backlog: {} pictures", sent.len());

		// Nothing is received until the flush, so the whole stream is the tail.
		let mut decoder = decoder();
		for unit in units {
			decoder.decode(unit.payload, unit.timestamp, unit.keyframe).unwrap();
		}
		let mut got = Vec::new();
		flush_each(decoder.as_mut(), |frame| {
			assert!(matches!(frame.surface, Surface::HardwareBuffer(_)));
			got.push(frame.timestamp);
		});
		assert_eq!(got, sent, "the tail should come out whole and in order");

		let timestamp = Timestamp::from_micros(1_000_000).unwrap();
		encoder.cut().unwrap();
		let mut after = Vec::new();
		let mut stamp = |frame: Frame| after.push(frame.timestamp);
		for encoded in encoder.encode_all(&Frame::new(timestamp, Surface::I420(i420))).unwrap() {
			decode_each(decoder.as_mut(), encoded, &mut stamp);
		}
		for encoded in encoder.flush_all().unwrap() {
			decode_each(decoder.as_mut(), encoded, &mut stamp);
		}
		flush_each(decoder.as_mut(), &mut stamp);
		assert_eq!(after, [timestamp], "the stream after the backlog decodes");
	}

	/// The path the encoder's surface input exists for: a picture this decoder
	/// left in a hardware buffer is drawn into a second encoder without a CPU
	/// read-back, and decodes back upright, the dark half still on top.
	#[test]
	#[ignore = "needs an Android device or emulator: just rs android-test"]
	fn reencodes_a_hardware_buffer_without_reading_it_back() {
		crate::frame::android::binder_thread_pool();

		let size = crate::Size::new(320, 240);

		// Dark on top, bright below, in studio range so neither end clips.
		let mut data = vec![0x80; crate::I420::len(size).unwrap()];
		let luma = (size.width * size.height) as usize;
		data[..luma / 2].fill(0x30);
		data[luma / 2..luma].fill(0xd0);
		let picture = crate::I420::new(size, data).unwrap();

		let mut first = encoder(size);
		let mut units = Vec::new();
		first.cut().unwrap();
		for index in 0..10u64 {
			let frame = Frame::new(
				Timestamp::from_micros(index * 33_333).unwrap(),
				Surface::I420(picture.clone()),
			);
			units.extend(first.encode_all(&frame).unwrap());
		}
		units.extend(first.flush_all().unwrap());

		// Each decoded picture goes straight into the second encoder, so the
		// decoder's few images are back in its queue before it needs them.
		let mut decoder_a = decoder();
		let mut second = encoder(size);
		second.cut().unwrap();
		let before = crate::frame::android::DOWNLOADS.get();
		let mut drawn = 0;
		let mut reencoded = Vec::new();
		let mut reencode = |frame: Frame| {
			assert!(
				matches!(frame.surface, Surface::HardwareBuffer(_)),
				"the decoder should hand over a hardware buffer",
			);
			drawn += 1;
			reencoded.extend(second.encode_all(&frame).unwrap());
			// A publisher flushes at each group's end, which retires the codec, and
			// the next picture attaches a fresh one to the same input surface.
			if drawn == 5 {
				reencoded.extend(second.flush_all().unwrap());
				second.cut().unwrap();
			}
		};
		for unit in units {
			decode_each(decoder_a.as_mut(), unit, &mut reencode);
		}
		flush_each(decoder_a.as_mut(), &mut reencode);
		reencoded.extend(second.flush_all().unwrap());
		assert!(drawn > 5, "too little decoded from the first encode: {drawn}");
		assert_eq!(
			crate::frame::android::DOWNLOADS.get(),
			before,
			"a hardware buffer was read back to the CPU on its way into the encoder",
		);

		// One group before the flush and one after, each opening with a keyframe
		// that carries its parameter sets.
		let keyframes: Vec<_> = reencoded.iter().filter(|unit| unit.keyframe).collect();
		assert!(keyframes.len() >= 2, "a keyframe opens each group");
		assert!(reencoded[0].keyframe);
		for keyframe in keyframes {
			moq_mux::codec::h264::config(&keyframe.payload).expect("a keyframe carrying its own parameter sets");
		}

		// Only the latest picture is kept, so the decoder's queue never fills.
		let mut decoder_b = decoder();
		let mut last = None;
		let mut keep = |frame: Frame| last = Some(frame);
		for unit in reencoded {
			decode_each(decoder_b.as_mut(), unit, &mut keep);
		}
		flush_each(decoder_b.as_mut(), &mut keep);
		let last = last.expect("the second encode decodes");
		assert_eq!(last.size(), size);
		let i420 = last.surface.into_i420().expect("read back to I420");
		let mean = |rows: &[u8]| rows.iter().map(|&byte| u64::from(byte)).sum::<u64>() / rows.len() as u64;
		// A margin of rows either side of the edge, where the codec may blur it.
		let width = size.width as usize;
		let half = luma / 2;
		let top = mean(&i420.y()[..half - 16 * width]);
		let bottom = mean(&i420.y()[half + 16 * width..luma]);
		eprintln!("re-encoded luma: top {top}, bottom {bottom} (0x30 = 48 and 0xd0 = 208 in)");
		assert!(top.abs_diff(0x30) <= 24, "the top should still be dark, read {top}");
		assert!(
			bottom.abs_diff(0xd0) <= 24,
			"the bottom should still be bright, read {bottom}"
		);
	}
}
