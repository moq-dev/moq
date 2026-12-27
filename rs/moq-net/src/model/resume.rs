//! Serve a front's logical track straight from its routes' copies.
//!
//! A front serves each track through one route at a time and switches when that route
//! dies, withdraws, or is beaten by another with the same identity. Routes with one identity
//! serve one broadcast, so every route's copy of a track holds the same groups and frames. A reader of the logical
//! track therefore reads the serving route's copy directly, through its own
//! [`Subscriber`]: nothing is copied, and with one route it is a passthrough.
//!
//! A switch splits the reader's subscription at one boundary: the largest group any copy
//! holds, never below the newest handed out. Each reader subscribes to the new copy from the
//! boundary, past the frames of it a copy holds from its first, which that copy adopts once
//! the rest lands so a later reader finds the group whole. Each copy it replaces is capped at
//! the boundary on the wire at once, stopping the boundary group at that same frame, so it
//! finishes the groups up to it and sends nothing newer. A replaced copy is kept while it
//! may still deliver a group under its cap the
//! reader lacks (unread, or still landing within the grace a passed group is waited for),
//! and while a group still read is read from it or may continue from it (it holds that
//! group, or may yet get it). Nothing under the cap is waited for past the reader's budget,
//! counted once the serving copy holds a group past the boundary, so the boundary group, the
//! latest, never is. The serving copy draining cleanly ends the track only once nothing it
//! replaced may still deliver below that end. Until then, a copy that ran out still hands
//! out a group landing on it late, one still in flight below the end its session settled. A
//! reader that never asked for a group keeps no copy.
//!
//! A new copy is asked from the boundary, so it never has the groups below the reader's
//! local floor that the copies it replaced cached. Lowering that floor asks the newest route
//! for them through a backfill: another copy of that route, bounded to the groups the floor
//! newly covers, and kept like a replaced copy. A switch asks the same way for the groups
//! below the boundary that the reader still lacks, from the lowest one no replaced copy holds
//! under its cap, and again once a replaced copy fails: one late, reordered, or in flight on
//! the replaced route still arrives within the reader's budget, as it would on one cursor. An
//! ordered read counts that budget once for each gap, from when a group above it first arrived,
//! however many routes it is switched through meanwhile.
//!
//! A group carries on across the switch through its [`Recover`]: once its copy stalls while
//! a newer route serves, it continues from the serving route's copy of the same group at the
//! same frame, found in that copy's cache or fetched from it, skipping the bytes of a frame
//! already read. Once its copy fails, any other copy still holding the group continues it
//! first, since a group's name fixes its content. Once the track ended cleanly, no standby moves
//! it off a stalled copy, so once the stall outlasts the reader's budget, another copy that
//! gives the read progress continues it rather than the group going stale.
//!
//! A group is handed out once however many copies deliver it: the reader skips any
//! key its [`track::Subscriber`] already handed out, the same record that keeps a
//! direct reader from taking a re-created group twice.
//!
//! A reader polled for drops reports what the serving copy gave up, other than a route
//! failure, once no copy it replaced may still deliver it. A route change discards what the
//! former serving copy gave up and the reader had yet to report.
//!
//! A skip is the content's own, which every copy of the identity shares, so it outlives the copy
//! that declared it: the front keeps the outgoing copy's skips and readers add any later ones
//! as they let go. Every reader reports and answers cache queries from the logical track's
//! [`Skips`], one joining later too.

use rangemap::{RangeMap, RangeSet};

use std::collections::{BTreeMap, BTreeSet};

use std::ops::Bound;
use std::sync::{Arc, PoisonError, Weak};
use std::sync::{Mutex, MutexGuard};
use std::task::{Poll, ready};
use std::time::Duration;

use crate::clock::Instant;
use crate::{Error, Result, StreamError, group, stats, track};

use super::delivered::Delivered;
use super::idle::{Idle, Walk};
use super::record::{Pending, Record, Report};
use super::skips::Skips;
use super::subscription::{
	Accounted, Budget, Containing, Cover, Holdings, Position, Resolved, Subscription, Unheld, Window,
};
use super::track::Failure;
use crate::ledger;

/// Shared by the front, its readers and their backfills until the last copy lets go.
#[derive(Default)]
struct Harvest(Mutex<Harvested>);

#[derive(Default)]
struct Harvested {
	below: u64,
	seen: track::SkipsSeen,
	// A backfill can close while its generation still serves. Keep its full scan
	// independent so later live skips above the floor stay out of the logical cache.
	released: track::SkipsSeen,
}

