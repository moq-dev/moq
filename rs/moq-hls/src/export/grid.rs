//! Numbering a rendition's groups into HLS segments on the broadcast's join-interval grid.
//!
//! HLS numbers segments by position, so every edge and every reload has to derive the same
//! consecutive numbers from timestamps alone. The catalog's `sync.interval` fixes the
//! segment length, the smallest whole multiple of the interval that is at least [`MIN_SEGMENT`]
//! (see [`segment_length`]), which draws a grid line at every multiple of that length in pts.
//! Every rendition numbers its segments on it, so they share segment numbers while each cuts its
//! boundaries at its own groups.
//!
//! A group starts at its key on a timed track, or its first frame's pts where the session carries
//! no timeline, and ends where the next group starts. It belongs to one segment. A group starting on a line, or at most a sixteenth of a segment after one (the
//! slack), belongs to that line's segment, so a keyframe landing a little late, as timestamp jitter
//! or an NTSC GOP of 2,002 ms on a 2 s grid puts it, still starts that segment rather than leaving
//! it a gap of a few milliseconds. Any other group belongs to the next line if it contains it, so
//! segment N starts at the group containing pts N × length, and otherwise to the line it starts
//! after, `floor(start / length)`. A group off the grid is placed once its end is known, or sooner
//! once one of its own frames passes the next line, since it then contains that line: every frame
//! of its successor presents after all of its own. The segment before it completes then, not a
//! group later. A segment also completes once its newest group's GROUP_END reaches the next line,
//! since every later group then starts a later segment. A GROUP_END places no group: one arriving
//! before or after the successor would then place it differently on different edges. Groups are never split, since a segment
//! starting mid-GOP is not independent. A grid slot no group starts a segment in, because an
//! overrun or a pause skipped it, is listed as a gap, so the numbering never skips: on a 2s grid, a
//! group A = [0.5s, 7s) is segment 0, slots 1 and 2 are gaps, and a contiguous B = [7s, 7.2s)
//! starts segment 3. An edge joining at B derives that from B's timestamps, without A.
//!
//! A segment starts at its first group's start, or at its line when that group starts after it, as
//! a group resuming from a pause does, and a gap at its line; its `EXTINF` runs to the next
//! segment's start. Every segment then starts after the line before its own and ends at or before
//! the next, so every `EXTINF` fits twice the segment length, the target duration. These are grid
//! boundaries. When a declared long GOP fits the target, the rendition extends its listing into the
//! following slots to account for the media they already contain, without renumbering them.

use std::time::Duration;

use moq_net::Timestamp;

use super::playlist::Part;
use super::rendition::MAX_SEGMENT_GROUPS;

/// The shortest segment an export cuts (maintainer, 2026-11-03): a join interval shorter than this,
/// as an audio-only broadcast's group spacing is, packs whole intervals into each segment rather
/// than listing a segment per group.
pub(crate) const MIN_SEGMENT: Duration = Duration::from_secs(1);

/// The rules placing groups into segments and muxing them, bumped whenever a group may land in
/// another segment or a segment's bytes may differ from before, so a segment URL never names
/// different media on edges running different rules. Every segment tag leads with it (see
/// [`segments::tag`](super::segments::tag)), so an edge refuses another rules' URL at once.
///
/// 9 cuts each segment into fixed windows of its groups' timing no longer than [`MAX_PART`], and
/// places a group holding one frame time and no end past it as a pause.
pub(crate) const RULES: u32 = 9;

/// The longest part a segment is cut into: Low-Latency HLS plays a part behind the live edge, so
/// this bounds the latency parts add (maintainer, 2026-12-07).
pub(crate) const MAX_PART: Duration = Duration::from_millis(500);

/// The time each part of a segment `length` long spans: the length split into the fewest
/// equal steps no longer than [`MAX_PART`], so 2 s cuts into four 500 ms parts and 1.2 s into
/// three of 400 ms. It derives from the length alone, so every edge cuts alike.
pub(crate) fn part_step(length: Duration) -> Duration {
	let length = length.as_nanos().max(1);
	let parts = length.div_ceil(MAX_PART.as_nanos()).max(1);
	Duration::from_nanos(u64::try_from(length / parts).unwrap_or(u64::MAX))
}

/// How far past a line, as a fraction of the segment length, a group may start and still start that
/// line's segment: a sixteenth, at least a frame at 24 fps on the shortest segment.
pub(super) const SLACK: u32 = 16;

/// The segment length on a join interval of `interval`: the smallest whole multiple of it that is
/// at least [`MIN_SEGMENT`]. It derives from the interval alone, so every edge agrees, and a line
/// every segment starts at is also a line of the interval's own grid.
pub(crate) fn segment_length(interval: Duration) -> Duration {
	let interval = interval.as_nanos().max(1);
	let length = MIN_SEGMENT.as_nanos().div_ceil(interval).max(1) * interval;
	Duration::from_nanos(u64::try_from(length).unwrap_or(u64::MAX))
}

/// A segment's groups, by start, oldest first.
///
/// Starts are timestamps, so the groups a segment holds are listed rather than spanned: the keys
/// between two groups name none. A segment holding more groups than any request fetches (see
/// [`Rendition::max_groups`](super::rendition::Rendition::max_groups)) is never served, so past
/// that its groups are only counted: groups whose pts stalls in one segment cost no memory.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Groups {
	starts: Vec<u64>,
	/// Once the prefix fills, the total count and the true final start. VOD gap timing and
	/// retirement cuts still need to know which group came last.
	overflow: Option<(usize, u64)>,
}

impl Groups {
	/// The one group starting at `start`.
	pub fn one(start: u64) -> Self {
		Self {
			starts: vec![start],
			overflow: None,
		}
	}

	/// The groups starting at `starts`, oldest first.
	pub fn list(starts: impl IntoIterator<Item = u64>) -> Self {
		let mut groups = Self::default();
		for start in starts {
			groups.push(start, MAX_SEGMENT_GROUPS as usize + 1);
		}
		groups
	}

	/// The first group's start, or `None` for a gap.
	pub fn first(&self) -> Option<u64> {
		self.starts.first().copied()
	}

	/// The last group's start, listed or not, or `None` for a gap.
	pub fn last(&self) -> Option<u64> {
		self.overflow
			.map(|(_, last)| last)
			.or_else(|| self.starts.last().copied())
	}

	/// How many groups the segment holds, listed or not.
	pub fn len(&self) -> usize {
		self.overflow.map_or(self.starts.len(), |(count, _)| count)
	}

	/// The groups starting at or below `last`.
	pub fn through(&self, last: u64) -> Self {
		Self {
			starts: self.starts.iter().copied().take_while(|start| *start <= last).collect(),
			overflow: None,
		}
	}

	/// Each listed group's start, oldest first.
	#[cfg(test)]
	pub fn starts(&self) -> impl Iterator<Item = u64> + '_ {
		self.starts.iter().copied()
	}

	/// The start of the group at `index`, oldest first, if listed.
	pub fn get(&self, index: usize) -> Option<u64> {
		self.starts.get(index).copied()
	}

	/// The starts of the first `count` groups listed, or every one when it lists fewer.
	pub fn prefix(&self, count: usize) -> &[u64] {
		&self.starts[..count.min(self.starts.len())]
	}

	/// Add a group starting after every one held, counting it once the list is full.
	fn push(&mut self, start: u64, max_listed: usize) {
		if self.starts.len() < max_listed {
			self.starts.push(start);
		} else {
			self.overflow = Some((self.len() + 1, start));
		}
	}
}

/// When the frames of a segment's groups arrive, kept only as far as it decides which fixed windows
/// hold one, in decode order as [`moq_mux::container::fmp4::Parts`] cuts them.
///
/// A time is dropped once the times kept around it are within one step of each other: wherever the
/// windows start, at most one boundary falls between those two, so the time shares a window with one
/// of them. That loses no window and keeps about one time a step, however many frames a group holds.
/// A group's first time always stays, since a part opening on it opens on a keyframe.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Times {
	/// Nanoseconds, never decreasing within a group.
	at: Vec<u128>,
	/// Where each group's times end in `at`.
	ends: Vec<usize>,
	/// More than [`Times::MAX`] were needed, so nothing past the last one kept is known.
	full: bool,
}

