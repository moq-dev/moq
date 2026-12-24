//! Hardware H.264, H.265 and AV1 decode via the V4L2 stateful M2M decoder (Linux).
//!
//! The mirror of the encode backend, on the same device abstraction and usually
//! on a sibling node of the same driver: a Raspberry Pi decodes on
//! `/dev/video10` and encodes on `/dev/video11`, both `bcm2835-codec`. Behind
//! the same `v4l2` feature.
//!
//! Access units go in on the OUTPUT queue in decode order and pictures come back
//! on CAPTURE as CPU [`Surface::I420`](crate::Surface), except a Jetson's under
//! [`Output::Native`]: those stay in NVMM as [`Surface::DmaBuf`](crate::Surface),
//! which the VIC scales and the Jetson's encoder takes without the CPU. The driver copies each
//! input buffer's timestamp onto the picture it produced, so presentation times
//! survive decoder delay without any bookkeeping here.
//!
//! Stateful is the operative word. The driver parses the stream itself and
//! announces the picture size with a `V4L2_EVENT_SOURCE_CHANGE`, which is why
//! the CAPTURE queue does not exist until the first parameter sets have been
//! fed: [`Backend::decode`] returns no frames until it arrives, which is the
//! buffering the trait already allows for. The same event later means the stream
//! changed size, and the CAPTURE queue is torn down and renegotiated.
//!
//! H.265 and AV1 open only on a driver that takes them statefully, which today means a Jetson
//! through `libnvv4l2`. Only stateful: a Raspberry Pi 4's separate HEVC block and
//! Rockchip's `rkvdec` are *stateless* V4L2 decoders: they take per-slice
//! parameters through the media request API and expect userspace to have parsed
//! the bitstream, which is a different interface rather than another format
//! here. [`Config::scale_hint`] is ignored, since these drivers scale on a separate
//! ISP node rather than on the decoder.
//!
//! Run on a Raspberry Pi 4 (`bcm2835-codec`, `/dev/video10`): a 720p H.264
//! stream decodes and plays at a steady 30fps. The decoder holds several
//! hundred milliseconds of pictures in its own queue, measured at about 690ms
//! end to end against a software decoder on the same Pi, so a caller that
//! cares about delay more than CPU may prefer openh264 there. The ioctl
//! sequence follows the kernel's stateful decoder documentation and an
//! implementation that also ran on a Pi Zero 2 W and a Pi 3.

use kio::clock::Instant;
use std::collections::VecDeque;
use std::time::Duration;

use bytes::Bytes;
use kodecs_v4l::sys::{V4L2_CID_MIN_BUFFERS_FOR_CAPTURE, V4L2_DEC_CMD_START, V4L2_DEC_CMD_STOP};
use moq_net::Timestamp;

use super::submitted::Submitted;
use super::{Backend, Choice, Codec, Config, Stream};
use crate::v4l2::{self, Dequeue, Device, Dir, Engine, Format, Linear, Planes, Queue, Rect, Request, Role};
use crate::{Error, Frame, Output, Size, Surface};

pub(crate) const NAME: &str = "v4l2";

/// Which node decodes `codec`: one that takes it in, under either name, and gives raw 4:2:0
/// back, or `None` for a codec no stateful driver here takes.
fn role(codec: Codec) -> Option<Role> {
	let input: &'static [u32] = match codec {
		Codec::H264 => &[v4l2::H264],
		Codec::H265 => &[v4l2::HEVC, v4l2::H265],
		Codec::Av1 => &[v4l2::AV1, v4l2::AV10],
		_ => return None,
	};
	Some(Role {
		input,
		output: v4l2::RAW,
	})
}

/// `libnvv4l2`'s control saying whether each OUTPUT buffer holds a whole picture
/// (`V4L2_CID_MPEG_BASE + 515` in `v4l2_nv_extensions.h`).
const V4L2_CID_MPEG_VIDEO_DISABLE_COMPLETE_FRAME_INPUT: u32 = 0x0099_0900 + 515;

/// Access units the driver may hold at once.
const CODED_BUFFERS: u32 = 4;

