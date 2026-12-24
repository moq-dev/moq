//! An NVIDIA Jetson's H.264, H.265 and AV1 decoder, through `libnvv4l2`.
//!
//! A stateful V4L2 decoder like the kernel's, sizing the stream itself and announcing it as a
//! source change. It differs in that:
//!
//! - its pictures are block-linear surfaces the CPU cannot address, so [`Reader`] copies each out
//!   on the VIC. Under [`Output::Native`] they stay in NVMM as [`Surface::DmaBuf`](crate::Surface), which the VIC
//!   scales and the Jetson's encoder takes without the CPU.
//! - it takes no `V4L2_DEC_CMD_STOP`: an empty access unit ends the stream, an empty picture
//!   answers it, and the decoder then takes nothing more until both queues restart
//! - it marks the end of a sequence once, so an end already seen is remembered

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use bytes::Bytes;
use kio::clock::Instant;
use kodecs_v4l::FourCC;
use kodecs_v4l::m2m::{Rect, Request};
use moq_net::Timestamp;

use super::super::submitted::Submitted;
use super::super::{Backend, Choice, Codec, Config, Picture, Stream};
use super::{
	BUFFER_TIMEOUT, DEFAULT_PICTURES, DRAIN_TIMEOUT, NAME, POLL_INTERVAL, SOURCE_CHANGE_LIMIT, SOURCE_CHANGE_TIMEOUT,
	SPARE_PICTURES, failed,
};
use crate::device::v4l2::jetson::{AV1, CONTROL_BASE, DECODER, Dequeue, Device, Dir, Format, H265, Queue, Reader};
use crate::device::v4l2::{self, H264};
use crate::{Error, Frame, Output, Size};

/// Says whether each OUTPUT buffer holds a whole picture
/// (`V4L2_CID_MPEG_VIDEO_DISABLE_COMPLETE_FRAME_INPUT` in `v4l2_nv_extensions.h`).
const DISABLE_COMPLETE_FRAME_INPUT: u32 = CONTROL_BASE + 515;

/// The pictures a decoder needs before it can decode (`V4L2_CID_MIN_BUFFERS_FOR_CAPTURE`).
const MIN_BUFFERS_FOR_CAPTURE: u32 = 0x0098_0927;

/// Bytes to reserve per access unit, for a decoder that takes 4K: the most our own encoder
/// reserves for one, and what `00_video_decode` gives every stream (4,000,000 bytes).
const CODED_SIZE: u32 = 4 * 1024 * 1024;

/// How long a decode call waits for a picture when it has produced none; see
/// [`Jetson::await_picture`].
const PICTURE_WAIT: Duration = Duration::from_millis(20);

/// How long to wait for the first picture after negotiating, which also starts the decoder's
/// engines and the VIC. Spent once per negotiation: a decoder holding its first pictures back for
/// reordering would otherwise pay it again on every access unit until one comes out.
const FIRST_PICTURE_WAIT: Duration = Duration::from_millis(250);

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

