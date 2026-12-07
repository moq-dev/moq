//! WebVTT: a text rendition written as a `.vtt` file.
//!
//! [`Export`] writes one text rendition's cues (see [`text`](crate::container::text)) as a WebVTT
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
		let start = text::timestamp(start.trim()).map_err(Error::InvalidVtt)?;
		let end = text::timestamp(end.trim()).map_err(Error::InvalidVtt)?;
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
	#[cfg_attr(feature = "async", kio::wrapper)]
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
mod tests {
	use super::*;

	/// Parsed cue times are in microseconds, and a timestamp equals only one of its own scale.
	fn ms(value: u64) -> Timestamp {
		Timestamp::from_micros(value * 1000).unwrap()
	}

	#[test]
	fn frames_parse_into_cues() {
		let payload = "WEBVTT\r\nKind: captions\r\n\r\nNOTE a comment\r\n\r\nSTYLE\n::cue { color: red }\n\nintro\n00:01.000 --> 00:00:02.500 align:start   line:0\n<i>hello</i>\nthere\n\n00:00:03.000 --> 00:00:04.000\nnext\n\nNOTE-12\n00:00:05.000 --> 00:00:06.000\nlast\n";
		let cues = parse(payload).unwrap();
		assert_eq!(cues.len(), 3);
		assert_eq!(
			cues[0],
			Cue {
				start: ms(1000),
				end: ms(2500),
				id: "intro".into(),
				settings: "align:start line:0".into(),
				text: "<i>hello</i>\nthere".into(),
			}
		);
		assert_eq!(cues[1], Cue::new(ms(3000), ms(4000), "next"));
		// A cue identifier may start with a block keyword.
		assert_eq!(cues[2].id, "NOTE-12");
		assert!(parse("not webvtt").is_err());
		assert!(parse("WEBVTT\n\n00:00.000 --> bad\ntext").is_err());
	}

	#[test]
	fn segments_repeat_crossing_cues() {
		let cues = [
			Cue::new(ms(500), ms(2500), "crosses"),
			Cue::new(ms(2500), ms(3000), "second"),
		];
		assert_eq!(
			segment(&cues, ms(0)..ms(2000)).unwrap(),
			"WEBVTT\n\n00:00:00.500 --> 00:00:02.500\ncrosses\n\n"
		);
		assert_eq!(
			segment(&cues, ms(2000)..ms(4000)).unwrap(),
			"WEBVTT\n\n00:00:00.500 --> 00:00:02.500\ncrosses\n\n00:00:02.500 --> 00:00:03.000\nsecond\n\n"
		);
		assert_eq!(segment(&cues, ms(4000)..ms(6000)).unwrap(), HEADER);
	}

	#[test]
	fn parse_and_write_round_trip() {
		let cue = Cue {
			start: ms(61_001),
			end: ms(3_600_000),
			id: "7".into(),
			settings: "position:10%".into(),
			text: "a &amp; b\n<v Speaker 1>c".into(),
		};
		let mut file = HEADER.to_string();
		write(&mut file, &cue).unwrap();
		assert_eq!(parse(&file).unwrap(), [cue]);
	}

	/// A transcript exports each final segment once nothing before it can still change, and drops
	/// a segment its utterance left unfinished.
	#[tokio::test(start_paused = true)]
	async fn transcript_sidecar_writes_final_segments() {
		use crate::container::Frame;
		use crate::container::test_util::Live;

		let mut live = Live::text(hang::catalog::TextConfig::new(hang::catalog::TextFormat::Transcript));
		let mut export = Export::new(live.source().await, live.catalog_stream().await);
		let revision = |at: u64, id: u64, done: bool, end: f64, text: &str, keyframe: bool| {
			let start = at as f64 / 1000.0;
			let payload =
				format!(r#"{{"id":{id},"final":{done},"start":{start},"end":{end},"text":"{text}","speaker":1}}"#);
			Frame::new(Timestamp::from_millis(at).unwrap(), payload.into_bytes()).with_keyframe(keyframe)
		};
		let next = async |export: &mut Export<_>| {
			kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
				.await
				.map(|chunk| String::from_utf8(chunk.unwrap().unwrap().to_vec()).unwrap())
		};
		assert_eq!(next(&mut export).await.unwrap(), HEADER);

		live.track.write(revision(1000, 0, false, 1.2, "hel", true)).unwrap();
		assert!(next(&mut export).await.is_err());
		// A final segment goes out with its own frame, even with no later frame to settle it.
		live.track.write(revision(1000, 0, true, 1.5, "hello", false)).unwrap();
		assert_eq!(
			next(&mut export).await.unwrap(),
			"00:00:01.000 --> 00:00:01.500\n<v Speaker 2>hello\n\n"
		);
		live.track.write(revision(1000, 1, false, 1.1, "x", false)).unwrap();
		live.track.write(revision(1600, 1, false, 2.0, "wor", false)).unwrap();
		assert!(next(&mut export).await.is_err());
		// The utterance ends with segment 1 unfinished; the next one's final segment follows.
		live.track.cut(None).unwrap();
		live.track.write(revision(5000, 0, true, 5.5, "next", true)).unwrap();
		live.track.finish_in_place().unwrap();
		live.catalog.finish().unwrap();
		assert_eq!(
			next(&mut export).await.unwrap(),
			"00:00:05.000 --> 00:00:05.500\n<v Speaker 2>next\n\n"
		);
		assert!(export.next().await.unwrap().is_none());
	}
}
