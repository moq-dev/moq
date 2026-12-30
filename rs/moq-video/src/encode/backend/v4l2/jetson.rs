//! An NVIDIA Jetson's H.264, H.265 and AV1 encoder, through `libnvv4l2`.
//!
//! The library names its queues and buffers the way V4L2 does, so what a coded buffer means is
//! shared with the kernel's encoder, and what drives them is here. It differs in that:
//!
//! - controls come after the formats, and each through `VIDIOC_S_EXT_CTRLS`
//! - raw frames go in with luma and chroma in buffers of their own
//! - it codes every frame it is given without being told the stream stopped, so a flush waits
//!   for the answers. It takes `V4L2_ENC_CMD_STOP` without acting on it.
//! - a frame the Jetson decoded or scaled crosses on the VIC, without the CPU

use std::borrow::Cow;
use std::collections::VecDeque;
use std::path::Path;
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use kio::clock::Instant;
use kodecs_v4l::FourCC;
use kodecs_v4l::m2m::Request;
use moq_net::Timestamp;
use scuffle_av1::{ObuHeader, ObuType};

use super::{
	Applied, Backend, Codec, Config, Encoded, FrameDrops, NAME, Pending, Phase, Qp, coded_size, color, failed,
	h264_level, key, keyframe_unit,
};
use crate::device::v4l2::H264;
use crate::device::v4l2::jetson::{
	AV1, CONTROL_BASE, Dequeue, Device, Dir, ENCODER, Format, H265, NM12, Nvmm, Queue, nvmm, semi_planar, write_nvmm,
};
use crate::encode::encoder::Backend as Choice;
use crate::{Color, Error, Frame, FrameRate, I420, Size, Surface};

/// The standard controls `libnvv4l2` takes, as `v4l2-controls.h` numbers them, with the menu
/// entry each is set to.
const GOP_SIZE: u32 = CONTROL_BASE + 203;
const BITRATE_MODE: u32 = CONTROL_BASE + 206;
const BITRATE_MODE_CBR: i32 = 1;
const BITRATE: u32 = CONTROL_BASE + 207;
const HEADER_MODE: u32 = CONTROL_BASE + 216;
const HEADER_MODE_JOINED_WITH_1ST_FRAME: i32 = 1;
const REPEAT_SEQ_HEADER: u32 = CONTROL_BASE + 226;
const H264_LEVEL: u32 = CONTROL_BASE + 359;
const H264_PROFILE: u32 = CONTROL_BASE + 363;
const H264_PROFILE_CONSTRAINED_BASELINE: i32 = 1;
const PREPEND_SPSPPS_TO_IDR: u32 = CONTROL_BASE + 644;
const FRAME_SKIP_MODE: u32 = CONTROL_BASE + 646;
const FRAME_SKIP_MODE_DISABLED: i32 = 0;

/// Samsung's controls, which `libnvv4l2` reuses, from `V4L2_CID_MPEG_MFC51_BASE`.
const MFC51_BASE: u32 = 0x0099_1100;
const MFC51_FRAME_SKIP_MODE: u32 = MFC51_BASE + 2;
const MFC51_FORCE_FRAME_TYPE: u32 = MFC51_BASE + 3;
const MFC51_FORCE_FRAME_TYPE_I_FRAME: i32 = 1;

/// `libnvv4l2`'s own controls, from `v4l2_nv_extensions.h`: how many frames apart IDR pictures
/// fall, whether each carries the parameter sets, whether the SPS carries a VUI, and whether that
/// VUI says the samples are full range.
const IDR_INTERVAL: u32 = CONTROL_BASE + 514;
const INSERT_SPS_PPS_AT_IDR: u32 = CONTROL_BASE + 535;
const INSERT_VUI: u32 = CONTROL_BASE + 546;
const EXTENDED_COLORFORMAT: u32 = CONTROL_BASE + 548;
/// Whether AV1 coded buffers carry IVF headers.
const AV1_HEADERS_WITH_FRAME: u32 = CONTROL_BASE + 569;