/// Decode one picture on the engine, read out through the VIC.
fn try_engine(node: &'static Path) -> Result<(), Error> {
	let config = Config {
		// Named, which opens without asking for the verdict this is for.
		backend: Choice::Named(NAME.to_owned()),
		..Config::new()
	};
	answers(Jetson::open(node, &Codec::H264.into(), &config)?.as_mut())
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

pub(super) struct Jetson {
	device: Device,
	/// The OUTPUT queue: access units going in.
	coded: Queue,
	phase: Phase,
	/// Access units the decoder has taken, for the timestamp to give their pictures: the buffer
	/// carries whole microseconds, which would change a [`Timestamp`] at its own scale.
	submitted: Submitted,
	/// Pictures copied out of the decoder, waiting for `receive`.
	ready: VecDeque<Frame>,
	/// Whether pictures go out as NVMM DMA-BUFs rather than I420.
	native: bool,
}

/// Where the decoder stands, with what each stage needs.
enum Phase {
	/// The decoder has not reported the stream's size, so there is no CAPTURE queue yet. `since`
	/// is when the first access unit went in, which is what [`SOURCE_CHANGE_LIMIT`] is measured
	/// from.
	Sizing { since: Option<Instant> },
	/// Pictures come back on the negotiated CAPTURE queue.
	Decoding(Pictures),
	/// A drain or a change of format left the decoder in a state it could not be brought back
	/// from, so it takes no more input.
	Failed,
}

/// The CAPTURE queue plus what reads its pictures out.
struct Pictures {
	queue: Queue,
	reader: Reader,
	/// Whether a picture has come back since the queue was negotiated.
	seen: bool,
	/// Whether [`FIRST_PICTURE_WAIT`] has been spent on this queue.
	started: bool,
	/// Whether the sequence has ended since the queue was negotiated or restarted. The end is
	/// marked once, with an empty picture, so a source change taken after it was dequeued must
	/// not wait for it again.
	ended: bool,
}

impl Jetson {
	/// Open the decoder at `node`.
	pub(super) fn open(node: &'static Path, stream: &Stream, config: &Config) -> Result<Box<dyn Backend>, Error> {
		let input: &'static [FourCC] = match stream.codec {
			Codec::H264 => &[H264],
			Codec::H265 => &[H265],
			Codec::Av1 => &[AV1],
			_ => {
				return Err(Error::UnsupportedCodec(format!(
					"{NAME} decodes H.264, H.265 and AV1 only on an NVIDIA Jetson"
				)));
			}
		};
		let device = Device::open(node, input, v4l2::RAW)?;
		// A caller that named this backend gets it, and any fault at the first picture.
		if !matches!(config.backend, Choice::Named(_)) {
			DECODER.check(|| try_engine(node))?;
		}

		// Before the first access unit, so the announcement of the stream's size cannot be missed.
		device.subscribe_source_change()?;
		let format = device.set_format(
			Dir::Output,
			&Request {
				size: Some(CODED_SIZE),
				// The decoder reads the real dimensions out of the bitstream.
				..Request::new(1920, 1088, input[0])
			},
		)?;
		if format.fourcc != input[0] {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 decoder answered a {} request with {}",
				input[0],
				format.fourcc
			)));
		}
		// Every buffer holds one whole access unit, so the decoder need not wait for the next one's
		// start code to know a picture is complete.
		device.set_control(DISABLE_COMPLETE_FRAME_INPUT, 0)?;

		let mut coded = Queue::alloc(&device, Dir::Output, &format, super::CODED_BUFFERS.get())?;
		// The decoder has to be consuming before it can parse a stream and report its size.
		coded.start(&device)?;

		tracing::info!(
			decoder = NAME,
			device = %device.path().display(),
			codec = %format.fourcc,
			"opened a Jetson's decoder"
		);

		Ok(Box::new(Self {
			device,
			coded,
			phase: Phase::Sizing { since: None },
			submitted: Submitted::new(stream.codec),
			ready: VecDeque::new(),
			// The renderer has no import for these surfaces, so it takes I420.
			native: config.output == Output::Native,
		}))
	}

	/// Take a free OUTPUT buffer, waiting for the decoder to release one if it holds them all.
	fn free_buffer(&mut self) -> Result<u32, Error> {
		let mut deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
		loop {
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
			// A decoder whose CAPTURE queue is full stops taking input, so the pictures go out
			// while the wait for an input buffer lasts.
			self.drain()?;
			if let Some(index) = self.coded.take_free() {
				return Ok(index);
			}
			if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 decoder held every input buffer for {BUFFER_TIMEOUT:?}"
				)));
			}
			self.device.wait(POLL_INTERVAL);
		}
	}

	/// Hand one access unit to the decoder, waiting for a free buffer.
	fn submit(&mut self, access_unit: &Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		// Ahead of taking a buffer, so a timestamp with no time leaves none claimed.
		let key = self.submitted.key(timestamp)?;
		let index = self.free_buffer()?;

		let plane = self.coded.plane_mut(index, 0).unwrap_or_default();
		let capacity = plane.len();
		let Some(buffer) = plane.get_mut(..access_unit.len()) else {
			// Losing a buffer to one oversized access unit would shrink the pool for the rest of
			// the stream.
			self.coded.reclaim(index);
			return Err(Error::codec(anyhow::anyhow!(
				"access unit of {} bytes exceeds the V4L2 decoder's {capacity} byte buffer",
				access_unit.len()
			)));
		};
		buffer.copy_from_slice(access_unit);

		let used = [access_unit.len() as u32];
		self.coded
			.queue(&self.device, index, &used, Duration::from_micros(key))?;
		self.submitted.remember(key, timestamp, access_unit, keyframe);
		Ok(())
	}

	/// Reclaim every access-unit buffer the decoder has finished reading.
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

	/// Negotiate the CAPTURE queue against the size the decoder has just reported, releasing the
	/// old one first.
	///
	/// The decoder is [`Phase::Failed`] unless this succeeds: the source change has been consumed,
	/// so nothing would announce the size again.
	fn negotiate(&mut self) -> Result<(), Error> {
		if let Phase::Decoding(pictures) = std::mem::replace(&mut self.phase, Phase::Failed) {
			pictures.queue.release(&self.device)?;
		}

		let format = self.capture_format()?;
		// The coded size is rounded up to whole blocks, so the picture is the rectangle inside it.
		let visible = self
			.device
			.visible()
			.unwrap_or_else(|| Rect::new(format.size.width, format.size.height));
		let size = Size::new(visible.width, visible.height);
		size.validate("V4L2 decoded picture")?;
		let within = |start: u32, len: u32, coded: u32| start.checked_add(len).is_some_and(|end| end <= coded);
		if !within(visible.left, visible.width, format.size.width)
			|| !within(visible.top, visible.height, format.size.height)
		{
			return Err(Error::codec(anyhow::anyhow!(
				"a {size} picture at {},{} does not fit the {} the V4L2 decoder codes",
				visible.left,
				visible.top,
				format.size
			)));
		}
		let reader = Reader::new(&self.device, visible, self.native)?;

		// The decoder needs a minimum of its own to hold reference frames; anything below it decodes
		// wrong or not at all.
		let count = self
			.device
			.control(MIN_BUFFERS_FOR_CAPTURE)
			.ok()
			.and_then(|minimum| NonZeroU32::new(minimum.max(1) as u32 + SPARE_PICTURES))
			.unwrap_or(DEFAULT_PICTURES)
			.get();

		tracing::info!(
			decoder = NAME,
			format = %format.fourcc,
			coded = %format.size,
			visible = %size,
			left = visible.left,
			top = visible.top,
			buffers = count,
			"V4L2 decoder negotiated its output"
		);

		let mut queue = Queue::alloc(&self.device, Dir::Capture, &format, count)?;
		while let Some(index) = queue.take_free() {
			queue.queue(&self.device, index, &[], Duration::ZERO)?;
		}
		queue.start(&self.device)?;

		self.phase = Phase::Decoding(Pictures {
			queue,
			reader,
			seen: false,
			started: false,
			ended: false,
		});
		Ok(())
	}

	/// Choose the raw format the CAPTURE queue produces: the decoder's own where it is one of
	/// [`v4l2::RAW`], or the first of those it offers for the stream it has now parsed.
	fn capture_format(&self) -> Result<Format, Error> {
		let format = self.device.format(Dir::Capture)?;
		if v4l2::RAW.contains(&format.fourcc) {
			return Ok(format);
		}

		let offered = self.device.formats(Dir::Capture);
		let Some(&fourcc) = v4l2::RAW.iter().find(|code| offered.contains(code)) else {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 decoder defaults to {} and offers no 8-bit 4:2:0 format for this stream",
				format.fourcc
			)));
		};
		tracing::debug!(
			decoder = NAME,
			default = %format.fourcc,
			selected = %fourcc,
			"V4L2 decoder defaulted to a format this cannot read"
		);
		self.device.set_format(
			Dir::Capture,
			&Request::new(format.size.width, format.size.height, fourcc),
		)
	}

	/// Queue every picture the decoder has finished, handing each buffer back as it is copied
	/// out. Returns whether the sequence ended.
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

			let decoded = if buffer.is_empty() {
				None
			} else if buffer.failed() {
				// A picture that could not be decoded, so reading it out would publish garbage under
				// a valid timestamp.
				tracing::warn!(
					decoder = NAME,
					buffer = buffer.index,
					"V4L2 decoder flagged a picture bad"
				);
				None
			} else {
				Some(pictures.reader.read(&pictures.queue, buffer.index))
			};
			// Back to the decoder before anything can fail, a bad read included.
			pictures.queue.queue(&self.device, buffer.index, &[], Duration::ZERO)?;

			if let Some(decoded) = decoded {
				pictures.seen = true;
				// Before a bad read fails, so the error alone reports the picture.
				let timestamp = self.submitted.restore(buffer.timestamp.as_micros() as u64)?;
				self.ready.push_back(Frame::new(timestamp, decoded?));
			}
			// The end is an empty picture, which need not carry `V4L2_BUF_FLAG_LAST`.
			if buffer.last() || buffer.is_empty() {
				pictures.ended = true;
				return Ok(true);
			}
		}
	}

	/// Wait a little for a picture when the call has produced none.
	///
	/// The decoder runs on a thread of its own and hands a picture back a few milliseconds after
	/// the access unit that made it, so a caller that feeds faster than that would otherwise run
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

	/// Queue the pictures from before a source change, which end their sequence.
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
				// Renegotiated anyway: a tail the decoder never finished is worth less than the rest
				// of the stream, and holding the old queue open does not make it arrive.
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

	/// Take a pending source change. Returns whether there was one.
	fn follow_source_change(&mut self) -> Result<bool, Error> {
		if !self.device.take_source_change() {
			return Ok(false);
		}
		self.change_format()?;
		Ok(true)
	}

	/// Collect the old format's last pictures and negotiate the new one, once a source change has
	/// been taken. Taking it consumed the event, so nothing would announce the new format again:
	/// the decoder is [`Phase::Failed`] unless both succeed.
	fn change_format(&mut self) -> Result<(), Error> {
		if let Err(err) = self.drain_tail() {
			self.phase = Phase::Failed;
			return Err(err);
		}
		self.negotiate()
	}

	/// Restart both queues, leaving the decoder waiting for the next stream's keyframe or
	/// [`Phase::Failed`].
	fn reset(&mut self) -> Result<(), Error> {
		let restarted = self.restart();
		if restarted.is_err() {
			self.phase = Phase::Failed;
		}
		restarted
	}

	/// Restart both queues, handing every CAPTURE buffer back to the decoder.
	fn restart(&mut self) -> Result<(), Error> {
		self.submitted.clear();
		self.coded.stop(&self.device)?;
		self.coded.start(&self.device)?;
		let Phase::Decoding(pictures) = &mut self.phase else {
			return Ok(());
		};
		pictures.queue.stop(&self.device)?;
		pictures.queue.start(&self.device)?;
		pictures.ended = false;
		while let Some(index) = pictures.queue.take_free() {
			pictures.queue.queue(&self.device, index, &[], Duration::ZERO)?;
		}
		Ok(())
	}

	/// End the stream and drain it, leaving the decoder ready for the next stream's keyframe or
	/// [`Phase::Failed`].
	fn drain_stream(&mut self) -> Result<(), Error> {
		let index = self.free_buffer()?;
		self.coded.queue(&self.device, index, &[0], Duration::ZERO)?;

		// Once the decoder has the empty access unit it takes nothing more until both queues
		// restart, so every way out of here restarts them, whatever stopped the drain.
		match self.await_end() {
			Ok(()) => self.reset(),
			Err(err) => {
				self.reset()?;
				Err(err)
			}
		}
	}

	/// Wait for the empty picture that answers the end of the stream, collecting every picture
	/// before it.
	fn await_end(&mut self) -> Result<(), Error> {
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

impl Backend for Jetson {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		if let Phase::Failed = self.phase {
			return Err(failed());
		}
		// An empty buffer on OUTPUT ends the stream (see `drain_stream`), so an access unit with
		// nothing in it is never queued as one.
		if access_unit.is_empty() {
			return Ok(());
		}
		self.submit(&access_unit, timestamp, keyframe)?;

		// Before the first negotiation there is nowhere for a picture to go, so the event is worth
		// waiting for.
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
		} else {
			self.follow_source_change()?;
		}

		self.drain()?;
		self.await_picture()
	}

	fn receive(&mut self) -> Result<Option<Picture>, Error> {
		Ok(self.ready.pop_front().map(Into::into))
	}

	fn flush(&mut self) -> Result<(), Error> {
		match self.phase {
			Phase::Failed => Err(failed()),
			// Before the decoder has reported a format there is no picture it can hand back, but
			// OUTPUT may still hold undecodable access units. The restart returns them, so none can
			// surface after the next stream's keyframe.
			Phase::Sizing { .. } => {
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