/// Bytes to reserve per access unit. The stream's resolution is not known until
/// its first keyframe, and one megabyte clears a 1080p keyframe at any bitrate
/// worth sending over a network.
const CODED_SIZE: u32 = 1024 * 1024;

/// The same on a Jetson, which decodes 4K: the most our own V4L2 encoder reserves for an access
/// unit, and what `00_video_decode` gives every stream (4,000,000 bytes).
const JETSON_CODED_SIZE: u32 = 4 * 1024 * 1024;

/// The first picture [`answers`] decodes: a flat grey 160x144 IDR, no smaller than a picture a
/// Jetson is known to decode.
///
/// ```text
/// ffmpeg -f lavfi -i "color=c=gray:s=160x144:r=30" -frames:v 1 -c:v libx264 -profile:v baseline \
///     -x264-params "keyint=1:bframes=0:no-info=1:slices=1" -bsf:v "filter_units=remove_types=6" \
///     -pix_fmt yuv420p -f h264 keyframe.h264
/// ```
const KEYFRAME: &[u8] = b"\
	\0\0\0\x01\x67\x42\xc0\x0b\xdc\x28\x4e\xc0\x44\0\0\x03\0\x04\0\0\x03\0\xf0\x3c\x50\xae\
	\0\0\0\x01\x68\xce\x0f\x2c\x80\0\0\x01\x65\x88\x84\x04\xbc\x98\xa0\0\x20\x2f\x27\x27\x27\x27\
	\x27\x27\x27\x27\x27\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\
	\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\
	\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x5d\x75\xd7\x80\
	";

/// Whether this process's Jetson can decode, from the first open that has to know.
static ENGINE: Engine = Engine::new();

/// Decode one picture on the Jetson's engine, read out through the VIC.
fn try_engine() -> Result<(), Error> {
	let config = Config {
		// Named, which opens without asking for the verdict this is for.
		backend: Choice::Named(NAME.to_owned()),
		..Config::new()
	};
	answers(V4l2::open(&Codec::H264.into(), &config)?.as_mut())
}

/// Whether `decoder` gives back [`KEYFRAME`]'s picture.
fn answers(decoder: &mut dyn Backend) -> Result<(), Error> {
	decoder.decode(Bytes::from_static(KEYFRAME), Timestamp::from_micros(0)?, true)?;
	decoder.flush()?;
	match decoder.receive()? {
		Some(_) => Ok(()),
		None => Err(Error::codec(anyhow::anyhow!("a keyframe decoded to no picture"))),
	}
}

/// Pictures to allocate beyond the driver's stated minimum, so a caller holding
/// a frame or two does not stall decoding.
const SPARE_PICTURES: u32 = 3;

/// Pictures to allocate when the driver will not say what it needs.
const DEFAULT_PICTURES: u32 = 8;

/// How long [`Backend::decode`] waits for the driver to take an access unit
/// before giving up on it.
const BUFFER_TIMEOUT: Duration = Duration::from_millis(500);

/// How long a call waits for the source change that follows the first parameter
/// sets. Missing it is not an error on its own: a subscriber can join anywhere
/// in a group, so the first access units of a stream may well be undecodable
/// and the next one gets another look.
const SOURCE_CHANGE_TIMEOUT: Duration = Duration::from_millis(250);

/// How long the decoder spends waiting for that source change in total before
/// giving up on the stream.
///
/// Without a ceiling, a stream the driver can never size costs every call the
/// whole of [`SOURCE_CHANGE_TIMEOUT`] and returns nothing, which is a permanent
/// four frames a second with no error and no log. Twenty access units is far
/// more than a driver needs, since [`Decoder`](crate::decode::Decoder) holds
/// everything back until the first keyframe and the parameter sets that ride
/// with it.
const SOURCE_CHANGE_LIMIT: Duration = Duration::from_secs(5);

/// How long a resolution change waits for the driver to hand back the pictures
/// it decoded before it. Missing the tail costs those pictures but not the
/// stream, so it is bounded rather than waited out.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// How long a Jetson decode call waits for a picture when it has produced none; see
/// [`V4l2::await_picture`].
const PICTURE_WAIT: Duration = Duration::from_millis(20);

