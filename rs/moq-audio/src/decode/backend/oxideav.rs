//! AC-3 and E-AC-3 through `oxideav-ac3`, the pure-Rust fallback for hosts
//! without a platform Dolby decoder.
//!
//! Each packet must be one presentation period: a syncframe opening the program,
//! optionally followed by whole syncframes that extend it or carry other programs
//! (an RTMP E-AC-3 payload), which are skipped. The MPEG-TS import already strips
//! them. Anything else, or a program syncframe whose CRC fails, is refused before
//! it reaches the decoder, so a damaged packet never changes codec state and every
//! accepted packet decodes to exactly one output. Each output is mixed from the
//! speakers its syncframe codes into the layout the catalog's channel count names.

use std::collections::VecDeque;
use std::panic::AssertUnwindSafe;

use hang::catalog::{AudioCodec, AudioConfig};
use oxideav_ac3::container::{SyncFrame, parse_sync_frame};
use oxideav_core::{CodecId, CodecParameters, Frame, Packet, SampleFormat, TimeBase};

use super::{Backend, Rejected, Submitted};
use crate::decode::Decoded;
use crate::layout::Speaker;
use crate::resample::Remix;
use crate::{Activity, Error, Layout};

#[cfg(test)]
mod test;

pub(super) const NAME: &str = "oxideav";

/// The catalog codecs this backend opens.
pub(super) fn supports(catalog: &AudioConfig) -> bool {
	matches!(catalog.codec, AudioCodec::Ac3 | AudioCodec::Ec3)
}

/// AC-3's rates (A/52 Table 5.6). E-AC-3 adds half of each (ETSI TS 102 366 Table E.1.3).
const RATES: [u32; 3] = [48_000, 44_100, 32_000];

pub(super) struct Oxideav {
	/// Asserted unwind safe: a panic leaves at worst a half-decoded period inside the
	/// decoder, which [`reset`](Backend::reset) discards along with the rest of its state.
	inner: AssertUnwindSafe<Box<dyn oxideav_core::Decoder>>,
	sample_rate: u32,
	layout: Layout,
	/// The speakers each accepted packet codes, oldest first, until its output emerges:
	/// E-AC-3 enhanced coupling may hold a period until the next one arrives.
	pending: VecDeque<&'static [Speaker]>,
	/// Outputs decoded but not yet received.
	ready: VecDeque<Decoded>,
}

impl Oxideav {
	/// The rate and layout the catalog declares: a Dolby rate, and at most the six
	/// channels of a 3/2 program with LFE, since dependent substreams are skipped.
	pub(super) fn configuration(catalog: &AudioConfig) -> Result<(u32, Layout), Error> {
		let reduced = match catalog.codec {
			AudioCodec::Ac3 => false,
			AudioCodec::Ec3 => true,
			_ => return Err(Error::Unsupported(format!("oxideav cannot decode {}", catalog.codec))),
		};
		if catalog.description.is_some() {
			return Err(Error::Unsupported(
				"oxideav decodes AC-3 and E-AC-3 syncframes, which need no description".into(),
			));
		}
		let rate = catalog.sample_rate;
		// Halving the full rate, not doubling the catalog's, so no publisher's rate overflows.
		if !RATES.iter().any(|&full| rate == full || (reduced && rate == full / 2)) {
			return Err(Error::Unsupported(format!("{} has no {rate} Hz rate", catalog.codec)));
		}
		if !(1..=6).contains(&catalog.channel_count) {
			return Err(Error::Unsupported(format!(
				"oxideav decodes up to 5.1, not {} channels",
				catalog.channel_count
			)));
		}
		Ok((rate, Layout::from_channels(catalog.channel_count)?))
	}

	pub(super) fn open(catalog: &AudioConfig) -> Result<Box<dyn Backend>, Error> {
		let (sample_rate, layout) = Self::configuration(catalog)?;
		Ok(Box::new(Self {
			inner: AssertUnwindSafe(Self::decoder()?),
			sample_rate,
			layout,
			pending: VecDeque::new(),
			ready: VecDeque::new(),
		}))
	}