/// Encode one picture on the engine.
fn try_engine(node: &'static Path) -> Result<(), Error> {
	let size = Size::new(320, 240);
	let config = Config {
		// Named, which opens without asking for the verdict this is for.
		backend: Choice::Named(NAME.to_owned()),
		..Config::new(size.width, size.height, FrameRate::integer(30))
	};
	answers(Jetson::open(node, &config)?.as_mut(), size)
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

/// Where a frame's pixels come into the encoder from.
enum Source<'a> {
	/// A Jetson surface, copied in by the VIC.
	Nvmm(&'a Nvmm),
	/// CPU pixels, written in row by row.
	Cpu(Cow<'a, I420>),
}

pub(super) struct Jetson {
	device: Device,
	/// The OUTPUT queue: raw frames going in.
	raw: Queue,
	/// The CAPTURE queue: coded access units coming back.
	coded: Queue,
	/// The format `raw` was allocated for.
	format: Format,
	size: Size,
	/// Frames the encoder has taken and not yet answered with an access unit.
	pending: Pending,
	/// The sequence header for an AV1 keyframe the driver emits without one.
	sequence: Option<Bytes>,
	color: Color,
	/// Access units dequeued and not yet received.
	ready: VecDeque<Encoded>,
	phase: Phase,
	frame_drops: FrameDrops,
	/// The quantizer bounds asked for, as [`Applied`] names them; empty when
	/// [`Config::qp`] sets none.
	qp: String,
	/// Whether a Jetson surface has had to cross on the CPU for its colour format, which is
	/// logged once.
	recolored: bool,
}

impl Jetson {
	/// Open the encoder at `node`.
	pub(super) fn open(node: &'static Path, config: &Config) -> Result<Box<dyn Backend>, Error> {
		let size = config.size();
		size.validate("V4L2 encode of")?;
		let codec = codec_format(config.codec);
		let device = Device::open(node, &[NM12], &[codec])?;
		// A caller that named this backend gets it, and any fault at the first frame.
		if !matches!(config.backend, Choice::Named(_)) {
			ENCODER.check(|| try_engine(node))?;
		}

		let (raw, coded) = negotiate(&device, config, codec)?;
		let qp = configure(&device, config)?;

		tracing::info!(
			encoder = NAME,
			device = %device.path().display(),
			format = %raw.fourcc,
			stride = raw.strides[0],
			width = size.width,
			height = size.height,
			codec = %coded.fourcc,
			"opened a Jetson's encoder"
		);

		Ok(Box::new(Self {
			raw: Queue::alloc(&device, Dir::Output, &raw, super::RAW_BUFFERS.get())?,
			coded: Queue::alloc(&device, Dir::Capture, &coded, super::CODED_BUFFERS.get())?,
			device,
			format: raw,
			size,
			pending: Pending {
				codec: config.codec,
				..Pending::default()
			},
			sequence: None,
			color: config.resolved_color(),
			ready: VecDeque::new(),
			phase: Phase::Stopped,
			frame_drops: config.frame_drops,
			qp,
			recolored: false,
		}))
	}

	/// Start both queues, with a raw frame already queued.
	///
	/// A start that fails partway is stopped again, so the next frame starts from the same place
	/// rather than finding one queue streaming without the other.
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
		self.raw.start(&self.device)?;
		while let Some(index) = self.coded.take_free() {
			self.coded.queue(&self.device, index, &[], Duration::ZERO)?;
		}
		self.coded.start(&self.device)
	}

	/// Stop both queues, which takes every buffer back, or leave the encoder [`Phase::Failed`].
	fn stop(&mut self) -> Result<(), Error> {
		self.phase = Phase::Failed;
		self.raw.stop(&self.device)?;
		self.coded.stop(&self.device)?;
		// Frames handed back unencoded, which no access unit answers, and a header carried for a
		// stream the encoder starts over.
		self.pending.forget();
		self.pending.header = None;
		self.sequence = None;
		self.phase = Phase::Stopped;
		Ok(())
	}

	/// Take a raw buffer, waiting for the encoder to release one if it holds them all.
	fn free_buffer(&mut self) -> Result<u32, Error> {
		let deadline = Instant::now().saturating_add(super::BUFFER_TIMEOUT);
		loop {
			self.reclaim()?;
			if let Some(index) = self.raw.take_free() {
				return Ok(index);
			}
			if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 encoder held every input buffer for {:?}",
					super::BUFFER_TIMEOUT
				)));
			}
			self.device.wait(super::POLL_INTERVAL);
		}
	}

	/// Take back every raw buffer the encoder has finished reading.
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

	/// Queue every access unit the encoder has finished, handing each coded buffer back as it is
	/// emptied.
	fn drain(&mut self) -> Result<(), Error> {
		self.reclaim()?;

		while let Dequeue::Buffer(buffer) = self.coded.dequeue(&self.device)? {
			let coded = self.coded.payload(&buffer);
			let payload = match self.pending.codec {
				// OBU lengths include trailing zeroes. Only Annex B allows stripping them.
				Codec::Av1 => Bytes::copy_from_slice(coded),
				_ => super::access_unit(coded),
			};
			// Back to the encoder before anything can fail: a coded buffer left out of the pool is
			// one it never gets to write again.
			self.coded.queue(&self.device, buffer.index, &[], Duration::ZERO)?;

			if buffer.failed() {
				// Not a whole access unit, which is what a buffer too small for a keyframe holds.
				tracing::warn!(
					encoder = NAME,
					buffer = buffer.index,
					bytes = payload.len(),
					"V4L2 encoder flagged an access unit bad"
				);
				self.pending.dropped(buffer.timestamp);
			} else if self.pending.codec == Codec::Av1 {
				if let Some((payload, keyframe)) = av1_unit(&mut self.sequence, payload, self.color)?
					&& let Some(timestamp) = self.pending.take_timestamp(buffer.timestamp)
				{
					self.ready.push_back(Encoded::new(timestamp, payload, keyframe));
				}
			} else if !payload.is_empty()
				&& let Some((payload, timestamp)) = self.pending.matched(buffer.timestamp, payload)
			{
				let keyframe = keyframe_unit(self.pending.codec, &payload);
				self.ready.push_back(Encoded::new(timestamp, payload, keyframe));
			}

			if buffer.last() {
				break;
			}
		}
		Ok(())
	}

	/// Wait until every frame the encoder has taken is answered.
	fn wait_out(&mut self) -> Result<(), Error> {
		let mut deadline = Instant::now().saturating_add(super::FLUSH_TIMEOUT);
		loop {
			let before = self.ready.len();
			self.drain()?;
			if self.pending.is_empty() {
				return Ok(());
			}
			// Progress earns more time, so a slow encoder finishes a long tail while a stalled one
			// still gives up.
			if self.ready.len() > before {
				deadline = Instant::now().saturating_add(super::FLUSH_TIMEOUT);
			} else if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 encoder held {} frame(s) for {:?} without encoding them",
					self.pending.len(),
					super::FLUSH_TIMEOUT
				)));
			}
			self.device.wait(super::POLL_INTERVAL);
		}
	}

	/// Copy `source`'s pixels, which `frame` carries, into raw buffer `index`.
	fn write(&mut self, index: u32, source: Source<'_>, frame: &Frame) -> Result<(), Error> {
		let i420 = match source {
			Source::Cpu(i420) => i420,
			Source::Nvmm(surface) => {
				if write_nvmm(&self.raw, index, surface)? {
					return Ok(());
				}
				// The encoder's buffers declare other colorimetry than the surface, which the VIC
				// would convert the samples to. The frame's `Color` describes them as they are, so
				// they cross unchanged on the CPU instead.
				if !std::mem::replace(&mut self.recolored, true) {
					tracing::debug!(
						encoder = NAME,
						"NVMM frames differ from the encoder's colour format; writing them from the CPU"
					);
				}
				frame.surface.to_i420()?
			}
		};
		let layout = semi_planar(self.format.strides[0] as usize, self.format.strides[1] as usize);
		i420.write_planes(&layout, &mut self.raw, |raw, plane| raw.plane_mut(index, plane))
	}
}

