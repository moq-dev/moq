//! Timed text: the cues a text rendition carries, whatever its [format](hang::catalog::TextFormat).
//!
//! A [`Decoder`] turns each text-native format into [`Cue`]s once, so every exporter writes the
//! same cues: `vtt` keeps each cue's text and settings (dropping `STYLE` and `REGION` blocks),
//! `utf8` cues each end at the next, `ttml` becomes a cue per paragraph, and a `transcript`
//! becomes one cue per final segment. Interim transcript revisions
//! never become cues. The [WebVTT](crate::container::vtt) and [SubRip](crate::container::srt)
//! sidecars write one rendition's cues in start order, each once every cue starting before it is
//! final, which [`Decoder::settled`] tells a segmented exporter too. A cue time that doesn't fit a
//! [`Timestamp`] is an error, never another time.

mod decode;
mod queue;
mod reader;
mod transcript;

pub use decode::Decoder;
pub(crate) use queue::Queue;
pub(crate) use reader::Reader;

use moq_net::Timestamp;
use std::ops::Range;

/// A text cue or payload this build can't convert.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The rendition's format carries no text cues this build reads.
	#[error("unsupported text format: {0}")]
	UnsupportedFormat(String),

	/// A WebVTT payload is malformed.
	#[error("invalid WebVTT: {0}")]
	InvalidVtt(&'static str),

	/// A TTML document is malformed or outside the supported profile.
	#[error("invalid TTML: {0}")]
	InvalidTtml(&'static str),

	/// A `utf8` payload is not UTF-8.
	#[error("invalid UTF-8 text cue")]
	InvalidUtf8,

	/// A transcript revision violates the format.
	#[error("invalid transcript revision: {0}")]
	InvalidTranscript(String),

	/// A cue time is outside what the output can represent.
	#[error("cue timestamp overflow")]
	Overflow,

	/// The cues waiting for an earlier one to become final hold more than 32 MiB.
	#[error("too many cues waiting for an earlier one")]
	TooManyCues,

	/// A transcript group left more than 1024 segments without a final revision.
	#[error("too many unfinished transcript segments")]
	TooManySegments,
}

/// One timed text cue, shown from `start` until `end`.
///
/// A [`Decoder`] times every cue in microseconds, so cue times compare as times: a [`Timestamp`]
/// orders equal times of different scales by scale.
///
/// `text` is WebVTT cue text: markup such as `<i>` and `<v Speaker>` spans and character
/// references, so `&`, `<`, and `>` in plain text arrive escaped. The SubRip writer converts it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Cue {
	/// When the cue appears, on the broadcast clock.
	pub start: Timestamp,
	/// When the cue disappears, after `start`.
	pub end: Timestamp,
	/// The WebVTT cue identifier, or empty.
	pub id: String,
	/// The WebVTT cue settings (position, alignment), or empty.
	pub settings: String,
	/// The cue text, as WebVTT cue text.
	pub text: String,
}

impl Cue {
	/// A cue showing `text` (WebVTT cue text) from `start` until `end`, with no identifier or settings.
	pub fn new(start: Timestamp, end: Timestamp, text: impl Into<String>) -> Self {
		Self {
			start,
			end,
			id: String::new(),
			settings: String::new(),
			text: text.into(),
		}
	}

	/// Whether the cue shows during any of `span`.
	///
	/// Compared by elapsed time, since [`Timestamp`] orders equal times of different scales by
	/// scale: a cue ending in microseconds exactly where a millisecond span starts stays out. An
	/// empty cue or span holds no time, so it overlaps nothing, even inside the other.
	pub fn overlaps(&self, span: &Range<Timestamp>) -> bool {
		let nanos = |timestamp: Timestamp| timestamp.as_nanos().ok();
		match (nanos(self.start), nanos(self.end), nanos(span.start), nanos(span.end)) {
			(Some(start), Some(end), Some(from), Some(to)) => start < end && from < to && start < to && end > from,
			// An unscaled timestamp is no time.
			_ => false,
		}
	}
}

/// Escape plain text as WebVTT cue text, dropping blank lines, which would end the cue.
pub(crate) fn escape(text: &str) -> String {
	let mut output = String::with_capacity(text.len());
	for line in newlines(text).split('\n').filter(|line| !line.trim().is_empty()) {
		if !output.is_empty() {
			output.push('\n');
		}
		for c in line.chars() {
			match c {
				'&' => output.push_str("&amp;"),
				'<' => output.push_str("&lt;"),
				'>' => output.push_str("&gt;"),
				// No WebVTT line may hold a NUL.
				'\0' => output.push('\u{fffd}'),
				c => output.push(c),
			}
		}
	}
	output
}

