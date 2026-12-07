use hang::catalog::TextFormat;
use moq_net::Timestamp;

use super::transcript::Revision;
use super::{Cue, Error};
use crate::container::Frame;

/// Turns a text rendition's frames into the cues they make final.
///
/// Feed it the rendition's frames in delivery order with [`decode`](Self::decode), and tell it
/// where groups end with [`group_end`](Self::group_end). A `vtt` or `ttml` frame's cues are final
/// as it arrives. A `utf8` cue lasts until the next frame, so it is held until then unless the
/// frame carries a duration. A `transcript` frame becomes a cue only once its segment's final
/// revision arrives, and a segment whose group ends first never does.
pub struct Decoder {
	format: Format,
	/// The latest frame timestamp decoded.
	latest: Option<Timestamp>,
}

enum Format {
	Vtt,
	Ttml,
	/// The cue still showing, which the next frame or an endpoint ends.
	Utf8(Option<Held>),
	/// The segment whose latest revision isn't final yet. Only one is tracked: a transcriber
	/// finalizes a segment before it revises the next, so a revision of another segment abandons it.
	Transcript(Option<Pending>),
}

struct Held {
	start: Timestamp,
	text: String,
}

struct Pending {
	id: u64,
	start: Timestamp,
}

impl Decoder {
	/// A decoder for a rendition in `format`, refusing a format with no text cues: anything but
	/// `vtt`, `ttml`, `utf8`, and `transcript`.
	pub fn new(format: &TextFormat) -> Result<Self, Error> {
		let format = match format {
			TextFormat::Vtt => Format::Vtt,
			TextFormat::Ttml => Format::Ttml,
			TextFormat::Utf8 => Format::Utf8(None),
			TextFormat::Transcript => Format::Transcript(None),
			other => return Err(Error::UnsupportedFormat(other.to_string())),
		};
		Ok(Self { format, latest: None })
	}

	/// Whether this build converts `format` to cues.
	pub fn supports(format: &TextFormat) -> bool {
		matches!(
			format,
			TextFormat::Vtt | TextFormat::Ttml | TextFormat::Utf8 | TextFormat::Transcript
		)
	}

	/// Decode one frame, returning the cues it makes final, in start order, timed in microseconds.
	pub fn decode(&mut self, frame: &Frame) -> Result<Vec<Cue>, Error> {
		let timestamp = micros(frame.timestamp)?;
		self.latest = Some(match self.latest {
			Some(latest) => crate::container::later(latest, timestamp),
			None => timestamp,
		});
		let end = frame
			.duration
			.map(|duration| add(timestamp, duration))
			.transpose()?
			.filter(|end| *end > timestamp);
		let mut cues = match &mut self.format {
			Format::Vtt => {
				let payload = std::str::from_utf8(&frame.payload).map_err(|_| Error::InvalidVtt("invalid UTF-8"))?;
				crate::container::vtt::parse(payload)?
			}
			Format::Ttml => ttml(&frame.payload, end)?,
			Format::Utf8(held) => {
				let text = std::str::from_utf8(&frame.payload).map_err(|_| Error::InvalidUtf8)?;
				let mut cues = Vec::new();
				// The next cue ends the one showing, even an empty one that only clears it.
				if let Some(previous) = held.take()
					&& timestamp > previous.start
				{
					cues.push(Cue::new(previous.start, timestamp, previous.text));
				}
				let text = super::escape(text.trim_end_matches(['\r', '\n']));
				if !text.trim().is_empty() {
					match end {
						Some(end) => cues.push(Cue::new(timestamp, end, text)),
						None => *held = Some(Held { start: timestamp, text }),
					}
				}
				cues
			}
			Format::Transcript(pending) => {
				let revision = Revision::parse(&frame.payload)?;
				if !revision.done {
					*pending = Some(Pending {
						id: revision.id,
						start: timestamp,
					});
					return Ok(Vec::new());
				}
				if pending.as_ref().is_some_and(|pending| pending.id == revision.id) {
					*pending = None;
				}
				let text = revision.cue_text();
				if revision.text.trim().is_empty() {
					return Ok(Vec::new());
				}
				let micros = revision.duration_micros().max(1000);
				let duration = Timestamp::from_micros(micros).map_err(|_| Error::Overflow)?;
				vec![Cue::new(timestamp, add(timestamp, duration)?, text)]
			}
		};
		cues.sort_by_key(|cue| cue.start.as_micros().unwrap_or_default());
		Ok(cues)
	}