impl Harvest {
	fn release(&self, track: &track::Consumer, skips: &Skips) {
		let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		let runs = track.skips_since(&mut held.released, u64::MAX, &kio::Waiter::noop());
		if !runs.is_empty() {
			skips.learn(&runs);
		}
	}

	fn keep(&self, track: &track::Consumer, skips: &Skips, below: u64, waiter: &kio::Waiter) {
		let mut held = self.0.lock().unwrap_or_else(PoisonError::into_inner);
		let below = held.below.max(below);
		// The first revision scan covers the whole prefix. A wider reader also needs older
		// revisions in just the newly exposed span. Read it first so a racing skip is in
		// that snapshot or the revision scan (possibly both).
		let extra = (0 < held.below && held.below < below).then(|| track.skipped_in(held.below..below, waiter));
		// Even at the latest revision, park each reader independently of who scanned first.
		let mut runs = track.skips_since(&mut held.seen, below, waiter);
		if let Some(extra) = extra {
			runs.extend(extra);
		}
		if !runs.is_empty() {
			skips.learn(&runs);
		}
		held.below = below;
	}
}

/// What the front says about a logical track: the copy to read now, and how it ended.
#[derive(Default)]
struct Route {
	/// Bumped whenever `copy` changes, so a reader can tell a replacement apart.
	generation: u64,
	/// Shared by every copy of this generation.
	harvest: Arc<Harvest>,
	/// The serving route's copy; `None` while nobody reads the track, between routes, or
	/// once the front let go.
	copy: Option<track::Consumer>,
	/// The last generation whose route was withdrawn: it refuses anything new, while what it
	/// accepted runs to its end.
	withdrawn: Option<u64>,
	/// The copy the front let go of when nobody read the track, until the front serves
	/// another or its source detaches: a whole group it still caches is served without
	/// waking the front. A lazy handle, so it keeps neither the copy nor its route alive.
	parked: Option<track::Consumer>,
	/// Whether the front may replace the copy, or how it finished.
	phase: Phase,
	/// The copy the front asked for while its info is in flight, by stage id: a fetch goes
	/// to it at once, and hands its group out only once that copy is spliced.
	staged: Option<(u64, track::Consumer)>,
	/// The stage the serving copy was spliced from, if any.
	spliced: Option<u64>,
	/// The id the next stage takes.
	next_stage: u64,
	/// Bumped each time the table moves while the serving route still wins: the news a
	/// group its route withdrew waits for, as the copy it was asked of stays.
	news: u64,
	/// The `news` when `copy`'s route was asked for it, before its info arrived. A group lost
	/// after the table moved may already have the news it waits for.
	served_at: u64,
	/// The copy the track comes from: the selected route's, unless that has yet to ask for one.
	/// Not always `copy`, which may drain from the route before.
	via: Option<track::Consumer>,
}

impl Route {
	/// Whether the front stages a copy to replace the serving one, so what that one closed short
	/// may continue there. A withdrawn one's groups end as with one route instead.
	fn replacing(&self) -> bool {
		self.staged.is_some() && self.withdrawn != Some(self.generation)
	}

	/// The copy a withdrawn route left, serving or the one the track ended on, and its generation.
	/// It refuses every fetch, so a group that closed ends as it closed once it does.
	fn settling(&self) -> Option<(u64, track::Consumer)> {
		let (generation, copy) = match &self.phase {
			Phase::Finished { last, .. } => last.clone(),
			_ => (self.generation, self.copy.clone()),
		};
		let copy = copy.filter(|copy| self.withdrawn == Some(generation) && !route_lost(copy))?;
		Some((generation, copy))
	}