impl Times {
	/// The most times kept for one segment, so a peer that never ends a group costs bounded memory.
	/// At a time a step this is over an hour of one open segment, where a catalog declares a join
	/// interval of seconds. Past it, the parts already listed stay and no later one is.
	pub(crate) const MAX: usize = 16 * 1024;

	/// Start the next group.
	fn begin(&mut self) {
		self.ends.push(self.at.len());
	}

	/// The newest group's next frame, in decode order, arrived for `at`.
	fn push(&mut self, at: u128, step: u128) {
		let first = match self.ends.as_slice() {
			[] => return,
			[_] => 0,
			[.., first, _] => *first,
		};
		if self.full {
			return;
		}
		// The cutter places a frame by the latest time up to it.
		let at = match self.at[first..].last() {
			Some(latest) if at <= *latest => return,
			_ => at,
		};
		while self.at.len() >= first + 2 && at - self.at[self.at.len() - 2] <= step {
			self.at.pop();
		}
		if self.at.len() < Self::MAX {
			self.at.push(at);
		} else {
			self.full = true;
		}
		*self.ends.last_mut().expect("a group began") = self.at.len();
	}

	/// Add every group of `later`.
	fn append(&mut self, later: &Self, step: u128) {
		let mut from = 0;
		for &end in &later.ends {
			self.begin();
			for &at in &later.at[from..end] {
				self.push(at, step);
			}
			from = end;
		}
		self.full |= later.full;
	}

	/// The times of the first `groups` groups.
	pub(crate) fn through(&self, groups: usize) -> Self {
		let ends = &self.ends[..groups.min(self.ends.len())];
		let kept = ends.last().copied().unwrap_or(0);
		Self {
			at: self.at[..kept].to_vec(),
			ends: ends.to_vec(),
			full: self.full && kept == self.at.len(),
		}
	}

	/// The parts a segment starting at `start` lists, one a window of `step` that holds a frame, as
	/// [`moq_mux::container::fmp4::Parts`] cuts them: each states the step, whatever its frames span.
	///
	/// `duration` is the segment's once it ended: its last part states what is left of it, up to a
	/// sixteenth of a step more, which would otherwise be a window of its own. While it is open, only
	/// the parts no later frame can join are listed.
	pub(crate) fn parts(&self, start: Timestamp, step: Duration, duration: Option<Duration>) -> Vec<Part> {
		let start = super::nanos(start);
		let width = step.as_nanos().max(1);
		let mut windows: Vec<(u128, bool)> = Vec::new();
		let mut latest = 0;
		let mut from = 0;
		for &end in &self.ends {
			for (index, at) in self.at[from..end].iter().enumerate() {
				latest = at.saturating_sub(start).max(latest);
				let window = latest / width;
				if windows.last().is_none_or(|(last, _)| *last != window) {
					windows.push((window, index == 0));
				}
			}
			from = end;
		}
		// Past the times kept, a later frame may join the last window known.
		let duration = duration.filter(|_| !self.full).map(|duration| duration.as_nanos());
		let last = latest.max(duration.unwrap_or(0)).saturating_sub(width / 16 + 1) / width;
		match duration {
			Some(_) => {
				for (window, _) in &mut windows {
					*window = (*window).min(last);
				}
				windows.dedup_by_key(|(window, _)| *window);
			}
			None => windows.retain(|(window, _)| *window < last),
		}
		let mut parts: Vec<_> = windows
			.iter()
			.map(|(_, independent)| Part {
				duration: step,
				independent: *independent,
				tag: None,
			})
			.collect();
		// Media outrunning its segment's duration by a window, as an overrunning GOP's does, leaves
		// none of it.
		if let (Some(part), Some((window, _)), Some(duration)) = (parts.last_mut(), windows.last(), duration)
			&& duration > window * width
			&& duration - window * width <= width + width / 16
		{
			part.duration = Duration::from_nanos_u128(duration - window * width);
		}
		parts
	}
}

/// Only a declared stop proves how much of the next slot this segment covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ContentEnd {
	Declared(Timestamp),
	Inferred(Timestamp),
}

impl ContentEnd {
	pub(super) fn timestamp(self) -> Timestamp {
		match self {
			Self::Declared(at) | Self::Inferred(at) => at,
		}
	}
}

/// One segment the grid completed, oldest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Slot {
	/// A segment holding groups.
	Media {
		/// The segment's number on the grid.
		segment: u64,
		/// Its groups, by start.
		groups: Groups,
		/// When its groups' frames arrive.
		times: Times,
		/// Its first group's place on the grid.
		pts: Timestamp,
		/// Its first group's first sample's pts, where its media starts.
		media: Timestamp,
		/// Where its `EXTINF` starts: its first group's pts, or its line when that group starts
		/// after it, as a group resuming from a pause in the slot it lands in does. The time from the
		/// line to the group heads the segment, as a gap's does, rather than trailing the segment
		/// before it.
		start: Timestamp,
		/// Where its `EXTINF` ends: the next segment's start.
		end: Timestamp,
		/// The last group's GROUP_END or marker, else the bound for timing its last sample.
		content: ContentEnd,
		/// Whether every group of its slot is known: the grid placed a group in an earlier slot
		/// first, or its first group starts at or before its line, so no earlier group shares it.
		/// A segment whose first group starts after its line may follow earlier groups of the same
		/// segment that only another edge saw.
		whole: bool,
	},
	/// A grid slot no group starts a segment in (`EXT-X-GAP`).
	Gap {
		/// The segment's number on the grid.
		segment: u64,
		/// Its line.
		pts: Timestamp,
		/// The next segment's start.
		end: Timestamp,
	},
	/// A group started before the one before it, as a publisher restarting its timeline on the
	/// same track does: what came before can't be numbered or muxed beside it.
	Reset,
}

/// A group seen but not yet placed: placing it needs its end, unless one of its frames passes the
/// next line first.
#[derive(Clone, Debug)]
struct Group {
	start: u64,
	/// Where the grid places it.
	pts: Timestamp,
	/// Its first frame's pts, where the media before it ends.
	media: Timestamp,
	/// Where its GROUP_END says its content ends, once known.
	stop: Option<Timestamp>,
	/// When its frames arrive.
	times: Times,
}

/// The segment collecting groups, completed once a group lands in a later one or its newest group
/// ends past the next line.
#[derive(Clone, Debug)]
struct Open {
	segment: u64,
	groups: Groups,
	times: Times,
	pts: Timestamp,
	media: Timestamp,
	whole: bool,
	/// Where its last group's content stops, if a discontinuity marker after it or its GROUP_END
	/// says, rather than where the next group starts.
	stop: Option<Timestamp>,
}

/// What preceded the current open segment, if anything since the last reset.
#[derive(Clone, Copy)]
enum Closed {
	/// Segment `u64` completed cleanly via `GROUP_END` (reached `line(segment + 1)`).
	Clean(u64),
	/// Continuity broke (optionally after emitting segment `last` as a gap). Remaining groups
	/// landing in `last` are discarded, and once one lands there `continuous` becomes true so the
	/// following segment starts continuously unless another break occurs.
	Broken { last: Option<u64>, continuous: bool },
}

/// Places one rendition's groups, fed in start order, into segments on a grid of one length.
pub(crate) struct Grid {
	/// The segment length in nanoseconds, at least one.
	length: u128,
	/// The [`part_step`] of that length, in nanoseconds.
	step: u128,
	/// How far past a line a group may start and still start that line's segment, in nanoseconds.
	slack: u128,
	/// The newest group, until its end places it.
	pending: Option<Group>,
	open: Option<Open>,
	/// The segment completed by its newest group's end, or the continuity-break state after a
	/// delivery gap, while no later segment has opened yet.
	closed: Option<Closed>,
	/// The newest group's pts, which the next must not precede.
	last: Option<Timestamp>,
	/// The most gaps listed for one skip: older ones would slide out of every playlist window.
	max_gaps: u64,
	/// One past the fetch limit, so even a cut through the entire prefix stays a gap.
	max_listed: usize,
}

