//! Watching the media track, from binding it to its end, for the groups a rendition lists.

use std::num::NonZeroU64;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use super::follow::Follow;
use super::lineage::{Claim, poll_retired};
use super::media::{FEED_MAX_DELAY, Media, feed};
use super::read::{First, GroupTrack, Reach, Span, first_frame};
use super::since::{Reached, Since};
use super::{Rendition, index, vod};
use crate::Result;

/// Follows a rendition's media track into its window, numbering its groups on the grid, until the
/// track ends or fails.
///
/// A segment is listed once a later one starts, which bounds its groups and its `EXTINF`, once its
/// newest group's GROUP_END reaches the next line, or once the track ends. A later one starts with
/// the group after it, as soon as a frame of that group passes the next line, so the newest group's
/// frames are read as they arrive. That group is taken only once the one before it ended or was
/// given up, so a segment it completes has the content end its fragment reads. A watcher joining mid-segment can't know the groups before its
/// first, so it lists nothing before the first segment it knows whole (see [`grid::Slot::Media`](super::super::grid::Slot::Media)):
/// another edge lists that segment whole, and the same URL must name the same bytes everywhere.
pub(super) struct WatchMedia {
	rendition: Weak<Rendition>,
	claim: kio::Consumer<Claim>,
	/// Taken from the rendition on the first poll.
	pub(super) follow: Option<Follow>,
	/// The rendition's media and the binding it is read through, held while the watch runs.
	held: Option<(Arc<Media>, Arc<moq_mux::Binding>)>,
	pub(super) groups: Option<index::Reader>,
	pub(super) source: Option<GroupTrack>,
	/// How far behind the live edge the watcher joins, in the track's timescale, `None` for an
	/// untimed track.
	reach: Option<u64>,
	largest: Option<u64>,
	reset: Option<u64>,
	caught_up: Option<u64>,
	pub(super) step: Step,
}

/// Active upstream probe over a non-skipped reader gap.
pub(super) struct Recovery {
	span: Span,
	range: std::ops::Range<u64>,
	cursor: u64,
}

/// What a [`WatchMedia`] subscribes to.
pub(super) struct Feed {
	broadcast: moq_net::broadcast::Consumer,
	track: moq_net::track::Consumer,
	headers: Option<index::Headers>,
	/// The track's timescale, `None` for an untimed track.
	scale: Option<moq_net::Timescale>,
}

/// Where a [`WatchMedia`] is.
pub(super) enum Step {
	Start,
	/// Waiting for the predecessor to list all it will.
	Previous(Arc<Rendition>),
	Bind,
	/// Waiting for the bound broadcast to serve the track.
	Track,
	/// Finding how far back this config reaches, so nothing older is listed under its init.
	Since(Box<Since>, Feed),
	/// Joining this far behind the live edge.
	Join(Duration, Feed),
	Subscribing(index::Opening),
	/// Asking the bound publisher for a reader gap before deciding whether it is unsafe.
	Recover(Box<Recovery>),
	/// Waiting for the next group, reading the newest one's frames as they arrive.
	Next,
	/// Reading a group's first frame, which places it (returning to recovery when set).
	First(index::Group, Option<Box<Recovery>>),
	/// A possible marker is ambiguous only if it is the only frame and there is no GROUP_END.
	Candidate(moq_net::meta::Group, index::Headers, moq_net::frame::Info),
	/// A marker probe can fail at either fetch acceptance or the first frame.
	Marker(Probe, Box<moq_net::meta::Group>, index::Headers, moq_net::frame::Info),
	/// Fetch the final group to determine the duration of its last sample.
	Tail(moq_net::track::Fetching),
	/// Reading the last group to its end once the track ended, for where its content ends.
	End(moq_net::group::Consumer, Option<Reach>),
}

pub(super) enum Probe {
	Fetch(moq_net::track::Fetching),
	Read(moq_net::group::Consumer),
}

