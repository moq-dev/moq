//! Video decoder front end.
//!
//! Prepares each container frame for a [`Backend`](super::backend::Backend):
//! converts length-prefixed H.264 / H.265 payloads to Annex-B and injects the
//! description's parameter sets ahead of keyframes, leaving Annex-B payloads,
//! AV1 OBU temporal units, and VP8 / VP9 frames untouched. Gates output until the
//! first keyframe so the backend never sees a delta frame it can't decode.
//!
//! The catalog's `description` decides the NAL framing, never the codec
//! prefix. A configuration record (avcC / hvcC) means length-prefixed NAL units
//! of its length size, its parameter sets seeding every keyframe; no record
//! means Annex-B carrying its own parameter sets. The prefix only says where
//! the parameter sets live: avc3 / hev1 may repeat them in band beside a
//! record, as the fMP4 and HLS imports publish. CMAF samples are always
//! length-prefixed, so a CMAF track needs its record.
//!
//! A Legacy or LOC avc1 / hvc1 track with no record contradicts itself and is
//! read as Annex-B rather than refused, as older `@moq/publish` builds labelled
//! their Annex-B output: length-prefixed payloads without their parameter sets
//! could not be decoded anyway, so the lenient reading only ever turns an error
//! into a picture.

use std::collections::VecDeque;
use std::marker::PhantomData;
use std::rc::Rc;

use bytes::Bytes;
use hang::catalog::{AV1, Container, VP9, VideoCodec, VideoConfig};
use moq_mux::codec::{annexb, h264, h265};
use moq_net::Timestamp;

use super::backend::{self, Codec};
use super::vui::Sequence;
use crate::{Color, Deinterlace, Error, Frame, Output, Size};

/// Which decoder implementation to use. `#[non_exhaustive]` so new selection
/// strategies can be added without breaking external `match`es.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Backend {
	/// Prefer a platform hardware decoder, falling back to enabled software.
	#[default]
	Auto,
	/// Hardware only; error if none is available.
	Hardware,
	/// Software only: kodecs-h264 for H.264, plus libvpx for VP8 and VP9 when its feature is enabled.
	Software,
	/// A specific backend by name, e.g. `"videotoolbox"`, `"mediacodec"`,
	/// `"nvdec"`, `"vaapi"`, `"v4l2"`, `"kodecs-h264"`, or `"vpx"`.
	Named(String),
}

/// Decoder configuration: the codec implementation and the frames it hands back.
///
/// Nothing here is about the track: where a [`Consumer`](super::Consumer)
/// starts and how far it may lag live are its [`Options`](super::Options).
///
/// `#[non_exhaustive]`: build via [`Config::new`] (or `default()`) and set the
/// optional fields, so future knobs don't break callers.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// Which backend to use.
	pub backend: Backend,
	/// Convert interlaced pictures to progressive frames before scaling.
	/// The CPU filter can return I420 even for native output. VideoToolbox
	/// uploads the filtered pixels back to NV12 for native consumers.
	pub deinterlace: Deinterlace,
	/// Where decoded pictures live.
	///
	/// [`Output::Native`] normally hands back whatever the backend decoded into: a
	/// `CVPixelBuffer` from VideoToolbox, a Direct3D11 texture from Media
	/// Foundation, a CUDA buffer from NVDEC, a DMA-BUF from VAAPI, CPU I420 from
	/// kodecs-h264. A consumer that draws imports those directly (`render::Renderer`),
	/// and a transcoder re-encodes them in place. [`Output::Cpu`] delivers every
	/// picture as [`Surface::I420`](crate::Surface::I420): a backend that can
	/// decode straight to system memory does, the rest download each picture.
	/// Ask for it when the pixels are headed for the CPU anyway, since a GPU
	/// surface handed out and downloaded later costs an allocation the backend
	/// could have skipped. [`Output::Render`] keeps the surfaces
	/// `render::Renderer` imports and downloads the rest; a player that draws
	/// asks `render::output` of its device, which picks it where the device
	/// imports.
	pub output: Output,
	/// Ask the decoder to scale its output to this size (both dimensions even)
	/// instead of the stream's native one.
	///
	/// A hint, not a contract: a hardware decoder with a built-in scaler (NVDEC)
	/// honors it for free, every other backend ignores it, so the frames still
	/// carry whatever size they decoded at. A caller that needs exactly this
	/// size checks each [`Frame::size`](crate::Frame::size) and applies
	/// [`Frame::resize`](crate::Frame::resize) to the rest; the hint only lets a
	/// decoder that can make that a no-op do so.
	pub scale_hint: Option<Size>,
	/// The hardware the decoder opens. [`Device::Auto`](crate::Device::Auto)
	/// (the default) picks one: VA-API the first render node that encodes,
	/// decodes, and scales, so a DMA-BUF moves between them without a copy;
	/// NVDEC the first CUDA device; V4L2 the first node that decodes H.264,
	/// which a driver whose format enumeration is wrong can defeat. Name the
	/// encoder's device so a frame passes to it without a copy.
	pub device: crate::Device,
	/// Idle hardware decoders to reuse instead of creating one, and to keep this decoder
	/// for once it closes. `None` (the default) creates and destroys a decoder per stream.
	/// Only NVDEC pools; other backends ignore it.
	pub pool: Option<super::Pool>,
}

impl Config {
	/// A default config: automatic backend selection, native output, no scaling.
	pub fn new() -> Self {
		Self::default()
	}
}

/// How to turn a container payload into a backend access unit.
enum Conversion {
	/// The payload is already in the backend's input framing: Annex-B for an
	/// H.264 / H.265 track with no record, OBU temporal units for AV1, one coded
	/// frame for VP8 / VP9.
	Passthrough,
	/// An H.264 / H.265 track with a record: length-prefixed NALs.
	/// Replace the length prefixes with start codes and prepend `keyframe_prefix`
	/// (the description's parameter sets, empty when they are all in band) ahead
	/// of every keyframe. `pins_size` is whether the description carries an
	/// SPS, which fixes the picture size for the whole track.
	LengthPrefixed {
		length_size: usize,
		keyframe_prefix: Bytes,
		pins_size: bool,
	},
}

impl Conversion {
	/// The backend access unit for one container payload.
	fn access_unit(&self, payload: &Bytes, keyframe: bool) -> Result<Bytes, Error> {
		match self {
			// Cheap refcount bump; the backend splits codec units off this buffer.
			Self::Passthrough => Ok(payload.clone()),
			Self::LengthPrefixed {
				length_size,
				keyframe_prefix,
				..
			} => {
				let prefix = keyframe.then(|| keyframe_prefix.as_ref());
				Ok(annexb::from_length_prefixed(payload, *length_size, prefix).map_err(moq_mux::Error::from)?)
			}
		}
	}
}

/// The most sequence switches a decoder waits on. Each one is a keyframe whose
/// pictures the backend still holds behind earlier ones, so a decoder never needs
/// more than it holds pictures: at most 16 for H.264 and H.265, and this leaves
/// room for a hardware pipeline beyond that, as the consumer's arrivals do.
const SWITCHES: usize = 32;

/// Decodes container payloads (the codec bitstream) into raw [`Frame`]s.
///
/// The bring-your-own-payload layer under [`Consumer`](super::Consumer): use it
/// when the frames don't come from a plain track subscription, e.g. a transcoder
/// serving individually fetched groups. Feed it the payload of each container
/// frame in decode order; it converts length-prefixed H.264 / H.265 to Annex-B,
/// passes AV1 OBU temporal units through, and gates output until the first
/// keyframe.
///
/// A decoder is bound to the thread that opens it. Use [`Sink`](super::Sink)
/// when the owner can move between threads.
///
/// ```compile_fail
/// fn move_to_another_thread(decoder: moq_video::decode::Decoder) {
///     std::thread::spawn(move || drop(decoder));
/// }
/// ```
pub struct Decoder {
	backend: Box<dyn backend::Backend>,
	codec: Codec,
	conversion: Conversion,
	output: Output,
	got_keyframe: bool,
	/// Field coding and color space at the current output timestamp. Before
	/// the first SPS, infer the space from the catalog's original coded size.
	sequence: Sequence,
	deinterlace: Deinterlace,
	/// Whether the stream ever declared field coding, where two access units may share a picture.
	fields: bool,
	/// Access units flushes left without a picture, which the backend dropped unannounced.
	undecoded: u64,
	/// Sequence changes, each from that keyframe's presentation timestamp.
	/// A reordering backend can still be holding pictures from before the
	/// switch, which keep the old settings until output reaches the keyframe.
	switches: VecDeque<(Timestamp, Sequence)>,
	/// Set by [`flush`](Self::flush) until the tail is received or more input
	/// arrives, so a switch no picture reached still applies to the next stream.
	flushed: bool,
	/// Keeps direct use bound to the constructing thread, regardless of backend.
	_thread_bound: PhantomData<Rc<()>>,
}

