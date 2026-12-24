//! Hardware H.264 and H.265 backend via the V4L2 stateful M2M encoder (Linux).
//!
//! The encoder most ARM SoCs ship: a Raspberry Pi's VideoCore (`bcm2835-codec`),
//! and the equivalent block on Rockchip, Amlogic, Allwinner, and Samsung parts.
//! Without it a Pi either republishes what `rpicam-vid` already encoded or
//! spends its CPU on openh264.
//!
//! Behind the `v4l2` feature. It costs nothing at build or run time (the
//! interface is ioctls on a device node and `kodecs-v4l` checks its bindings in),
//! and a host with no M2M node fails at open so automatic selection falls
//! through to the next encoder.
//!
//! Feeds the driver 8-bit 4:2:0 and takes back Annex-B with in-band SPS/PPS
//! ahead of every IDR, which is the avc3 shape the H.264 importer expects.
//! [`Planes`](crate::v4l2::Planes) owns the layout: the driver picks the raw
//! fourcc, the stride, and the padded row count, and none of the three has to be
//! what was asked for.
//!
//! Two things the driver will not do by itself, both learned on a Pi:
//!   1. `bcm2835-codec` defaults to H.264 level 1.0, which is 176x144. The level
//!      has to be set from the resolution, framerate, and bitrate before
//!      `VIDIOC_S_FMT` or the encoder refuses anything larger, and no ioctl
//!      reports the default, so there is nothing to detect and the level is
//!      always set.
//!   2. Repeated parameter sets have two controls and drivers implement one
//!      each: `bcm2835-codec` has `REPEAT_SEQ_HEADER` and not
//!      `PREPEND_SPSPPS_TO_IDR`. Both are asked for and whichever lands wins,
//!      because a subscriber joining at a later keyframe can only start if that
//!      keyframe carries SPS/PPS.
//!
//! Run on a Raspberry Pi 4 (`bcm2835-codec`, `/dev/video11`): 640x360 at 30fps
//! comes out as Constrained Baseline with SPS and PPS ahead of every keyframe,
//! and plays back with a correct picture. The ioctl sequence is carried over
//! from an implementation that also ran on a Pi Zero 2 W and a Pi 3; those two
//! have not been re-run with this port.

use kio::clock::Instant;
use std::collections::VecDeque;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use kodecs_v4l::sys::{
	V4L2_CID_MPEG_MFC51_VIDEO_FORCE_FRAME_TYPE, V4L2_CID_MPEG_MFC51_VIDEO_FRAME_SKIP_MODE, V4L2_CID_MPEG_VIDEO_BITRATE,
	V4L2_CID_MPEG_VIDEO_BITRATE_MODE, V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME, V4L2_CID_MPEG_VIDEO_FRAME_SKIP_MODE,
	V4L2_CID_MPEG_VIDEO_GOP_SIZE, V4L2_CID_MPEG_VIDEO_H264_LEVEL, V4L2_CID_MPEG_VIDEO_H264_MAX_QP,
	V4L2_CID_MPEG_VIDEO_H264_MIN_QP, V4L2_CID_MPEG_VIDEO_H264_PROFILE, V4L2_CID_MPEG_VIDEO_HEADER_MODE,
	V4L2_CID_MPEG_VIDEO_HEVC_MAX_QP, V4L2_CID_MPEG_VIDEO_HEVC_MIN_QP, V4L2_CID_MPEG_VIDEO_PREPEND_SPSPPS_TO_IDR,
	V4L2_CID_MPEG_VIDEO_REPEAT_SEQ_HEADER, V4L2_ENC_CMD_START, V4L2_ENC_CMD_STOP,
	v4l2_mpeg_mfc51_video_force_frame_type_V4L2_MPEG_MFC51_VIDEO_FORCE_FRAME_TYPE_I_FRAME,
	v4l2_mpeg_mfc51_video_frame_skip_mode_V4L2_MPEG_MFC51_VIDEO_FRAME_SKIP_MODE_DISABLED,
	v4l2_mpeg_video_bitrate_mode_V4L2_MPEG_VIDEO_BITRATE_MODE_CBR,
	v4l2_mpeg_video_frame_skip_mode_V4L2_MPEG_VIDEO_FRAME_SKIP_MODE_DISABLED, v4l2_mpeg_video_h264_level,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_0,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_1,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_2,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_3,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_2_0,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_2_1,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_2_2,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_3_0,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_3_1,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_3_2,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_4_0,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_4_1,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_4_2,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_5_0,
	v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_5_1,
	v4l2_mpeg_video_h264_profile_V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE,
	v4l2_mpeg_video_header_mode_V4L2_MPEG_VIDEO_HEADER_MODE_JOINED_WITH_1ST_FRAME,
};
use moq_net::Timestamp;

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Qp};
use super::{Backend, Choice, Encoded, keyframe_unit};
use crate::v4l2::{self, Dequeue, Device, Dir, Engine, Planes, Queue, Rect, Request, Role};
use crate::{Error, Frame, FrameRate, I420, Size, Surface};

pub(crate) const NAME: &str = "v4l2";

/// Which node encodes `codec`: one that takes raw 4:2:0 in and gives the codec back under
/// either of its names, or `None` for a codec this backend does not encode.
fn role(codec: Codec) -> Option<Role> {
	let output: &'static [u32] = match codec {
		Codec::H264 => &[v4l2::H264],
		Codec::H265 => &[v4l2::HEVC, v4l2::H265],
		Codec::Av1 => return None,
	};
	Some(Role {
		input: v4l2::RAW,
		output,
	})
}

/// `libnvv4l2`'s controls, as offsets from `V4L2_CID_MPEG_BASE` in `v4l2_nv_extensions.h`: how
/// many frames apart IDR pictures fall, whether each carries the parameter sets, whether the SPS
/// carries a VUI, and whether that VUI says the samples are full range.
const V4L2_CID_MPEG_VIDEO_IDR_INTERVAL: u32 = 0x0099_0900 + 514;
const V4L2_CID_MPEG_VIDEOENC_INSERT_SPS_PPS_AT_IDR: u32 = 0x0099_0900 + 535;
const V4L2_CID_MPEG_VIDEOENC_INSERT_VUI: u32 = 0x0099_0900 + 546;
const V4L2_CID_MPEG_VIDEOENC_EXTENDED_COLORFORMAT: u32 = 0x0099_0900 + 548;

/// Whether this process's Jetson can encode, from the first open that has to know.
static ENGINE: Engine = Engine::new();

/// Encode one picture on the Jetson's engine.
fn try_engine() -> Result<(), Error> {
	let size = Size::new(320, 240);
	let config = Config {
		// Named, which opens without asking for the verdict this is for.
		backend: Choice::Named(NAME.to_owned()),
		..Config::new(size.width, size.height, FrameRate::integer(30))
	};
	answers(V4l2::open(&config)?.as_mut(), size)
}

/// Whether `encoder`, opened at `size`, gives back an access unit for a picture.
fn answers(encoder: &mut dyn Backend, size: Size) -> Result<(), Error> {
	let grey = I420::new(size, vec![0x80; I420::len(size)?])?;
	encoder.encode(&Frame::new(Timestamp::from_micros(0)?, Surface::I420(grey)), false)?;
	encoder.flush()?;
	match encoder.receive()? {
		Some(_) => Ok(()),
		None => Err(Error::codec(anyhow::anyhow!("a picture encoded to no access unit"))),
	}
}

/// Whether the node [`V4l2::open`] would pick for `codec` honors a cut, or there is none to pick.
pub(super) fn always_cuts(codec: Codec, device: &crate::Device) -> bool {
	role(codec).is_none_or(|role| v4l2::open(&role, device.video()).map_or(true, |device| takes_cuts(&device)))
}

/// Whether `device` takes a keyframe request. `libnvv4l2` answers no `VIDIOC_QUERYCTRL`; its
/// request is the one in `v4l2_nv_extensions.h`.
fn takes_cuts(device: &Device) -> bool {
	device.jetson() || device.has_control(V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME)
}

/// Raw frames the driver may hold at once. Enough to keep the hardware fed
/// while the caller converts the next frame, and no more: every buffer is a
/// full picture of memory on a board that has little.
const RAW_BUFFERS: u32 = 4;

/// Coded buffers. More than [`RAW_BUFFERS`] so a run of large access units
/// never leaves the encoder with nowhere to write.
const CODED_BUFFERS: u32 = 8;

/// How long [`Backend::encode`] waits for the driver to hand a raw buffer back
/// before giving up on the frame. Reached only if the hardware has stalled:
/// with [`RAW_BUFFERS`] outstanding, an encoder keeping up returns one within a
/// frame interval.
const BUFFER_TIMEOUT: Duration = Duration::from_millis(500);

/// How long [`Backend::flush`] waits for the codec to hand back an access unit
/// for a frame it has already taken.
const FLUSH_TIMEOUT: Duration = Duration::from_millis(500);

/// How long each wait inside those loops parks for. Short enough that the
/// timeouts above are honored closely, long enough not to spin.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

/// How much [`Pending`] will carry from coded buffers that hold no picture.
///
/// Parameter sets are a few hundred bytes, so nothing under this is reached by
/// a driver behaving as documented. Past it the driver is emitting something
/// that is neither a picture nor a header worth keeping, and holding more of it
/// would only put more of it in front of the next access unit.
const CARRY_LIMIT: usize = 64 * 1024;

pub(crate) struct V4l2 {
	device: Device,
	/// The OUTPUT queue: raw frames going in.
	raw: Queue,
	/// The CAPTURE queue: coded access units coming back.
	coded: Queue,
	/// Where a raw frame's samples go in a `raw` buffer.
	planes: Planes,
	size: Size,
	/// Frames the driver has taken and not yet answered with an access unit.
	pending: Pending,
	/// Access units dequeued and not yet received.
	ready: VecDeque<Encoded>,
	phase: Phase,
	/// Whether the driver takes `VIDIOC_ENCODER_CMD`. Cleared the first time it
	/// refuses one, after which a flush can only take what the codec has already
	/// finished.
	drainable: bool,
	/// Whether the driver has `V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME`, asked at
	/// open so a cut on a driver without it is refused up front rather than
	/// discovered on the frame it was meant for.
	cuts: bool,
	/// Whether the driver may skip a frame to hold the rate: ruled out once it
	/// took a frame-skip control set to disabled, which open requires under
	/// [`FrameDrops::Never`].
	frame_drops: FrameDrops,
	/// The quantizer bounds the driver took, as [`Applied`] names them; empty
	/// when [`Config::qp`] sets none.
	qp: String,
	/// Whether a Jetson surface has had to cross on the CPU for its colour format, which is
	/// logged once.
	recolored: bool,
}

