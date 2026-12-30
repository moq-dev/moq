//! Configuration the container exporters share.

use std::time::Duration;

/// How far behind the source an exporter runs, and so how late its media may arrive.
///
/// The same setting bounds how far back an export that joins a live broadcast starts, and how
/// late a stalled group may fall before it is skipped. The Matroska, FLV and MPEG-TS exporters
/// also hold each frame for it, releasing them on the source's clock; the MP4 ones write each
/// fragment as soon as it is complete.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Delay {
	/// As long as the source needs: a margin past the largest `delay + jitter` its catalog declares
	/// among the renditions muxed, counting at most a minute of it. The margin is 500 ms, or 1 s
	/// for MPEG-TS, whose send-ahead comes out of it.
	///
	/// A source that hands over its media in bursts, such as HLS segments, declares their span as
	/// `jitter`, which a shorter fixed delay would drop as late. The delay follows the catalog until
	/// the export writes its header and stays fixed from there.
	Auto,
	/// Exactly this long. Zero writes what is ready at once, and skips a stalled group as soon as a
	/// newer one is.
	Fixed(Duration),
	/// Without bound: start at the oldest group held, skip nothing for staleness, and write the
	/// media as fast as it arrives, as a recording wants. MPEG-TS plays out in real time, so its
	/// exporter refuses this.
	Unbounded,
}

impl Delay {
	/// The delay to start with, `margin` until a catalog sizes [`Self::Auto`], or `None` without a bound.
	pub(crate) fn bound(self, margin: Duration) -> Option<Duration> {
		match self {
			Self::Auto => Some(margin),
			Self::Fixed(delay) => Some(delay),
			Self::Unbounded => None,
		}
	}
}