impl Probe {
	/// The group's first frame, or `None` for an empty group.
	pub(super) fn poll_first(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<moq_net::frame::Frame>>> {
		if let Self::Fetch(fetch) = self {
			*self = Self::Read(ready!(kio::Task::poll(fetch, waiter))?);
		}
		let Self::Read(group) = self else {
			unreachable!("fetched above");
		};
		group.poll_read_frame(waiter)
	}
}

impl Rendition {
	/// Fetch a whole group for the index.
	pub(super) fn probe(
		&self,
		track: &moq_net::track::Consumer,
		start: u64,
		reason: &'static str,
	) -> kio::Pending<moq_net::track::Fetching> {
		self.probe_with(track, start, reason, moq_net::group::Fetch::default())
	}

	/// Fetch a group's first frame alone for the index, leaving the rest of it upstream.
	pub(super) fn probe_first(&self, track: &moq_net::track::Consumer, start: u64, reason: &'static str) -> Probe {
		let options = moq_net::group::Fetch::default().with_frame_limit(NonZeroU64::MIN);
		Probe::Fetch(self.probe_with(track, start, reason, options).into_inner())
	}

	fn probe_with(
		&self,
		track: &moq_net::track::Consumer,
		start: u64,
		reason: &'static str,
		options: moq_net::group::Fetch,
	) -> kio::Pending<moq_net::track::Fetching> {
		let probes = self.probes.fetch_add(1, Ordering::Relaxed) + 1;
		tracing::debug!(track = %self.track(), start, reason, probes, "probing media for the HLS index");
		track.fetch_group(start, options)
	}
}

/// How a [`WatchMedia`] watch stopped.
pub(super) enum WatchEnd {
	/// The media track ended cleanly (or the rendition retired / has no track).
	Ended,
	/// The broadcast ended with nothing ever announcing the one it references.
	Unserved,
	/// Refused because the bound sibling carries a minted identity under `Config::named`: close
	/// the window without ending (`EXT-X-ENDLIST`) or failing (`tracing::error!`) it.
	Minted,
}

impl WatchMedia {
	pub(super) fn new(rendition: &Arc<Rendition>) -> Self {
		Self {
			rendition: Arc::downgrade(rendition),
			claim: rendition.claim.consume(),
			follow: None,
			held: None,
			groups: None,
			source: None,
			reach: None,
			largest: None,
			reset: None,
			caught_up: None,
			step: Step::Start,
		}
	}

	fn mark_caught_up(&mut self, start: u64) {
		let Some(follow) = self.follow.as_ref() else {
			return;
		};
		if follow.last_group != Some(start) || !self.largest.is_some_and(|largest| start >= largest) {
			return;
		}
		if let Some(rendition) = self.rendition.upgrade() {
			let reset = rendition.live.resets();
			if self.caught_up != Some(reset) {
				self.caught_up = Some(reset);
				rendition.mark_caught_up(reset);
				// The backlog is read, so a stuck or missing group holds up the live playlist only as
				// long as a burst may take, not the whole window. A track that already ended refuses the
				// update and has nothing left to wait for.
				if let Some(groups) = self.groups.as_mut() {
					let _ = groups.update(feed(FEED_MAX_DELAY));
				}
			}
		}
	}