/// Whether the queues stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
	/// Neither queue streams: no frame has gone in since open or since a drain
	/// that failed stopped them. The next frame starts both.
	Stopped,
	/// Both queues stream.
	Streaming,
	/// The queues could not be started or stopped, so the encoder takes no
	/// more frames.
	Failed,
}

/// The error every call reports once the encoder has failed.
fn failed() -> Error {
	Error::codec(anyhow::anyhow!(
		"the V4L2 encoder could not start or stop its queues and takes no more frames"
	))
}

impl V4l2 {
	pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		let size = config.size();
		size.validate("V4L2 encode of")?;

		let Some(role) = role(config.codec) else {
			return Err(Error::UnsupportedCodec(format!("{NAME} encodes H.264 and H.265 only")));
		};
		let device = v4l2::open(&role, config.device.video())?;
		// A caller that named this backend gets it, and any fault at the first frame.
		if device.jetson() && !matches!(config.backend, Choice::Named(_)) {
			ENGINE.check(try_engine)?;
		}

		let codec = config.codec;
		// The name this node takes the codec under, which `open` checked it offers.
		let offered = device.formats(Dir::Capture)?;
		let output = role
			.output
			.iter()
			.copied()
			.find(|code| offered.contains(code))
			.ok_or_else(|| Error::codec(anyhow::anyhow!("the V4L2 encoder stopped offering {codec:?}")))?;

		// bcm2835-codec takes its configuration only before the formats, and `libnvv4l2` only
		// after them.
		let (settings, (coded, raw)) = match device.jetson() {
			false => {
				let settings = configure(&device, config)?;
				(settings, negotiate(&device, config, size, output)?)
			}
			true => {
				let formats = negotiate(&device, config, size, output)?;
				(configure(&device, config)?, formats)
			}
		};
		let Settings { frame_drops, qp, cuts } = settings;

		let planes = Planes::new(&raw, Rect::whole(size))?;

		tracing::info!(
			encoder = NAME,
			device = %device.path().display(),
			format = v4l2::name(raw.pixelformat),
			stride = raw.planes[0].stride,
			width = size.width,
			height = size.height,
			codec = v4l2::name(coded.pixelformat),
			"opened encoder"
		);

		let raw = Queue::alloc(&device, Dir::Output, raw, RAW_BUFFERS)?;
		let coded = Queue::alloc(&device, Dir::Capture, coded, CODED_BUFFERS)?;

		Ok(Box::new(Self {
			device,
			raw,
			coded,
			planes,
			size,
			pending: Pending {
				codec: config.codec,
				..Pending::default()
			},
			ready: VecDeque::new(),
			phase: Phase::Stopped,
			drainable: true,
			cuts,
			frame_drops,
			qp,
			recolored: false,
		}))
	}

	/// Start both queues, which has to happen with a raw frame already queued.
	///
	/// bcm2835-codec wants the first OUTPUT buffer queued before `STREAMON` and
	/// the CAPTURE queue started last. The ordering is legal on every driver, so
	/// it is unconditional rather than a quirk to detect.
	///
	/// A start that fails partway is stopped again, so the next frame starts
	/// from the same place rather than finding one queue streaming without the
	/// other.
	fn start(&mut self) -> Result<(), Error> {
		match self.start_queues() {
			Ok(()) => {
				self.phase = Phase::Streaming;
				Ok(())
			}
			Err(err) => {
				self.stop()?;
				Err(err)
			}
		}
	}

	fn start_queues(&mut self) -> Result<(), Error> {
		self.raw.stream_on(&self.device)?;
		while let Some(index) = self.coded.take_free() {
			self.coded.queue(&self.device, index, &[], Duration::ZERO)?;
		}
		self.coded.stream_on(&self.device)
	}

	/// Stop both queues, which takes every buffer back from the driver and ends
	/// a drain in progress, or leave the encoder [`Phase::Failed`].
	///
	/// Stopping is the only way out of a drain that did not finish:
	/// `V4L2_ENC_CMD_START` fails with `EBUSY` while one is in progress. Stopping
	/// CAPTURE also resets the encoder, so the next frame begins a stream that
	/// needs nothing from before. See
	/// `Documentation/userspace-api/media/v4l/dev-encoder.rst`, "Drain" and
	/// "Reset".
	fn stop(&mut self) -> Result<(), Error> {
		self.phase = Phase::Failed;
		self.raw.stop(&self.device)?;
		self.coded.stop(&self.device)?;
		// Frames the driver handed back unencoded, which no access unit answers,
		// and a header carried for a stream the reset encoder starts over.
		self.pending.forget();
		self.pending.header = None;
		self.phase = Phase::Stopped;
		Ok(())
	}

	/// Take a raw buffer, waiting for the driver to release one if it holds them
	/// all.
	fn free_buffer(&mut self) -> Result<u32, Error> {
		let deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
		loop {
			self.reclaim()?;
			if let Some(index) = self.raw.take_free() {
				return Ok(index);
			}
			if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 encoder held every input buffer for {BUFFER_TIMEOUT:?}"
				)));
			}
			self.device.wait(POLL_INTERVAL);
		}
	}

	/// Take back every raw buffer the driver has finished reading.
	///
	/// A buffer flagged `V4L2_BUF_FLAG_ERROR` is one the driver gave up on, so no
	/// access unit will ever answer that frame.
	fn reclaim(&mut self) -> Result<(), Error> {
		while let Some(buffer) = self.raw.dequeue(&self.device)?.buffer() {
			if buffer.failed() {
				tracing::warn!(encoder = NAME, buffer = buffer.index, "V4L2 encoder dropped a frame");
				self.pending.dropped(buffer.timestamp);
			}
			self.raw.reclaim(buffer.index);
		}
		Ok(())
	}

	/// Queue every access unit the driver has finished, re-queueing each coded
	/// buffer as it is emptied.
	///
	/// Returns whether the driver marked the end of a sequence, which is how a
	/// drain knows it is over.
	fn drain(&mut self) -> Result<bool, Error> {
		self.reclaim()?;

		loop {
			let buffer = match self.coded.dequeue(&self.device)? {
				Dequeue::Buffer(buffer) => buffer,
				Dequeue::Empty => return Ok(false),
				// Past the buffer flagged `V4L2_BUF_FLAG_LAST`, which is the end of a
				// sequence just as much as the flag itself is.
				Dequeue::Ended => return Ok(true),
			};

			let payload = access_unit(self.coded.payload(&buffer, 0), buffer.written(0));
			// Back to the driver before anything can fail: a coded buffer left out
			// of the pool is one the encoder never gets to write again.
			self.coded.queue(&self.device, buffer.index, &[], Duration::ZERO)?;

			if buffer.failed() {
				// Whatever is in the buffer is not a whole access unit, which is what a
				// `coded_size` too small for a keyframe produces. Publishing it would
				// put a truncated NAL in the middle of the track.
				tracing::warn!(
					encoder = NAME,
					buffer = buffer.index,
					bytes = buffer.bytesused[0],
					"V4L2 encoder flagged an access unit bad"
				);
				self.pending.dropped(buffer.timestamp);
			} else if !payload.is_empty()
				&& let Some((payload, timestamp)) = self.pending.matched(buffer.timestamp, payload)
			{
				// The driver copies the raw buffer's timestamp onto the coded buffer its
				// work came out on, so this is the picture that was encoded rather than
				// whatever went in last, and the timestamp is that frame's own.
				// Read from the bitstream: drivers set `V4L2_BUF_FLAG_KEYFRAME` unevenly.
				let keyframe = keyframe_unit(self.pending.codec, &payload);
				self.ready.push_back(Encoded::new(timestamp, payload, keyframe));
			}

			if buffer.last() {
				return Ok(true);
			}
		}
	}

	/// Empty the codec's pipeline, leaving it ready for the frames that follow.
	///
	/// The kernel's drain sequence, which is the only thing that makes an encoder
	/// release a frame it is still holding: `V4L2_ENC_CMD_STOP`, dequeue CAPTURE
	/// until the buffer flagged `V4L2_BUF_FLAG_LAST`, then `V4L2_ENC_CMD_START` to
	/// resume with all the state from before the drain. See
	/// `Documentation/userspace-api/media/v4l/dev-encoder.rst`, "Drain".
	///
	/// Waiting is not a substitute for it. An encoder deeper than one-in-one-out
	/// (a lookahead, two-pass rate control) holds those frames until it is told
	/// the stream stopped, and a flush falls on every group boundary, so the first
	/// boundary would time out and take the broadcast with it. bcm2835-codec
	/// happens to be one-in-one-out, so a Pi would not have shown this.
	fn drain_tail(&mut self) -> Result<(), Error> {
		match self.phase {
			Phase::Failed => return Err(failed()),
			// The sequence needs both queues streaming. `VIDIOC_ENCODER_CMD`
			// succeeds without starting one otherwise, and nothing is held
			// before a frame goes in anyway.
			Phase::Stopped => return Ok(()),
			Phase::Streaming => {}
		}

		// `libnvv4l2` hands back every frame it takes without being told the stream stopped,
		// and takes `V4L2_ENC_CMD_STOP` without acting on it; the empty buffer it does end a
		// stream on leaves the encoder producing nothing until it is opened again.
		if self.device.jetson() {
			return self.wait_out();
		}

		if self.drainable
			&& let Err(err) = self.device.encoder_cmd(V4L2_ENC_CMD_STOP)
		{
			// A driver with no encoder command cannot be asked to stop, so the most
			// that can be done is to take what it has already finished: complete on a
			// one-in-one-out encoder, short of the tail on anything deeper.
			tracing::warn!(
				encoder = NAME,
				%err,
				"driver takes no encoder command; a group boundary can only drain what it has finished"
			);
			self.drainable = false;
		}

		match self.drainable {
			true => self.drain_to_last(),
			false => self.wait_out(),
		}
	}

	/// Run the rest of the drain sequence, up to and including the restart, or
	/// stop both queues when it fails.
	fn drain_to_last(&mut self) -> Result<(), Error> {
		let drained = self.resume_after_last();
		if drained.is_err() {
			self.stop()?;
		}
		drained
	}

	fn resume_after_last(&mut self) -> Result<(), Error> {
		let mut deadline = Instant::now().saturating_add(FLUSH_TIMEOUT);
		loop {
			let before = self.ready.len();
			if self.drain()? {
				break;
			}
			// Progress earns more time, so a slow encoder finishes a long tail while
			// a stalled one still gives up after `FLUSH_TIMEOUT` of silence.
			if self.ready.len() > before {
				deadline = Instant::now().saturating_add(FLUSH_TIMEOUT);
			} else if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 encoder did not finish its drain within {FLUSH_TIMEOUT:?}, holding {} frame(s)",
					self.pending.len()
				)));
			}
			self.device.wait(POLL_INTERVAL);
		}

		if !self.pending.is_empty() {
			// The drain is over, so these are frames the driver took and never
			// answered. Left standing they would make the next drain, or a fallback to
			// `wait_out`, believe the codec still owes something.
			tracing::debug!(
				encoder = NAME,
				frames = self.pending.len(),
				"V4L2 encoder ended its drain still owing access units"
			);
			self.pending.forget();
		}

		// A stopped encoder accepts OUTPUT buffers but does not process them, so
		// without this the frames after the boundary would sit in the driver.
		self.device.encoder_cmd(V4L2_ENC_CMD_START)?;
		Ok(())
	}

	/// Take what the codec has already finished, for a driver that cannot be told
	/// to stop.
	///
	/// Only a drain where the encoder holds nothing it has not been asked for,
	/// which is what an empty [`Pending`] says here.
	fn wait_out(&mut self) -> Result<(), Error> {
		let mut deadline = Instant::now().saturating_add(FLUSH_TIMEOUT);
		loop {
			let before = self.ready.len();
			self.drain()?;
			if self.pending.is_empty() {
				return Ok(());
			}
			if self.ready.len() > before {
				deadline = Instant::now().saturating_add(FLUSH_TIMEOUT);
			} else if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 encoder held {} frame(s) for {FLUSH_TIMEOUT:?} without encoding them",
					self.pending.len()
				)));
			}
			self.device.wait(POLL_INTERVAL);
		}
	}
}