impl Slot {
	/// The segment's number, or `None` for a [`Reset`](Self::Reset).
	pub fn segment(&self) -> Option<u64> {
		match self {
			Self::Media { segment, .. } | Self::Gap { segment, .. } => Some(*segment),
			Self::Reset => None,
		}
	}
}

impl Grid {
	/// Test a placement independently of a rendition's fetch limit.
	#[cfg(test)]
	fn new(length: Duration, max_gaps: usize) -> Self {
		Self::with_limit(length, max_gaps, MAX_SEGMENT_GROUPS)
	}

	/// List at most `max_gaps` gaps for one skip and one more start than a segment can fetch.
	pub fn with_limit(length: Duration, max_gaps: usize, max_groups: u64) -> Self {
		let step = part_step(length).as_nanos();
		let length = length.as_nanos().max(1);
		Self {
			length,
			step,
			slack: length / u128::from(SLACK),
			pending: None,
			open: None,
			closed: None,
			last: None,
			max_gaps: max_gaps as u64,
			max_listed: max_groups.min(MAX_SEGMENT_GROUPS) as usize + 1,
		}
	}

	/// The segment a group starting at `pts` and ending at `end` belongs to, or `None` while it
	/// needs an `end` it doesn't have.
	pub fn segment(&self, pts: Timestamp, end: Option<Timestamp>) -> Option<u64> {
		let pts = super::nanos(pts);
		let slot = pts / self.length;
		// Within the slack past a line, it starts that line's segment whatever it reaches.
		if pts - slot * self.length <= self.slack {
			return Some(slot as u64);
		}
		let line = (slot + 1) * self.length;
		let end = super::nanos(end?);
		Some(if end > line { slot + 1 } else { slot } as u64)
	}

	/// The open segment, which a later group, its newest group's end, or the track's end completes.
	pub fn open(&self) -> Option<u64> {
		self.open.as_ref().map(|open| open.segment)
	}

	/// The open segment, its groups so far, and whether they are every group of its slot (see
	/// [`Slot::Media`]'s `whole`).
	pub fn opened(&self) -> Option<(u64, &Groups, bool)> {
		self.open.as_ref().map(|open| (open.segment, &open.groups, open.whole))
	}

	/// When the frames of the open segment's groups so far arrive.
	pub fn open_times(&self) -> Option<&Times> {
		self.open.as_ref().map(|open| &open.times)
	}

	/// Where the open segment's first group starts, for deciding whether a predecessor already
	/// covered it. Its `EXTINF` can start earlier, at its line, but no media fills that time.
	pub fn open_start(&self) -> Option<Timestamp> {
		self.open.as_ref().map(|open| open.pts)
	}

	/// The groups of the open segment so far.
	pub fn open_groups(&self) -> Option<Groups> {
		self.open.as_ref().map(|open| open.groups.clone())
	}

	/// The oldest group no completed segment holds: the open segment's first, else the group
	/// waiting for its end.
	pub fn unplaced(&self) -> Option<u64> {
		let open = self.open.as_ref().and_then(|open| open.groups.first());
		open.or(self.pending.as_ref().map(|group| group.start))
	}

	/// Whether a segment numbered `start` or later waits to be completed: one is open, or a group
	/// waits for its end, which may place it in the segment after the one it starts in.
	pub fn waiting(&self, start: u64) -> bool {
		self.open.as_ref().is_some_and(|open| open.segment >= start)
			|| (self.pending.as_ref())
				.is_some_and(|group| super::nanos(group.pts) / self.length + 1 >= u128::from(start))
	}

	/// Drop the open and pending groups after a continuity break, returning any open segment as a
	/// gap so no bytes from the unproven state remain servable while keeping `closed` aligned so
	/// later segments still list intermediate gaps and remaining groups of the broken slot are
	/// discarded without resetting the playlist window.
	pub fn break_continuity(&mut self) -> Vec<Slot> {
		let mut slots = Vec::new();
		let last = if let Some(open) = self.open.take() {
			slots.push(Slot::Gap {
				segment: open.segment,
				pts: self.start(open.segment, open.pts),
				end: self.line(open.segment + 1),
			});
			Some(open.segment)
		} else {
			match self.closed {
				Some(Closed::Clean(segment)) => Some(segment),
				Some(Closed::Broken { last, .. }) => last,
				None => None,
			}
		};
		self.pending = None;
		self.closed = Some(Closed::Broken {
			last,
			continuous: false,
		});
		slots
	}

	/// Where segment `segment`, whose first group starts at `pts`, starts its `EXTINF`: that group,
	/// or its line when the group starts after it.
	///
	/// Every `EXTINF` then fits twice the segment length, the target duration: a segment's first
	/// group contains its line or starts after it, so the segment starts after the line before its
	/// own, and it ends where the next starts, at or before the next line. A gap runs from its line
	/// to the next start, at most one length. Only a final segment whose content runs past the next
	/// line can exceed it.
	pub(crate) fn start(&self, segment: u64, pts: Timestamp) -> Timestamp {
		let line = self.line(segment);
		if super::nanos(pts) > super::nanos(line) {
			line
		} else {
			pts
		}
	}

	/// The pts of line `segment`.
	fn line(&self, segment: u64) -> Timestamp {
		super::timestamp((segment as u128).saturating_mul(self.length))
	}

	/// The group keyed `start` is placed at `pts`, after every group already fed, and its first
	/// frame is at `media`, which ends the content before it. Returns the segments it completes.
	pub fn group(&mut self, start: u64, pts: Timestamp, media: Timestamp) -> Vec<Slot> {
		let mut out = Vec::new();
		// A group starting before the one before it, even within one slot, can't share a segment
		// or a numbering with what came before, since its media would run backwards.
		if self.last.replace(pts).is_some_and(|last| pts < last) {
			self.pending = None;
			self.open = None;
			self.closed = None;
			out.push(Slot::Reset);
		}
		if let Some(pending) = self.pending.take() {
			let segment = self.segment(pending.pts, Some(pts)).expect("bounded");
			self.place(pending, segment, &mut out);
		}
		let mut times = Times::default();
		times.begin();
		let group = Group {
			start,
			pts,
			media,
			stop: None,
			times,
		};
		// A group starting on a line, or within the slack past one, needs no end to place, so the
		// segment before it completes now.
		match self.segment(pts, None) {
			Some(segment) => self.place(group, segment, &mut out),
			None => self.pending = Some(group),
		}
		out
	}

	/// The newest group's next frames, in decode order, arrive for `times`, in nanoseconds.
	pub fn extend(&mut self, times: &[u128]) {
		let newest = match (&mut self.pending, &mut self.open) {
			(Some(group), _) => &mut group.times,
			// A group past the listed ones leaves its segment a gap, which lists no part.
			(None, Some(open)) if open.groups.overflow.is_none() => &mut open.times,
			_ => return,
		};
		for at in times {
			newest.push(*at, self.step);
		}
	}

	/// A frame of the newest group starts at `pts`. Once that is past the line after the group's
	/// start, the group contains the line, so it is placed in that line's segment now rather than
	/// when its end is known: the same segment its end would give it. Returns the segments it
	/// completes.
	pub fn reach(&mut self, pts: Timestamp) -> Vec<Slot> {
		let mut out = Vec::new();
		let length = self.length;
		let line = |group: &Group| super::nanos(group.pts) / length + 1;
		let passed = |group: &mut Group| super::nanos(pts) > line(group) * length;
		if let Some(pending) = self.pending.take_if(passed) {
			let segment = line(&pending) as u64;
			self.place(pending, segment, &mut out);
		}
		out
	}