/// How long a Jetson waits for the first picture after negotiating, which also starts the
/// decoder's engines and the VIC. Spent once per negotiation: a decoder holding its first
/// pictures back for reordering would otherwise pay it again on every access unit until one
/// comes out.
const FIRST_PICTURE_WAIT: Duration = Duration::from_millis(250);

/// How long each wait inside those loops parks for.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(crate) struct V4l2 {
	device: Device,
	/// The OUTPUT queue: access units going in.
	coded: Queue,
	phase: Phase,
	/// Access units the driver has taken, for the timestamp to give their
	/// pictures: the buffer carries whole microseconds, which would change a
	/// [`Timestamp`] at its own scale.
	submitted: Submitted,
	/// Pictures copied out of the driver, waiting for `receive`.
	ready: VecDeque<Frame>,
	/// Whether a Jetson's pictures go out as NVMM DMA-BUFs rather than I420.
	native: bool,
}

/// Where the decoder stands, with what each stage needs.
enum Phase {
	/// The driver has not reported the stream's size, so there is no CAPTURE
	/// queue yet. `since` is when the first access unit went in, which is what
	/// [`SOURCE_CHANGE_LIMIT`] is measured from.
	Sizing { since: Option<Instant> },
	/// Pictures come back on the negotiated CAPTURE queue.
	Decoding(Pictures),
	/// A drain left the decoder in a state it could not be brought back from,
	/// so it takes no more input.
	Failed,
}

/// The error every call reports once the decoder has failed.
fn failed() -> Error {
	Error::CodecGone("the V4L2 decoder could not be restarted after a drain and takes no more input".into())
}

/// The CAPTURE queue plus where a picture sits in one of its buffers.
struct Pictures {
	queue: Queue,
	planes: Planes,
	/// Whether a picture has come back since the queue was negotiated.
	seen: bool,
	/// Whether [`FIRST_PICTURE_WAIT`] has been spent on this queue.
	started: bool,
	/// Whether the sequence has ended since the queue was negotiated, restarted or resumed. A Jetson
	/// marks the end once, with an empty picture, so a source change taken after it was
	/// dequeued must not wait for it again.
	ended: bool,
	/// The reader for a Jetson's block-linear pictures, which `planes` cannot address.
	linear: Option<Box<Linear>>,
}

