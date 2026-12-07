//! SubRip: a text rendition written as an `.srt` file.
//!
//! [`Export`] writes one text rendition's cues (see [`text`](crate::container::text)) as numbered
//! SubRip cues, for a sidecar beside exported media. WebVTT cue settings and identifiers have no
//! SubRip form and are dropped, and cue text keeps only the `<b>`, `<i>`, and `<u>` tags SubRip
//! players render.

use std::task::{Poll, ready};

use bytes::Bytes;

use crate::catalog::Stream;
use crate::container::text::{Cue, Error, Reader};

/// Append `cue` to a SubRip file as cue number `index`, counting from one.
pub fn write(output: &mut String, index: u64, cue: &Cue) -> Result<(), Error> {
	let micros = |value: moq_net::Timestamp| value.as_micros().map_err(|_| Error::Overflow);
	let start = micros(cue.start)? / 1000;
	// Millisecond precision: round the end up so a sub-millisecond cue stays positive.
	let end = micros(cue.end)?.div_ceil(1000).max(start + 1);
	let text = text(&cue.text);
	output.push_str(&format!("{index}\n{} --> {}\n", stamp(start), stamp(end)));
	output.push_str(if text.is_empty() { " " } else { &text });
	output.push_str("\n\n");
	Ok(())
}

fn stamp(millis: u128) -> String {
	format!(
		"{:02}:{:02}:{:02},{:03}",
		millis / 3_600_000,
		millis / 60_000 % 60,
		millis / 1000 % 60,
		millis % 1000
	)
}

/// Convert WebVTT cue text to SubRip: keep `<b>`, `<i>`, and `<u>`, drop every other tag (classes,
/// voices, timestamps, ruby), decode character references, and drop blank lines, which would end
/// the cue.
pub(crate) fn text(value: &str) -> String {
	let mut output = String::with_capacity(value.len());
	let mut rest = value;
	while let Some(at) = rest.find(['<', '&']) {
		output.push_str(&rest[..at]);
		rest = &rest[at..];
		if rest.starts_with('<') {
			let Some(close) = rest.find('>') else {
				// An unterminated tag runs to the end of the cue and shows nothing.
				rest = "";
				break;
			};
			let tag = &rest[1..close];
			let (slash, name) = tag.strip_prefix('/').map_or(("", tag), |name| ("/", name));
			let name = name.split(['.', ' ', '\t', '\n']).next().unwrap_or_default();
			if matches!(name, "b" | "i" | "u") {
				output.push_str(&format!("<{slash}{name}>"));
			}
			rest = &rest[close + 1..];
		} else {
			// The longest reference decoded is short, so the search stays linear in the text.
			let window = &rest.as_bytes()[1..rest.len().min(12)];
			let reference = window
				.iter()
				.position(|&byte| byte == b';')
				.map(|end| &rest[1..end + 1]);
			let decoded = match reference {
				Some("amp") => Some('&'),
				Some("lt") => Some('<'),
				Some("gt") => Some('>'),
				Some("nbsp") => Some('\u{a0}'),
				Some("lrm") => Some('\u{200e}'),
				Some("rlm") => Some('\u{200f}'),
				Some(number) => number
					.strip_prefix("#x")
					.or_else(|| number.strip_prefix("#X"))
					.and_then(|hex| u32::from_str_radix(hex, 16).ok())
					.or_else(|| number.strip_prefix('#').and_then(|value| value.parse().ok()))
					.and_then(char::from_u32),
				None => None,
			};
			match (decoded, reference) {
				(Some(c), Some(reference)) => {
					output.push(c);
					rest = &rest[reference.len() + 2..];
				}
				_ => {
					output.push('&');
					rest = &rest[1..];
				}
			}
		}
	}
	output.push_str(rest);
	output
		.lines()
		.map(str::trim_end)
		.filter(|line| !line.is_empty())
		.collect::<Vec<_>>()
		.join("\n")
}

/// Subscribe to one text rendition and write it as a SubRip file.
///
/// Reads the rendition as [`vtt::Export`](crate::container::vtt::Export) does; each chunk is one
/// numbered cue.
pub struct Export<S: Stream> {
	reader: Reader<S>,
	/// The number of the next cue.
	index: u64,
}

impl<S: Stream> Export<S> {
	/// Subscribe to `source` and write the rendition `catalog` lists.
	pub fn new(source: crate::Source, catalog: S) -> Self {
		Self {
			reader: Reader::new(source, catalog),
			index: 1,
		}
	}

	/// Set how far behind the live edge the rendition is read, as
	/// [`vtt::Export::with_delay`](crate::container::vtt::Export::with_delay) does.
	pub fn with_delay(mut self, delay: crate::container::Delay) -> Self {
		self.reader = self.reader.with_delay(delay);
		self
	}

	/// The next cue of the file, or `None` once the export ends.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<Bytes>>> {
		let Some(cue) = ready!(self.reader.poll_next(waiter))? else {
			return Poll::Ready(Ok(None));
		};
		let mut output = String::new();
		write(&mut output, self.index, &cue)?;
		self.index += 1;
		Poll::Ready(Ok(Some(output.into())))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use moq_net::Timestamp;

	fn ms(value: u64) -> Timestamp {
		Timestamp::from_millis(value).unwrap()
	}

	#[test]
	fn cues_convert_to_subrip() {
		let mut output = String::new();
		let mut cue = Cue::new(
			ms(3_723_004),
			ms(3_724_000),
			"<v Speaker 1><b.loud>a &amp; b</b> &lt;3 &#x263A;\n\n<00:00:01.000><c>c</c> & d",
		);
		cue.settings = "align:start".into();
		write(&mut output, 2, &cue).unwrap();
		assert_eq!(
			output,
			"2\n01:02:03,004 --> 01:02:04,000\n<b>a & b</b> <3 \u{263a}\nc & d\n\n"
		);
	}
}
