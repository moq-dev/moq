//! WebVTT in ISOBMFF (ISO/IEC 14496-30): a text rendition's cues as `wvtt` samples.
//!
//! A `wvtt` track's samples tile its timeline without overlapping: each spans a run of time over
//! which the same cues show, holding one `vttc` box per cue, and a run with no cue is a sample
//! holding an empty `vtte` box.

use bytes::{BufMut, Bytes, BytesMut};
use hang::catalog::{TextConfig, TextFormat};
use moq_net::{Timescale, Timestamp};

use crate::container::Frame;
use crate::container::text::{self, Cue, Decoder};

/// The media timescale of a `wvtt` track: WebVTT's millisecond precision.
pub(super) const TIMESCALE: Timescale = Timescale::MILLI;

/// Whether a rendition in `format` is written as a `wvtt` track. TTML would lose its styling as
/// WebVTT, so it is left out.
pub(super) fn supports(format: &TextFormat) -> bool {
	matches!(format, TextFormat::Vtt | TextFormat::Utf8 | TextFormat::Transcript)
}

/// The `trak` declaring a text rendition as a `wvtt` track.
pub(super) fn trak(track_id: u32, config: &TextConfig) -> mp4_atom::Trak {
	let entry = mp4_atom::Wvtt {
		plaintext: mp4_atom::PlainText {
			data_reference_index: 1,
		},
		config: mp4_atom::VttC {
			config: "WEBVTT".to_string(),
		},
		label: None,
		btrt: None,
	};
	mp4_atom::Trak {
		tkhd: mp4_atom::Tkhd {
			track_id,
			enabled: true,
			in_movie: true,
			duration: super::UNKNOWN_DURATION,
			..Default::default()
		},
		mdia: mp4_atom::Mdia {
			elng: None,
			mdhd: mp4_atom::Mdhd {
				timescale: TIMESCALE.as_u64() as u32,
				language: crate::container::lang::terminology(config.lang.as_deref()),
				..Default::default()
			},
			hdlr: mp4_atom::Hdlr {
				handler: mp4_atom::FourCC::new(b"text"),
				name: config.label.clone().unwrap_or_default(),
			},
			minf: mp4_atom::Minf {
				nmhd: Some(mp4_atom::Nmhd {}),
				dinf: mp4_atom::Dinf {
					dref: mp4_atom::Dref {
						entries: vec![mp4_atom::DrefEntry::Url(mp4_atom::Url::default())],
					},
				},
				stbl: mp4_atom::Stbl {
					stco: Some(mp4_atom::Stco::default()),
					stsd: mp4_atom::Stsd {
						codecs: vec![entry.into()],
					},
					..Default::default()
				},
				..Default::default()
			},
		},
		..Default::default()
	}
}

/// Turns a text rendition's frames into `wvtt` samples, each a [`Frame`] lasting until the next.
pub(super) struct Writer {
	format: TextFormat,
	decoder: Decoder,
	splitter: Splitter,
}

impl Writer {
	pub fn new(config: &TextConfig) -> crate::Result<Self> {
		Ok(Self {
			format: config.format.clone(),
			decoder: Decoder::of(config)?,
			splitter: Splitter::default(),
		})
	}

	/// Decode the rendition's frames as `config` says from now on. Both write the same sample entry.
	pub fn reformat(&mut self, config: &TextConfig) -> crate::Result<()> {
		if config.format != self.format {
			self.decoder = Decoder::of(config)?;
			self.format = config.format.clone();
		}
		self.decoder.reclip(config);
		Ok(())
	}

	/// Decode the rendition's next frame.
	pub fn decode(&mut self, frame: &Frame) -> crate::Result<()> {
		for cue in self.decoder.decode(frame)? {
			self.push(cue)?;
		}
		Ok(())
	}

	pub fn group_end(&mut self, end: Option<std::time::Duration>) -> crate::Result<()> {
		self.decoder.group_end(end.map(Timestamp::try_from).transpose()?)?;
		Ok(())
	}

	pub fn cut(&mut self) -> crate::Result<()> {
		let cue = self.decoder.cut();
		cue.map_or(Ok(()), |cue| self.push(cue))
	}

	pub fn end(&mut self, end: Timestamp) -> crate::Result<()> {
		let cue = self.decoder.end(end)?;
		cue.map_or(Ok(()), |cue| self.push(cue))
	}

