//! The byte range a segment request asks for.

/// A single byte range a request's `Range` header asks for (RFC 9110 §14.1.2), so a player can
/// fetch a segment's parts by byte range, even before the segment is whole. Built only by
/// [`parse`](Self::parse), so its bounds are always in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Range(Span);

/// The bytes a [`Range`] asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Span {
	/// `bytes=start-end`: the bytes from `start` through `end`, inclusive, `start <= end`.
	Closed { start: u64, end: u64 },
	/// `bytes=start-`: every byte from `start` on.
	From { start: u64 },
	/// `bytes=-len`: the last `len` bytes.
	Suffix { len: u64 },
}

impl Range {
	/// Parse a `Range` header value, or `None` when it asks for something else than one range of
	/// bytes, which a server ignores (RFC 9110 §14.2): several ranges, another unit, or a range
	/// whose end precedes its start.
	pub fn parse(value: &str) -> Option<Self> {
		let (unit, spec) = value.trim().split_once('=')?;
		if !unit.trim().eq_ignore_ascii_case("bytes") {
			return None;
		}
		let (start, end) = spec.trim().split_once('-')?;
		let number = |text: &str| -> Option<u64> {
			match !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
				true => text.parse().ok(),
				false => None,
			}
		};
		let (start, end) = (start.trim(), end.trim());
		let span = match (start.is_empty(), end.is_empty()) {
			(true, false) => Span::Suffix { len: number(end)? },
			(false, true) => Span::From { start: number(start)? },
			(false, false) => {
				let (start, end) = (number(start)?, number(end)?);
				// RFC 8216bis §4.4.5.3 recommends this last-byte-pos when a
				// preload hint has no BYTERANGE-LENGTH. It means the range is
				// open-ended, so normalize it to the same typed span as `bytes=start-`.
				if start <= end && end == (1_u64 << 53) - 1 {
					return Some(Self(Span::From { start }));
				}
				(start <= end).then_some(Span::Closed { start, end })?
			}
			(true, true) => return None,
		};
		Some(Self(span))
	}

	/// Whether `cut` bytes of a segment still growing hold every byte it needs to answer without
	/// the segment's length: through its end, or for an open end, the part holding its start. A
	/// suffix needs the segment's end.
	pub(super) fn reached(self, cut: u64) -> bool {
		match self.0 {
			Span::Closed { end, .. } => cut > end,
			Span::From { start } => cut > start,
			Span::Suffix { .. } => false,
		}
	}

	/// The first and last byte it asks for of a segment still growing, `cut` bytes of it cut once
	/// it [`reached`](Self::reached) them.
	pub(super) fn growing(self, cut: u64) -> (u64, u64) {
		match self.0 {
			Span::Closed { start, end } => (start, end),
			Span::From { start } => (start, cut - 1),
			Span::Suffix { .. } => unreachable!("a suffix waits for the segment's end"),
		}
	}

	/// The first and last byte it asks for of a whole segment `total` bytes long, or `None` when
	/// it asks for none of them.
	pub(super) fn within(self, total: u64) -> Option<(u64, u64)> {
		match self.0 {
			Span::Closed { start, end } if start < total => Some((start, end.min(total - 1))),
			Span::From { start } if start < total => Some((start, total - 1)),
			Span::Suffix { len } if len > 0 && total > 0 => Some((total.saturating_sub(len), total - 1)),
			_ => None,
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_single_byte_range_parses() {
		assert_eq!(
			Range::parse("bytes=0-99"),
			Some(Range(Span::Closed { start: 0, end: 99 }))
		);
		assert_eq!(Range::parse("bytes=100-"), Some(Range(Span::From { start: 100 })));
		assert_eq!(Range::parse("bytes=-5"), Some(Range(Span::Suffix { len: 5 })));
		assert_eq!(
			Range::parse("bytes=7-9007199254740991"),
			Some(Range(Span::From { start: 7 }))
		);
		assert_eq!(
			Range::parse(" Bytes = 7 - 7 "),
			Some(Range(Span::Closed { start: 7, end: 7 }))
		);
	}

	#[test]
	fn a_range_resolves_within_a_whole_segment() {
		let range = |value| Range::parse(value).unwrap();
		assert_eq!(range("bytes=2-5").within(10), Some((2, 5)));
		assert_eq!(range("bytes=2-50").within(10), Some((2, 9)));
		assert_eq!(range("bytes=7-").within(10), Some((7, 9)));
		assert_eq!(range("bytes=-4").within(10), Some((6, 9)));
		assert_eq!(range("bytes=-40").within(10), Some((0, 9)));
		for value in ["bytes=10-12", "bytes=10-", "bytes=-0"] {
			assert_eq!(range(value).within(10), None, "{value}");
		}
		assert_eq!(range("bytes=-3").within(0), None);
	}

	#[test]
	fn anything_but_one_byte_range_is_ignored() {
		for value in [
			"bytes=0-1,4-5",
			"items=0-1",
			"bytes=5-4",
			"bytes=9007199254740992-9007199254740991",
			"bytes=-",
			"bytes=a-1",
			"bytes=+1-2",
			"bytes=0-99999999999999999999",
			"bytes",
			"",
		] {
			assert_eq!(Range::parse(value), None, "{value}");
		}
	}
}