	/// A fresh decoder of every channel the program carries, as interleaved `f32`.
	///
	/// Its CRC check is off because [`check`](Self::check) refuses a failing syncframe
	/// instead of letting the decoder conceal it.
	fn decoder() -> Result<Box<dyn oxideav_core::Decoder>, Error> {
		// The E-AC-3 decoder also takes an AC-3 frame, which an E-AC-3 stream may
		// carry as its independent substream.
		let mut params = CodecParameters::audio(CodecId::new(oxideav_ac3::CODEC_ID_STR_EAC3));
		params.sample_format = Some(SampleFormat::F32);
		let options = oxideav_ac3::decoder::Eac3DecoderOptions::new().with_crc_check(false);
		oxideav_ac3::decoder::make_eac3_decoder_with_options(&params, &options)
			.map_err(|err| Error::Codec(format!("oxideav: {err}")))
	}

	/// The program syncframe opening `packet` and the speakers it codes, or why the
	/// packet is not one intact presentation period at this track's rate.
	fn check(&self, packet: &[u8]) -> Result<(SyncFrame, &'static [Speaker]), Rejected> {
		let frame = parse_sync_frame(packet).ok_or_else(|| Rejected::decode("ac-3: no syncframe header"))?;
		if !frame.program_start {
			return Err(Rejected::decode(format!(
				"ac-3: substream {} of type {} does not open a program",
				frame.substreamid, frame.strmtyp
			)));
		}
		let mut rest = packet
			.get(frame.len..)
			.ok_or_else(|| Rejected::decode(format!("ac-3: a {}-byte packet truncates its syncframe", packet.len())))?;
		while !rest.is_empty() {
			match parse_sync_frame(rest) {
				Some(extra) if extra.program_start => {
					return Err(Rejected::decode("ac-3: a packet holds a second presentation period"));
				}
				Some(extra) if extra.len <= rest.len() => rest = &rest[extra.len..],
				_ => return Err(Rejected::decode("ac-3: trailing bytes after the syncframe")),
			}
		}
		if frame.sample_rate != self.sample_rate {
			return Err(Rejected::decode(format!(
				"ac-3: a {} Hz syncframe in a {} Hz track",
				frame.sample_rate, self.sample_rate
			)));
		}
		let crc = oxideav_ac3::decoder::verify_packet_crc(&packet[..frame.len])
			.map_err(|err| Rejected::decode(format!("ac-3: {err}")))?;
		if !crc.all_ok() {
			return Err(Rejected::decode("ac-3: syncframe CRC mismatch"));
		}
		Ok((frame, speakers(packet, frame.eac3)?))
	}

	/// The next period the decoder has ready, or `None` while it holds one for its
	/// look-ahead or has nothing left. It reports both through its error type.
	fn next_frame(&mut self) -> Result<Option<Frame>, oxideav_core::Error> {
		// scan:allow(error-branch, api): the decoder's need for more input
		match self.inner.receive_frame() {
			Ok(frame) => Ok(Some(frame)),
			Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => Ok(None),
			Err(err) => Err(err),
		}
	}

	/// Take every period the decoder has ready, mixed into the track's layout.
	fn drain(&mut self) -> Result<Submitted, Error> {
		loop {
			let next = self.next_frame();
			let speakers = match next {
				Ok(None) => return Ok(Ok(())),
				_ => self
					.pending
					.pop_front()
					.ok_or_else(|| Error::Codec("oxideav decoded a period it was never given".into()))?,
			};
			let frame = match next {
				Ok(Some(Frame::Audio(frame))) => frame,
				Ok(_) => return Err(Error::Codec("oxideav decoded a non-audio frame".into())),
				Err(err) => return Ok(Err(Rejected::decode(format!("ac-3: {err}")))),
			};
			let [data] = frame.data.as_slice() else {
				return Err(Error::Codec("oxideav decoded planar audio".into()));
			};
			let (words, tail) = data.as_chunks::<4>();
			if !tail.is_empty() || words.len() != frame.samples as usize * speakers.len() {
				return Err(Error::Codec(format!(
					"oxideav decoded {} bytes for {} frames of {} channels",
					data.len(),
					frame.samples,
					speakers.len()
				)));
			}
			let decoded: Vec<f32> = words.iter().map(|word| f32::from_le_bytes(*word)).collect();
			let samples = match self.layout.speakers() == Some(speakers) {
				true => decoded,
				false => Remix::from_speakers(speakers, self.layout)?.process(&decoded),
			};
			self.ready.push_back(Decoded {
				samples,
				activity: Activity::Active,
			});
		}
	}
}