	/// The newest group ends at `at`, as its GROUP_END says, so no later group starts before it and
	/// its content stops there, whatever completes its segment. Completes that segment once `at`
	/// reaches the next line, since every later group then starts a later segment: the segment its
	/// successor would complete. A group waiting to be placed is left to its successor or its frames,
	/// as on an edge whose GROUP_END arrives after the successor. Returns the segments it completes.
	pub fn end(&mut self, at: Timestamp) -> Vec<Slot> {
		let mut out = Vec::new();
		if !self.declare(at) {
			return out;
		}
		let reached =
			(self.open.as_ref()).is_some_and(|open| super::nanos(at) >= super::nanos(self.line(open.segment + 1)));
		if reached && let Some(open) = self.open.take() {
			let segment = open.segment;
			let end = self.line(segment + 1);
			out.push(self.media(open, end, ContentEnd::Declared(at)));
			self.closed = Some(Closed::Clean(segment));
		}
		out
	}

	/// The next group is placed at `pts` and its first frame is at `media`, before it is known to hold
	/// content or mark a pause. Returns the segments either completes alike, so none waits to learn
	/// which: feed it to [`group`](Self::group) or [`stop`](Self::stop) once known.
	pub fn next(&mut self, pts: Timestamp, media: Timestamp) -> Vec<Slot> {
		let mut out = Vec::new();
		if self.last.is_some_and(|last| pts < last || media < last) {
			return out;
		}
		let bounded = |group: &Group| self.segment(group.pts, Some(pts)) == self.segment(group.pts, Some(media));
		if !self.pending.as_ref().is_none_or(bounded) {
			return out;
		}
		if let Some(pending) = self.pending.take() {
			let segment = self.segment(pending.pts, Some(pts)).expect("bounded");
			self.place(pending, segment, &mut out);
		}
		self.complete(pts, media, &mut out);
		out
	}

	/// Complete the open segment at its line once whatever follows its content is placed at `pts`, on
	/// the line or after it, and presents at `media`, within the slack past it. Any further past the
	/// line, only media leaves the time up to it to the next segment.
	fn complete(&mut self, pts: Timestamp, media: Timestamp, out: &mut Vec<Slot>) {
		let (length, slack) = (self.length, self.slack);
		let ends = |open: &mut Open| {
			let line = u128::from(open.segment + 1) * length;
			super::nanos(pts) >= line && super::nanos(media) <= line + slack
		};
		if let Some(open) = self.open.take_if(ends) {
			self.closed = Some(Closed::Clean(open.segment));
			let end = self.line(open.segment + 1);
			let content = open.stop.map_or(ContentEnd::Inferred(media), ContentEnd::Declared);
			out.push(self.media(open, end, content));
		}
	}

	/// The newest group ends at `at`, as its GROUP_END says: its content stops there, without
	/// completing any segment early. Returns whether that group is placed.
	pub fn declare(&mut self, at: Timestamp) -> bool {
		if let Some(pending) = self.pending.as_mut() {
			pending.stop = Some(at);
			return false;
		}
		if let Some(open) = self.open.as_mut() {
			open.stop = Some(at);
		}
		true
	}

	/// Whether the newest group waits for its end to be placed, which [`reach`](Self::reach) may
	/// settle early.
	pub fn pending(&self) -> bool {
		self.pending.is_some()
	}

	/// A discontinuity marker at `at` stopped the content: the newest group ends there rather than
	/// where the next group starts, unless its GROUP_END said first, as the fragment reads it.
	/// Returns the segments it completes: at the line, one it stops there or within the slack past
	/// it, as media starting there would.
	pub fn stop(&mut self, at: Timestamp) -> Vec<Slot> {
		let mut out = Vec::new();
		if let Some(pending) = self.pending.take() {
			let segment = self.segment(pending.pts, Some(at)).expect("bounded");
			self.place(pending, segment, &mut out);
		}
		self.complete(at, at, &mut out);
		if let Some(open) = self.open.as_mut() {
			open.stop.get_or_insert(at);
		}
		out
	}

	/// The track ended, its last group's last frame starting at `reach` and its content ending at
	/// `end`, when known, unless a marker stopped it first. Returns the segments left.
	pub fn finish(&mut self, reach: Option<Timestamp>, end: Option<Timestamp>) -> Vec<Slot> {
		let mut out = Vec::new();
		if let Some(pending) = self.pending.take() {
			// The last group spans to its last frame: without one, it reaches no further line.
			let segment = self
				.segment(pending.pts, Some(reach.unwrap_or(pending.pts)))
				.expect("bounded");
			self.place(pending, segment, &mut out);
		}
		if let Some(open) = self.open.take() {
			let end = [open.stop, end, reach]
				.into_iter()
				.flatten()
				.find(|end| super::nanos(*end) > super::nanos(open.pts))
				.unwrap_or(open.pts);
			out.push(self.media(open, end, ContentEnd::Inferred(end)));
		}
		out
	}

	/// Where segment `next` starts when the next group placed starts at `pts` in `segment`: there,
	/// or at its line when it is a gap before it.
	fn boundary(&self, next: u64, segment: u64, pts: Timestamp) -> Timestamp {
		match next == segment {
			true => self.start(segment, pts),
			false => self.line(next),
		}
	}

	/// The completed segment `open`, its `EXTINF` ending at `end` and its content at `content`.
	fn media(&self, open: Open, end: Timestamp, content: ContentEnd) -> Slot {
		Slot::Media {
			segment: open.segment,
			start: self.start(open.segment, open.pts),
			groups: open.groups,
			times: open.times,
			pts: open.pts,
			media: open.media,
			end,
			content,
			whole: open.whole,
		}
	}

	/// Place `group` in `segment`, completing the open segment and the gaps before it when it is a
	/// later one.
	fn place(&mut self, group: Group, segment: u64, out: &mut Vec<Slot>) {
		// The newest segment before this group's, and whether no delivery break separated them.
		let (before, continuous) = match self.open.take() {
			Some(mut open) if segment == open.segment => {
				open.groups.push(group.start, self.max_listed);
				if open.groups.overflow.is_none() {
					open.times.append(&group.times, self.step);
				}
				// The content resumed within the segment, so it runs to whatever ends this group.
				open.stop = group.stop;
				self.open = Some(open);
				return;
			}
			Some(open) if segment > open.segment => {
				let previous = open.segment;
				let content = open
					.stop
					.map_or(ContentEnd::Inferred(group.media), ContentEnd::Declared);
				let end = self.boundary(previous + 1, segment, group.pts);
				out.push(self.media(open, end, content));
				(Some(previous), true)
			}
			Some(_) => {
				out.push(Slot::Reset);
				(None, false)
			}
			None => match self.closed.take() {
				Some(Closed::Clean(closed)) if segment <= closed => {
					out.push(Slot::Reset);
					(None, false)
				}
				Some(Closed::Clean(closed)) => (Some(closed), true),
				Some(Closed::Broken { last: Some(closed), .. }) if segment == closed => {
					// This segment was already emitted as a gap when continuity broke. Discard
					// remaining groups of the broken slot without resetting the window, and note
					// that continuity resumes before the next segment unless another break occurs.
					self.closed = Some(Closed::Broken {
						last: Some(closed),
						continuous: true,
					});
					return;
				}
				Some(Closed::Broken { last: Some(closed), .. }) if segment < closed => {
					out.push(Slot::Reset);
					(None, false)
				}
				Some(Closed::Broken { last, continuous }) => (last, continuous),
				None => (None, false),
			},
		};
		if let Some(before) = before {
			let first = (before + 1).max(segment.saturating_sub(self.max_gaps));
			for gap in first..segment {
				out.push(Slot::Gap {
					segment: gap,
					pts: self.line(gap),
					end: self.boundary(gap + 1, segment, group.pts),
				});
			}
		}
		// Seen first (or right after a continuity break), it starts its segment only if it starts
		// at or before the line, since a group starting after the line may follow earlier ones of
		// the same segment.
		let whole = continuous || super::nanos(group.pts) <= super::nanos(self.line(segment));
		self.open = Some(Open {
			segment,
			groups: Groups::one(group.start),
			times: group.times,
			pts: group.pts,
			media: group.media,
			whole,
			stop: group.stop,
		});
	}
}

