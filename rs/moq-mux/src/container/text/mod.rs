//! Timed text: the cues a text rendition carries, whatever its [format](hang::catalog::TextFormat).
//!
//! A [`Decoder`] turns each text-native format into [`Cue`]s once, so every exporter writes the
//! same cues: `vtt` keeps each cue's text and settings (dropping `STYLE` and `REGION` blocks),
//! `utf8` cues each end at the next, `ttml` becomes a cue per paragraph, and a `transcript`
//! becomes one cue per final segment. Interim transcript revisions
//! never become cues. The [WebVTT](crate::container::vtt) and [SubRip](crate::container::srt)
//! sidecars write one rendition's cues in start order, each once every cue starting before it is
//! final, which [`Decoder::settled`] tells a segmented exporter too.

mod decode;
mod reader;
mod transcript;

pub use decode::Decoder;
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
	/// scale: a cue ending in microseconds exactly where a millisecond span starts stays out.
	pub fn overlaps(&self, span: &Range<Timestamp>) -> bool {
		let nanos = |timestamp: Timestamp| timestamp.as_nanos().ok();
		match (nanos(self.start), nanos(self.end), nanos(span.start), nanos(span.end)) {
			(Some(start), Some(end), Some(from), Some(to)) => start < to && end > from,
			_ => self.start < span.end && self.end > span.start,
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
fn micros(value: Timestamp) -> Result<u128, &'static str> {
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
	// WebVTT has millisecond precision: round the end up so a sub-millisecond cue stays positive.
	let start = micros(cue.start)? / 1000;
	let end = micros(cue.end)?.div_ceil(1000).max(start + 1);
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
pub(crate) fn timestamp(value: &str) -> Result<Timestamp, &'static str> {
	let mut parts: Vec<&str> = value.split(':').collect();
	if !(2..=3).contains(&parts.len()) {
		return Err("invalid inline timestamp");
	}
	let seconds = parts.pop().unwrap();
	let (seconds, millis) = seconds.split_once('.').ok_or("invalid inline timestamp")?;
	let number = |value: &str| -> Result<u64, &'static str> {
		if value.len() < 2 || !value.bytes().all(|value| value.is_ascii_digit()) {
			return Err("invalid inline timestamp");
		}
		value.parse().map_err(|_| "inline timestamp overflow")
	};
	if millis.len() != 3 || seconds.len() != 2 {
		return Err("invalid inline timestamp");
	}
	let seconds = number(seconds)?;
	let minutes = parts.pop().unwrap();
	if minutes.len() != 2 {
		return Err("invalid inline timestamp");
	}
	let minutes = number(minutes)?;
	let hours = parts.pop().map(number).transpose()?.unwrap_or(0);
	if seconds >= 60 || minutes >= 60 {
		return Err("invalid inline timestamp");
	}
	let millis = hours
		.checked_mul(3600)
		.and_then(|value| value.checked_add(minutes * 60 + seconds))
		.and_then(|value| value.checked_mul(1000))
		.and_then(|value| value.checked_add(number(millis).ok()?))
		.ok_or("inline timestamp overflow")?;
	Timestamp::from_micros(millis.checked_mul(1000).ok_or("inline timestamp overflow")?)
		.map_err(|_| "inline timestamp overflow")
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
mod tests {
	use super::*;

	#[test]
	fn clip_keeps_the_timestamps_inside_a_span() {
		let ms = |value: u64| Timestamp::from_millis(value).unwrap();
		let body = "a<00:00:01.000>b<00:00:02.000>c<00:00:03.000>d <i>e</i>";
		assert_eq!(clip(body, ms(1000)..ms(3000)).unwrap(), "ab<00:00:02.000>cd <i>e</i>");
		assert_eq!(clip(body, ms(0)..ms(4000)).unwrap(), body);
		assert!(clip("a<00:01", ms(0)..ms(1000)).is_err());
		// A timestamp alone on its line takes the line with it, never leaving an empty line.
		let karaoke = "a\n<00:00:01.000>\nb\n<00:00:03.000>c";
		assert_eq!(clip(karaoke, ms(1000)..ms(4000)).unwrap(), "a\nb\n<00:00:03.000>c");
		assert_eq!(clip("<00:00:01.000>\na", ms(1000)..ms(4000)).unwrap(), "a");
		assert_eq!(clip(karaoke, ms(0)..ms(4000)).unwrap(), karaoke);
	}

	#[test]
	fn overlap_compares_time_across_scales() {
		let cue = Cue::new(
			Timestamp::from_micros(0).unwrap(),
			Timestamp::from_micros(2_000_000).unwrap(),
			"a",
		);
		let span = |from: u64, to: u64| Timestamp::from_millis(from).unwrap()..Timestamp::from_millis(to).unwrap();
		assert!(!cue.overlaps(&span(2000, 4000)));
		assert!(cue.overlaps(&span(1999, 4000)));
		assert!(!cue.overlaps(&(Timestamp::from_secs(3).unwrap()..Timestamp::from_secs(4).unwrap())));
	}

	#[test]
	fn inline_timestamps_must_advance_inside_the_cue() {
		let start = Timestamp::from_nanos(250_000_000).unwrap();
		let end = Timestamp::from_nanos(1_500_000_000).unwrap();
		for body in [
			"<00:00.000>",
			"<00:01.250>",
			"<00:00.500><00:00.400>",
			"<000:00.500>",
			"<00:60.000>",
			"<00:00.50>",
		] {
			assert!(rebase(body, start..end, Timestamp::ZERO).is_err(), "{body}");
		}
		assert_eq!(
			rebase("<b>text</b><00:00.500>next", start..end, Timestamp::ZERO).unwrap(),
			"<b>text</b><00:00:00.750>next"
		);
	}

	#[test]
	fn headers_and_cue_fields_cannot_inject_timing() {
		for value in [
			"bad",
			"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0",
			"WEBVTT\n\n00:00:00.000 --> 00:00:01.000",
		] {
			assert!(header(value).is_err());
		}
		let start = Timestamp::from_micros(0).unwrap();
		let end = Timestamp::from_micros(1_000_000).unwrap();
		for (id, settings, body) in [
			("id\ninjected", "", "body"),
			("", "align:start\n", "body"),
			("", "", "a\n\nb"),
		] {
			assert!(
				append(
					&mut String::new(),
					&Cue {
						start,
						end,
						id: id.into(),
						settings: settings.into(),
						text: body.into(),
					}
				)
				.is_err()
			);
		}
	}
}
