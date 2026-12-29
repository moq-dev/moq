//! Where a live video playlist opens beside its broadcast's audio.
//!
//! Every kind numbers its segments on one grid, but a video segment starts at the key frame before
//! its line, up to a GOP early, while audio starts at the line. Windows opening on the same number
//! would then lead with video no audio covers, which a player presents or seeks across. So a video
//! playlist opens at the first segment the listed audio covers. The rows before it stay in the
//! window, for recorders and for players holding an older playlist.

use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use super::super::{grid, segments};
use super::{Kind, Rendition};

/// The fewest segments a sliding playlist keeps rather than open beside the audio: players start three
/// target durations behind the live edge (RFC 8216 6.3.3). The audio slides too, so a video segment
/// starting before its line may never be covered, and a window of a few long GOPs would always list
/// one fewer.
const MIN_LISTED: usize = 3;

/// What bounds where a playlist opens.
struct Bounds {
	/// The segment the last playlist served opened at: none opens before it.
	front: Option<u64>,
	/// Where the listed audio starts.
	audio: Option<Duration>,
	/// How much later than a segment audio may start and still cover it.
	slack: Duration,
	/// The target duration: the most a playlist already served drops at once, and how far past the
	/// listed video audio may start and still be worth waiting for.
	target: Duration,
	/// The window already dropped its oldest segments, so it no longer opens where the media does.
	slid: bool,
}

impl Bounds {
	fn covered(&self, row: &segments::Row) -> bool {
		self.audio
			.is_none_or(|audio| start(row).saturating_add(self.slack) >= audio)
	}

	/// How many leading `rows` the playlist leaves out, never all of them.
	fn skip(&self, rows: &[&segments::Row]) -> usize {
		let from = match self.front {
			Some(front) => rows.partition_point(|row| row.segment < front),
			None => 0,
		};
		let from = from.min(rows.len().saturating_sub(1));
		if rows.get(from).is_none_or(|first| self.covered(first)) {
			return from;
		}
		// A gap after a skipped segment only accounts for that segment's own media.
		let Some(at) = rows.iter().position(|row| !row.stop && self.covered(row)) else {
			return from;
		};
		if self.slid && rows[at..].iter().filter(|row| !row.stop).count() < MIN_LISTED {
			return from;
		}
		// Audio that joined long after the video must not cut off whoever plays without it.
		match self.front.is_none() || start(rows[at]).saturating_sub(start(rows[from])) <= self.target {
			true => at.max(from),
			false => from,
		}
	}

	/// Whether the first playlist served should wait for a segment the audio covers. One is coming
	/// unless the audio is on another timeline.
	fn waits(&self, rows: &[&segments::Row]) -> bool {
		self.front.is_none()
			&& !rows.iter().any(|row| !row.stop && self.covered(row))
			&& rows
				.last()
				.zip(self.audio)
				.is_some_and(|(last, audio)| audio <= last.end.saturating_add(self.target))
	}
}

/// Where the row's media starts.
fn start(row: &segments::Row) -> Duration {
	super::super::span(row.media)
}

impl Rendition {
	/// `None` when nothing moves where the playlist opens: only live video opens beside audio.
	fn bounds(&self, window: &segments::Window, inherits: bool) -> Option<Bounds> {
		(self.kind == Kind::Video).then(|| Bounds {
			front: window.front,
			audio: self.fanout.audio_start().filter(|_| !window.ended),
			slack: self.segment / grid::SLACK,
			target: Duration::from_secs(self.target_duration),
			slid: window.slid || inherits,
		})
	}

	/// How many of the rows `inherited` and `window` list, in that order, the playlist leaves out.
	pub(super) fn uncovered(&self, inherited: &[(Arc<Rendition>, segments::Row)], window: &segments::Window) -> usize {
		let rows: Vec<_> = (inherited.iter().map(|(_, row)| row)).chain(&window.segments).collect();
		self.bounds(window, !inherited.is_empty())
			.map_or(0, |bounds| bounds.skip(&rows))
	}

	/// Ready once the window lists a segment to open the first playlist at, or won't.
	pub(super) fn poll_opens(&self, waiter: &kio::Waiter) -> Poll<()> {
		// Registered before the snapshots: more rows, or the audio going, may open it.
		self.live.observe(waiter);
		self.fanout.observe(waiter);
		let window = self.live.window();
		let rows: Vec<_> = window.segments.iter().collect();
		let waits = self.bounds(&window, false).is_some_and(|bounds| bounds.waits(&rows));
		match waits && window.failed.is_none() && !window.closed {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}
	}
}

#[cfg(test)]
mod test;
