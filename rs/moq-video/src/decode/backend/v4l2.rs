//! Hardware H.264 decode via the V4L2 stateful M2M decoder (Linux).
//!
//! The mirror of the encode backend, on the same `kodecs-v4l` codec API and usually
//! on a sibling node of the same driver: a Raspberry Pi decodes on
//! `/dev/video10` and encodes on `/dev/video11`, both `bcm2835-codec`. Behind
//! the same opt-in `v4l2` feature.
//!
//! Access units go in on the OUTPUT queue in decode order and pictures come back
//! on CAPTURE as CPU [`Surface::I420`](crate::Surface). The driver copies each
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
//! Only H.264, and only stateful. A Raspberry Pi 4's separate HEVC block and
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
//! cares about delay more than CPU may prefer kodecs-h264 there. The ioctl
//! sequence follows the kernel's stateful decoder documentation and an
//! implementation that also ran on a Pi Zero 2 W and a Pi 3.
//!
//! An NVIDIA Jetson's decoder opens through [`open`] too, but is driven by [`jetson`].

use kio::clock::Instant;
use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::time::Duration;

use bytes::Bytes;
use kodecs_v4l::buffer::Flags;
use kodecs_v4l::control;
use kodecs_v4l::m2m::{Capture, Decoder, Dequeue, Format, Layout, Output, Queue, Ready, Rect, Request};
use moq_net::Timestamp;

use super::submitted::Submitted;
use super::{Backend, Codec, Config, Stream};
use crate::device::v4l2::jetson::DECODER;
use crate::device::v4l2::{self, Node, Role};
use crate::{Error, Frame, I420, Size, Surface};

mod jetson;

pub(crate) const NAME: &str = "v4l2";

/// Open the V4L2 decoder for `stream`: the Jetson's where the host has one or `config` names it,
/// the kernel's anywhere else.
pub(crate) fn open(stream: &Stream, config: &Config) -> Result<Box<dyn Backend>, Error> {
	match DECODER.node(config.device.video()) {
		Some(node) => jetson::Jetson::open(node, stream, config),
		None => V4l2::open(stream, config),
	}
}

/// Which node decodes: one that takes H.264 in and gives raw 4:2:0 back.
const ROLE: Role = Role {
	input: &[v4l2::H264],
	output: v4l2::RAW,
};

/// Access units the driver may hold at once.
const CODED_BUFFERS: NonZeroU32 = NonZeroU32::new(4).unwrap();

/// Bytes to reserve per access unit. The catalog does not reach a backend, so
/// there is no resolution to size this from, and one megabyte clears a 1080p
/// keyframe at any bitrate worth sending over a network.
const CODED_SIZE: u32 = 1024 * 1024;

/// Pictures to allocate beyond the driver's stated minimum, so a caller holding
/// a frame or two does not stall decoding.
const SPARE_PICTURES: u32 = 3;

/// Pictures to allocate when the driver will not say what it needs.
const DEFAULT_PICTURES: NonZeroU32 = NonZeroU32::new(8).unwrap();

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

/// How long each wait inside those loops parks for.
const POLL_INTERVAL: Duration = Duration::from_millis(5);

pub(crate) struct V4l2 {
	node: Node,
	decoder: Decoder,
	/// The OUTPUT queue: access units going in.
	coded: Output,
	phase: Phase,
	/// Access units the driver has taken, for the timestamp to give their
	/// pictures: the buffer carries whole microseconds, which would change a
	/// [`Timestamp`] at its own scale.
	submitted: Submitted,
	/// Pictures copied out of the driver, waiting for `receive`.
	ready: VecDeque<Frame>,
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
	queue: Capture,
	layout: Layout,
	size: Size,
}

impl V4l2 {
	fn open(stream: &Stream, config: &Config) -> Result<Box<dyn Backend>, Error> {
		let codec = stream.codec;
		if codec != Codec::H264 {
			return Err(Error::UnsupportedCodec(format!(
				"{NAME} decodes H.264 only, except on an NVIDIA Jetson"
			)));
		}

		// Opening the codec subscribes to source changes, so the announcement of the
		// stream's size cannot be missed.
		let (node, decoder) = Node::open(&ROLE, config.device.video(), Decoder::new)?;

		let format = decoder
			.set_format(
				Queue::Output,
				&Request {
					size: Some(CODED_SIZE),
					// The driver reads the real dimensions out of the bitstream. This is
					// only a hint for how large a coded buffer to allocate, which the
					// explicit `size` overrides anyway.
					..Request::new(1920, 1088, v4l2::H264)
				},
			)
			.map_err(node.err("set the coded format"))?;
		if format.fourcc != v4l2::H264 {
			return Err(Error::codec(anyhow::anyhow!(
				"V4L2 decoder answered an H264 request with {}",
				format.fourcc
			)));
		}

		let mut coded = decoder
			.output(CODED_BUFFERS)
			.map_err(node.err("allocate coded buffers"))?;
		// Started immediately, unlike the encoder's: a stateful decoder has to be
		// consuming before it can parse a stream and report its size.
		coded.start().map_err(node.err("start the coded queue"))?;

		tracing::info!(
			decoder = NAME,
			device = %node.path().display(),
			"opened H.264 decoder"
		);

		Ok(Box::new(Self {
			node,
			decoder,
			coded,
			phase: Phase::Sizing { since: None },
			submitted: Submitted::new(codec),
			ready: VecDeque::new(),
		}))
	}