impl V4l2 {
	pub(crate) fn open(stream: &Stream, config: &Config) -> Result<Box<dyn Backend>, Error> {
		let codec = stream.codec;
		let Some(role) = role(codec) else {
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} decodes H.264, H.265 and AV1 only"
			)));
		};

		let device = v4l2::open(&role, config.device.video()).map_err(|err| {
			// Only a Jetson is known to take these statefully, so any other host cannot decode the
			// stream, which is no fault in the decoder it lacks.
			match codec != Codec::H264 && config.device.video().is_none() && !v4l2::jetson() {
				true => Error::UnsupportedCodec(err.to_string()),
				false => err,
			}
		})?;
		// A caller that named this backend gets it, and any fault at the first picture.
		if device.jetson() && !matches!(config.backend, Choice::Named(_)) {
			ENGINE.check(try_engine)?;
		}
		// The name this node takes the codec under, which `open` checked it offers.
		let offered = device.formats(Dir::Output)?;
		let input = role
			.input
			.iter()
			.copied()
			.find(|code| offered.contains(code))
			.ok_or_else(|| Error::codec(anyhow::anyhow!("the V4L2 decoder stopped offering {codec:?}")))?;
		// Before the first access unit, so the announcement of the stream's size
		// cannot be missed.
		device.subscribe_source_change()?;

		let coded = device.set_format(
			Dir::Output,
			&Request {
				pixelformat: input,
				// The driver reads the real dimensions out of the bitstream. This is
				// only a hint for how large a coded buffer to allocate, which the
				// explicit `sizeimage` overrides anyway.
				size: Size::new(1920, 1088),
				sizeimage: Some(match device.jetson() {
					true => JETSON_CODED_SIZE,
					false => CODED_SIZE,
				}),
				color: None,
			},
		)?;
		if coded.pixelformat != input {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 decoder answered a {} request with {}",
				v4l2::name(input),
				v4l2::name(coded.pixelformat)
			)));
		}

		if device.jetson() {
			// Every buffer holds one whole access unit, so the decoder need not wait for the next
			// one's start code to know a picture is complete.
			device.set_control(V4L2_CID_MPEG_VIDEO_DISABLE_COMPLETE_FRAME_INPUT, 0)?;
		}
		let mut coded = Queue::alloc(&device, Dir::Output, coded, CODED_BUFFERS)?;
		// Started immediately, unlike the encoder's: a stateful decoder has to be
		// consuming before it can parse a stream and report its size.
		coded.stream_on(&device)?;

		tracing::info!(
			decoder = NAME,
			device = %device.path().display(),
			codec = v4l2::name(input),
			"opened decoder"
		);

		Ok(Box::new(Self {
			device,
			coded,
			phase: Phase::Sizing { since: None },
			submitted: Submitted::new(codec),
			ready: VecDeque::new(),
			// The renderer has no import for the Jetson's surfaces, so it takes I420.
			native: config.output == Output::Native,
		}))
	}

	/// Hand one access unit to the driver, waiting for a free buffer.
	fn submit(&mut self, access_unit: &Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		// Ahead of taking a buffer, so a timestamp with no time leaves none claimed.
		let key = Duration::from_micros(self.submitted.key(timestamp)?);
		let mut deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
		let index = loop {
			// A source change stops the decoder at the old format, and the access units queued
			// behind it stay on OUTPUT until CAPTURE is renegotiated, so the change is followed
			// here rather than waited out, and the decoder timed from its restart. Before the
			// first negotiation `decode` takes it.
			if let Phase::Decoding(_) = self.phase
				&& self.follow_source_change()?
			{
				deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
			}
			self.reclaim_coded()?;
			// A decoder whose CAPTURE queue is full stops taking input, so the pictures go
			// out while the wait for an input buffer lasts.
			self.drain()?;
			if let Some(index) = self.coded.take_free() {
				break index;
			}
			if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 decoder held every input buffer for {BUFFER_TIMEOUT:?}"
				)));
			}
			self.device.wait(POLL_INTERVAL);
		};

		let capacity = self.coded.plane(index, 0).len();
		if access_unit.len() > capacity {
			// The buffer goes back on the free list: losing one to a single oversized
			// access unit would shrink the pool for the rest of the stream.
			self.coded.reclaim(index);
			return Err(Error::codec(anyhow::anyhow!(
				"access unit of {} bytes exceeds the V4L2 decoder's {capacity} byte buffer",
				access_unit.len()
			)));
		}
		self.coded.plane_mut(index, 0)[..access_unit.len()].copy_from_slice(access_unit);

		let bytesused = [access_unit.len() as u32];
		self.coded.queue(&self.device, index, &bytesused, key)?;
		self.submitted
			.remember(key.as_micros() as u64, timestamp, access_unit, keyframe);
		Ok(())
	}

	/// Reclaim every access-unit buffer the driver has finished reading.
	fn reclaim_coded(&mut self) -> Result<usize, Error> {
		let mut reclaimed = 0;
		while let Some(buffer) = self.coded.dequeue(&self.device)?.buffer() {
			if buffer.failed() {
				tracing::warn!(
					decoder = NAME,
					buffer = buffer.index,
					"V4L2 decoder could not decode an access unit"
				);
			}
			self.coded.reclaim(buffer.index);
			reclaimed += 1;
		}
		Ok(reclaimed)
	}

	/// Negotiate the CAPTURE queue against the size the driver has just reported,
	/// releasing the old one first.
	///
	/// The decoder is [`Phase::Failed`] unless this succeeds: the driver has
	/// already consumed the source change, so nothing would announce the size
	/// again.
	fn negotiate(&mut self) -> Result<(), Error> {
		if let Phase::Decoding(pictures) = std::mem::replace(&mut self.phase, Phase::Failed) {
			pictures.queue.release(&self.device)?;
		}

		let format = self.capture_format()?;
		// Read after the format is settled, since `VIDIOC_S_FMT` on CAPTURE resets
		// the compose rectangle to the default for the format it just took.
		//
		// The coded size is rounded up to whole macroblocks, so the picture is the
		// compose rectangle inside it. A driver that reports none codes exactly the
		// picture.
		let visible = self
			.device
			.visible(Dir::Capture)
			.unwrap_or_else(|| Rect::whole(format.size));
		let planes = Planes::new(&format, visible)?;
		let linear = Linear::new(&self.device, visible, self.native)?.map(Box::new);

		// The driver needs a minimum of its own to hold reference frames; anything
		// below it decodes wrong or not at all.
		let minimum = self
			.device
			.control(V4L2_CID_MIN_BUFFERS_FOR_CAPTURE)
			.map_or(DEFAULT_PICTURES, |minimum| minimum.max(1) as u32 + SPARE_PICTURES);

		tracing::info!(
			decoder = NAME,
			format = v4l2::name(format.pixelformat),
			coded = %format.size,
			visible = %visible.size,
			left = visible.left,
			top = visible.top,
			buffers = minimum,
			"V4L2 decoder negotiated its output"
		);

		let mut queue = Queue::alloc(&self.device, Dir::Capture, format, minimum)?;
		while let Some(index) = queue.take_free() {
			queue.queue(&self.device, index, &[], Duration::ZERO)?;
		}
		queue.stream_on(&self.device)?;

		self.phase = Phase::Decoding(Pictures {
			queue,
			planes,
			seen: false,
			started: false,
			ended: false,
			linear,
		});
		Ok(())
	}

	/// Choose the raw format the CAPTURE queue produces.
	///
	/// `VIDIOC_G_FMT` reports the driver's own default, which need not be one this
	/// code can lay out: amphion defaults to the tiled `NV12_8L128` and mtk-vcodec
	/// to `MM21`. That the node offered NV12 at open does not settle it either,
	/// since the set narrows to what the driver supports for the stream it has now
	/// parsed. `VIDIOC_ENUM_FMT` re-reads that set and `VIDIOC_S_FMT` is the step
	/// where userspace picks from it. See
	/// `Documentation/userspace-api/media/v4l/dev-decoder.rst`, "Capture Setup",
	/// steps 3 and 4.
	fn capture_format(&self) -> Result<Format, Error> {
		let format = self.device.format(Dir::Capture)?;
		if v4l2::RAW.contains(&format.pixelformat) {
			return Ok(format);
		}

		let offered = self.device.formats(Dir::Capture)?;
		let Some(&pixelformat) = v4l2::RAW.iter().find(|code| offered.contains(code)) else {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 decoder defaults to {} and offers no 8-bit 4:2:0 format for this stream",
				v4l2::name(format.pixelformat)
			)));
		};

		tracing::debug!(
			decoder = NAME,
			default = v4l2::name(format.pixelformat),
			selected = v4l2::name(pixelformat),
			"V4L2 decoder defaulted to a format this cannot read"
		);
		self.device.set_format(
			Dir::Capture,
			&Request {
				pixelformat,
				// Unchanged from what the driver parsed out of the stream: this has no
				// compose or scaling to ask for.
				size: format.size,
				sizeimage: None,
				color: None,
			},
		)
	}

	/// Queue every picture the driver has finished, re-queueing each buffer as
	/// it is copied out.
	///
	/// Returns whether the sequence ended, which the driver says with
	/// `V4L2_BUF_FLAG_LAST` on its last picture and then with `EPIPE` on any
	/// dequeue past it.
	fn drain(&mut self) -> Result<bool, Error> {
		let Phase::Decoding(pictures) = &mut self.phase else {
			return Ok(false);
		};

		loop {
			let buffer = match pictures.queue.dequeue(&self.device)? {
				Dequeue::Buffer(buffer) => buffer,
				Dequeue::Empty => return Ok(false),
				Dequeue::Ended => {
					pictures.ended = true;
					return Ok(true);
				}
			};

			// A zero-length picture is the driver marking the end of a sequence
			// rather than a frame, which is what arrives just before a source change.
			let decoded = match buffer.written(0) {
				0 => None,
				// A buffer flagged `V4L2_BUF_FLAG_ERROR` dequeues successfully and holds
				// a picture the driver could not decode, so reading it out would publish
				// garbage under a valid timestamp.
				_ if buffer.failed() => {
					tracing::warn!(
						decoder = NAME,
						buffer = buffer.index,
						"V4L2 decoder flagged a picture bad"
					);
					None
				}
				_ => Some(match &mut pictures.linear {
					Some(linear) => linear.read(&pictures.queue, &buffer),
					None => pictures.planes.read(&pictures.queue, &buffer).map(Surface::I420),
				}),
			};
			// Back to the driver before anything can fail, a bad read included: a
			// picture buffer left out of the pool is one the decoder never gets to
			// write again.
			pictures.queue.queue(&self.device, buffer.index, &[], Duration::ZERO)?;

			if let Some(decoded) = decoded {
				pictures.seen = true;
				// Before a bad read fails, so the error alone reports the picture.
				let timestamp = self.submitted.restore(buffer.timestamp.as_micros() as u64)?;
				self.ready.push_back(Frame::new(timestamp, decoded?));
			}
			// `libnvv4l2` ends a drain with an empty picture rather than `V4L2_BUF_FLAG_LAST`.
			if buffer.last() || (buffer.written(0) == 0 && self.device.jetson()) {
				pictures.ended = true;
				return Ok(true);
			}
		}
	}

	/// Wait a little for a picture when the call has produced none.
	///
	/// A Jetson decodes on its own thread and hands a picture back a few milliseconds after the
	/// access unit that made it, so a caller that feeds faster than that would otherwise run
	/// further behind with every call. Bounded, so a decoder holding pictures for reordering costs
	/// at most [`PICTURE_WAIT`] a call.
	fn await_picture(&mut self) -> Result<(), Error> {
		let wait = match &mut self.phase {
			Phase::Decoding(pictures) if !pictures.seen && !pictures.started => {
				pictures.started = true;
				FIRST_PICTURE_WAIT
			}
			_ => PICTURE_WAIT,
		};
		let deadline = Instant::now().saturating_add(wait);
		while self.ready.is_empty() && matches!(self.phase, Phase::Decoding(_)) && Instant::now() < deadline {
			self.device.wait(POLL_INTERVAL);
			if self.drain()? {
				break;
			}
		}
		Ok(())
	}

	/// Queue the pictures still in the CAPTURE queue when a sequence ends.
	///
	/// A source change is an implicit drain: the driver decodes everything from
	/// before the change, marks the last of it with `V4L2_BUF_FLAG_LAST`, and only
	/// then is the CAPTURE queue free to be torn down. Releasing it as soon as the
	/// event arrives discards every picture the driver had already decoded, which
	/// is a visible gap at each mid-stream resolution change. See
	/// `Documentation/userspace-api/media/v4l/dev-decoder.rst`, "Dynamic Resolution
	/// Change".
	fn drain_tail(&mut self) -> Result<(), Error> {
		if let Phase::Decoding(pictures) = &self.phase
			&& pictures.ended
		{
			return Ok(());
		}
		let start = self.ready.len();
		let deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
		loop {
			if self.drain()? {
				return Ok(());
			}
			if Instant::now() >= deadline {
				// Renegotiated anyway: a tail the driver never finished is worth less
				// than the rest of the stream, and holding the old queue open does not
				// make it arrive.
				tracing::warn!(
					decoder = NAME,
					frames = self.ready.len() - start,
					"V4L2 decoder did not end the sequence within {DRAIN_TIMEOUT:?}"
				);
				return Ok(());
			}
			self.device.wait(POLL_INTERVAL);
		}
	}

	/// Drive an explicit drain until CAPTURE reaches LAST and OUTPUT is reclaimed.
	///
	/// Returns whether a source change arrived during the drain. That event stops
	/// the decoder at the old format, so the caller must renegotiate before it can
	/// continue through any access units queued for the new format.
	fn drain_sequence(&mut self) -> Result<bool, Error> {
		let mut ended = false;
		let mut changed = false;
		let mut deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
		loop {
			let before = self.ready.len();
			let reclaimed = self.reclaim_coded()?;
			changed |= self.device.take_source_change();
			if !ended {
				ended = self.drain()?;
			}

			// A source change stops the old sequence at LAST while access units for
			// the new format may remain on OUTPUT. Renegotiation is what lets those
			// continue, so do not wait here for buffers the stopped decoder cannot
			// return yet.
			if ended && (changed || self.coded.outstanding() == 0) {
				return Ok(changed);
			}

			if reclaimed > 0 || self.ready.len() > before {
				deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
			} else if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 decoder did not finish its drain within {DRAIN_TIMEOUT:?}, holding {} access unit(s)",
					self.coded.outstanding()
				)));
			}
			self.device.wait(POLL_INTERVAL);
		}
	}

	/// Restart both queues, leaving the decoder waiting for the next stream's
	/// keyframe or [`Phase::Failed`].
	///
	/// Restarting OUTPUT is the seek sequence, which returns every access unit
	/// and resumes at the next keyframe. It is also, with restarting CAPTURE,
	/// the only way out of a drain that did not finish: `V4L2_DEC_CMD_START`
	/// fails with `EBUSY` while one is in progress. Restarting CAPTURE also
	/// clears an end of sequence the drain may already have dequeued. See
	/// `Documentation/userspace-api/media/v4l/dev-decoder.rst`, "Drain" and
	/// "Seek".
	fn reset(&mut self) -> Result<(), Error> {
		let restarted = self.restart();
		if restarted.is_err() {
			self.phase = Phase::Failed;
		}
		restarted
	}

	/// Restart both queues, handing every CAPTURE buffer back to the driver.
	fn restart(&mut self) -> Result<(), Error> {
		self.submitted.clear();
		self.coded.restart(&self.device)?;
		let Phase::Decoding(pictures) = &mut self.phase else {
			return Ok(());
		};
		pictures.queue.restart(&self.device)?;
		pictures.ended = false;
		while let Some(index) = pictures.queue.take_free() {
			pictures.queue.queue(&self.device, index, &[], Duration::ZERO)?;
		}
		Ok(())
	}

	/// End the stream and drain it, leaving the decoder ready for the next
	/// stream's keyframe or [`Phase::Failed`].
	fn drain_stream(&mut self) -> Result<(), Error> {
		if self.device.jetson() {
			return self.drain_jetson();
		}
		loop {
			// Refused, no drain began, so the decoder carries on as it was.
			self.device.decoder_cmd(V4L2_DEC_CMD_STOP)?;
			let changed = match self.drain_sequence() {
				Ok(changed) => changed,
				Err(err) => {
					self.reset()?;
					return Err(err);
				}
			};

			if changed {
				self.negotiate()?;
			}
			if let Err(err) = self.device.decoder_cmd(V4L2_DEC_CMD_START) {
				self.reset()?;
				return Err(err);
			}
			// Resumed, the sequence goes on in the same CAPTURE queue, so a later source change
			// has a tail of its own to collect.
			if let Phase::Decoding(pictures) = &mut self.phase {
				pictures.ended = false;
			}

			// A source change can leave work for the new format inside the decoder
			// even after every OUTPUT buffer was returned. Resume it, then always run
			// a fresh drain so the flush still covers everything submitted before it.
			if !changed {
				return Ok(());
			}
		}
	}
}

