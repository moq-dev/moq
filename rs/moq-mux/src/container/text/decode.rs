use std::collections::BTreeMap;

use hang::catalog::{TextConfig, TextFormat};
use moq_net::Timestamp;

use super::transcript::Revision;
use super::{Cue, Error};
use crate::container::Frame;

/// Turns a text rendition's frames into the cues they make final.
///
/// Feed it the rendition's frames in delivery order with [`decode`](Self::decode), and tell it
/// where groups end with [`group_end`](Self::group_end), where media was lost with
/// [`cut`](Self::cut), and where the publisher stops with [`end`](Self::end). A `vtt` or `ttml`
/// frame's cues are final as it arrives. A `transcript` frame becomes a cue only once its
/// segment's final revision arrives, and a segment whose group ends first never does.
///
/// A `utf8` cue lasts until the next frame, so it is held until then unless the frame carries a
/// duration. Only media can end it: across a lost group the next frame may not be the one that
/// followed it, so it then ends where its own group did, or is dropped when nothing says where.
pub struct Decoder {
	format: Format,
	/// The latest frame timestamp decoded.
	latest: Option<Timestamp>,
	/// The rendition's window, which cues never show outside of.
	clip: crate::catalog::Clip,
}

enum DecodeFailure {
	Skip(Error),
	Fatal(Error),
}

impl DecodeFailure {
	fn fatal(error: Error) -> Self {
		Self::Fatal(error)
	}

	fn error(self) -> Error {
		match self {
			Self::Skip(error) | Self::Fatal(error) => error,
		}
	}
}

impl From<Error> for DecodeFailure {
	fn from(error: Error) -> Self {
		Self::Skip(error)
	}
}

enum Format {
	Vtt,
	#[cfg(feature = "xml")]
	Ttml,
	/// The cue still showing, which the next frame or an endpoint ends.
	Utf8(Option<Held>),
	/// Where each of the group's segments awaiting its final revision starts, by segment ID.
	Transcript(BTreeMap<u64, Timestamp>),
}

struct Held {
	start: Timestamp,
	/// Where the group carrying it declared its end, past `start`.
	until: Option<Timestamp>,
	text: String,
}

/// The segments one group may leave awaiting a final revision. A recognizer revises a few at a time.
const MAX_SEGMENTS: usize = 1024;

impl Decoder {
	/// A decoder for a rendition in `format`, refusing a format with no text cues: anything but
	/// `vtt`, `ttml` (with the `xml` feature), `utf8`, and `transcript`.
	pub fn new(format: &TextFormat) -> Result<Self, Error> {
		let format = match format {
			TextFormat::Vtt => Format::Vtt,
			#[cfg(feature = "xml")]
			TextFormat::Ttml => Format::Ttml,
			TextFormat::Utf8 => Format::Utf8(None),
			TextFormat::Transcript => Format::Transcript(BTreeMap::new()),
			other => return Err(Error::UnsupportedFormat(other.to_string())),
		};
		Ok(Self {
			format,
			latest: None,
			clip: Default::default(),
		})
	}

	/// A decoder for the rendition `config` describes, showing cues only within its window.
	pub(crate) fn of(config: &TextConfig) -> Result<Self, Error> {
		let mut decoder = Self::new(&config.format)?;
		decoder.reclip(config);
		Ok(decoder)
	}

	/// Take the window `config` declares now, keeping the cues still being decided.
	pub(crate) fn reclip(&mut self, config: &TextConfig) {
		self.clip = crate::catalog::Clip::of(config);
	}

	/// Whether this build converts `format` to cues.
	pub fn supports(format: &TextFormat) -> bool {
		matches!(format, TextFormat::Vtt | TextFormat::Utf8 | TextFormat::Transcript)
			|| (cfg!(feature = "xml") && matches!(format, TextFormat::Ttml))
	}

	/// Decode one frame, returning the cues it makes final, in start order, timed in microseconds.
	pub fn decode(&mut self, frame: &Frame) -> Result<Vec<Cue>, Error> {
		self.decode_inner(frame).map_err(DecodeFailure::error)
	}