impl Backend for V4l2 {
	fn encode(&mut self, frame: &Frame, cut: bool) -> Result<(), Error> {
		if self.phase == Phase::Failed {
			return Err(failed());
		}
		if frame.size() != self.size {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 encoder opened for {} was given a {} frame",
				self.size,
				frame.size()
			)));
		}

		if cut {
			// `libnvv4l2` applies the request to the next frame its engine picks up, not the next
			// one queued: with a frame still waiting the key lands a frame early (seen on JetPack 6).
			// Taking everything already queued first makes it this frame. A group boundary has
			// just flushed anyway, so this waits on nothing there.
			if self.device.jetson() && self.phase == Phase::Streaming {
				self.wait_out()?;
			}
			// A button control: the value is ignored, the write is the request. It
			// applies to the next frame queued, so it goes in ahead of this one, and
			// before a raw buffer is taken so a refusal strands none. Open already
			// asked whether the driver has the control, so a refusal here is the
			// driver going back on its word, which is an error rather than a
			// quietly mislaid group boundary.
			let (control, value) = match self.device.jetson() {
				true => (
					V4L2_CID_MPEG_MFC51_VIDEO_FORCE_FRAME_TYPE,
					v4l2_mpeg_mfc51_video_force_frame_type_V4L2_MPEG_MFC51_VIDEO_FORCE_FRAME_TYPE_I_FRAME as i32,
				),
				false => (V4L2_CID_MPEG_VIDEO_FORCE_KEY_FRAME, 0),
			};
			self.device.set_control(control, value).map_err(|err| {
				Error::codec(anyhow::anyhow!(
					"driver refused the keyframe request it advertised: {err}"
				))
			})?;
		}

		// Ahead of taking a buffer, so a timestamp with no time leaves none claimed.
		let key = key(frame.timestamp)?;
		// A frame the Jetson decoded or scaled is already in NVMM, which the VIC copies into the
		// encoder's buffer without the CPU. Anything else is written from I420.
		let source = match &frame.surface {
			Surface::DmaBuf(buffer) if self.device.jetson() => v4l2::nvmm(buffer).map(Source::Nvmm),
			_ => None,
		};
		let source = match source {
			Some(source) => source,
			None => Source::Cpu(frame.surface.to_i420()?),
		};
		// Also reclaims finished input buffers, so the codec is drained even when
		// the caller never asks for output.
		let index = self.free_buffer()?;
		let written = match &source {
			Source::Nvmm(nvmm) => match v4l2::write_nvmm(&self.raw, index, nvmm) {
				Ok(true) => Ok(()),
				// The encoder's buffers declare other colorimetry than the surface, which the VIC
				// would convert the samples to. The frame's `Color` describes them as they are, so
				// they cross unchanged on the CPU instead.
				Ok(false) => {
					if !std::mem::replace(&mut self.recolored, true) {
						tracing::debug!(
							encoder = NAME,
							"NVMM frames differ from the encoder's colour format; writing them from the CPU"
						);
					}
					frame
						.surface
						.to_i420()
						.and_then(|i420| self.planes.write(&mut self.raw, index, &i420))
				}
				Err(err) => Err(err),
			},
			Source::Cpu(i420) => self.planes.write(&mut self.raw, index, i420),
		};
		if let Err(err) = written {
			self.raw.reclaim(index);
			return Err(err);
		}

		let bytesused: Vec<u32> = self.raw.format().planes.iter().map(|plane| plane.sizeimage).collect();
		self.raw.queue(&self.device, index, &bytesused, key)?;
		self.pending.queued(key, frame.timestamp);

		if self.phase == Phase::Stopped {
			self.start()?;
		}

		self.drain()?;
		Ok(())
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		self.drain_tail()
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		// Settable on a streaming encoder and applied without an IDR, which is
		// exactly what the congestion controller wants. A driver that refuses gets
		// `BitrateUnsupported`, which leaves it encoding at its current rate rather
		// than stopping it.
		set_bitrate(&self.device, bitrate).map_err(|err| {
			tracing::debug!(encoder = NAME, %err, "driver refused a bitrate change");
			Error::BitrateUnsupported(NAME)
		})
	}

	fn can_cut(&self) -> bool {
		self.cuts
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn applied(&self) -> Applied {
		// B-frames and the codec's queue depth are the driver's defaults: nothing
		// here sets or reads them back.
		let skipping = match self.frame_drops {
			FrameDrops::Allowed => "",
			FrameDrops::Never => ", no frame skipping",
		};
		Applied::unconfirmed(format!(
			"CBR{}{skipping}; frame reordering and queue depth left to the driver",
			self.qp
		))
		.with_frame_drops(self.frame_drops)
	}
}

/// Ask the driver for the quantizer bounds `qp` sets, and read back what it
/// took: a driver clamps a value to its own range. Names the outcome for
/// [`Applied`], empty when `qp` sets neither bound.
///
/// A ceiling below the driver's current floor pulls the floor down to it, and
/// the floor goes first then, since a driver that keeps the floor at or below
/// the ceiling refuses the ceiling otherwise. Any other ceiling goes first, so
/// a floor above the driver's default ceiling is not refused for crossing it.
///
/// A floor lowered only to make room for the ceiling is lowered only when the
/// driver has a ceiling control, and is put back when the driver refuses the
/// ceiling, so a ceiling that does not take leaves the floor as it was. A
/// floor `qp` asks for itself stays set either way.
///
/// A Jetson takes both bounds in one control and reads neither back, so they are reported
/// unconfirmed.
fn set_qp(device: &Device, codec: Codec, qp: Qp) -> String {
	if device.jetson() {
		if qp == Qp::default() {
			return String::new();
		}
		let outcome = match device.set_qp_range(qp.min, qp.max) {
			Ok(()) => "unconfirmed",
			Err(err) => {
				tracing::warn!(encoder = NAME, %err, "the Jetson's encoder refused the quantizer bounds");
				"refused"
			}
		};
		return [("floor", qp.min), ("ceiling", qp.max)]
			.into_iter()
			.filter_map(|(name, value)| Some(format!(", QP {name} {} {outcome}", value?)))
			.collect();
	}
	// Each codec has its own pair: an H.265 encoder never reads the H.264 one.
	let (floor_id, ceiling_id) = match codec {
		Codec::H265 => (V4L2_CID_MPEG_VIDEO_HEVC_MIN_QP, V4L2_CID_MPEG_VIDEO_HEVC_MAX_QP),
		_ => (V4L2_CID_MPEG_VIDEO_H264_MIN_QP, V4L2_CID_MPEG_VIDEO_H264_MAX_QP),
	};
	// Writes `value` and names what the driver took, `None` when it refuses.
	let write = |id: u32, value: u8, name: &str| {
		device.try_control(id, value.into()).then(|| match device.control(id) {
			Ok(took) => format!(", QP {name} {took}"),
			Err(_) => format!(", QP {name} {value} unconfirmed"),
		})
	};
	let bound = |id: u32, value: Option<u8>, name: &str| {
		let value = value?;
		if !device.has_control(id) {
			return Some(format!(", no QP {name}"));
		}
		Some(write(id, value, name).unwrap_or_else(|| format!(", QP {name} {value} refused")))
	};
	// The driver's floor, read only when a ceiling might have to lower it.
	let driver_floor = qp.max.and_then(|_| device.control(floor_id).ok());
	let lowered = qp.max.zip(driver_floor).filter(|&(max, floor)| floor > i32::from(max));
	let (floor, ceiling) = match (qp.min, lowered) {
		// Only the ceiling asked for, below the driver's floor.
		(None, Some((max, was))) => {
			if !device.has_control(ceiling_id) {
				(None, Some(", no QP ceiling".to_string()))
			} else {
				let floor = bound(floor_id, Some(max), "floor");
				match write(ceiling_id, max, "ceiling") {
					Some(ceiling) => (floor, Some(ceiling)),
					None => {
						let ceiling = Some(format!(", QP ceiling {max} refused"));
						match device.try_control(floor_id, was) {
							true => (None, ceiling),
							false => (floor, ceiling),
						}
					}
				}
			}
		}
		(Some(_), Some(_)) => {
			let floor = bound(floor_id, qp.min, "floor");
			(floor, bound(ceiling_id, qp.max, "ceiling"))
		}
		(_, None) => {
			let ceiling = bound(ceiling_id, qp.max, "ceiling");
			(bound(floor_id, qp.min, "floor"), ceiling)
		}
	};
	[floor, ceiling].into_iter().flatten().collect()
}