impl V4l2 {
	/// Drain a Jetson, which takes no `V4L2_DEC_CMD_STOP`: an empty access unit ends the stream,
	/// and the decoder answers with an empty picture once every picture before it is out. It then
	/// takes nothing more until both queues restart.
	fn drain_jetson(&mut self) -> Result<(), Error> {
		let mut deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
		let index = loop {
			if self.follow_source_change()? {
				deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
			}
			self.reclaim_coded()?;
			self.drain()?;
			if let Some(index) = self.coded.take_free() {
				break index;
			}
			if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 decoder held every input buffer for {BUFFER_TIMEOUT:?}"
				)));
			}
			self.device.wait(POLL_INTERVAL);
		};
		self.coded.queue(&self.device, index, &[0], Duration::ZERO)?;

		// Once the decoder has the empty access unit it takes nothing more until both queues
		// restart, so every way out of here restarts them, whatever stopped the drain.
		match self.await_jetson_eos() {
			Ok(()) => self.reset(),
			Err(err) => {
				self.reset()?;
				Err(err)
			}
		}
	}

	/// Take a pending source change on a Jetson: collect the old format's last pictures and
	/// negotiate the new one. Returns whether there was one.
	fn follow_source_change(&mut self) -> Result<bool, Error> {
		if !self.device.take_source_change() {
			return Ok(false);
		}
		self.change_format()?;
		Ok(true)
	}

	/// Collect the old format's last pictures and negotiate the new one, once a source change
	/// has been taken. Taking it consumed the event, so nothing would announce the new format
	/// again: the decoder is [`Phase::Failed`] unless both succeed.
	fn change_format(&mut self) -> Result<(), Error> {
		if let Err(err) = self.drain_tail() {
			self.phase = Phase::Failed;
			return Err(err);
		}
		self.negotiate()
	}

	/// Wait for the empty picture that answers a Jetson's end of stream, collecting every
	/// picture before it.
	fn await_jetson_eos(&mut self) -> Result<(), Error> {
		let mut deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
		loop {
			let before = self.ready.len();
			// The decoder stops at the old format until it is renegotiated, so a change still
			// pending when the flush began holds back every access unit after it, the empty one
			// included. The end of the old format's pictures is not the end of the stream.
			if self.follow_source_change()? {
				deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
				continue;
			}
			if self.drain()? {
				if !self.follow_source_change()? {
					return Ok(());
				}
				deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
				continue;
			}
			if self.reclaim_coded()? > 0 || self.ready.len() > before {
				deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
			} else if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 decoder did not finish its drain within {DRAIN_TIMEOUT:?}"
				)));
			}
			self.device.wait(POLL_INTERVAL);
		}
	}
}