	/// Decode one frame for a live exporter. Malformed payloads and an overfull transcript backlog
	/// return `Ok(None)` so the caller can skip them, while timestamp overflow remains an error.
	pub fn decode_lenient(&mut self, frame: &Frame) -> Result<Option<Vec<Cue>>, Error> {
		match self.decode_inner(frame) {
			Ok(cues) => Ok(Some(cues)),
			Err(DecodeFailure::Skip(_)) => Ok(None),
			Err(DecodeFailure::Fatal(error)) => Err(error),
		}
	}

	fn decode_inner(&mut self, frame: &Frame) -> Result<Vec<Cue>, DecodeFailure> {
		let timestamp = micros(frame.timestamp).map_err(DecodeFailure::fatal)?;
		self.latest = Some(match self.latest {
			Some(latest) => crate::container::later(latest, timestamp),
			None => timestamp,
		});
		let end = frame
			.duration
			.map(|duration| add(timestamp, duration))
			.transpose()
			.map_err(DecodeFailure::fatal)?
			.filter(|end| *end > timestamp);
		// scan:allow(error-branch, edge): maps a backend's or library's error to ours
		let mut cues = match &mut self.format {
			Format::Vtt => {
				let payload = std::str::from_utf8(&frame.payload)
					.map_err(|_| DecodeFailure::from(Error::InvalidVtt("invalid UTF-8")))?;
				crate::container::vtt::parse(payload).map_err(|error| match error {
					Error::Overflow => DecodeFailure::fatal(Error::Overflow),
					error => DecodeFailure::from(error),
				})?
			}
			#[cfg(feature = "xml")]
			Format::Ttml => ttml(&frame.payload, end)?,
			Format::Utf8(held) => {
				let text = std::str::from_utf8(&frame.payload).map_err(|_| DecodeFailure::from(Error::InvalidUtf8))?;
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
						None => {
							*held = Some(Held {
								start: timestamp,
								until: None,
								text,
							})
						}
					}
				}
				cues
			}
			Format::Transcript(pending) => {
				let revision = Revision::parse(&frame.payload).map_err(DecodeFailure::from)?;
				if !revision.done {
					if !pending.contains_key(&revision.id) && pending.len() >= MAX_SEGMENTS {
						return Err(DecodeFailure::from(Error::TooManySegments));
					}
					pending.insert(revision.id, timestamp);
					return Ok(Vec::new());
				}
				pending.remove(&revision.id);
				let text = revision.cue_text();
				if revision.text.trim().is_empty() {
					return Ok(Vec::new());
				}
				let micros = revision.duration_micros().max(1000);
				let duration = Timestamp::from_micros(micros).map_err(|_| DecodeFailure::fatal(Error::Overflow))?;
				vec![Cue::new(
					timestamp,
					add(timestamp, duration).map_err(DecodeFailure::fatal)?,
					text,
				)]
			}
		};
		// Every cue time is in microseconds by now, so the values compare as times.
		cues.sort_by_key(|cue| cue.start.value());
		let clip = self.clip;
		cues.retain_mut(|cue| clip.intersect(&mut cue.start, &mut cue.end));
		Ok(cues)
	}

	/// The group being read finished, presenting up to `end` when it declares where.
	///
	/// A transcript segment it left unfinished never finalizes. A `utf8` cue still showing goes on
	/// into the next group, unless [`cut`](Self::cut) says that group was lost.
	pub fn group_end(&mut self, end: Option<Timestamp>) -> Result<(), Error> {
		let end = end.map(micros).transpose()?;
		match &mut self.format {
			Format::Transcript(pending) => pending.clear(),
			Format::Utf8(Some(held)) => held.until = end.filter(|end| *end > held.start),
			_ => {}
		}
		Ok(())
	}

	/// Media following the last frame was lost, or the track ended without saying where.
	///
	/// Returns a `utf8` cue still showing when its group [declared](Self::group_end) an end past its
	/// start. Any other cue still being decided is dropped, since nothing known ends it.
	pub fn cut(&mut self) -> Option<Cue> {
		match &mut self.format {
			Format::Transcript(pending) => {
				pending.clear();
				None
			}
			Format::Utf8(held) => {
				let held = held.take()?;
				let until = held.until?;
				// A bare marker can refer back to the last frame. Completing its cue
				// still settles the entire interval through the declared group end.
				self.latest = Some(
					self.latest
						.map_or(until, |latest| crate::container::later(latest, until)),
				);
				let mut cue = Cue::new(held.start, until, held.text);
				(self.clip.intersect(&mut cue.start, &mut cue.end)).then_some(cue)
			}
			_ => None,
		}
	}

	/// The publisher declared that its media stops at `end`, ending a `utf8` cue still showing, no
	/// earlier than where its group [declared](Self::group_end).
	pub fn end(&mut self, end: Timestamp) -> Result<Option<Cue>, Error> {
		let end = micros(end)?;
		self.latest = Some(match self.latest {
			Some(latest) => crate::container::later(latest, end),
			None => end,
		});
		// A marker with no timestamp of its own ends at the last frame, which says less than the group.
		let until = match &self.format {
			Format::Utf8(Some(held)) => held.until.map_or(end, |until| crate::container::later(until, end)),
			_ => end,
		};
		self.group_end(Some(until))?;
		Ok(self.cut())
	}

	/// Every cue starting before this time has been returned, or `None` before the first frame or
	/// declared [`end`](Self::end).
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
			Format::Transcript(pending) => pending.values().copied().reduce(crate::container::earlier),
			_ => None,
		}
	}
}

