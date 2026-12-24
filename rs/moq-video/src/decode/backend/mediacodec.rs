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
//! make: draw and drop.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use bytes::Bytes;
use moq_net::Timestamp;
use ndk::hardware_buffer::HardwareBufferUsage;
use ndk::media::image_reader::{AcquireResult, Image, ImageFormat, ImageReader};
use ndk::media::media_codec::{self, DequeuedInputBufferResult, DequeuedOutputBufferInfoResult, MediaCodecDirection};
use ndk::media::media_format::MediaFormat;
use ndk::media_error::MediaError;

use super::submitted::Submitted;
use super::{Backend, Codec, Config, Stream};
use crate::frame::{
	Surface,
	android::{HardwareBuffer, Reader},
};
use crate::mediacodec::{Drained, STUCK, Stall};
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

/// How long each wait for a free input buffer runs before output is collected
/// again.
const INPUT_POLL: Duration = Duration::from_millis(10);

/// Poll for decoded pictures without waiting. [`MediaCodec::decode`] drains on
/// both sides of every submission, so a picture that is not ready yet is
/// collected on the next access unit rather than waited for here.
const OUTPUT_TIMEOUT: Duration = Duration::ZERO;

/// How long each round of an end-of-stream drain waits for codec output or a
/// rendered image.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(50);

/// How long a tail drain waits for the next rendered picture to reach the
/// reader. Shorter than [`STUCK`]: the codec already finished these, and none
/// arrives while the frames already handed out fill the reader's queue.
const IMAGE_TIMEOUT: Duration = Duration::from_secs(1);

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
	/// Every picture lost since open, which no flush resets.
	lost: u64,
}

/// Where the codec's input stands between flushes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Input {
	/// Nothing has gone in since the codec started or was last flushed, so
	/// there is no tail to drain.
	Idle,
	/// Access units have gone in, or a call failed, so a flush signals end of
	/// stream and drains.
	Fed,
	/// A flush could not take the codec back out of end of stream, so it
	/// refuses input for good.
	Failed,
}

impl Input {
	/// Fails once the codec can take no more input.
	fn check(self) -> Result<(), Error> {
		match self {
			Input::Failed => Err(Error::CodecGone(
				"the MediaCodec decoder failed a drain and takes no more input".into(),
			)),
			Input::Idle | Input::Fed => Ok(()),
		}
	}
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
			reader: Arc::new(Reader::new(reader)),
			images,
			image_generation: 0,
			pending_images: 0,
			input: Input::Idle,
			stalled: false,
			submitted: Submitted::new(codec),
			ready: VecDeque::new(),
			lost: 0,
		}))
	}

	/// Copy one access unit into a free input buffer.
	///
	/// Waits for a buffer rather than dropping the access unit when the codec has
	/// none free: a decoder that skips one produces a broken picture until the
	/// next keyframe, which is a far worse trade than the wait.
	fn submit(&mut self, access_unit: &[u8], timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		let time = self.submitted.key(timestamp)?;

		let mut stall = Stall::new(STUCK);
		while !stall.stuck() {
			let queued = match self
				.codec
				.dequeue_input_buffer(INPUT_POLL)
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
					self.submitted.remember(time, timestamp, access_unit, keyframe);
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
			let drained = self.drain(OUTPUT_TIMEOUT)?;
			stall.waited(INPUT_POLL, drained);
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec is stuck: no input buffer for an access unit, or output, in {STUCK:?}"
		)))
	}

	/// Render every decoded picture the codec has ready and queue the images
	/// they turn into.
	fn drain(&mut self, timeout: Duration) -> Result<Drained, Error> {
		let mut drained = Drained::Nothing;
		loop {
			let ended = match self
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
					info.flags() & FLAG_END_OF_STREAM != 0
				}
				DequeuedOutputBufferInfoResult::TryAgainLater => {
					self.collect()?;
					return Ok(drained);
				}
				// The stream's geometry is read off each image rather than off the
				// format, and the parameter sets are inline, so neither of these
				// changes anything here.
				DequeuedOutputBufferInfoResult::OutputFormatChanged
				| DequeuedOutputBufferInfoResult::OutputBuffersChanged => false,
			};

			// Eagerly, because releasing for rendering queues the picture into the
			// reader before it returns, so the image is normally there already and
			// waiting for the next access unit would add a frame of latency.
			self.collect()?;
			if ended {
				return Ok(Drained::Ended);
			}
			drained = Drained::Output;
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
					let (left, top, width, height) = image_size(&image)?;
					let buffer = HardwareBuffer::new(self.reader.clone(), image, left, top, width, height)?;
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

	/// Signal end of input and wait until every delayed output buffer is released.
	fn drain_tail(&mut self) -> Result<(), Error> {
		self.signal_end_of_input()?;
		let mut stall = Stall::new(STUCK);
		loop {
			let drained = self.drain(DRAIN_TIMEOUT)?;
			if drained == Drained::Ended {
				break;
			}
			stall.waited(DRAIN_TIMEOUT, drained);
			if stall.stuck() {
				return Err(Error::codec(anyhow::anyhow!(
					"MediaCodec is stuck: no output or end of stream in {STUCK:?}"
				)));
			}
		}

		// Releasing an output buffer only schedules the surface render. Wait for the
		// ImageReader callback so the final pictures are part of this stream rather
		// than appearing after the next keyframe.
		let mut stall = Stall::new(IMAGE_TIMEOUT);
		while !stall.stuck() {
			self.collect()?;
			if self.pending_images == 0 {
				break;
			}
			let seen = self.image_generation;
			self.image_generation = self.images.wait(seen, DRAIN_TIMEOUT);
			let arrived = if self.image_generation == seen {
				Drained::Nothing
			} else {
				Drained::Output
			};
			stall.waited(DRAIN_TIMEOUT, arrived);
		}
		if self.pending_images > 0 {
			tracing::warn!(
				decoder = NAME,
				dropped = self.pending_images,
				"rendered decoder outputs never arrived at the ImageReader"
			);
			// Counted here, where field coding does not hide them, so not as undecoded too.
			self.lost += self.pending_images as u64;
			self.submitted.settle_unnamed(self.pending_images);
			self.pending_images = 0;
		}

		Ok(())
	}

	/// Queue the empty input buffer that marks the end of a ByteBuffer stream.
	fn signal_end_of_input(&mut self) -> Result<(), Error> {
		let mut stall = Stall::new(STUCK);
		while !stall.stuck() {
			let queued = match self
				.codec
				.dequeue_input_buffer(INPUT_POLL)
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
			let drained = self.drain(OUTPUT_TIMEOUT)?;
			stall.waited(INPUT_POLL, drained);
		}

		Err(Error::codec(anyhow::anyhow!(
			"MediaCodec is stuck: no input buffer for the end of stream, or output, in {STUCK:?}"
		)))
	}
}