#[cfg(test)]
mod model;

#[cfg(test)]
mod test {
	use super::*;

	/// Even a caller above the global limit cannot grow the list past one extra group.
	#[test]
	fn an_overfull_segment_counts_its_groups_past_the_list() {
		let mut grid = Grid::with_limit(Duration::from_secs(3600), 256, u64::MAX);
		for start in 0..65_547 {
			assert!(grid.group(start, ms(0), ms(0)).is_empty());
		}
		let (_, groups, _) = grid.opened().unwrap();
		assert_eq!(groups.len(), 65_547);
		assert_eq!(groups.starts.len(), 65_537);
		assert_eq!(groups.last(), Some(65_546));
	}

	fn ms(ms: u64) -> Timestamp {
		Timestamp::from_millis(ms).unwrap()
	}

	const STEP: Duration = Duration::from_millis(500);

	/// Feed `groups` of frame times, in milliseconds.
	fn times(groups: &[Vec<u64>]) -> Times {
		let mut times = Times::default();
		for group in groups {
			times.begin();
			for at in group {
				times.push(u128::from(*at) * 1_000_000, STEP.as_nanos());
			}
		}
		times
	}

	/// The parts of a segment starting at zero as `(duration in ms, independent)`.
	fn listed_parts(times: &Times, duration: Option<u64>) -> Vec<(u64, bool)> {
		(times.parts(ms(0), STEP, duration.map(Duration::from_millis)).iter())
			.map(|part| (part.duration.as_millis() as u64, part.independent))
			.collect()
	}

	/// However long a group runs, its first windows stay listed, and what it costs follows its time
	/// rather than its frames.
	#[test]
	fn a_long_group_lists_every_window() {
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		let minutes = 10;
		for at in (0..minutes * 60_000).step_by(16) {
			grid.extend(&[at * 1_000_000]);
		}
		let times = grid.open_times().unwrap();
		let windows = minutes as usize * 120;
		assert!(times.at.len() <= 2 * windows, "{} times", times.at.len());
		// The last window may still take a frame.
		assert_eq!(times.parts(ms(0), STEP, None).len(), windows - 1);
	}

	/// A group that never ends costs bounded memory, and keeps the parts it listed first.
	#[test]
	fn an_endless_group_keeps_its_first_parts() {
		let far = 2 * Times::MAX as u64;
		let times = times(&[(0..far).map(|second| second * 1_000).collect()]);
		assert_eq!(times.at.len(), Times::MAX);
		let open = listed_parts(&times, None);
		assert_eq!(open.len(), Times::MAX - 1, "the last one known may still take a frame");
		assert_eq!(listed_parts(&times, Some(far * 1_000)), open);
	}

	/// A last window no longer than a sixteenth of a step joins the one before it.
	#[test]
	fn a_segments_tail_joins_its_last_part() {
		let times = times(&[vec![0, 500]]);
		assert_eq!(listed_parts(&times, None), []);
		assert_eq!(listed_parts(&times, Some(510)), [(510, true)]);
		assert_eq!(listed_parts(&times, Some(531)), [(531, true)]);
		assert_eq!(listed_parts(&times, Some(600)), [(500, true), (100, false)]);
		// It ends at its last frame, as an untimed last sample leaves it, or before.
		let times = self::times(&[vec![0, 500, 900]]);
		assert_eq!(listed_parts(&times, Some(900)), [(500, true), (400, false)]);
		assert_eq!(listed_parts(&times, Some(400)), [(500, true), (500, false)]);
	}

	/// Cutting a segment short of a group drops that group's windows with it.
	#[test]
	fn times_are_cut_with_their_groups() {
		let times = times(&[vec![0, 200, 400], vec![500, 800, 1_100, 1_490]]);
		assert_eq!(listed_parts(&times, None), [(500, true), (500, true)]);
		assert_eq!(listed_parts(&times.through(1), None), []);
		assert_eq!(listed_parts(&times.through(1), Some(500)), [(500, true)]);
	}

	/// The next group's start completes a segment alike whether it then holds media or marks a pause.
	#[test]
	fn a_segment_completes_before_its_successor_is_known() {
		let starts = [0, 60, 500, 1_700, 2_000, 2_060, 2_300, 3_900, 4_000, 4_100, 6_200];
		let run = |starts: &[u64], pause: Option<u64>, end: Option<u64>, early: bool| {
			let mut grid = Grid::new(Duration::from_secs(2), 256);
			let mut slots = Vec::new();
			for &start in starts {
				if early {
					slots.extend(grid.next(ms(start), ms(start)));
				}
				slots.extend(match Some(start) == pause {
					true => grid.stop(ms(start)),
					false => grid.group(start, ms(start), ms(start)),
				});
			}
			slots.extend(grid.finish(None, end.map(ms)));
			let content = |slot: &Slot| match slot {
				Slot::Media { content, .. } => content.timestamp().as_millis().ok(),
				_ => None,
			};
			let contents: Vec<_> = slots.iter().map(content).collect();
			(listed(slots), contents)
		};
		for (i, &first) in starts.iter().enumerate() {
			for (j, &second) in starts.iter().enumerate().skip(i + 1) {
				for &third in &starts[j + 1..] {
					// Ending on a pause, nothing after it says where the segment before it ends.
					for (pause, end) in [(None, Some(9_000)), (Some(second), Some(9_000)), (Some(third), None)] {
						let groups = [first, second, third];
						let late = run(&groups, pause, end, false);
						assert_eq!(run(&groups, pause, end, true), late, "{groups:?} pausing at {pause:?}");
					}
				}
			}
		}
	}

	/// A slot as `(segment, groups, EXTINF start ms, end ms)`, with no groups for a gap.
	type Listed = (u64, std::ops::Range<u64>, u64, u64);

	fn listed(slots: Vec<Slot>) -> Vec<Listed> {
		slots
			.into_iter()
			.map(|slot| match slot {
				Slot::Media {
					segment,
					groups,
					start,
					end,
					..
				} => (
					segment,
					groups.first().unwrap()..groups.last().unwrap() + 1,
					start.as_millis().unwrap() as u64,
					end.as_millis().unwrap() as u64,
				),
				Slot::Gap { segment, pts, end } => (
					segment,
					0..0,
					pts.as_millis().unwrap() as u64,
					end.as_millis().unwrap() as u64,
				),
				Slot::Reset => panic!("unexpected reset"),
			})
			.collect()
	}

	/// Feed groups starting at `starts` ms, numbered from zero, then end the track at `end` ms.
	fn run(length_ms: u64, starts: &[u64], end: u64) -> Vec<Listed> {
		let mut grid = Grid::new(Duration::from_millis(length_ms), 256);
		let mut slots = Vec::new();
		for (sequence, start) in starts.iter().enumerate() {
			slots.extend(grid.group(sequence as u64, ms(*start), ms(*start)));
		}
		slots.extend(grid.finish(Some(ms(end)), Some(ms(end))));
		listed(slots)
	}