/// `timestamp` in microseconds, the scale every cue time takes so times compare across scales:
/// [`Timestamp`] orders equal times of different scales by scale. One that doesn't fit is refused.
pub(super) fn micros(timestamp: Timestamp) -> Result<Timestamp, Error> {
	let value = timestamp.as_micros().map_err(|_| Error::Overflow)?;
	Timestamp::from_micros(u64::try_from(value).map_err(|_| Error::Overflow)?).map_err(|_| Error::Overflow)
}

/// `timestamp` plus `duration`, at microsecond precision.
fn add(timestamp: Timestamp, duration: Timestamp) -> Result<Timestamp, Error> {
	micros(timestamp)?
		.checked_add(micros(duration)?)
		.map_err(|_| Error::Overflow)
}

/// The cues of a catalog TTML document, one per paragraph, ending at `end` when the document
/// leaves a paragraph open.
#[cfg(feature = "xml")]
fn ttml(payload: &[u8], end: Option<Timestamp>) -> Result<Vec<Cue>, DecodeFailure> {
	let nanos = |value: u128| -> Result<Timestamp, Error> {
		Timestamp::from_micros(u64::try_from(value / 1000).map_err(|_| Error::Overflow)?).map_err(|_| Error::Overflow)
	};
	let mut cues = Vec::new();
	// scan:allow(error-branch, edge): maps a backend's or library's error to ours
	for paragraph in crate::container::ttml::paragraphs(payload).map_err(|error| match error {
		crate::container::ttml::Error::Overflow => DecodeFailure::fatal(Error::Overflow),
		crate::container::ttml::Error::Invalid(error) => DecodeFailure::from(Error::InvalidTtml(error)),
	})? {
		let start = nanos(paragraph.begin).map_err(DecodeFailure::fatal)?;
		let stop = match (paragraph.end, end) {
			(Some(stop), _) => nanos(stop).map_err(DecodeFailure::fatal)?,
			(None, Some(end)) => end,
			(None, None) => return Err(DecodeFailure::from(Error::InvalidTtml("paragraph has no end"))),
		};
		if stop > start {
			cues.push(Cue::new(start, stop, super::escape(&paragraph.text)));
		}
	}
	Ok(cues)
}

#[cfg(test)]
mod test;