	pub(super) fn poll_watch(&mut self, waiter: &kio::Waiter) -> Poll<Result<WatchEnd>> {
		let ended = |done: Result<()>| done.map(|()| WatchEnd::Ended);
		loop {
			if let Some(rendition) = self.rendition.upgrade() {
				let reset = rendition.live.resets();
				if self.reset != Some(reset) {
					self.reset = Some(reset);
					self.largest = None;
					self.caught_up = None;
				}
			}
			if self.caught_up.is_none()
				&& let Some(groups) = self.groups.as_mut()
				&& let Poll::Ready(Some(position)) = groups.poll_largest(waiter)
			{
				self.largest = Some(position.group);
				// The publisher can report it after the group already landed.
				if let Some(last) = self.follow.as_ref().and_then(|follow| follow.last_group) {
					self.mark_caught_up(last);
				}
			}
			// The playlist still lists the predecessor's segments, so retiring ends it only once the
			// predecessor has listed its last. Until then only dropping the rendition ends the watch.
			let done = match self.step {
				Step::Start | Step::Previous(_) => self.claim.poll_closed(waiter),
				_ => poll_retired(&self.claim, waiter),
			};
			if done.is_ready() {
				return Poll::Ready(Ok(WatchEnd::Ended));
			}
			let follow = self.follow.as_mut().expect("taken on the first poll");
			match &mut self.step {
				Step::Start => {
					// A replacement lists nothing until its predecessor has listed all it will, so
					// their segments never interleave and its own start a new discontinuity: they
					// decode under another init. It then starts where the predecessor finally stopped,
					// and on the same track past the last group the predecessor read, which another
					// config may have muxed.
					let rendition = self.rendition.upgrade();
					follow.broken = rendition.as_ref().is_some_and(|rendition| rendition.claim().broken);
					let previous = rendition.and_then(|rendition| rendition.lineage().pop());
					self.step = match previous {
						Some(previous) => Step::Previous(previous),
						None => Step::Bind,
					};
				}
				Step::Previous(previous) => {
					ready!(previous.live.poll_closed(waiter));
					follow.succeeds = true;
					let (next, boundary, covered) = {
						let claim = previous.claim();
						(claim.next, claim.boundary, claim.covered)
					};
					// The playlist timeline continues even when a new track numbers its groups afresh.
					if let Some(rendition) = self.rendition.upgrade() {
						let mut claim = rendition.claim();
						claim.start = claim.start.max(next);
						claim.next = claim.next.max(next);
						claim.covered = covered;
						if rendition.continues(previous) {
							follow.after = boundary;
						}
					}
					self.step = Step::Bind;
				}
				Step::Bind => {
					let Some(rendition) = self.rendition.upgrade() else {
						return Poll::Ready(Ok(WatchEnd::Ended));
					};
					self.held = Some((rendition.media.clone(), rendition.authorize()?));
					self.step = Step::Track;
				}
				Step::Track => {
					let (media, binding) = self.held.as_ref().expect("bound above");
					let Some(rendition) = self.rendition.upgrade() else {
						return Poll::Ready(Ok(WatchEnd::Ended));
					};
					// The bound broadcast never serves the track: nothing to list. A minted
					// sibling under `Config::named` closes the window without marking it ended.
					let Poll::Ready(track) = media.poll_track_or_refusal(binding, waiter) else {
						// The broadcast ended without its reference ever being served, so nothing
						// will be listed: end, or a recording waits on this rendition for good.
						ready!(rendition.fanout.poll_finished(waiter));
						return match binding.poll_status(waiter) {
							Poll::Ready(moq_mux::binding::Status::Unannounced) => Poll::Ready(Ok(WatchEnd::Unserved)),
							_ => Poll::Pending,
						};
					};
					let Some((broadcast, track)) = track? else {
						return Poll::Ready(Ok(match media.is_minted() {
							true => WatchEnd::Minted,
							false => WatchEnd::Ended,
						}));
					};
					let info = ready!(track.info().into_inner().poll_ok(waiter))?;
					*rendition.max_age.lock().expect("max age lock poisoned") = info.max_age;
					self.source = Some(GroupTrack {
						broadcast: broadcast.clone(),
						track: track.clone().unmetered(),
						timed: info.timescale.is_some(),
					});
					// The binding is settled once here and retained for the watch. A later lookup
					// could silently bind a replacement publisher under the old catalog URL.
					follow.tag = rendition.segment_tag(broadcast.info().identity.as_ref());
					let feed = Feed {
						headers: index::Headers::for_rendition(&rendition).filter(|_| info.timescale.is_some()),
						scale: info.timescale,
						broadcast,
						track,
					};
					// Only a timed track says which groups a switch at some time leaves behind.
					let since = (info.timescale.is_some() && !follow.succeeds).then(|| Since::new(&rendition));
					self.step = match since.flatten() {
						Some(since) => Step::Since(Box::new(since), feed),
						None => Step::Join(rendition.reach(), feed),
					};
				}
				Step::Since(since, feed) => {
					let Some(rendition) = self.rendition.upgrade() else {
						return Poll::Ready(Ok(WatchEnd::Ended));
					};
					let reach = match ready!(since.poll(&rendition, waiter)) {
						Reached::Whole => rendition.reach(),
						Reached::From(since) => {
							// The groups before it decode under another init.
							follow.after = feed.scale.and_then(|scale| vod::key(since, scale).checked_sub(1));
							rendition.reach()
						}
						Reached::Unknown => Duration::ZERO,
					};
					let Step::Since(_, feed) = std::mem::replace(&mut self.step, Step::Next) else {
						unreachable!("finding how far back the config reaches");
					};
					self.step = Step::Join(reach, feed);
				}
				Step::Join(reach, joining) => {
					let Some(rendition) = self.rendition.upgrade() else {
						return Poll::Ready(Ok(WatchEnd::Ended));
					};
					self.reach = joining.scale.map(|scale| vod::key(reach.as_nanos(), scale));
					let track = joining.track.clone();
					let opening = index::Opening::new(&joining.broadcast, track, joining.headers, feed(*reach))?;
					if matches!(opening, index::Opening::Payload(_)) {
						follow.probe = rendition.muxer().ok();
					}
					self.step = Step::Subscribing(opening);
				}
				Step::Subscribing(opening) => {
					self.groups = Some(ready!(opening.poll(waiter))?);
					self.step = Step::Next;
				}
				Step::Recover(recovery) => {
					let slots = ready!(follow.poll_end(waiter));
					if !slots.is_empty()
						&& let Some(done) = follow.list(&self.rendition, slots, None, None, false)
					{
						return Poll::Ready(ended(done));
					}
					let groups = self.groups.as_mut().expect("subscribed above");
					follow.try_prove_pending(&self.rendition, groups, waiter);
					let note_unproven =
						|follow: &mut Follow, span: &Span, groups: &index::Reader, hole: std::ops::Range<u64>| {
							let rem = follow.clip_group_end(hole);
							if rem.is_empty() {
								return;
							}
							if span.is_skipped(rem.clone()) {
								follow.record_recovered_skip(&self.rendition, groups, rem);
							} else if !groups.is_skipped(rem.clone()) {
								follow.record_unproven(&self.rendition, rem);
							}
						};
					let item = match ready!(recovery.span.poll_item(waiter)) {
						Ok(item) => item,
						Err(_) => {
							if recovery.cursor < recovery.range.end {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..recovery.range.end);
							}
							self.step = Step::Next;
							continue;
						}
					};
					match item {
						Some(moq_net::track::Item::Group(group)) => {
							if group.start >= recovery.range.end {
								if recovery.cursor < recovery.range.end {
									note_unproven(follow, &recovery.span, groups, recovery.cursor..recovery.range.end);
								}
								self.step = Step::Next;
								continue;
							}
							if group.start < recovery.cursor {
								continue;
							}
							if recovery.cursor < group.start {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..group.start);
							}
							if let Some(done) = follow.commit_unproven(&self.rendition, |r| {
								recovery.span.is_skipped(r.clone()) || groups.is_skipped(r)
							}) {
								return Poll::Ready(ended(done));
							}
							if let Some(done) = follow.stop_before_skipped(&self.rendition, group.start, |r| {
								recovery.span.is_skipped(r.clone()) || groups.is_skipped(r)
							}) {
								return Poll::Ready(ended(done));
							}
							recovery.cursor = group.start.saturating_add(1);
							let Step::Recover(recovery) = std::mem::replace(&mut self.step, Step::Next) else {
								unreachable!("in Recover");
							};
							self.step = Step::First(index::Group::Payload(group), Some(recovery));
						}
						Some(moq_net::track::Item::Gap { range: gap, .. }) => {
							let start = recovery.cursor.max(gap.start).min(recovery.range.end);
							let end = gap.end.min(recovery.range.end);
							// A later SUBSCRIBE_START can start `span`'s placed range past `cursor`
							// without emitting a gap for `cursor..start`; verify that prefix too.
							if recovery.cursor < start {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..start);
							}
							if start < end {
								note_unproven(follow, &recovery.span, groups, start..end);
							}
							recovery.cursor = recovery.cursor.max(end);
						}
						Some(_) => unreachable!("track ordered items are groups or gaps"),
						None => {
							if recovery.cursor < recovery.range.end {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..recovery.range.end);
							}
							self.step = Step::Next;
						}
					}
				}
				Step::Next => {
					// A skip can arrive after its gap was handed out. When a transition gap is
					// pending, poll the independent skip channel before deciding continuity.
					let groups = self.groups.as_mut().expect("subscribed above");
					follow.try_prove_pending(&self.rendition, groups, waiter);
					// The newest group's frames that are in may place it before its successor starts.
					while follow.pending_gap.is_none() && follow.reading && follow.grid.pending() {
						let Some((group, _, reach)) = follow.latest.as_mut() else {
							break;
						};
						let newest = match group.poll_reach(waiter, &follow.container, reach) {
							// FIN can race this read. The completion clone never consumes headers,
							// so wait here until the reader places the group or drains it.
							Poll::Pending if matches!(group, index::Group::Headers(..)) => return Poll::Pending,
							Poll::Pending => break,
							Poll::Ready(Ok(Some(newest))) => newest,
							// A failed last group still fails at track end.
							Poll::Ready(Ok(None) | Err(_)) => {
								follow.reading = false;
								break;
							}
						};
						let slots = follow.grid.reach(newest);
						if let Some(done) = follow.list(&self.rendition, slots, None, None, false) {
							return Poll::Ready(ended(done));
						}
					}
					// It ends before its successor is taken, so a segment that successor completes
					// knows whether a GROUP_END stops its content, as the fragment's last sample
					// reads it. A fetch of that group waits for its end too, so listing waits no
					// longer than serving would. Its end may complete its segment on its own. The
					// successor waits in the subscription meanwhile, which skips it if given up on.
					let slots = ready!(follow.poll_end(waiter));
					if !slots.is_empty()
						&& let Some(done) = follow.list(&self.rendition, slots, None, None, false)
					{
						return Poll::Ready(ended(done));
					}
					let groups = self.groups.as_mut().expect("subscribed above");
					// A segment is listed from the groups that arrive, so one given up on is read past.
					self.step = match ready!(groups.poll_next_item(waiter))? {
						Some(index::Item::Group(group)) => {
							if let Some(done) = follow.commit_unproven(&self.rendition, |r| groups.is_skipped(r)) {
								return Poll::Ready(ended(done));
							}
							if let Some(done) =
								follow.stop_before_skipped(&self.rendition, group.start(), |r| groups.is_skipped(r))
							{
								return Poll::Ready(ended(done));
							}
							Step::First(group, None)
						}
						Some(index::Item::Gap { range, skipped }) => {
							if skipped {
								continue;
							}
							let mut rem = follow.clip_group_end(range);
							// A group that lands below the last one read, such as a join's backlog,
							// is reported once it is too late to place.
							if let Some(last) = follow.last_group {
								rem.start = rem.start.max(last.saturating_add(1));
							}
							// The playlist starts after what the join left out of its reach, rather
							// than missing it.
							if let Some((largest, reach)) = self.largest.zip(self.reach) {
								rem.start = rem.start.max(largest.saturating_sub(reach));
							}
							if rem.is_empty() || groups.is_skipped(rem.clone()) {
								continue;
							}
							// A reader gap is a delivery verdict, not proof that the publisher
							// never made these groups. Ask upstream before declaring it unproven.
							let Some(source) = self.source.as_ref() else {
								follow.record_unproven(&self.rendition, rem);
								continue;
							};
							// An untimed copy's gaps name the keys between groups and lost groups alike,
							// so a gap is no evidence of loss, and asking costs a round trip per group.
							if !source.timed {
								continue;
							}
							let sequence = rem.start;
							let end = rem.end.saturating_sub(1);
							self.step = Step::Recover(Box::new(Recovery {
								span: source.span(sequence, end),
								range: rem,
								cursor: sequence,
							}));
							continue;
						}
						None => {
							if let Some(done) = follow.commit_unproven(&self.rendition, |r| groups.is_skipped(r)) {
								return Poll::Ready(ended(done));
							}
							let end = follow.end.clone()?;
							match follow.latest.take() {
								// The live reader already checked every timestamp needed to place it.
								// A declared end also gives the last sample's end without a fetch.
								Some((index::Group::Headers(..), _, _)) if end.is_some() => {
									return follow.finish(&self.rendition, None, end).map(ended);
								}
								None => return follow.finish(&self.rendition, None, None).map(ended),
								Some((index::Group::Payload(group), _, reach)) => Step::End(group, Some(reach)),
								Some((index::Group::Headers(group, _), _, _)) => {
									// Wire times are running maxima for reordered samples. Only the
									// payload gives true PTS spacing, Opus durations and stop markers.
									let index::Reader::Headers(_, track, _) = groups else {
										unreachable!()
									};
									let Some(rendition) = self.rendition.upgrade() else {
										return Poll::Ready(Ok(WatchEnd::Ended));
									};
									Step::Tail(rendition.probe(track, group.start, "tail").into_inner())
								}
							}
						}
					};
				}
				Step::First(group, recovery) => {
					let start = group.start();
					let first = match group {
						index::Group::Payload(group) => match ready!(group.poll_read_frame(waiter)) {
							Ok(frame) => frame.and_then(|frame| {
								first_frame(&follow.container, group.start, frame, follow.probe.as_mut())
							}),
							Err(_) if recovery.is_some() => {
								let start = group.start;
								follow.record_unproven(&self.rendition, start..start.saturating_add(1));
								let Step::First(_, Some(recovery)) = std::mem::replace(&mut self.step, Step::Next)
								else {
									unreachable!("in First with recovery");
								};
								self.step = Step::Recover(recovery);
								continue;
							}
							Err(err) => return Poll::Ready(Err(err.into())),
						},
						// A reader joining mid-group has no keyframe or discontinuity to place.
						index::Group::Headers(group, _) if group.index() != 0 => None,
						index::Group::Headers(group, format) => match ready!(group.poll_next_header(waiter))? {
							Some(header) => match format.first(group.start, header) {
								index::Start::Placed(first) => first,
								index::Start::Check(header) => {
									self.step = Step::Candidate(group.clone(), *format, header);
									continue;
								}
							},
							None => None,
						},
					};
					let Step::First(group, recovery) = std::mem::replace(&mut self.step, Step::Next) else {
						unreachable!("reading the first frame");
					};
					if let Some(recovery) = recovery {
						self.step = Step::Recover(recovery);
					}
					let done = follow.first(&self.rendition, group, first);
					self.mark_caught_up(start);
					if let Some(done) = done {
						return Poll::Ready(ended(done));
					}
				}
				Step::Candidate(group, format, header) => {
					let second = match ready!(group.poll_next_header(waiter)) {
						Ok(second) => second,
						Err(err) => {
							let done = follow.unavailable(&self.rendition, group.clone(), *format, *header, err);
							self.step = Step::Next;
							if let Some(done) = done {
								return Poll::Ready(ended(done));
							}
							continue;
						}
					};
					// A marker can end at its own timestamp. Only a later end declares
					// presentation time for a lone frame.
					if second.is_none() && group.end().is_none_or(|end| end == header.timestamp.value()) {
						let Some(index::Reader::Headers(_, track, _)) = &self.groups else {
							unreachable!()
						};
						let Some(rendition) = self.rendition.upgrade() else {
							return Poll::Ready(Ok(WatchEnd::Ended));
						};
						self.step = Step::Marker(
							rendition.probe_first(track, group.start, "marker"),
							Box::new(group.clone()),
							*format,
							*header,
						);
						continue;
					}
					let mut first = First::header(group.start, *header);
					if let (Some(First::Media(_, _, reach, ..)), Some(second)) = (&mut first, second) {
						reach.stamps.extend(second.timestamp.as_nanos().ok());
					}
					let group = index::Group::Headers(group.clone(), *format);
					self.step = Step::Next;
					let start = group.start();
					if let Some(done) = follow.first(&self.rendition, group, first) {
						return Poll::Ready(ended(done));
					}
					self.mark_caught_up(start);
				}
				Step::Marker(probe, group, format, header) => {
					let done = match ready!(probe.poll_first(waiter)) {
						Ok(frame) => {
							let Probe::Read(payload) = probe else {
								unreachable!("read its first frame");
							};
							let start = payload.start;
							let first = frame.and_then(|frame| first_frame(&follow.container, start, frame, None));
							let done = follow.first(&self.rendition, index::Group::Payload(payload.clone()), first);
							self.step = Step::Next;
							self.mark_caught_up(start);
							done
						}
						Err(err) => {
							let done = follow.unavailable(&self.rendition, (**group).clone(), *format, *header, err);
							self.step = Step::Next;
							done
						}
					};
					if let Some(done) = done {
						return Poll::Ready(ended(done));
					}
				}
				Step::Tail(fetch) => {
					self.step = Step::End(ready!(kio::Task::poll(fetch, waiter))?, Some(Reach::default()));
				}
				Step::End(group, reach) => {
					if let Ok(Some(end)) = follow.end
						&& !follow.grid.pending()
					{
						return follow.finish(&self.rendition, None, Some(end)).map(ended);
					}
					// Read once the track has ended so every frame is in. Fails when the group does:
					// its last segment would otherwise be listed complete but truncated.
					let reach_mut = reach.as_mut().expect("read to its end once");
					while let Some(frame) = ready!(group.poll_read_frame(waiter))? {
						// The container says what a frame holds: a marker's payload is empty only once decoded.
						if let Ok(decoded) = moq_mux::container::Container::decode(&*follow.container, frame) {
							reach_mut.add(decoded);
						}
					}
					let (reach, end) = reach
						.take()
						.expect("read to its end once")
						.finish(follow.spacing, follow.interval);
					return follow.finish(&self.rendition, reach, end).map(ended);
				}
			}
		}
	}
}