	/// Each case: segment length, group starts, content end, and the segments listed.
	#[test]
	fn segmentation() {
		#[expect(clippy::type_complexity, reason = "a table of plain tuples reads best inline")]
		let cases: &[(&str, u64, &[u64], u64, &[Listed])] = &[
			(
				"regular GOPs on the grid",
				2000,
				&[0, 2000, 4000],
				6000,
				&[(0, 0..1, 0, 2000), (1, 1..2, 2000, 4000), (2, 2..3, 4000, 6000)],
			),
			(
				"GOPs off the grid start at the group containing each line",
				2000,
				&[500, 1900, 3800, 5700],
				7600,
				&[
					(0, 0..1, 0, 1900),
					(1, 1..2, 1900, 3800),
					(2, 2..3, 3800, 5700),
					(3, 3..4, 5700, 7600),
				],
			),
			(
				"short groups pack into their slot",
				2000,
				&[0, 500, 1000, 1500, 2000, 2500],
				3000,
				&[(0, 0..4, 0, 2000), (1, 4..6, 2000, 3000)],
			),
			(
				"unequal GOPs, one containing no line joining the one before",
				2000,
				&[0, 1000, 2600, 3200, 6000],
				8000,
				&[
					(0, 0..1, 0, 1000),
					(1, 1..3, 1000, 3200),
					(2, 3..4, 3200, 6000),
					(3, 4..5, 6000, 8000),
				],
			),
			(
				"an overrun lists its first line and the slots it covers as gaps",
				2000,
				&[0, 7000, 7200],
				8000,
				&[
					(0, 0..1, 0, 2000),
					(1, 0..0, 2000, 4000),
					(2, 0..0, 4000, 6000),
					(3, 1..3, 6000, 8000),
				],
			),
			(
				"an overrun followed by a group starting on a line",
				2000,
				&[0, 6000],
				8000,
				&[
					(0, 0..1, 0, 2000),
					(1, 0..0, 2000, 4000),
					(2, 0..0, 4000, 6000),
					(3, 1..2, 6000, 8000),
				],
			),
			(
				"a pause ending between lines",
				2000,
				&[0, 500, 7300],
				8000,
				&[
					(0, 0..1, 0, 500),
					(1, 1..2, 500, 4000),
					(2, 0..0, 4000, 6000),
					(3, 2..3, 6000, 8000),
				],
			),
			(
				"a pause resuming past its slot's line times that segment from the line",
				2000,
				&[200, 5990],
				5995,
				&[(1, 0..1, 200, 4000), (2, 1..2, 4000, 5995)],
			),
			(
				"a group starting just past a line starts that line's segment",
				2000,
				&[0, 2030, 4000],
				6000,
				&[(0, 0..1, 0, 2000), (1, 1..2, 2000, 4000), (2, 2..3, 4000, 6000)],
			),
			(
				"a pause ending past the next line",
				2000,
				&[0, 2000, 9000],
				10000,
				&[
					(0, 0..1, 0, 2000),
					(1, 1..2, 2000, 4000),
					(2, 0..0, 4000, 6000),
					(3, 0..0, 6000, 8000),
					(4, 2..3, 8000, 10000),
				],
			),
		];
		for (name, interval, starts, end, expected) in cases {
			assert_eq!(run(*interval, starts, *end), *expected, "{name}");
		}
	}

	/// Parts are the fewest equal steps of a segment no longer than 500 ms.
	#[test]
	fn parts_split_a_segment_into_equal_steps() {
		for (length, step) in [
			(1_000, 500_000),
			(1_200, 400_000),
			(1_998, 499_500),
			(2_000, 500_000),
			(2_500, 500_000),
			(3_000, 500_000),
		] {
			assert_eq!(
				part_step(Duration::from_millis(length)),
				Duration::from_micros(step),
				"{length} ms"
			);
		}
		assert_eq!(part_step(Duration::from_millis(400)), Duration::from_millis(400));
	}

	/// A delivery break discards open and pending state without duplicating slots, refuses
	/// post-break segments that start past their grid line, preserves intermediate gap numbering,
	/// and resumes whole segments once a group starts on or before its grid line.
	#[test]
	fn continuity_break_invalidates_open_state_until_a_boundary() {
		let mut grid = Grid::new(Duration::from_secs(2), 16);
		assert!(grid.group(0, ms(0), ms(0)).is_empty());
		assert_eq!(grid.group(2_000, ms(2_000), ms(2_000)).len(), 1);
		// Open segment 1 holds 2.0 s; 3.5 s is pending in the same slot.
		assert!(grid.group(3_500, ms(3_500), ms(3_500)).is_empty());
		let gaps = grid.break_continuity();
		assert!(matches!(gaps.as_slice(), [Slot::Gap { segment: 1, .. }]));
		// 4.1 s is within slack past line 2 (4.0 s), so after a break segment 2 is not whole.
		assert!(grid.group(4_100, ms(4_100), ms(4_100)).is_empty());
		assert!(matches!(grid.opened(), Some((2, _, false))));
		// 6.0 s closes unwhole segment 2 and opens whole segment 3.
		let slots = grid.group(6_000, ms(6_000), ms(6_000));
		assert!(matches!(
			slots.as_slice(),
			[Slot::Media {
				segment: 2,
				whole: false,
				..
			}]
		));
		assert!(matches!(grid.opened(), Some((3, _, true))));
		// Another break followed by a skip to 10.0 s emits gap 3 on break and gap 4 on resume.
		let gaps = grid.break_continuity();
		assert!(matches!(gaps.as_slice(), [Slot::Gap { segment: 3, .. }]));
		let slots = grid.group(10_000, ms(10_000), ms(10_000));
		assert!(matches!(slots.as_slice(), [Slot::Gap { segment: 4, .. }]));
		assert!(matches!(grid.opened(), Some((5, _, true))));
	}

	/// Segments are whole intervals at least a second long: 20 ms audio groups pack into 1 s
	/// segments, an odd 300 ms interval into 1.2 s ones, and a 2 s GOP stays 2 s.
	#[test]
	fn segments_are_whole_intervals_of_at_least_a_second() {
		for (interval, length) in [
			(20, 1000),
			(300, 1200),
			(999, 1998),
			(1000, 1000),
			(2000, 2000),
			(2500, 2500),
		] {
			assert_eq!(
				segment_length(Duration::from_millis(interval)),
				Duration::from_millis(length),
				"{interval} ms"
			);
		}
		assert_eq!(
			segment_length(Duration::from_nanos(333_333_333)),
			Duration::from_nanos(999_999_999 + 333_333_333)
		);
		assert_eq!(segment_length(Duration::ZERO), MIN_SEGMENT);
	}

	/// Every `EXTINF` fits the target duration, twice the segment length (RFC 8216 4.3.3.1), across
	/// GOPs within the interval, overruns, pauses, and groups resuming just past a line, for edges
	/// joining at any group. Only a final segment can reach past two lengths, by its last frame.
	#[test]
	fn every_extinf_fits_the_target() {
		// A small LCG, so the cases are the same on every run.
		let mut seed: u64 = 0x5eed;
		let mut next = move |below: u64| {
			seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
			(seed >> 33) % below.max(1)
		};
		for interval in [20u64, 300, 999, 2_000, 3_000] {
			let length = segment_length(Duration::from_millis(interval)).as_millis() as u64;
			let target = (2 * length).div_ceil(1_000);
			for _ in 0..50 {
				let mut starts = vec![next(length)];
				for _ in 0..60 {
					let last = *starts.last().unwrap();
					let step = match next(10) {
						// A GOP within the interval.
						0..=5 => 1 + next(interval),
						// An overrun: a group longer than the interval.
						6 => interval + next(3 * length),
						// A pause.
						7 => length + next(5 * length),
						// A group resuming just past a line, or on it.
						_ => (last / length + 1 + next(3)) * length + next(4) - last,
					};
					starts.push(last + step.max(1));
				}
				let end = starts.last().unwrap() + 1;
				for join in [0, 1, starts.len() / 2] {
					let mut grid = Grid::new(Duration::from_millis(length), 256);
					let mut slots = Vec::new();
					for (sequence, start) in starts.iter().enumerate().skip(join) {
						slots.extend(grid.group(sequence as u64, ms(*start), ms(*start)));
					}
					slots.extend(grid.finish(Some(ms(end - 1)), Some(ms(end))));
					// Frames read before the next group starts, in any order, list the same
					// segments, only sooner.
					let mut early = Grid::new(Duration::from_millis(length), 256);
					let mut early_slots = Vec::new();
					for (sequence, start) in starts.iter().enumerate().skip(join) {
						early_slots.extend(early.group(sequence as u64, ms(*start), ms(*start)));
						let until = starts.get(sequence + 1).copied().unwrap_or(end);
						for _ in 0..3 {
							early_slots.extend(early.reach(ms(start + next(until - start))));
						}
					}
					early_slots.extend(early.finish(Some(ms(end - 1)), Some(ms(end))));
					let early = listed(early_slots);
					// Each group's GROUP_END, anywhere up to where its successor starts, lists the
					// same segments too, so an edge's segments never depend on whether it arrives
					// before the successor.
					let mut ended = Grid::new(Duration::from_millis(length), 256);
					let mut ended_slots = Vec::new();
					for (sequence, start) in starts.iter().enumerate().skip(join) {
						ended_slots.extend(ended.group(sequence as u64, ms(*start), ms(*start)));
						let until = starts.get(sequence + 1).copied().unwrap_or(end);
						// The last group's ends the track's content.
						let at = match sequence + 1 == starts.len() {
							true => end,
							false => start + next(until - start + 1),
						};
						ended_slots.extend(ended.end(ms(at)));
					}
					ended_slots.extend(ended.finish(Some(ms(end - 1)), Some(ms(end))));
					let ended = listed(ended_slots);
					let listed = listed(slots);
					assert_eq!(early, listed, "{interval} ms: {starts:?}");
					assert_eq!(ended, listed, "{interval} ms: {starts:?}");
					for (index, (segment, _, start, end)) in listed.iter().enumerate() {
						let extinf = end - start;
						let fits = ((extinf as f64) / 1_000.0).round() as u64 <= target;
						assert!(fits, "{interval} ms: segment {segment} lasts {extinf} ms: {starts:?}");
						if index + 1 < listed.len() {
							assert!(
								extinf < 2 * length,
								"{interval} ms: segment {segment} lasts {extinf} ms: {starts:?}"
							);
						}
					}
				}
			}
		}
	}