impl Decoder {
	/// Compiled playback candidates for this catalog entry, before probing any device.
	pub fn candidates(catalog: &VideoConfig) -> Vec<&'static str> {
		Self::conversion(catalog).map_or_else(
			|_| Vec::new(),
			|(codec, conversion)| backend::available_names(&stream(catalog, codec, &conversion)),
		)
	}

	fn conversion(catalog: &VideoConfig) -> Result<(Codec, Conversion), Error> {
		// The description decides the framing, never the codec prefix: with a
		// configuration record the NAL units are length-prefixed by its length size,
		// without one they are Annex-B. CMAF samples are always length-prefixed, so
		// they need the record.
		let cmaf = matches!(catalog.container, Container::Cmaf { .. });
		let description = catalog
			.description
			.as_ref()
			.filter(|description| !description.is_empty());
		let (codec, conversion) = match &catalog.codec {
			VideoCodec::H264(h264) => {
				let conversion = match description {
					Some(avcc) => {
						let params = h264::Avcc::parse(avcc)
							.map_err(|err| Error::UnsupportedCodec(format!("invalid avcC description: {err}")))?;
						let keyframe_prefix = annexb::build_prefix(params.sps.iter().chain(params.pps.iter()));
						Conversion::LengthPrefixed {
							length_size: params.length_size,
							keyframe_prefix,
							pins_size: !params.sps.is_empty(),
						}
					}
					None => annexb_conversion(cmaf, h264.in_band, "H.264", "avcC")?,
				};
				(Codec::H264, conversion)
			}
			VideoCodec::H265(h265) => {
				let conversion = match description {
					Some(hvcc) => {
						let params = h265::Hvcc::parse(hvcc)
							.map_err(|err| Error::UnsupportedCodec(format!("invalid hvcC description: {err}")))?;
						let keyframe_prefix =
							annexb::build_prefix(params.vps.iter().chain(params.sps.iter()).chain(params.pps.iter()));
						Conversion::LengthPrefixed {
							length_size: params.length_size,
							keyframe_prefix,
							pins_size: !params.sps.is_empty(),
						}
					}
					None => annexb_conversion(cmaf, h265.in_band, "H.265", "hvcC")?,
				};
				(Codec::H265, conversion)
			}
			VideoCodec::AV1(av1) if is_supported_av1(av1) => (Codec::Av1, Conversion::Passthrough),
			VideoCodec::VP8 => (Codec::Vp8, Conversion::Passthrough),
			VideoCodec::VP9(vp9) if is_supported_vp9(vp9) => (Codec::Vp9, Conversion::Passthrough),
			other => return Err(Error::UnsupportedCodec(other.to_string())),
		};
		Ok((codec, conversion))
	}

	/// Build a decoder for the catalog's video config.
	///
	/// On Windows, the Media Foundation backend requires this thread to enter
	/// the COM multithreaded apartment. From a single-threaded apartment, use
	/// [`Sink::open`](super::Sink::open) to run the codec on its own thread.
	///
	/// A codec or description this build cannot decode is
	/// [`Error::UnsupportedCodec`], and so is a stream every decoder for its codec
	/// refused because its device cannot decode it. When any of them failed to open
	/// for another reason, such as a missing driver, the result is
	/// [`Error::NoDecoder`], a fault rather than a property of the track.
	pub fn new(catalog: &VideoConfig, config: &Config) -> Result<Self, Error> {
		let (codec, conversion) = Self::conversion(catalog)?;
		// Refused here for every backend, so a hint no backend reads is still
		// checked rather than silently carried. NV12 output is what every
		// scaler produces, and its chroma is 2x2 subsampled.
		if let Some(size) = config.scale_hint {
			size.validate("decoder scale hint")?;
		}

		let stream = stream(catalog, codec, &conversion);
		let backend = backend::open(&stream, config)?;
		tracing::debug!(decoder = backend.name(), "opened video decoder");
		Ok(Self {
			backend,
			codec,
			conversion,
			output: config.output,
			got_keyframe: false,
			sequence: Sequence {
				color: Color::from_catalog(catalog),
				interlaced: false,
			},
			deinterlace: config.deinterlace.for_stream(stream.interlaced),
			fields: stream.interlaced,
			undecoded: 0,
			switches: VecDeque::new(),
			flushed: false,
			_thread_bound: PhantomData,
		})
	}

	/// The decoder backend name in use, e.g. `"videotoolbox"`.
	pub fn name(&self) -> &str {
		self.backend.name()
	}

	/// Submit one container frame, whose raw frames come out of
	/// [`receive`](Self::receive). `timestamp` is this frame's presentation time;
	/// it rides through the decoder and comes back on each output frame, so a
	/// reordering decoder (B-frames) stamps every picture with its own
	/// presentation time rather than this access unit's. With no reordering the
	/// two coincide.
	pub fn decode(&mut self, payload: &Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		// Wait for the first keyframe: a decoder started mid-GOP can't decode
		// delta frames, and the parameter sets ride along with the keyframe.
		if !self.got_keyframe && !keyframe {
			return Ok(());
		}

		self.flushed = false;
		let submitted = self.submit(payload, timestamp, keyframe);
		// Set by how the keyframe went rather than by its arrival: one that failed
		// leaves nothing for the deltas behind it to predict from.
		if keyframe {
			self.got_keyframe = submitted.is_ok();
		}
		submitted
	}

	/// Convert one access unit and hand it to the backend.
	fn submit(&mut self, payload: &Bytes, timestamp: Timestamp, keyframe: bool) -> Result<(), Error> {
		let access_unit = self.conversion.access_unit(payload, keyframe)?;
		let signalled = keyframe
			.then(|| super::vui::signalled(self.codec, &access_unit))
			.flatten();
		// A refused keyframe yields no picture, so its switch would wait for one forever.
		self.backend.decode(access_unit, timestamp, keyframe)?;
		if keyframe {
			self.switch(timestamp, signalled);
		}
		Ok(())
	}

	/// Record the sequence a keyframe at `timestamp` switched to, if it signalled one.
	fn switch(&mut self, timestamp: Timestamp, signalled: Option<Sequence>) {
		// Nothing decoded before a keyframe presents at or after it, so a switch there was
		// never going to be reached: only timestamps that run backwards leave one.
		while self.switches.back().is_some_and(|(at, _)| *at >= timestamp) {
			self.switches.pop_back();
		}
		let Some(sequence) = signalled else { return };
		self.fields |= sequence.interlaced;
		if self.switches.back().map_or(self.sequence, |(_, sequence)| *sequence) == sequence {
			return;
		}
		// A backend that drops pictures leaves switches no output reaches. The oldest is
		// applied early rather than kept, so the queue stays bounded.
		if self.switches.len() == SWITCHES
			&& let Some((_, sequence)) = self.switches.pop_front()
		{
			self.sequence = sequence;
		}
		self.switches.push_back((timestamp, sequence));
	}

	/// Pop the oldest ready raw frame, or `None` while the decoder holds the rest.
	///
	/// Call until it returns `None` after each [`decode`](Self::decode) and
	/// [`flush`](Self::flush), failed ones included: either can ready pictures and
	/// then fail.
	pub fn receive(&mut self) -> Result<Option<Frame>, Error> {
		let Some(frame) = self.backend.receive()? else {
			// The tail is out, so a switch no picture reached still applies.
			if std::mem::take(&mut self.flushed)
				&& let Some((_, sequence)) = self.switches.drain(..).next_back()
			{
				self.sequence = sequence;
			}
			return Ok(None);
		};
		self.deliver(frame).map(Some)
	}

	/// Mark the end of input, so [`receive`](Self::receive) returns the frames
	/// the backend still holds once the stream has ended.
	///
	/// Call this after the last access unit, and receive, before dropping the
	/// decoder. The decoder remains reusable and waits for a keyframe before
	/// accepting the next stream.
	pub fn flush(&mut self) -> Result<(), Error> {
		self.got_keyframe = false;
		let flushed = self.backend.flush();
		// Taken from a failed flush too, whose error reports the loss, so the next never does.
		let undecoded = self.backend.undecoded();
		flushed?;
		if !self.fields {
			self.undecoded += undecoded;
		}
		self.flushed = true;
		Ok(())
	}

	/// Pictures dropped by calls that still succeeded, as far as the codec reports them, cumulative across recovery and [`flush`](Self::flush).
	pub fn lost(&self) -> u64 {
		self.backend.lost() + self.undecoded
	}

	/// Put a backend picture in the representation [`Config::output`] asked for.
	///
	/// The one place the choice is enforced, so a backend only has to know
	/// about it when decoding to the CPU directly is cheaper than downloading
	/// afterwards (VAAPI). A surface with no CPU path fails here rather than
	/// arriving GPU-resident at a caller that said it could not take one.
	fn deliver(&mut self, picture: backend::Picture) -> Result<Frame, Error> {
		let backend::Picture { mut frame, scan } = picture;
		// Every backend returns pictures in presentation order, and nothing decoded
		// after a keyframe is shown before it, so a picture's timestamp says which
		// side of a switch it is on.
		while let Some(&(at, sequence)) = self.switches.front()
			&& frame.timestamp >= at
		{
			self.sequence = sequence;
			self.switches.pop_front();
		}
		let mut surface = if self.deinterlace.filter(self.sequence.interlaced, scan) {
			// Label before downloading: CoreVideo otherwise infers primaries
			// from the matrix alone, which would mask the stream's own label.
			if let Some(color) = self.sequence.color {
				frame.surface.label(color);
			}
			#[cfg(apple)]
			let native = self.output == Output::Native && matches!(frame.surface, crate::Surface::PixelBuffer(_));
			let mut pixels = frame.surface.into_i420()?;
			crate::deinterlace::interpolate(&mut pixels);
			let surface = crate::Surface::I420(pixels);
			// Surface-only Apple consumers require IOSurface-backed NV12. An
			// upload alone is planar, so transfer it into the native pool.
			#[cfg(apple)]
			let surface = if native {
				let planar = surface.into_pixel_buffer()?;
				let mut buffer = planar.resize(planar.width(), planar.height())?;
				buffer.color = planar.color;
				crate::Surface::PixelBuffer(buffer)
			} else {
				surface
			};
			surface
		} else {
			self.output.convert(frame.surface)?
		};
		if let Some(color) = self.sequence.color {
			surface.label(color);
		}
		Ok(Frame::new(frame.timestamp, surface))
	}

	/// Submit one container frame and collect everything it readied.
	#[cfg(test)]
	pub(crate) fn decode_all(
		&mut self,
		payload: &Bytes,
		timestamp: Timestamp,
		keyframe: bool,
	) -> Result<Vec<Frame>, Error> {
		self.decode(payload, timestamp, keyframe)?;
		self.receive_all()
	}

	/// Flush and collect the tail.
	#[cfg(test)]
	pub(crate) fn flush_all(&mut self) -> Result<Vec<Frame>, Error> {
		self.flush()?;
		self.receive_all()
	}

	#[cfg(test)]
	fn receive_all(&mut self) -> Result<Vec<Frame>, Error> {
		let mut frames = Vec::new();
		while let Some(frame) = self.receive()? {
			frames.push(frame);
		}
		Ok(frames)
	}
}