/// The `struct timeval` a frame rides the driver under.
///
/// A key rather than the timestamp itself: the buffer carries whole
/// microseconds, and a [`Timestamp`] is an instant at its own scale, which a
/// round trip through microseconds would change. So the frame is looked up by
/// this and answered with the timestamp it arrived with. Refused for an
/// [unscaled](Timestamp::unscaled) timestamp, which has no time to carry.
fn key(timestamp: Timestamp) -> Result<Duration, moq_net::TimeOverflow> {
	Ok(Duration::from_micros(timestamp.as_micros()? as u64))
}

/// Where a frame's pixels come into the encoder from.
enum Source<'a> {
	/// A Jetson surface, copied in by the VIC.
	Nvmm(&'a crate::v4l2::NvmmSurface),
	/// CPU pixels, written in row by row.
	Cpu(std::borrow::Cow<'a, crate::I420>),
}

/// Which frame each coded buffer answers, and what to do with one that answers
/// none.
///
/// The driver copies an OUTPUT buffer's timestamp onto the CAPTURE buffer its
/// work came out on, so the timestamp is the only thing tying an access unit
/// back to a frame. Counting the two against each other does not work: under
/// `V4L2_MPEG_VIDEO_HEADER_MODE_SEPARATE` the first coded buffer is SPS/PPS
/// alone, answering no frame, and counting it would leave the encoder reporting
/// itself drained one access unit early at every group boundary while the
/// straggler surfaced in the next group ahead of its keyframe.
#[derive(Debug, Default)]
struct Pending {
	/// Frames queued and not yet answered, in the order they were queued: the
	/// key the driver will hand back, and the timestamp to answer it with.
	frames: VecDeque<(Duration, Timestamp)>,
	/// Bytes from a coded buffer that held no picture, waiting for the access
	/// unit to go in front of.
	header: Option<Bytes>,
	/// Set once a picture has answered no frame, so a driver that stamps
	/// nothing says so once rather than per access unit.
	unstamped: bool,
	/// The codec, whose NAL header says which buffers hold a picture.
	codec: Codec,
}

impl Pending {
	/// Record a frame handed to the driver under `key`.
	fn queued(&mut self, key: Duration, timestamp: Timestamp) {
		self.frames.push_back((key, timestamp));
	}

	/// How many frames the driver has taken and not answered.
	fn len(&self) -> usize {
		self.frames.len()
	}

	fn is_empty(&self) -> bool {
		self.frames.is_empty()
	}

	/// The access unit a coded buffer holds and the timestamp of the frame it
	/// answers, or `None` when it answers no frame.
	///
	/// Parameter sets that arrived on their own go in front of the next access
	/// unit instead of being published as a frame of their own, which is both what
	/// `HEADER_MODE_JOINED_WITH_1ST_FRAME` would have produced and what a
	/// subscriber joining at that keyframe needs.
	fn matched(&mut self, key: Duration, payload: Bytes) -> Option<(Bytes, Timestamp)> {
		// Decided on the bytes before the timestamp is consulted: parameter sets on
		// their own carry whatever timestamp the driver left behind, usually zero,
		// and zero is also a timestamp a real frame can have (the first one of a
		// capture, and the one [`Config::probe`] encodes). Matched by timestamp
		// alone, the header would be published as that frame and the picture that
		// answers it carried into the next access unit instead.
		if !has_picture(self.codec, &payload) {
			self.carry(payload);
			return None;
		}
		let Some(at) = self.frames.iter().position(|(frame, _)| *frame == key) else {
			// A picture that answers no frame has no timestamp to be published
			// under, and putting it in front of a later access unit would corrupt
			// the track rather than repair it. It means the driver is not copying
			// timestamps, which is worth saying once.
			if !self.unstamped {
				tracing::warn!(
					encoder = NAME,
					"V4L2 encoder answered a picture that matches no frame; the driver is not copying timestamps"
				);
				self.unstamped = true;
			}
			return None;
		};

		// Frames ahead of the match were taken and never answered, and an encoder
		// does not go back: nothing will answer them now.
		let (_, timestamp) = self.frames[at];
		self.frames.drain(..=at);
		let payload = match self.header.take() {
			Some(header) => join(&header, &payload),
			None => payload,
		};
		Some((payload, timestamp))
	}

	/// Hold a coded buffer that holds no picture, to go in front of the next one
	/// that does.
	///
	/// Discards everything held past [`CARRY_LIMIT`], including what arrived
	/// last: parameter sets are a few hundred bytes, so anything that large is
	/// not a header a subscriber needs.
	fn carry(&mut self, payload: Bytes) {
		let held = self.header.as_ref().map_or(0, Bytes::len);
		if held + payload.len() > CARRY_LIMIT {
			tracing::debug!(
				encoder = NAME,
				held,
				"V4L2 encoder discarded coded bytes that hold no picture"
			);
			self.header = None;
			return;
		}
		self.header = Some(match self.header.take() {
			Some(header) => join(&header, &payload),
			None => payload,
		});
	}

	/// Forget the frame a buffer answered without a usable access unit.
	///
	/// Only that frame: a raw buffer the driver gave up on says nothing about
	/// the frames queued before it, whose access units may still be on the way.
	fn dropped(&mut self, key: Duration) {
		if let Some(at) = self.frames.iter().position(|(frame, _)| *frame == key) {
			self.frames.remove(at);
		}
	}

	/// Forget every outstanding frame, for a drain the driver has declared over.
	fn forget(&mut self) {
		self.frames.clear();
	}
}

/// Concatenate two pieces of one access unit, which are already Annex-B and so
/// need nothing between them.
fn join(header: &[u8], payload: &[u8]) -> Bytes {
	let mut joined = BytesMut::with_capacity(header.len() + payload.len());
	joined.extend_from_slice(header);
	joined.extend_from_slice(payload);
	joined.freeze()
}

/// What [`configure`] settled.
struct Settings {
	frame_drops: FrameDrops,
	qp: String,
	cuts: bool,
}

/// Set the codec controls: profile, level, rate, keyframes and parameter sets.
fn configure(device: &Device, config: &Config) -> Result<Settings, Error> {
	// bcm2835-codec picks its encoder configuration from the profile and level at format time,
	// and a level set afterwards does not take. H.265 keeps the driver's own profile and level,
	// which no driver here needs told.
	if config.codec == Codec::H264 {
		device.set_control(
			V4L2_CID_MPEG_VIDEO_H264_PROFILE,
			v4l2_mpeg_video_h264_profile_V4L2_MPEG_VIDEO_H264_PROFILE_CONSTRAINED_BASELINE as i32,
		)?;
		device.set_control(V4L2_CID_MPEG_VIDEO_H264_LEVEL, h264_level(config)?)?;
	}
	device.set_control(
		V4L2_CID_MPEG_VIDEO_GOP_SIZE,
		config.keyframe_interval().min(i32::MAX as u32) as i32,
	)?;
	set_bitrate(device, config.resolved_bitrate().as_bps())?;
	// Constant rate is what a live uplink wants: the congestion controller
	// already owns the rate, and a variable-rate encoder would spend it on the
	// wrong frames.
	device.try_control(
		V4L2_CID_MPEG_VIDEO_BITRATE_MODE,
		v4l2_mpeg_video_bitrate_mode_V4L2_MPEG_VIDEO_BITRATE_MODE_CBR as i32,
	);
	// A driver that skips frames to hold the rate (s5p-mfc's level and buffer
	// limits) does so by default, so only a request to rule skips out touches
	// it. Both spellings, since s5p-mfc took the MFC51 one before the generic
	// one existed. A driver that takes neither may still skip, so it refuses.
	if config.frame_drops == FrameDrops::Never {
		let disabled = device.try_control(
			V4L2_CID_MPEG_VIDEO_FRAME_SKIP_MODE,
			v4l2_mpeg_video_frame_skip_mode_V4L2_MPEG_VIDEO_FRAME_SKIP_MODE_DISABLED as i32,
		) | device.try_control(
			V4L2_CID_MPEG_MFC51_VIDEO_FRAME_SKIP_MODE,
			v4l2_mpeg_mfc51_video_frame_skip_mode_V4L2_MPEG_MFC51_VIDEO_FRAME_SKIP_MODE_DISABLED as i32,
		);
		if !disabled {
			return Err(super::refuse_frame_drops(
				NAME,
				"the driver took no frame-skip control set to disabled",
			));
		}
	}
	let frame_drops = config.frame_drops;
	let qp = set_qp(device, config.codec, config.qp);

	// The parameter sets belong in the first access unit rather than on a coded
	// buffer of their own. A driver left in `HEADER_MODE_SEPARATE`, which is
	// s5p-mfc's default, emits them matched to no source frame and with no
	// timestamp worth publishing them under. Optional because not every driver
	// has the control, and [`Pending`] carries them into the next access unit
	// where it does not land.
	device.try_control(
		V4L2_CID_MPEG_VIDEO_HEADER_MODE,
		v4l2_mpeg_video_header_mode_V4L2_MPEG_VIDEO_HEADER_MODE_JOINED_WITH_1ST_FRAME as i32,
	);

	// The two spellings of "repeat the parameter sets", neither of which every
	// driver has. A subscriber joining at any keyframe needs SPS/PPS in band
	// ahead of it, so if neither lands the track is only joinable at its first
	// keyframe and that is worth a warning.
	let repeat = device.try_control(V4L2_CID_MPEG_VIDEO_REPEAT_SEQ_HEADER, 1)
		| device.try_control(V4L2_CID_MPEG_VIDEO_PREPEND_SPSPPS_TO_IDR, 1)
		| (device.jetson() && device.try_control(V4L2_CID_MPEG_VIDEOENC_INSERT_SPS_PPS_AT_IDR, 1));
	// `libnvv4l2` codes the GOP's keyframes as non-IDR I pictures unless told how often an IDR
	// falls, and only an IDR starts a group a subscriber can join.
	if device.jetson() {
		device.set_control(
			V4L2_CID_MPEG_VIDEO_IDR_INTERVAL,
			config.keyframe_interval().min(i32::MAX as u32) as i32,
		)?;
		// Without a VUI the stream names no colour at all, and a decoder guesses one from the size.
		// It is filled from the colorimetry of the raw format, except the range, which has a control
		// of its own.
		let full = config.resolved_color().range == crate::color::Range::Full;
		let described = device.try_control(V4L2_CID_MPEG_VIDEOENC_INSERT_VUI, 1)
			&& (!full || device.try_control(V4L2_CID_MPEG_VIDEOENC_EXTENDED_COLORFORMAT, 1));
		if !described {
			tracing::warn!(
				encoder = NAME,
				"the Jetson's encoder takes no colour description; players will guess the stream's colour"
			);
		}
	}
	if !repeat {
		tracing::warn!(
			encoder = NAME,
			device = %device.path().display(),
			"driver repeats no parameter sets; subscribers can only join at the first keyframe"
		);
	}

	// A driver without the control keeps to `V4L2_CID_MPEG_VIDEO_GOP_SIZE`
	// alone, so every group falls on its boundary rather than the caller's.
	// Said once here; each refused cut then names the backend in its error.
	let cuts = takes_cuts(device);
	if !cuts {
		tracing::info!(
			encoder = NAME,
			device = %device.path().display(),
			"driver takes no keyframe request; cuts are refused and groups fall on the GOP boundary"
		);
	}
	Ok(Settings { frame_drops, qp, cuts })
}

/// Negotiate the CAPTURE format for `output`, then the OUTPUT format, and declare the frame rate.
fn negotiate(device: &Device, config: &Config, size: Size, output: u32) -> Result<(v4l2::Format, v4l2::Format), Error> {
	// Coded first, raw second, which is the order
	// `Documentation/userspace-api/media/v4l/dev-encoder.rst` gives under
	// "Initialization" and not just a preference: an encoder derives a new
	// OUTPUT format from the CAPTURE format it is given, so a raw format
	// negotiated first is one the driver is free to have replaced by the time
	// its stride is read.
	let coded = device.set_format(
		Dir::Capture,
		&Request {
			pixelformat: output,
			size,
			sizeimage: Some(coded_size(size)),
			color: None,
		},
	)?;
	if coded.pixelformat != output {
		return Err(Error::codec(anyhow::anyhow!(
			"V4L2 encoder answered a {} request with {}",
			v4l2::name(output),
			v4l2::name(coded.pixelformat)
		)));
	}

	// `libnvv4l2` takes its raw frames only with the planes in separate buffers.
	let raw = device.set_format(
		Dir::Output,
		&Request {
			pixelformat: match device.jetson() {
				true => v4l2::NV12M,
				false => v4l2::NV12,
			},
			size,
			sizeimage: None,
			color: Some(config.resolved_color()),
		},
	)?;

	// Rate control spends the bitrate per unit of time, so it needs to know how
	// much time a frame is. A driver without the ioctl assumes 30.
	if let Err(err) = device.set_framerate(Dir::Output, config.framerate) {
		tracing::debug!(encoder = NAME, %err, "driver does not take a framerate");
	}
	Ok((coded, raw))
}

fn set_bitrate(device: &Device, bitrate: u64) -> Result<(), Error> {
	device.set_control(V4L2_CID_MPEG_VIDEO_BITRATE, bitrate.min(i32::MAX as u64) as i32)
}

/// Whether an Annex-B buffer holds a coded picture.
///
/// A VCL NAL (H.264 types 1 through 5, H.265 types 0 through 31) is what makes a buffer an
/// access unit; a buffer of parameter sets, SEI, or delimiters alone answers no frame. Start
/// codes cannot occur inside a NAL, so scanning for them finds every header.
fn has_picture(codec: Codec, annexb: &[u8]) -> bool {
	annexb.windows(4).any(|bytes| match (codec, bytes) {
		(Codec::H265, [0, 0, 1, header]) => (header >> 1) & 0x3f <= 31,
		(_, [0, 0, 1, header]) => (1..=5).contains(&(header & 0x1f)),
		_ => false,
	})
}

/// One row of H.264 Table A-1 (level limits), in the units the table uses.
struct Level {
	code: v4l2_mpeg_video_h264_level,
	/// `MaxMBPS`: macroblocks per second.
	per_second: u32,
	/// `MaxFS`: macroblocks per frame.
	per_frame: u32,
	/// `MaxBR` for the Baseline profile, in kbit/s.
	kbps: u32,
}

/// The four menu entries added in Linux 5.7, which `videodev2.h` on an older
/// build host does not have. The values are fixed by the UAPI, so they are
/// spelled here rather than taken from the bindings.
const LEVEL_5_2: v4l2_mpeg_video_h264_level = 16;
const LEVEL_6_0: v4l2_mpeg_video_h264_level = 17;
const LEVEL_6_1: v4l2_mpeg_video_h264_level = 18;
const LEVEL_6_2: v4l2_mpeg_video_h264_level = 19;

/// Table A-1, as far as `V4L2_CID_MPEG_VIDEO_H264_LEVEL` spells it. Level 1b
/// is left out: it fits nothing 1.1 does not.
const LEVELS: &[Level] = &[
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_0,
		per_second: 1_485,
		per_frame: 99,
		kbps: 64,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_1,
		per_second: 3_000,
		per_frame: 396,
		kbps: 192,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_2,
		per_second: 6_000,
		per_frame: 396,
		kbps: 384,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_1_3,
		per_second: 11_880,
		per_frame: 396,
		kbps: 768,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_2_0,
		per_second: 11_880,
		per_frame: 396,
		kbps: 2_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_2_1,
		per_second: 19_800,
		per_frame: 792,
		kbps: 4_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_2_2,
		per_second: 20_250,
		per_frame: 1_620,
		kbps: 4_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_3_0,
		per_second: 40_500,
		per_frame: 1_620,
		kbps: 10_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_3_1,
		per_second: 108_000,
		per_frame: 3_600,
		kbps: 14_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_3_2,
		per_second: 216_000,
		per_frame: 5_120,
		kbps: 20_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_4_0,
		per_second: 245_760,
		per_frame: 8_192,
		kbps: 20_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_4_1,
		per_second: 245_760,
		per_frame: 8_192,
		kbps: 50_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_4_2,
		per_second: 522_240,
		per_frame: 8_704,
		kbps: 50_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_5_0,
		per_second: 589_824,
		per_frame: 22_080,
		kbps: 135_000,
	},
	Level {
		code: v4l2_mpeg_video_h264_level_V4L2_MPEG_VIDEO_H264_LEVEL_5_1,
		per_second: 983_040,
		per_frame: 36_864,
		kbps: 240_000,
	},
	Level {
		code: LEVEL_5_2,
		per_second: 2_073_600,
		per_frame: 36_864,
		kbps: 240_000,
	},
	Level {
		code: LEVEL_6_0,
		per_second: 4_177_920,
		per_frame: 139_264,
		kbps: 240_000,
	},
	Level {
		code: LEVEL_6_1,
		per_second: 8_355_840,
		per_frame: 139_264,
		kbps: 480_000,
	},
	Level {
		code: LEVEL_6_2,
		per_second: 16_711_680,
		per_frame: 139_264,
		kbps: 800_000,
	},
];