	/// Ready once the route moved past `generation`, or the track ended. Reads only the
	/// route and `generation`, so a [`kio::Watch`] may skip it while neither changed.
	fn moved_past(&self, generation: u64) -> Poll<()> {
		match self.generation != generation || self.phase.terminal() {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}

	/// The copy a read goes to first. Once the track finished, that is the copy it ended
	/// on until that copy fails: one the front serves after the end caches nothing, so
	/// asking it would send upstream what the last copy still answers.
	fn answering(&self) -> Option<(u64, &track::Consumer)> {
		match &self.phase {
			Phase::Finished {
				last: (generation, Some(copy)),
				..
			} if !copy_failed(copy) => Some((*generation, copy)),
			_ => self.copy.as_ref().map(|copy| (self.generation, copy)),
		}
	}
}

#[derive(Default)]
enum Phase {
	#[default]
	Open,
	/// Readers follow the last copy to its end; no front will replace it.
	Concluded,
	/// The front ended the track cleanly. Its readers stay on the generation and copy it
	/// ended on (`last`), which holds everything below the end. While `routed`, the front
	/// still replaces the serving copy when its source changes, for the group reads and
	/// fetches still holding the track, so they move off a route that dies.
	Finished {
		last: (u64, Option<track::Consumer>),
		harvest: Arc<Harvest>,
		routed: bool,
	},
	/// The front failed the track for good.
	Failed(Error),
}

impl Phase {
	fn terminal(&self) -> bool {
		!matches!(self, Self::Open)
	}

	/// Whether a front may still replace the copy.
	fn moves(&self) -> bool {
		matches!(self, Self::Open | Self::Finished { routed: true, .. })
	}

	/// The front's verdict on the track, once it gave one.
	fn end(&self) -> Option<Result<()>> {
		match self {
			Self::Finished { .. } => Some(Ok(())),
			Self::Failed(err) => Some(Err(err.clone())),
			Self::Open | Self::Concluded => None,
		}
	}
}

// Check Send once here. A reader points back to its route and all of its readers.
type ReaderLock = crate::util::SendCell<Mutex<Reader>>;

/// Every reader of a logical track, so a new copy subscribes them all as it is served:
/// one that is not reading right now still gets what that copy delivers.
type Readers = Arc<Mutex<Vec<Weak<ReaderLock>>>>;

/// The front's side of a logical track: which copy serves it, and how it ends.
///
/// Dropping it concludes the track: readers follow the last copy to its end, since no
/// front is left to replace it. [`Producer::release`] also lets go of that copy, so it
/// stops keeping its route subscribed however long the logical track's state stays
/// allocated.
pub(super) struct Producer {
	state: kio::Producer<Route>,
	readers: Readers,
	/// What the readers' counts and the copies' stand-ins count for.
	front: track::Front,
	skips: Arc<Skips>,
}

impl Producer {
	pub(super) fn new() -> Self {
		Self {
			state: kio::Producer::default(),
			readers: Readers::default(),
			front: track::Front::new(),
			skips: Arc::default(),
		}
	}

	/// The readers, or `None` until every one of `subscribers` is here: a subscription not
	/// yet polled has demand but no reader.
	fn readers(&self, subscribers: usize) -> Option<Vec<Arc<ReaderLock>>> {
		let readers: Vec<_> = self
			.readers
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.iter()
			.filter_map(Weak::upgrade)
			.collect();
		(readers.len() == subscribers && !readers.is_empty()).then_some(readers)
	}

	/// The readers' demand on a new copy, with each reader resuming where it got to.
	#[cfg(test)]
	pub(super) fn subscription(&self, demand: Subscription, subscribers: usize) -> Subscription {
		self.asked(demand, subscribers).0
	}

	/// Subscribe `copy` to the readers' demand, with each reader resuming where it got to,
	/// lending it the frames held of the group the demand resumes past.
	pub(super) fn subscribe(&self, copy: &track::Consumer, demand: Subscription, subscribers: usize) -> Held {
		let (demand, handoff) = self.asked(demand, subscribers);
		let resume = demand.resume;
		let mut sub = copy.subscribe(demand);
		// Until a reader's copy counts what it reads, stand in for them, so a group that lands
		// first is still owed.
		sub.stand_in(self.front);
		// Once subscribed, so the copy's state exists to hold the loan.
		if let (Some(handoff), Some(resume)) = (handoff, resume) {
			sub.lend_head(resume.group, &handoff);
		}
		Held::new(sub)
	}

	/// [`Self::subscribe`]'s demand, and the hand-off of the head it resumes past.
	fn asked(&self, mut demand: Subscription, subscribers: usize) -> (Subscription, Option<Arc<group::Handoff>>) {
		// A subscription not yet polled still needs the original ranges, so never narrow the
		// aggregate until every contribution is here.
		let Some(readers) = self.readers(subscribers) else {
			return (demand, None);
		};
		let mut ranges = Vec::new();
		let mut resume = Resume::default();
		for reader in &readers {
			// Ranges and resume under one lock, so a reader moving on between them cannot ask
			// a range from one group and resume past another.
			let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
			let preferences: Vec<_> = {
				let current = reader.subscription.read();
				current
					.ranges()
					.map(|(key, range)| (key, (range, current.placed(key))))
					.collect()
			};
			ranges.extend(reader.resumed(&preferences).into_iter().map(|(_, asked)| asked));
			resume.add(&reader);
		}
		(demand.ranges, demand.placed) = split(ranges);
		let resume = resume.lowest();
		demand.resume = resume.as_ref().map(|(resume, _)| *resume);
		(demand, resume.map(|(_, handoff)| handoff))
	}