	/// The latest group on a sparse track can predate a live join by hours.
	/// Keep the part still showing, without writing a gap before the first cue.
	pub fn start_at(&mut self, start: std::time::Duration) {
		if self.splitter.cursor.is_some() || self.splitter.floor.is_some() {
			return;
		}
		let start = start.as_millis().try_into().unwrap_or(u64::MAX);
		self.splitter.floor = Some(start);
		self.splitter.cues.retain_mut(|timed| {
			timed.start = timed.start.max(start);
			if timed.end <= timed.start {
				self.splitter.bytes -= timed.bytes();
				return false;
			}
			true
		});
	}

	/// The catalog stopped listing this source. No part of its cues after
	/// that instant should displace captions from the replacement.
	pub fn truncate(&mut self, at: std::time::Duration) {
		let Ok(end) = u64::try_from(at.as_millis()) else {
			return;
		};
		self.splitter.cues.retain_mut(|timed| {
			timed.end = timed.end.min(end);
			if timed.end <= timed.start.max(self.splitter.cursor.unwrap_or_default()) {
				self.splitter.bytes -= timed.bytes();
				return false;
			}
			true
		});
	}

	/// The next sample once no cue can still change it, or with `finished`, whatever the cues
	/// decoded so far reach.
	pub fn next(&mut self, finished: bool, until: Option<std::time::Duration>) -> crate::Result<Option<Frame>> {
		if finished {
			self.cut()?;
		}
		// A bare marker can settle a cue past a known catalog boundary
		// even before the source finishes.
		if let Some(at) = until {
			self.truncate(at);
		}
		let sample = if finished {
			self.splitter.drain()?
		} else {
			let Some(settled) = self.decoder.settled() else {
				return Ok(None);
			};
			self.splitter.next(super::timestamp_ticks(settled, TIMESCALE)?)?
		};
		let Some(sample) = sample else {
			return Ok(None);
		};
		// A trun duration is a u32. Refuse a longer run on this track
		// before it could fail the shared fragment encoder.
		let duration = Timestamp::new(sample.end - sample.start, TIMESCALE)?;
		super::trun_duration(duration, TIMESCALE)?;
		Ok(Some(Frame {
			timestamp: Timestamp::new(sample.start, TIMESCALE)?,
			decode: None,
			duration: Some(duration),
			payload: payload(&sample)?,
			keyframe: true,
		}))
	}

	/// Discard a refused sample and all remaining cues, keeping the written cursor.
	pub fn clear(&mut self) {
		self.splitter.cues.clear();
		self.splitter.bytes = 0;
	}

	/// Whether cues decoded so far still have samples to write.
	pub fn holds(&self) -> bool {
		!self.splitter.cues.is_empty()
	}

	fn push(&mut self, cue: Cue) -> crate::Result<()> {
		// A cue whose inline timestamps don't parse can't be clipped into its samples, so it is
		// refused here, which ends only this track, rather than failing the export when written.
		if text::has_timestamp(&cue.text)
			&& let Err(err) = text::clip(&cue.text, Timestamp::ZERO..Timestamp::ZERO)
		{
			tracing::warn!(%err, "discarding a cue with an invalid inline timestamp");
			return Ok(());
		}
		let start = super::timestamp_ticks(cue.start, TIMESCALE)?;
		let end = super::timestamp_ticks(cue.end, TIMESCALE)?;
		if !self.splitter.push(start, end, cue) {
			return Err(super::Error::InvalidSubtitle("more unsettled WebVTT cues than a track holds").into());
		}
		Ok(())
	}
}

/// A `wvtt` sample: the cues showing from `start` until `end`, in ticks, in start order.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Sample {
	pub start: u64,
	pub end: u64,
	pub cues: Vec<Cue>,
}

/// The bytes of cues a track holds before they are written, one track's share of
/// [`MAX_HELD_BYTES`](super::MAX_HELD_BYTES). It also bounds a sample, which repeats every cue
/// showing over it, so overlapping cues cost at most this per sample.
const MAX_CUE_BYTES: usize = super::MAX_HELD_BYTES / super::MAX_TRACKS;

/// Five box headers (vttc, payl, iden, sttg, ctim) and a timestamp.
/// Even a u64 millisecond count has at most 13 digits of hours.
const CUE_OVERHEAD: usize = 5 * 8 + 13 + ":mm:ss.mmm".len();

/// Splits timed cues into contiguous, non-overlapping samples, each a run of time over which
/// the same cues show.
///
/// The first sample starts with the first cue. A run with no cue is a sample of its own, written
/// once the cue ending it is known, so the samples never run ahead of the cues.
#[derive(Default)]
pub(super) struct Splitter {
	/// Where the next sample starts: the end of the last one.
	cursor: Option<u64>,
	floor: Option<u64>,
	/// Cues still showing at or after `cursor`, in start order.
	cues: Vec<Timed>,
	/// The bytes `cues` cost, held within [`MAX_CUE_BYTES`].
	bytes: usize,
}

