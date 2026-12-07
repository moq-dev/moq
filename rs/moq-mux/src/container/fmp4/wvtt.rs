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
			mdhd: mp4_atom::Mdhd {
				timescale: TIMESCALE.as_u64() as u32,
				language: crate::container::language::iso639(config.lang.as_deref()),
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
	pub fn new(format: &TextFormat) -> crate::Result<Self> {
		Ok(Self {
			format: format.clone(),
			decoder: Decoder::new(format)?,
			splitter: Splitter::default(),
		})
	}

	/// Decode the rendition's frames as `format` from now on. Both write the same sample entry.
	pub fn reformat(&mut self, format: &TextFormat) -> crate::Result<()> {
		if *format != self.format {
			self.decoder = Decoder::new(format)?;
			self.format = format.clone();
		}
		Ok(())
	}

	/// Decode the rendition's next frame.
	pub fn decode(&mut self, frame: &Frame) -> crate::Result<()> {
		for cue in self.decoder.decode(frame)? {
			self.push(cue)?;
		}
		Ok(())
	}

	/// The group being read ended or was cut.
	pub fn group_end(&mut self) {
		self.decoder.group_end();
	}

	/// The publisher declared that its media stops at `end`.
	pub fn end(&mut self, end: Timestamp) -> crate::Result<()> {
		match self.decoder.end(end) {
			Some(cue) => self.push(cue),
			None => Ok(()),
		}
	}

	/// The next sample once no cue can still change it, or with `finished`, whatever the cues
	/// decoded so far reach.
	pub fn next(&mut self, finished: bool) -> crate::Result<Option<Frame>> {
		let sample = if finished {
			self.splitter.drain()
		} else {
			let Some(settled) = self.decoder.settled() else {
				return Ok(None);
			};
			self.splitter.next(super::timestamp_ticks(settled, TIMESCALE)?)
		};
		let Some(sample) = sample else {
			return Ok(None);
		};
		Ok(Some(Frame {
			timestamp: Timestamp::new(sample.start, TIMESCALE)?,
			decode: None,
			duration: Some(Timestamp::new(sample.end - sample.start, TIMESCALE)?),
			payload: payload(&sample)?,
			keyframe: true,
		}))
	}

	/// Whether cues decoded so far still have samples to write.
	pub fn holds(&self) -> bool {
		!self.splitter.cues.is_empty()
	}

	fn push(&mut self, cue: Cue) -> crate::Result<()> {
		// A cue whose inline timestamps don't parse can't be clipped into its samples, so it is
		// refused here, which ends only this track, rather than failing the export when written.
		if text::has_timestamp(&cue.text) {
			text::clip(&cue.text, Timestamp::ZERO..Timestamp::ZERO).map_err(text::Error::InvalidVtt)?;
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

/// What a cue costs beyond its strings: its `vttc`, `payl`, `iden`, and `sttg` box headers.
const CUE_OVERHEAD: usize = 32;

/// Splits timed cues into contiguous, non-overlapping samples, each a run of time over which
/// the same cues show.
///
/// The first sample starts with the first cue. A run with no cue is a sample of its own, written
/// once the cue ending it is known, so the samples never run ahead of the cues.
#[derive(Default)]
pub(super) struct Splitter {
	/// Where the next sample starts: the end of the last one.
	cursor: Option<u64>,
	/// Cues still showing at or after `cursor`, in start order.
	cues: Vec<Timed>,
	/// The bytes `cues` cost, held within [`MAX_CUE_BYTES`].
	bytes: usize,
}

struct Timed {
	start: u64,
	end: u64,
	cue: Cue,
}

impl Timed {
	fn bytes(&self) -> usize {
		self.cue.id.len() + self.cue.settings.len() + self.cue.text.len() + CUE_OVERHEAD
	}
}

impl Splitter {
	/// Add a cue showing from `start` until `end`. What falls before the last sample written is
	/// dropped: it can no longer show. Refuses a cue past [`MAX_CUE_BYTES`] of those held.
	pub fn push(&mut self, start: u64, end: u64, cue: Cue) -> bool {
		let start = self.cursor.map_or(start, |cursor| start.max(cursor));
		if end <= start {
			return true;
		}
		let timed = Timed { start, end, cue };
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
	pub fn next(&mut self, settled: u64) -> Option<Sample> {
		self.take(Some(settled))
	}

	/// The next sample the cues added so far reach, as when no more will be added.
	pub fn drain(&mut self) -> Option<Sample> {
		self.take(None)
	}

	fn take(&mut self, settled: Option<u64>) -> Option<Sample> {
		let first = self.cues.first()?;
		let start = self.cursor.unwrap_or(first.start);
		// Every cue held ends past `start`, so the sample lasts.
		let end = self
			.cues
			.iter()
			.map(|timed| if timed.start > start { timed.start } else { timed.end })
			.min()?;
		if settled.is_some_and(|settled| end > settled) {
			return None;
		}
		let cues = self
			.cues
			.iter()
			.filter(|timed| timed.start <= start)
			.map(|timed| timed.cue.clone())
			.collect();
		let bytes = &mut self.bytes;
		self.cues.retain(|timed| {
			let keep = timed.end > end;
			if !keep {
				*bytes -= timed.bytes();
			}
			keep
		});
		self.cursor = Some(end);
		Some(Sample { start, end, cues })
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
mod tests {
	use super::*;

	fn cue(text: &str) -> Cue {
		Cue::new(Timestamp::ZERO, Timestamp::ZERO, text)
	}

	/// Each sample as `(start, end, cue texts)`.
	fn spans(samples: impl IntoIterator<Item = Sample>) -> Vec<(u64, u64, Vec<String>)> {
		samples
			.into_iter()
			.map(|sample| {
				let texts = sample.cues.into_iter().map(|cue| cue.text).collect();
				(sample.start, sample.end, texts)
			})
			.collect()
	}

	fn drained(splitter: &mut Splitter) -> Vec<Sample> {
		std::iter::from_fn(|| splitter.drain()).collect()
	}

	fn texts(values: &[&str]) -> Vec<String> {
		values.iter().map(|value| value.to_string()).collect()
	}

	#[test]
	fn gaps_between_cues_are_empty_samples() {
		let mut splitter = Splitter::default();
		assert!(splitter.push(1000, 2000, cue("a")));
		assert!(splitter.push(3000, 4000, cue("b")));
		assert_eq!(
			spans(drained(&mut splitter)),
			[
				(1000, 2000, texts(&["a"])),
				(2000, 3000, texts(&[])),
				(3000, 4000, texts(&["b"]))
			]
		);
		assert!(splitter.drain().is_none());
	}

	#[test]
	fn overlapping_cues_split_where_the_showing_set_changes() {
		let mut splitter = Splitter::default();
		assert!(splitter.push(0, 3000, cue("long")));
		assert!(splitter.push(1000, 2000, cue("inner")));
		assert!(splitter.push(2500, 4000, cue("late")));
		assert!(splitter.push(2500, 2500, cue("empty")));
		assert_eq!(
			spans(drained(&mut splitter)),
			[
				(0, 1000, texts(&["long"])),
				(1000, 2000, texts(&["long", "inner"])),
				(2000, 2500, texts(&["long"])),
				(2500, 3000, texts(&["long", "late"])),
				(3000, 4000, texts(&["late"]))
			]
		);
	}

	#[test]
	fn samples_wait_until_settled() {
		let mut splitter = Splitter::default();
		assert!(splitter.push(1000, 2000, cue("a")));
		assert!(
			splitter.next(1500).is_none(),
			"a cue starting before 2000 may still arrive"
		);
		assert_eq!(spans(splitter.next(2000)), [(1000, 2000, texts(&["a"]))]);
		// The run after the last cue ends only at the next one.
		assert!(splitter.next(10_000).is_none());
		assert!(splitter.push(5000, 6000, cue("b")));
		assert_eq!(spans(splitter.next(5000)), [(2000, 5000, texts(&[]))]);
		assert!(splitter.next(5999).is_none());
		assert_eq!(spans(splitter.next(6000)), [(5000, 6000, texts(&["b"]))]);
	}

	/// A cue reaching back before what was written keeps only its part still to come.
	#[test]
	fn cues_before_the_written_samples_are_cut() {
		let mut splitter = Splitter::default();
		assert!(splitter.push(1000, 2000, cue("a")));
		assert!(splitter.next(2000).is_some());
		assert!(splitter.push(500, 1500, cue("past")));
		assert!(splitter.push(1500, 3000, cue("straddles")));
		assert_eq!(spans(drained(&mut splitter)), [(2000, 3000, texts(&["straddles"]))]);
	}

	/// Overlapping cues repeat in every sample they span, so the cues held are bounded; written
	/// ones free their share.
	#[test]
	fn held_cues_are_bounded() {
		let mut splitter = Splitter::default();
		let text = "x".repeat(MAX_CUE_BYTES / 4);
		let mut held = 0;
		while splitter.push(held, u64::MAX, cue(&text)) {
			held += 1;
		}
		assert_eq!(held, 3);
		assert!(splitter.bytes <= MAX_CUE_BYTES);
		assert!(splitter.next(1).is_some());
		assert!(splitter.push(5, 6, cue("small")), "refused only past the bound");
		let mut writer = Writer::new(&TextFormat::Vtt).unwrap();
		writer.splitter = splitter;
		assert!(
			writer
				.push(Cue::new(Timestamp::ZERO, Timestamp::from_millis(1000).unwrap(), text))
				.is_err()
		);
	}

	#[test]
	fn a_cue_with_an_unparsable_timestamp_is_refused_on_entry() {
		let mut writer = Writer::new(&TextFormat::Vtt).unwrap();
		let end = Timestamp::from_millis(1000).unwrap();
		assert!(writer.push(Cue::new(Timestamp::ZERO, end, "I <3 you")).is_err());
		assert!(!writer.holds(), "nothing reaches a sample");
		assert!(writer.push(Cue::new(Timestamp::ZERO, end, "I &lt;3 you")).is_ok());
	}

	#[test]
	fn payloads_carry_cue_boxes() {
		let mut first = Cue::new(Timestamp::ZERO, Timestamp::ZERO, "hi <00:00:01.500>there");
		first.id = "7".into();
		first.settings = "align:start".into();
		let sample = Sample {
			start: 1000,
			end: 2000,
			cues: vec![first, cue("b")],
		};
		let mut expected = Vec::new();
		let boxed = |kind: &[u8], body: &[u8]| [&((body.len() + 8) as u32).to_be_bytes(), kind, body].concat();
		let first = [
			boxed(b"iden", b"7"),
			boxed(b"ctim", b"00:00:01.000"),
			boxed(b"sttg", b"align:start"),
			boxed(b"payl", b"hi <00:00:01.500>there"),
		]
		.concat();
		expected.extend(boxed(b"vttc", &first));
		expected.extend(boxed(b"vttc", &boxed(b"payl", b"b")));
		assert_eq!(payload(&sample).unwrap(), expected);

		let empty = Sample {
			start: 0,
			end: 1,
			cues: Vec::new(),
		};
		assert_eq!(payload(&empty).unwrap(), boxed(b"vtte", b""));

		// A later sample of the same cue has passed its transition, so it carries neither.
		let later = Sample {
			start: 1500,
			end: 2000,
			cues: vec![cue("hi <00:00:01.500>there")],
		};
		assert_eq!(payload(&later).unwrap(), boxed(b"vttc", &boxed(b"payl", b"hi there")));

		// Clipping a timestamp alone on its line drops the line, so no empty line ends the cue early.
		let karaoke = Sample {
			start: 1500,
			end: 2000,
			cues: vec![cue("hi\n<00:00:01.500>\nthere")],
		};
		assert_eq!(
			payload(&karaoke).unwrap(),
			boxed(b"vttc", &boxed(b"payl", b"hi\nthere"))
		);
	}
}