impl Backend for Jetson {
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
			if self.phase == Phase::Streaming {
				self.wait_out()?;
			}
			self.device
				.set_control(MFC51_FORCE_FRAME_TYPE, MFC51_FORCE_FRAME_TYPE_I_FRAME)
				.map_err(|err| Error::codec(anyhow::anyhow!("the Jetson refused a keyframe request: {err}")))?;
		}

		// Ahead of taking a buffer, so a frame that cannot be read leaves none claimed.
		let key = key(frame.timestamp)?;
		let surface = match &frame.surface {
			Surface::DmaBuf(buffer) => nvmm(buffer),
			_ => None,
		};
		let source = match surface {
			Some(surface) => Source::Nvmm(surface),
			None => Source::Cpu(frame.surface.to_i420()?),
		};
		let index = self.free_buffer()?;
		if let Err(err) = self.write(index, source, frame) {
			self.raw.reclaim(index);
			return Err(err);
		}
		self.raw.queue(&self.device, index, &self.format.sizes, key)?;
		self.pending.queued(key, frame.timestamp);

		if self.phase == Phase::Stopped {
			self.start()?;
		}
		self.drain()
	}

	fn receive(&mut self) -> Result<Option<Encoded>, Error> {
		Ok(self.ready.pop_front())
	}

	fn flush(&mut self) -> Result<(), Error> {
		match self.phase {
			Phase::Failed => Err(failed()),
			Phase::Stopped => Ok(()),
			Phase::Streaming => self.wait_out(),
		}
	}

	fn set_bitrate(&mut self, bitrate: u64) -> Result<(), Error> {
		set_bitrate(&self.device, bitrate).map_err(|err| {
			tracing::debug!(encoder = NAME, %err, "the Jetson refused a bitrate change");
			Error::BitrateUnsupported(NAME)
		})
	}

	fn can_cut(&self) -> bool {
		true
	}

	fn name(&self) -> &'static str {
		NAME
	}

	fn applied(&self) -> Applied {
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

/// One AV1 temporal unit. A sequence header can arrive alone, or only at the first keyframe.
/// Keep just that OBU so a subscriber can join at every keyframe, after any temporal delimiter.
fn av1_unit(sequence: &mut Option<Bytes>, payload: Bytes, color: Color) -> Result<Option<(Bytes, bool)>, Error> {
	let invalid = || Error::codec(anyhow::anyhow!("invalid AV1 OBU from the Jetson encoder"));
	let mut rest = &payload[..];
	let mut delimiter = 0;
	let mut inline = false;
	let mut keyframe = None;
	while !rest.is_empty() {
		let start = payload.len() - rest.len();
		let header = ObuHeader::parse(&mut rest).map_err(|_| invalid())?;
		let size = header
			.size
			.and_then(|size| usize::try_from(size).ok())
			.ok_or_else(invalid)?;
		let (body, tail) = rest.split_at_checked(size).ok_or_else(invalid)?;
		rest = tail;
		let end = payload.len() - rest.len();
		match header.obu_type {
			ObuType::TemporalDelimiter => delimiter = end,
			ObuType::SequenceHeader => {
				let obu = &payload[start..end];
				if sequence.as_deref() != Some(obu) {
					let config = moq_mux::codec::av1::config(obu).map_err(|err| Error::codec(err.into()))?;
					let declared = Color::from_catalog(&config);
					if declared != Some(color) {
						tracing::warn!(
							encoder = NAME,
							?color,
							?declared,
							"Jetson AV1 sequence colour differs from the input"
						);
					}
					*sequence = Some(Bytes::copy_from_slice(obu));
				}
				inline = true;
			}
			ObuType::Frame | ObuType::FrameHeader => {
				// AV1 5.9.2, normal video: show_existing_frame (1), frame_type (2),
				// show_frame (1). Only a shown KEY_FRAME starts a group.
				let first = body.first().ok_or_else(invalid)?;
				let show_existing = first & 0x80 != 0;
				let frame_type = (first >> 5) & 3;
				let show_frame = first & 0x10 != 0;
				keyframe.get_or_insert(!show_existing && frame_type == 0 && show_frame);
			}
			_ => {}
		}
	}
	let Some(keyframe) = keyframe else { return Ok(None) };
	if keyframe && !inline {
		let seq = sequence
			.as_ref()
			.ok_or_else(|| Error::codec(anyhow::anyhow!("AV1 keyframe without a sequence header")))?;
		let mut joined = BytesMut::with_capacity(payload.len() + seq.len());
		joined.extend_from_slice(&payload[..delimiter]);
		joined.extend_from_slice(seq);
		joined.extend_from_slice(&payload[delimiter..]);
		return Ok(Some((joined.freeze(), true)));
	}
	Ok(Some((payload, keyframe)))
}

/// Set the formats, raw frames' and access units', and declare the frame rate. The coded format
/// goes first: the raw one follows from it.
fn negotiate(device: &Device, config: &Config, codec: FourCC) -> Result<(Format, Format), Error> {
	let size = config.size();
	let coded = device.set_format(
		Dir::Capture,
		&Request {
			size: Some(coded_size(size)),
			..Request::new(size.width, size.height, codec)
		},
	)?;
	let raw = device.set_format(
		Dir::Output,
		&Request {
			color: Some(color(config.resolved_color())?),
			..Request::new(size.width, size.height, NM12)
		},
	)?;
	for (format, wanted) in [(&coded, codec), (&raw, NM12)] {
		if format.fourcc != wanted {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 encoder answered a {wanted} request with {}",
				format.fourcc
			)));
		}
	}
	if raw.strides.len() != 2 || raw.size.width < size.width || raw.size.height < size.height {
		return Err(Error::codec(anyhow::anyhow!(
			"V4L2 encoder takes a {} frame in {} plane(s) for {size}",
			raw.size,
			raw.strides.len()
		)));
	}

	// Rate control spends the bitrate per unit of time, so it needs to know how much time a frame is.
	if let Err(err) = device.set_framerate(config.framerate) {
		tracing::debug!(encoder = NAME, %err, "driver does not take a framerate");
	}
	Ok((raw, coded))
}