	/// The segments of keyframes at microsecond `starts`, as `(segment, groups held)`, and the gaps'
	/// numbers.
	fn placed(length: Duration, starts: &[u64]) -> (Vec<(u64, usize)>, Vec<u64>) {
		let at = |micros: u64| Timestamp::from_micros(micros).unwrap();
		let mut grid = Grid::new(length, 256);
		let mut slots = Vec::new();
		for (sequence, start) in starts.iter().enumerate() {
			slots.extend(grid.group(sequence as u64, at(*start), at(*start)));
		}
		let end = starts.last().unwrap() + 1;
		slots.extend(grid.finish(Some(at(end)), Some(at(end))));
		let mut segments = Vec::new();
		let mut gaps = Vec::new();
		for slot in slots {
			match slot {
				Slot::Media { segment, groups, .. } => segments.push((segment, groups.len())),
				Slot::Gap { segment, .. } => gaps.push(segment),
				Slot::Reset => panic!("unexpected reset"),
			}
		}
		(segments, gaps)
	}

	/// A 29.97 fps encoder keying a frame next to each 2 s line lands each keyframe up to a frame
	/// either side of it: every segment still holds one GOP, with no gap between them.
	#[test]
	fn ntsc_keyframes_either_side_of_a_line_fill_every_segment() {
		let frame = |index: u64| index * 1_001_000_000 / 30_000;
		// The first frame at or past each line, or every third line the one before it.
		let key = |line: u64| {
			(line * 2_000_000 * 30_000).div_ceil(1_001_000_000) - u64::from(line.is_multiple_of(3) && line > 0)
		};
		let starts: Vec<u64> = (0..200).map(|line| frame(key(line))).collect();
		assert!(
			starts
				.iter()
				.enumerate()
				.any(|(line, start)| *start > line as u64 * 2_000_000)
		);
		assert!(
			starts
				.iter()
				.enumerate()
				.any(|(line, start)| *start < line as u64 * 2_000_000)
		);
		let (segments, gaps) = placed(Duration::from_secs(2), &starts);
		assert!(gaps.is_empty(), "gaps at {gaps:?}");
		assert_eq!(segments, (0..200).map(|segment| (segment, 1)).collect::<Vec<_>>());
	}

	/// A 60-frame GOP at 29.97 fps lasts 2,002 ms, so on a 2 s grid each keyframe lands 2 ms later
	/// than the one before: the first two minutes fill every segment, and the drift leaves one
	/// slot to a gap only once it outgrows the slack, a gap as long as that drift.
	#[test]
	fn ntsc_gops_on_a_shorter_grid_skip_a_slot_once_per_cycle() {
		let starts: Vec<u64> = (0..2_500).map(|gop| gop * 2_002_000).collect();
		let (segments, gaps) = placed(Duration::from_secs(2), &starts[..60]);
		assert!(gaps.is_empty(), "gaps at {gaps:?}");
		assert!(segments.iter().all(|(_, groups)| *groups == 1));

		let mut grid = Grid::new(Duration::from_secs(2), 256);
		let mut slots = Vec::new();
		for (sequence, start) in starts.iter().enumerate() {
			slots.extend(grid.group(
				sequence as u64,
				Timestamp::from_micros(*start).unwrap(),
				Timestamp::from_micros(*start).unwrap(),
			));
		}
		let gaps: Vec<u64> = slots
			.iter()
			.filter_map(|slot| match slot {
				Slot::Gap { pts, end, .. } => Some((end.as_millis().unwrap() - pts.as_millis().unwrap()) as u64),
				_ => None,
			})
			.collect();
		// One slot in each 1,000 GOPs.
		assert_eq!(gaps.len(), 3, "{gaps:?}");
		assert!(gaps.iter().all(|gap| *gap > 120), "millisecond gaps: {gaps:?}");
		assert!(slots.iter().all(|slot| match slot {
			Slot::Media { groups, .. } => groups.len() == 1,
			_ => true,
		}));
	}

	/// A publisher's clock may start anywhere, so the same groups fill the same slots however far
	/// from zero they are, past the 73 years a timestamp counts in nanoseconds included.
	#[test]
	fn a_distant_origin_places_alike() {
		let place = |origin: u64| {
			let at = |after: u64| ms(origin * 1_000 + after);
			let mut grid = Grid::new(Duration::from_secs(1), 256);
			let mut slots = Vec::new();
			// Audio off the grid: each second's last group straddles the next line.
			for (sequence, start) in (50..3_050).step_by(100).enumerate() {
				slots.extend(grid.group(sequence as u64, at(start), at(start)));
				slots.extend(grid.reach(at(start + 80)));
				slots.extend(grid.end(at(start + 100)));
			}
			(listed(slots).into_iter())
				.map(|(segment, groups, ..)| (segment - origin, groups))
				.collect::<Vec<_>>()
		};
		let near = place(0);
		assert_eq!(near, [(0, 0..9), (1, 9..19), (2, 19..29)]);
		for years in [70, 80, 1_000, 10_000_000] {
			assert_eq!(place(years * 31_536_000), near, "{years} years");
		}
	}

	/// A group's GROUP_END completes its segment at once when it reaches the next line, since no
	/// later group can join it, but not when it ends short of the line.
	#[test]
	fn an_end_at_the_next_line_completes_the_segment() {
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		assert!(grid.group(0, ms(0), ms(0)).is_empty());
		assert!(
			grid.end(ms(1500)).is_empty(),
			"a later group may still start before 2 s"
		);
		// Within the slack, so placed in segment 0 at once.
		assert!(grid.group(1, ms(100), ms(100)).is_empty());
		assert_eq!(listed(grid.end(ms(2000))), [(0, 0..2, 0, 2000)]);
		assert!(!grid.waiting(0), "nothing is left open");
		// A pause: the next group lists the gaps after the segment its end completed.
		assert_eq!(
			listed(grid.group(2, ms(6050), ms(6050))),
			[(1, 0..0, 2000, 4000), (2, 0..0, 4000, 6000)]
		);
		assert_eq!(listed(grid.end(ms(8000))), [(3, 2..3, 6000, 8000)]);

		// A group off the grid waits for its successor whatever its end: one ending at 1.5 s and
		// followed at 2.5 s contains the line at 2 s, as an edge seeing the successor first places it.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		assert!(grid.group(0, ms(1000), ms(1000)).is_empty());
		assert!(grid.end(ms(1500)).is_empty());
		assert!(grid.pending());
		assert!(grid.group(1, ms(2500), ms(2500)).is_empty());
		assert_eq!(grid.open(), Some(1));

		// A later group starting inside a completed segment resets rather than rewriting it.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		grid.end(ms(2000));
		assert_eq!(grid.group(1, ms(100), ms(100)), [Slot::Reset]);
	}