impl Backend for V4l2 {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		if let Phase::Failed = self.phase {
			return Err(failed());
		}
		// An empty buffer on OUTPUT is how a Jetson's decoder is told the stream ended (see
		// `drain_jetson`), so an access unit with nothing in it is never queued as one.
		if access_unit.is_empty() {
			return Ok(());
		}
		self.submit(&access_unit, timestamp, keyframe)?;

		// Before the first negotiation there is nowhere for a picture to go, so the
		// event is worth waiting for. After it, checking costs one ioctl and a
		// missed resolution change would decode the rest of the stream at the old
		// geometry.
		if let Phase::Sizing { since } = &mut self.phase {
			let since = *since.get_or_insert_with(Instant::now);
			let deadline = Instant::now().saturating_add(SOURCE_CHANGE_TIMEOUT);
			while !self.device.take_source_change() {
				if Instant::now() >= deadline {
					let waited = since.elapsed();
					if waited >= SOURCE_CHANGE_LIMIT {
						return Err(Error::codec(anyhow::anyhow!(
							"V4L2 decoder did not report the stream's size within {waited:?}"
						)));
					}
					tracing::debug!(
						decoder = NAME,
						?waited,
						"V4L2 decoder has not reported the stream's size"
					);
					return Ok(());
				}
				self.device.wait(POLL_INTERVAL);
			}
			self.negotiate()?;
		} else if self.device.take_source_change() {
			// The pictures decoded before the change are still in the CAPTURE queue,
			// and the kernel wants them taken before the queue is released.
			self.change_format()?;
		}

		self.drain()?;
		if self.device.jetson() {
			self.await_picture()?;
		}
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<super::Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}

	fn flush(&mut self) -> Result<(), Error> {
		match self.phase {
			Phase::Failed => Err(failed()),
			// A drain only begins with both queues streaming. Before the driver has
			// reported a format there is no CAPTURE queue and therefore no picture
			// it can hand back.
			Phase::Sizing { .. } => {
				// OUTPUT may still hold undecodable access units. The seek returns
				// them, so none can surface after the next stream's keyframe.
				self.reset()?;
				self.phase = Phase::Sizing { since: None };
				Ok(())
			}
			Phase::Decoding(_) => {
				self.drain_stream()?;
				self.submitted.clear();
				Ok(())
			}
		}
	}

	fn undecoded(&mut self) -> u64 {
		self.submitted.undecoded()
	}

	fn name(&self) -> &str {
		NAME
	}
}

#[cfg(test)]
mod test;
