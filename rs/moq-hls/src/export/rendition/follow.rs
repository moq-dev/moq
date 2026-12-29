//! Numbering the watched groups on the grid and listing the segments they complete.

use std::sync::{Arc, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use moq_mux::container::fmp4::Muxer;

use super::super::{grid, segments};
use super::config::Config;
use super::lineage::{At, Claim, Resize};
use super::read::{First, Opened, Reach};
use super::{Rendition, index};
use crate::Result;

/// A group read, and where it starts unless it is a marker.
pub(super) type Read = (u64, Option<At>);

/// What a [`WatchMedia`](super::watch::WatchMedia) numbers its groups with, and how far it got.
pub(super) struct Follow {
	pub(super) track: String,
	pub(super) interval: Duration,
	pub(super) container: Arc<moq_mux::catalog::hang::Wire>,
	/// Whether one frame holds a fragment of several samples.
	pub(super) fragments: bool,
	/// Reads each group's picture size.
	pub(super) probe: Option<Muxer>,
	/// The next segment listed starts a new discontinuity.
	pub(super) broken: bool,
	/// The last group a predecessor on the same track read, or that starts before the catalog switched
	/// to this config: only later ones are this identity's.
	pub(super) after: Option<u64>,
	/// Another identity here lists the segments before its own.
	pub(super) succeeds: bool,
	pub(super) grid: grid::Grid,
	/// The newest group, its first frame's pts, and what that frame reached, read again for its
	/// content's end if the track ends after it, and the gap from the group before it.
	pub(super) latest: Option<(index::Group, moq_net::Timestamp, Reach)>,
	/// The newest group again, with the timescale its GROUP_END counts in, waiting for it to end;
	/// `None` once it did, or on a track without a timescale.
	ending: Option<(index::Group, moq_net::Timescale)>,
	/// A successor can bound a failed group, but track completion cannot.
	pub(super) end: moq_net::Result<Option<moq_net::Timestamp>>,
	/// The picture size the newest group declared in band, from the catalog's until one does, and
	/// the newest group declaring another.
	size: Option<(u32, u32)>,
	resized: Option<u64>,
	pub(super) spacing: Option<Duration>,
	/// Nothing is listed before the first segment this watcher saw start.
	whole: bool,
	/// Whether the newest group's frames are still read as they arrive, which may place it before
	/// its successor starts.
	pub(super) reading: bool,
	/// Start key and declared GROUP_END (in track key units) of the most recently placed group,
	/// whose span `(start + 1)..end` proves intervening keys empty without a skip record.
	pub(super) last_group: Option<u64>,
	group_end: Option<u64>,
	/// Outstanding transition gap not yet proven empty by GROUP_END or SUBSCRIBE_SKIP. Bounded to
	/// one range (O(1)) and cleared once proven or committed as a continuity break before the next
	/// group or track end.
	pub(super) pending_gap: Option<std::ops::Range<u64>>,
	/// Bounded skip range proven on the payload track during `Step::Recover` since the last placed
	/// group. Metadata-indexed (`Headers`) renditions keep separate skip tables on `meta` vs payload,
	/// so retaining this range lets `Step::Next` recognize a payload-proven skipped pause before
	/// placing the next group.
	recovered_skip: Option<std::ops::Range<u64>>,
	/// The segment tag for this watch, incorporating any pinned non-minted sibling identity.
	pub(super) tag: Arc<str>,
}

impl Follow {
	pub(super) fn new(rendition: &Rendition) -> Self {
		Self {
			track: rendition.track().to_string(),
			interval: rendition.interval,
			container: rendition.container.clone(),
			fragments: rendition.config.fragments(),
			probe: None,
			broken: false,
			after: None,
			succeeds: false,
			grid: grid::Grid::with_limit(rendition.segment, segments::MAX_SEGMENTS, rendition.max_groups()),
			latest: None,
			ending: None,
			end: Ok(None),
			size: match &rendition.config {
				Config::Video(config) => config.coded_width.zip(config.coded_height),
				_ => None,
			},
			resized: None,
			spacing: None,
			whole: false,
			reading: false,
			last_group: None,
			group_end: None,
			pending_gap: None,
			recovered_skip: None,
			tag: rendition.tag.clone(),
		}
	}

	/// Place a group by its start and list what that places; `Some` once the watch is done.
	pub(super) fn first(
		&mut self,
		rendition: &Weak<Rendition>,
		group: index::Group,
		first: Option<First>,
	) -> Option<Result<()>> {
		let Some(first) = first else {
			tracing::warn!(track = %self.track, group = group.start(), "skipping a group without a timed first frame");
			return None;
		};
		let (slots, read, size) = match first {
			// A discontinuity marker carries no media: the content before it ends there, and the
			// grid numbers what resumes by its own timestamps, as every edge does.
			First::Marker(at) => {
				self.latest = None;
				self.ending = None;
				self.end = Ok(None);
				self.reading = false;
				self.last_group = Some(group.start());
				self.group_end = None;
				self.recovered_skip = None;
				(self.grid.stop(at), (group.start(), None), None)
			}
			First::Media(opened) => {
				let Opened {
					place: pts,
					media,
					frames,
					reach,
					size: declared,
					scale,
				} = *opened;
				let sequence = group.start();
				// Media from before the catalog switched to this config has another picture size, which is
				// no resize of this one. A predecessor's is compared, as resizes hand over to a successor.
				let own = self.succeeds || self.after.is_none_or(|after| sequence > after);
				let declared = declared.filter(|_| own);
				if let Some((_, previous, _)) = &self.latest {
					self.spacing = media
						.checked_sub(*previous)
						.ok()
						.map(super::super::span)
						.or(self.spacing);
				}
				let mut slots = self.grid.group(sequence, pts, media);
				self.grid.extend(&frames.times);
				// A fragment carrying the whole group may already pass the next line.
				slots.extend(self.grid.reach(frames.newest));
				if let Some(size) = declared
					&& self.size != Some(size)
				{
					self.size = Some(size);
					self.resized = Some(sequence);
				}
				self.ending = scale.map(|scale| (group.clone(), scale));
				self.end = Ok(None);
				self.latest = Some((group, media, reach));
				self.reading = true;
				self.last_group = Some(sequence);
				self.group_end = None;
				self.recovered_skip = None;
				(slots, (sequence, Some(At { place: pts, media })), declared)
			}
		};
		self.list(rendition, slots, Some(read), size, false)
	}

	/// Subtract the span proven empty by the previous group's declared GROUP_END from `range`.
	pub(super) fn clip_group_end(&self, mut range: std::ops::Range<u64>) -> std::ops::Range<u64> {
		if let (Some(start), Some(end)) = (self.last_group, self.group_end) {
			let after = start.saturating_add(1);
			if range.start >= after && range.start < end {
				range.start = range.start.max(end).min(range.end);
			}
		}
		range
	}

	/// Record an unproven key range for the current transition and immediately abort any open
	/// segment so no unproven bytes reach an active streaming GET.
	pub(super) fn record_unproven(&mut self, rendition: &Weak<Rendition>, range: std::ops::Range<u64>) {
		let range = self.clip_group_end(range);
		if range.is_empty() {
			return;
		}
		self.pending_gap = Some(match self.pending_gap.take() {
			Some(existing) => existing.start.min(range.start)..existing.end.max(range.end),
			None => range,
		});
		if let Some(rendition) = rendition.upgrade() {
			rendition.live.set_open(None);
		}
	}

	/// Drain late skips when a transition gap is pending, clearing it (and restoring open-segment
	/// serving) if GROUP_END plus SUBSCRIBE_SKIP now prove the range empty.
	pub(super) fn try_prove_pending(
		&mut self,
		rendition: &Weak<Rendition>,
		groups: &mut index::Reader,
		waiter: &kio::Waiter,
	) {
		if self.pending_gap.is_none() {
			return;
		}
		while let Poll::Ready(Some(skip)) = groups.poll_next_skip(waiter) {
			if let Some(gap) = self.pending_gap.as_mut() {
				if skip.start <= gap.start && skip.end > gap.start {
					gap.start = skip.end.min(gap.end);
				}
				if skip.start < gap.end && skip.end >= gap.end {
					gap.end = skip.start.max(gap.start);
				}
			}
		}
		let Some(gap) = self.pending_gap.clone() else {
			return;
		};
		let gap = self.clip_group_end(gap);
		if gap.is_empty() || groups.is_skipped(gap.clone()) {
			self.pending_gap = None;
			self.show(rendition);
		} else {
			self.pending_gap = Some(gap);
		}
	}

	/// Record a skip range proven on the payload track during `Step::Recover`, merging contiguous,
	/// overlapping, or `groups`-skipped-bridged spans into one bounded range. If an intervening
	/// non-skipped gap prevents merging in O(1), record the overwritten span as unproven so a
	/// later skip on the intervening gap breaks continuity rather than silently misplacing a
	/// pending off-grid group.
	pub(super) fn record_recovered_skip(
		&mut self,
		rendition: &Weak<Rendition>,
		groups: &index::Reader,
		range: std::ops::Range<u64>,
	) {
		if range.is_empty() {
			return;
		}
		let Some(existing) = self.recovered_skip.take() else {
			self.recovered_skip = Some(range);
			return;
		};
		let (first, second) = if existing.start <= range.start {
			(existing, range)
		} else {
			(range, existing)
		};
		if first.end >= second.start || groups.is_skipped(first.end..second.start) {
			self.recovered_skip = Some(first.start..first.end.max(second.end));
		} else {
			self.record_unproven(rendition, first);
			self.recovered_skip = Some(second);
		}
	}

	/// Whether `range` is proven skipped by `recovered_skip` plus `is_skipped` (covering pauses
	/// split between payload recovery and metadata skips).
	fn is_range_skipped(&self, range: std::ops::Range<u64>, is_skipped: impl Fn(std::ops::Range<u64>) -> bool) -> bool {
		if range.is_empty() {
			return true;
		}
		if let Some(recovered) = &self.recovered_skip
			&& recovered.start < range.end
			&& recovered.end > range.start
		{
			let left = range.start..range.end.min(recovered.start);
			let right = range.start.max(recovered.end)..range.end;
			return (left.is_empty() || is_skipped(left)) && (right.is_empty() || is_skipped(right));
		}
		is_skipped(range)
	}

	/// Commit any still-unproven transition gap as a continuity break before placing a later group
	/// or ending the track.
	pub(super) fn commit_unproven(
		&mut self,
		rendition: &Weak<Rendition>,
		is_skipped: impl Fn(std::ops::Range<u64>) -> bool,
	) -> Option<Result<()>> {
		let gap = self.pending_gap.take()?;
		let gap = self.clip_group_end(gap);
		if self.is_range_skipped(gap, is_skipped) {
			return None;
		}
		self.break_continuity(rendition)
	}

	/// A skip rules out intervening starts, not samples: stop a pending off-grid group at its
	/// declared `GROUP_END` when the range between that end and `next_start` is declared skipped,
	/// so recovery and live reads place the pending group identically.
	pub(super) fn stop_before_skipped(
		&mut self,
		rendition: &Weak<Rendition>,
		next_start: u64,
		is_skipped: impl Fn(std::ops::Range<u64>) -> bool,
	) -> Option<Result<()>> {
		if self.grid.pending()
			&& let Ok(Some(end)) = self.end
			&& end.value() < next_start
			&& self.is_range_skipped(end.value()..next_start, is_skipped)
		{
			let slots = self.grid.stop(end);
			return self.list(rendition, slots, None, None, false);
		}
		None
	}

	fn break_continuity(&mut self, rendition: &Weak<Rendition>) -> Option<Result<()>> {
		let slots = self.grid.break_continuity();
		self.pending_gap = None;
		self.recovered_skip = None;
		self.latest = None;
		self.ending = None;
		self.end = Ok(None);
		self.reading = false;
		self.last_group = None;
		self.group_end = None;
		if let Some(rendition) = rendition.upgrade() {
			// An active GET may already have borrowed the open segment. Clear it before listing any
			// replacement state so no unproven bytes reach response headers or the body.
			rendition.live.set_open(None);
		}
		self.list(rendition, slots, None, None, false)
	}

	/// Keep a group that failed before its timing told what it holds in its segment, so that can't
	/// become a gap or a short fragment.
	pub(super) fn unavailable(
		&mut self,
		rendition: &Weak<Rendition>,
		candidate: &index::Candidate,
		err: moq_net::Error,
	) -> Option<Result<()>> {
		let group = index::Group::Headers(candidate.group().clone());
		let done = self.first(rendition, group, Some(candidate.media(None)));
		self.reading = false;
		self.ending = None;
		self.end = Err(err);
		done
	}

	/// Read the newest group's frames as they arrive, which its segment's parts are listed from and
	/// which may place it before its successor starts; `Some` once the watch is done.
	///
	/// Ready once every frame is read: a successor taken sooner would leave the rest unlisted. The
	/// subscription gives up on a group that stalls.
	pub(super) fn poll_frames(
		&mut self,
		rendition: &Weak<Rendition>,
		waiter: &kio::Waiter,
	) -> Poll<Option<Result<()>>> {
		while self.reading {
			let Some((group, _, reach)) = self.latest.as_mut() else {
				break;
			};
			let Ok(Some(frames)) = ready!(group.poll_reach(waiter, &self.container, self.fragments, reach)) else {
				// A failed last group still fails at track end.
				self.reading = false;
				break;
			};
			self.grid.extend(&frames.times);
			let slots = self.grid.reach(frames.newest);
			if slots.is_empty() {
				self.show(rendition);
			} else if let Some(done) = self.list(rendition, slots, None, None, false) {
				return Poll::Ready(Some(done));
			}
		}
		Poll::Ready(None)
	}

	/// Publish which segment is open, and its parts so far.
	fn show(&self, rendition: &Weak<Rendition>) {
		if let Some(rendition) = rendition.upgrade() {
			// Held while publishing it, so a retire sees no segment open past it.
			let claim = rendition.claim();
			rendition.live.set_open(self.open(&rendition, &claim));
		}
	}

	/// Wait for the newest group to end, so its GROUP_END may complete its segment before its
	/// successor starts; the segments that completes. A group that failed or declared no end leaves
	/// its segment to its successor. Its successor is placed only after this, so the content end
	/// listed is the one the fragment reads from the group when fetched (see [`Fetch`](super::fetch::Fetch)): its
	/// GROUP_END, else the successor's start. An untimed group has no end to wait for, so it is
	/// left to its successor at once.
	///
	/// Leave an in-band resize unlisted until the catalog can hand it to the successor.
	pub(super) fn poll_end(&mut self, waiter: &kio::Waiter) -> Poll<Vec<grid::Slot>> {
		let Some((group, scale)) = &mut self.ending else {
			return Poll::Ready(Vec::new());
		};
		let raw = ready!(group.poll_end(waiter));
		self.group_end = raw.as_ref().ok().copied().flatten();
		self.end = raw.map(|end| end.and_then(|end| moq_net::Timestamp::new(end, *scale).ok()));
		self.ending = None;
		let Ok(end) = self.end else {
			return Poll::Ready(Vec::new());
		};
		let unplaced = self.grid.unplaced();
		let resizing = self
			.resized
			.zip(unplaced)
			.is_some_and(|(resized, first)| resized >= first);
		let slots = match (end, resizing) {
			(Some(end), false) => self.grid.end(end),
			(Some(end), true) => {
				self.grid.declare(end);
				Vec::new()
			}
			(None, _) => Vec::new(),
		};
		Poll::Ready(slots)
	}

	pub(super) fn finish(
		&mut self,
		rendition: &Weak<Rendition>,
		reach: Option<moq_net::Timestamp>,
		end: Option<moq_net::Timestamp>,
	) -> Poll<Result<()>> {
		let slots = self.grid.finish(reach, end);
		Poll::Ready(
			self.list(rendition, slots, None, None, true)
				.expect("an ended track ends the watch"),
		)
	}

	/// List what `slots` place, after reading the group `read` whose keyframe declares `size`,
	/// and which segment is open; `Some` once the watch is done.
	pub(super) fn list(
		&mut self,
		rendition: &Weak<Rendition>,
		slots: Vec<grid::Slot>,
		read: Option<Read>,
		size: Option<(u32, u32)>,
		ended: bool,
	) -> Option<Result<()>> {
		let done = self.place(rendition, slots, read, size, ended);
		match done {
			None => self.show(rendition),
			Some(_) => {
				if let Some(rendition) = rendition.upgrade() {
					rendition.live.set_open(None);
				}
			}
		}
		done
	}

	/// The open segment whose parts may be served before it is listed: every group it will hold is
	/// known (see [`grid::Slot::Media`]'s `whole`), and it is a segment this identity lists, as
	/// [`place`](Self::place) would once it completes, through the groups it will list.
	fn open(&self, rendition: &Rendition, claim: &Claim) -> Option<segments::Open> {
		let (segment, groups, whole) = self.grid.opened()?;
		if self.pending_gap.is_some() {
			return None;
		}
		let first = self.grid.open_start()?;
		if let Some(covered) = claim.covered
			&& super::super::span(covered).saturating_sub(super::super::span(first)) > rendition.segment / grid::SLACK
		{
			return None;
		}
		// Where its row will start (see `credit`), so its parts keep their windows once it lists.
		let start = started(self.grid.start(segment, first), claim.covered);
		if segment < claim.start || !whole {
			return None;
		}
		// The first segment listed holds only this identity's groups.
		let own = self.whole
			|| self
				.after
				.is_none_or(|after| groups.first().is_some_and(|first| first > after));
		if !own || groups.len() as u64 > rendition.max_groups() {
			return None;
		}
		let mut groups = groups.clone();
		let listed = groups.len();
		// Retired, it lists only the groups it had read, the rest being the replacement's.
		if claim.retired {
			groups = groups.through(claim.boundary?);
		}
		// A group declaring a picture size this config doesn't may start a replacement's segments
		// instead (see `Rendition::handover`).
		let size = match &rendition.config {
			Config::Video(config) => config.coded_width.zip(config.coded_height),
			Config::Audio(_) | Config::Text(_) => None,
		};
		if let Some(resized) = claim.resized.as_ref().filter(|resized| Some(resized.size) != size) {
			let first = groups.first()?;
			if resized.group == first {
				return None;
			}
			if resized.group > first {
				groups = groups.through(resized.group - 1);
			}
		}
		groups.first()?;
		let times = self.grid.open_times()?;
		let parts = match groups.len() == listed {
			true => rendition.parts_of(times, start, None),
			false => rendition.parts_of(&times.through(groups.len()), start, None),
		};
		Some(segments::Open {
			tag: self.tag.clone(),
			segment,
			pts: start,
			groups,
			parts,
			broken: self.broken,
		})
	}

	/// List what `slots` place, after reading the group `read` whose keyframe declares `size`;
	/// `Some` once the watch is done.
	fn place(
		&mut self,
		rendition: &Weak<Rendition>,
		slots: Vec<grid::Slot>,
		read: Option<Read>,
		size: Option<(u32, u32)>,
		ended: bool,
	) -> Option<Result<()>> {
		let Self {
			track,
			grid,
			broken,
			whole,
			after,
			tag,
			..
		} = self;
		let after = *after;
		let Some(rendition) = rendition.upgrade() else {
			return Some(Ok(()));
		};
		// Listing may release a predecessor whose rows slid out and are past their grace. Its last
		// reference drops after the claim below, since closing its own claim would nest the two.
		let _lineage = rendition.lineage();
		// Held while listing, so a retire sees exactly what this identity lists.
		let mut claim = rendition.claim();
		// Retired, a group past the last it had read is the replacement's: this identity lists
		// the segments and gaps before the first holding one, and its own part of that one, then
		// stops there.
		let boundary = claim.boundary;
		let theirs = |last: Option<u64>| boundary.is_none_or(|boundary| last.is_some_and(|last| last > boundary));
		if claim.retired
			&& let Some((sequence, Some(at))) = read
			&& theirs(Some(sequence))
		{
			claim.theirs_at = claim.theirs_at.or(Some(at));
		}
		let theirs_at = claim.theirs_at;
		let mut batch = Vec::new();
		for slot in slots {
			let Some(segment) = slot.segment() else {
				batch.clear();
				tracing::warn!(%track, "media timestamps went back; resetting the playlist window");
				rendition.rewind();
				*broken = true;
				*whole = false;
				claim.covered = None;
				continue;
			};
			if segment < claim.start {
				continue;
			}
			let mut kept = 0;
			let (slot, last) = match slot {
				grid::Slot::Media {
					segment,
					groups,
					times,
					pts,
					media,
					start,
					whole,
					..
				} if claim.retired && theirs(groups.last()) => match (boundary, theirs_at) {
					// The replacement can't list this segment's number again, so this identity
					// lists the groups it had read, ending where the replacement's group starts, with
					// its last sample running to the replacement's first frame.
					(Some(boundary), Some(at)) if groups.first().is_some_and(|first| first <= boundary) => {
						let groups = groups.through(boundary);
						let times = times.through(groups.len());
						// Listed before the cut, so their URLs keep naming them.
						kept = rendition.parts_of(&times, started(start, claim.covered), None).len();
						let slot = grid::Slot::Media {
							segment,
							groups,
							times,
							pts,
							media,
							start,
							end: at.place,
							content: grid::ContentEnd::Inferred(at.media),
							whole,
						};
						(slot, true)
					}
					_ => {
						rendition.push_all(batch);
						return Some(Ok(()));
					}
				},
				slot => (slot, false),
			};
			// Once the playlist has started, any segment whose continuity was not proven whole
			// lists as EXT-X-GAP so divergent truncated bytes are never served under its URL.
			let slot = match slot {
				grid::Slot::Media {
					segment,
					start,
					end,
					whole: false,
					..
				} if *whole => grid::Slot::Gap {
					segment,
					pts: start,
					end,
				},
				slot => slot,
			};
			if !*whole {
				// The first segment listed holds only this identity's groups, and every group of its slot.
				let own = match &slot {
					grid::Slot::Media { groups, whole, .. } => {
						*whole && after.is_none_or(|after| groups.first().is_some_and(|first| first > after))
					}
					_ => false,
				};
				if !own {
					if last {
						rendition.push_all(batch);
						return Some(Ok(()));
					}
					continue;
				}
				*whole = true;
			}
			claim.next = segment + 1;
			let mut row = row(&rendition, tag, slot, *broken, &mut claim.covered);
			if last && row.groups.first().is_some() {
				// Where it stopped reading is this edge's own, so the cut gets a URL of its own.
				for part in row.parts.iter_mut().take(kept) {
					part.tag = Some(row.tag.clone());
				}
				row.original = Some(row.tag.clone());
				row.tag = segments::cut(&row.tag, row.groups.last(), row.end).into();
			}
			batch.push(row);
			*broken = false;
			if last {
				rendition.push_all(batch);
				return Some(Ok(()));
			}
		}
		rendition.push_all(batch);
		if claim.retired && grid.open_groups().is_some_and(|groups| theirs(groups.first())) {
			return Some(Ok(()));
		}
		if let Some((sequence, _)) = read {
			claim.seen = Some(sequence);
		}
		if let (Some((group, Some(at))), Some(size)) = (read, size)
			&& claim.size != Some(size)
		{
			claim.size = Some(size);
			claim.resized = Some(Resize { group, at, size });
		}
		claim.unplaced = grid.unplaced().map(|first| (first, grid.open()));
		if !claim.retired
			&& let Some(open) = grid.open()
		{
			claim.next = claim.next.max(open + 1);
		}
		claim.pending = grid.waiting(claim.start);
		if ended {
			return Some(Ok(()));
		}
		None
	}
}

/// The row listing `slot` live, starting a new discontinuity when `broken`.
pub(super) fn row(
	rendition: &Rendition,
	tag: &Arc<str>,
	slot: grid::Slot,
	broken: bool,
	covered: &mut Option<moq_net::Timestamp>,
) -> segments::Row {
	let mut row = timed_row(rendition, rendition.target_duration, tag, slot, covered);
	// A final group may exceed the target even without borrowing from a gap.
	if !row.stop && row.duration.as_secs_f64().round() as u64 > rendition.target_duration {
		rendition.overrun(row.segment, row.duration);
	}
	row.discontinuity = rendition.fanout.stamp(&rendition.key(), broken);
	row.broken = broken;
	row
}

/// Where a segment starting at `start` starts once the media before it is credited through `covered`.
fn started(start: moq_net::Timestamp, covered: Option<moq_net::Timestamp>) -> moq_net::Timestamp {
	covered.filter(|at| *at > start).unwrap_or(start)
}

/// Where the `EXTINF` of a slot spanning `start` to `end` runs once the media before it is credited
/// through `covered`, and its own `content` past its end, up to `target` seconds in all.
///
/// A GOP can cross a line before we know whether the next group will leave that slot empty. Credit
/// the media now, then count only uncovered time in later slots. Otherwise hls.js extends `EXTINF`
/// to the decoded end and counts the gap again.
pub(super) fn credit(
	segment: Duration,
	target: u64,
	(start, end): (moq_net::Timestamp, moq_net::Timestamp),
	content: Option<grid::ContentEnd>,
	covered: &mut Option<moq_net::Timestamp>,
) -> (moq_net::Timestamp, moq_net::Timestamp) {
	let start = started(start, covered.take());
	let mut end = if end < start { start } else { end };
	if let Some(grid::ContentEnd::Declared(at)) = content
		&& at > end
		&& super::super::span(at) - super::super::span(end) > segment / grid::SLACK
		&& super::super::span(at) - super::super::span(start) <= Duration::from_secs(target)
	{
		end = at;
	}
	*covered = Some(end);
	(start, end)
}

/// The row listing `slot`, extended over the slots its media covers up to `target` seconds. It
/// continues the row before it.
pub(super) fn timed_row(
	rendition: &Rendition,
	target: u64,
	tag: &Arc<str>,
	slot: grid::Slot,
	covered: &mut Option<moq_net::Timestamp>,
) -> segments::Row {
	let (segment, groups, times, pts, media, end, content) = match slot {
		// Listed as a gap rather than as a segment every request for would refuse.
		grid::Slot::Media {
			segment,
			groups,
			start,
			end,
			..
		} if groups.len() as u64 > rendition.max_groups() => {
			tracing::warn!(
				rendition = rendition.name,
				segment,
				?groups,
				"a segment holds more groups than one request fetches; listing it as a gap"
			);
			(segment, Default::default(), Default::default(), start, start, end, None)
		}
		// Timed from where its EXTINF starts, which a group resuming past its line puts at the line.
		grid::Slot::Media {
			segment,
			groups,
			times,
			media,
			start,
			end,
			content,
			..
		} => (segment, groups, times, start, media, end, Some(content)),
		grid::Slot::Gap { segment, pts, end } => (segment, Default::default(), Default::default(), pts, pts, end, None),
		grid::Slot::Reset => unreachable!("a reset lists no row"),
	};
	let (pts, end) = credit(rendition.segment, target, (pts, end), content, covered);
	let start = super::super::span(pts);
	let end = super::super::span(end);
	let duration = end - start;
	// A replacement track can repeat an entire slot already played on its predecessor.
	// Keep the number, but never offer that media as a zero-duration fragment.
	let content = content.filter(|_| !duration.is_zero());
	let stop = content.is_none();
	segments::Row {
		index: segment,
		segment,
		tag: tag.clone(),
		groups: if stop { Default::default() } else { groups },
		parts: match stop {
			true => Vec::new(),
			false => rendition.parts_of(&times, pts, Some(duration)),
		},
		duration,
		pts,
		media: if stop { pts } else { media },
		end,
		discontinuity: 0,
		broken: false,
		stop,
		// Listed once a later segment started or the track ended, so its groups are all complete.
		complete: !stop,
		content: content.map(|end| super::super::span(end.timestamp())),
		original: None,
	}
}