	/// The group being read ended or was cut: a transcript segment it left unfinished never finalizes.
	pub fn group_end(&mut self) {
		if let Format::Transcript(pending) = &mut self.format {
			*pending = None;
		}
	}

	/// The publisher declared that its media stops at `end`, ending a `utf8` cue still showing.
	pub fn end(&mut self, end: Timestamp) -> Option<Cue> {
		self.group_end();
		let end = micros(end).ok()?;
		let Format::Utf8(held) = &mut self.format else {
			return None;
		};
		let held = held.take()?;
		(end > held.start).then(|| Cue::new(held.start, end, held.text))
	}

	/// Every cue starting before this time has been returned, or `None` before the first frame.
	///
	/// A segmented exporter writes a span once this reaches its end: for a transcript that waits on
	/// the segment still open there, and for `utf8` on the cue still showing.
	pub fn settled(&self) -> Option<Timestamp> {
		let latest = self.latest?;
		Some(
			self.pending()
				.map_or(latest, |open| crate::container::earlier(latest, open)),
		)
	}

	/// Whether a cue starting at `start` can go out in start order: no cue starting earlier can
	/// still arrive. With nothing pending, a cue starting at the latest frame goes out with it,
	/// since a later frame only adds cues starting at or after that frame.
	pub fn ready(&self, start: Timestamp) -> bool {
		self.settled()
			.is_some_and(|settled| start < settled || (self.pending().is_none() && start <= settled))
	}

	/// Where the cue still being decided starts: a `utf8` cue still showing, or a transcript
	/// segment awaiting its final revision. `None` when every cue decoded so far has been returned,
	/// so a segmented exporter may close a span with no newer frame once the rest of the broadcast
	/// has passed it.
	pub fn pending(&self) -> Option<Timestamp> {
		match &self.format {
			Format::Utf8(Some(held)) => Some(held.start),
			Format::Transcript(Some(pending)) => Some(pending.start),
			_ => None,
		}
	}
}

/// `timestamp` in microseconds, the scale every cue time takes so times compare across scales:
/// [`Timestamp`] orders equal times of different scales by scale.
fn micros(timestamp: Timestamp) -> Result<Timestamp, Error> {
	let value = timestamp.as_micros().map_err(|_| Error::Overflow)?;
	Timestamp::from_micros(u64::try_from(value).map_err(|_| Error::Overflow)?).map_err(|_| Error::Overflow)
}

/// `timestamp` plus `duration`, at microsecond precision.
fn add(timestamp: Timestamp, duration: Timestamp) -> Result<Timestamp, Error> {
	let start = timestamp.as_micros().map_err(|_| Error::Overflow)?;
	let duration = duration.as_micros().map_err(|_| Error::Overflow)?;
	let end = start.checked_add(duration).ok_or(Error::Overflow)?;
	Timestamp::from_micros(u64::try_from(end).map_err(|_| Error::Overflow)?).map_err(|_| Error::Overflow)
}