/// The conversion for an H.264 / H.265 track with no configuration record:
/// its frames are Annex-B and carry their own parameter sets.
///
/// A CMAF track has no Annex-B framing, so one without a record is refused. A
/// Legacy or LOC track whose codec says its parameter sets are out of band
/// (avc1 / hvc1) contradicts itself, but its frames can only decode if they
/// carry them, so it is read as Annex-B rather than refused.
fn annexb_conversion(cmaf: bool, in_band: bool, codec: &str, record: &str) -> Result<Conversion, Error> {
	if cmaf {
		return Err(Error::UnsupportedCodec(format!(
			"CMAF {codec} track is missing its {record} description"
		)));
	}
	if !in_band {
		tracing::warn!(
			"{codec} track says its parameter sets are out of band but has no {record}; reading it as Annex-B"
		);
	}
	Ok(Conversion::Passthrough)
}

/// What the catalog says about the stream before its first picture, for the
/// backends to ask their devices with.
fn stream(catalog: &VideoConfig, codec: Codec, conversion: &Conversion) -> backend::Stream {
	let (parameter_sets, pins_size) = match conversion {
		Conversion::LengthPrefixed {
			keyframe_prefix,
			pins_size,
			..
		} => (
			(!keyframe_prefix.is_empty()).then(|| keyframe_prefix.clone()),
			*pins_size,
		),
		Conversion::Passthrough => (None, false),
	};
	backend::Stream {
		codec,
		interlaced: catalog.interlaced,
		h264_profile: match &catalog.codec {
			VideoCodec::H264(h264) => Some(h264.profile),
			_ => None,
		},
		// The catalog's coded size is a ceiling the picture resizes below in
		// band, so it is the picture's size only when the description's SPS
		// pins it.
		size: catalog
			.coded_width
			.zip(catalog.coded_height)
			.filter(|_| pins_size)
			.map(|(width, height)| Size::new(width, height)),
		parameter_sets,
		reorder: catalog.reorder,
	}
}

fn is_supported_av1(av1: &AV1) -> bool {
	av1.bit_depth == 8 && !av1.mono_chrome && av1.chroma_subsampling_x && av1.chroma_subsampling_y
}

/// Profile 0 is 8-bit 4:2:0, with either chroma siting (`vpcC` 0 or 1).
fn is_supported_vp9(vp9: &VP9) -> bool {
	vp9.profile == 0 && vp9.bit_depth == 8 && vp9.chroma_subsampling <= 1
}

/// Whether a delta access unit should come out as a picture. One of whole NAL units without a
/// slice, such as SEI alone, never held one; damage too deep to read a header from may have.
pub(super) fn owes_picture(codec: Codec, access_unit: &[u8]) -> bool {
	let slice: fn(u8) -> bool = match codec {
		Codec::H264 => |header| matches!(header & 0x1f, 1..=5),
		Codec::H265 => |header| (header >> 1) & 0x3f < 32,
		Codec::Av1 | Codec::Vp8 | Codec::Vp9 => return true,
	};
	let mut headers = access_unit
		.windows(4)
		.filter(|bytes| bytes.starts_with(&[0, 0, 1]))
		.map(|bytes| bytes[3])
		.peekable();
	// The top bit is always clear in a header that arrived intact.
	headers.peek().is_none() || headers.any(|header| header & 0x80 != 0 || slice(header))
}