impl Backend for Oxideav {
	fn decode(&mut self, packet: &[u8]) -> Result<Submitted, Error> {
		let (frame, speakers) = match self.check(packet) {
			Ok(checked) => checked,
			Err(rejected) => return Ok(Err(rejected)),
		};
		let program = Packet::new(
			0,
			TimeBase::new(1, i64::from(frame.sample_rate)),
			packet[..frame.len].to_vec(),
		);
		self.inner
			.send_packet(&program)
			.map_err(|err| Error::Codec(format!("oxideav: {err}")))?;
		self.pending.push_back(speakers);
		self.drain()
	}

	fn receive(&mut self) -> Result<Option<Decoded>, Error> {
		Ok(self.ready.pop_front())
	}

	/// Release a period held for its look-ahead, then start over, since the
	/// decoder takes no input after the end of the stream.
	fn flush(&mut self) -> Result<(), Error> {
		self.inner
			.flush()
			.map_err(|err| Error::Codec(format!("oxideav: {err}")))?;
		// A held period that fails to decode is that packet's loss alone, as in `decode`.
		if let Err(Rejected(err)) = self.drain()? {
			tracing::debug!(%err, "dropped the held AC-3 period at a flush");
		}
		self.pending.clear();
		self.inner
			.reset()
			.map_err(|err| Error::Codec(format!("oxideav: {err}")))
	}

	fn reset(&mut self) -> Result<(), Error> {
		self.pending.clear();
		self.ready.clear();
		self.inner
			.reset()
			.map_err(|err| Error::Codec(format!("oxideav: {err}")))
	}

	fn sample_rate(&self) -> u32 {
		self.sample_rate
	}

	fn layout(&self) -> Layout {
		self.layout
	}

	fn name(&self) -> &str {
		NAME
	}
}

/// The speakers a program syncframe codes, in the order `oxideav-ac3` emits them:
/// WAVE order for the full-bandwidth channels, and the LFE after them except in 3/2.
fn speakers(packet: &[u8], eac3: bool) -> Result<&'static [Speaker], Rejected> {
	use Speaker::*;

	let (acmod, lfeon) = match eac3 {
		// fscod(2) numblkscod(2) acmod(3) lfeon(1) fill byte 4 (ETSI TS 102 366 E.1.2.2).
		true => {
			let byte = packet[4];
			((byte >> 1) & 0b111, byte & 1 == 1)
		}
		// bsid(5) bsmod(3) then acmod(3) at byte 6, followed by the mix levels acmod
		// selects and lfeon, which lands no later than byte 6's last bit (A/52 5.4.2).
		false => {
			let byte = *packet
				.get(6)
				.ok_or_else(|| Rejected::decode("ac-3: syncframe too short for its BSI"))?;
			let acmod = byte >> 5;
			let mut bit = 3;
			if acmod & 1 == 1 && acmod != 1 {
				bit += 2; // cmixlev
			}
			if acmod & 0b100 != 0 {
				bit += 2; // surmixlev
			}
			if acmod == 2 {
				bit += 2; // dsurmod
			}
			(acmod, (byte >> (7 - bit)) & 1 == 1)
		}
	};
	Ok(match (acmod, lfeon) {
		(1, false) => &[FrontCenter],
		(1, true) => &[FrontCenter, Lfe],
		// acmod 0 is two independent mono programs (1+1), played side by side.
		(0 | 2, false) => &[FrontLeft, FrontRight],
		(0 | 2, true) => &[FrontLeft, FrontRight, Lfe],
		(3, false) => &[FrontLeft, FrontRight, FrontCenter],
		(3, true) => &[FrontLeft, FrontRight, FrontCenter, Lfe],
		// A single surround channel is back center.
		(4, false) => &[FrontLeft, FrontRight, BackCenter],
		(4, true) => &[FrontLeft, FrontRight, BackCenter, Lfe],
		(5, false) => &[FrontLeft, FrontRight, FrontCenter, BackCenter],
		(5, true) => &[FrontLeft, FrontRight, FrontCenter, BackCenter, Lfe],
		(6, false) => &[FrontLeft, FrontRight, BackLeft, BackRight],
		(6, true) => &[FrontLeft, FrontRight, BackLeft, BackRight, Lfe],
		(7, false) => &[FrontLeft, FrontRight, FrontCenter, SideLeft, SideRight],
		(7, true) => &[FrontLeft, FrontRight, FrontCenter, Lfe, SideLeft, SideRight],
		_ => unreachable!("acmod is three bits"),
	})
}