/// The cues of a catalog TTML document, one per paragraph, ending at `end` when the document
/// leaves a paragraph open.
fn ttml(payload: &[u8], end: Option<Timestamp>) -> Result<Vec<Cue>, Error> {
	let nanos = |value: u128| -> Result<Timestamp, Error> {
		Timestamp::from_micros(u64::try_from(value / 1000).map_err(|_| Error::Overflow)?).map_err(|_| Error::Overflow)
	};
	let mut cues = Vec::new();
	for paragraph in crate::container::ttml::paragraphs(payload).map_err(Error::InvalidTtml)? {
		let start = nanos(paragraph.begin)?;
		let stop = match (paragraph.end, end) {
			(Some(stop), _) => nanos(stop)?,
			(None, Some(end)) => end,
			(None, None) => return Err(Error::InvalidTtml("paragraph has no end")),
		};
		if stop > start {
			cues.push(Cue::new(start, stop, super::escape(&paragraph.text)));
		}
	}
	Ok(cues)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn ms(value: u64) -> Timestamp {
		Timestamp::from_micros(value * 1000).unwrap()
	}

	fn frame(at: u64, payload: &str) -> Frame {
		Frame::new(ms(at), bytes::Bytes::copy_from_slice(payload.as_bytes()))
	}

	fn texts(cues: &[Cue]) -> Vec<(u128, u128, &str)> {
		cues.iter()
			.map(|cue| {
				(
					cue.start.as_millis().unwrap(),
					cue.end.as_millis().unwrap(),
					cue.text.as_str(),
				)
			})
			.collect()
	}

	#[test]
	fn utf8_cues_end_at_the_next() {
		let mut decoder = Decoder::new(&TextFormat::Utf8).unwrap();
		assert!(decoder.decode(&frame(1000, "hello")).unwrap().is_empty());
		assert_eq!(decoder.settled(), Some(ms(1000)));
		assert_eq!(decoder.pending(), Some(ms(1000)));
		assert_eq!(
			texts(&decoder.decode(&frame(2000, "a < b")).unwrap()),
			[(1000, 2000, "hello")]
		);
		// An empty payload clears the caption without a cue of its own.
		assert_eq!(
			texts(&decoder.decode(&frame(2500, "")).unwrap()),
			[(2000, 2500, "a &lt; b")]
		);
		assert_eq!(decoder.settled(), Some(ms(2500)));
		assert!(decoder.decode(&frame(3000, "last")).unwrap().is_empty());
		assert_eq!(texts(&[decoder.end(ms(4000)).unwrap()]), [(3000, 4000, "last")]);
	}

	#[test]
	fn transcripts_export_only_final_segments() {
		let mut decoder = Decoder::new(&TextFormat::Transcript).unwrap();
		let revision = |id: u64, done: bool, start: f64, end: f64, text: &str| {
			format!(r#"{{"id":{id},"final":{done},"start":{start},"end":{end},"text":"{text}"}}"#)
		};
		assert!(
			decoder
				.decode(&frame(1000, &revision(0, false, 1.0, 1.2, "hel")))
				.unwrap()
				.is_empty()
		);
		assert_eq!(decoder.settled(), Some(ms(1000)));
		assert_eq!(decoder.pending(), Some(ms(1000)));
		let cues = decoder
			.decode(&frame(1000, &revision(0, true, 1.0, 1.5, "hello")))
			.unwrap();
		assert_eq!(texts(&cues), [(1000, 1500, "hello")]);
		assert_eq!(decoder.pending(), None);
		// The final cue goes out with its own frame, not at the next one.
		assert!(decoder.ready(ms(1000)));
		assert!(
			decoder
				.decode(&frame(1600, &revision(1, false, 1.6, 2.0, "wor")))
				.unwrap()
				.is_empty()
		);
		assert_eq!(decoder.settled(), Some(ms(1600)));
		// A cue starting where the open segment does waits for it.
		assert!(decoder.ready(ms(1599)));
		assert!(!decoder.ready(ms(1600)));
		// The utterance ended before the segment finalized: it never reaches an export.
		decoder.group_end();
		assert_eq!(decoder.settled(), Some(ms(1600)));
		assert!(
			decoder
				.decode(&frame(5000, &revision(0, false, 5.0, 5.1, "x")))
				.unwrap()
				.is_empty()
		);
		assert_eq!(decoder.settled(), Some(ms(5000)));
	}

	#[test]
	fn ttml_becomes_a_cue_per_paragraph() {
		let document = r#"<tt xmlns="http://www.w3.org/ns/ttml"><body begin="00:00:01" end="00:00:04"><div>
			<p begin="00:00:00" end="00:00:01">one <span>two</span><br/>three</p>
			<p begin="1.5s">four &amp; five</p>
			<p begin="00:00:02" end="00:00:02"> </p>
		</div></body></tt>"#;
		let mut decoder = Decoder::new(&TextFormat::Ttml).unwrap();
		let cues = decoder.decode(&frame(1000, document)).unwrap();
		assert_eq!(
			texts(&cues),
			[(1000, 2000, "one two\nthree"), (2500, 4000, "four &amp; five")]
		);
	}

	#[test]
	fn unsupported_formats_are_refused() {
		assert!(Decoder::new(&TextFormat::Unknown("cea608".into())).is_err());
	}
}