/// A cue time's microseconds, refused when [unscaled](Timestamp::unscaled): a scale-less track's
/// key is no time.
pub(crate) fn micros(value: Timestamp) -> Result<u128, &'static str> {
	value.as_micros().map_err(|_| "cue timestamp has no timescale")
}

/// A cue time as a WebVTT timestamp, at millisecond precision.
pub(crate) fn stamp(value: Timestamp) -> Result<String, &'static str> {
	Ok(format_millis(micros(value)? / 1000))
}

fn format_millis(millis: u128) -> String {
	format!(
		"{:02}:{:02}:{:02}.{:03}",
		millis / 3_600_000,
		millis / 60_000 % 60,
		millis / 1000 % 60,
		millis % 1000
	)
}

pub(crate) fn header(value: &str) -> Result<String, &'static str> {
	let value = newlines(value.trim_start_matches('\u{feff}'));
	let first = value.lines().next().ok_or("missing WEBVTT header")?;
	if first != "WEBVTT" && !first.starts_with("WEBVTT ") && !first.starts_with("WEBVTT\t") {
		return Err("missing WEBVTT header");
	}
	if value.contains("-->") || value.contains("X-TIMESTAMP-MAP") || value.contains('\0') {
		return Err("unsupported WebVTT header");
	}
	Ok(format!("{}\n\n", value.trim_end_matches('\n')))
}

/// The role a normalized WebVTT header's `Kind` metadata declares; subtitles when absent.
pub(crate) fn role(header: &str) -> hang::catalog::TextRole {
	let kind = header
		.lines()
		.skip(1)
		.take_while(|line| !line.is_empty())
		.find_map(|line| line.strip_prefix("Kind:"))
		.map(str::trim);
	match kind {
		None | Some("subtitles") => hang::catalog::TextRole::Subtitle,
		Some("captions") => hang::catalog::TextRole::Caption,
		Some(other) => hang::catalog::TextRole::Unknown(other.into()),
	}
}

/// WebVTT accepts CRLF, LF, and lone CR line terminators.
fn newlines(value: &str) -> String {
	value.replace("\r\n", "\n").replace('\r', "\n")
}

/// A cue's span in the milliseconds a sidecar holds. Both ends round down, so a cue ending where the
/// next starts still does, and one under a millisecond stays positive.
pub(crate) fn millis(cue: &Cue) -> Result<(u128, u128), &'static str> {
	let start = micros(cue.start)? / 1000;
	Ok((start, (micros(cue.end)? / 1000).max(start + 1)))
}

pub(crate) fn append(output: &mut String, cue: &Cue) -> Result<(), &'static str> {
	if cue.end <= cue.start {
		return Err("cue duration must be positive");
	}
	for field in [&cue.id, &cue.settings] {
		if field.contains(['\r', '\n', '\0']) || field.contains("-->") {
			return Err("invalid cue identifier or settings");
		}
	}
	let body = newlines(&cue.text);
	if body.contains('\0') || body.contains("\n\n") || body.contains("-->") {
		return Err("invalid WebVTT cue text");
	}
	if !cue.id.is_empty() {
		output.push_str(&cue.id);
		output.push('\n');
	}
	let (start, end) = millis(cue)?;
	output.push_str(&format_millis(start));
	output.push_str(" --> ");
	output.push_str(&format_millis(end));
	if !cue.settings.is_empty() {
		output.push(' ');
		output.push_str(&cue.settings);
	}
	output.push('\n');
	output.push_str(body.trim_end_matches('\n'));
	output.push_str("\n\n");
	Ok(())
}

/// Whether cue text contains an inline `<timestamp>` tag.
pub(crate) fn has_timestamp(body: &str) -> bool {
	body.split('<')
		.skip(1)
		.any(|tag| tag.starts_with(|c: char| c.is_ascii_digit()))
}

/// Cue text keeping only the inline timestamps strictly inside `span`, for a sample showing part
/// of a cue: an earlier transition has already happened when it starts, and a later one never
/// happens during it. A line left empty by clipping is dropped, since an empty line ends a cue.
pub(crate) fn clip(body: &str, span: Range<Timestamp>) -> Result<String, &'static str> {
	let nanos = |timestamp: Timestamp| timestamp.as_nanos().map_err(|_| "inline timestamp overflow");
	let (from, to) = (nanos(span.start)?, nanos(span.end)?);
	let mut output = String::with_capacity(body.len());
	let mut first = true;
	for line in body.split('\n') {
		let mut clipped = String::with_capacity(line.len());
		let mut remaining = line;
		while let Some(open) = remaining.find('<') {
			clipped.push_str(&remaining[..open]);
			let tag = &remaining[open + 1..];
			if tag.as_bytes().first().is_some_and(u8::is_ascii_digit) {
				let close = tag.find('>').ok_or("unterminated inline timestamp")?;
				let at = nanos(timestamp(&tag[..close])?)?;
				if from < at && at < to {
					clipped.push_str(&remaining[open..open + close + 2]);
				}
				remaining = &tag[close + 1..];
			} else {
				clipped.push('<');
				remaining = tag;
			}
		}
		clipped.push_str(remaining);
		if clipped.is_empty() && !line.is_empty() {
			continue;
		}
		if !first {
			output.push('\n');
		}
		first = false;
		output.push_str(&clipped);
	}
	Ok(output)
}