/// The lowest H.264 level the config fits in, as the
/// `V4L2_CID_MPEG_VIDEO_H264_LEVEL` menu spells it.
///
/// All three limits count, not just the frame size: 1080p fits level 4.0 at
/// 30fps and needs 4.2 at 60, and a level that understates the stream is one a
/// driver may clamp the rate to and a decoder may refuse. bcm2835-codec defaults
/// to level 1.0, whose 99-macroblock limit is 176x144, so the level is always
/// set and always set before `VIDIOC_S_FMT`.
///
/// # Errors
///
/// A config past level 6.2, which no H.264 level fits and so nothing should be
/// asked to encode. A driver whose menu stops short of the level chosen refuses
/// the control instead, which fails the open the same way.
fn h264_level(config: &Config) -> Result<i32, Error> {
	let size = config.size();
	let per_frame = size.width.div_ceil(16) * size.height.div_ceil(16);
	let per_second = (u64::from(per_frame) * u64::from(config.framerate.numerator()))
		.div_ceil(u64::from(config.framerate.denominator()));
	let kbps = config.resolved_bitrate().as_bps().div_ceil(1_000);
	LEVELS
		.iter()
		.find(|level| {
			per_frame <= level.per_frame && per_second <= level.per_second as u64 && kbps <= level.kbps as u64
		})
		.map(|level| level.code as i32)
		.ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"{size} at {}fps and {kbps} kbit/s exceeds H.264 level 6.2",
				config.framerate
			))
		})
}

/// How large a coded buffer to ask for, since the driver cannot size an access
/// unit from the picture dimensions.
///
/// Half a raw frame is well clear of what a keyframe costs at any sane quality,
/// and the floor keeps a small picture's buffer larger than its own first
/// keyframe.
fn coded_size(size: Size) -> u32 {
	const MIN: u32 = 256 * 1024;
	const MAX: u32 = 4 * 1024 * 1024;
	(size.pixels().min(u32::MAX as u64) as u32 / 2).clamp(MIN, MAX)
}

/// Copy an access unit out of a coded buffer, without the driver's padding.
///
/// Trailing zeroes past the last NAL are `trailing_zero_8bits`, which a decoder
/// discards, and some drivers pad a coded buffer with them rather than reporting
/// the exact length. Dropping them is only safe because the profile is
/// constrained baseline, hence CAVLC: a CABAC stream can carry meaningful
/// `cabac_zero_words` in the same position.
fn access_unit(buffer: &[u8], bytesused: u32) -> Bytes {
	let used = (bytesused as usize).min(buffer.len());
	let end = buffer[..used]
		.iter()
		.rposition(|byte| *byte != 0)
		.map_or(0, |at| at + 1);
	Bytes::copy_from_slice(&buffer[..end])
}

#[cfg(test)]
mod tests {
	use super::*;

	fn config(width: u32, height: u32, framerate: u32) -> Config {
		Config::new(width, height, crate::FrameRate::new(framerate, 1).unwrap())
	}

	fn micros(micros: u64) -> Timestamp {
		Timestamp::from_micros(micros).unwrap()
	}

	/// Queue a frame the way [`Backend::encode`] does, keyed on its timestamp.
	fn queue(pending: &mut Pending, timestamp: Timestamp) {
		pending.queued(key(timestamp).unwrap(), timestamp);
	}