	/// Hand one access unit to the driver, waiting for a free buffer.
	fn submit(&mut self, access_unit: &Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		let key = self.submitted.key(timestamp)?;
		let stamp = Duration::from_micros(key)
			.try_into()
			.map_err(|_| moq_net::TimeOverflow)?;
		let deadline = Instant::now().saturating_add(BUFFER_TIMEOUT);
		loop {
			self.reclaim_coded()?;
			if self.coded.buffer().is_some() || Instant::now() >= deadline {
				break;
			}
			self.wait(Ready::OUTPUT)?;
		}
		let mut buffer = self.coded.buffer().ok_or_else(|| {
			Error::codec(anyhow::anyhow!(
				"V4L2 decoder held every input buffer for {BUFFER_TIMEOUT:?}"
			))
		})?;

		let plane = buffer.plane_mut(0).unwrap_or_default();
		let capacity = plane.len();
		plane
			.get_mut(..access_unit.len())
			.ok_or_else(|| {
				Error::codec(anyhow::anyhow!(
					"access unit of {} bytes exceeds the V4L2 decoder's {capacity} byte buffer",
					access_unit.len()
				))
			})?
			.copy_from_slice(access_unit);

		buffer
			.queue(&[access_unit.len()], stamp)
			.map_err(self.node.err("queue an access unit"))?;
		self.submitted.remember(key, timestamp, access_unit, keyframe);
		Ok(())
	}

	/// Park until any of `interest` comes, or [`POLL_INTERVAL`] elapses.
	fn wait(&self, interest: Ready) -> Result<(), Error> {
		self.decoder
			.wait(interest, POLL_INTERVAL)
			.map_err(self.node.err("wait"))?;
		Ok(())
	}

	/// Whether the driver has reported a new picture size since the last call.
	fn take_source_change(&self) -> Result<bool, Error> {
		self.decoder
			.take_source_change()
			.map_err(self.node.err("read source changes"))
	}