	/// Keep `held` asking for the readers' demand of `weak`, as [`Self::subscription`] folds
	/// it. Returns `false` once no reader is left, to let it go. Once every reader is here,
	/// a change costs the ranges it touched: a reader's edit reaches `held` as an edit too.
	pub(super) fn follow(&self, held: &mut Held, weak: &track::TrackWeak) -> bool {
		let Some((terms, subscribers)) = weak.terms() else {
			return false;
		};
		let Some(readers) = self.readers(subscribers) else {
			held.fold = None;
			if let Some((demand, _)) = weak.subscription() {
				let _ = held.sub.update(demand);
			}
			return true;
		};
		let fold = match &mut held.fold {
			Some(fold) if fold.feed == terms.feed => fold,
			_ => {
				// Asked whole, every range of every reader keyed by its place in the fold.
				let mut fold = Fold {
					feed: terms.feed,
					..Default::default()
				};
				let mut ranges = Vec::new();
				let mut resume = Resume::default();
				for reader in &readers {
					// Ranges and resume under one lock, as `asked` takes them.
					let mut locked = reader.lock().unwrap_or_else(PoisonError::into_inner);
					ranges.extend(fold.fold(&mut locked, None).into_iter().map(|(_, asked)| asked));
					resume.add(&locked);
				}
				// Asked whole, it resumes where the readers got to, as a new copy is asked. An edit
				// keeps that resume, as a reader's own copy does.
				let resume = resume.lowest();
				if let Some((resume, handoff)) = &resume {
					held.sub.lend_head(resume.group, handoff);
				}
				let resume = resume.map(|(resume, _)| resume);
				let (ranges, placed) = split(ranges);
				let _ = held.sub.update(Subscription {
					ranges,
					resume,
					placed,
					..terms
				});
				let keyed = held
					.sub
					.preferences()
					.read()
					.ranges()
					.map(|(key, _)| key)
					.eq(0..fold.next);
				if !keyed {
					let _ = held.sub.preferences().rekey(0..fold.next);
				}
				held.fold = Some(fold);
				return true;
			}
		};
		let mut edit = track::Edit::default();
		let mut seen = std::collections::HashSet::with_capacity(readers.len());
		for reader in &readers {
			let (id, retire, add) = fold.refold(reader);
			seen.insert(id);
			edit.retire.extend(retire);
			for (key, (range, placed)) in add {
				edit.add.push((key, range));
				if let Some(group) = placed {
					edit.placed.insert(key, group);
				}
			}
		}
		// Readers that left take their ranges with them.
		fold.readers.retain(|id, folded| {
			let kept = seen.contains(id);
			if !kept {
				edit.retire.extend(folded.keys.values().copied());
			}
			kept
		});
		let _ = held.sub.preferences().edit(edit);
		true
	}

	/// Stage `copy`, whose info is still in flight, for fetches until the returned
	/// [`Staged`] is spliced with [`Self::splice`] or dropped.
	pub(super) fn stage(&self, copy: track::Consumer) -> Staged {
		let (id, news) = match self.state.write() {
			Ok(mut route) => {
				let id = route.next_stage;
				route.next_stage += 1;
				route.staged = Some((id, copy));
				(id, route.news)
			}
			Err(_) => (u64::MAX, 0),
		};
		Staged {
			id,
			news,
			state: self.state.clone(),
		}
	}

	/// Serve the track from `copy` from now on, subscribing every reader to it.
	#[cfg(any(test, feature = "_fuzz"))]
	pub(super) fn serve(&self, copy: track::Consumer) {
		self.serve_from(copy, None);
	}

	/// Serve the track from `copy`, the one `staged` was made for, subscribing every reader
	/// to it: what was fetched from it is handed out from here on.
	pub(super) fn splice(&self, copy: track::Consumer, staged: Staged) {
		self.serve_from(copy, Some(&staged));
	}

