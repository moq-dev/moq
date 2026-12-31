//! WebVTT: a text rendition written as a `.vtt` file.
//!
//! [`Export`] writes one text rendition's cues (see [`text`]) as a WebVTT
//! file, for a sidecar beside exported media. [`segment`] writes the cues showing during one span,
//! for a segmented exporter such as HLS.

use std::ops::Range;
use std::task::{Poll, ready};

use bytes::Bytes;
use moq_net::Timestamp;

use crate::catalog::Stream;
use crate::container::text::{self, Cue, Error, Reader};

/// The header every WebVTT file starts with.
pub const HEADER: &str = "WEBVTT\n\n";

/// Parse the cues of a self-contained WebVTT payload, such as a `vtt` rendition's frame.
///
/// Comment, style, and region blocks are skipped, so cues keep only their identifier, settings,
/// and text.
pub(crate) fn parse(payload: &str) -> Result<Vec<Cue>, Error> {
	let value = payload
		.trim_start_matches('\u{feff}')
		.replace("\r\n", "\n")
		.replace('\r', "\n");
	let mut blocks = value
		.split("\n\n")
		.map(|block| block.trim_matches('\n'))
		.filter(|block| !block.is_empty());
	let header = blocks.next().ok_or(Error::InvalidVtt("missing WEBVTT header"))?;
	let first = header.lines().next().unwrap_or_default();
	if first != "WEBVTT" && !first.starts_with("WEBVTT ") && !first.starts_with("WEBVTT\t") {
		return Err(Error::InvalidVtt("missing WEBVTT header"));
	}
	let mut cues = Vec::new();
	for block in blocks {
		let lines: Vec<&str> = block.lines().collect();
		// A block with a timing line first or after an identifier is a cue, whatever the identifier
		// (`NOTE-12` included). Comments, styles, and regions can't hold `-->`, so they are skipped
		// with the other blocks the format says to ignore.
		let timing = match lines.iter().position(|line| line.contains("-->")) {
			Some(index @ (0 | 1)) => index,
			_ => continue,
		};
		let id = if timing == 1 { lines[0] } else { "" };
		let (start, rest) = lines[timing]
			.split_once("-->")
			.ok_or(Error::InvalidVtt("missing cue timing"))?;
		let rest = rest.trim_start();
		let (end, settings) = rest.split_once([' ', '\t']).unwrap_or((rest, ""));
		// scan:allow(error-branch, edge): maps a backend's or library's error to ours
		let start = text::timestamp_kind(start.trim()).map_err(|error| match error {
			text::TimestampError::Invalid => Error::InvalidVtt("invalid inline timestamp"),
			text::TimestampError::Overflow => Error::Overflow,
		})?;
		// scan:allow(error-branch, edge): maps a backend's or library's error to ours
		let end = text::timestamp_kind(end.trim()).map_err(|error| match error {
			text::TimestampError::Invalid => Error::InvalidVtt("invalid inline timestamp"),
			text::TimestampError::Overflow => Error::Overflow,
		})?;
		if end <= start {
			continue;
		}
		cues.push(Cue {
			start,
			end,
			id: id.to_string(),
			settings: settings.split_whitespace().collect::<Vec<_>>().join(" "),
			text: lines[timing + 1..].join("\n"),
		});
	}
	Ok(cues)
}

/// Append one cue to a WebVTT file.
pub fn write(output: &mut String, cue: &Cue) -> Result<(), Error> {
	text::append(output, cue).map_err(Error::InvalidVtt)
}

/// A WebVTT segment holding every cue in `cues` that shows during `span`, whole, so a cue crossing
/// the span's edges repeats in each segment it overlaps.
pub fn segment<'a>(cues: impl IntoIterator<Item = &'a Cue>, span: Range<Timestamp>) -> Result<String, Error> {
	// An unscaled span is no time, so it is refused rather than read as one showing nothing.
	text::micros(span.start)
		.and(text::micros(span.end))
		.map_err(Error::InvalidVtt)?;
	let mut output = HEADER.to_string();
	for cue in cues.into_iter().filter(|cue| cue.overlaps(&span)) {
		write(&mut output, cue)?;
	}
	Ok(output)
}

/// Subscribe to one text rendition and write it as a WebVTT file.
///
/// Built from a [`Source`](crate::Source) and a catalog stream narrowed to the rendition (e.g. with
/// [`select::Text::name`](crate::select::Text::name)), it reads the first text rendition whose
/// format is `vtt`, `ttml`, `utf8`, or `transcript`, warning when several are listed, and keeps
/// reading it while the catalog lists it, even once a rendition sorting before it joins. The first
/// chunk is the header; each later chunk is one cue, written in start order once every cue starting
/// before it is final. A transcript writes only its final segments.
pub struct Export<S: Stream> {
	reader: Reader<S>,
	header: bool,
}

impl<S: Stream> Export<S> {
	/// Subscribe to `source` and write the rendition `catalog` lists.
	pub fn new(source: crate::Source, catalog: S) -> Self {
		Self {
			reader: Reader::new(source, catalog),
			header: false,
		}
	}

	/// Set how far behind the live edge the rendition is read: [`Delay::min`](crate::container::Delay::min)
	/// is where it starts, and [`Delay::max`](crate::container::Delay::max) how late a group may fall
	/// before it is skipped.
	pub fn with_delay(mut self, delay: crate::container::Delay) -> Self {
		self.reader = self.reader.with_delay(delay);
		self
	}

	/// The next chunk of the file, or `None` once the export ends.
	#[kio::wrapper]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Bytes>>> {
		if !self.header {
			self.header = true;
			return Poll::Ready(Ok(Some(Bytes::from_static(HEADER.as_bytes()))));
		}
		let Some(cue) = ready!(self.reader.poll_next(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		let mut output = String::new();
		write(&mut output, &cue)?;
		Poll::Ready(Ok(Some(output.into())))
	}
}

#[cfg(test)]
mod test;