impl kio::Task for WatchMedia {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.follow.is_none() {
			let Some(follow) = self.rendition.upgrade().map(|rendition| Follow::new(&rendition)) else {
				return Poll::Ready(());
			};
			self.follow = Some(follow);
		}
		let result = ready!(self.poll_watch(waiter));
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(());
		};
		let track = self.follow.take().expect("taken on the first poll").track;
		match result {
			Ok(WatchEnd::Ended) => rendition.end(),
			Ok(WatchEnd::Unserved) => rendition.live.unserve(),
			// A minted sibling refused under `Config::named` closes the window without marking it
			// ended (`EXT-X-ENDLIST`) or logging a media failure.
			Ok(WatchEnd::Minted) => {}
			// A bound sibling that ended takes its track down with it: that ended the rendition,
			// whose retained rows drain, rather than failing it. A window cut or failed already
			// keeps how it stopped.
			Err(_) if !rendition.media.admits(&rendition.live) => {}
			// Never retried (the origin already rides out transient source failures), and not
			// papered over with gaps: the rendition's playlist answers the error.
			Err(err) => {
				tracing::error!(%track, %err, "media track failed; failing the rendition's playlist");
				rendition.fail(crate::Error::MediaFailed {
					track,
					source: Box::new(err),
				});
			}
		}
		rendition.close();
		Poll::Ready(())
	}
}