#[cfg(test)]
mod tests {
	#![cfg_attr(
		not(feature = "openh264"),
		expect(dead_code, reason = "only the `openh264` feature uses it")
	)]

	use moq_net::Timestamp;

	use super::backend::{self, Codec, probe};
	use crate::encode::Encoder;
	#[cfg(any(
		feature = "openh264",
		feature = "kodecs-h264-encode",
		apple,
		target_os = "windows",
		all(target_os = "linux", feature = "vaapi")
	))]
	use crate::encode::{Backend as EncodeBackend, Config as EncodeConfig};
	use crate::frame::I420;
	use crate::{Frame, Surface};

	/// The `index`th frame of a flat `size` stream at 30fps, every pixel at RGB
	/// `level`.
	fn flat_frame(index: u64, level: u8, size: crate::Size) -> Frame {
		let rgba = vec![level; size.pixels() as usize * 4];
		let surface = Surface::rgba(&rgba, size).unwrap();
		Frame::new(Timestamp::from_micros(index * 33_333).unwrap(), surface)
	}

	/// The `index`th frame of a mid-gray 320x240 stream, at 30fps.
	fn gray_frame(index: u64) -> Frame {
		flat_frame(index, 0x80, gray_size())
	}

	/// Assert a decoded picture is the expected size and looks like the gray frame
	/// we encoded. Mid-gray RGBA (0x80) is a flat picture: BT.601 limited-range
	/// luma near 125 and neutral chroma near 128. Averaging each plane catches
	/// plane swaps, stride bugs, and a misread Y/UV split that a size check misses.
	fn assert_gray(i420: &I420, width: u32, height: u32) {
		assert_eq!(i420.width, width);
		assert_eq!(i420.height, height);
		let luma = (width * height) as usize;
		// Tightly-packed I420: luma + two quarter-size chroma planes.
		assert_eq!(i420.data.len(), luma * 3 / 2);

		let avg = |plane: &[u8]| plane.iter().map(|&b| b as u32).sum::<u32>() / plane.len() as u32;
		let y = avg(&i420.data[..luma]);
		let u = avg(&i420.data[luma..luma + luma / 4]);
		let v = avg(&i420.data[luma + luma / 4..]);
		assert!((110..=140).contains(&y), "luma {y} off for a gray frame");
		assert!((118..=138).contains(&u), "u {u} off for a gray frame");
		assert!((118..=138).contains(&v), "v {v} off for a gray frame");
	}

	/// Encode 10 gray frames with `encoder`, decode them through `decoder`, and
	/// assert each decoded picture round-trips. Keyframe gating is exercised (the
	/// first packet is a keyframe with inline parameter sets).
	fn round_trip(mut encoder: Encoder, mut decoder: Box<dyn backend::Backend>, expect_name: &str) {
		assert_eq!(decoder.name(), expect_name);
		let size = encoder.size();

		let mut decoded = Vec::new();
		let mut decode = |encoded: crate::encode::Encoded| {
			decoded.extend(
				decoder
					.decode_all(encoded.payload, encoded.timestamp, encoded.keyframe)
					.unwrap(),
			);
		};
		for i in 0..10u64 {
			if i == 0 {
				encoder.cut().unwrap();
			}
			// Distinct, spread-apart timestamps so a round-tripped value is unambiguous.
			for encoded in encoder.encode_all(&flat_frame(i, 0x80, size)).unwrap() {
				decode(encoded);
			}
		}
		// A pipelined encoder (MediaCodec) still holds the last frames.
		for encoded in encoder.flush_all().unwrap() {
			decode(encoded);
		}
		decoded.extend(decoder.flush_all().unwrap());

		assert!(!decoded.is_empty(), "decoder produced no frames");
		for out in &decoded {
			assert_gray(&out.surface.to_i420().unwrap(), size.width, size.height);
		}

		// The timestamp rides through the codec and comes back on each picture,
		// including any tail released by the drain. It returns in presentation order:
		// strictly increasing and drawn from the values we fed.
		let micros: Vec<u128> = decoded.iter().map(|d| d.timestamp.as_micros().unwrap()).collect();
		assert!(
			micros.windows(2).all(|w| w[0] < w[1]),
			"decoded timestamps not strictly increasing: {micros:?}"
		);
		assert!(
			micros.iter().all(|&t| t % 33_333 == 0 && t < 333_330),
			"decoded timestamp outside the fed set: {micros:?}"
		);
	}

	/// A decoder config selecting one backend by kind.
	fn decode_config(kind: super::Backend) -> super::Config {
		super::Config {
			backend: kind,
			..super::Config::new()
		}
	}

	#[cfg(feature = "openh264")]
	/// An openh264 (software H.264) encoder for a `size` test stream at 30fps.
	fn h264_software_encoder(size: crate::Size) -> Encoder {
		Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Software,
			..EncodeConfig::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
		})
		.expect("openh264 encoder")
	}

	#[cfg(feature = "kodecs-h264-encode")]
	fn kodecs_h264_encoder(size: crate::Size) -> Encoder {
		Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Named("kodecs-h264".into()),
			..EncodeConfig::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
		})
		.expect("kodecs-h264 encoder")
	}

	/// The size the gray test stream is encoded at.
	fn gray_size() -> crate::Size {
		crate::Size::new(320, 240)
	}

	#[test]
	#[cfg(feature = "openh264")]
	fn openh264_round_trip() {
		let decoder =
			backend::open(&Codec::H264.into(), &decode_config(super::Backend::Software)).expect("software decoder");
		round_trip(h264_software_encoder(gray_size()), decoder, "kodecs-h264");
	}

	#[test]
	#[cfg(feature = "kodecs-h264-encode")]
	fn kodecs_h264_round_trip() {
		let decoder = backend::open(
			&Codec::H264.into(),
			&decode_config(super::Backend::Named("kodecs-h264".into())),
		)
		.expect("kodecs-h264 decoder");
		round_trip(kodecs_h264_encoder(gray_size()), decoder, "kodecs-h264");
	}

	/// A description-less avc1 track from WebCodecs carries Annex-B payloads with
	/// its parameter sets in band, the only framing that can decode without avcC.
	#[test]
	#[cfg(feature = "openh264")]
	fn avc1_without_avcc_decodes_as_annexb() {
		// The catalog shape observed from @moq/publish: `"codec": "avc1.640028"`
		// and no `description`.
		let h264 = hang::catalog::H264 {
			in_band: false,
			profile: 0x64,
			constraints: 0x00,
			level: 0x28,
		};
		let catalog = hang::catalog::VideoConfig::new(h264);
		assert_eq!(catalog.codec.to_string(), "avc1.640028");
		assert!(catalog.description.is_none());

		let mut decoder = super::Decoder::new(&catalog, &decode_config(super::Backend::Software))
			.expect("a description-less avc1 track opens rather than erroring");
		assert!(
			matches!(decoder.conversion, super::Conversion::Passthrough),
			"a description-less avc1 track is read as Annex-B"
		);

		// openh264 emits Annex-B access units with SPS/PPS inline ahead of each
		// IDR, which is the bitstream WebCodecs produces in `annexb` format.
		let mut encoder = h264_software_encoder(gray_size());
		let mut decoded = Vec::new();
		for i in 0..5u64 {
			let keyframe = i == 0;
			if keyframe {
				encoder.cut().unwrap();
			}
			for encoded in encoder.encode_all(&gray_frame(i)).unwrap() {
				assert!(
					encoded.payload.starts_with(&[0, 0, 0, 1]) || encoded.payload.starts_with(&[0, 0, 1]),
					"the test feeds Annex-B, not length-prefixed NALs"
				);
				decoded.extend(
					decoder
						.decode_all(&encoded.payload, encoded.timestamp, keyframe)
						.unwrap(),
				);
			}
		}

		assert!(!decoded.is_empty(), "decoder produced no frames");
		for out in &decoded {
			assert_gray(&out.surface.to_i420().unwrap(), 320, 240);
		}
	}

	/// Rewrite an Annex-B access unit as 4-byte length-prefixed NAL units, the
	/// framing of an MP4 sample.
	fn length_prefixed(annexb: &bytes::Bytes) -> bytes::Bytes {
		let mut buf = annexb.clone();
		let mut nals = moq_mux::codec::annexb::NalIterator::new(&mut buf);
		let mut out = Vec::new();
		let mut push = |nal: bytes::Bytes| {
			out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
			out.extend_from_slice(&nal);
		};
		for nal in nals.by_ref() {
			push(nal.unwrap());
		}
		if let Some(nal) = nals.flush().unwrap() {
			push(nal);
		}
		out.into()
	}

	/// A CMAF avc3 track: length-prefixed samples with SPS/PPS in band, under an
	/// avcC that lists none. `inline` says where the parameter sets are, not how
	/// the NAL units are framed, so the decoder still converts to Annex-B.
	#[test]
	#[cfg(feature = "openh264")]
	fn cmaf_avc3_decodes_length_prefixed_samples() {
		let mut catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
		});
		catalog.container = hang::catalog::Container::Cmaf {
			init: bytes::Bytes::new(),
		};
		// configurationVersion, profile, compatibility, level, 4-byte lengths, no SPS, no PPS.
		catalog.description = Some(bytes::Bytes::from_static(&[0x01, 0x42, 0xc0, 0x1f, 0xff, 0xe0, 0x00]));

		let mut decoder = super::Decoder::new(&catalog, &decode_config(super::Backend::Software)).unwrap();
		let mut encoder = h264_software_encoder(gray_size());
		let mut decoded = Vec::new();
		for i in 0..5u64 {
			let keyframe = i == 0;
			if keyframe {
				encoder.cut().unwrap();
			}
			for encoded in encoder.encode_all(&gray_frame(i)).unwrap() {
				let sample = length_prefixed(&encoded.payload);
				decoded.extend(decoder.decode_all(&sample, encoded.timestamp, keyframe).unwrap());
			}
		}
		decoded.extend(decoder.flush_all().unwrap());

		assert!(!decoded.is_empty(), "decoder produced no frames");
		for out in &decoded {
			assert_gray(&out.surface.to_i420().unwrap(), 320, 240);
		}
	}

	/// An Annex-B H.265 track whose codec string determines its record exports to fMP4 as a CMAF
	/// hev1 track: length-prefixed samples, parameter sets in band.
	#[tokio::test(start_paused = true)]
	async fn hev1_cmaf_round_trip_reaches_the_backend_as_annexb() {
		let mut config = hev1_catalog(true);
		let hang::catalog::VideoCodec::H265(h265) = &mut config.codec else {
			unreachable!("an H.265 catalog")
		};
		// Only Main fixes the chroma and depth a record states. The framing never reads the SPS,
		// which says Main 10.
		h265.profile_idc = 1;
		h265.profile_compatibility_flags = [0x60, 0, 0, 0];
		cmaf_round_trip_reaches_the_backend_as_annexb(config, true).await;
	}

	/// One whose record is read from the stream exports as hvc1, its parameter sets in the init.
	#[tokio::test(start_paused = true)]
	async fn hvc1_cmaf_round_trip_reaches_the_backend_as_annexb() {
		cmaf_round_trip_reaches_the_backend_as_annexb(hev1_catalog(true), false).await;
	}

	/// Export `config`'s track to fMP4 and import it back as CMAF, declared `in_band`. The decoder
	/// reads the framing from the container and hands the backend start-coded NAL units.
	async fn cmaf_round_trip_reaches_the_backend_as_annexb(mut config: hang::catalog::VideoConfig, in_band: bool) {
		let (origin, driver) = moq_net::origin::Producer::new(Default::default());
		tokio::spawn(moq_net::clock::run(driver));
		let source = origin.route("test", Default::default()).unwrap();
		let mut source_catalog =
			moq_mux::catalog::Producer::new(&mut source.broadcast().clone(), moq_mux::catalog::Config::default())
				.unwrap();
		let track = source
			.broadcast()
			.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
			.unwrap();
		config.coded_width = Some(64);
		config.coded_height = Some(64);
		source_catalog
			.modify(None)
			.unwrap()
			.video
			.renditions
			.insert("video".to_string(), config);
		let mut producer = moq_mux::container::Producer::new(
			track,
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
		);
		producer
			.write(
				moq_mux::container::Frame::new(Timestamp::from_micros(0).unwrap(), hevc_keyframe())
					.with_keyframe(true)
					.with_duration(Some(Timestamp::from_micros(33_333).unwrap())),
			)
			.unwrap();
		let _finished = producer.finish().unwrap();

		let broadcast = origin.consume().request("test", None).await.unwrap();
		let catalog = moq_mux::catalog::Consumer::<()>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut export =
			moq_mux::container::fmp4::Export::new(moq_mux::Source::new(origin.consume(), broadcast), catalog)
				.with_delay(moq_mux::container::export::Delay::Fixed(
					std::time::Duration::from_secs(30),
				));
		let init = export.next().await.unwrap().expect("CMAF init");
		let fragment = export.next().await.unwrap().expect("CMAF fragment");

		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let subscriber = broadcast.consume();
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
		let mut import = moq_mux::container::fmp4::Import::new(broadcast, catalog.reserve()).with_cmaf(true);
		import.decode(&init).unwrap();
		import.decode(&fragment).unwrap();

		let snapshot = catalog.snapshot();
		let (name, config) = snapshot.video.renditions.iter().next().expect("video rendition");
		let hang::catalog::VideoCodec::H265(h265) = &config.codec else {
			panic!("expected H.265, got {}", config.codec);
		};
		assert_eq!(h265.in_band, in_band, "the export writes {}", config.codec);
		assert!(matches!(config.container, hang::catalog::Container::Cmaf { .. }));

		let track = subscriber
			.track(name)
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: None,
						max: Some(std::time::Duration::from_secs(30)),
					},
				)]),
			)
			.await
			.unwrap();
		let mut track =
			moq_mux::container::Consumer::new(track, moq_mux::catalog::hang::Wire::try_from(config).unwrap());
		let sample = loop {
			let read = track.read().await.unwrap().expect("an imported sample");
			if let moq_mux::container::Read::Frame { frame, .. } = read {
				break frame;
			}
		};
		assert!(sample.keyframe);

		let decoder = super::Decoder::new(
			config,
			&decode_config(super::Backend::Named(probe::BUFFERED_NAME.into())),
		)
		.unwrap();
		let access_unit = decoder
			.conversion
			.access_unit(&sample.payload, sample.keyframe)
			.unwrap();
		let types = hevc_nal_types(&access_unit);
		// VPS (32), SPS (33), PPS (34), then the IDR_W_RADL slice (20): every NAL
		// found by its start code, and the parameter sets ahead of the slice.
		assert_eq!(types.first(), Some(&32), "{types:?}");
		assert!(types.contains(&33) && types.contains(&34), "{types:?}");
		assert_eq!(types.last(), Some(&20), "{types:?}");
	}

	/// One keyframe of a 64x64 HEVC stream from x265, as Annex-B.
	fn hevc_keyframe() -> bytes::Bytes {
		const VPS: &[u8] = &[
			0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00,
			0x03, 0x00, 0x1e, 0x95, 0x98, 0x09,
		];
		const SPS: &[u8] = &[
			0x42, 0x01, 0x01, 0x02, 0x20, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x1e,
			0xa0, 0x20, 0x81, 0x04, 0xd9, 0x65, 0x66, 0x92, 0x4c, 0xaf, 0x01, 0x68, 0x08, 0x00, 0x00, 0x03, 0x00, 0x08,
			0x00, 0x00, 0x03, 0x00, 0xf0, 0x40,
		];
		const PPS: &[u8] = &[0x44, 0x01, 0xc1, 0x72, 0xb4, 0x22, 0x40];
		const IDR: &[u8] = &[0x28, 0x01, 0xaf, 0x08, 0x60, 0xf9, 0x2a, 0x5c, 0xf3, 0x65, 0x62, 0xe8];
		let mut keyframe = Vec::new();
		for nal in [VPS, SPS, PPS, IDR] {
			keyframe.extend_from_slice(&[0, 0, 0, 1]);
			keyframe.extend_from_slice(nal);
		}
		keyframe.into()
	}

	/// The H.265 NAL unit types of an Annex-B access unit, in order.
	fn hevc_nal_types(access_unit: &bytes::Bytes) -> Vec<u8> {
		let mut buf = access_unit.clone();
		let mut nals = moq_mux::codec::annexb::NalIterator::new(&mut buf);
		let mut types = Vec::new();
		for nal in nals.by_ref() {
			types.push(nal.unwrap()[0] >> 1);
		}
		types.extend(nals.flush().unwrap().map(|nal| nal[0] >> 1));
		types
	}

	fn hev1_catalog(in_band: bool) -> hang::catalog::VideoConfig {
		hang::catalog::VideoConfig::new(hang::catalog::H265 {
			in_band,
			profile_space: 0,
			profile_idc: 2,
			profile_compatibility_flags: [0x20, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 0x1e,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		})
	}

	/// A Legacy hev1 track with an hvcC, as `moq publish fmp4` and the HLS import
	/// publish ffmpeg's default HEVC MP4: the record says the frames are
	/// length-prefixed, whatever the codec prefix says about the parameter sets.
	#[test]
	fn legacy_hev1_with_a_record_is_length_prefixed() {
		let mut hvc1 = moq_mux::codec::h265::Hvc1::new();
		let sample = hvc1
			.transform(hevc_keyframe())
			.unwrap()
			.expect("a length-prefixed sample");
		let mut catalog = hev1_catalog(true);
		catalog.description = Some(hvc1.hvcc().expect("an hvcC").clone());

		let decoder = super::Decoder::new(
			&catalog,
			&decode_config(super::Backend::Named(probe::BUFFERED_NAME.into())),
		)
		.unwrap();
		let access_unit = decoder.conversion.access_unit(&sample, true).unwrap();
		// VPS (32), SPS (33), PPS (34) from the record, then the IDR_W_RADL slice (20).
		assert_eq!(hevc_nal_types(&access_unit), [32, 33, 34, 20]);
	}

	/// An hvc1 track with no record carries Annex-B with its parameter sets, the
	/// only framing that decodes without one, as H.264 reads a record-less avc1.
	#[test]
	fn hvc1_without_a_record_is_annexb() {
		let decoder = super::Decoder::new(
			&hev1_catalog(false),
			&decode_config(super::Backend::Named(probe::BUFFERED_NAME.into())),
		)
		.unwrap();
		let keyframe = hevc_keyframe();
		let access_unit = decoder.conversion.access_unit(&keyframe, true).unwrap();
		assert_eq!(hevc_nal_types(&access_unit), [32, 33, 34, 20]);
	}

	/// A CMAF track has no Annex-B framing, so one with no record is refused.
	#[test]
	fn cmaf_hev1_without_a_record_is_refused() {
		let mut catalog = hev1_catalog(true);
		catalog.container = hang::catalog::Container::Cmaf {
			init: bytes::Bytes::new(),
		};
		let config = decode_config(super::Backend::Named(probe::BUFFERED_NAME.into()));
		assert!(super::Decoder::new(&catalog, &config).is_err());
	}

	/// A reordering backend still holds the old sequence's last picture when a
	/// keyframe switches space, and that picture keeps the space it was coded
	/// in.
	#[test]
	#[cfg(feature = "openh264")]
	fn a_held_picture_keeps_the_space_it_was_coded_in() {
		use crate::Color;

		let size = crate::Size::new(64, 64);
		let keyframe = |color: Color| {
			let mut encoder = Encoder::new(&EncodeConfig {
				backend: EncodeBackend::Software,
				color: Some(color),
				..EncodeConfig::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
			})
			.unwrap();
			encoder.cut().unwrap();
			let i420 = I420::new(size, vec![0x80; I420::len(size).unwrap()]).unwrap();
			let frame = Frame::new(
				Timestamp::from_micros(0).unwrap(),
				Surface::I420(i420.with_color(color)),
			);
			encoder.encode_all(&frame).unwrap().remove(0).payload
		};
		let (first, second) = (
			Timestamp::from_micros(0).unwrap(),
			Timestamp::from_micros(33_333).unwrap(),
		);

		let kind = super::Backend::Named(probe::BUFFERED_NAME.into());
		let mut decoder = super::Decoder::new(&probe_catalog(), &decode_config(kind)).unwrap();
		assert!(
			decoder
				.decode_all(&keyframe(Color::BT709), first, true)
				.unwrap()
				.is_empty()
		);
		let held = decoder.decode_all(&keyframe(Color::BT601), second, true).unwrap();
		assert_eq!(held.len(), 1);
		assert_eq!(held[0].timestamp, first);
		assert_eq!(held[0].surface.color(), Some(Color::BT709));
		let tail = decoder.flush_all().unwrap();
		assert_eq!(tail[0].timestamp, second);
		assert_eq!(tail[0].surface.color(), Some(Color::BT601));
	}

	/// An access unit a flush leaves without a picture is lost, unless the stream declared field
	/// coding, where two may share one, or the flush failed and said so itself.
	#[test]
	fn undecoded_units_are_lost_unless_fields_share_a_picture() {
		use super::backend;

		/// Leaves one unit undecoded per flush, failing each flush queued as `true`.
		struct Dropping(Vec<bool>, u64);
		impl backend::Backend for Dropping {
			fn decode(&mut self, _: bytes::Bytes, _: Timestamp, _: bool) -> Result<(), crate::Error> {
				Ok(())
			}
			fn receive(&mut self) -> Result<Option<backend::Picture>, crate::Error> {
				Ok(None)
			}
			fn flush(&mut self) -> Result<(), crate::Error> {
				self.1 += 1;
				match self.0.pop() {
					Some(true) => Err(crate::Error::codec(anyhow::anyhow!("flush"))),
					_ => Ok(()),
				}
			}
			fn undecoded(&mut self) -> u64 {
				std::mem::take(&mut self.1)
			}
			fn name(&self) -> &str {
				"dropping"
			}
		}

		let open = |catalog: &hang::catalog::VideoConfig, fails: Vec<bool>| {
			let kind = super::Backend::Named(probe::HOLDING_NAME.into());
			let mut decoder = super::Decoder::new(catalog, &decode_config(kind)).unwrap();
			decoder.backend = Box::new(Dropping(fails, 0));
			decoder
		};

		let mut progressive = open(&probe_catalog(), vec![false, true]);
		assert!(progressive.flush().is_err());
		assert_eq!(progressive.lost(), 0);
		progressive.flush().unwrap();
		assert_eq!(progressive.lost(), 1);

		let mut catalog = probe_catalog();
		catalog.interlaced = true;
		let mut declared = open(&catalog, Vec::new());
		declared.flush().unwrap();
		assert_eq!(declared.lost(), 0);

		let mut in_band = open(&probe_catalog(), Vec::new());
		let fields = bytes::Bytes::from_static(include_bytes!("test_data/1080i.h264"));
		in_band
			.decode(&fields, Timestamp::from_micros(0).unwrap(), true)
			.unwrap();
		in_band.flush().unwrap();
		assert_eq!(in_band.lost(), 0);
	}

	/// Only a delta of whole NAL units without a slice is known to hold no picture.
	#[test]
	fn a_unit_without_a_slice_owes_no_picture() {
		use super::{Codec, owes_picture};

		for (codec, unit, owed) in [
			(Codec::H264, &b"\0\0\0\x01\x06\x05\x01\0\x80"[..], false),
			(Codec::H264, b"\0\0\x01\x09\xf0\0\0\x01\x06\x80", false),
			(Codec::H264, b"\0\0\x01\x06\x80\0\0\x01\x41\x80", true),
			(Codec::H264, b"\0\0\x01\xff\xff", true),
			(Codec::H264, b"\xff\xff\xff\xff\xff", true),
			(Codec::H264, b"", true),
			(Codec::H265, b"\0\0\x01\x4e\x01\x80", false),
			(Codec::H265, b"\0\0\x01\x02\x01\x80", true),
			(Codec::Av1, b"\x12\0", true),
			(Codec::Vp8, b"\0\0\x01\x06", true),
		] {
			assert_eq!(owes_picture(codec, unit), owed, "{codec:?} {unit:x?}");
		}
	}

	/// The colour switches a decoder waits on stay bounded whatever a publisher's
	/// keyframes signal: spaces that alternate while no picture comes back, and
	/// keyframe timestamps that run backwards.
	#[test]
	fn color_switches_stay_bounded() {
		let mut catalog = hang::catalog::VideoConfig::new(hang::catalog::H265 {
			in_band: true,
			profile_space: 0,
			profile_idc: 2,
			profile_compatibility_flags: [0x20, 0, 0, 0],
			tier: hang::catalog::Tier::Main,
			level_idc: 0x1e,
			constraint_flags: [0x90, 0, 0, 0, 0, 0],
		});
		catalog.coded_width = Some(64);
		catalog.coded_height = Some(64);
		let kind = super::Backend::Named(probe::HOLDING_NAME.into());
		let mut decoder = super::Decoder::new(&catalog, &decode_config(kind)).unwrap();
		let keyframe = |index: u64| {
			let sps = match index % 2 {
				0 => super::super::vui::SPS_HDR10,
				_ => super::super::vui::SPS_NVENC,
			};
			bytes::Bytes::from([&[0, 0, 0, 1], sps].concat())
		};

		for index in 0..100u64 {
			let at = Timestamp::from_micros(index * 1_000).unwrap();
			decoder.decode(&keyframe(index), at, true).unwrap();
			assert!(decoder.switches.len() <= super::SWITCHES);
		}
		assert_eq!(decoder.switches.len(), super::SWITCHES);
		for index in (0..100u64).rev() {
			let at = Timestamp::from_micros(index).unwrap();
			decoder.decode(&keyframe(index), at, true).unwrap();
			assert!(
				decoder.switches.len() <= 1,
				"a switch after a later keyframe stays queued"
			);
		}
	}

	/// A VP9 catalog that declares BT.2020 PQ labels the pictures a backend
	/// hands back unlabelled with it, rather than the coded size's guess; one
	/// with the codec string's defaults keeps the guess.
	#[test]
	fn a_declared_vp9_space_labels_the_pictures() {
		use crate::Color;
		use crate::color::{Matrix, Primaries, Range, Transfer};

		// SD, so the guess (BT.601) differs from the codec string's default.
		let color = |vp9: hang::catalog::VP9| {
			let mut catalog = hang::catalog::VideoConfig::new(hang::catalog::VP9 { bit_depth: 8, ..vp9 });
			catalog.coded_width = Some(640);
			catalog.coded_height = Some(480);
			let kind = super::Backend::Named(probe::BUFFERED_NAME.into());
			let mut decoder = super::Decoder::new(&catalog, &decode_config(kind)).unwrap();
			let payload = bytes::Bytes::from_static(&[0]);
			decoder
				.decode_all(&payload, Timestamp::from_micros(0).unwrap(), true)
				.unwrap();
			decoder.flush_all().unwrap().remove(0).surface.color()
		};

		let pq = hang::catalog::VP9 {
			color_primaries: 9,
			transfer_characteristics: 16,
			matrix_coefficients: 9,
			..Default::default()
		};
		let expected = Color {
			matrix: Matrix::Bt2020,
			range: Range::Limited,
			primaries: Primaries::Bt2020,
			transfer: Transfer::Pq,
		};
		assert_eq!(color(pq), Some(expected));
		assert_eq!(color(Default::default()), Some(Color::BT601));
	}

	/// A keyframe the backend fails to decode leaves the gate closed, so the
	/// deltas behind it never reach a codec holding no reference for them.
	#[test]
	fn a_keyframe_that_fails_to_decode_keeps_the_gate_closed() {
		let kind = super::Backend::Named(probe::IMMEDIATE_NAME.into());
		let mut decoder = super::Decoder::new(&probe_catalog(), &decode_config(kind)).unwrap();
		let at = |micros| Timestamp::from_micros(micros).unwrap();

		let corrupt = bytes::Bytes::from_static(probe::CORRUPT);
		assert!(decoder.decode_all(&corrupt, at(0), true).is_err());
		let delta = bytes::Bytes::from_static(&[0]);
		assert!(decoder.decode_all(&delta, at(33_333), false).unwrap().is_empty());

		// The next keyframe that decodes opens it.
		assert_eq!(decoder.decode_all(&delta, at(66_666), true).unwrap().len(), 1);
		assert_eq!(decoder.decode_all(&delta, at(99_999), false).unwrap().len(), 1);

		// And one that fails mid-stream closes it again.
		assert!(decoder.decode_all(&corrupt, at(133_332), true).is_err());
		assert!(decoder.decode_all(&delta, at(166_665), false).unwrap().is_empty());
	}

	/// An inline-H.264 catalog the test probes accept.
	fn probe_catalog() -> hang::catalog::VideoConfig {
		hang::catalog::VideoConfig::new(hang::catalog::H264 {
			in_band: true,
			profile: 0x42,
			constraints: 0,
			level: 30,
		})
	}

	/// The native probe opened through the front end with `output` and
	/// `scale_hint`, and the frame it decodes one access unit to.
	fn decode_native(output: crate::Output, scale_hint: Option<crate::Size>) -> Frame {
		let config = super::Config {
			backend: super::Backend::Named(probe::NATIVE_NAME.into()),
			output,
			scale_hint,
			..Default::default()
		};
		let mut decoder = super::Decoder::new(&probe_catalog(), &config).expect("the native probe opens");
		let mut frames = decoder
			.decode_all(
				&bytes::Bytes::from_static(b"access unit"),
				Timestamp::from_micros(0).unwrap(),
				true,
			)
			.unwrap();
		assert_eq!(frames.len(), 1, "the probe decodes one picture per access unit");
		frames.pop().unwrap()
	}

	/// The output choice and the scale hint reach the backend as configured,
	/// through the same front end every consumer opens through.
	#[test]
	fn output_and_scale_hint_reach_the_backend() {
		let _probe = probe::native_exclusive();
		let hint = crate::Size::new(160, 120);
		decode_native(crate::Output::Cpu, Some(hint));

		let opened = probe::native_opened().expect("the backend recorded its config");
		assert_eq!(opened.output, crate::Output::Cpu);
		assert_eq!(opened.scale_hint, Some(hint));
	}

	/// The catalog's coded size reaches the backends only when the description's
	/// SPS pins it. Otherwise it is a ceiling the picture resizes below in band,
	/// so a device must not refuse the stream by it.
	#[test]
	fn only_a_pinned_size_reaches_the_backends() {
		let mut catalog = probe_catalog();
		catalog.coded_width = Some(8192);
		catalog.coded_height = Some(8192);

		let in_band = super::stream(&catalog, Codec::H264, &super::Conversion::Passthrough);
		assert_eq!(in_band.size, None);

		// A description with only a PPS leaves the SPS, and so the size, in band.
		let unpinned = super::Conversion::LengthPrefixed {
			length_size: 4,
			keyframe_prefix: bytes::Bytes::from_static(b"\0\0\0\x01pps"),
			pins_size: false,
		};
		let pps_only = super::stream(&catalog, Codec::H264, &unpinned);
		assert_eq!(pps_only.size, None);
		assert!(pps_only.parameter_sets.is_some());

		let pinned = super::Conversion::LengthPrefixed {
			length_size: 4,
			keyframe_prefix: bytes::Bytes::from_static(b"\0\0\0\x01sps"),
			pins_size: true,
		};
		let described = super::stream(&catalog, Codec::H264, &pinned);
		assert_eq!(described.size, Some(crate::Size::new(8192, 8192)));
	}

	/// CPU output is enforced by the front end, so a backend that hands back
	/// its native surface still delivers I420, and native output leaves the
	/// surface alone.
	///
	/// Only Apple platforms can build a native surface without a device, so this is
	/// where the conversion is exercised; elsewhere the probe's pictures are
	/// already CPU pixels and the assertion pins that native output does not
	/// invent a download.
	#[test]
	fn cpu_output_converts_native_frames() {
		let _probe = probe::native_exclusive();
		let cpu = decode_native(crate::Output::Cpu, None);
		assert!(
			matches!(cpu.surface, Surface::I420(_)),
			"CPU output delivered a native surface"
		);
		assert_eq!(cpu.size(), probe::SIZE);

		let native = decode_native(crate::Output::Native, None);
		#[cfg(apple)]
		assert!(
			matches!(native.surface, Surface::PixelBuffer(_)),
			"native output downloaded the picture"
		);
		#[cfg(not(apple))]
		assert!(matches!(native.surface, Surface::I420(_)));
	}

	/// The scale hint is only a hint: a backend without a scaler decodes at the
	/// stream's size, and the exact size comes from an explicit resize.
	#[test]
	fn scale_hint_is_not_enforced() {
		let _probe = probe::native_exclusive();
		let target = crate::Size::new(160, 120);
		let frame = decode_native(crate::Output::Cpu, Some(target));
		assert_eq!(frame.size(), probe::SIZE, "the front end scaled behind the backend");

		let resized = frame.resize(target, &crate::resize::Config::default()).unwrap();
		assert_eq!(resized.size(), target);
	}

	/// A hint no backend could honor is refused when the decoder opens, for
	/// every backend, rather than carried by the ones that ignore it.
	#[test]
	fn odd_scale_hint_is_refused() {
		let _probe = probe::native_exclusive();
		let config = super::Config {
			backend: super::Backend::Named(probe::NATIVE_NAME.into()),
			scale_hint: Some(crate::Size::new(161, 121)),
			..super::Config::new()
		};
		let Err(err) = super::Decoder::new(&probe_catalog(), &config) else {
			panic!("an odd scale hint opened a decoder");
		};
		assert!(
			!matches!(err, crate::Error::NoDecoder(_)),
			"refused for the wrong reason: {err}"
		);
		assert!(
			probe::native_opened().is_none(),
			"the backend was opened before the hint was checked"
		);
	}

	#[test]
	fn candidates_check_the_declared_stream_before_device_probing() {
		let mut catalog = probe_catalog();
		let progressive = super::Decoder::candidates(&catalog);
		catalog.interlaced = true;
		let interlaced = super::Decoder::candidates(&catalog);
		for name in ["kodecs-h264", "vaapi"] {
			if progressive.contains(&name) {
				assert!(!interlaced.contains(&name));
			}
		}
		assert!(progressive.contains(&"kodecs-h264"));
		catalog.interlaced = false;
		catalog.codec = "avc3.f4001e".parse().unwrap();
		assert!(!super::Decoder::candidates(&catalog).contains(&"vaapi"));
	}

	#[test]
	fn av1_is_supported_by_hardware_only() {
		let catalog = hang::catalog::VideoConfig::new(hang::catalog::AV1::default());
		let config = decode_config(super::Backend::Software);
		let Err(err) = super::Decoder::new(&catalog, &config) else {
			panic!("software AV1 decode unexpectedly opened");
		};
		assert!(matches!(err, crate::Error::UnsupportedCodec(_)), "{err:?}");
	}

	#[test]
	fn av1_rejects_unsupported_catalog_shape() {
		let av1 = hang::catalog::AV1 {
			bit_depth: 10,
			..hang::catalog::AV1::default()
		};
		let catalog = hang::catalog::VideoConfig::new(av1);
		assert!(super::Decoder::candidates(&catalog).is_empty());
		let config = decode_config(super::Backend::Auto);
		let Err(err) = super::Decoder::new(&catalog, &config) else {
			panic!("10-bit AV1 decode unexpectedly opened");
		};
		assert!(matches!(err, crate::Error::UnsupportedCodec(_)));
	}

	#[cfg(all(apple, feature = "openh264"))]
	#[test]
	fn videotoolbox_round_trip() {
		let decoder = backend::open(
			&Codec::H264.into(),
			&decode_config(super::Backend::Named("videotoolbox".into())),
		)
		.expect("videotoolbox decoder");
		round_trip(h264_software_encoder(gray_size()), decoder, "videotoolbox");
	}

	/// With the OpenH264 encoder compiled in beside VideoToolbox, automatic
	/// selection opens VideoToolbox to encode and to decode. rs/moq-android-test
	/// checks the same of MediaCodec on a device.
	#[cfg(all(feature = "openh264", apple))]
	#[test]
	fn auto_prefers_hardware_over_openh264() {
		let hardware = "videotoolbox";
		// The fallback opens here, so passing it over below is selection's choice.
		assert_eq!(h264_software_encoder(gray_size()).name(), "openh264");

		let size = gray_size();
		let encoder = Encoder::new(&EncodeConfig::new(
			size.width,
			size.height,
			crate::FrameRate::new(30, 1).unwrap(),
		))
		.expect("an automatic encoder");
		assert_eq!(encoder.name(), hardware);
		let decoder = backend::open(&Codec::H264.into(), &super::Config::new()).expect("an automatic decoder");
		round_trip(encoder, decoder, hardware);
	}

	/// Encode `count` gray frames and decode them, returning the decoded pictures.
	/// The shared setup for the residency and re-encode tests below.
	#[cfg(all(apple, feature = "openh264"))]
	fn decode_gray(count: u64) -> Vec<Frame> {
		let mut encoder = h264_software_encoder(gray_size());
		let mut decoder = backend::open(
			&Codec::H264.into(),
			&decode_config(super::Backend::Named("videotoolbox".into())),
		)
		.expect("videotoolbox decoder");

		let mut decoded = Vec::new();
		for i in 0..count {
			let keyframe = i == 0;
			if keyframe {
				encoder.cut().unwrap();
			}
			for encoded in encoder.encode_all(&gray_frame(i)).unwrap() {
				decoded.extend(
					decoder
						.decode_all(encoded.payload, encoded.timestamp, keyframe)
						.unwrap(),
				);
			}
		}

		assert!(!decoded.is_empty(), "decoder produced no frames");
		decoded
	}

	/// VideoToolbox hands back its `CVPixelBuffer` rather than packing to I420 in
	/// the output callback, which is what leaves a render or re-encode path free of
	/// a CPU round trip. `round_trip` above only checks the pixels, so it passes
	/// either way: this is the test that pins the frame's residency.
	#[cfg(all(apple, feature = "openh264"))]
	#[test]
	fn videotoolbox_decode_stays_gpu_resident() {
		for out in &decode_gray(3) {
			assert!(
				matches!(out.surface, Surface::PixelBuffer(_)),
				"VideoToolbox decode downloaded to the CPU instead of keeping its surface"
			);
		}
	}

	/// The multi-rung transcode path stays on hardware through decode, resize, and
	/// encode. The residency assertion catches a CPU fallback even when the pixels
	/// and dimensions still look right.
	#[cfg(all(apple, feature = "openh264"))]
	#[test]
	fn videotoolbox_resized_surface_reencodes_in_place() {
		let decoded = decode_gray(3);
		let resized: Vec<_> = decoded
			.iter()
			.map(|frame| {
				frame
					.resize(crate::Size::new(160, 120), &crate::resize::Config::default())
					.unwrap()
			})
			.collect();
		for frame in &resized {
			assert_eq!(frame.size(), crate::Size::new(160, 120));
			assert!(
				matches!(frame.surface, Surface::PixelBuffer(_)),
				"VideoToolbox resize downloaded to the CPU"
			);
		}

		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Named("videotoolbox".into()),
			..EncodeConfig::new(160, 120, crate::FrameRate::new(30, 1).unwrap())
		});
		let Ok(mut encoder) = encoder else {
			eprintln!("skipping: no VideoToolbox H.264 hardware encoder available");
			return;
		};

		let mut packets = 0;
		for (i, out) in resized.iter().enumerate() {
			if i == 0 {
				encoder.cut().unwrap();
			}
			packets += encoder.encode_all(out).unwrap().len();
		}
		packets += encoder.flush_all().unwrap().len();

		assert!(packets > 0, "re-encoding decoded surfaces produced no packets");
	}

	/// H.265 has no software path, so the HEVC round-trip rides VideoToolbox on
	/// both ends: hardware HEVC encode emitting hev1 (inline VPS/SPS/PPS) and
	/// hardware HEVC decode. Skips cleanly on a Mac without HEVC hardware (older
	/// Intel models predating the HEVC encoder).
	#[cfg(apple)]
	#[test]
	fn videotoolbox_hevc_round_trip() {
		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Named("videotoolbox".into()),
			codec: crate::encode::Codec::H265,
			..EncodeConfig::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		});
		let Ok(encoder) = encoder else {
			eprintln!("skipping: no VideoToolbox H.265 hardware encoder available");
			return;
		};
		let decoder = backend::open(
			&Codec::H265.into(),
			&decode_config(super::Backend::Named("videotoolbox".into())),
		)
		.expect("videotoolbox H.265 decoder");
		round_trip(encoder, decoder, "videotoolbox");
	}

	/// VideoToolbox's own encoder writes an H.264 SPS without a reorder depth,
	/// which infers the whole decoded picture buffer, so it is the catalog's
	/// declared depth of 0 that lets the VideoToolbox decoder return each picture
	/// from the call that fed it, holding none back.
	#[cfg(apple)]
	#[test]
	fn videotoolbox_streams_come_out_as_they_decode() {
		for (encode, decode) in [
			(crate::encode::Codec::H264, Codec::H264),
			(crate::encode::Codec::H265, Codec::H265),
		] {
			let encoder = Encoder::new(&EncodeConfig {
				backend: EncodeBackend::Named("videotoolbox".into()),
				codec: encode,
				..EncodeConfig::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
			});
			// Intel models predating the HEVC encoder have none.
			let Ok(mut encoder) = encoder else {
				assert_eq!(decode, Codec::H265, "no VideoToolbox H.264 encoder");
				eprintln!("skipping: no VideoToolbox H.265 hardware encoder available");
				continue;
			};
			// What the catalog declares for a stream whose SPS has no depth.
			let reorder = encoder.applied().reorder(None);
			assert_eq!(reorder, Some(0), "the encoder declared no reorder depth");
			let stream = backend::Stream {
				reorder,
				..decode.into()
			};
			let mut decoder = backend::open(&stream, &decode_config(super::Backend::Named("videotoolbox".into())))
				.expect("videotoolbox decoder");
			encoder.cut().unwrap();
			for i in 0..10u64 {
				for encoded in encoder.encode_all(&gray_frame(i)).unwrap() {
					let timestamp = encoded.timestamp;
					let decoded = decoder
						.decode_all(encoded.payload, timestamp, encoded.keyframe)
						.unwrap();
					assert_eq!(
						decoded.iter().map(|frame| frame.timestamp).collect::<Vec<_>>(),
						[timestamp],
						"{decode:?} picture {i} was held back"
					);
				}
			}
		}
	}

	#[cfg(all(target_os = "linux", feature = "vaapi"))]
	mod vaapi_gpu;

	#[cfg(all(target_os = "windows", feature = "openh264"))]
	#[test]
	fn mediafoundation_round_trip() {
		// Requires a hardware decoder MFT (GPU). Skip on machines without one
		// rather than fail: CI runners are often headless.
		let Ok(decoder) = backend::open(
			&Codec::H264.into(),
			&decode_config(super::Backend::Named("mediafoundation".into())),
		) else {
			eprintln!("skipping: no Media Foundation H.264 hardware decoder available");
			return;
		};
		round_trip(h264_software_encoder(gray_size()), decoder, "mediafoundation");
	}

	/// A distinct RGB level per frame index, so a caller holding several decoded
	/// pictures at once can tell them apart. Spaced far enough apart that lossy
	/// coding can't blur two of them together, which caps how long a stream this
	/// builds.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	fn level(index: u64) -> u8 {
		u8::try_from(0x20 + index * 0x10).expect("test stream is short enough to keep its levels distinct")
	}

	/// The limited-range BT.601 luma a flat [`level`] frame decodes to.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	fn expected_luma(level: u8) -> u32 {
		16 + (219 * level as u32) / 255
	}

	/// Decode `count` frames of a `size` [`level`] stream through the Media
	/// Foundation hardware decoder, holding every picture rather than consuming it
	/// as it arrives. `None` when this machine has no hardware decoder.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	fn decode_levels(count: u64, size: crate::Size) -> Option<(Vec<Frame>, Box<dyn backend::Backend>)> {
		let mut encoder = h264_software_encoder(size);
		let decoder = backend::open(
			&Codec::H264.into(),
			&decode_config(super::Backend::Named("mediafoundation".into())),
		);
		let Ok(mut decoder) = decoder else {
			eprintln!("skipping: no Media Foundation H.264 hardware decoder available");
			return None;
		};

		let mut decoded = Vec::new();
		for i in 0..count {
			let keyframe = i == 0;
			if keyframe {
				encoder.cut().unwrap();
			}
			for encoded in encoder.encode_all(&flat_frame(i, level(i), size)).unwrap() {
				decoded.extend(
					decoder
						.decode_all(encoded.payload, encoded.timestamp, keyframe)
						.unwrap(),
				);
			}
		}

		assert!(!decoded.is_empty(), "decoder produced no frames");
		// The decoder goes back to the caller rather than being dropped here: its
		// `ComGuard` tears Media Foundation down for the whole thread, and a test
		// that keeps working with the frames afterwards would be doing so in a
		// process no application resembles.
		Some((decoded, decoder))
	}

	/// Every plane of a decoded flat frame: its average luma, and its average U and
	/// V, which stay neutral because the source is gray. Chroma is the half that
	/// catches a bad plane split, since the UV plane sits after the *texture's* luma
	/// rows rather than the frame's.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	fn plane_averages(frame: &Frame) -> (u32, u32, u32) {
		let i420 = frame.surface.to_i420().unwrap();
		let average = |plane: &[u8]| plane.iter().map(|&b| b as u32).sum::<u32>() / plane.len() as u32;
		(average(i420.y()), average(i420.u()), average(i420.v()))
	}

	/// A decoded frame comes back as a GPU texture rather than downloaded pixels,
	/// which is what leaves a render or re-encode path free of a CPU round trip.
	/// `round_trip` above only checks the pixels, so it passes either way: this is
	/// the test that pins the frame's residency.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	#[test]
	fn mediafoundation_decode_stays_gpu_resident() {
		let Some((decoded, _decoder)) = decode_levels(3, gray_size()) else {
			return;
		};
		for out in &decoded {
			assert!(
				matches!(out.surface, Surface::Texture(_)),
				"Media Foundation decode downloaded to the CPU instead of keeping its picture on the GPU"
			);
		}
	}

	/// Held frames keep their own pixels. The decoder decodes into a short array of
	/// picture buffers and recycles a slice as soon as its sample is released, so
	/// handing that slice out as the frame would let later pictures overwrite
	/// frames a consumer is still holding: the decoder's texture has to be copied
	/// into one of ours on the way out.
	///
	/// A distinct level per frame is what makes that visible; a fixed test picture
	/// looks identical either way.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	#[test]
	fn mediafoundation_held_frames_keep_their_pixels() {
		// More frames than the decoder's pool has slices (8 on the hardware this
		// was written against, one per picture), so it has to recycle the slices
		// the earliest frames came out of.
		let Some((decoded, _decoder)) = decode_levels(12, gray_size()) else {
			return;
		};

		for (i, out) in decoded.iter().enumerate() {
			let (luma, _, _) = plane_averages(out);
			let want = expected_luma(level(i as u64));
			// Half the gap between adjacent levels, so a frame showing a neighbour's
			// picture fails rather than squeaking through.
			assert!(
				luma.abs_diff(want) <= 6,
				"frame {i} decoded to luma {luma}, expected about {want}: the decoder recycled its picture buffer"
			);
		}
	}

	/// A height that isn't a whole number of macroblocks is coded padded (180 rows
	/// become 192), and the frame has to be the picture rather than the padding.
	///
	/// Chroma is the assertion that bites: the interleaved UV plane starts after
	/// the *texture's* luma rows, so reading a padded texture as if it were the
	/// frame lands in the last luma rows and colors the picture with them.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	#[test]
	fn mediafoundation_decode_crops_coded_padding() {
		let size = crate::Size::new(320, 180);
		let Some((decoded, _decoder)) = decode_levels(3, size) else {
			return;
		};

		for (i, out) in decoded.iter().enumerate() {
			assert_eq!(out.size(), size, "frame {i} came back at the coded size");
			let (luma, u, v) = plane_averages(out);
			assert!(
				luma.abs_diff(expected_luma(level(i as u64))) <= 6,
				"frame {i} luma {luma} is not its own picture"
			);
			// Gray in, so both chroma planes stay neutral.
			assert!(
				u.abs_diff(128) <= 4 && v.abs_diff(128) <= 4,
				"frame {i} chroma ({u}, {v}) is not neutral: the plane split read into the padding"
			);
		}
	}

	/// The transcode path stays on hardware from decode through re-encode: the
	/// hardware encoder MFT takes the decoded texture on the same Direct3D11
	/// device, no download and no upload. The residency assertion catches a CPU
	/// fallback even when the pixels and dimensions still look right.
	///
	/// Decoding what comes back is the other half, and the one that pins the blit:
	/// the encoder reads the texture on its own timeline, so a copy that never
	/// landed still produces packets, just of the wrong picture.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	#[test]
	fn mediafoundation_decoded_texture_reencodes_in_place() {
		let size = gray_size();
		let Some((decoded, _decoder)) = decode_levels(3, size) else {
			return;
		};
		for out in &decoded {
			assert!(
				matches!(out.surface, Surface::Texture(_)),
				"Media Foundation decode downloaded to the CPU"
			);
		}

		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Named("mediafoundation".into()),
			..EncodeConfig::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap())
		});
		let Ok(mut encoder) = encoder else {
			eprintln!("skipping: no Media Foundation H.264 hardware encoder available");
			return;
		};

		let mut reencoded = Vec::new();
		for (i, out) in decoded.iter().enumerate() {
			if i == 0 {
				encoder.cut().unwrap();
			}
			reencoded.extend(encoder.encode_all(out).unwrap());
		}
		reencoded.extend(encoder.flush_all().unwrap());
		assert!(
			!reencoded.is_empty(),
			"re-encoding decoded textures produced no packets"
		);

		// Back to pixels through the software decoder, so this leans on nothing the
		// hardware path just did.
		let mut decoder =
			backend::open(&Codec::H264.into(), &decode_config(super::Backend::Software)).expect("software decoder");
		let mut out = Vec::new();
		for (i, encoded) in reencoded.iter().enumerate() {
			out.extend(
				decoder
					.decode_all(encoded.payload.clone(), encoded.timestamp, i == 0)
					.unwrap(),
			);
		}

		// Every frame, not merely some: a hardware encoder holding its tail back is
		// what this file's flush exists to stop, and a per-frame check alone cannot
		// see a stream that came back one short.
		assert_eq!(out.len(), decoded.len(), "the re-encoded stream lost frames");
		for (i, frame) in out.iter().enumerate() {
			assert_eq!(frame.size(), size, "re-encoded frame {i} changed size");
			let (luma, _, _) = plane_averages(frame);
			let want = expected_luma(level(i as u64));
			assert!(
				luma.abs_diff(want) <= 6,
				"re-encoded frame {i} came back as luma {luma}, expected about {want}"
			);
		}
	}

	/// The multi-rung transcode path stays on hardware through decode, resize, and
	/// encode: the Direct3D11 video processor scales the decoded texture on its own
	/// device and the encoder MFT reads the result in place. The residency
	/// assertion catches a CPU fallback even when the pixels and dimensions still
	/// look right, which is what a ladder pays for once per rung.
	#[cfg(all(target_os = "windows", feature = "openh264"))]
	#[test]
	#[ignore = "explicit live-DXVA GPU probe; VideoProcessorBlt can hang on affected drivers"]
	fn mediafoundation_resized_texture_reencodes_in_place() {
		let target = crate::Size::new(160, 120);
		let resize = crate::resize::Config::default();
		let Some((decoded, _decoder)) = decode_levels(3, gray_size()) else {
			return;
		};
		let Some(device) = decoded.iter().find_map(|frame| match &frame.surface {
			Surface::Texture(texture) => Some(&texture.device),
			_ => None,
		}) else {
			panic!("Media Foundation decode did not return a Direct3D11 texture");
		};
		if !crate::frame::d3d11::supports_nv12_render_target(device) {
			eprintln!("skipping: driver cannot render to NV12");
			return;
		}
		let resized: Vec<_> = decoded
			.iter()
			.map(|frame| frame.resize(target, &resize).unwrap())
			.collect();
		for frame in &resized {
			assert_eq!(frame.size(), target);
			assert!(
				matches!(frame.surface, Surface::Texture(_)),
				"Direct3D11 resize downloaded to the CPU"
			);
		}

		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Named("mediafoundation".into()),
			..EncodeConfig::new(target.width, target.height, crate::FrameRate::new(30, 1).unwrap())
		});
		let Ok(mut encoder) = encoder else {
			eprintln!("skipping: no Media Foundation H.264 hardware encoder available");
			return;
		};

		let mut packets = 0;
		for (i, out) in resized.iter().enumerate() {
			if i == 0 {
				encoder.cut().unwrap();
			}
			packets += encoder.encode_all(out).unwrap().len();
		}
		packets += encoder.flush_all().unwrap().len();

		assert!(packets > 0, "re-encoding resized textures produced no packets");
	}

	/// H.265 has no software encoder or decoder, so the HEVC round-trip rides the
	/// Media Foundation hardware path on both ends: NVENC/QSV/AMF encode through an
	/// HEVC encoder MFT, DXVA decode through an HEVC decoder MFT. Skips cleanly when
	/// either is absent (no GPU, or no HEVC Video Extensions installed).
	#[cfg(target_os = "windows")]
	#[test]
	fn mediafoundation_hevc_round_trip() {
		let encoder = Encoder::new(&EncodeConfig {
			backend: EncodeBackend::Named("mediafoundation".into()),
			codec: crate::encode::Codec::H265,
			..EncodeConfig::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
		});
		let Ok(encoder) = encoder else {
			eprintln!("skipping: no Media Foundation H.265 hardware encoder available");
			return;
		};
		let Ok(decoder) = backend::open(
			&Codec::H265.into(),
			&decode_config(super::Backend::Named("mediafoundation".into())),
		) else {
			eprintln!("skipping: no Media Foundation H.265 hardware decoder available");
			return;
		};
		round_trip(encoder, decoder, "mediafoundation");
	}
}