	/// The quantizer bounds reach a driver that has the controls, read back off
	/// it, and a driver without them says so. Skips without a V4L2 M2M H.264
	/// encoder.
	#[test]
	fn the_qp_bounds_reach_the_driver() {
		let config = Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			qp: Qp::default().with_min(26).with_max(34),
			..config(640, 360, 30)
		};
		let encoder = match crate::encode::Encoder::new(&config) {
			Ok(encoder) => encoder,
			Err(err) => {
				eprintln!("skipping: no V4L2 H.264 encoder: {err}");
				return;
			}
		};
		let controls = encoder.applied().controls;
		for name in ["floor", "ceiling"] {
			// A Jetson reads no bound back; `a_qp_ceiling_keeps_a_still_keyframe_sharp` sees it act.
			let taken = crate::v4l2::jetson_codecs() && controls.contains(&format!("QP {name} "));
			assert!(
				taken && !controls.contains("refused") || reached(&controls, name),
				"{name}: {controls}"
			);
		}
	}

	/// Whether the report `controls` says the QP bound `name` reached the
	/// driver: only a read-back value or a missing control counts, and a
	/// refused or unconfirmed bound did not reach it.
	fn reached(controls: &str, name: &str) -> bool {
		let prefix = format!("QP {name} ");
		let absent = format!("no QP {name}");
		controls.split([',', ';']).map(str::trim).any(|part| {
			part == absent
				|| part
					.strip_prefix(&prefix)
					.is_some_and(|took| took.parse::<i32>().is_ok())
		})
	}

	/// The report check accepts the strings [`set_qp`] and
	/// [`Backend::applied`] write for a bound that reached the driver, with or
	/// without the trailing note, and turns down the rest.
	#[test]
	fn the_qp_report_names_what_reached_the_driver() {
		const NOTE: &str = "; frame reordering and queue depth left to the driver";
		for tail in ["", NOTE] {
			let report = |qp: &str| format!("CBR{qp}{tail}");
			let read_back = report(", QP floor 26, QP ceiling 34");
			assert!(reached(&read_back, "floor"), "{read_back}");
			assert!(reached(&read_back, "ceiling"), "{read_back}");

			let missing = report(", QP floor 26, no QP ceiling");
			assert!(reached(&missing, "floor"), "{missing}");
			assert!(reached(&missing, "ceiling"), "{missing}");

			let refused = report(", QP floor 26, QP ceiling 34 refused");
			assert!(reached(&refused, "floor"), "{refused}");
			assert!(!reached(&refused, "ceiling"), "{refused}");

			let unconfirmed = report(", QP floor 26 unconfirmed, QP ceiling 34");
			assert!(!reached(&unconfirmed, "floor"), "{unconfirmed}");
			assert!(reached(&unconfirmed, "ceiling"), "{unconfirmed}");

			let unset = report("");
			assert!(!reached(&unset, "floor"), "{unset}");
			assert!(!reached(&unset, "ceiling"), "{unset}");
		}
	}

	/// A still, detailed picture's periodic keyframe is held near the bitrate;
	/// a ceiling keeps it sharp by spending past it instead. Skips without a
	/// V4L2 M2M H.264 encoder, or one without a ceiling.
	#[test]
	fn a_qp_ceiling_keeps_a_still_keyframe_sharp() {
		use super::super::test_util::still_keyframe;

		let at = |qp| Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			qp,
			..config(640, 360, 30)
		};
		let Some((held, _)) = still_keyframe(&at(Qp::default())) else {
			eprintln!("skipping: no V4L2 H.264 encoder");
			return;
		};
		let ceiling = |max| still_keyframe(&at(Qp::default().with_max(max))).unwrap();
		let (sharp, controls) = ceiling(34);
		if controls.contains("no QP ceiling") {
			eprintln!("skipping: the driver has no quantizer ceiling ({controls})");
			return;
		}
		eprintln!("second keyframe: {held} bytes without a ceiling, {sharp} with QP 34 ({controls})");
		if crate::v4l2::jetson_codecs() {
			// A Jetson's rate control spends about 0.6 s of the bitrate on this keyframe unasked, so a
			// ceiling has less to add than where the keyframe is held near one frame's share. What
			// shows the bound at work is that each finer ceiling costs more: an Orin NX codes 103042
			// bytes without one, 120078 at QP 34 and 170218 at QP 22.
			let (sharper, _) = ceiling(22);
			let grew = |from: usize, to: usize| to * 10 > from * 11;
			assert!(
				grew(held, sharp) && grew(sharp, sharper),
				"the keyframe did not sharpen with the ceiling: {held} -> {sharp} -> {sharper}"
			);
			return;
		}
		assert!(
			sharp > 2 * held,
			"the ceiling did not sharpen the keyframe: {held} -> {sharp}"
		);
	}

	/// The level has to clear the resolution, or bcm2835-codec refuses the format
	/// outright. Spot-checked against Table A-1 rather than the driver's menu, so
	/// a driver with a different menu ordering still gets a correct level.
	#[test]
	fn the_level_clears_the_resolution() {
		assert_eq!(h264_level(&config(320, 240, 30)).unwrap(), 4); // 1.3
		assert_eq!(h264_level(&config(640, 480, 30)).unwrap(), 8); // 3.0
		assert_eq!(h264_level(&config(1280, 720, 30)).unwrap(), 9); // 3.1
		assert_eq!(h264_level(&config(1920, 1080, 30)).unwrap(), 11); // 4.0
		assert_eq!(h264_level(&config(3840, 2160, 30)).unwrap(), 15); // 5.1
	}

	/// The same picture at twice the rate is twice the macroblocks per second,
	/// which is the column a frame-size lookup misses: 1080p60 is level 4.2, not
	/// 4.0, and 720p60 is 3.2.
	#[test]
	fn the_level_clears_the_framerate() {
		assert_eq!(h264_level(&config(1920, 1080, 60)).unwrap(), 13); // 4.2
		assert_eq!(h264_level(&config(1280, 720, 60)).unwrap(), 10); // 3.2
		assert_eq!(h264_level(&config(320, 240, 60)).unwrap(), 6); // 2.1
	}

	/// The bitrate is the third column. A 720p30 stream is level 3.1 until it is
	/// asked for more than 3.1's 14 Mbit/s.
	#[test]
	fn the_level_clears_the_bitrate() {
		let mut config = config(1280, 720, 30);
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(14_000_000));
		assert_eq!(h264_level(&config).unwrap(), 9); // 3.1
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(14_000_001));
		assert_eq!(h264_level(&config).unwrap(), 10); // 3.2
	}

	/// The menu runs to 6.2, and 4K60 is already past 5.1: nothing is quietly
	/// labelled with a level it does not fit, and past the table there is no
	/// level to ask for at all.
	#[test]
	fn the_level_runs_to_the_end_of_the_menu() {
		assert_eq!(h264_level(&config(3840, 2160, 60)).unwrap(), 16); // 5.2
		assert_eq!(h264_level(&config(7680, 4320, 60)).unwrap(), 18); // 6.1
		assert_eq!(h264_level(&config(7680, 4320, 120)).unwrap(), 19); // 6.2
		assert!(h264_level(&config(7680, 4320, 240)).is_err());
	}

	/// A VCL NAL is what makes a buffer a picture, behind either start code.
	#[test]
	fn a_picture_is_recognized_by_its_vcl_nal() {
		assert!(has_picture(Codec::H264, &[0, 0, 0, 1, 0x65]));
		assert!(has_picture(Codec::H264, &[0, 0, 1, 0x41]));
		// SPS, PPS, SEI, and an access unit delimiter are not pictures.
		assert!(!has_picture(
			Codec::H264,
			&[0, 0, 0, 1, 0x67, 0x42, 0, 0, 0, 1, 0x68, 0xce]
		));
		assert!(!has_picture(Codec::H264, &[0, 0, 0, 1, 0x06, 0, 0, 0, 1, 0x09]));
		assert!(!has_picture(Codec::H264, &[]));
		assert!(!has_picture(Codec::H264, &[0x65]));
	}

	#[test]
	fn the_coded_buffer_is_bounded() {
		assert_eq!(coded_size(Size::new(160, 120)), 256 * 1024);
		assert_eq!(coded_size(Size::new(1920, 1080)), 1920 * 1080 / 2);
		assert_eq!(coded_size(Size::new(7680, 4320)), 4 * 1024 * 1024);
	}

	/// A driver that pipelines answers a frame several buffers later, and only
	/// the timestamp says which frame that was.
	#[test]
	fn an_access_unit_is_matched_to_the_frame_it_came_from() {
		let mut pending = Pending::default();
		for at in [0, 33_000, 66_000] {
			queue(&mut pending, micros(at));
		}
		assert_eq!(pending.len(), 3);

		let payload = Bytes::from_static(&[0, 0, 0, 1, 0x65]);
		assert_eq!(
			pending.matched(Duration::from_micros(0), payload.clone()),
			Some((payload.clone(), micros(0)))
		);
		assert_eq!(pending.len(), 2);

		// A frame the driver skipped goes with the one that overtook it, since an
		// encoder never comes back to it.
		assert!(pending.matched(Duration::from_micros(66_000), payload).is_some());
		assert!(pending.is_empty());
	}

	/// The case a bare count gets wrong: a coded buffer that answers no frame at
	/// all, which is what `HEADER_MODE_SEPARATE` produces.
	#[test]
	fn separate_parameter_sets_join_the_next_access_unit() {
		let mut pending = Pending::default();
		queue(&mut pending, micros(500));

		// SPS/PPS on their own, under whatever timestamp the driver left behind.
		assert_eq!(
			pending.matched(Duration::from_micros(0), Bytes::from_static(&[0, 0, 0, 1, 0x67])),
			None
		);
		// Still owed the frame, which is what stops a flush finishing early.
		assert_eq!(pending.len(), 1);

		let (joined, _) = pending
			.matched(Duration::from_micros(500), Bytes::from_static(&[0, 0, 0, 1, 0x65]))
			.unwrap();
		assert_eq!(&joined[..], &[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x65]);
		assert!(pending.is_empty());
		// Carried once, not onto every access unit after it.
		let next = Bytes::from_static(&[0, 0, 0, 1, 0x41]);
		queue(&mut pending, micros(533));
		assert_eq!(
			pending.matched(Duration::from_micros(533), next.clone()),
			Some((next, micros(533)))
		);
	}

	/// The frame comes back with the timestamp it went in with, at its own
	/// scale. The driver carries whole microseconds, and a 90 kHz tick is not
	/// one, so anything rebuilt from the buffer would be a different instant.
	#[test]
	fn the_answer_carries_the_frame_timestamp_unchanged() {
		let ninety_khz = moq_net::Timescale::new(90_000).unwrap();
		let timestamp = Timestamp::new(3003, ninety_khz).unwrap();
		assert_ne!(
			Timestamp::from_micros(timestamp.as_micros().unwrap() as u64).unwrap(),
			timestamp
		);

		let mut pending = Pending::default();
		queue(&mut pending, timestamp);
		let (_, answered) = pending
			.matched(key(timestamp).unwrap(), Bytes::from_static(&[0, 0, 0, 1, 0x65]))
			.unwrap();
		assert_eq!(answered, timestamp);
	}

	/// The case the timestamp alone cannot settle: parameter sets stamped zero
	/// while the frame they precede is stamped zero too, which the first frame of
	/// a capture and the one [`Config::probe`] encodes both are. The header must
	/// not be published as that frame.
	#[test]
	fn parameter_sets_stamped_like_the_first_frame_still_join_it() {
		let mut pending = Pending::default();
		queue(&mut pending, micros(0));

		assert_eq!(
			pending.matched(
				Duration::ZERO,
				Bytes::from_static(&[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68])
			),
			None
		);
		assert_eq!(pending.len(), 1);

		let (joined, _) = pending
			.matched(Duration::ZERO, Bytes::from_static(&[0, 0, 0, 1, 0x65]))
			.unwrap();
		assert_eq!(&joined[..], &[0, 0, 0, 1, 0x67, 0, 0, 0, 1, 0x68, 0, 0, 0, 1, 0x65]);
		assert!(pending.is_empty());
	}

	/// What is carried in the hope of a picture to go in front of has to stop
	/// growing.
	#[test]
	fn unmatched_coded_buffers_stop_accumulating() {
		let mut pending = Pending::default();
		queue(&mut pending, micros(1));

		let payload = Bytes::from(vec![0u8; 8 * 1024]);
		for _ in 0..64 {
			assert_eq!(pending.matched(Duration::from_micros(0), payload.clone()), None);
			assert!(pending.header.as_ref().is_none_or(|held| held.len() <= CARRY_LIMIT));
		}
		// The frame is still owed, so a flush does not report the codec drained.
		assert_eq!(pending.len(), 1);
	}

	/// A picture that answers no frame is dropped, not carried: it has no
	/// timestamp to be published under, and in front of a later access unit it
	/// would be a second picture in one frame.
	#[test]
	fn an_unmatched_picture_is_not_carried() {
		let mut pending = Pending::default();
		queue(&mut pending, micros(500));

		let stray = Bytes::from_static(&[0, 0, 0, 1, 0x65, 0xaa]);
		assert_eq!(pending.matched(Duration::from_micros(999), stray), None);
		assert!(pending.unstamped);
		assert!(pending.header.is_none());
		assert_eq!(pending.len(), 1);

		let payload = Bytes::from_static(&[0, 0, 0, 1, 0x65]);
		assert_eq!(
			pending.matched(Duration::from_micros(500), payload.clone()),
			Some((payload, micros(500)))
		);
	}

	/// A frame the driver flagged bad is owed by nobody, and forgetting it must
	/// not shift the frames queued around it: the raw buffers come back in their
	/// own order, so a later frame can fail while an earlier one still has its
	/// access unit on the way.
	#[test]
	fn a_dropped_frame_leaves_the_rest_matchable() {
		let mut pending = Pending::default();
		for at in [10, 20, 30] {
			queue(&mut pending, micros(at));
		}

		pending.dropped(Duration::from_micros(20));
		assert_eq!(pending.len(), 2);
		// A timestamp that was never queued changes nothing.
		pending.dropped(Duration::from_micros(999));
		assert_eq!(pending.len(), 2);

		let payload = Bytes::from_static(&[0, 0, 0, 1, 0x65]);
		assert_eq!(
			pending.matched(Duration::from_micros(10), payload.clone()),
			Some((payload.clone(), micros(10)))
		);
		assert_eq!(
			pending.matched(Duration::from_micros(30), payload.clone()),
			Some((payload, micros(30)))
		);
		assert!(pending.is_empty());
	}

	/// The payload stops at the last non-zero byte, and a buffer the driver wrote
	/// nothing into is not an access unit at all.
	#[test]
	fn padding_is_not_part_of_the_access_unit() {
		let buffer = [0, 0, 0, 1, 0x65, 0x88, 0, 0, 0, 0];
		assert_eq!(&access_unit(&buffer, 10)[..], &[0, 0, 0, 1, 0x65, 0x88]);
		assert!(access_unit(&[0; 8], 8).is_empty());
		// `bytesused` past the mapping is clamped rather than trusted.
		assert_eq!(access_unit(&buffer, 64).len(), 6);
	}

	/// A driver that took the frame-skip control codes every frame, even under a
	/// cap far below what fresh noise costs, and one without it refuses to open.
	/// Skips without an M2M encoder node.
	#[test]
	fn a_driver_without_frame_skipping_codes_every_frame() {
		use super::super::test_util::noise_units;

		let config = Config {
			backend: crate::encode::Backend::Named(NAME.into()),
			bitrate: Some(moq_net::bandwidth::Rate::from_bps(50_000)),
			frame_drops: FrameDrops::Never,
			..config(320, 240, 30)
		};
		match crate::encode::Encoder::new(&config) {
			Ok(encoder) => assert_eq!(encoder.applied().frame_drops, FrameDrops::Never),
			Err(err) => {
				eprintln!("skipping: no V4L2 H.264 encoder that rules out frame skipping: {err}");
				return;
			}
		}
		let (fed, units) = noise_units(&config, 30).unwrap();
		assert_eq!(units, fed, "a frame dropped with frame skipping disabled");
	}

	/// On a Jetson, each codec's encoder gives back a stream its decoder turns into the
	/// pictures that went in, opening on a keyframe that carries the parameter sets and keying
	/// again where the caller cut. Skips on a host without a Jetson's codecs.
	#[test]
	fn a_jetson_round_trips_each_codec() {
		if !crate::v4l2::jetson_codecs() {
			return;
		}
		for codec in [Codec::H264, Codec::H265] {
			jetson_round_trip(codec);
		}
	}

	/// An encoder that takes a picture without coding it, as a Jetson's does where a container
	/// leaves the engines out, does not pass for one that works.
	#[test]
	fn only_an_encoder_that_codes_the_picture_answers() {
		use super::super::{open, probe};

		let _exclusive = probe::exclusive();
		let config = Config {
			backend: Choice::Named(probe::NAME.to_owned()),
			..config(320, 240, 30)
		};
		let mut encoder = open(&config).expect("open the probe");
		answers(encoder.as_mut(), config.size()).expect("the probe answers");

		probe::lose_tail();
		let mut encoder = open(&config).expect("open the probe again");
		assert!(answers(encoder.as_mut(), config.size()).is_err());
	}

	/// Pictures the CPU writes into the encoder's reused buffers are the ones coded, with none of
	/// the previous picture's bytes: the hardware reads through the CPU's caches. Skips on a host
	/// without a Jetson's codecs.
	#[test]
	fn cpu_frames_reach_the_jetson_encoder() {
		use crate::decode::backend::{self as decode, Codec as DecodeCodec};

		if !crate::v4l2::jetson_codecs() {
			return;
		}
		let size = Size::new(320, 240);
		let config = Config {
			backend: Choice::Named(NAME.into()),
			..config(size.width, size.height, 30)
		};
		let mut encoder = V4l2::open(&config).expect("open the encoder");
		let luma = |index: usize| [40u8, 200][index % 2];
		let mut units = Vec::new();
		for index in 0..40 {
			let mut data = vec![128u8; I420::len(size).unwrap()];
			data[..size.pixels() as usize].fill(luma(index));
			let picture = Surface::I420(I420::new(size, data).unwrap());
			encoder
				.encode(&Frame::new(micros(index as u64 * 33_333), picture), false)
				.expect("encode");
			units.extend(encoder.receive_all().expect("receive"));
		}
		units.extend(encoder.flush_all().expect("flush"));

		let config = crate::decode::Config {
			backend: crate::decode::Backend::Named(NAME.into()),
			..crate::decode::Config::new()
		};
		let mut decoder = decode::open(&DecodeCodec::H264.into(), &config).expect("open the decoder");
		let mut pictures = Vec::new();
		for unit in units {
			pictures.extend(
				decoder
					.decode_all(unit.payload, unit.timestamp, unit.keyframe)
					.expect("decode"),
			);
		}
		pictures.extend(decoder.flush_all().expect("decoder flush"));
		assert_eq!(pictures.len(), 40, "pictures went missing");
		for (index, picture) in pictures.iter().enumerate() {
			let i420 = picture.surface.to_i420().unwrap();
			let stale = i420.y().iter().filter(|&&y| y.abs_diff(luma(index)) > 40).count();
			assert_eq!(stale, 0, "picture {index} carries samples of the one before it");
		}
	}

	/// A flush that starts with a size change still pending gives back every picture: the old
	/// size's end of sequence is not taken for the end of the stream, so the picture after the
	/// change is not dropped. Skips on a host without a Jetson's codecs.
	#[test]
	fn a_jetson_flush_keeps_a_pending_size_change() {
		use crate::Surface;
		use crate::decode::backend::{self as decode, Codec as DecodeCodec};

		if !crate::v4l2::jetson_codecs() {
			return;
		}
		// The last size has one frame, so its source change is still pending when the flush
		// begins rather than handled by a later decode call.
		let sizes = [(crate::Size::new(320, 240), 4u64), (crate::Size::new(640, 480), 1)];
		let mut units = Vec::new();
		let mut index = 0u64;
		for (size, frames) in sizes {
			let config = Config {
				backend: crate::encode::Backend::Named(NAME.into()),
				..config(size.width, size.height, 30)
			};
			let mut encoder = V4l2::open(&config).expect("open the encoder");
			let rgba = vec![128u8; size.width as usize * size.height as usize * 4];
			for frame in 0..frames {
				let picture = Frame::new(micros(index * 33_333), Surface::rgba(&rgba, size).unwrap());
				encoder.encode(&picture, frame == 0).expect("encode");
				units.extend(encoder.receive_all().expect("receive"));
				index += 1;
			}
			units.extend(encoder.flush_all().expect("flush"));
		}
		assert_eq!(units.len() as u64, index, "access units went missing");

		let decode_config = crate::decode::Config {
			backend: crate::decode::Backend::Named(NAME.into()),
			..crate::decode::Config::new()
		};
		let mut decoder = decode::open(&DecodeCodec::H264.into(), &decode_config).expect("open the decoder");
		let mut pictures = Vec::new();
		for unit in units {
			pictures.extend(
				decoder
					.decode_all(unit.payload, unit.timestamp, unit.keyframe)
					.expect("decode"),
			);
		}
		pictures.extend(decoder.flush_all().expect("decoder flush"));
		let got: Vec<_> = pictures
			.iter()
			.map(|picture| (picture.surface.width(), picture.surface.height()))
			.collect();
		assert_eq!(got, [(320, 240), (320, 240), (320, 240), (320, 240), (640, 480)]);
	}

	/// With no backend named, a Jetson's encoder is the one chosen for every codec it encodes:
	/// the NVIDIA backends ahead of it fail there and fall through to it.
	#[test]
	fn auto_chooses_the_jetson_encoder() {
		if !crate::v4l2::jetson_codecs() {
			return;
		}
		for codec in [Codec::H264, Codec::H265] {
			let config = Config {
				codec,
				backend: crate::encode::Backend::Auto,
				..config(320, 240, 30)
			};
			let encoder = super::super::open(&config).unwrap_or_else(|e| panic!("open {codec:?}: {e}"));
			assert_eq!(encoder.name(), NAME, "{codec:?}");
		}
	}

	fn jetson_round_trip(codec: Codec) {
		use crate::decode::backend::{self as decode, Codec as DecodeCodec};
		use crate::{I420, Surface};

		const FRAMES: u64 = 8;
		// A group boundary drains the encoder, after which it has to take frames again.
		const FLUSH: u64 = 3;
		const CUT: u64 = 5;

		let size = crate::Size::new(320, 240);
		let config = Config {
			codec,
			backend: crate::encode::Backend::Named(NAME.into()),
			..config(size.width, size.height, 30)
		};
		let mut encoder = V4l2::open(&config).unwrap_or_else(|e| panic!("open the {codec:?} encoder: {e}"));

		// A gradient in both axes, so a stride or chroma-order slip shows as a large error.
		let (w, h) = (size.width as usize, size.height as usize);
		let mut rgba = vec![255u8; w * h * 4];
		for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
			let (x, y) = (index % w, index / w);
			pixel[..3].copy_from_slice(&[
				(x * 255 / w) as u8,
				(y * 255 / h) as u8,
				((x + y) * 255 / (w + h)) as u8,
			]);
		}
		let expected = I420::from_rgba_inferred(&rgba, size).unwrap();

		let mut units = Vec::new();
		for index in 0..FRAMES {
			let frame = Frame::new(micros(index * 33_333), Surface::rgba(&rgba, size).unwrap());
			let cut = index == 0 || index == CUT;
			encoder.encode(&frame, cut).expect("encode");
			units.extend(encoder.receive_all().expect("receive"));
			if index == FLUSH {
				units.extend(encoder.flush_all().expect("flush mid-stream"));
			}
		}
		units.extend(encoder.flush_all().expect("flush"));

		assert_eq!(units.len() as u64, FRAMES, "{codec:?}: access units went missing");
		assert!(units[0].keyframe, "{codec:?}: the stream does not open on a keyframe");
		let parameters = |annexb: &[u8]| {
			annexb.windows(4).any(|bytes| match (codec, bytes) {
				(Codec::H265, [0, 0, 1, header]) => (header >> 1) & 0x3f == 33,
				(_, [0, 0, 1, header]) => header & 0x1f == 7,
				_ => false,
			})
		};
		assert!(
			parameters(&units[0].payload),
			"{codec:?}: the first keyframe carries no SPS"
		);
		// The transfer curves of BT.601 and BT.709 are one curve under two code points.
		let declared = match codec {
			Codec::H264 => moq_mux::codec::h264::config(&units[0].payload),
			Codec::H265 => moq_mux::codec::h265::config(&units[0].payload),
			Codec::Av1 => unreachable!("V4L2 encodes no AV1"),
		};
		let color = declared.expect("parameter sets").color;
		let color = color.unwrap_or_else(|| panic!("{codec:?}: the SPS describes no colour"));
		assert_eq!(
			(color.primaries, color.matrix),
			(Some(6), Some(6)),
			"{codec:?}: {color:?}"
		);
		assert!(encoder.can_cut(), "{codec:?}: the encoder takes no keyframe request");
		assert!(units[CUT as usize].keyframe, "{codec:?}: the cut did not key");
		for (index, unit) in units.iter().enumerate() {
			assert_eq!(
				unit.timestamp,
				micros(index as u64 * 33_333),
				"{codec:?}: unit {index} out of order"
			);
			assert_eq!(
				unit.keyframe,
				keyframe_unit(codec, &unit.payload),
				"{codec:?}: unit {index}"
			);
		}

		let decode_config = crate::decode::Config {
			backend: crate::decode::Backend::Named(NAME.into()),
			..crate::decode::Config::new()
		};
		let target = match codec {
			Codec::H264 => DecodeCodec::H264,
			Codec::H265 => DecodeCodec::H265,
			Codec::Av1 => unreachable!("V4L2 encodes no AV1"),
		};
		let mut decoder = decode::open(&target.into(), &decode_config).expect("open the decoder");
		let mut pictures = Vec::new();
		for unit in units {
			pictures.extend(
				decoder
					.decode_all(unit.payload, unit.timestamp, unit.keyframe)
					.expect("decode"),
			);
		}
		pictures.extend(decoder.flush_all().expect("decoder flush"));
		assert_eq!(pictures.len() as u64, FRAMES, "{codec:?}: pictures went missing");

		// A lossy round trip of this smooth gradient lands within a few code values; a swapped
		// chroma plane or a stride bug misses by 30 or more.
		for (index, picture) in pictures.iter().enumerate() {
			let i420 = picture.surface.to_i420().unwrap();
			assert_eq!((i420.width(), i420.height()), (expected.width(), expected.height()));
			for (plane, (a, b)) in [
				(i420.y(), expected.y()),
				(i420.u(), expected.u()),
				(i420.v(), expected.v()),
			]
			.into_iter()
			.enumerate()
			{
				let error = a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u64).sum::<u64>() / a.len() as u64;
				assert!(
					error < 8,
					"{codec:?}: picture {index} plane {plane} is off by {error} on average"
				);
			}
		}
	}

	/// On a Jetson, a transcode keeps its frames in NVMM from the decoder through the VIC's
	/// scaling into the encoder, and the pictures that come out the far end are the ones that
	/// went in. Skips on a host without a Jetson's codecs.
	#[test]
	fn a_jetson_transcodes_without_the_cpu() {
		use crate::decode::backend::{self as decode, Codec as DecodeCodec};
		use crate::{I420, Output, Surface};

		if !crate::v4l2::jetson_codecs() {
			return;
		}
		const FRAMES: u64 = 6;
		let (size, scaled) = (crate::Size::new(320, 240), crate::Size::new(160, 120));

		let (w, h) = (size.width as usize, size.height as usize);
		let mut rgba = vec![255u8; w * h * 4];
		for (index, pixel) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
			let (x, y) = (index % w, index / w);
			pixel[..3].copy_from_slice(&[
				(x * 255 / w) as u8,
				(y * 255 / h) as u8,
				((x + y) * 255 / (w + h)) as u8,
			]);
		}
		let source = I420::from_rgba_inferred(&rgba, size).unwrap();

		let encoder = |size: crate::Size| {
			V4l2::open(&Config {
				codec: Codec::H264,
				backend: crate::encode::Backend::Named(NAME.into()),
				..config(size.width, size.height, 30)
			})
			.expect("open the encoder")
		};
		let decoder = |output: Output| {
			let config = crate::decode::Config {
				backend: crate::decode::Backend::Named(NAME.into()),
				output,
				..crate::decode::Config::new()
			};
			decode::open(&DecodeCodec::H264.into(), &config).expect("open the decoder")
		};
		let close = |picture: &I420, expected: &I420, what: &str| {
			assert_eq!(
				(picture.width(), picture.height()),
				(expected.width(), expected.height()),
				"{what}"
			);
			for (plane, (a, b)) in [
				(picture.y(), expected.y()),
				(picture.u(), expected.u()),
				(picture.v(), expected.v()),
			]
			.into_iter()
			.enumerate()
			{
				let error = a.iter().zip(b).map(|(&x, &y)| x.abs_diff(y) as u64).sum::<u64>() / a.len() as u64;
				assert!(error < 8, "{what}: plane {plane} is off by {error} on average");
			}
		};

		// The source stream, from CPU frames.
		let mut first = encoder(size);
		let mut units = Vec::new();
		for index in 0..FRAMES {
			let frame = Frame::new(micros(index * 33_333), Surface::rgba(&rgba, size).unwrap());
			first.encode(&frame, index == 0).expect("encode the source");
			units.extend(first.receive_all().expect("receive"));
		}
		units.extend(first.flush_all().expect("flush"));

		// Decoded into NVMM, scaled on the VIC, encoded from NVMM.
		let mut native = decoder(Output::Native);
		let mut second = encoder(scaled);
		let mut transcoded = Vec::new();
		let mut pictures = Vec::new();
		for unit in units {
			pictures.extend(
				native
					.decode_all(unit.payload, unit.timestamp, unit.keyframe)
					.expect("decode"),
			);
		}
		pictures.extend(native.flush_all().expect("decoder flush"));
		assert_eq!(pictures.len() as u64, FRAMES, "pictures went missing");
		for (index, picture) in pictures.into_iter().enumerate() {
			let Surface::DmaBuf(buffer) = &picture.surface else {
				panic!("picture {index} left NVMM for the CPU");
			};
			assert!(v4l2::nvmm(buffer).is_some(), "picture {index} is not a Jetson surface");
			// What a consumer off the Jetson's engines imports.
			buffer.export().expect("export the NVMM DMA-BUF");
			// What a consumer without the Jetson's engines gets, read back through the mapping.
			close(
				&picture.surface.to_i420().unwrap(),
				&source,
				"a decoded picture read back",
			);

			let small = picture
				.resize(scaled, &crate::resize::Config::default())
				.expect("resize");
			let Surface::DmaBuf(buffer) = &small.surface else {
				panic!("picture {index} was scaled on the CPU");
			};
			assert!(
				v4l2::nvmm(buffer).is_some(),
				"scaled picture {index} is not a Jetson surface"
			);
			second.encode(&small, index == 0).expect("encode from NVMM");
			transcoded.extend(second.receive_all().expect("receive"));
		}
		transcoded.extend(second.flush_all().expect("flush"));
		assert_eq!(transcoded.len() as u64, FRAMES, "transcoded access units went missing");

		// The far end, read on the CPU, against the source scaled on the CPU.
		let expected = source.resize(scaled).unwrap();
		let mut cpu = decoder(Output::Cpu);
		let mut decoded = Vec::new();
		for unit in transcoded {
			decoded.extend(
				cpu.decode_all(unit.payload, unit.timestamp, unit.keyframe)
					.expect("decode the transcode"),
			);
		}
		decoded.extend(cpu.flush_all().expect("decoder flush"));
		assert_eq!(decoded.len() as u64, FRAMES, "transcoded pictures went missing");
		for picture in &decoded {
			let Surface::I420(i420) = &picture.surface else {
				panic!("Output::Cpu handed out a GPU surface");
			};
			close(i420, &expected, "a transcoded picture");
		}
	}
}