	fn serve_from(&self, copy: track::Consumer, staged: Option<&Staged>) {
		let stage = staged.map(|staged| staged.id);
		let mut outgoing = None;
		if let Ok(mut route) = self.state.write() {
			route.generation += 1;
			route.served_at = staged.map_or(route.news, |staged| staged.news);
			let harvest = std::mem::take(&mut route.harvest);
			outgoing = route
				.copy
				.replace(copy)
				.or(route.parked.take())
				.map(|track| (track, harvest));
			route.spliced = stage;
			if stage.is_some() && route.staged.as_ref().map(|(id, _)| *id) == stage {
				route.staged = None;
			}
		}
		if let Some((track, harvest)) = outgoing {
			harvest.release(&track, &self.skips);
		}
		let readers = {
			let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
			readers.retain(|reader| reader.strong_count() > 0);
			readers.clone()
		};
		for reader in readers.iter().filter_map(Weak::upgrade) {
			reader
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.sync(&kio::Waiter::noop());
		}
	}

	/// Name the copy the track comes from; see [`Route::via`].
	pub(super) fn comes_from(&self, copy: Option<&track::Consumer>) {
		let same = match (&self.state.read().via, copy) {
			(Some(held), Some(copy)) => held.same_channel(copy),
			(held, copy) => held.is_none() && copy.is_none(),
		};
		if same {
			return;
		}
		// Dropped once the lock is released.
		let _old = match self.state.write() {
			Ok(mut route) => std::mem::replace(&mut route.via, copy.cloned()),
			Err(_) => return,
		};
	}

	/// The table moved while the serving route still wins; see [`Route::news`].
	pub(super) fn news(&self) {
		if let Ok(mut route) = self.state.write() {
			route.news += 1;
		}
	}

	/// The serving copy's route was withdrawn; see [`Route::withdrawn`].
	pub(super) fn withdrew(&self) {
		if let Ok(mut route) = self.state.write() {
			route.withdrawn = Some(route.generation);
		}
	}

	/// Let go of the serving copy: nobody reads the track, so its route goes idle. Its skips
	/// are kept now, while the copy still holds them: a parked handle may not.
	pub(super) fn park(&self) {
		let mut parked = None;
		if let Ok(mut route) = self.state.write()
			&& route.copy.is_some()
		{
			route.generation += 1;
			route.parked = route.copy.take();
			parked = route.parked.clone();
			route.spliced = None;
		}
		self.keep_skips(parked);
	}

	/// Stop serving whole groups from the parked copy: its source detached, so a fetch
	/// resolves the current route again.
	pub(super) fn unpark(&self) {
		let parked = self.state.write().ok().and_then(|mut route| route.parked.take());
		self.keep_skips(parked);
	}

	/// Keep even the skips a parked or released copy may lose before another reader comes.
	fn keep_skips(&self, copy: Option<track::Consumer>) {
		if let Some(copy) = copy {
			self.skips.learn(&copy.skips());
		}
	}

	/// Whether the track already ended, cleanly or not: its copy feeds it nothing more.
	pub(super) fn ended(&self) -> bool {
		self.state.read().phase.end().is_some()
	}

	/// Whether a front may still replace the copy: the track is open, or finished with
	/// reads still to move off a dying route.
	pub(super) fn moves(&self) -> bool {
		self.state.read().phase.moves()
	}

	/// The track ended: cleanly with `Ok`, or failed for good. A clean end still moves to
	/// each copy the front serves from until it concludes.
	pub(super) fn end(&self, result: Result<()>) {
		if let Ok(mut route) = self.state.write()
			&& route.phase.end().is_none()
		{
			route.phase = match result {
				Ok(()) => Phase::Finished {
					last: (route.generation, route.copy.clone()),
					harvest: route.harvest.clone(),
					routed: !matches!(route.phase, Phase::Concluded),
				},
				Err(err) => Phase::Failed(err),
			};
		}
	}

	/// No front will replace the serving copy: readers follow it to its end, while this
	/// still holds it for the readers on their way.
	pub(super) fn conclude(&self) {
		if let Ok(mut route) = self.state.write() {
			match &mut route.phase {
				Phase::Open => route.phase = Phase::Concluded,
				Phase::Finished { routed, .. } => *routed = false,
				Phase::Concluded | Phase::Failed(_) => {}
			}
		}
	}