/// Rebase inline timestamps from their source origin onto the cue's presentation time.
pub(crate) fn rebase(body: &str, cue: Range<Timestamp>, origin: Timestamp) -> Result<String, &'static str> {
	let start = cue.start;
	let end = cue.end;
	let scale = start.scale().ok_or("cue timestamp has no timescale")?;
	let origin = origin.convert(scale).map_err(|_| "inline timestamp overflow")?;
	let mut output = String::new();
	let mut remaining = body;
	let mut previous = start;
	while let Some(open) = remaining.find('<') {
		output.push_str(&remaining[..open + 1]);
		remaining = &remaining[open + 1..];
		if remaining.as_bytes().first().is_some_and(u8::is_ascii_digit) {
			let close = remaining.find('>').ok_or("unterminated inline timestamp")?;
			let value = &remaining[..close];
			let relative = timestamp(value)?;
			let relative = relative.convert(scale).map_err(|_| "inline timestamp overflow")?;
			let relative = relative
				.checked_sub(origin)
				.map_err(|_| "inline timestamp before cue origin")?;
			let absolute = start.checked_add(relative).map_err(|_| "inline timestamp overflow")?;
			if absolute <= previous || absolute >= end {
				return Err("inline timestamp outside cue");
			}
			previous = absolute;
			output.push_str(&stamp(absolute)?);
			remaining = &remaining[close..];
		}
	}
	output.push_str(remaining);
	Ok(output)
}

/// Parse a WebVTT timestamp.
// scan:allow(error-branch, edge): maps a backend's or library's error to ours
pub(crate) fn timestamp(value: &str) -> Result<Timestamp, &'static str> {
	timestamp_kind(value).map_err(|error| match error {
		TimestampError::Invalid => "invalid inline timestamp",
		TimestampError::Overflow => "inline timestamp overflow",
	})
}

/// The reason a WebVTT timestamp could not be parsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TimestampError {
	Invalid,
	Overflow,
}

/// Parse a WebVTT timestamp while preserving whether its syntax or range failed.
pub(crate) fn timestamp_kind(value: &str) -> Result<Timestamp, TimestampError> {
	let mut parts: Vec<&str> = value.split(':').collect();
	if !(2..=3).contains(&parts.len()) {
		return Err(TimestampError::Invalid);
	}
	let seconds = parts.pop().unwrap();
	let (seconds, millis) = seconds.split_once('.').ok_or(TimestampError::Invalid)?;
	let number = |value: &str| -> Result<u64, TimestampError> {
		if value.len() < 2 || !value.bytes().all(|value| value.is_ascii_digit()) {
			return Err(TimestampError::Invalid);
		}
		value.parse().map_err(|_| TimestampError::Overflow)
	};
	if millis.len() != 3 || seconds.len() != 2 {
		return Err(TimestampError::Invalid);
	}
	let seconds = number(seconds)?;
	let minutes = parts.pop().unwrap();
	if minutes.len() != 2 {
		return Err(TimestampError::Invalid);
	}
	let minutes = number(minutes)?;
	let hours = parts.pop().map(number).transpose()?.unwrap_or(0);
	if seconds >= 60 || minutes >= 60 {
		return Err(TimestampError::Invalid);
	}
	let millis = hours
		.checked_mul(3600)
		.and_then(|value| value.checked_add(minutes * 60 + seconds))
		.and_then(|value| value.checked_mul(1000))
		.and_then(|value| value.checked_add(number(millis).ok()?))
		.ok_or(TimestampError::Overflow)?;
	Timestamp::from_micros(millis.checked_mul(1000).ok_or(TimestampError::Overflow)?)
		.map_err(|_| TimestampError::Overflow)
}

/// Append a validated WebVTT comment block.
pub(crate) fn comments(output: &mut String, value: &str) -> Result<(), &'static str> {
	if !value.starts_with("NOTE") || value.contains("-->") || value.contains('\0') {
		return Err("invalid cue comments");
	}
	output.push_str(value.trim_end_matches('\n'));
	output.push_str("\n\n");
	Ok(())
}

#[cfg(test)]
mod test;