/// Required codec-specific controls, after both formats and before allocating buffers.
fn codec_controls(config: &Config, mut set: impl FnMut(u32, i32) -> Result<(), Error>) -> Result<(), Error> {
	match config.codec {
		Codec::H264 => {
			set(H264_PROFILE, H264_PROFILE_CONSTRAINED_BASELINE)?;
			set(H264_LEVEL, h264_level(config)? as i32)
		}
		Codec::H265 => Ok(()),
		// The range control fills in a VUI, which AV1 has none of, and players expand unlabelled
		// samples as limited range.
		Codec::Av1 if config.resolved_color().range == crate::color::Range::Full => Err(Error::Unsupported(format!(
			"{NAME} cannot signal full-range AV1 on an NVIDIA Jetson"
		))),
		// V4L2_CID_MPEG_VIDEOENC_AV1_HEADERS_WITH_FRAME controls IVF, not sequence OBUs.
		Codec::Av1 => set(AV1_HEADERS_WITH_FRAME, 0),
	}
}

/// Set the codec controls: profile, level, rate, keyframes, parameter sets and colour. Returns
/// what came of the quantizer bounds.
fn configure(device: &Device, config: &Config) -> Result<String, Error> {
	codec_controls(config, |id, value| device.set_control(id, value))?;
	let interval = config.keyframe_interval().min(i32::MAX as u32) as i32;
	device.set_control(GOP_SIZE, interval)?;
	set_bitrate(device, config.resolved_bitrate().as_bps())?;
	device.try_control(BITRATE_MODE, BITRATE_MODE_CBR);
	if config.frame_drops == FrameDrops::Never {
		let disabled = device.try_control(FRAME_SKIP_MODE, FRAME_SKIP_MODE_DISABLED)
			| device.try_control(MFC51_FRAME_SKIP_MODE, FRAME_SKIP_MODE_DISABLED);
		if !disabled {
			return Err(super::super::refuse_frame_drops(
				NAME,
				"the driver took no frame-skip control set to disabled",
			));
		}
	}
	let qp = set_qp(device, config.codec, config.qp);
	// NVIDIA's 01_video_encode sets both intervals for AV1 too. SPS/PPS and VUI
	// controls apply only to the two Annex B codecs.
	device.set_control(IDR_INTERVAL, interval)?;
	if config.codec == Codec::Av1 {
		return Ok(qp);
	}
	device.try_control(HEADER_MODE, HEADER_MODE_JOINED_WITH_1ST_FRAME);

	// Every spelling of "repeat the parameter sets", since a subscriber joining at any keyframe
	// needs them in band ahead of it.
	let repeat = device.try_control(REPEAT_SEQ_HEADER, 1)
		| device.try_control(PREPEND_SPSPPS_TO_IDR, 1)
		| device.try_control(INSERT_SPS_PPS_AT_IDR, 1);
	if !repeat {
		tracing::warn!(
			encoder = NAME,
			"the Jetson's encoder repeats no parameter sets; subscribers can only join at the first keyframe"
		);
	}
	// Without a VUI the stream names no colour at all, and a decoder guesses one from the size.
	// It is filled from the colorimetry of the raw format, except the range, which has a control
	// of its own.
	let full = config.resolved_color().range == crate::color::Range::Full;
	let described = device.try_control(INSERT_VUI, 1) && (!full || device.try_control(EXTENDED_COLORFORMAT, 1));
	if !described {
		tracing::warn!(
			encoder = NAME,
			"the Jetson's encoder takes no colour description; players will guess the stream's colour"
		);
	}
	Ok(qp)
}