impl Backend for MediaCodec {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		self.input.check()?;
		// Collect what the codec finished while the caller was elsewhere, which is
		// also what frees the input buffer the submission below needs.
		let decoded = self
			.drain(OUTPUT_TIMEOUT)
			.and_then(|_| self.submit(&access_unit, timestamp, keyframe))
			.and_then(|()| self.drain(OUTPUT_TIMEOUT));
		if decoded.is_err() {
			// The codec itself may be gone, as when the system reclaims it. A flush
			// finds that out only if it drains, which an idle codec skips.
			self.input = Input::Fed;
		}
		decoded.map(|_| ())
	}

	fn receive(&mut self) -> Result<Option<super::Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.input.check()?;
		if self.input == Input::Idle {
			return Ok(());
		}

		// Flushed whatever the drain did: one that never saw end of stream still
		// left EOS signalled, or the codec somewhere short of it, and only a flush
		// takes either back. Synchronous MediaCodec resumes after it without
		// another start call, and the front end requires the next access unit to
		// be a keyframe after this method returns.
		let tail = self.drain_tail();
		// Whatever the codec still held is dropped by the flush, so no image is
		// owed any more.
		self.pending_images = 0;
		self.submitted.clear();
		if let Err(err) = self.codec.flush() {
			self.input = Input::Failed;
			return Err(codec_err("flush", err));
		}
		// A failed drain may leave a render queued on the reader, which the next
		// stream would take for its own, so the decoder is not reused.
		self.input = if tail.is_ok() { Input::Idle } else { Input::Failed };
		tail
	}

	fn lost(&self) -> u64 {
		self.lost
	}

	fn undecoded(&mut self) -> u64 {
		self.submitted.undecoded()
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

/// The picture's visible size, both dimensions rounded down to even.
///
/// The crop rectangle rather than the buffer dimensions: a coded picture is
/// padded up to a macroblock multiple, so 1080 lines arrive as a 1088-line
/// buffer, and the crop is what says how much of it is the picture. Taken only
/// when the crop is anchored at the origin, since the read-back walks each plane
/// from there; a decoder that offsets its crop gets the whole buffer rather than
/// a picture shifted by the offset.
fn image_size(image: &Image) -> Result<(u32, u32, u32, u32), Error> {
	let width = image.width().map_err(|e| reader_err("read an image's width", e))?;
	let height = image.height().map_err(|e| reader_err("read an image's height", e))?;
	let crop = image.crop_rect().map_err(|e| reader_err("read an image's crop", e))?;

	let (mut left, mut top, mut w, mut h) = (0, 0, width, height);
	let (cropped_w, cropped_h) = (crop.right - crop.left, crop.bottom - crop.top);
	if crop.left >= 0 && crop.top >= 0 && crop.right <= width && crop.bottom <= height && cropped_w > 0 && cropped_h > 0
	{
		(left, top, w, h) = (crop.left, crop.top, cropped_w, cropped_h);
	}

	// 4:2:0 chroma is 2x2, so an odd dimension has no whole chroma sample to go
	// with its last row or column.
	let (w, h) = (w.max(0) as u32 & !1, h.max(0) as u32 & !1);
	if w == 0 || h == 0 {
		return Err(Error::codec(anyhow::anyhow!(
			"MediaCodec produced a {width}x{height} image, which is not a picture"
		)));
	}
	Ok((left as u32, top as u32, w, h))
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