	/// Let go of the serving copy once no front will replace it and nobody reads the
	/// track. Same generation: a reader on the copy keeps it as the serving one.
	pub(super) fn release(self) {
		let mut released = None;
		if let Ok(mut route) = self.state.write() {
			released = route.copy.take().or(route.parked.take());
			route.via = None;
			route.spliced = None;
			if let Phase::Finished { last: (_, copy), .. } = &mut route.phase {
				*copy = None;
			}
		}
		self.keep_skips(released);
	}

	pub(super) fn consume(&self) -> Consumer {
		Consumer {
			state: self.state.consume(),
			readers: self.readers.clone(),
			front: self.front,
			skips: self.skips.clone(),
		}
	}
}

impl Drop for Producer {
	fn drop(&mut self) {
		self.conclude();
	}
}

/// A copy staged with [`Producer::stage`]. Dropping it unspliced (its info was refused, its
/// source left, or nobody reads the track) withdraws it, so a fetch sent to it asks the
/// next route instead.
pub(super) struct Staged {
	id: u64,
	/// The [`Route::news`] when it was staged.
	news: u64,
	state: kio::Producer<Route>,
}

impl Drop for Staged {
	fn drop(&mut self) {
		if let Ok(mut route) = self.state.write()
			&& route.staged.as_ref().is_some_and(|(id, _)| *id == self.id)
		{
			route.staged = None;
		}
	}
}

/// A reader's handle on a logical track's [`Producer`].
#[derive(Clone)]
pub(super) struct Consumer {
	state: kio::Consumer<Route>,
	readers: Readers,
	/// See [`Producer::front`].
	front: track::Front,
	/// What any copy of the track declared skipped, which outlives that copy.
	skips: Arc<Skips>,
}

impl Consumer {
	/// Bill the track's [`Skips`] to `cache`, the logical track's account.
	pub(super) fn bind_skips(&self, cache: &Arc<crate::model::cache::Track>) {
		self.skips.bind(cache);
	}

	/// What any copy of the track declared skipped, kept past that copy.
	pub(super) fn skips(&self) -> &Skips {
		&self.skips
	}

	/// The copy a read goes to first: the serving route's, or the one a finished track
	/// ended on while it has not failed.
	pub(super) fn serving(&self) -> Option<track::Consumer> {
		self.state.read().answering().map(|(_, copy)| copy.clone())
	}

	/// Wait until a copy serves the track, or it ended and none will. A track nobody read lets
	/// go of its copy but keeps its info, so a returning reader has the info before a copy.
	#[cfg(feature = "async")]
	pub(super) fn poll_served(&self, waiter: &kio::Waiter) -> Poll<()> {
		let served = self.state.poll(waiter, |route| {
			match route.answering().is_some() || route.phase.terminal() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		});
		// Closed: the front is gone, and no copy will come.
		served.map(|_| ())
	}

	/// The copy a read goes to first and the generation it serves at (the route's, when
	/// none), and whether the track ended.
	pub(super) fn answering(&self) -> (u64, Option<track::Consumer>, bool) {
		let route = self.state.read();
		let terminal = route.phase.terminal();
		match route.answering() {
			Some((generation, copy)) => (generation, Some(copy.clone()), terminal),
			None => (route.generation, None, terminal),
		}
	}

	/// The copy the track comes from, waking `waiter` once another does; see [`Route::via`].
	pub(super) fn via(&self, waiter: &kio::Waiter) -> Option<track::Consumer> {
		let mut via = None;
		let _ = self.state.poll(waiter, |route| {
			via = route.via.clone();
			Poll::<()>::Pending
		});
		via
	}

	/// Whether the front serves `copy` now, and so keeps its skips once it lets go of it.
	fn serves(&self, copy: &track::Consumer) -> bool {
		(self.state.read().copy.as_ref()).is_some_and(|serving| serving.same_channel(copy))
	}

	/// The copy the front parked, while it serves none and may still serve one again.
	pub(super) fn parked(&self) -> Option<track::Consumer> {
		let route = self.state.read();
		match route.copy.is_none() && !route.phase.terminal() {
			true => route.parked.clone(),
			false => None,
		}
	}

	/// Whether `position` is the serving copy's largest and its group ended there.
	pub(super) fn largest_finished(&self, position: Position) -> bool {
		self.serving().is_some_and(|copy| copy.largest_finished(position))
	}