	/// Reclaim every access-unit buffer the driver has finished reading.
	fn reclaim_coded(&mut self) -> Result<usize, Error> {
		let mut reclaimed = 0;
		while let Some(read) = self.coded.reclaim().map_err(self.node.err("reclaim an access unit"))? {
			if read.flags.contains(Flags::ERROR) {
				tracing::warn!(decoder = NAME, "V4L2 decoder could not decode an access unit");
			}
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
		// Dropping the old queue stops it and frees its buffers, which the driver
		// needs before it takes another format.
		self.phase = Phase::Failed;

		let format = self.capture_format()?;
		// Read after the format is settled, since setting the CAPTURE format resets
		// the compose rectangle to the default for the format it just took.
		//
		// The coded size is rounded up to whole macroblocks, so the picture is the
		// compose rectangle inside it: 1080p codes as 1088 rows, of which the last 8
		// are not part of the picture. A driver that reports none codes exactly the
		// picture.
		let visible = self
			.decoder
			.visible()
			.map_err(self.node.err("read the visible rectangle"))?
			.unwrap_or_else(|| Rect::new(format.width, format.height));
		let size = Size::new(visible.width, visible.height);
		size.validate("V4L2 decoded picture")?;
		let layout = Layout::new(&format, visible).map_err(self.node.err("lay out a picture"))?;

		// The driver needs a minimum of its own to hold reference frames; anything
		// below it decodes wrong or not at all.
		let minimum = self
			.node
			.device
			.control(control::MIN_BUFFERS_FOR_CAPTURE)
			.ok()
			.and_then(|minimum| NonZeroU32::new(minimum.max(1) as u32 + SPARE_PICTURES))
			.unwrap_or(DEFAULT_PICTURES);

		tracing::info!(
			decoder = NAME,
			format = %format.fourcc,
			coded = %Size::new(format.width, format.height),
			visible = %size,
			left = visible.left,
			top = visible.top,
			buffers = minimum,
			"V4L2 decoder negotiated its output"
		);

		let mut queue = self
			.decoder
			.capture(minimum)
			.map_err(self.node.err("allocate pictures"))?;
		queue.start().map_err(self.node.err("start the picture queue"))?;

		self.phase = Phase::Decoding(Pictures { queue, layout, size });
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
		let format = self
			.decoder
			.format(Queue::Capture)
			.map_err(self.node.err("read the picture format"))?;
		if v4l2::RAW.contains(&format.fourcc) {
			return Ok(format);
		}

		let offered = self.node.formats(Queue::Capture)?;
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
		// The size is unchanged from what the driver parsed out of the stream: this
		// has no compose or scaling to ask for.
		self.decoder
			.set_format(Queue::Capture, &Request::new(format.width, format.height, fourcc))
			.map_err(self.node.err("set the picture format"))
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
			let frame = match pictures.queue.dequeue().map_err(self.node.err("dequeue a picture"))? {
				Dequeue::Frame(frame) => frame,
				Dequeue::Empty => return Ok(false),
				Dequeue::Ended => return Ok(true),
			};

			let metadata = frame.metadata();
			// Some drivers return an empty buffer, which holds no picture, before a
			// source change.
			let decoded = if frame.plane(0).is_none_or(<[u8]>::is_empty) {
				None
			} else if metadata.flags.contains(Flags::ERROR) {
				// A picture the driver could not decode, so reading it out would publish
				// garbage under a valid timestamp.
				tracing::warn!(decoder = NAME, "V4L2 decoder flagged a picture bad");
				None
			} else {
				Some(I420::read_v4l2(&frame, &pictures.layout, pictures.size))
			};
			// Back to the driver before anything can fail, a bad read included.
			drop(frame);

			if let Some(decoded) = decoded {
				// Before a bad read fails, so the error alone reports the picture. A
				// negative timestamp is no time, so it matches nothing as zero.
				let key = Duration::try_from(metadata.timestamp).unwrap_or_default();
				let timestamp = self.submitted.restore(key.as_micros() as u64)?;
				self.ready.push_back(Frame::new(timestamp, Surface::I420(decoded?)));
			}
			if metadata.flags.contains(Flags::LAST) {
				return Ok(true);
			}
		}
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
			self.wait(Ready::CAPTURE)?;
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
			changed |= self.take_source_change()?;
			if !ended {
				ended = self.drain()?;
			}

			// A source change stops the old sequence at LAST while access units for
			// the new format may remain on OUTPUT. Renegotiation is what lets those
			// continue, so do not wait here for buffers the stopped decoder cannot
			// return yet.
			if ended && (changed || self.coded.queued() == 0) {
				return Ok(changed);
			}

			if reclaimed > 0 || self.ready.len() > before {
				deadline = Instant::now().saturating_add(DRAIN_TIMEOUT);
			} else if Instant::now() >= deadline {
				return Err(Error::codec(anyhow::anyhow!(
					"V4L2 decoder did not finish its drain within {DRAIN_TIMEOUT:?}, holding {} access unit(s)",
					self.coded.queued()
				)));
			}
			// Past the end CAPTURE stays ready, so waiting on it would spin.
			let mut interest = Ready::OUTPUT | Ready::SOURCE_CHANGE;
			interest.set(Ready::CAPTURE, !ended);
			self.wait(interest)?;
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
		self.coded.stop().map_err(self.node.err("stop the coded queue"))?;
		self.coded.start().map_err(self.node.err("start the coded queue"))?;
		let Phase::Decoding(pictures) = &mut self.phase else {
			return Ok(());
		};
		pictures.queue.stop().map_err(self.node.err("stop the picture queue"))?;
		pictures.queue.start().map_err(self.node.err("start the picture queue"))
	}

	/// End the stream and drain it, leaving the decoder ready for the next
	/// stream's keyframe or [`Phase::Failed`].
	fn drain_stream(&mut self) -> Result<(), Error> {
		loop {
			// Refused, no drain began, so the decoder carries on as it was.
			self.decoder.drain().map_err(self.node.err("start a drain"))?;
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
			if let Err(err) = self.decoder.resume().map_err(self.node.err("resume after a drain")) {
				self.reset()?;
				return Err(err);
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

impl Backend for V4l2 {
	fn decode(&mut self, access_unit: Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		if let Phase::Failed = self.phase {
			return Err(failed());
		}
		self.submit(&access_unit, timestamp, keyframe)?;

		// Before the first negotiation there is nowhere for a picture to go, so the
		// event is worth waiting for. After it, checking costs one ioctl and a
		// missed resolution change would decode the rest of the stream at the old
		// geometry.
		if let Phase::Sizing { since } = &mut self.phase {
			let since = *since.get_or_insert_with(Instant::now);
			let deadline = Instant::now().saturating_add(SOURCE_CHANGE_TIMEOUT);
			while !self.take_source_change()? {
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
				self.wait(Ready::SOURCE_CHANGE)?;
			}
			self.negotiate()?;
		} else if self.take_source_change()? {
			// The pictures decoded before the change are still in the CAPTURE queue,
			// and the kernel wants them taken before the queue is released.
			self.drain_tail()?;
			self.negotiate()?;
		}

		self.drain()?;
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
