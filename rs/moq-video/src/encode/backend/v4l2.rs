//! Hardware H.264 backend via the V4L2 stateful M2M encoder (Linux).
//!
//! The encoder most ARM SoCs ship: a Raspberry Pi's VideoCore (`bcm2835-codec`),
//! and the equivalent block on Rockchip, Amlogic, Allwinner, and Samsung parts.
//! Without it a Pi either republishes what `rpicam-vid` already encoded or
//! spends its CPU on openh264.
//!
//! Behind the opt-in `v4l2` feature. It costs nothing at build or run time (the
//! interface is ioctls on a device node and `kodecs-v4l` checks its bindings in),
//! and a host with no M2M node fails at open so automatic selection falls
//! through to the next encoder.
//!
//! Feeds the driver 8-bit 4:2:0 and takes back Annex-B with in-band SPS/PPS
//! ahead of every IDR, which is the avc3 shape the H.264 importer expects.
//! [`Layout`] owns where the samples go: the driver picks the raw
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
//!
//! An NVIDIA Jetson's encoder opens through [`open`] too, but is driven by [`jetson`].

use kio::clock::Instant;
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use kodecs_v4l::buffer::Flags;
use kodecs_v4l::control::{self, BitrateMode, Control, FrameSkipMode, H264Level, H264Profile, HeaderMode};
use kodecs_v4l::m2m::{self, Capture, Dequeue, Encoder, Layout, Output, Queue, Ready, Rect, Request};
use kodecs_v4l::{Device, Fraction};
use moq_net::Timestamp;

use super::super::encoder::{Applied, Codec, Config, FrameDrops, Qp};
use super::{Backend, Encoded, keyframe_unit};
use crate::color::{Matrix, Primaries, Range, Transfer};
use crate::device::v4l2::jetson::ENCODER;
use crate::device::v4l2::{self, Node, Role};
use crate::{Color, Error, Frame, Size};

mod jetson;

pub(crate) const NAME: &str = "v4l2";

/// Which node encodes: one that takes raw 4:2:0 in and gives H.264 back.
const ROLE: Role = Role {
	input: v4l2::RAW,
	output: &[v4l2::H264],
};

/// Open the V4L2 encoder for `config`: the Jetson's where the host has one or `config` names it,
/// the kernel's anywhere else.
pub(crate) fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
	match ENCODER.node(config.device.video()) {
		Some(node) => jetson::Jetson::open(node, config),
		None => V4l2::open(config),
	}
}

/// Whether the encoder [`open`] would pick for `codec` honors a cut, or there is none to pick.
pub(super) fn always_cuts(codec: Codec, device: &crate::Device) -> bool {
	let device = device.video();
	if codec != Codec::H264 || ENCODER.node(device).is_some() {
		return true;
	}
	let Ok((node, _)) = Node::open(&ROLE, device, Encoder::new) else {
		return true;
	};
	// A driver that cannot be asked fails the open as well.
	node.device.has_control(control::FORCE_KEY_FRAME).unwrap_or(true)
}

/// Raw frames the driver may hold at once. Enough to keep the hardware fed
/// while the caller converts the next frame, and no more: every buffer is a
/// full picture of memory on a board that has little.
const RAW_BUFFERS: NonZeroU32 = NonZeroU32::new(4).unwrap();