	fn content(slots: Vec<Slot>) -> Vec<u128> {
		slots
			.into_iter()
			.filter_map(|slot| match slot {
				Slot::Media { content, .. } => Some(content.timestamp().as_millis().unwrap()),
				_ => None,
			})
			.collect()
	}

	/// A group's GROUP_END is where its content stops, whatever completes its segment, also for a
	/// group placed later by its successor.
	#[test]
	fn a_group_end_stops_its_content() {
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		assert!(grid.end(ms(1500)).is_empty());
		assert_eq!(content(grid.group(1, ms(4000), ms(4000))), [1500]);
		assert_eq!(content(grid.finish(Some(ms(4500)), Some(ms(5000)))), [5000]);

		// Off the grid, it waits for its successor to place it, here past the line at 2 s, and
		// keeps its end.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		grid.end(ms(500));
		grid.group(1, ms(500), ms(500));
		assert!(grid.end(ms(1500)).is_empty());
		assert!(grid.pending());
		assert_eq!(content(grid.group(2, ms(4000), ms(4000))), [500, 1500]);
	}

	/// An edge seeing a segment's first group start after its line can't tell no earlier group
	/// shares the segment, so that segment isn't whole; the next one is, since this edge saw the
	/// group before it.
	#[test]
	fn a_segment_is_whole_once_its_first_group_is_known_first() {
		let whole = |slots: Vec<Slot>| -> Vec<bool> {
			slots
				.into_iter()
				.filter_map(|slot| match slot {
					Slot::Media { whole, .. } => Some(whole),
					_ => None,
				})
				.collect()
		};
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(30), ms(30));
		assert_eq!(whole(grid.group(1, ms(2030), ms(2030))), [false]);
		assert_eq!(whole(grid.group(2, ms(4030), ms(4030))), [true]);

		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(1990), ms(1990));
		assert_eq!(whole(grid.group(1, ms(4000), ms(4000))), [true], "it contains its line");
	}

	/// The maintainer's 2026-11-03 rule: an edge joining at B numbers it 3, as one that saw A does.
	#[test]
	fn a_late_join_numbers_like_an_early_one() {
		let early = run(2000, &[0, 7000, 7200], 7400);
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		let mut late = grid.group(1, ms(7000), ms(7000));
		late.extend(grid.group(2, ms(7200), ms(7200)));
		late.extend(grid.finish(Some(ms(7400)), Some(ms(7400))));
		assert_eq!(listed(late), [(3, 1..3, 6000, 7400)]);
		assert_eq!(early.last(), Some(&(3, 1..3, 6000, 7400)));
	}

	/// A group off the grid waits for its successor; one on a line is placed at once.
	#[test]
	fn a_segment_completes_once_a_later_one_starts() {
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		assert!(grid.group(0, ms(0), ms(0)).is_empty());
		assert!(
			grid.group(1, ms(1000), ms(1000)).is_empty(),
			"its successor may still reach the next line"
		);
		assert_eq!(listed(grid.group(2, ms(2000), ms(2000))), [(0, 0..2, 0, 2000)]);
		assert!(grid.group(3, ms(3500), ms(3500)).is_empty());
		assert_eq!(
			listed(grid.group(4, ms(4500), ms(4500))),
			[(1, 2..3, 2000, 3500)],
			"3.5s reaches 4s"
		);

		// A frame past the next line settles the newest group without its successor.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		assert!(grid.group(0, ms(500), ms(500)).is_empty());
		assert!(
			grid.reach(ms(1900)).is_empty(),
			"short of the line, it may still end before it"
		);
		assert!(
			grid.reach(ms(2000)).is_empty(),
			"its successor may still start on the line"
		);
		assert!(
			grid.reach(ms(2033)).is_empty(),
			"it opens segment 1, which nothing completes yet"
		);
		assert!(!grid.pending());
		assert!(grid.group(1, ms(2500), ms(2500)).is_empty());
		assert_eq!(
			listed(grid.reach(ms(4100))),
			[(1, 0..1, 500, 2500)],
			"listed at 4.1s rather than when group 2 starts at 4.5s"
		);
		assert!(grid.reach(ms(4200)).is_empty(), "already placed");
		assert!(grid.group(2, ms(4500), ms(4500)).is_empty());
		assert_eq!(
			listed(grid.finish(Some(ms(5000)), Some(ms(5000)))),
			[(2, 1..3, 2500, 5000)]
		);
	}

	/// A long pause lists only the newest gaps, the ones a playlist window can still hold.
	#[test]
	fn a_long_pause_lists_at_most_the_newest_gaps() {
		let mut grid = Grid::new(Duration::from_secs(2), 3);
		grid.group(0, ms(0), ms(0));
		let slots = listed(grid.group(1, ms(3_600_000), ms(3_600_000)));
		assert_eq!(slots.len(), 4);
		assert_eq!(slots[0], (0, 0..1, 0, 2000));
		assert_eq!(slots[1].0, 1797);
		assert_eq!(slots[3], (1799, 0..0, 3_598_000, 3_600_000));
	}

	/// A group going back within the open slot resets too: its media can't follow what it precedes.
	#[test]
	fn a_rewind_within_a_slot_resets() {
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		assert!(grid.group(0, ms(10_500), ms(10_500)).is_empty());
		assert_eq!(grid.group(1, ms(10_200), ms(10_200)), [Slot::Reset]);
		assert_eq!(
			listed(grid.finish(Some(ms(10_400)), Some(ms(10_400)))),
			[(5, 1..2, 10_000, 10_400)],
			"only what follows the rewind is listed"
		);
	}

	/// A marker ends the content before it, so the last group's samples stop there rather than
	/// running through the pause to the group that resumes.
	#[test]
	fn a_marker_stops_the_content() {
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		grid.group(1, ms(1000), ms(1000));
		assert!(content(grid.stop(ms(1500))).is_empty(), "the slot is still open");
		assert_eq!(content(grid.group(2, ms(8000), ms(8000))), [1500]);

		// A GROUP_END before the marker stops the content first, as the fragment reads it.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		grid.end(ms(1200));
		grid.stop(ms(1500));
		assert_eq!(content(grid.group(1, ms(8000), ms(8000))), [1200]);

		// The track ending after a marker ends at the marker.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		grid.stop(ms(700));
		assert_eq!(listed(grid.finish(None, None)), [(0, 0..1, 0, 700)]);

		// Content resuming within the slot runs on to whatever ends it.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(0));
		grid.stop(ms(300));
		grid.group(1, ms(1000), ms(1000));
		assert_eq!(content(grid.group(2, ms(2000), ms(2000))), [2000]);

		// A group placed at a start below its first frame ends the content before it at that frame,
		// not at its start: the last sample keeps its whole duration.
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(0), ms(100));
		assert_eq!(content(grid.group(2000, ms(2000), ms(2100))), [2100]);
	}

	/// A group going back past the open slot resets the numbering.
	#[test]
	fn a_rewind_resets() {
		let mut grid = Grid::new(Duration::from_secs(2), 256);
		grid.group(0, ms(10_000), ms(10_000));
		assert_eq!(grid.group(1, ms(0), ms(0)), [Slot::Reset]);
		assert_eq!(
			listed(grid.finish(Some(ms(2000)), Some(ms(2000)))),
			[(0, 1..2, 0, 2000)]
		);
	}
}