/// Ask for the quantizer bounds `qp` sets, naming the outcome for [`Applied`]: empty when it sets
/// neither. A Jetson takes both in one control and reads neither back, so they stay unconfirmed.
fn set_qp(device: &Device, codec: Codec, qp: Qp) -> String {
	if qp == Qp::default() {
		return String::new();
	}
	let (scale, min, max) = match codec {
		Codec::Av1 => ("qindex", qp.min.map(Qp::av1_index), qp.max.map(Qp::av1_index)),
		_ => ("QP", qp.min, qp.max),
	};
	let outcome = match device.set_qp_range(min, max) {
		Ok(()) => "unconfirmed",
		Err(err) => {
			tracing::warn!(encoder = NAME, %err, "the Jetson's encoder refused the quantizer bounds");
			"refused"
		}
	};
	[("floor", min), ("ceiling", max)]
		.into_iter()
		.filter_map(|(name, value)| Some(format!(", {scale} {name} {} {outcome}", value?)))
		.collect()
}

fn set_bitrate(device: &Device, bitrate: u64) -> Result<(), Error> {
	device.set_control(BITRATE, bitrate.min(i32::MAX as u64) as i32)
}

/// The coded format offered by the Jetson encoder. Asking for AV1 makes a Xavier fail at
/// capability negotiation because its encoder does not advertise `AV1`.
fn codec_format(codec: Codec) -> FourCC {
	match codec {
		Codec::H264 => H264,
		Codec::H265 => H265,
		Codec::Av1 => AV1,
	}
}

#[cfg(test)]
mod test;