	/// Poll for a largest location within `bounds` newer than `seen` on the serving copy,
	/// recording it there. A copy ending is its route failing, so the logical track ends
	/// only with the route: at once when the front ends it, or with the last copy once the
	/// front concluded.
	pub(super) fn poll_largest(
		&self,
		seen: &mut Option<Position>,
		bounds: track::Bounds,
		waiter: &kio::Waiter,
	) -> Poll<Option<Position>> {
		loop {
			// One read, so a copy served just before the front concluded is the one polled.
			let (generation, copy, end) = {
				let route = self.state.read();
				let end = route.phase.terminal().then(|| route.phase.end());
				(route.generation, route.answering().map(|(_, copy)| copy.clone()), end)
			};
			// A replacement copy can start below what an earlier one reported.
			match copy.map(|copy| copy.poll_largest_after(seen, bounds, waiter)) {
				Some(Poll::Ready(Some(largest))) => return Poll::Ready(Some(largest)),
				_ if matches!(end, Some(Some(_))) => return Poll::Ready(None),
				Some(Poll::Pending) if end.is_some() => return Poll::Pending,
				Some(Poll::Ready(None)) | None if end.is_some() => return Poll::Ready(None),
				_ => {}
			}
			ready!(self.poll_changed(generation, waiter));
		}
	}

	/// Ready once the serving copy was written past `past`: with `None`, once it holds a group.
	/// Stays pending once the front settled on a last copy that was not.
	pub(super) fn poll_past(&self, past: Option<Position>, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			// One read, so a copy served just before the front concluded is the one polled.
			let (generation, copy, terminal) = {
				let route = self.state.read();
				(
					route.generation,
					route.answering().map(|(_, copy)| copy.clone()),
					route.phase.terminal(),
				)
			};
			if copy.is_some_and(|copy| copy.poll_past(past, waiter).is_ready()) {
				return Poll::Ready(());
			}
			if terminal {
				return Poll::Pending;
			}
			ready!(self.poll_changed(generation, waiter));
		}
	}

	/// Poll the serving copy for group `key`; see [`track::Consumer::poll_group`]. With no copy
	/// serving, waits for the front to serve one, and gives the group up once the front ended
	/// without one.
	pub(super) fn poll_group(&self, key: u64, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		loop {
			// One read, so a copy served just before the front concluded is the one polled.
			let (generation, copy, terminal) = {
				let route = self.state.read();
				(
					route.generation,
					route.answering().map(|(_, copy)| copy.clone()),
					route.phase.terminal(),
				)
			};
			match copy {
				Some(copy) => {
					if let Poll::Ready(group) = copy.poll_group(key, waiter) {
						return Poll::Ready(group);
					}
					// A copy the front can still replace may never hold the group; its successor may.
					if terminal {
						return Poll::Pending;
					}
				}
				None if terminal => return Poll::Ready(Ok(None)),
				None => {}
			}
			ready!(self.poll_changed(generation, waiter));
		}
	}

	/// Subscribe to the logical track with the reader's own preferences, counting each copy
	/// it reads in `audience`.
	pub(super) fn subscribe(&self, subscription: track::Preferences, audience: Option<track::Audience>) -> Subscriber {
		let (mirrored, revision) = {
			let prefs = subscription.read();
			// Only the ranges: the first sync mirrors the scalars, before it asks any copy.
			let mut mirrored = Mirrored::default();
			mirrored.session = prefs.session;
			for (key, range) in prefs.ranges() {
				mirrored.insert(key, range, prefs.placed(key));
			}
			(mirrored, prefs.revision)
		};
		let window = mirrored_window(&mirrored);
		let reader = Arc::new_cyclic(|this| {
			ReaderLock::new(Mutex::new(Reader {
				id: Reader::next_id(),
				this: this.clone(),
				frontier: Weak::new(),
				route: self.clone(),
				subscription: subscription.clone(),
				audience,
				mirrored,
				revision,
				generation: None,
				// A reader normally follows just one route. Each spare slot holds an entire copy.
				copies: Vec::with_capacity(1),
				newest: None,
				head: Weak::new(),
				first: None,
				spanned: 0..0,
				skipped: RangeSet::new(),
				resumed: None,
				unheld: BTreeSet::new(),
				refused: None,
				window,
				groups: (0, None),
				capped: kio::WaiterList::new(),
				groups_read: false,
				withheld: None,
				out: Vec::new(),
				drops: RangeMap::new(),
				stale_drops: false,
				rejudged: None,
				max_age_bound: None,
				received: RangeSet::new(),
				received_checked: None,
				fed: false,
				skips_seen: 0,
				skips_view: None,
				skips_queued: RangeSet::new(),
				waits: Vec::new(),
				#[cfg(test)]
				forgets_skips: false,
				declared: None,
			}))
		});
		// Subscribed to the serving copy at once, so groups it has now are the reader's
		// even if the route changes before the first read, and to each copy after.
		{
			let mut readers = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
			// Sweep the readers that left once the list fills, so it tracks the live count.
			if readers.len() == readers.capacity() {
				readers.retain(|reader| reader.strong_count() > 0);
				let live = readers.len();
				readers.reserve(live.max(1));
			}
			readers.push(Arc::downgrade(&reader));
		}
		reader
			.lock()
			.unwrap_or_else(PoisonError::into_inner)
			.sync(&kio::Waiter::noop());
		Subscriber {
			reader,
			subscription,
			idle: None,
		}
	}