struct Timed {
	start: u64,
	end: u64,
	cue: Cue,
	// One cue can occupy at most a track's share per sample. Even across
	// successive batches of overlaps, allow at most one export budget of copies.
	remaining: usize,
}

const MAX_COPIES: usize = super::MAX_HELD_BYTES / MAX_CUE_BYTES;

impl Timed {
	fn bytes(&self) -> usize {
		self.cue.id.len() + self.cue.settings.len() + self.cue.text.len() + CUE_OVERHEAD
	}
}

impl Splitter {
	/// Add a cue showing from `start` until `end`. What falls before the last sample written is
	/// dropped: it can no longer show. Refuses a cue past [`MAX_CUE_BYTES`] of those held.
	pub fn push(&mut self, start: u64, end: u64, cue: Cue) -> bool {
		let start = start.max(self.cursor.or(self.floor).unwrap_or_default());
		if end <= start {
			return true;
		}
		let timed = Timed {
			start,
			end,
			cue,
			remaining: MAX_COPIES,
		};
		let bytes = self.bytes + timed.bytes();
		if bytes > MAX_CUE_BYTES {
			return false;
		}
		self.bytes = bytes;
		let at = self.cues.partition_point(|timed| timed.start <= start);
		self.cues.insert(at, timed);
		true
	}

	/// The next sample, if it ends by `settled`: no cue added later starts before then.
	pub fn next(&mut self, settled: u64) -> crate::Result<Option<Sample>> {
		self.take(Some(settled))
	}

	/// The next sample the cues added so far reach, as when no more will be added.
	pub fn drain(&mut self) -> crate::Result<Option<Sample>> {
		self.take(None)
	}

	fn take(&mut self, settled: Option<u64>) -> crate::Result<Option<Sample>> {
		let Some(first) = self.cues.first() else {
			return Ok(None);
		};
		let start = self.cursor.unwrap_or(first.start);
		// Every cue held ends past `start`, so the sample lasts.
		let end = self
			.cues
			.iter()
			.map(|timed| if timed.start > start { timed.start } else { timed.end })
			.min()
			.expect("a first cue");
		if settled.is_some_and(|settled| end > settled) {
			return Ok(None);
		}
		for timed in self.cues.iter_mut().take_while(|timed| timed.start <= start) {
			timed.remaining = timed.remaining.saturating_sub(1);
		}
		let cues = self
			.cues
			.iter()
			.filter(|timed| timed.start <= start)
			.map(|timed| timed.cue.clone())
			.collect();
		let bytes = &mut self.bytes;
		self.cues.retain(|timed| {
			let keep = timed.end > end && timed.remaining > 0;
			if !keep {
				*bytes -= timed.bytes();
			}
			keep
		});
		self.cursor = Some(end);
		Ok(Some(Sample { start, end, cues }))
	}
}

/// A sample's body: a `vttc` box per cue, or an empty `vtte` box when none shows.
fn payload(sample: &Sample) -> crate::Result<Bytes> {
	let mut output = BytesMut::new();
	if sample.cues.is_empty() {
		put(&mut output, b"vtte", &[])?;
	}
	for cue in &sample.cues {
		let mut body = BytesMut::new();
		if !cue.id.is_empty() {
			put(&mut body, b"iden", cue.id.as_bytes())?;
		}
		// Inline timestamps are on the broadcast clock, which `ctim` anchors at the sample start. A
		// cue split across samples keeps in each only the transitions that happen during it.
		let start = Timestamp::new(sample.start, TIMESCALE)?;
		let text = match text::has_timestamp(&cue.text) {
			true => {
				text::clip(&cue.text, start..Timestamp::new(sample.end, TIMESCALE)?).map_err(text::Error::InvalidVtt)?
			}
			false => cue.text.clone(),
		};
		if text::has_timestamp(&text) {
			let now = text::stamp(start).map_err(text::Error::InvalidVtt)?;
			put(&mut body, b"ctim", now.as_bytes())?;
		}
		if !cue.settings.is_empty() {
			put(&mut body, b"sttg", cue.settings.as_bytes())?;
		}
		put(&mut body, b"payl", text.as_bytes())?;
		put(&mut output, b"vttc", &body)?;
	}
	Ok(output.freeze())
}

fn put(output: &mut BytesMut, kind: &[u8; 4], body: &[u8]) -> crate::Result<()> {
	let size = u32::try_from(body.len() + 8).map_err(|_| text::Error::Overflow)?;
	output.put_u32(size);
	output.put_slice(kind);
	output.put_slice(body);
	Ok(())
}

#[cfg(test)]
mod test;