/// Coded buffers. More than [`RAW_BUFFERS`] so a run of large access units
/// never leaves the encoder with nowhere to write.
const CODED_BUFFERS: NonZeroU32 = NonZeroU32::new(8).unwrap();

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
	node: Node,
	encoder: Encoder,
	/// The OUTPUT queue: raw frames going in.
	raw: Output,
	/// The CAPTURE queue: coded access units coming back.
	coded: Capture,
	/// Where a raw frame's samples go in a `raw` buffer.
	layout: Layout,
	/// Bytes a raw frame takes in each plane of a `raw` buffer.
	used: Vec<usize>,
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
	fn open(config: &Config) -> Result<Box<dyn Backend>, Error> {
		if config.codec != Codec::H264 {
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} encodes H.264 only, except on an NVIDIA Jetson"
			)));
		}
		let size = config.size();
		size.validate("V4L2 encode of")?;

		let (node, encoder) = Node::open(&ROLE, config.device.video(), Encoder::new)?;
		let device = &node.device;

		// Before `VIDIOC_S_FMT`: bcm2835-codec picks its encoder configuration
		// from the profile and level at format time, and a level set afterwards
		// does not take.
		device
			.set_control(control::H264_PROFILE, H264Profile::ConstrainedBaseline)
			.map_err(node.err("set the H.264 profile"))?;
		device
			.set_control(control::H264_LEVEL, h264_level(config)?)
			.map_err(node.err("set the H.264 level"))?;
		device
			.set_control(
				control::GOP_SIZE,
				config.keyframe_interval().min(i32::MAX as u32) as i32,
			)
			.map_err(node.err("set the GOP size"))?;
		set_bitrate(device, config.resolved_bitrate().as_bps()).map_err(node.err("set the bitrate"))?;
		// Constant rate is what a live uplink wants: the congestion controller
		// already owns the rate, and a variable-rate encoder would spend it on the
		// wrong frames.
		node.try_control(control::BITRATE_MODE, BitrateMode::Cbr);
		// A driver that skips frames to hold the rate (s5p-mfc's level and buffer
		// limits) does so by default, so only a request to rule skips out touches
		// it. Both spellings, since s5p-mfc took the MFC51 one before the generic
		// one existed. A driver that takes neither may still skip, so it refuses.
		if config.frame_drops == FrameDrops::Never {
			let disabled = node.try_control(control::FRAME_SKIP_MODE, FrameSkipMode::Disabled)
				| node.try_control(control::MFC51_FRAME_SKIP_MODE, FrameSkipMode::Disabled);
			if !disabled {
				return Err(super::refuse_frame_drops(
					NAME,
					"the driver took no frame-skip control set to disabled",
				));
			}
		}
		let frame_drops = config.frame_drops;
		let qp = set_qp(&node, config.qp).map_err(node.err("query the quantizer controls"))?;

		// The parameter sets belong in the first access unit rather than on a coded
		// buffer of their own. A driver left in `HEADER_MODE_SEPARATE`, which is
		// s5p-mfc's default, emits them matched to no source frame and with no
		// timestamp worth publishing them under. Optional because not every driver
		// has the control, and [`Pending`] carries them into the next access unit
		// where it does not land.
		node.try_control(control::HEADER_MODE, HeaderMode::JoinedWithFirstFrame);

		// The two spellings of "repeat the parameter sets", neither of which every
		// driver has. A subscriber joining at any keyframe needs SPS/PPS in band
		// ahead of it, so if neither lands the track is only joinable at its first
		// keyframe and that is worth a warning.
		let repeat = node.try_control(control::REPEAT_SEQUENCE_HEADER, true)
			| node.try_control(control::PREPEND_SPS_PPS_TO_IDR, true);
		if !repeat {
			tracing::warn!(
				encoder = NAME,
				device = %node.path().display(),
				"driver repeats no parameter sets; subscribers can only join at the first keyframe"
			);
		}

		// A driver without the control keeps to `V4L2_CID_MPEG_VIDEO_GOP_SIZE`
		// alone, so every group falls on its boundary rather than the caller's.
		// Said once here; each refused cut then names the backend in its error.
		let cuts = device
			.has_control(control::FORCE_KEY_FRAME)
			.map_err(node.err("query the keyframe control"))?;
		if !cuts {
			tracing::info!(
				encoder = NAME,
				device = %node.path().display(),
				"driver takes no keyframe request; cuts are refused and groups fall on the GOP boundary"
			);
		}

		// Coded first, raw second, which is the order
		// `Documentation/userspace-api/media/v4l/dev-encoder.rst` gives under
		// "Initialization" and not just a preference: an encoder derives a new
		// OUTPUT format from the CAPTURE format it is given, so a raw format
		// negotiated first is one the driver is free to have replaced by the time
		// its stride is read.
		let coded = encoder
			.set_format(
				Queue::Capture,
				&Request {
					size: Some(coded_size(size)),
					..Request::new(size.width, size.height, v4l2::H264)
				},
			)
			.map_err(node.err("set the coded format"))?;
		if coded.fourcc != v4l2::H264 {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 encoder answered an H264 request with {}",
				coded.fourcc
			)));
		}

		let raw = encoder
			.set_format(
				Queue::Output,
				&Request {
					color: Some(color(config.resolved_color())?),
					..Request::new(size.width, size.height, v4l2::NV12)
				},
			)
			.map_err(node.err("set the raw format"))?;

		// Rate control spends the bitrate per unit of time, so it needs to know how
		// much time a frame is. A driver without the ioctl assumes 30.
		if let Err(err) = encoder.set_frame_interval(Fraction::new(
			config.framerate.denominator(),
			config.framerate.numerator(),
		)) {
			tracing::debug!(encoder = NAME, %err, "driver does not take a framerate");
		}

		let layout = Layout::new(&raw, Rect::new(size.width, size.height)).map_err(node.err("lay out a raw frame"))?;
		let used = raw.planes.iter().map(|plane| plane.size as usize).collect();

		tracing::info!(
			encoder = NAME,
			device = %node.path().display(),
			format = %raw.fourcc,
			stride = raw.planes[0].stride,
			width = size.width,
			height = size.height,
			"opened H.264 encoder"
		);

		let raw = encoder.output(RAW_BUFFERS).map_err(node.err("allocate raw buffers"))?;
		let coded = encoder
			.capture(CODED_BUFFERS)
			.map_err(node.err("allocate coded buffers"))?;

		Ok(Box::new(Self {
			node,
			encoder,
			raw,
			coded,
			layout,
			used,
			size,
			pending: Pending::default(),
			ready: VecDeque::new(),
			phase: Phase::Stopped,
			drainable: true,
			cuts,
			frame_drops,
			qp,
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
		self.raw.start().map_err(self.node.err("start the raw queue"))?;
		self.coded.start().map_err(self.node.err("start the coded queue"))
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
		self.raw.stop().map_err(self.node.err("stop the raw queue"))?;
		self.coded.stop().map_err(self.node.err("stop the coded queue"))?;
		// Frames the driver handed back unencoded, which no access unit answers,
		// and a header carried for a stream the reset encoder starts over.
		self.pending.forget();
		self.pending.header = None;
		self.phase = Phase::Stopped;
		Ok(())
	}

	/// Wait for the driver to release a raw buffer if it holds them all, for up to
	/// [`BUFFER_TIMEOUT`].
	fn wait_free(&mut self) -> Result<(), Error> {
		let deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
		loop {
			self.reclaim()?;
			if self.raw.buffer().is_some() || Instant::now() >= deadline {
				return Ok(());
			}
			self.wait(Ready::OUTPUT)?;
		}
	}

	/// Park until any of `interest` comes, or [`POLL_INTERVAL`] elapses.
	fn wait(&self, interest: Ready) -> Result<(), Error> {
		self.encoder
			.wait(interest, POLL_INTERVAL)
			.map_err(self.node.err("wait"))?;
		Ok(())
	}

	/// Take back every raw buffer the driver has finished reading.
	///
	/// A buffer flagged `V4L2_BUF_FLAG_ERROR` is one the driver gave up on, so no
	/// access unit will ever answer that frame.
	fn reclaim(&mut self) -> Result<(), Error> {
		while let Some(read) = self.raw.reclaim().map_err(self.node.err("reclaim a raw frame"))? {
			if read.flags.contains(Flags::ERROR) {
				tracing::warn!(encoder = NAME, "V4L2 encoder dropped a frame");
				self.pending.dropped(stamped(read.timestamp));
			}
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
			let frame = match self.coded.dequeue().map_err(self.node.err("dequeue an access unit"))? {
				Dequeue::Frame(frame) => frame,
				Dequeue::Empty => return Ok(false),
				Dequeue::Ended => return Ok(true),
			};

			let metadata = frame.metadata();
			let key = stamped(metadata.timestamp);
			let payload = access_unit(frame.plane(0).unwrap_or_default());
			// Back to the driver before anything can fail: a coded buffer left out
			// of the pool is one the encoder never gets to write again.
			drop(frame);

			if metadata.flags.contains(Flags::ERROR) {
				// Whatever is in the buffer is not a whole access unit, which is what a
				// `coded_size` too small for a keyframe produces. Publishing it would
				// put a truncated NAL in the middle of the track.
				tracing::warn!(
					encoder = NAME,
					bytes = payload.len(),
					"V4L2 encoder flagged an access unit bad"
				);
				self.pending.dropped(key);
			} else if !payload.is_empty()
				&& let Some((payload, timestamp)) = self.pending.matched(key, payload)
			{
				// The driver copies the raw buffer's timestamp onto the coded buffer its
				// work came out on, so this is the picture that was encoded rather than
				// whatever went in last, and the timestamp is that frame's own.
				// Read from the bitstream: drivers set `V4L2_BUF_FLAG_KEYFRAME` unevenly.
				let keyframe = keyframe_unit(Codec::H264, &payload);
				self.ready.push_back(Encoded::new(timestamp, payload, keyframe));
			}

			if metadata.flags.contains(Flags::LAST) {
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

		if self.drainable
			&& let Err(err) = self.encoder.drain()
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
			self.wait(Ready::CAPTURE | Ready::OUTPUT)?;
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
		self.encoder.resume().map_err(self.node.err("resume after a drain"))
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
			self.wait(Ready::CAPTURE | Ready::OUTPUT)?;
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
			// A button control, whose write is the request. It
			// applies to the next frame queued, so it goes in ahead of this one, and
			// before a raw buffer is taken so a refusal strands none. Open already
			// asked whether the driver has the control, so a refusal here is the
			// driver going back on its word, which is an error rather than a
			// quietly mislaid group boundary.
			self.node
				.device
				.set_control(control::FORCE_KEY_FRAME, ())
				.map_err(|err| {
					Error::codec(anyhow::anyhow!(
						"driver refused the keyframe request it advertised: {err}"
					))
				})?;
		}

		let key = key(frame.timestamp)?;
		let stamp = key.try_into().map_err(|_| moq_net::TimeOverflow)?;
		let i420 = frame.surface.to_i420()?;
		// Also reclaims finished input buffers, so the codec is drained even when
		// the caller never asks for output.
		self.wait_free()?;
		let mut buffer = self.raw.buffer().ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"V4L2 encoder held every input buffer for {BUFFER_TIMEOUT:?}"
			))
		})?;
		i420.write_v4l2(&mut buffer, &self.layout)?;
		buffer
			.queue(&self.used, stamp)
			.map_err(self.node.err("queue a raw frame"))?;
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
		set_bitrate(&self.node.device, bitrate).map_err(|err| {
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
fn set_qp(node: &Node, qp: Qp) -> std::io::Result<String> {
	const FLOOR: Control<i32> = control::H264_MIN_QP;
	const CEILING: Control<i32> = control::H264_MAX_QP;
	let device = &node.device;
	// Writes `value` and names what the driver took, `None` when it refuses.
	let write = |id: Control<i32>, value: u8, name: &str| {
		node.try_control(id, value.into()).then(|| match device.control(id) {
			Ok(took) => format!(", QP {name} {took}"),
			Err(_) => format!(", QP {name} {value} unconfirmed"),
		})
	};
	let bound = |id: Control<i32>, value: Option<u8>, name: &str| {
		let Some(value) = value else { return Ok(None) };
		if !device.has_control(id)? {
			return Ok(Some(format!(", no QP {name}")));
		}
		let wrote = write(id, value, name).unwrap_or_else(|| format!(", QP {name} {value} refused"));
		Ok::<_, std::io::Error>(Some(wrote))
	};
	// The driver's floor, read only when a ceiling might have to lower it.
	let driver_floor = qp.max.and_then(|_| device.control(FLOOR).ok());
	let lowered = qp.max.zip(driver_floor).filter(|&(max, floor)| floor > i32::from(max));
	let (floor, ceiling) = match (qp.min, lowered) {
		// Only the ceiling asked for, below the driver's floor.
		(None, Some((max, was))) => {
			if !device.has_control(CEILING)? {
				(None, Some(", no QP ceiling".to_string()))
			} else {
				let floor = bound(FLOOR, Some(max), "floor")?;
				match write(CEILING, max, "ceiling") {
					Some(ceiling) => (floor, Some(ceiling)),
					None => {
						let ceiling = Some(format!(", QP ceiling {max} refused"));
						match node.try_control(FLOOR, was) {
							true => (None, ceiling),
							false => (floor, ceiling),
						}
					}
				}
			}
		}
		(Some(_), Some(_)) => {
			let floor = bound(FLOOR, qp.min, "floor")?;
			(floor, bound(CEILING, qp.max, "ceiling")?)
		}
		(_, None) => {
			let ceiling = bound(CEILING, qp.max, "ceiling")?;
			(bound(FLOOR, qp.min, "floor")?, ceiling)
		}
	};
	Ok([floor, ceiling].into_iter().flatten().collect())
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

/// The [`key`] a buffer came back with. A negative one is no time, so it reads as
/// zero.
fn stamped(timestamp: kodecs_v4l::Timestamp) -> Duration {
	timestamp.try_into().unwrap_or_default()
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
		let timestamp = self.take_timestamp(key)?;
		let payload = match self.header.take() {
			Some(header) => join(&header, &payload),
			None => payload,
		};
		Some((payload, timestamp))
	}

	/// Take the timestamp of a buffer known to contain a picture, in either framing.
	fn take_timestamp(&mut self, key: Duration) -> Option<Timestamp> {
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
		Some(timestamp)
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

fn set_bitrate(device: &Device, bitrate: u64) -> std::io::Result<()> {
	device.set_control(control::BITRATE, bitrate.min(i32::MAX as u64) as i32)
}

/// How V4L2 names a color space, which the encoder may write into the stream so
/// it says what the pixels actually are.
///
/// # Errors
///
/// The HLG transfer, which V4L2 has no name for.
fn color(color: Color) -> Result<m2m::Color, Error> {
	Ok(m2m::Color {
		space: match color.primaries {
			Primaries::Smpte170m => m2m::ColorSpace::Smpte170m,
			Primaries::Bt470bg => m2m::ColorSpace::Bt470bg,
			Primaries::Bt709 => m2m::ColorSpace::Bt709,
			Primaries::Bt2020 => m2m::ColorSpace::Bt2020,
		},
		encoding: match color.matrix {
			Matrix::Bt601 => m2m::Encoding::Bt601,
			Matrix::Bt709 => m2m::Encoding::Bt709,
			Matrix::Bt2020 => m2m::Encoding::Bt2020,
		},
		transfer: match color.transfer {
			Transfer::Bt709 => m2m::Transfer::Bt709,
			Transfer::Pq => m2m::Transfer::Pq,
			Transfer::Hlg => return Err(Error::Unsupported("V4L2 cannot signal the HLG transfer".into())),
		},
		quantization: match color.range {
			Range::Limited => m2m::Quantization::Limited,
			Range::Full => m2m::Quantization::Full,
		},
	})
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
	code: H264Level,
	/// `MaxMBPS`: macroblocks per second.
	per_second: u32,
	/// `MaxFS`: macroblocks per frame.
	per_frame: u32,
	/// `MaxBR` for the Baseline profile, in kbit/s.
	kbps: u32,
}

/// Table A-1, as far as [`H264Level`] spells it. Level 1b
/// is left out: it fits nothing 1.1 does not.
const LEVELS: &[Level] = &[
	Level {
		code: H264Level::L1_0,
		per_second: 1_485,
		per_frame: 99,
		kbps: 64,
	},
	Level {
		code: H264Level::L1_1,
		per_second: 3_000,
		per_frame: 396,
		kbps: 192,
	},
	Level {
		code: H264Level::L1_2,
		per_second: 6_000,
		per_frame: 396,
		kbps: 384,
	},
	Level {
		code: H264Level::L1_3,
		per_second: 11_880,
		per_frame: 396,
		kbps: 768,
	},
	Level {
		code: H264Level::L2_0,
		per_second: 11_880,
		per_frame: 396,
		kbps: 2_000,
	},
	Level {
		code: H264Level::L2_1,
		per_second: 19_800,
		per_frame: 792,
		kbps: 4_000,
	},
	Level {
		code: H264Level::L2_2,
		per_second: 20_250,
		per_frame: 1_620,
		kbps: 4_000,
	},
	Level {
		code: H264Level::L3_0,
		per_second: 40_500,
		per_frame: 1_620,
		kbps: 10_000,
	},
	Level {
		code: H264Level::L3_1,
		per_second: 108_000,
		per_frame: 3_600,
		kbps: 14_000,
	},
	Level {
		code: H264Level::L3_2,
		per_second: 216_000,
		per_frame: 5_120,
		kbps: 20_000,
	},
	Level {
		code: H264Level::L4_0,
		per_second: 245_760,
		per_frame: 8_192,
		kbps: 20_000,
	},
	Level {
		code: H264Level::L4_1,
		per_second: 245_760,
		per_frame: 8_192,
		kbps: 50_000,
	},
	Level {
		code: H264Level::L4_2,
		per_second: 522_240,
		per_frame: 8_704,
		kbps: 50_000,
	},
	Level {
		code: H264Level::L5_0,
		per_second: 589_824,
		per_frame: 22_080,
		kbps: 135_000,
	},
	Level {
		code: H264Level::L5_1,
		per_second: 983_040,
		per_frame: 36_864,
		kbps: 240_000,
	},
	Level {
		code: H264Level::L5_2,
		per_second: 2_073_600,
		per_frame: 36_864,
		kbps: 240_000,
	},
	Level {
		code: H264Level::L6_0,
		per_second: 4_177_920,
		per_frame: 139_264,
		kbps: 240_000,
	},
	Level {
		code: H264Level::L6_1,
		per_second: 8_355_840,
		per_frame: 139_264,
		kbps: 480_000,
	},
	Level {
		code: H264Level::L6_2,
		per_second: 16_711_680,
		per_frame: 139_264,
		kbps: 800_000,
	},
];

/// The lowest H.264 level the config fits in.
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
fn h264_level(config: &Config) -> Result<H264Level, Error> {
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
		.map(|level| level.code)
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
fn access_unit(coded: &[u8]) -> Bytes {
	let end = coded.iter().rposition(|byte| *byte != 0).map_or(0, |at| at + 1);
	Bytes::copy_from_slice(&coded[..end])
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
			let taken = v4l2::jetson::present() && controls.contains(&format!("QP {name} "));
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
		if v4l2::jetson::present() {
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
		assert_eq!(h264_level(&config(320, 240, 30)).unwrap(), H264Level::L1_3);
		assert_eq!(h264_level(&config(640, 480, 30)).unwrap(), H264Level::L3_0);
		assert_eq!(h264_level(&config(1280, 720, 30)).unwrap(), H264Level::L3_1);
		assert_eq!(h264_level(&config(1920, 1080, 30)).unwrap(), H264Level::L4_0);
		assert_eq!(h264_level(&config(3840, 2160, 30)).unwrap(), H264Level::L5_1);
	}

	/// The same picture at twice the rate is twice the macroblocks per second,
	/// which is the column a frame-size lookup misses: 1080p60 is level 4.2, not
	/// 4.0, and 720p60 is 3.2.
	#[test]
	fn the_level_clears_the_framerate() {
		assert_eq!(h264_level(&config(1920, 1080, 60)).unwrap(), H264Level::L4_2);
		assert_eq!(h264_level(&config(1280, 720, 60)).unwrap(), H264Level::L3_2);
		assert_eq!(h264_level(&config(320, 240, 60)).unwrap(), H264Level::L2_1);
	}

	/// The bitrate is the third column. A 720p30 stream is level 3.1 until it is
	/// asked for more than 3.1's 14 Mbit/s.
	#[test]
	fn the_level_clears_the_bitrate() {
		let mut config = config(1280, 720, 30);
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(14_000_000));
		assert_eq!(h264_level(&config).unwrap(), H264Level::L3_1);
		config.bitrate = Some(moq_net::bandwidth::Rate::from_bps(14_000_001));
		assert_eq!(h264_level(&config).unwrap(), H264Level::L3_2);
	}

	/// The menu runs to 6.2, and 4K60 is already past 5.1: nothing is quietly
	/// labelled with a level it does not fit, and past the table there is no
	/// level to ask for at all.
	#[test]
	fn the_level_runs_to_the_end_of_the_menu() {
		assert_eq!(h264_level(&config(3840, 2160, 60)).unwrap(), H264Level::L5_2);
		assert_eq!(h264_level(&config(7680, 4320, 60)).unwrap(), H264Level::L6_1);
		assert_eq!(h264_level(&config(7680, 4320, 120)).unwrap(), H264Level::L6_2);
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
		assert_eq!(&access_unit(&buffer)[..], &[0, 0, 0, 1, 0x65, 0x88]);
		assert!(access_unit(&[0; 8]).is_empty());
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
}