	/// Fetch one group from whichever route serves the track. `logical` is the logical
	/// track's state, which the fetched group holds while it is read.
	pub(super) fn fetch_group(
		&self,
		key: u64,
		options: track::FetchOptions,
		logical: kio::Consumer<track::RoutedState>,
	) -> Fetching {
		Fetching {
			route: self.clone(),
			key,
			options,
			logical,
			pending: None,
			left: None,
		}
	}

	/// Register `waiter` for any change to the route, so a read that parked on a path that
	/// never looked at the route still wakes when it changes.
	pub(super) fn register(&self, waiter: &kio::Waiter) {
		let _ = self.state.poll(waiter, |_| Poll::<()>::Pending);
	}

	/// Poll for the route state to move past `generation`, or the track to end.
	pub(super) fn poll_changed(&self, generation: u64, waiter: &kio::Waiter) -> Poll<()> {
		self.state
			.poll(waiter, |route| route.moved_past(generation))
			.map(|_| ())
	}

	/// A watch on the route, for a caller that re-polls [`Route::moved_past`] against a
	/// generation it moves only once that is ready.
	fn watch(&self) -> kio::Watch<Route> {
		kio::Watch::new(self.state.clone())
	}

	/// How the logical track ended: `None` while the front may still replace its copy,
	/// `Some(None)` once it concluded (readers follow the last copy), else the front's
	/// decision.
	fn end(&self) -> Option<Option<Result<()>>> {
		let route = self.state.read();
		route.phase.terminal().then(|| route.phase.end())
	}

	/// Whether a front may still replace the copy: the track is open, or finished while
	/// its front still serves it.
	fn moves(&self) -> bool {
		self.state.read().phase.moves()
	}
}

/// Ranges a copy resolved, for a reader that holds no groups of its own: each start names the
/// group the copy resolved it to, so it is that group's start, not a time to look for among
/// groups held.
struct Placed;

impl Holdings for Placed {
	fn resolves(&self) -> bool {
		false
	}

	fn containing(&self, time: u64, _: Duration) -> Containing {
		Containing::At(time)
	}

	fn next_start(&self, _: u64) -> Option<u64> {
		None
	}

	fn complete(&self) -> bool {
		true
	}
}

/// What a reader's copy held when it placed a time start before every group it held: the
/// group holding it is older than any, so the range reaches back to the oldest group.
struct ReachedBack;

impl Holdings for ReachedBack {
	fn resolves(&self) -> bool {
		false
	}

	fn containing(&self, _: u64, _: Duration) -> Containing {
		Containing::Before
	}

	fn next_start(&self, _: u64) -> Option<u64> {
		None
	}

	fn complete(&self) -> bool {
		true
	}
}

mod copy;
mod fetch;
mod fold;
mod reader;
mod recover;
mod subscriber;

use copy::{Below, Copy, Retain, Retains, Serving, Span, Sub, copy_failed, copy_finished, raised, route_lost};
pub(super) use fetch::Fetching;
use fold::{AskedRange, Fold, Mirrored, asked, mirrored_window, split, widens};
#[cfg(test)]
use reader::Resumed;
use reader::{Change, Reader, keyed_resolution};
pub(super) use recover::{Cause, Recover, Replacement};
use subscriber::Resume;
pub(super) use subscriber::{Candidate, Held, Mirror, Subscriber};

#[cfg(test)]
mod test;

#[cfg(feature = "_fuzz")]
pub(super) mod bench;
