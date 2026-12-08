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
//! the replaced route still arrives within the reader's budget, as it would on one cursor.
//!
//! A group carries on across the switch through its [`Recover`]: once its copy stalls while
//! a newer route serves, it continues from the serving route's copy of the same group at the
//! same frame, found in that copy's cache or fetched from it, skipping the bytes of a frame
//! already read. Once its copy fails, any other copy still holding the group continues it
//! first, since a group's name fixes its content.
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
//! that declared it: a reader keeps every skip of a copy it replaces or lets go of in the logical
//! track's [`Skips`], which every reader reports and answers cache queries from, one joining
//! later too.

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
	Accounted, Budget, Containing, Cover, Holdings, Joining, Position, Resolved, Subscription, Unheld, Window,
};
use super::track::Failure;
use crate::ledger;

/// What the front says about a logical track: the copy to read now, and how it ended.
#[derive(Default)]
struct Route {
	/// Bumped whenever `copy` changes, so a reader can tell a replacement apart.
	generation: u64,
	/// The serving route's copy; `None` while nobody reads the track, between routes, or
	/// once the front let go.
	copy: Option<track::Consumer>,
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
}

impl Route {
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

/// Every reader of a logical track, so a new copy subscribes them all as it is served:
/// one that is not reading right now still gets what that copy delivers.
type Readers = Arc<Mutex<Vec<Weak<Mutex<Reader>>>>>;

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
	fn readers(&self, subscribers: usize) -> Option<Vec<Arc<Mutex<Reader>>>> {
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
		let (demand, head) = self.asked(demand, subscribers);
		let resume = demand.resume;
		let mut sub = copy.subscribe(demand);
		// Until a reader's copy counts what it reads, stand in for them, so a group that lands
		// first is still owed.
		sub.stand_in(self.front);
		// Once subscribed, so the copy's state exists to hold the loan.
		if let (Some(head), Some(resume)) = (head, resume) {
			sub.lend_head(resume.group, head);
		}
		Held::new(sub)
	}

	/// [`Self::subscribe`]'s demand, and the head it resumes past.
	fn asked(&self, mut demand: Subscription, subscribers: usize) -> (Subscription, Option<Arc<group::Head>>) {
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
		(demand, resume.map(|(_, head)| head))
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
				if let Some((resume, head)) = &resume {
					held.sub.lend_head(resume.group, head.clone());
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
		let id = match self.state.write() {
			Ok(mut route) => {
				let id = route.next_stage;
				route.next_stage += 1;
				route.staged = Some((id, copy));
				id
			}
			Err(_) => u64::MAX,
		};
		Staged {
			id,
			state: self.state.clone(),
		}
	}

	/// Serve the track from `copy` from now on, subscribing every reader to it.
	#[cfg(any(test, feature = "fuzz"))]
	pub(super) fn serve(&self, copy: track::Consumer) {
		self.serve_from(copy, None);
	}

	/// Serve the track from `copy`, the one `staged` was made for, subscribing every reader
	/// to it: what was fetched from it is handed out from here on.
	pub(super) fn splice(&self, copy: track::Consumer, staged: Staged) {
		self.serve_from(copy, Some(staged.id));
	}

	fn serve_from(&self, copy: track::Consumer, stage: Option<u64>) {
		let mut outgoing = None;
		if let Ok(mut route) = self.state.write() {
			route.generation += 1;
			outgoing = route.copy.replace(copy).or(route.parked.take());
			route.spliced = stage;
			if stage.is_some() && route.staged.as_ref().map(|(id, _)| *id) == stage {
				route.staged = None;
			}
		}
		self.keep_skips(outgoing);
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

	/// Keep the skips `copy` declared, as the front lets go of it. The front does this for every
	/// copy it serves, so a reader leaves the serving one to it. A reader may still hold a copy
	/// let go of here, as a replaced one, and keeps what it declares later as it lets go too.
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

	/// Ready once the serving copy holds a group. Stays pending once the front settled on a
	/// last copy without one.
	pub(super) fn poll_grouped(&self, waiter: &kio::Waiter) -> Poll<()> {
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
			if copy.is_some_and(|copy| copy.poll_grouped(waiter).is_ready()) {
				return Poll::Ready(());
			}
			if terminal {
				return Poll::Pending;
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
			let mut mirrored = Mirrored {
				history: prefs.history,
				..Default::default()
			};
			for (key, range) in prefs.ranges() {
				mirrored.insert(key, range, prefs.joining(key));
			}
			(mirrored, prefs.revision)
		};
		let window = mirrored_window(&mirrored);
		let reader = Arc::new_cyclic(|this| {
			Mutex::new(Reader {
				id: Reader::next_id(),
				this: this.clone(),
				route: self.clone(),
				subscription: subscription.clone(),
				audience,
				mirrored,
				revision,
				generation: None,
				copies: Vec::new(),
				newest: None,
				skipped: RangeSet::new(),
				resumed: None,
				refused: None,
				window,
				groups: (0, None),
				capped: kio::WaiterList::new(),
				groups_read: false,
				out: Vec::new(),
				drops: RangeMap::new(),
				received: RangeSet::new(),
				received_checked: None,
				skips_seen: 0,
				skips_view: None,
				skips_queued: RangeSet::new(),
				floor_skips: None,
				declared: None,
			})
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
		logical: kio::Consumer<track::TrackState>,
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

/// The time start of `range` that a copy asked from `floor` raised to it, if any: that copy's
/// resolution says nothing of which group holds it, which only a copy asked from below it
/// places. Mirrors the JS `raised`.
fn raised(range: &track::Range, floor: Option<u64>) -> Option<u64> {
	match (floor, range.start) {
		(Some(floor), track::Start::Time(time)) if time < floor => Some(time),
		_ => None,
	}
}

/// Whether `copy` lost its route, so an error read from it is no verdict on what it carried.
/// A terminal track verdict, unlike a delivery failure, still judges its content.
fn copy_failed(copy: &track::Consumer) -> bool {
	matches!(copy.poll_complete(&kio::Waiter::noop()), Poll::Ready(Err(err)) if err.retryable())
}

/// Whether the copy's route failed, even after its declared end settled, which ends its readers
/// cleanly: a group it closed short may hold more on the route replacing it. Only a session
/// ending counts then: a subscription reset alone leaves the route serving, and nothing
/// replaces it. Mirrors the JS `routeLost`.
fn route_lost(copy: &track::Consumer) -> bool {
	copy_failed(copy) || copy.aborted().is_some_and(|err| err.closing())
}

/// A route's copy, as one reader reads it.
struct Copy {
	generation: u64,
	track: track::Consumer,
	sub: Sub,
	/// Where the subscription was asked to start, so demand updates never ask for less.
	floor: Option<u64>,
	/// A backfill asked from at or below a range's time start under the serving copy's resume
	/// point: its floor is where it was asked from, not a resume point of its own, so the group
	/// holding that time, which may lie under it, is read. A backfill of gaps alone owes
	/// nothing under its floor.
	backfill: bool,
	/// Asked only for groups under the serving copy's resume point. They come as fills under
	/// where the track's live feed starts, which [`track::Consumer::may_land`] never waits
	/// for, so the reader waits for what only they may deliver until its own subscription
	/// accounts for it, it fails, or the reader's budget passes.
	fills: bool,
	/// The frames of the group at `floor` the reader already held when this copy was asked,
	/// so it asks for that group from the next frame; see [`Reader::resume_at`].
	resume: Option<Position>,
	/// The reader's ranges resolved, by the reader's key, so clamping never widens one: as
	/// the serving copy had them when this one was subscribed, until this one answers. A
	/// range left out is not resolved. The copy's own subscription keys each range as the
	/// reader does, so a change to the reader's ranges reaches it as an edit of those alone.
	resolved: BTreeMap<u64, Resolved>,
	/// Replaced by a newer route.
	replaced: bool,
	/// Capped when replaced, at the boundary the copy replacing it starts at, or for a
	/// backfill at the groups it fills: nothing past this group is taken from it or asked of
	/// it. Unset while it serves.
	until: Option<Option<u64>>,
	/// The frame of the group at `until` the copy replacing it resumes at, which its wire
	/// subscription stops before, so the two send none of the group twice; see
	/// [`Subscription::cap`]. `None` asks the group whole.
	cap: Option<Position>,
	/// The group channel ran out: cleanly with how many groups had arrived on the copy by
	/// then, since one arriving later is still in flight below its end, which a read still
	/// open takes.
	done: Option<Result<usize>>,
	/// When a newer group superseded every group under the cap: once the serving copy holds a
	/// group past it or drained, or for a backfill, when it was asked. What the reader still
	/// lacks from it is waited for from here, for no longer than the reader's budget, so the
	/// boundary group, the latest, is never past it.
	since: Option<Instant>,
	/// Held by every group handed out from this copy, so a replaced copy stays subscribed
	/// while one is still read from it.
	lease: Arc<()>,
	/// Whether it may still deliver a group the reader lacks, as [`Reader::let_go`] last
	/// judged: a drop under its bound waits for it.
	feeds: bool,
	/// The groups [`Reader::backfill_gaps`] left it to drain that the reader still lacks, each
	/// one it held then: once one no longer drains here, or the copy is let go, the serving
	/// route is asked for it after all (see [`Reader::rescan_drains`]).
	drains: BTreeSet<u64>,
}

// Boxed: a copy holds one for its whole life, and neither arm should pad every copy.
enum Sub {
	Pending(Box<kio::Pending<track::Subscribing>>),
	Ready(Box<track::Subscriber>),
}

/// Where a copy is asked from: no earlier than `floor`, up to the exclusive `end`, and the
/// group at `floor` from past the frames held of it.
struct Span {
	floor: Option<u64>,
	end: Option<u64>,
	resume: Option<Position>,
}

/// What the fills an ordered hand-out passes say of the groups below it; see
/// [`Reader::fill_owes_below`].
enum Below {
	/// None owes one.
	Clear,
	/// One still owes a group there.
	Owed,
	/// A group landed on one since its read parked: walk again.
	Landed,
}

impl Copy {
	/// The parts of `groups` under this copy's bound that its publisher declared skipped:
	/// through its subscriber once ready, which for another front's track counts every route
	/// that front holds.
	fn skipped_in(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let groups = groups.start..groups.end.min(self.end().unwrap_or(u64::MAX));
		if groups.is_empty() {
			return RangeSet::new();
		}
		match &self.sub {
			Sub::Ready(sub) => sub.skipped_in(groups, waiter),
			Sub::Pending(_) => self.track.skipped_in(groups, waiter),
		}
	}

	/// Whether this copy is of `serving`'s route, did not fail, and was asked for group `key`.
	fn asked_for(&self, serving: &track::Consumer, key: u64) -> bool {
		!matches!(self.done, Some(Err(_)))
			&& self.track.same_channel(serving)
			&& self.floor.unwrap_or(0) <= key
			&& self.end().is_none_or(|end| key < end)
	}

	/// Whether a group in `groups` may still land on this copy; see
	/// [`track::Consumer::may_land`]. Through its subscriber once ready, which for another
	/// front's track asks every copy that front still keeps.
	fn may_land(
		&self,
		groups: std::ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		match &self.sub {
			Sub::Ready(sub) => sub.may_land(groups, floor, grace, delivered, waiter),
			Sub::Pending(_) => self.track.may_land(groups, floor, grace, delivered, waiter),
		}
	}

	/// Subscribe to `track` for `reader`, from `floor` up to the exclusive `end`, each range
	/// clamped by where `resolved` places it, keyed as the reader keys it.
	fn subscribe(
		track: &track::Consumer,
		reader: &Mirrored,
		audience: Option<track::Audience>,
		at: Span,
		resolved: &BTreeMap<u64, Resolved>,
	) -> Sub {
		// The wire request carries the floor from the first message: some sessions read the
		// demand only once.
		let mut wire = reader.wire(at.floor, at.end, resolved);
		wire.resume = at.resume;
		let mut pending = track.subscribe(wire);
		pending.seat(audience);
		// Keyed by position as subscribed: the reader's own keys from then on.
		if !reader.ranges.keys().copied().eq(0..reader.ranges.len() as u64) {
			let _ = pending.preferences().rekey(reader.ranges.keys().copied());
		}
		// Each live join as the reader added it, so an answer the copy recorded since places
		// it, even one recorded before this subscription.
		let _ = pending.preferences().stamp(reader.stamps());
		Sub::Pending(Box::new(pending))
	}

	/// The copy's own subscription preferences.
	fn preferences(&self) -> &track::Preferences {
		match &self.sub {
			Sub::Pending(pending) => pending.preferences(),
			Sub::Ready(sub) => sub.preferences(),
		}
	}

	/// The first group past where this copy was replaced, if any: one replaced before
	/// any group ends at 0, and one replaced at `u64::MAX` has no end.
	fn end(&self) -> Option<u64> {
		self.until
			.and_then(|last| last.map_or(Some(0), |last| last.checked_add(1)))
	}

	/// Mirror `change` to the reader's preferences, which now read as `reader`.
	fn update(&mut self, reader: &Mirrored, change: &Change) {
		self.reopen();
		match change {
			Change::Scalars => self.send(reader, []),
			Change::Edit { edited, retuned } => {
				let added: Vec<u64> = edited
					.iter()
					.copied()
					.filter(|key| reader.ranges.contains_key(key))
					.collect();
				for key in edited {
					self.resolved.remove(key);
				}
				// Added ranges resolve against this copy's cache now, as any subscriber's do;
				// a copy still unanswered resolves them once it answers.
				if let Sub::Ready(sub) = &mut self.sub {
					let subscription = reader.subscription(added.iter().copied());
					for (key, resolved) in added.iter().zip(sub.resolve_ranges(&subscription)) {
						if let Some(resolved) = resolved {
							self.resolved.insert(*key, resolved);
						}
					}
				}
				self.send(reader, edited.iter().chain(retuned).copied());
			}
			Change::All => {
				// Replaced ranges resolve against this copy's cache now, as any subscriber's
				// do, and the copy resolves them all again too.
				self.resolved = match &mut self.sub {
					Sub::Ready(sub) => keyed_resolution(
						reader.ranges.keys().copied(),
						sub.resolve_ranges(&reader.subscription(reader.ranges.keys().copied())),
					),
					Sub::Pending(_) => BTreeMap::new(),
				};
				self.ask_whole(reader);
			}
		}
	}

	/// Ask for every range as [`Self::wire`] has it, and the resume, in one replacement.
	fn ask_whole(&mut self, reader: &Mirrored) {
		let mut wire = reader.wire(self.floor, self.end(), &self.resolved);
		wire.resume = self.resume;
		wire.cap = self.cap;
		// Each live join as the reader added it, keyed by position as replaced, noted before the
		// copy's window places it: rekeying below carries it to the reader's own keys.
		let since = (0..)
			.zip(reader.ranges.keys())
			.filter_map(|(position, key)| match reader.joining.get(key)? {
				Joining::Since(since) => Some((position, *since)),
				Joining::At(_) => None,
			});
		// Restated, as the reader's ranges were: a live join whose `max` alone changed is
		// placed afresh rather than retuned where the copy placed the old one.
		let _ = match &mut self.sub {
			Sub::Pending(pending) => {
				(pending.preferences().restate(wire)).and_then(|_| pending.preferences().stamp(since))
			}
			Sub::Ready(sub) => sub.restate_stamped(wire, since),
		};
		// Keyed by position as replaced: the reader's own keys from then on.
		let keyed = self
			.preferences()
			.read()
			.ranges()
			.map(|(key, _)| key)
			.eq(reader.ranges.keys().copied());
		if !keyed {
			let _ = self.preferences().rekey(reader.ranges.keys().copied());
		}
	}

	/// Take nothing past group `until` from this replaced copy, and ask for nothing past it on
	/// the wire, nor past `stop`, a frame of it past its first: the copy replacing it starts
	/// there. A cap only narrows what it may deliver, so a copy that ran out stays out:
	/// reopened, it would be waited on with nothing left to wake the reader.
	///
	/// The rest of the group at `until` comes from the copy replacing it: a read of it here
	/// stalls at `stop`, and its [`Recover`] moves to that copy.
	fn cap(&mut self, until: u64, stop: Option<Position>, reader: &Mirrored) {
		// Where a cap stops: a frame of its last group, or past every frame.
		let limit = |until: u64, stop: Option<Position>| (until, stop.is_none(), stop.map(|stop| stop.frame));
		match self.until {
			None => {}
			Some(None) => return,
			Some(Some(capped)) if limit(until, stop) >= limit(capped, self.cap) => return,
			Some(Some(_)) => {}
		}
		self.until = Some(Some(until));
		// Its own resolution, which capping its end must not move.
		if let Sub::Ready(sub) = &mut self.sub {
			let keys = reader.ranges.keys().copied();
			self.resolved = keyed_resolution(reader.ranges.keys().copied(), sub.resolved_keys(keys));
		}
		match stop == self.cap {
			true => self.send(reader, reader.ranges.keys().copied()),
			// An edit carries no cap, so a new one is asked whole.
			false => {
				self.cap = stop;
				self.ask_whole(reader);
			}
		}
	}

	/// Read this copy again: one that ran out under the reader's old ranges, budget, or
	/// bounds may hold a group the new ones admit, and runs out again at once otherwise. A
	/// copy that failed stays failed.
	fn reopen(&mut self) {
		if matches!(self.done, Some(Ok(_))) {
			self.done = None;
		}
	}

	/// The range keyed `key` as this copy is asked for it: the reader's own, from no earlier
	/// than where it was asked to start, and through no later than where it was replaced.
	fn wire(&self, reader: &Mirrored, key: u64) -> Option<AskedRange> {
		reader.asked(key, self.floor, self.end(), self.resolved.get(&key).copied())
	}

	/// Ask for the reader's current terms, and for the ranges keyed in
	/// `keys` as [`Self::wire`] has them, answered or not: an edit of the ranges that moved.
	fn send(&mut self, reader: &Mirrored, keys: impl IntoIterator<Item = u64>) {
		let (mut retire, mut add, mut placed) = (Vec::new(), Vec::new(), BTreeMap::new());
		{
			let held = self.preferences().read();
			// A feed an edit can't carry is asked whole, which keys the ranges by position.
			if held.feed != reader.feed {
				drop(held);
				return self.update(reader, &Change::All);
			}
			for key in keys {
				let wire = self.wire(reader, key);
				if wire == held.range(key).map(|range| (range, held.placed(key))) {
					continue;
				}
				match wire {
					Some((range, group)) => {
						add.push((key, range));
						placed.extend(group.map(|group| (key, group)));
					}
					None => retire.push(key),
				}
			}
		}
		let edit = track::Edit { retire, add, placed };
		// Each live join as the reader added it, noted before the copy's window places it, so
		// an answer the copy recorded since places it.
		let since = reader.stamps();
		let _ = match &mut self.sub {
			Sub::Pending(pending) => pending
				.preferences()
				.edit(edit)
				.and_then(|_| pending.preferences().stamp(since)),
			Sub::Ready(sub) => sub.edit_stamped(edit, since),
		};
	}

	/// Count what this copy reads within the reader's local `groups` while it waits on its
	/// info, so a group that lands first is owed from now, not once the reader first polls.
	fn reading(&mut self, front: track::Front, groups: (u64, Option<u64>)) {
		let start = self.start(groups.0);
		if let Sub::Pending(pending) = &mut self.sub {
			pending.reading(front, start, groups.1);
		}
	}

	/// The subscription, once the copy answered. `Err` once it refused.
	fn poll_ready(&mut self, groups: (u64, Option<u64>), waiter: &kio::Waiter) -> Poll<Result<&mut track::Subscriber>> {
		if let Sub::Pending(pending) = &self.sub {
			let sub = ready!(pending.poll_ok(waiter))?;
			// An anchor the wire kept may resolve below where the reader got to.
			// The routes judge where the reader ends, not each copy.
			let sub = sub
				.with_range((
					Bound::Included(self.start(groups.0)),
					groups.1.map_or(Bound::Unbounded, Bound::Excluded),
				))
				.parked();
			self.sub = Sub::Ready(Box::new(sub));
		}
		let Sub::Ready(sub) = &mut self.sub else { unreachable!() };
		Poll::Ready(Ok(sub))
	}

	/// The local floor `start` as this copy applies it: never below its own resume point,
	/// since groups under it were handed out by an earlier route, or never owed. A backfill
	/// has none: the reader's window and what it handed out decide what it takes.
	fn start(&self, start: u64) -> u64 {
		match self.floor {
			Some(floor) if !self.backfill => start.max(floor),
			_ => start,
		}
	}

	/// Whether `within` passed since this copy was superseded; see [`Self::since`]. Parks
	/// `waiter` until it has, so a reader waiting on the copy looks again then.
	fn expired(&self, within: Duration, waiter: &kio::Waiter) -> bool {
		self.since.is_some_and(|since| {
			since
				.checked_add(within)
				.is_some_and(|at| self.track.poll_wall(at, waiter).is_ready())
		})
	}

	/// Whether this copy drains group `key` for a reader from the local floor `start` within
	/// `budget`: replaced and still read, holding the group's head under its cap and inside its
	/// own ranges, and its read `taking` still offers it. A copy that failed or spent its drain
	/// budget delivers nothing more, even while a read still leases it, and one holding a group
	/// without its head may give that group up, so neither drains. Nor does one still
	/// unanswered, whose ranges are not placed yet. Parks `waiter` until the budget passes.
	fn may_drain(
		&self,
		key: u64,
		taking: Option<&track::Taking<'_>>,
		start: u64,
		budget: Duration,
		waiter: &kio::Waiter,
	) -> bool {
		self.replaced
			&& self.done.is_none()
			&& !self.expired(budget, waiter)
			&& self.start(start) <= key
			&& self.end().is_some_and(|end| key < end)
			&& taking.is_some_and(|taking| taking.may_take(key))
			&& !copy_failed(&self.track)
			&& self.track.peek_group(key).is_some_and(|group| group.first_frame() == 0)
	}

	/// How a reader still needs this copy, once replaced.
	fn retains(&mut self, reader: &Retain<'_>) -> Retains {
		// Only groups keep a copy: a reader that never read one keeps none, whatever its budget.
		if !reader.groups_read {
			return Retains::No;
		}
		// Superseded once the serving copy has a group past the cap.
		if self.since.is_none()
			&& let Some(end) = self.end()
			&& reader.edge.is_some_and(|edge| edge >= end)
		{
			self.since = Some(self.track.now());
		}
		// The copy is let go as a whole, so it waits out the widest budget any group gets. One
		// whose wire names every start waits for it to, however long that takes.
		let budget = reader.widest;
		let grace = match self.track.is_proven() {
			true => Duration::MAX,
			false => ledger::grace(budget),
		};
		// What is under the bound is past the reader's budget a full budget after a newer
		// group superseded it, landed or not.
		if self.done.is_none()
			&& !self.expired(budget, reader.waiter)
			&& let Some(end) = self.end()
		{
			let start = reader.groups.0;
			// From where it was asked to start, or else from what it first got. A backfill
			// owes what the reader's window hands out below its floor too.
			let floor = self.floor;
			let from = self.start(start);
			// A group still to land is waited for, as a gap is, but not one a copy declared
			// skipped: its publisher never produced it, so no route will.
			if reader
				.window
				.runs(from)
				.take_while(|run| *run.start() < end)
				.any(|run| {
					let end = run.end().saturating_add(1).min(end);
					reader
						.skipped
						.gaps(&(*run.start()..end))
						.any(|open| self.may_land(open, floor.is_some(), grace, Some(reader.delivered), reader.waiter))
				}) {
				return Retains::Wait;
			}
			// A time start no copy placed at a group yet waits on the group holding its time,
			// which starts at or before it and past any group held below it, and on the rest of
			// its range under the cap. Below the copy's first arrival too: it was asked from there.
			if reader.window.unplaced_times().any(|(time, last)| {
				let held = (self.track.peek_before(time.saturating_add(1))).map_or(0, |group| group.start);
				let end = last.map_or(end, |last| end.min(last.saturating_add(1)));
				let groups = held.max(from)..end;
				!groups.is_empty() && self.may_land(groups, true, grace, Some(reader.delivered), reader.waiter)
			}) {
				return Retains::Wait;
			}
			// A fill still owes what the reader owes under its bound and its own feed has not
			// accounted for: unanswered, it may land.
			if self.fills {
				let lacking: Vec<std::ops::Range<u64>> = (reader.owed.overlapping(&(from..end)))
					.map(|run| run.start.max(from)..run.end.min(end))
					.collect();
				let owes = !lacking.is_empty()
					&& match self.poll_ready(reader.groups, &kio::Waiter::noop()) {
						Poll::Pending => true,
						Poll::Ready(Ok(sub)) => !sub.accounts_for(&[reader.delivered], &lacking, reader.waiter),
						Poll::Ready(Err(_)) => false,
					};
				if owes {
					return Retains::Wait;
				}
			}
			// Inspect without moving either cursor: a later group poll still chooses its
			// order and applies the current bounds and drift budget. Ignore the local cap
			// here, since unread groups become eligible again when it rises.
			if let Poll::Ready(Ok(sub)) = self.poll_ready(reader.groups, &kio::Waiter::noop())
				&& sub.has_unread_group(&track::Unread {
					start,
					end: Some(end),
					delivered: reader.delivered,
				}) {
				return Retains::Wait;
			}
		}
		// A group still read from it, or that it holds or may yet get within the grace a late
		// group is waited for: a failure of the copy that group is read from continues here.
		let lands = !self.expired(grace, reader.waiter);
		let backs = |key: u64| {
			// A group at or past where it was asked to start may land even before its first
			// arrival; without a floor, only what follows its first arrival can.
			let asked = self.floor.is_some_and(|floor| self.backfill || floor <= key);
			self.track.peek_group(key).is_some()
				|| (lands && self.may_land(key..key.saturating_add(1), asked, grace, None, reader.waiter))
		};
		match Arc::strong_count(&self.lease) > 1 || reader.out.iter().any(|(key, _)| backs(*key)) {
			true => Retains::Keep,
			false => Retains::No,
		}
	}
}

/// What [`Copy::retains`] judges a replaced copy by: its reader, as it lets copies go.
struct Retain<'a> {
	groups: (u64, Option<u64>),
	window: &'a Window,
	/// The widest budget any of the reader's groups gets.
	widest: Duration,
	groups_read: bool,
	/// The newest group the serving copy has.
	edge: Option<u64>,
	delivered: &'a Delivered,
	out: &'a [(u64, Weak<()>)],
	/// What the reader lacks under the serving copy's resume point that only a fill may still
	/// deliver: no copy holds it, no other replaced copy still feeds it, and no copy declared
	/// it skipped. Empty while no copy fills.
	owed: &'a RangeSet<u64>,
	/// What the reader recorded skipped or a copy declared skipped, under the replaced copies'
	/// caps: no copy waits for it.
	skipped: &'a RangeSet<u64>,
	waiter: &'a kio::Waiter,
}

/// How a reader still needs a replaced copy; see [`Copy::retains`].
enum Retains {
	/// It may still deliver a group the reader lacks.
	Wait,
	/// It backs a group the reader handed out.
	Keep,
	/// Not at all.
	No,
}

/// One reader's subscription to a logical track; see the module docs.
pub(super) struct Subscriber {
	/// Shared with the groups it hands out, so one stuck on a dead route can follow the
	/// reader onto the next route without the reader polling for groups.
	reader: Arc<Mutex<Reader>>,
	subscription: track::Preferences,
	/// The group read that last parked, answered again without the walk until something it
	/// parked on fires, once it first parks; see [`super::idle`].
	idle: Option<Box<Idle<Walk>>>,
}

impl Subscriber {
	fn reader(&self) -> MutexGuard<'_, Reader> {
		self.reader.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The reader's preferences channel, shared with its [`track::Control`].
	pub(super) fn subscription(&self) -> &track::Preferences {
		&self.subscription
	}

	/// A handle that mirrors the reader's preferences into its copies; see [`Mirror`].
	pub(super) fn mirror(&self) -> Mirror {
		Mirror(Arc::downgrade(&self.reader))
	}
}

/// Mirrors a reader's changed preferences into its copies at once, so the change reaches
/// their sources without waiting for the reader's next poll: a reader that demotes a track
/// it has stopped reading would otherwise keep its old priority upstream.
#[derive(Clone)]
pub(super) struct Mirror(Weak<Mutex<Reader>>);

impl Mirror {
	pub(super) fn sync(&self) {
		if let Some(reader) = self.0.upgrade() {
			reader
				.lock()
				.unwrap_or_else(PoisonError::into_inner)
				.sync(&kio::Waiter::noop());
		}
	}
}

impl Subscriber {
	/// Reserve the next group not in `delivered` across copies, without handing it out: the
	/// first any copy holds in the subscription's Group Order, or the lowest for `ordered`.
	/// Unless it `parks`, a bounded reader ends once its window has nothing left on any copy;
	/// see [`Reader::exhausted`].
	///
	/// A read that parked is answered again with `Pending` until something it parked on
	/// fires: the reader's preferences, the route, a copy's answer, its cursor, or a wall
	/// deadline. What the reader changes itself (its range, what it handed out) disarms it.
	/// Another handle's read that follows the route or the preferences first only applies
	/// a change that already woke this one.
	///
	/// An `ordered` read that ends passes every key below its window's end, or its cap below
	/// that, in `delivered` for good, as [`track::Cursor::pass_end`] does: a group created
	/// there later is late. The end is the one the read ended at, taken under the same lock,
	/// so a range widened meanwhile is still read.
	pub(super) fn poll_peek_group(
		&mut self,
		ordered: bool,
		pick: track::Pick,
		parks: bool,
		record: &mut Record,
		waiter: &kio::Waiter,
	) -> Poll<std::result::Result<Option<Candidate>, Failure>> {
		let walk = Walk::new(ordered);
		if self.parked(walk, waiter) {
			return Poll::Pending;
		}
		let mut idle = Idle::start(&mut self.idle, waiter);
		let polled = {
			let waiter = idle.waiter();
			let mut reader = self.reader();
			// Registered before looking, so a route change from here on wakes the read,
			// even on a path that parks without looking at the route.
			reader.route.register(waiter);
			let polled = loop {
				if let Some(result) = reader.poll_first(ordered, pick, parks, &mut record.delivered, waiter) {
					break result;
				}
			};
			// Below the cap: a read that ran out under a lowered cap, its window or the track
			// having ended, still owes what lies above it. A read that ended leaves the gate
			// unarmed, so what this passes needs no disarm.
			let cap = reader.groups.1;
			let window = reader.window();
			let end = window.end().filter(|_| !window.is_pending());
			if let (true, Poll::Ready(Ok(None)), Some(end)) = (ordered, &polled, end) {
				let end = cap.map_or(end, |cap| cap.min(end));
				// Passing the end counts every key below it as handed out. Keep the
				// serving copy's gaps first, as when an ordered read takes a group.
				for (run, hole) in reader.take_drops_below(end, &record.delivered) {
					record.pending.insert(run, Pending::own(hole));
				}
				record.delivered.forget_below(end);
			}
			polled
		};
		idle.finish(&mut self.idle, walk, polled.is_pending());
		polled
	}

	/// Whether a group read in `walk` order would park again at once; see
	/// [`Self::poll_peek_group`].
	pub(super) fn parked(&self, walk: Walk, waiter: &kio::Waiter) -> bool {
		Idle::parked(&self.idle, walk, waiter)
	}

	/// Forget the parked group read: what the reader handed out changed, which nothing
	/// notifies.
	pub(super) fn disarm(&mut self) {
		Idle::disarm(&mut self.idle);
	}

	/// An ordered read told `keys` as a gap: a copy whose own publisher still owes them stops
	/// holding the read on them; see [`track::Subscriber::settle_own`].
	pub(super) fn settle_own(&mut self, keys: std::ops::Range<u64>) {
		for copy in self.reader().copies.iter_mut() {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.settle_own(keys.clone());
			}
		}
		Idle::disarm(&mut self.idle);
	}

	/// The parts of `groups` this reader knows were skipped, by any copy it holds. A skip is
	/// final for the whole track, so an outer front reading this one as a copy counts what a
	/// route this front still holds declared, and asks for the rest as it would of any route.
	pub(super) fn skipped_in(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		self.reader().skipped_in(groups, waiter)
	}

	/// Ask the serving copy's fills for `unproven`, kept-out keys a containing front's reader
	/// owes, as that reader asks a plain copy; see [`track::Subscriber::ask_unproven`]. Returns
	/// what those fills gave up, so a key this front's route cannot fill ends the outer read too.
	pub(super) fn ask_unproven(&self, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let mut reader = self.reader();
		let groups = reader.groups;
		match reader.copies.last_mut().map(|copy| copy.poll_ready(groups, waiter)) {
			Some(Poll::Ready(Ok(sub))) => sub.ask_unproven(unproven, waiter),
			_ => RangeSet::new(),
		}
	}

	/// Whether this reader accounts for every key of `gaps`, which none of the readers that
	/// handed out `taken` did, the first of which is its own; see [`Reader::accounts`].
	pub(super) fn accounts(
		&mut self,
		taken: &[&Delivered],
		gaps: &[std::ops::Range<u64>],
		waiter: &kio::Waiter,
	) -> bool {
		let mut reader = self.reader();
		!reader.let_go(taken[0], waiter) && reader.accounts(taken, gaps, waiter)
	}

	/// Hand out the group a [`Self::poll_peek_group`] reserved.
	pub(super) fn take(&mut self, candidate: Candidate) -> Result<group::Consumer> {
		self.disarm();
		self.reader().take(candidate)
	}

	/// The keys that landed on any copy since the last call, below `below`; see
	/// [`track::Subscriber::note_late`].
	pub(super) fn late(&mut self, below: u64) -> Vec<u64> {
		let mut reader = self.reader();
		reader
			.copies
			.iter_mut()
			.filter_map(|copy| match &mut copy.sub {
				Sub::Ready(sub) => Some(sub.late(below)),
				Sub::Pending(_) => None,
			})
			.flatten()
			.collect()
	}

	/// Park `waiter` on the group `candidate` reserved going stale, as its copy judges it.
	pub(super) fn watch_stale(&self, candidate: &Candidate, waiter: &kio::Waiter) {
		let mut reader = self.reader();
		let copy = (reader.copies.iter_mut())
			.find(|copy| Arc::ptr_eq(&copy.lease, &candidate.lease))
			.expect("the candidate's lease retains its copy");
		if let Sub::Ready(sub) = &mut copy.sub {
			sub.watch_stale(&candidate.reserved, waiter);
		}
	}

	/// Whether any copy folded `key` into its record's floor, where giving it back cannot untell it.
	#[cfg(all(test, feature = "async"))]
	fn copy_folded(&self, key: u64) -> bool {
		self.reader().copies.iter().any(|copy| match &copy.sub {
			Sub::Ready(sub) => sub.record().folded(key),
			_ => false,
		})
	}

	/// Keep group `key` out of every copy's fold too, since a copy that handed it out settled
	/// it in its own record; see [`track::Subscriber::hold`].
	#[cfg(feature = "async")]
	pub(super) fn hold(&mut self, key: Option<u64>) {
		for copy in &mut self.reader().copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.hold(key);
			}
		}
	}

	/// Take back group `key` from every copy, so whichever holds it hands it out again; see
	/// [`track::Subscriber::give_back`]. A copy that settled it on hand-out forgets that too, so
	/// it can still report the group.
	#[cfg(feature = "async")]
	pub(super) fn give_back(&mut self, key: u64) {
		for copy in &mut self.reader().copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.give_back(key);
				sub.untell(key..key + 1);
			}
		}
		self.disarm();
	}

	/// Forget the gaps in `delivered` below each group past the reader's budget, as
	/// [`Self::forget_past`] does; see [`track::Subscriber::forget_past_budget`].
	pub(super) fn forget_past_budget(&self, delivered: &mut Delivered) {
		let terms = {
			let mut reader = self.reader();
			let budget = reader.budget();
			track::FoldTerms {
				budget,
				ranges: reader.window().groups().cloned(),
			}
		};
		self.forget_past(delivered, terms, None);
	}

	/// Forget the gaps in `delivered` below each group past the budget of `terms`, an outer
	/// reader's whose `delivered` this is, judged on the newest copy that answered, but never
	/// past a group a replaced copy the reader still reads, or would under a wider budget, holds
	/// unread: as one cursor keeps what it owes, since a late group there may be fresh by its
	/// own successor on that copy. Nor past `keep`, an outer reader's own such group.
	pub(super) fn forget_past(&self, delivered: &mut Delivered, terms: track::FoldTerms, keep: Option<u64>) {
		let mut reader = self.reader();
		let Some(newest) = (reader.copies.iter()).rposition(|copy| matches!(copy.sub, Sub::Ready(_))) else {
			return;
		};
		// Every copy but the newest is replaced. Judged as the pick judges a copy under any
		// budget, not by the verdict letting it go last made: a widened budget reads an expired
		// copy again, so what it holds unread stays owed meanwhile, as on one track, until the
		// group is stale by its own successor there even at the track's max age. So a lease on
		// the copy never holds back the fold for good.
		let mut kept = keep;
		for index in 0..newest {
			if (reader.reads(&reader.copies[index], Duration::MAX, delivered, &kio::Waiter::noop())).is_none() {
				continue;
			}
			if let Sub::Ready(sub) = &mut reader.copies[index].sub
				&& let Some(owed) = sub.lowest_owed(delivered.floor(), delivered)
			{
				kept = Some(kept.map_or(owed, |kept| kept.min(owed)));
			}
		}
		if let Sub::Ready(newest) = &reader.copies[newest].sub {
			newest.forget_past_budget(delivered, terms, kept);
		}
	}

	/// Peek a cached group by key from any active copy without advancing the subscription.
	#[cfg(feature = "async")]
	pub(super) fn peek_group(&self, key: u64) -> Option<group::Consumer> {
		let reader = self.reader();
		reader.copies.iter().rev().find_map(|copy| copy.track.peek_group(key))
	}

	/// Poll for the track's declared exclusive end.
	pub(super) fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		self.reader().poll_finished(waiter)
	}

	/// The lowest group at or above `from` any copy's arrival read holds unread; see
	/// [`track::Subscriber::lowest_unread`]. Of the copies holding it, the one serving the
	/// most of it, so which copy holds a group never decides whether it can be served: one
	/// that can fetch its head serves any frame, and below its first frame a copy that can't
	/// fetches nothing, so the lowest first frame serves the rest.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn lowest_unread(&self, from: u64) -> Option<group::Consumer> {
		let reader = self.reader();
		(reader.copies.iter())
			.filter_map(|copy| match &copy.sub {
				Sub::Ready(sub) => sub.lowest_unread(from),
				Sub::Pending(_) => None,
			})
			.min_by_key(|group| (group.start, !group.fetches_from(0), group.first_frame()))
	}

	/// The lowest group at or above `from` any copy holds unread that `delivered` lacks and
	/// some budget still reads; see [`track::Subscriber::lowest_owed`].
	pub(super) fn lowest_owed(&self, from: u64, delivered: &Delivered) -> Option<u64> {
		let mut reader = self.reader();
		(reader.copies.iter_mut())
			.filter_map(|copy| match &mut copy.sub {
				Sub::Ready(sub) => sub.lowest_owed(from, delivered),
				Sub::Pending(_) => None,
			})
			.min()
	}

	/// Poll for where the serving copy's live feed starts, lowered to the fill it waits on if
	/// `fills`; see [`track::Subscriber::poll_start`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn poll_start(&mut self, fills: bool, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let mut reader = self.reader();
		let sub = ready!(reader.poll_serving(waiter));
		match sub {
			Some(sub) => sub.poll_start_from(fills, waiter),
			None => Poll::Ready(None),
		}
	}

	/// The lowest group the reader's ranges name; see [`track::Subscriber::floor`].
	pub(super) fn floor(&self) -> Option<u64> {
		self.reader().window().start()
	}

	/// The groups the reader's ranges hold, once nothing in them is left to place.
	pub(super) fn ranges(&self) -> Option<Cover> {
		let mut reader = self.reader();
		let window = reader.window();
		window.is_settled().then(|| window.groups().cloned()).flatten()
	}

	/// Whether the serving copy places ranges as its publisher would; see
	/// [`track::Subscriber::places_as_upstream`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn knows_edge(&mut self, waiter: &kio::Waiter) -> bool {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.knows_edge(waiter),
			_ => false,
		}
	}

	pub(super) fn places_as_upstream(&mut self, waiter: &kio::Waiter) -> bool {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.places_as_upstream(waiter),
			_ => false,
		}
	}

	/// Whether the copy serving the reader is the track's own publisher's; see
	/// [`track::Subscriber::reads_source`].
	pub(super) fn reads_source(&mut self, waiter: &kio::Waiter) -> bool {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.reads_source(waiter),
			_ => false,
		}
	}

	/// Where the source starts a range on the copy serving the reader; see
	/// [`track::Subscriber::source_start`].
	pub(super) fn source_start(
		&mut self,
		start: u64,
		reach: u64,
		end: Option<u64>,
		waiter: &kio::Waiter,
	) -> track::SourceStart {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.source_start(start, reach, end, waiter),
			_ => track::SourceStart::At {
				floor: start,
				first: None,
			},
		}
	}

	/// The reader's ranges keyed in `keys` resolved; see [`track::Subscriber::resolved_keys`].
	pub(super) fn resolved_keys(&self, keys: impl IntoIterator<Item = u64>) -> Vec<Option<Resolved>> {
		let mut reader = self.reader();
		let window = reader.window();
		keys.into_iter().map(|key| window.resolved_key(key)).collect()
	}

	/// Whether a group in `groups` may still land on a copy the reader keeps, past where that
	/// copy starts and under its cap; see [`track::Subscriber::may_land`].
	pub(super) fn may_land(
		&self,
		groups: std::ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		self.reader().copies.iter().any(|copy| {
			let groups = copy.start(groups.start)..groups.end.min(copy.end().unwrap_or(u64::MAX));
			!groups.is_empty() && copy.may_land(groups, floor, grace, delivered, waiter)
		})
	}

	/// The reader's ranges covering group `key`; see [`track::Subscriber::covering`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn covering(&self, key: u64) -> Vec<(u64, std::time::Duration)> {
		let mut reader = self.reader();
		reader.window();
		let reader = &*reader;
		// Placed where its copies resolved them, each stale as the reader asked.
		reader.window.covering(key, |id| reader.mirrored.ranges.get(&id))
	}

	/// Whether an ordered read of a copy the reader keeps still waits for a group in `groups`,
	/// past where that copy starts and under its cap; see [`track::Subscriber::owes`].
	pub(super) fn owes(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> bool {
		self.reader().copies.iter().any(|copy| {
			let groups = copy.start(groups.start)..groups.end.min(copy.end().unwrap_or(u64::MAX));
			matches!(&copy.sub, Sub::Ready(sub) if sub.owes(groups, waiter))
		})
	}

	/// The reader's ranges keyed in `keys` while their time starts wait; see
	/// [`track::Subscriber::waiting_keys`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn waiting_keys(&self, keys: impl IntoIterator<Item = u64>) -> Vec<Option<(u64, Option<u64>)>> {
		let mut reader = self.reader();
		reader.window();
		let reader = &mut *reader;
		// Only the serving copy places one: the reader's own window holds no groups. Its
		// subscription keys each range as the reader does.
		let indices: Vec<Option<u64>> = keys
			.into_iter()
			.map(|key| match reader.window.resolved_key(key) {
				Some(_) => None,
				None => reader.mirrored.ranges.contains_key(&key).then_some(key),
			})
			.collect();
		let mut found = match reader.copies.last_mut().map(|copy| &mut copy.sub) {
			Some(Sub::Ready(sub)) => sub.waiting_keys(indices.iter().flatten().copied()).into_iter(),
			_ => Vec::new().into_iter(),
		};
		indices
			.into_iter()
			.map(|index| index.and_then(|_| found.next().flatten()))
			.collect()
	}

	/// The lowest group at or above `from` the reader's ranges cover; see
	/// [`track::Subscriber::next_in_range`].
	pub(super) fn next_in_range(&self, from: u64) -> Option<u64> {
		let mut reader = self.reader();
		reader.window();
		track::first_open(reader.window.runs(from), |key| reader.hole_end(key, true))
	}

	/// Whether every group of `run` was declared skipped, by any copy of the track; see
	/// [`track::Subscriber::is_skipped`].
	pub(super) fn is_skipped(&self, run: impl Iterator<Item = std::ops::RangeInclusive<u64>>) -> bool {
		let reader = self.reader();
		track::first_open(run, |key| reader.hole_end(key, false)).is_none()
	}

	/// Where a run of starts up to `end` ends with the span the serving copy knows it reaches
	/// into; see [`track::Subscriber::span_end`].
	pub(super) fn span_end(&self, end: u64) -> u64 {
		let serving = self.reader().copies.last().map(|copy| copy.track.clone());
		serving.map_or(end, |serving| serving.span_end(end))
	}

	/// The freshness bound the serving copy holds its readers to; see
	/// [`track::Subscriber::max_age_bound`].
	pub(super) fn max_age_bound(&self) -> Option<std::time::Duration> {
		let serving = self.reader().copies.last().map(|copy| copy.track.clone());
		serving.and_then(|serving| serving.max_age_bound())
	}

	/// The budget covering an ordered gap about to go out, as in `Reader::take_drops_below`.
	pub(super) fn gap_budget(&self) -> Budget {
		let mut reader = self.reader();
		let bound = reader
			.copies
			.last()
			.filter(|copy| Some(copy.generation) == reader.generation)
			.and_then(|copy| match &copy.sub {
				Sub::Ready(sub) => sub.max_age_bound(),
				_ => None,
			});
		reader.budget().clamped(bound)
	}

	/// When the latest group any copy caches at `keys` landed: a group a replaced copy
	/// delivered landed all the same.
	pub(super) fn landed(&self, keys: std::ops::Range<u64>) -> Option<crate::clock::Instant> {
		let copies: Vec<_> = self.reader().copies.iter().map(|copy| copy.track.clone()).collect();
		copies.iter().filter_map(|track| track.landed(keys.clone())).max()
	}

	/// The first key any copy caches past `key`: the same key is the same group on every copy,
	/// so it bounds group `key` whichever copy holds it.
	pub(super) fn key_after(&self, key: u64) -> Option<u64> {
		let copies: Vec<_> = self.reader().copies.iter().map(|copy| copy.track.clone()).collect();
		copies.iter().filter_map(|track| track.key_after(key)).min()
	}

	/// Why a copy still serving the reader refuses its ranges, which every read fails with until
	/// they change; see [`track::Subscriber::refused`].
	pub(super) fn refused(&self) -> Option<Error> {
		let mut reader = self.reader();
		reader
			.copies
			.iter_mut()
			.filter(|copy| !copy.replaced)
			.find_map(|copy| match &mut copy.sub {
				Sub::Ready(sub) => sub.refused(),
				Sub::Pending(_) => None,
			})
	}

	/// The groups the reader's ranges name from `from` on; see
	/// [`track::Subscriber::runs_in_range`].
	pub(super) fn runs(&self, from: u64) -> Vec<std::ops::RangeInclusive<u64>> {
		self.reader().window().runs(from).collect()
	}

	/// Read the reader's own window, synced, as [`Self::runs`] does.
	pub(super) fn with_window<R>(&self, read: impl FnOnce(&Window) -> R) -> R {
		read(self.reader().window())
	}

	/// Whether `accounted` holds every group the reader's bounded ranges name from `from`
	/// up to `cap`; see [`track::Subscriber::covered`].
	pub(super) fn covered(&self, from: u64, cap: Option<u64>, accounted: &impl Accounted) -> bool {
		let mut reader = self.reader();
		reader.window();
		reader.window.covered_by(from, cap, accounted)
	}

	/// Poll for keys the serving copy gave up that no copy may still deliver; see
	/// [`track::Subscriber::poll_drop`]. `record` is the logical reader's, read in key order
	/// when `key_order` (see [`Reader::next_drop`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn poll_drop(
		&mut self,
		record: &mut Record,
		key_order: bool,
		probe: bool,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		self.reader().poll_drop(record, key_order, probe, waiter)
	}

	/// Take the serving copy's queued runs below `below`; see [`Reader::take_drops_below`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn take_drops_below(
		&mut self,
		below: u64,
		delivered: &Delivered,
	) -> Vec<(std::ops::Range<u64>, track::Hole)> {
		self.reader().take_drops_below(below, delivered)
	}

	/// Poll for a skip any copy of the track declared that `record` has yet to report; see
	/// [`Reader::poll_skip`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn poll_skip(
		&mut self,
		record: &mut Record,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		self.reader().poll_skip(record, waiter)
	}

	/// The first drop of `run` that settles the reader and no copy may still deliver; see
	/// [`track::Subscriber::next_settled_drop`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn next_settled_drop(
		&self,
		run: std::ops::Range<u64>,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) -> Poll<Option<(std::ops::Range<u64>, track::Hole)>> {
		self.reader().next_settled_drop(run, delivered, waiter)
	}

	/// Forget every copy's report of `range`; see [`track::Subscriber::untell`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn untell(&mut self, range: std::ops::Range<u64>) {
		self.reader().untell(range)
	}

	/// Rescan drops on every copy; see [`track::Subscriber::rescan_drops`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn rescan_drops(&mut self) {
		self.reader().rescan_drops()
	}
}

impl super::record::SkipLookup for Subscriber {
	fn with_skips(&self, f: &mut dyn FnMut(super::record::SkipEnd<'_>)) {
		let reader = self.reader();
		if let Some(copy) = reader.copies.last() {
			copy.track.with_skips(f);
		}
	}
}

impl Subscriber {
	/// Assign the local read floor and exclusive cap; see [`track::Subscriber::with_range`].
	/// `delivered` says which groups a lowered floor newly owes.
	pub(super) fn set_range(&mut self, start: u64, end: Option<u64>, delivered: &Delivered) {
		// A moved range notifies nothing a parked read waits on.
		self.disarm();
		self.reader().set_range(start, end, delivered)
	}

	/// Whether any subscribed copy still has a group matching `unread`.
	pub(super) fn has_unread_group(&self, unread: &track::Unread<'_>) -> bool {
		self.reader().copies.iter().any(|copy| match &copy.sub {
			Sub::Ready(sub) => sub.has_unread_group(unread),
			Sub::Pending(_) => false,
		})
	}

	/// The newest key any copy has.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn latest(&self) -> Option<u64> {
		self.reader().latest()
	}

	/// The longest run of keys just below `key` any copy knows were never produced.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn skipped_below(&self, key: u64) -> u64 {
		let reader = self.reader();
		(reader.copies.iter())
			.map(|copy| copy.track.skipped_below(key))
			.max()
			.unwrap_or(0)
			.max(reader.route.skips.skipped_below(key))
	}

	/// Whether `position` is the serving copy's largest and its group ended there.
	pub(super) fn largest_finished(&self, position: Position) -> bool {
		self.reader().route.largest_finished(position)
	}

	/// Poll for a largest location within `bounds` newer than `seen`; see [`Consumer::poll_largest`].
	pub(super) fn poll_largest(
		&mut self,
		seen: &mut Option<Position>,
		bounds: track::Bounds,
		waiter: &kio::Waiter,
	) -> Poll<Option<Position>> {
		let route = self.reader().route.clone();
		route.poll_largest(seen, bounds, waiter)
	}

	/// The first group the logical track's declared end excludes whole, reached or not.
	pub(super) fn final_key(&self) -> Option<u64> {
		let mut reader = self.reader();
		reader.learn_end(None);
		reader.declared?.final_key()
	}

	/// The local group filter, as [`track::Subscriber::poll_largest`] reports within it.
	pub(super) fn bounds(&self) -> track::Bounds {
		let mut reader = self.reader();
		reader.sync(&kio::Waiter::noop());
		let (start, end) = reader.groups;
		// Requested ranges move independently of the explicit local cursor bounds.
		let start = start.max(reader.window().floor().unwrap_or(0));
		track::Bounds { start, end }
	}

	/// The groups the copies' drift budget skipped since the last call, counted against
	/// the logical track: the copies themselves are untagged.
	pub(super) fn take_stale(&mut self) -> stats::Content {
		let mut stale = stats::Content::default();
		for copy in &mut self.reader().copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				stale.add(sub.take_stale());
			}
		}
		stale
	}

	/// Poll for the serving copy's cache reflecting its live feed; see
	/// [`track::Subscriber::poll_live`].
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(super) fn poll_live(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let mut reader = self.reader();
		let sub = ready!(reader.poll_serving(waiter));
		match sub {
			Some(sub) => sub.poll_live(waiter),
			None => Poll::Ready(None),
		}
	}
}

/// A group a [`Reader`] reserved on one of its copies.
pub(super) struct Candidate {
	/// Its copy's lease, which names that copy: one route can back several. A route may
	/// change before the caller takes this candidate, so it also keeps that exact copy
	/// alive until then.
	lease: Arc<()>,
	/// The copy's own reservation, which taking hands out whatever the copy's cursor did
	/// since: a route returning to it moves its bounds.
	reserved: track::Reserved,
}

impl Candidate {
	pub(super) fn key(&self) -> u64 {
		self.reserved.key()
	}

	pub(super) fn ordered(&self) -> bool {
		self.reserved.ordered()
	}

	pub(super) fn rank(&self) -> Option<track::Rank> {
		self.reserved.rank()
	}
}

/// Where every reader resumes the newest group it handed out, past the frames a copy holds
/// of it: the lowest of those and the frames, folded in one reader at a time so only the
/// lowest head is kept. `None` unless every reader resumes, as in a track's own demand.
#[derive(Default)]
enum Resume {
	#[default]
	Empty,
	Lowest(Position, Arc<group::Head>),
	/// A reader resumes nothing, so neither does the aggregate.
	Whole,
}

impl Resume {
	fn add(&mut self, reader: &Reader) {
		if matches!(self, Self::Whole) {
			return;
		}
		*self = match (std::mem::take(self), reader.held_at(reader.boundary())) {
			(_, None) => Self::Whole,
			(Self::Lowest(at, head), Some((next, _))) if at <= next => Self::Lowest(at, head),
			(_, Some((next, head))) => Self::Lowest(next, head),
		};
	}

	fn lowest(self) -> Option<(Position, Arc<group::Head>)> {
		match self {
			Self::Lowest(at, head) => Some((at, head)),
			_ => None,
		}
	}
}

/// A subscription on a copy asking for its readers' demand, as [`Producer::subscription`]
/// folds it, kept current by [`Producer::follow`].
pub(super) struct Held {
	sub: kio::Pending<track::Subscribing>,
	/// How the subscription's ranges map to the readers' once every reader is here, so a
	/// reader's change reaches it as an edit. `None` while it was last asked whole.
	fold: Option<Fold>,
}

impl Held {
	pub(super) fn new(sub: kio::Pending<track::Subscribing>) -> Self {
		Self { sub, fold: None }
	}

	/// Resolve the copy's info with this subscription registered.
	pub(super) fn info(&self) -> track::Resolving {
		self.sub.info()
	}
}

/// Each reader's ranges as [`Held`] asks for them: by reader, the revision of its preferences
/// folded and the key each of its ranges has in the held subscription.
#[derive(Default)]
struct Fold {
	readers: std::collections::HashMap<u64, Folded>,
	/// The next key the held subscription gives a range.
	next: u64,
	/// The feed the held subscription was asked with, which only asking it whole changes.
	feed: bool,
}

struct Folded {
	revision: u64,
	/// The held key of each of the reader's ranges, by the reader's key.
	keys: BTreeMap<u64, u64>,
}

impl Fold {
	/// Fold in every range of the reader `locked`, or the ranges keyed `keys` it still holds,
	/// returning each under the held key it now has.
	fn fold(&mut self, locked: &mut Reader, keys: Option<BTreeSet<u64>>) -> Vec<(u64, AskedRange)> {
		let (preferences, revision) = {
			let current = locked.subscription.read();
			let preferences: Vec<_> = match &keys {
				Some(keys) => keys
					.iter()
					.filter_map(|key| Some((*key, (current.range(*key)?, current.placed(*key)))))
					.collect(),
				None => current
					.ranges()
					.map(|(key, range)| (key, (range, current.placed(key))))
					.collect(),
			};
			(preferences, current.revision)
		};
		let resumed = locked.resumed(&preferences);
		let folded = self.readers.entry(locked.id).or_insert_with(|| Folded {
			revision,
			keys: BTreeMap::new(),
		});
		folded.revision = revision;
		resumed
			.into_iter()
			.map(|(key, range)| {
				let held = self.next;
				self.next += 1;
				folded.keys.insert(key, held);
				(held, range)
			})
			.collect()
	}

	/// What `reader` changed since it was last folded in: its id, the held keys of the ranges
	/// it retired or replaced, and the ranges it added, under new held keys.
	fn refold(&mut self, reader: &Arc<Mutex<Reader>>) -> (u64, Vec<u64>, Vec<(u64, AskedRange)>) {
		let mut locked = reader.lock().unwrap_or_else(PoisonError::into_inner);
		let id = locked.id;
		let Some(folded) = self.readers.get_mut(&id) else {
			return (id, Vec::new(), self.fold(&mut locked, None));
		};
		let changes = {
			let current = locked.subscription.read();
			if current.revision == folded.revision {
				return (id, Vec::new(), Vec::new());
			}
			current.changes(folded.revision)
		};
		// Each range refolds where the reader's copy resolved it, so an overflowed log refolds
		// them all rather than diffing.
		let changes = match changes {
			track::Changes::Keys(keys) => Some(keys),
			track::Changes::Overflowed | track::Changes::Restated => None,
		};
		let retire = match &changes {
			Some(keys) => keys.iter().filter_map(|key| folded.keys.remove(key)).collect(),
			None => std::mem::take(&mut folded.keys).into_values().collect(),
		};
		(id, retire, self.fold(&mut locked, changes))
	}
}

/// A reader's preferences as its copies are asked for them, each range by the key the
/// reader's own preferences give it.
#[derive(Clone, Default)]
struct Mirrored {
	feed: bool,
	/// See [`Subscription::history`]: each copy judges the reader's read against what it holds.
	history: bool,
	ranges: BTreeMap<u64, track::Range>,
	/// How each live join range is placed in the reader's own preferences: at the group it was
	/// already placed at, which each copy is asked to place it at too, or from the join tick it
	/// was added at, which each copy asked for it places it from: an answer the copy recorded
	/// since then.
	joining: BTreeMap<u64, Joining>,
}

impl Mirrored {
	fn insert(&mut self, key: u64, range: track::Range, joining: Joining) {
		self.ranges.insert(key, range);
		match (range.join(), joining) {
			(Some(_), _) | (_, Joining::At(_)) => _ = self.joining.insert(key, joining),
			(None, Joining::Since(_)) => _ = self.joining.remove(&key),
		}
	}

	fn remove(&mut self, key: u64) {
		self.ranges.remove(&key);
		self.joining.remove(&key);
	}

	/// The join tick each live join not yet placed was added at, by key: see
	/// [`track::Preferences::stamp`].
	fn stamps(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
		self.joining.iter().filter_map(|(key, joining)| match joining {
			Joining::Since(since) => Some((*key, *since)),
			Joining::At(_) => None,
		})
	}

	/// The group the range keyed `key` was already placed at, if it was.
	fn placed(&self, key: u64) -> Option<u64> {
		match self.joining.get(&key)? {
			Joining::At(group) => Some(*group),
			Joining::Since(_) => None,
		}
	}

	/// The range keyed `key` as a copy asked from `floor` through the exclusive `end` asks for
	/// it, where `resolved` places it: see [`asked`].
	fn asked(&self, key: u64, floor: Option<u64>, end: Option<u64>, resolved: Option<Resolved>) -> Option<AskedRange> {
		Some(asked(self.ranges.get(&key)?, self.placed(key), floor, end, resolved))
	}

	/// The widest budget any group gets: none while a history range is asked for, else the
	/// widest live join's `max`.
	fn widest(&self) -> Duration {
		super::subscription::widest(self.ranges.values())
	}

	/// These preferences with `ranges` instead.
	fn with_ranges(&self, ranges: Vec<track::Range>) -> Subscription {
		Subscription {
			ranges,
			feed: self.feed,
			history: self.history,
			resume: None,
			placed: BTreeMap::new(),
			cap: None,
			asks: Vec::new(),
			joins: Vec::new(),
		}
	}

	/// These preferences with the ranges keyed `keys`, in that order, each live join placed
	/// where the reader placed it, so a copy resolves it there rather than afresh.
	fn subscription(&self, keys: impl IntoIterator<Item = u64>) -> Subscription {
		let (ranges, placed) =
			split((keys.into_iter()).filter_map(|key| Some((*self.ranges.get(&key)?, self.placed(key)))));
		Subscription {
			placed,
			..self.with_ranges(ranges)
		}
	}

	/// [`Self::subscription`] from no earlier than `floor` and through no later than the
	/// exclusive `end`, each range asked where `resolved` places it; see [`track::Range::asked`].
	fn wire(&self, floor: Option<u64>, end: Option<u64>, resolved: &BTreeMap<u64, Resolved>) -> Subscription {
		let (ranges, placed) =
			split((self.ranges.keys()).filter_map(|key| self.asked(*key, floor, end, resolved.get(key).copied())));
		Subscription {
			placed,
			..self.with_ranges(ranges)
		}
	}
}

/// A range as a copy is asked for it, with the group a live join was placed at: see
/// [`track::Range::asked`].
type AskedRange = (track::Range, Option<u64>);

/// `range`, a live join `placed` at that group if it was, as a copy asked from `floor`
/// through the exclusive `end` asks for it, where `resolved` places it: a placed join starts
/// no earlier than where it was placed, and stays placed whatever the bounds.
fn asked(
	range: &track::Range,
	placed: Option<u64>,
	floor: Option<u64>,
	end: Option<u64>,
	resolved: Option<Resolved>,
) -> AskedRange {
	let Some(group) = placed else {
		return range.asked(floor, end, resolved);
	};
	let resolved = resolved.unwrap_or(Resolved {
		start: group,
		end: None,
		floored: true,
	});
	let (asked, keep) = range.asked(floor.max(Some(group)), end, Some(resolved));
	let keep = keep.or_else(|| match asked.start {
		track::Start::Time(at) if !asked.is_empty() => Some(at),
		_ => None,
	});
	(asked, keep)
}

/// `asked` as a subscription's ranges, and where each live join among them was placed, by
/// its index: see [`Subscription::placed`].
fn split(asked: impl IntoIterator<Item = AskedRange>) -> (Vec<track::Range>, BTreeMap<u64, u64>) {
	let mut ranges = Vec::new();
	let mut placed = BTreeMap::new();
	for (range, group) in asked {
		placed.extend(group.map(|group| (ranges.len() as u64, group)));
		ranges.push(range);
	}
	(ranges, placed)
}

#[cfg(test)]
impl Mirrored {
	/// `subscription`, its ranges keyed by position.
	fn of(subscription: &Subscription) -> Self {
		let mut mirrored = Self {
			feed: subscription.feed,
			..Default::default()
		};
		for (key, range) in (0..).zip(&subscription.ranges) {
			mirrored.insert(key, *range, Joining::default());
		}
		mirrored
	}
}

#[cfg(test)]
impl Copy {
	/// What this copy is asked for, every range as [`Self::wire`] has it, a ready copy's
	/// resolution its own.
	fn wire_all(&mut self, reader: &Mirrored) -> Subscription {
		if let Sub::Ready(sub) = &mut self.sub {
			let keys = reader.ranges.keys().copied();
			self.resolved = keyed_resolution(keys.clone(), sub.resolved_keys(keys));
		}
		reader.wire(self.floor, self.end(), &self.resolved)
	}
}

/// What changed in a reader's preferences, for its copies to mirror.
enum Change {
	/// Only the feed.
	Scalars,
	/// That, the ranges keyed `edited`: each one retired, added, or both, and those keyed
	/// `retuned`, whose priority or order alone moved, which stay where they resolved.
	Edit {
		edited: BTreeSet<u64>,
		retuned: BTreeSet<u64>,
	},
	/// Every range, keyed afresh.
	All,
}

/// Why the serving copy's resume point may pass over groups the reader lacks.
enum Resumed {
	/// The route changed, or a copy's late group or failure left a gap only its route fills.
	Route,
	/// The ranges keyed here were added, and may cover groups below the resume point.
	Ranges(BTreeSet<u64>),
}

/// Each of `keys` with what `resolved` holds in its place, leaving out the unresolved.
fn keyed_resolution(keys: impl IntoIterator<Item = u64>, resolved: Vec<Option<Resolved>>) -> BTreeMap<u64, Resolved> {
	keys.into_iter()
		.zip(resolved)
		.filter_map(|(key, resolved)| Some((key, resolved?)))
		.collect()
}

/// A [`Subscriber`]'s state.
struct Reader {
	/// The first exclusive end any copy declared, refined by a matching mid-group end. A copy
	/// declaring another breaks the track's identity, which hurts only its own broadcast, so
	/// nothing checks that copies agree.
	declared: Option<Position>,
	/// What keys it in the [`Fold`]s it is folded into, unique within the process.
	id: u64,
	this: Weak<Mutex<Reader>>,
	route: Consumer,
	/// The reader's own preferences, mirrored into every copy's subscription.
	subscription: track::Preferences,
	/// The connection the reader serves, which each copy's subscription counts in.
	audience: Option<track::Audience>,
	mirrored: Mirrored,
	/// The preferences' revision [`Self::mirrored`] holds.
	revision: u64,
	/// The route generation last read.
	generation: Option<u64>,
	/// Oldest first, except that a backfill goes before the copy of the route it backfills: the
	/// last one is the serving route's own, when it is subscribed.
	copies: Vec<Copy>,
	/// The newest group handed out: a switch's boundary is never below it.
	newest: Option<u64>,
	/// The skipped run from the start of each key run the local floor or cap keeps out of a gap
	/// under the serving copy's resume point, recorded as the copies declare it, so it outlives
	/// the copy and the cache that held it. Only that run, at most two a gap however many routes
	/// come and go: the rest is asked of the serving route again; see [`Reader::asking`].
	skipped: RangeSet<u64>,
	/// Set once the serving copy's resume point may pass over groups the reader lacks: the
	/// route changed, or the ranges did. Kept until the gaps are backfilled: see
	/// [`Reader::backfill_gaps`].
	resumed: Option<Resumed>,
	/// The groups a backfill of route `generation` failed to get, which that route is not
	/// asked for again until the route or the reader's preferences change: a backfill it
	/// refuses would only fail again, and asking each poll would spin.
	refused: Option<(u64, std::ops::Range<u64>)>,
	/// The reader's ranges resolved; see [`Reader::window`].
	window: Window,
	/// The local floor and exclusive cap; see [`track::Subscriber::with_range`].
	groups: (u64, Option<u64>),
	/// The groups moved onto another copy, which judge their expiry within [`Self::groups`]'
	/// cap ([`Recover::window`]), woken when it moves. The ranges wake them through
	/// [`Self::subscription`].
	capped: kio::WaiterList,
	/// Whether groups were ever asked for; until then the reader keeps no replaced copy.
	groups_read: bool,
	/// The groups handed out, by key, held while each is read.
	out: Vec<(u64, Weak<()>)>,
	/// Runs the serving copy gave up that the reader has yet to report; see
	/// [`Reader::poll_drop`].
	drops: RangeMap<u64, track::Hole>,
	/// The part of [`Self::drops`] that is a received stale run the serving copy held, which
	/// a new upstream subscription can supersede. Kept apart so a poll costs these runs, not every queued one.
	received: RangeSet<u64>,
	/// The serving copy's [`track::Subscriber::stale_revision`] when [`Self::received`] was
	/// last checked against it, so a poll rechecks those runs only after one may be gone.
	/// `None` until the serving copy is first checked.
	received_checked: Option<u64>,
	/// The [`Skips`] revision a drop poll last folded in.
	skips_seen: u64,
	/// The local bounds and the window's groups a drop poll last folded [`Skips`] in under: a
	/// run they left out is folded in again once they take in more.
	skips_view: Option<(std::ops::Range<u64>, Option<Cover>)>,
	/// Runs of [`Skips`] folded in and not reported yet. Filled only by a drop poll, from what
	/// [`Skips`] holds, so it never outgrows that.
	skips_queued: RangeSet<u64>,
	/// The serving copy (by generation) and its floor whose skips below that floor a drop poll
	/// last kept, and how far it read them; see [`Reader::keep_floor_skips`].
	floor_skips: Option<(u64, u64, track::SkipsSeen)>,
}

impl Drop for Reader {
	/// The skips its copies declared outlive the reader, as they do a copy it lets go of. The
	/// copy the front still serves is left to the front, which keeps its skips as it lets go
	/// of it: harvesting it here would copy every run once per reader that leaves.
	fn drop(&mut self) {
		for copy in &self.copies {
			if !self.route.serves(&copy.track) {
				self.route.skips.learn(&copy.track.skips());
			}
		}
	}
}

impl Reader {
	fn next_id() -> u64 {
		static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
		NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
	}

	/// The front this reader reads through, which its copies count for until it reads them.
	fn front(&self) -> track::Front {
		self.route.front
	}

	/// The ranges in `preferences`, from the reader's own, each as a new copy is asked for
	/// it: from the boundary a switch splits at, its anchors where the serving copy placed
	/// them.
	fn resumed(&mut self, preferences: &[(u64, AskedRange)]) -> Vec<(u64, AskedRange)> {
		let revision = self.subscription.read().revision;
		// Whether the reader mirrored these ranges, and so its copies resolved them.
		let current = revision == self.revision;
		let keys = preferences.iter().map(|(key, _)| *key);
		// A failed copy's resolution is no placement, as in `Reader::window`: the reader's
		// own stands, or the anchors do for ranges it has yet to take up.
		let failed = self.route.end().is_none()
			&& self
				.copies
				.last()
				.is_some_and(|copy| matches!(copy.sub, Sub::Ready(_)) && copy_failed(&copy.track));
		let resolved: Vec<Option<Resolved>> = match self.copies.last_mut() {
			_ if failed && current => {
				let window = self.window();
				keys.map(|key| window.resolved_key(key)).collect()
			}
			_ if failed => Vec::new(),
			Some(Copy {
				sub: Sub::Ready(sub), ..
			}) if current => sub.resolved_keys(keys),
			Some(Copy {
				sub: Sub::Ready(sub), ..
			}) => {
				let (ranges, placed) = split(preferences.iter().map(|(_, asked)| *asked));
				sub.resolve_ranges(&Subscription {
					ranges,
					placed,
					..Default::default()
				})
			}
			Some(copy) if current => keys.map(|key| copy.resolved.get(&key).copied()).collect(),
			_ => Vec::new(),
		};
		// A reader that handed out nothing asks its own ranges as they are, a live join
		// included: the groups its copy holds are no place it read to.
		let floor = self.newest.and(self.boundary());
		preferences
			.iter()
			.enumerate()
			.map(|(index, (key, range))| {
				let resolved = resolved.get(index).copied().flatten();
				let (range, placed) = range;
				(*key, asked(range, *placed, floor, None, resolved))
			})
			.collect()
	}

	/// How long each group stays worth delivering, as the reader's own ranges set it, placed
	/// where its copies resolved them.
	fn budget(&mut self) -> Budget {
		self.window();
		self.window.budget_of(&self.mirrored.ranges)
	}

	/// The reader's ranges resolved, a live join as the first ready copy to answer for them
	/// placed it, whatever its failover cap: that bounds what the copy delivers, not where the
	/// ranges resolve. Kept once resolved, past that copy being let go. Pending while a live
	/// join waits on a copy to place it. Costs the ranges still unsettled.
	fn window(&mut self) -> &Window {
		if self.window.is_settled() {
			return &self.window;
		}
		let concluded = self.route.end().is_some();
		for index in 0..self.copies.len() {
			if self.window.is_settled() {
				break;
			}
			let copy = &mut self.copies[index];
			// A copy whose delivery failed placed a time start past its last group as if nothing
			// followed, but the front's next copy continues the track: only that copy knows
			// which group holds it, until the track concludes.
			if !concluded && copy_failed(&copy.track) {
				continue;
			}
			let (cap, floor) = (copy.end(), copy.floor);
			let Sub::Ready(sub) = &mut copy.sub else {
				continue;
			};
			let keys = self.window.unsettled();
			let mirrored = &self.mirrored;
			// A failover cap at or below where a range starts empties the copy's range, which
			// then says nothing of where the reader's own range starts. One at or below where
			// it ends cut that end short, so it says nothing of where the reader's range ends.
			let resolved: BTreeMap<u64, Resolved> = keys
				.iter()
				.copied()
				.zip(sub.resolved_keys(keys.iter().copied()))
				.filter_map(|(key, resolved)| {
					let range = mirrored.ranges.get(&key)?;
					// A copy asked from above a range's time start says nothing of where it starts:
					// a backfill asked from below places it; see `backfill_gaps`.
					if raised(range, floor).is_some() {
						return None;
					}
					let resolved = resolved?;
					if cap.is_some() && resolved.end.is_some_and(|end| end <= resolved.start) {
						return None;
					}
					let end = resolved.end.filter(|end| cap.is_none_or(|cap| *end < cap));
					Some((key, Resolved { end, ..resolved }))
				})
				.collect();
			self.resolve(&resolved);
		}
		&self.window
	}

	/// The time starts of the unsettled ranges that the serving copy's resume point raised,
	/// by key: no copy asked from there places them, only a backfill from below.
	fn raised(&self) -> BTreeMap<u64, u64> {
		let floor = self.copies.last().and_then(|copy| copy.floor);
		if floor.is_none() || self.window.is_settled() {
			return BTreeMap::new();
		}
		self.window
			.unsettled()
			.into_iter()
			.filter_map(|key| Some((key, raised(self.mirrored.ranges.get(&key)?, floor)?)))
			.collect()
	}

	/// Place each unsettled [`Self::window`] range where a copy resolved it, on its own: one
	/// whose start still waits leaves the rest placed, so a publisher names their starts.
	fn resolve(&mut self, resolved: &BTreeMap<u64, Resolved>) {
		let (mut placed, mut reached) = (Vec::new(), Vec::new());
		for key in self.window.unsettled() {
			let Some(range) = self.mirrored.ranges.get(&key).copied() else {
				continue;
			};
			// A time past 0, or a live join, which only a copy can place.
			let waits = match range.start {
				track::Start::Time(start) => start != 0,
				track::Start::Live { .. } => true,
				track::Start::Oldest => false,
			};
			let Some(resolved) = resolved.get(&key).copied() else {
				if !range.is_empty() && waits {
					continue;
				}
				// Placed as it is: nothing of it waits on a copy.
				placed.push((key, range));
				continue;
			};
			let end = match (range.end, resolved.end) {
				(Some(_), Some(end)) => match end.checked_sub(1) {
					Some(last) => Some(last),
					None => {
						placed.push((key, track::Range::EMPTY));
						continue;
					}
				},
				(end, _) => end,
			};
			// One that reached back to the oldest group still does, as on a plain reader. A time
			// start keeps its time, which a replaced copy may still place: see [`Copy::retains`].
			let start = match (waits || range.time().is_some(), resolved.floored) {
				(true, true) => track::Start::Time(resolved.start),
				(true, false) if range.time().is_some() => {
					reached.push((key, track::Range { end, ..range }));
					continue;
				}
				(true, false) => track::Start::Oldest,
				(false, _) => range.start,
			};
			placed.push((key, track::Range { start, end, ..range }));
		}
		// An edit restarts the window's coverage check, so one that places nothing is skipped.
		if !placed.is_empty() {
			self.window.edit([], &placed, None, &Placed);
		}
		if !reached.is_empty() {
			self.window.edit([], &reached, None, &ReachedBack);
		}
	}

	/// Follow the route: subscribe to a new copy, mark the ones it replaced, and mirror
	/// the reader's preferences into each. A change to the ranges costs the ranges it
	/// touched, in the reader and in each copy alike.
	fn sync(&mut self, waiter: &kio::Waiter) {
		// Learn before a swap or retention drops the only copy that knows the end.
		self.learn_end(None);
		// Snapshot and re-arm together, including when a change was observed: another
		// update must wake a reader that parks after applying this one.
		let mut changed = None;
		let mirrored = &self.mirrored;
		let revision = self.revision;
		let _ = self.subscription.poll_ref(waiter, |sub| {
			let scalars = sub.feed;
			let moved = scalars != mirrored.feed;
			if sub.revision != revision {
				// The keys the changes since touched, each with its range now, or every range
				// once they were replaced whole.
				let keys = match sub.changes(revision) {
					track::Changes::Keys(keys) => Some(keys),
					track::Changes::Overflowed => Some(sub.differ(&mirrored.ranges, &mirrored.joining)),
					track::Changes::Restated => None,
				};
				let ranges = match keys {
					Some(keys) => Ok(keys
						.into_iter()
						.map(|key| (key, sub.range(key).map(|range| (range, sub.joining(key)))))
						.collect::<Vec<_>>()),
					None => Err(sub
						.ranges()
						.map(|(key, range)| (key, (range, sub.joining(key))))
						.collect::<BTreeMap<_, _>>()),
				};
				changed = Some((scalars, Some(ranges), sub.revision));
			} else if moved {
				changed = Some((scalars, None, revision));
			}
			Poll::<()>::Pending
		});
		if let Some((scalars, ranges, revision)) = changed {
			self.revision = revision;
			let mirrored = &mut self.mirrored;
			mirrored.feed = scalars;
			let change = match ranges {
				None => Change::Scalars,
				Some(Ok(mut edited)) => {
					// A range whose priority or order alone moved keeps where it resolved, here
					// and on every copy: it only goes out again under its new policy.
					let mut retuned = BTreeSet::new();
					edited.retain(|(key, range)| {
						let Some((range, _)) = range else {
							return true;
						};
						let old = self.mirrored.ranges.get(key);
						if old.is_none_or(|old| old == range || old.with_policy(range.policy()) != *range) {
							return true;
						}
						self.mirrored.ranges.insert(*key, *range);
						retuned.insert(*key);
						false
					});
					for (key, range) in &edited {
						match range {
							Some((range, since)) => self.mirrored.insert(*key, *range, *since),
							None => self.mirrored.remove(*key),
						}
					}
					let added: Vec<(u64, track::Range)> = edited
						.iter()
						.filter_map(|(key, range)| Some((*key, (*range)?.0)))
						.collect();
					let joining = &self.mirrored.joining;
					self.window.edit_since(
						edited.iter().map(|(key, _)| *key),
						&added,
						|key| joining.get(&key).copied().unwrap_or_default(),
						None,
						&Unheld,
					);
					// A retired range has nothing left to backfill, so a peer that keeps retiring
					// and adding ranges before the floor resolves holds only its live ones here.
					if let Some(Resumed::Ranges(keys)) = &mut self.resumed {
						for (key, _) in edited.iter().filter(|(_, range)| range.is_none()) {
							keys.remove(key);
						}
					}
					// The serving copy's resume point may cut off groups the added ranges cover,
					// judged by the reader's window. A route change still to judge is judged
					// against every range instead, since the ones it placed moved.
					if !added.is_empty() {
						let added = added.iter().map(|(key, _)| *key);
						self.resumed = Some(Resumed::Ranges(match self.resumed.take() {
							Some(Resumed::Ranges(mut keys)) => {
								keys.extend(added);
								keys
							}
							Some(Resumed::Route) => self.mirrored.ranges.keys().copied().collect(),
							None => added.collect(),
						}));
					}
					Change::Edit {
						edited: edited.into_iter().map(|(key, _)| key).collect(),
						retuned,
					}
				}
				Some(Err(ranges)) => {
					let mirrored = &mut self.mirrored;
					mirrored.ranges.clear();
					// Only bounds memory: every read of an entry goes by a key of `ranges`.
					mirrored.joining.clear();
					for (key, (range, since)) in ranges {
						mirrored.insert(key, range, since);
					}
					self.window = mirrored_window(&self.mirrored);
					// The serving copy's resume point may cut off groups the new ranges cover,
					// judged by the reader's window.
					self.resumed = Some(Resumed::Ranges(self.mirrored.ranges.keys().copied().collect()));
					Change::All
				}
			};
			// New preferences may ask what a backfill failed to get.
			self.refused = None;
			for copy in &mut self.copies {
				copy.update(&self.mirrored, &change);
			}
			// A ready copy just resolved the changed ranges against its cache, before its
			// failover cap raised them, so the reader takes that resolution now.
			if !matches!(change, Change::Scalars) {
				let concluded = self.route.end().is_some();
				for index in (0..self.copies.len()).rev() {
					if self.window.is_settled() {
						break;
					}
					// As in [`Self::window`], a failed copy leaves the placement to the copy continuing the track.
					if !concluded && copy_failed(&self.copies[index].track) {
						continue;
					}
					if matches!(self.copies[index].sub, Sub::Ready(_)) {
						let copy = &self.copies[index].resolved;
						let resolved: BTreeMap<u64, Resolved> = self
							.window
							.unsettled()
							.into_iter()
							.filter_map(|key| Some((key, *copy.get(&key)?)))
							.collect();
						self.resolve(&resolved);
					}
				}
			}
		}

		let (generation, serving) = {
			let route = self.route.state.read();
			match &route.phase {
				Phase::Finished {
					last: (generation, copy),
					..
				} => (*generation, copy.clone()),
				_ => (route.generation, route.copy.clone()),
			}
		};
		if self.generation == Some(generation) {
			return;
		}
		self.generation = Some(generation);
		// What a former route gave up is no verdict on the one that serves now.
		self.drops = RangeMap::new();
		self.received = RangeSet::new();
		self.received_checked = None;
		let Some(track) = serving else { return };
		if self.copies.last().is_some_and(|copy| copy.generation == generation) {
			return;
		}
		// Where the reader placed its ranges, which the new copy's floor raises. Never the serving
		// copy's own resolution: its floor or cap clamped what it was asked, so a range wholly
		// below its floor resolves empty there, which would empty the new copy's range too, and a
		// failed copy's is no placement. Pending until a copy continuing the track places it.
		let resolved = self.window().resolved_by_key();
		// The new copy starts at the boundary, so a lower group no replaced copy holds is asked
		// of its route once the reader says which; see `backfill_gaps`.
		self.resumed = Some(Resumed::Route);
		// One subscription split at one boundary: the largest group any copy holds, never below
		// one handed out. The new copy starts there, and each copy it replaces is capped there
		// now, so it finishes the groups up to it and sends nothing newer.
		let boundary = self.boundary();
		// Returning to a route reuses its subscription and leases, including an older
		// group's in-flight tail. A fresh copy would replay it and retain one per flap. The
		// newest is the route's own copy, not a backfill of it.
		let returning = self.copies.iter().rposition(|copy| copy.track.same_channel(&track));
		// The copy's own resolution ends at its old cap; the reader's does not.
		let returning = returning.map(|index| (self.window().resolved_by_key(), self.copies.remove(index)));
		match boundary {
			Some(boundary) => {
				// The copies it replaces stop the boundary group where the new copy resumes it, so
				// none of it is sent twice: only when the new copy resumes at the boundary.
				let floor = (returning.as_ref()).map_or(Some(boundary), |(_, copy)| copy.floor.max(Some(boundary)));
				let stop = match floor == Some(boundary) {
					true => self.held_at(floor).map(|(stop, _)| stop),
					false => None,
				};
				for copy in &mut self.copies {
					// Harvested as it is replaced, so a reader joining now finds its skips too.
					if !copy.replaced {
						self.route.skips.learn(&copy.track.skips());
					}
					copy.replaced = true;
					copy.cap(boundary, stop, &self.mirrored);
				}
			}
			// Nothing held nor handed out: nothing to split, so the new copy serves it all. Kept
			// and asked for nothing, a copy's subscription would end with the track, and a fetch
			// then landing a later group would read as the whole of it. An end one declared
			// outlives it.
			None => {
				self.learn_end(Some(&kio::Waiter::noop()));
				for copy in self.copies.drain(..) {
					self.route.skips.learn(&copy.track.skips());
				}
			}
		}
		if let Some((resolved, mut copy)) = returning {
			copy.generation = generation;
			copy.replaced = false;
			copy.until = None;
			let capped = copy.cap.take().is_some();
			copy.since = None;
			copy.done = None;
			copy.drains.clear();
			// Resume where a fresh copy would: a group it buffered while replaced, below the
			// boundary, is the capped copies' to deliver.
			copy.floor = copy.floor.max(boundary);
			copy.backfill = false;
			let resume = self.resume_at(copy.floor, &copy.track);
			let start = copy.start(self.groups.0);
			if let (Sub::Ready(sub), Some(_)) = (&mut copy.sub, copy.floor) {
				sub.set_range((
					Bound::Included(start),
					self.groups.1.map_or(Bound::Unbounded, Bound::Excluded),
				));
			}
			copy.resolved = resolved;
			match resume == copy.resume && !capped {
				true => copy.send(&self.mirrored, self.mirrored.ranges.keys().copied()),
				// An edit carries no resume nor cap, so a new one is asked whole.
				false => {
					copy.resume = resume;
					copy.ask_whole(&self.mirrored);
				}
			}
			self.copies.push(copy);
			return;
		}
		let floor = boundary;
		let resume = self.resume_at(floor, &track);
		let span = Span {
			floor,
			end: None,
			resume,
		};
		let mut copy = Copy {
			generation,
			sub: Copy::subscribe(&track, &self.mirrored, self.audience, span, &resolved),
			track,
			floor,
			backfill: false,
			fills: false,
			resume,
			resolved,
			replaced: false,
			until: None,
			cap: None,
			done: None,
			since: None,
			lease: Arc::new(()),
			feeds: true,
			drains: BTreeSet::new(),
		};
		copy.reading(self.front(), self.groups);
		self.copies.push(copy);
		self.learn_end(None);
	}

	/// Ask `track` to resume group `key` past the frames held of it (see [`Self::held_at`]),
	/// lending it those frames, so once the rest arrives it holds the group whole for a
	/// reader that joins later, after the copies holding them are gone.
	fn resume_at(&self, key: Option<u64>, track: &track::Consumer) -> Option<Position> {
		let (resume, head) = self.held_at(key)?;
		track.lend_head(resume.group, head);
		Some(resume)
	}

	/// Where a new copy asked from group `key` resumes it: past the most frames of it a copy
	/// holds from its first, which the reader already has or reads locally, and those frames.
	/// A route switch behind the same next hop then sends none of them again, only the rest of
	/// a group still arriving, and nothing of a finished one. `None` while no copy holds its
	/// first frame.
	fn held_at(&self, key: Option<u64>) -> Option<(Position, Arc<group::Head>)> {
		let key = key?;
		(self.copies.iter())
			.filter_map(|copy| copy.track.peek_group(key)?.handoff().head())
			.filter_map(|head| Some((head.frames_from_first()?, head)))
			.max_by_key(|(frames, _)| *frames)
			.map(|(frames, head)| (Position::new(key, frames), head))
	}

	/// One logical track has one end, whichever route first reports it.
	fn learn_end(&mut self, waiter: Option<&kio::Waiter>) {
		for copy in &mut self.copies {
			let end = match waiter {
				Some(waiter) => match copy.poll_ready(self.groups, waiter) {
					Poll::Ready(Ok(sub)) => match sub.poll_finished(waiter) {
						Poll::Ready(Ok(end)) => Some(end),
						_ => None,
					},
					_ => None,
				},
				None => match &mut copy.sub {
					Sub::Ready(sub) => sub.declared_end(),
					Sub::Pending(_) => copy.track.declared_end(),
				},
			};
			let Some(end) = end else { continue };
			match self.declared {
				None => self.declared = Some(end),
				// FETCH can name only the group boundary just after a mid-group end.
				Some(declared) if declared.frame == 0 && end.frame != 0 && declared.final_key() == end.final_key() => {
					self.declared = Some(end);
				}
				Some(_) => {}
			}
		}
	}

	/// Drop the replaced copies nothing needs any more; see [`Copy::retains`]. Whether one
	/// may still deliver a group the reader lacks, which a clean end waits for.
	///
	/// So does the copy of the serving route asked furthest from where [`Self::asking`] starts:
	/// it is the ask [`Self::accounts`] makes, waiting on that route's answer, and letting it go
	/// would only ask again. Only that one, since every ask starts there: an ask from lower
	/// down covers what the copies asked before it did, so a range moved again and again keeps
	/// one.
	fn let_go(&mut self, delivered: &Delivered, waiter: &kio::Waiter) -> bool {
		self.learn_end(None);
		self.window();
		self.out.retain(|(_, out)| out.strong_count() > 0);
		// Only a replaced copy is judged against the edge, which costs the serving track's
		// lock: a reader following one route never pays it.
		let edge = match self.copies.iter().any(|copy| copy.replaced) {
			true => self.copies.last().and_then(|copy| copy.track.latest_key()),
			false => None,
		};
		let asking = self.asking(delivered, waiter);
		let serving = self.copies.last().filter(|copy| !copy.replaced);
		let asked = asking.zip(serving).and_then(|(key, serving)| {
			(self.copies.iter().enumerate())
				.filter(|(_, copy)| copy.replaced && copy.asked_for(&serving.track, key))
				.max_by_key(|(_, copy)| copy.end().unwrap_or(u64::MAX))
				.map(|(index, _)| index)
		});
		// Only a fill may still deliver what the reader lacks under the resume point: let go
		// early, nothing asks the route for it again, bounded window or not.
		let owed = match self.copies.iter().any(|copy| copy.fills) {
			true => self.owed(delivered, waiter),
			false => RangeSet::new(),
		};
		// Only a replaced copy has an end.
		let capped = (self.copies.iter())
			.filter(|copy| copy.done.is_none())
			.filter_map(|copy| copy.end())
			.max();
		let skipped = match capped {
			Some(end) => self.skipped_in(self.groups.0..end, waiter),
			None => RangeSet::new(),
		};
		let reader = Retain {
			groups: self.groups,
			window: &self.window,
			widest: self.mirrored.widest(),
			groups_read: self.groups_read,
			edge,
			delivered,
			out: &self.out,
			owed: &owed,
			skipped: &skipped,
			waiter,
		};
		let mut waits = false;
		let mut gave_up = false;
		// The serving copy, or one between routes with nothing replacing it yet, stays.
		for (index, mut copy) in std::mem::take(&mut self.copies).into_iter().enumerate() {
			let mut retains = copy.replaced.then(|| copy.retains(&reader));
			if matches!(retains, Some(Retains::No)) && asked == Some(index) {
				retains = Some(Retains::Keep);
			}
			copy.feeds = matches!(retains, None | Some(Retains::Wait));
			match retains {
				None | Some(Retains::Keep) => self.copies.push(copy),
				Some(Retains::Wait) => {
					waits = true;
					self.copies.push(copy);
				}
				Some(Retains::No) => {
					gave_up |= copy.drains.iter().any(|key| !delivered.contains(*key));
					// Including what it learned since it was replaced, under its cap or not.
					self.route.skips.learn(&copy.track.skips());
				}
			}
		}
		// A copy let go with a group a walk left it to drain gave that group up by its own
		// verdict: the serving route is asked for it after all, as when the copy's cache loses it.
		if gave_up && !matches!(self.resumed, Some(Resumed::Route)) {
			self.resumed = Some(Resumed::Route);
		}
		waits
	}

	/// The parts of `groups` recorded skipped or a copy held now declared skipped. Parks
	/// `waiter` on each copy read while some of `groups` is not skipped there.
	fn skipped_in(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let mut skipped: RangeSet<u64> = (self.skipped.overlapping(&groups))
			.map(|run| run.start.max(groups.start)..run.end.min(groups.end))
			.collect();
		for copy in &self.copies {
			skipped.extend(copy.skipped_in(groups.clone(), waiter).iter().cloned());
		}
		skipped.extend(self.route.skips.skipped_in(groups, waiter).iter().cloned());
		skipped
	}

	/// The exclusive end of the run at `key` no group will fill, for answering about the
	/// track's cache: the serving copy's, and with `dropped` its drops for good too, or a skip
	/// another copy held declared or the track kept. A replaced copy's drops are that route's
	/// own verdict.
	fn hole_end(&self, key: u64, dropped: bool) -> Option<u64> {
		let serving = (self.copies.last()).and_then(|copy| copy.track.hole_end(key, dropped));
		let replaced = (self.copies.iter().rev().skip(1)).filter_map(|copy| copy.track.hole_end(key, false));
		serving
			.into_iter()
			.chain(replaced)
			.chain(self.route.skips.hole_end(key))
			.max()
	}

	/// The next run of the track's [`Skips`] within the local bounds and the ranges that
	/// `record` has yet to report. A skip is the content's own, so no copy holds it back, as
	/// one may hold back the serving copy's drops. Folds in only the runs added since the last
	/// poll, or every one once the bounds or the ranges take in more, or `record` forgot what
	/// it reported.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn poll_skip(&mut self, record: &mut Record, waiter: &kio::Waiter) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		self.window();
		let (start, end) = self.groups;
		let span = start..end.unwrap_or(u64::MAX).max(start);
		let groups = self.window.groups();
		// Polled once a group or more, nearly always under the view it last looked with.
		let (seen, widened) = match &self.skips_view {
			Some((old_span, old)) if *old_span == span && old.as_ref() == groups => (true, false),
			Some((old_span, old)) => (false, *old_span != span || widens(old.as_ref(), groups, &span)),
			None => (false, true),
		};
		if !seen {
			self.skips_view = Some((span.clone(), groups.cloned()));
		}
		let all = std::mem::take(&mut record.rescan) || widened;
		if all {
			self.skips_queued = RangeSet::new();
		}
		self.keep_floor_skips(waiter);
		let skips = &self.route.skips;
		for run in skips.since(&mut self.skips_seen, all, &span, waiter).iter() {
			self.skips_queued.insert(run.clone());
		}
		while let Some(run) = self.skips_queued.iter().next().cloned() {
			self.skips_queued.remove(run.clone());
			// A run shed under pool pressure since is unknown again, not skipped.
			let Some(held) = skips.held(&run) else {
				continue;
			};
			if held.end < run.end {
				self.skips_queued.insert(held.end..run.end);
			}
			let Some(clipped) = self.window.clip(held.clone()) else {
				continue;
			};
			if clipped.end < held.end {
				self.skips_queued.insert(clipped.end..held.end);
			}
			if let Some(gap) = record.report(clipped.clone(), &track::Hole::Skip, false) {
				if gap.end < clipped.end {
					self.skips_queued.insert(gap.end..clipped.end);
				}
				return Poll::Ready((gap, track::Hole::Skip));
			}
		}
		Poll::Pending
	}

	/// Keep in [`Skips`] what the serving copy declared skipped below the floor it was asked
	/// from: its own drop poll starts at that floor, so a group the reader still owes under it,
	/// as after a switch, would otherwise never be reported skipped. Reads only the copy's runs
	/// that changed since the last poll, and parks `waiter` on the copy, subscribed yet or not.
	fn keep_floor_skips(&mut self, waiter: &kio::Waiter) {
		let serving = (self.copies.iter().rev()).find(|copy| !copy.replaced && !copy.backfill && !copy.fills);
		let Some(copy) = serving else {
			return;
		};
		let Some(floor) = copy.floor.filter(|floor| *floor > 0) else {
			return;
		};
		let mut seen = match self.floor_skips.take() {
			Some((generation, at, seen)) if generation == copy.generation && at == floor => seen,
			_ => track::SkipsSeen::default(),
		};
		let runs = copy.track.skips_since(&mut seen, floor, waiter);
		self.floor_skips = Some((copy.generation, floor, seen));
		if !runs.is_empty() {
			self.route.skips.learn(&runs);
		}
	}

	/// What [`Retain::owed`] holds: the gaps [`Self::lacking`] finds, less what a copy still
	/// read holds and may hand out, what a replaced copy other than a fill still feeds, and
	/// what a copy declared skipped.
	fn owed(&self, delivered: &Delivered, waiter: &kio::Waiter) -> RangeSet<u64> {
		// The copy is let go as a whole, so it waits out the widest budget any group gets.
		let (start, budget) = (self.groups.0, self.mirrored.widest());
		let mut owed = RangeSet::new();
		for gap in self.lacking(delivered) {
			owed.insert(gap.clone());
			for run in self.skipped_in(gap.clone(), waiter).iter() {
				owed.remove(run.clone());
			}
			for copy in &self.copies {
				// Only a copy `poll_first` still reads delivers: not ran out, failed, or past
				// the budget.
				if copy.done.is_some() || copy.expired(budget, waiter) {
					continue;
				}
				// Nothing under where the copy starts goes out from it: the serving copy holds none.
				let from = gap.start.max(copy.start(start)).min(gap.end);
				for key in copy.track.cached_groups(from..gap.end) {
					if Self::deliverable(copy, key, delivered) {
						owed.remove(key..key + 1);
					}
				}
				if copy.replaced && !copy.fills && copy.feeds && !copy_failed(&copy.track) {
					let (from, until) = (copy.start(start), copy.end().unwrap_or(u64::MAX));
					let fed = from.max(gap.start)..until.min(gap.end);
					if !fed.is_empty() {
						owed.remove(fed);
					}
				}
			}
		}
		owed
	}

	/// The gaps of `delivered` in the reader's window under the serving copy's resume point:
	/// where a key the local floor or cap keeps out stays owed until a copy declares it
	/// skipped, and a fill may still deliver one it admits. See [`Self::asking`] and
	/// [`Self::owed`].
	fn lacking(&self, delivered: &Delivered) -> Vec<std::ops::Range<u64>> {
		let resumed = (self.copies.last())
			.filter(|copy| !copy.replaced)
			.and_then(|copy| copy.floor)
			.unwrap_or(0);
		self.window
			.runs(self.window.floor().unwrap_or(0))
			.take_while(|run| *run.start() < resumed)
			.flat_map(|run| delivered.gaps(*run.start()..run.end().saturating_add(1).min(resumed)))
			.collect()
	}

	/// The parts of `gap` under the serving copy's resume point `resumed` that the local floor
	/// or cap keeps out: owed, as on one cursor, until a copy declares them skipped.
	fn kept_out(&self, gap: &std::ops::Range<u64>, resumed: u64) -> impl Iterator<Item = std::ops::Range<u64>> {
		let (lowest, cap) = self.groups;
		let split = resumed.clamp(gap.start, gap.end);
		[
			gap.start..split.min(lowest),
			cap.map_or(split, |cap| cap.max(gap.start))..split,
		]
		.into_iter()
		.filter(|run| !run.is_empty())
	}

	/// Where [`Self::accounts`] asks the serving route from: the first key of a bounded window
	/// under the serving copy's resume point that `delivered` lacks and the local floor or cap
	/// keeps out, past the skipped run [`Self::skipped`] records from the start of each run of
	/// them. Records those runs first, from what every copy held now declares, parking `waiter`
	/// on each while some is not, so an answer is kept before the cache that holds it forgets
	/// it. A reader whose floor and cap keep nothing out, or that follows one route, pays
	/// nothing.
	fn asking(&mut self, delivered: &Delivered, waiter: &kio::Waiter) -> Option<u64> {
		let resumed = (self.copies.last())
			.filter(|copy| !copy.replaced)
			.and_then(|copy| copy.floor)
			.filter(|_| self.window.end().is_some() && self.groups != (0, None));
		let Some(resumed) = resumed else {
			self.skipped = RangeSet::new();
			return None;
		};
		let mut kept = RangeSet::new();
		let mut asking = None;
		for gap in self.lacking(delivered) {
			for run in self.kept_out(&gap, resumed) {
				let start = match self.skipped_in(run.clone(), waiter).iter().next() {
					Some(first) if first.start == run.start => {
						kept.insert(first.clone());
						first.end
					}
					_ => run.start,
				};
				if start < run.end {
					asking = asking.or(Some(start));
				}
			}
		}
		self.skipped = kept;
		asking
	}

	/// Whether the serving copy drained cleanly. Nothing newer then supersedes what the copies
	/// it replaced still carry under their caps, so the budget for it runs from now.
	fn drained(&mut self) -> bool {
		let Some(serving) = self
			.copies
			.last()
			.filter(|copy| Some(copy.generation) == self.generation)
		else {
			return false;
		};
		if !matches!(serving.done, Some(Ok(_))) {
			return false;
		}
		for copy in &mut self.copies {
			if copy.replaced && copy.since.is_none() {
				copy.since = Some(copy.track.now());
			}
		}
		true
	}

	/// Where a switch splits the subscription: the largest group any copy holds, never below
	/// the newest handed out. `None` while neither exists, when the new copy is asked for the
	/// ranges as the copies it replaces were, and they are dropped.
	fn boundary(&self) -> Option<u64> {
		(self.copies.iter())
			.filter_map(|copy| copy.track.latest_key())
			.max()
			.max(self.newest)
	}

	/// Whether the window and the local bounds name a group from `floor` up to `key` the reader
	/// lacks and that may yet land on copy `index`: one outside the local bounds never lands on a
	/// copy, nor one that copy declares skipped, nor any on a failed copy, which receives nothing
	/// more.
	fn owes_below(&mut self, index: usize, floor: u64, key: u64, delivered: &Delivered) -> bool {
		let copy = self.copies[index].track.clone();
		if matches!(copy.poll_complete(&kio::Waiter::noop()), Poll::Ready(Err(_))) {
			return false;
		}
		let (start, cap) = self.groups;
		let key = cap.map_or(key, |cap| key.min(cap));
		self.window()
			.runs(floor.max(start))
			.take_while(|run| *run.start() < key)
			.flat_map(|run| delivered.gaps(*run.start()..run.end().saturating_add(1).min(key)))
			.any(|gap| {
				track::first_open(std::iter::once(gap.start..=gap.end - 1), |at| copy.hole_end(at, false)).is_some()
			})
	}

	/// Whether a fill in `waiting`, each one whose read waits on its route this pass with the
	/// count of groups its track had cached before that read (see `track::Subscriber::cached`), still owes a group from `floor` below
	/// the candidate `first` that the reader lacks, the local bounds admit, and the reader or a
	/// copy has not recorded skipped, as its own ordered read waits for it: one a fill of its
	/// route has yet to answer, one whose head it asked for, or one its received route's live
	/// feed owes within the arrival grace. Each fill judges its own drops: another route giving
	/// a group up says nothing of this one. A fill still unanswered owes what it was asked, and
	/// one a group reached since its read is read again. Parks `waiter` until that grace folds;
	/// the answer, the group landing, or its drop wakes the fill's own read.
	fn fill_owes_below(
		&mut self,
		waiting: &[(usize, u64)],
		first: &Candidate,
		floor: u64,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) -> Below {
		let (start, cap) = self.groups;
		for &(index, cached) in waiting {
			let copy = &self.copies[index];
			if Arc::ptr_eq(&copy.lease, &first.lease) {
				continue;
			}
			let from = floor.max(copy.start(start));
			let below = first
				.key()
				.min(copy.end().unwrap_or(u64::MAX))
				.min(cap.unwrap_or(u64::MAX));
			let mut open: RangeSet<u64> = (self.window().runs(from))
				.take_while(|run| *run.start() < below)
				.flat_map(|run| delivered.gaps(*run.start()..run.end().saturating_add(1).min(below)))
				.collect();
			for run in self.skipped_in(from..below, waiter).iter() {
				open.remove(run.clone());
			}
			let owes = |gap: &std::ops::Range<u64>| match &self.copies[index].sub {
				Sub::Pending(_) => true,
				Sub::Ready(sub) => sub.owes(gap.clone(), waiter),
			};
			if open.iter().any(owes) {
				return Below::Owed;
			}
			// A group cached in one of those gaps on another thread after the read parked, landed
			// or fetched, is no longer owed, but it counts as cached in the same step: checked
			// after, one cached at any point shows. Its wake may not have reached the fill's read
			// yet, so that read walks past its gate. Each retry takes a group cached in a gap below
			// the candidate that the fill's read hands out.
			if let Sub::Ready(sub) = &mut self.copies[index].sub
				&& sub.cached_in(cached, &open)
			{
				sub.disarm();
				return Below::Landed;
			}
		}
		Below::Clear
	}

	fn deliverable(copy: &Copy, key: u64, delivered: &Delivered) -> bool {
		let replaced = copy.until.is_some_and(|until| until.is_none_or(|until| key > until));
		!replaced && !delivered.contains(key)
	}

	fn hand_out(&mut self, index: usize, group: group::Consumer) -> group::Consumer {
		let key = group.start;
		self.newest = self.newest.max(Some(key));
		// Another copy holding the group, now or once it lands there, is where a failure
		// continues it, so it stays while the group is read; see [`Copy::retains`]. Recorded
		// even with one copy, since a later route's copy may come to hold it.
		// Sweep the groups no longer read once the list fills, so it tracks the live count.
		if self.out.len() == self.out.capacity() {
			self.out.retain(|(_, out)| out.strong_count() > 0);
			self.out.reserve(self.out.len().max(1));
		}
		let out = Arc::new(());
		self.out.push((key, Arc::downgrade(&out)));
		let copy = &self.copies[index];
		let handoff = group.handoff();
		group.with_recover(Recover {
			key,
			reader: Some(self.this.clone()),
			route: self.route.watch(),
			generation: copy.generation,
			copy: copy.track.clone(),
			handoff,
			lease: Some(copy.lease.clone()),
			out: Some(out),
			logical: None,
			fetch: None,
			recovering: false,
			judged: false,
			excusing: false,
			live: Arc::default(),
			stale_under: None,
		})
	}

	/// Hand out the group `candidate` reserved. Selection reserves the exact group, so
	/// eviction can abort that group but cannot substitute a later one and advance the
	/// logical reader past a gap.
	fn take(&mut self, candidate: Candidate) -> Result<group::Consumer> {
		let index = self
			.copies
			.iter()
			.position(|copy| Arc::ptr_eq(&copy.lease, &candidate.lease))
			.expect("the candidate's lease retains its copy");
		let Sub::Ready(sub) = &mut self.copies[index].sub else {
			unreachable!("a candidate comes from a copy that answered")
		};
		let mut group = sub.take(candidate.reserved)?;
		sub.settle_if_dropping(group.start);
		sub.settle_record(Some(group.start));
		// A mid-group end caps the group it falls in, as it caps a direct track's.
		if let Some(end) = self.declared.filter(|end| end.frame != 0 && end.group == group.start) {
			group = group.with_end(end.frame);
		}
		Ok(self.hand_out(index, group))
	}

	/// Whether [`Self::poll_first`] reads `copy` now, given the reader's [`Mirrored::widest`]
	/// budget: `Some(true)` when it ran out cleanly but a late group reopened it.
	fn reads(&self, copy: &Copy, widest: Duration, delivered: &Delivered, waiter: &kio::Waiter) -> Option<bool> {
		// A fully handed-out bounded copy still backs groups being read, but cannot
		// supply another one. Keep its recovery lease without polling its empty range.
		let spent = copy.end().is_some_and(|end| delivered.covers(self.groups.0..end));
		// A copy that ran out cleanly still takes a group in flight below its end while the
		// read stays open, as a cursor still reading it would.
		let ran_out = match &copy.done {
			None => false,
			Some(Ok(drained)) if !spent && copy.track.poll_arrived(*drained, waiter).is_ready() => true,
			Some(_) => return None,
		};
		// What a replaced copy holds is past the reader's budget once a newer group superseded
		// it a full budget ago. A copy is let go as a whole, so it waits out the widest budget
		// any group gets.
		if spent || copy.expired(widest, waiter) {
			return None;
		}
		Some(ran_out)
	}

	/// Choose without consuming a candidate, so a newer copy cannot overtake a group still
	/// buffered on an older one that goes first: the lowest for an `ordered` read, else the
	/// first in the subscription's Group Order. A tie favors the newer copy.
	fn poll_first(
		&mut self,
		ordered: bool,
		pick: track::Pick,
		parks: bool,
		delivered: &mut Delivered,
		waiter: &kio::Waiter,
	) -> Option<Poll<std::result::Result<Option<Candidate>, Failure>>> {
		self.sync(waiter);
		self.groups_read = true;
		// Before any copy's group is judged against it, not when the read settles: one may have
		// landed under an update another handle made since the last read.
		self.reopen_folded(delivered);
		self.backfill_gaps(delivered, waiter);
		let groups = self.groups;
		let widest = self.mirrored.widest();
		let floor = if ordered { delivered.floor() } else { 0 };
		let ascending = ordered || track::Policy::of(self.mirrored.ranges.values()).order == track::Order::Ascending;
		let mut first: Option<Candidate> = None;
		let mut held = false;
		// The fills whose read waits on their route this pass: see [`Self::fill_owes_below`].
		let mut waiting = Vec::new();
		for index in 0..self.copies.len() {
			let Some(ran_out) = self.reads(&self.copies[index], widest, delivered, waiter) else {
				continue;
			};
			let copy = &mut self.copies[index];
			if ran_out {
				copy.done = None;
			}
			let mut late = ran_out;
			let mut arrivals = copy.track.arrived();
			loop {
				let copy = &mut self.copies[index];
				let fills = ordered && copy.fills;
				let sub = match copy.poll_ready(groups, waiter) {
					Poll::Pending => {
						// Unanswered, it owes what it was asked: nothing it cached is read.
						if fills {
							waiting.push((index, 0));
						}
						break;
					}
					Poll::Ready(Err(err)) => {
						copy.done = Some(Err(err));
						break;
					}
					Poll::Ready(Ok(sub)) => sub,
				};
				if ordered {
					sub.skip_ordered(floor);
				}
				// What a fill's ordered read had cached before it looked, for
				// [`Self::fill_owes_below`].
				let seen = fills.then(|| sub.cached());
				// The copy's own record bills to its track as a direct reader's does, including
				// what a peek skipped before it parked.
				let res = sub.poll_peek_group(ordered, pick, waiter);
				sub.settle_record(None);
				match res {
					Poll::Pending => {
						if let Some(seen) = seen {
							waiting.push((index, seen));
						}
						break;
					}
					Poll::Ready(Ok(Some(reserved))) => {
						let key = reserved.key();
						// Nor does a failed copy's group go out before the window is placed, which only
						// a copy continuing the track does, nor a backfill's that no range placed so far
						// holds, since only a placed range bounds the groups under the resume point: it
						// stays there until then.
						let copy = &self.copies[index];
						let (backfill, failed) =
							(copy.backfill, self.route.end().is_none() && copy_failed(&copy.track));
						// Only a copy the hold can apply to computes the window.
						let held_back = (failed || backfill) && {
							let window = self.window();
							window.is_pending() && (failed || !window.holds(key))
						};
						if held_back {
							held = true;
							break;
						}
						// A range a copy placed this pass may hold a group a fold counted handed out.
						if delivered.is_unjudged(key) && self.window().holds(key) {
							self.reopen_folded(delivered);
						}
						// A copy resolves a time start against the groups it holds, which may place
						// it below where the reader's window did: the window decides.
						let deliverable = Self::deliverable(&self.copies[index], key, delivered);
						if !deliverable || !self.window().contains(key) {
							// Skipping an ordered cursor past a group the window still owes below
							// would lose it, though it may yet land on this copy: leave it there.
							// The peek returned the held group, so only the copy's arrivals wake
							// the read when the owed one lands: one already landed is peeked again.
							if ordered && deliverable && self.owes_below(index, floor, key, delivered) {
								let copy = &self.copies[index];
								if copy.track.poll_arrived(arrivals, waiter).is_ready() {
									arrivals = copy.track.arrived();
									continue;
								}
								break;
							}
							let Sub::Ready(sub) = &mut self.copies[index].sub else {
								unreachable!()
							};
							if ordered {
								sub.skip_ordered(key + 1);
							} else {
								let _ = sub.take(reserved);
							}
							continue;
						}
						// A ranked read takes the copies' best by rank, each copy ranking its own.
						let rank = reserved.rank();
						let goes_first = |first: &Candidate| match (rank, first.rank()) {
							(Some(rank), Some(other)) => rank >= other,
							(Some(_), None) => true,
							(None, Some(_)) => false,
							(None, None) => match ascending {
								true => key <= first.key(),
								false => key >= first.key(),
							},
						};
						if first.as_ref().is_none_or(goes_first) {
							first = Some(Candidate {
								lease: self.copies[index].lease.clone(),
								reserved,
							});
						}
						break;
					}
					// Drained: the track ended as the copy did, which is not cleanly when
					// its session went away short of the declared end.
					Poll::Ready(Ok(None)) => {
						// Counted before the read, so a group landing during it is read again.
						copy.done = Some(match copy.track.poll_complete(&kio::Waiter::noop()) {
							Poll::Ready(end) => end.map(|()| arrivals),
							Poll::Pending => Ok(arrivals),
						});
						if matches!(copy.done, Some(Ok(_))) && copy.track.poll_arrived(arrivals, waiter).is_ready() {
							copy.done = None;
							late = true;
							arrivals = copy.track.arrived();
							continue;
						}
						break;
					}
					// Each copy's wire decides what it resolves: a copy still serving refusing the
					// reader's ranges fails the read until they change, as the read that met it
					// says, however the route moved since; a copy it replaced refusing leaves the
					// rest to the copy now serving.
					Poll::Ready(Err(Failure::Refused(err))) if !self.copies[index].replaced => {
						return Some(Poll::Ready(Err(Failure::Refused(err))));
					}
					Poll::Ready(Err(failure)) => {
						self.copies[index].done = Some(Err(failure.into()));
						break;
					}
				}
			}
			// A late group under the serving copy's resume point is not this copy's to read, and
			// a backfill that already ran out was let go: ask its route again. So is what a
			// replaced copy that just failed still had to drain.
			let copy = &self.copies[index];
			let serving = !copy.replaced && Some(copy.generation) == self.generation;
			let failed = copy.replaced && matches!(copy.done, Some(Err(_)));
			// A backfill of the serving route that failed is not asked of that route again.
			if failed
				&& Some(copy.generation) == self.generation
				&& let (Some(floor), Some(end)) = (copy.floor, copy.end())
			{
				self.refused = Some((copy.generation, floor..end));
			}
			// A replaced copy that ran out short of a group the reader lacks has that group
			// asked again: a fill let go while that copy still fed it would otherwise leave it
			// unasked.
			let ran_short = copy.replaced && !copy.fills && matches!(copy.done, Some(Ok(_)));
			let rearm = (late && serving && copy.floor.is_some()) || failed || ran_short;
			// A walk of the whole route: one an edit queued for its own ranges starts above what
			// this copy was left to drain.
			if rearm && !matches!(self.resumed, Some(Resumed::Route)) {
				self.resumed = Some(Resumed::Route);
			}
		}
		// A later copy placed the window this pass: a group held back above may now go first.
		if held && !self.window().is_pending() {
			drop(first);
			return self.poll_first(ordered, pick, parks, delivered, waiter);
		}
		if let Some(first) = first {
			// An ordered hand-out passes every key below it: a group a copy was left to drain
			// there and no longer drains is asked of the serving route first. The candidate
			// itself is the reserved group, handed out as it is.
			if ordered {
				let resumed = self.resumed.is_some();
				self.rescan_drains(delivered, Some(first.key()), waiter);
				if !resumed && self.resumed.is_some() && self.window().floor().is_some() {
					return None;
				}
				match self.fill_owes_below(&waiting, &first, floor, delivered, waiter) {
					Below::Clear => {}
					// The fill's answer, its track giving the group up, or the budget wakes the read.
					Below::Owed => return Some(Poll::Pending),
					Below::Landed => return None,
				}
			}
			return Some(Poll::Ready(Ok(Some(first))));
		}
		// Nothing to hand out, so a group a copy was left to drain and no longer drains is asked
		// of the serving route now, as a cursor asks a fill only once it holds nothing to read:
		// a backlog draining meanwhile costs no rescan per group.
		self.rescan_drains(delivered, None, waiter);
		// A copy answering this pass may have placed the ranges the switch's backfill waits
		// for: ask for it now, since no later group is sure to wake the read.
		if self.resumed.is_some() && self.window().floor().is_some() {
			return None;
		}
		let drained = self.drained();
		let waits = self.let_go(delivered, waiter);
		// A copy let go with a group left to drain: the serving route is asked for it now.
		if self.resumed.is_some() && self.window().floor().is_some() {
			return None;
		}
		if !parks && !waits && self.exhausted(&[delivered], waiter) {
			return Some(Poll::Ready(Ok(None)));
		}
		match self.poll_end(waiter, |copy| copy.done.clone().map(|done| done.map(|_| ()))) {
			// The serving copy drained, but a copy it replaced may still deliver a group below
			// its end: the track ends once that copy has.
			Some(Poll::Ready(Ok(None))) if drained && waits => Some(Poll::Pending),
			end => end.map(|end| end.map(|end| end.map_err(Failure::Ended))),
		}
	}

	/// Where the reader's window ends, once it is placed and bounded.
	fn bounded_end(&mut self) -> Option<u64> {
		let window = self.window();
		window.end().filter(|_| !window.is_pending())
	}

	/// Whether a bounded window has nothing left to deliver, once no replaced copy may still
	/// deliver a group under its bound: every group of the whole window is handed out (in any
	/// of `taken`, the logical readers' records, the reader's own first) or accounted for, as
	/// [`Self::accounts`] judges.
	fn exhausted(&mut self, taken: &[&Delivered], waiter: &kio::Waiter) -> bool {
		let Some(end) = self.bounded_end() else {
			return false;
		};
		let window = &self.window;
		let gaps: Vec<std::ops::Range<u64>> = window
			.runs(window.floor().unwrap_or(0))
			.take_while(|run| *run.start() < end)
			.flat_map(|run| Delivered::gaps_in_all(taken, *run.start()..run.end().saturating_add(1).min(end)))
			.collect();
		self.accounts(taken, &gaps, waiter)
	}

	/// Whether every key of `gaps`, which none of `taken` handed out, is accounted for.
	///
	/// Under the serving copy's resume point, a key the local floor and cap admit was the copies'
	/// it replaced, each let go once it had nothing more. One they keep out stays owed, as on one
	/// cursor, until a copy held now declares it skipped or the asked copy's fills give it up, and
	/// the serving route is asked for those no copy does (see [`Self::ask`]), so its answer settles
	/// them however many copies came and went. The serving copy judges the rest by where it placed the reader's ranges itself: a time
	/// a copy held no group for places the reader's window at the time itself, wider than any group
	/// the serving copy reads. A backfill still out is not judged yet, and a route between copies
	/// has nothing to judge.
	fn accounts(&mut self, taken: &[&Delivered], gaps: &[std::ops::Range<u64>], waiter: &kio::Waiter) -> bool {
		if self.resumed.is_some() {
			return false;
		}
		if self.bounded_end().is_none() {
			return false;
		}
		let serving = self.copies.last().filter(|copy| {
			Some(copy.generation) == self.generation
				&& !copy.replaced
				&& copy.done.is_none()
				&& matches!(copy.sub, Sub::Ready(_))
		});
		let Some(resumed) = serving.map(|serving| serving.floor.unwrap_or(0)) else {
			return false;
		};
		let mut open = RangeSet::new();
		let mut above = Vec::new();
		for gap in gaps {
			for run in self.kept_out(gap, resumed) {
				// Parked on every copy read, any of which wakes the read once it declares more.
				let skipped = self.skipped_in(run.clone(), waiter);
				open.extend(skipped.gaps(&run));
			}
			let split = resumed.clamp(gap.start, gap.end);
			// Empty at or past the resume point, which accounts for itself.
			above.push(split..gap.end);
		}
		if !open.is_empty() {
			// What the asked copy's fills gave up is accounted for, as on one cursor.
			for run in self.ask(&open, taken[0], waiter).iter() {
				open.remove(run.clone());
			}
			if !open.is_empty() {
				return false;
			}
		}
		match self.copies.last_mut() {
			Some(Copy {
				sub: Sub::Ready(sub), ..
			}) => sub.accounts_for(taken, &above, waiter),
			_ => false,
		}
	}

	/// Ask the serving route for the hull of `open`, the keys the local floor or cap keeps out
	/// that are neither recorded nor declared skipped by a copy held now. Its answer settles each such
	/// key as it would on one cursor: a skip, or a fill that gives it up, accounts for it, while a
	/// group or a drop leaves it owed. A copy of that route already asked for them, kept by [`Self::let_go`] until
	/// [`Self::skipped`] records them, asks nothing more, so neither a reader waiting on the
	/// answer nor one a group holds open asks again. Its track may forget a skip it answered
	/// before the rest lands, so it asks its fills for those it cannot prove (see
	/// [`track::Subscriber::ask_unproven`]). Returns the keys of `open` those fills gave up.
	fn ask(&mut self, open: &RangeSet<u64>, delivered: &Delivered, waiter: &kio::Waiter) -> RangeSet<u64> {
		let mut given_up = RangeSet::new();
		let (Some(first), Some(last)) = (open.iter().next(), open.iter().next_back()) else {
			return given_up;
		};
		let keys = first.start..last.end;
		self.backfill(keys.clone(), false, delivered);
		let groups = self.groups;
		let Some((serving, copies)) = self.copies.split_last_mut() else {
			return given_up;
		};
		let asked = copies.iter_mut().filter(|copy| {
			copy.track.same_channel(&serving.track)
				&& copy.floor.is_some_and(|floor| floor <= keys.start)
				&& copy.end().is_some_and(|end| end >= keys.end)
		});
		for copy in asked {
			// Another front's logical track asks its own routes only once subscribed.
			let _ = copy.poll_ready(groups, waiter);
			copy.skipped_in(keys.clone(), waiter);
			if let Sub::Ready(sub) = &mut copy.sub {
				given_up.extend(sub.ask_unproven(open.clone(), waiter));
			}
		}
		given_up
	}

	/// Whether the track ended, once the serving copy's channel (as `done` reads it) ran
	/// out. `None` when the route moved since it was read: the caller looks again.
	fn poll_end<T>(
		&self,
		waiter: &kio::Waiter,
		done: impl Fn(&Copy) -> Option<Result<()>>,
	) -> Option<Poll<Result<Option<T>>>> {
		let serving = self
			.copies
			.last()
			.filter(|copy| Some(copy.generation) == self.generation);
		// A drained copy's clean end or content verdict ends the track. Only a delivery
		// failure is the front's to replace. Mirrors the JS reader's `#end`.
		match serving.and_then(&done) {
			Some(Ok(())) => return Some(Poll::Ready(Ok(None))),
			Some(Err(err)) if !err.retryable() => return Some(Poll::Ready(Err(err))),
			_ => {}
		}
		let end = self.route.end();
		let ended = end.is_some();
		match end {
			Some(Some(Err(err))) => return Some(Poll::Ready(Err(err))),
			// Ended cleanly: once the serving copy (if any) drained.
			Some(Some(Ok(()))) => match serving.map(&done) {
				None | Some(Some(_)) => return Some(Poll::Ready(Ok(None))),
				Some(None) => {}
			},
			// No front is left to replace the copy: the track ends as it does, or unroutable
			// when no route served it. A connection ending retains its session error.
			Some(None) => match serving.map(&done) {
				None => return Some(Poll::Ready(Err(Error::Stream(StreamError::Unroutable)))),
				Some(Some(Ok(()))) => return Some(Poll::Ready(Ok(None))),
				Some(Some(Err(err))) => return Some(Poll::Ready(Err(err))),
				Some(None) => {}
			},
			None => {}
		}
		match self.poll_moved(ended, waiter) {
			true => None,
			false => Some(Poll::Pending),
		}
	}

	/// Park until the route moves past the generation last synced, or `true` when it
	/// already has and the caller should look again. `ended` is the end the caller
	/// already acted on: an end set since then readies the route without parking on it,
	/// so it has to be read rather than waited for.
	fn poll_moved(&self, ended: bool, waiter: &kio::Waiter) -> bool {
		!ended
			&& self
				.route
				.poll_changed(self.generation.unwrap_or_default(), waiter)
				.is_ready()
	}

	fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		loop {
			self.sync(waiter);
			self.learn_end(Some(waiter));
			if let Some(end) = self.declared {
				return Poll::Ready(Ok(end));
			}
			let groups = self.groups;
			let concluded = self.route.end();
			if let Some(Some(Err(err))) = concluded {
				return Poll::Ready(Err(err));
			}
			let serving = self.generation;
			if let Some(copy) = self.copies.last_mut().filter(|copy| Some(copy.generation) == serving) {
				match copy.poll_ready(groups, waiter) {
					Poll::Ready(Ok(sub)) => match sub.poll_finished(waiter) {
						Poll::Ready(Ok(fin)) => return Poll::Ready(Ok(fin)),
						// Only a delivery failure waits for the front to replace its copy.
						Poll::Ready(Err(err)) if !err.retryable() || concluded.is_some() => {
							return Poll::Ready(Err(err));
						}
						_ => {}
					},
					Poll::Ready(Err(err)) if !err.retryable() || concluded.is_some() => {
						return Poll::Ready(Err(err));
					}
					_ => {}
				}
			} else if concluded.is_some() {
				return Poll::Ready(Err(Error::Stream(StreamError::Unroutable)));
			}
			if !self.poll_moved(concluded.is_some(), waiter) {
				return Poll::Pending;
			}
		}
	}

	/// The next run the serving copy gave up that `delivered` lacks and no other copy may
	/// still deliver. Only the serving copy's verdicts count, and a route failure is none:
	/// another route may still deliver the group, and a failed group it buffered continues
	/// through its [`Recover`]. A copy it replaced may still deliver what is under its bound,
	/// so a run there waits until that copy no longer feeds.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn poll_drop(
		&mut self,
		record: &mut Record,
		key_order: bool,
		probe: bool,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		self.collect_drops(probe, waiter);
		self.next_drop(record, key_order, waiter)
	}

	/// Queue what the serving copy gave up since the last look, judging its live edge first
	/// only when `probe`.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn collect_drops(&mut self, probe: bool, waiter: &kio::Waiter) {
		let mut given_up = Vec::new();
		let mut superseded = Vec::new();
		let ready = matches!(self.poll_serving(waiter), Poll::Ready(Some(_)));
		// The serving copy's subscription, borrowed apart from the received runs it checks.
		if let Some(Sub::Ready(sub)) = self.copies.last_mut().filter(|_| ready).map(|copy| &mut copy.sub) {
			// A received stale run queued here that a new upstream subscription superseded since
			// is unknown again: the copy no longer holds it, and that subscription may deliver it. Checked
			// only once the copy let a stale run go, never on every poll: each poll reports one
			// run, so a check per poll would cost the received runs squared to drain them. With
			// none received there is nothing to check, so a live reader never reads the revision
			// through the track lock every subscriber shares.
			if !self.received.is_empty() {
				let current = sub.stale_revision();
				if self.received_checked != Some(current) {
					for run in self.received.iter() {
						superseded.extend(sub.stale_held(run.clone()).gaps(run));
					}
				}
				self.received_checked = Some(current);
			}
			// The live edge is judged once; the rest are the runs that judgement gave up.
			let mut probe = probe;
			loop {
				let polled = match std::mem::take(&mut probe) {
					true => sub.poll_drop(waiter),
					false => sub.poll_queued_drop(waiter),
				};
				let Poll::Ready((run, hole)) = polled else { break };
				// A drop from a copy whose route failed is the route's, not the group's.
				if hole == track::Hole::Drop && sub.route_failed() {
					continue;
				}
				// A stale run the copy holds came from its upstream, which a new upstream
				// subscription may supersede.
				let received = hole.stale_budget().is_some() && !sub.stale_held(run.clone()).is_empty();
				given_up.push((run, hole, received));
			}
		}
		for run in superseded {
			self.remove_drop(run);
		}
		for (run, hole, received) in given_up {
			match received {
				true => self.received.insert(run.clone()),
				false => self.received.remove(run.clone()),
			}
			self.drops.insert(run, hole);
		}
	}

	/// The copies that may still deliver a run the serving copy gave up: each one replaced
	/// that still feeds, over the keys under its bound.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn feeding(&self) -> RangeSet<u64> {
		let serving = self.generation;
		let (start, _) = self.groups;
		let mut feeding = RangeSet::new();
		for copy in &self.copies {
			if Some(copy.generation) == serving || !copy.feeds {
				continue;
			}
			let from = copy.start(start);
			let until = copy.end().unwrap_or(u64::MAX);
			if from < until {
				feeding.insert(from..until);
			}
		}
		feeding
	}

	/// Take every queued run below `below` that `delivered` lacks and no other copy may still
	/// deliver, before an ordered read hands out the group at `below`: passing it counts every
	/// key under it as handed out, so a run queued there would never be reported.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn take_drops_below(&mut self, below: u64, delivered: &Delivered) -> Vec<(std::ops::Range<u64>, track::Hole)> {
		// Only what the serving copy already queued: polling for the serving route here would
		// take a wake meant for the read.
		let serving = self.generation;
		let mut bound = None;
		if let Some(copy) = self.copies.last_mut().filter(|copy| Some(copy.generation) == serving)
			&& let Sub::Ready(sub) = &mut copy.sub
		{
			bound = sub.max_age_bound();
			let route_failed = sub.route_failed();
			for (run, hole) in sub.take_queued_drops(below) {
				// As in `collect_drops`.
				if hole == track::Hole::Drop && route_failed {
					continue;
				}
				// As in `collect_drops`: a stale run the copy holds may be superseded later.
				let received = hole.stale_budget().is_some() && !sub.stale_held(run.clone()).is_empty();
				match received {
					true => self.received.insert(run.clone()),
					false => self.received.remove(run.clone()),
				}
				self.drops.insert(run, hole);
			}
		}
		let feeding = self.feeding();
		// As the serving copy judges it: the copy asks upstream no wider than its own bound.
		let budget = self.budget().clamped(bound);
		let (start, end) = self.groups;
		let mut taken = Vec::new();
		for (run, hole) in self.drops.overlapping(&(0..below)) {
			let run = run.start.max(start)..run.end.min(below).min(end.unwrap_or(u64::MAX));
			if run.is_empty() {
				continue;
			}
			// A drop judged stale under a budget is passed, as a direct read passes the keys it owed
			// that went stale, unless the copy received it as its upstream's verdict on groups
			// there: a live join reaching back past groups its max expired is told of each, and
			// reads them as gaps directly too. Only for a reader within the budget it was judged
			// under, as the copy bounds it: one widened since waits for the groups its wider budget
			// asks upstream for again. A verdict judged under no budget, as a lite-05/06 upstream
			// gives, no widening reverses, so it is taken whole as a direct read reports it.
			let runs: Vec<_> = match hole.stale_budget() {
				Some(stale) => (self.received.overlapping(&run))
					.map(|held| held.start.max(run.start)..held.end.min(run.end))
					.flat_map(|held| budget.runs(held))
					.filter(|(_, within)| *within <= stale)
					.map(|(held, _)| held)
					.collect(),
				None => vec![run],
			};
			for run in runs {
				for gap in delivered.gaps(run) {
					for open in feeding.gaps(&gap) {
						taken.push((open, hole.clone()));
					}
				}
			}
		}
		for (run, _) in &taken {
			self.remove_drop(run.clone());
		}
		taken
	}

	/// The next queued run that `record` has not delivered and no other copy may still
	/// deliver. A drop of keys the reader already handed out or passed goes unreported (see
	/// [`Self::pass_drop`]).
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn next_drop(
		&mut self,
		record: &mut Record,
		key_order: bool,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		// A delivered run goes once a scan reaches it, never in a pass over the whole queue:
		// each poll reports one run, so such a pass would cost the queue squared to drain it,
		// and a new reader can be handed one run per cached group and per gap between them.
		while let Some((run, hole)) = (self.drops.first_range_value()).map(|(run, hole)| (run.clone(), hole.clone()))
			&& !matches!(hole, track::Hole::Skip)
			&& record.delivered.covers(run.clone())
		{
			self.pass_drop(record, key_order, run, &hole);
		}
		let delivered = &record.delivered;
		// The common case: nothing to report on one route, and the serving copy's own poll
		// above wakes this for the next run it gives up. A replaced copy is still judged:
		// dropping the last group handed out from it wakes nothing else that lets it go.
		if self.drops.is_empty() && !self.copies.iter().any(|copy| copy.replaced) {
			return Poll::Pending;
		}
		// Judged as the group path judges it, so a copy kept only for a group still read
		// holds nothing back, and letting one go wakes this too.
		self.let_go(delivered, waiter);
		let (start, end) = self.groups;
		let feeding = self.feeding();
		let mut passed = Vec::new();
		let next = self.drops.iter().find_map(|(run, err)| {
			// Declared skips pass through even when `delivered` covers them (for example after
			// an ordered read's `forget_below` or debt compaction), so the logical `reported`
			// map still receives and coalesces them rather than fragmenting per group.
			if !matches!(err, track::Hole::Skip) && delivered.covers(run.clone()) {
				passed.push((run.clone(), err.clone()));
				return None;
			}
			let run = run.start.max(start)..run.end.min(end.unwrap_or(u64::MAX));
			if run.is_empty() {
				return None;
			}
			let open = match err {
				track::Hole::Skip => feeding.gaps(&run).next()?,
				_ => delivered
					.gaps(run)
					.into_iter()
					.find_map(|gap| feeding.gaps(&gap).next())?,
			};
			Some((open, err.clone()))
		});
		for (run, hole) in passed {
			self.pass_drop(record, key_order, run, &hole);
		}
		let Some((open, err)) = next else {
			return Poll::Pending;
		};
		// Reported once. As on a plain cursor, the report is not final: a miss (a fill given
		// up) may still land, and is handed out if it does.
		self.remove_drop(open.clone());
		Poll::Ready((open, err))
	}

	/// The first run of `run` that settles the reader, that no copy may still deliver and the
	/// reader has not been handed, as [`Self::poll_skip`] and [`Self::poll_drop`] would report
	/// it: a skip this reader kept from a copy it let go, or the serving copy's drop. Pending,
	/// parking `waiter`, until the serving route answers.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn next_settled_drop(
		&mut self,
		run: std::ops::Range<u64>,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) -> Poll<Option<(std::ops::Range<u64>, track::Hole)>> {
		// The serving route as of now, answered, as the drop poll reads it: a replaced route's
		// verdict is no verdict on the one that took over, and one yet to answer gave none yet.
		if ready!(self.poll_serving(waiter)).is_none() {
			return Poll::Ready(None);
		}
		// Judged after retention, as the drop poll is: a lowered start may need a replaced copy
		// again, so it feeds. The poll that follows waits on whatever this parks.
		self.let_go(delivered, &kio::Waiter::noop());
		let Some(Sub::Ready(sub)) = (self.copies.last())
			.filter(|copy| Some(copy.generation) == self.generation)
			.map(|copy| &copy.sub)
		else {
			return Poll::Ready(None);
		};
		let (start, end) = self.groups;
		let run = run.start.max(start)..run.end.min(end.unwrap_or(u64::MAX));
		let feeding = self.feeding();
		// The retained skips and the serving copy's drops are walked each from its own cursor, and
		// each candidate is looked up once and kept until it is judged.
		let route_failed = sub.route_failed();
		let (mut skips, mut drops) = (run.start, run.start);
		let (mut skip, mut drop) = (None, None);
		loop {
			if skip.is_none() && skips < run.end {
				skip = self.route.skips.held(&(skips..run.end));
				skips = run.end;
			}
			// Only up to the next skip, which goes first, so a walk past many skips never scans
			// the copy's drops beyond each one again.
			let until = match &skip {
				Some(skip) if skip.start <= drops => drops,
				Some(skip) => skip.start,
				None => run.end,
			};
			if drop.is_none() && drops < until {
				drop = ready!(sub.next_settled_drop(drops..until, waiter));
				drops = until;
			}
			// The serving copy may never have learned a skip this reader kept, which goes first
			// where both start, as the skip poll reports it first.
			let kept = match (&skip, &drop) {
				(None, None) => return Poll::Ready(None),
				(Some(skip), Some((drop, _))) => drop.start >= skip.start,
				(skip, _) => skip.is_some(),
			};
			let (held, hole) = match kept {
				true => (skip.take().expect("chosen"), track::Hole::Skip),
				// Judged only up to the next skip, so passing a drop that is no verdict never steps
				// over that skip. The rest is looked up again. A skip goes whole: whatever it returns
				// settles every key it covers, a drop there included.
				false => {
					let (mut held, hole) = drop.take().expect("chosen");
					held.end = held.end.min(skip.as_ref().map_or(u64::MAX, |skip| skip.start));
					(held, hole)
				}
			};
			let open = match &hole {
				// Within the reader's window, as the skip poll clips it.
				track::Hole::Skip => {
					let mut rest = held.clone();
					let mut open = None;
					while open.is_none()
						&& let Some(clipped) = self.window.clip(rest.clone())
					{
						open = delivered.gaps(clipped.clone()).next();
						rest = clipped.end..rest.end;
					}
					open
				}
				// A drop from a copy whose route failed is no verdict, as the drop poll judges it:
				// another route may deliver.
				track::Hole::Drop if route_failed => None,
				_ => delivered.gaps(held.clone()).find_map(|gap| feeding.gaps(&gap).next()),
			};
			if let Some(open) = open {
				return Poll::Ready(Some((open, hole)));
			}
			match kept {
				true => skips = held.end,
				false => drops = held.end,
			}
		}
	}

	/// Forget every copy's report of `range`, so the copy serving when the reader's ranges ask
	/// for it again reports it again: each copy's record would otherwise hold it as reported.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn untell(&mut self, range: std::ops::Range<u64>) {
		for copy in &mut self.copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.untell(range.clone());
			}
		}
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn rescan_drops(&mut self) {
		for copy in &mut self.copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.rescan_drops();
			}
		}
	}

	/// Forget `run` as queued, received or not.
	fn remove_drop(&mut self, run: std::ops::Range<u64>) {
		self.received.remove(run.clone());
		self.drops.remove(run);
	}

	/// Drop `run`, which `record` already handed out or passed, unreported. A key-order
	/// reader also tells it in `record` when `hole` gave it up as superseded under no budget,
	/// so it coalesces with the reports around it.
	///
	/// That is how a lite-05/06 upstream, which has no SUBSCRIBE_SKIP, names the keys between
	/// a sparse track's groups. One queued before the read passes them `take_drops_below`
	/// reports as a gap; this is the drop that lands after, which left untold would keep a run
	/// per group in `reported` for as long as an ordered read lives. No wider budget reverses
	/// such a verdict, so all that is told away is the gap for a group that still lands there
	/// after the read passed it, which only a new upstream subscription can bring. A run the reader's own budget judged
	/// stale stays untold, so a group landing in it late is still a gap. An arrival-order
	/// reader's record is a publisher's wire record, which only what its wire was told may
	/// enter.
	fn pass_drop(&mut self, record: &mut Record, key_order: bool, run: std::ops::Range<u64>, hole: &track::Hole) {
		self.remove_drop(run.clone());
		if !key_order || !matches!(hole, track::Hole::Old { max_age: None, .. }) {
			return;
		}
		while let Some(gap) = record.first_untold(run.clone()) {
			record.tell(gap, Report::Final);
		}
	}

	/// The serving copy's subscription, once it answered; `None` once the track ended
	/// without one.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn poll_serving(&mut self, waiter: &kio::Waiter) -> Poll<Option<&mut track::Subscriber>> {
		loop {
			self.sync(waiter);
			let groups = self.groups;
			let serving = self.generation;
			let concluded = self.route.end().is_some();
			let copy = self.copies.last_mut().filter(|copy| Some(copy.generation) == serving);
			match copy.map(|copy| copy.poll_ready(groups, waiter).map(|res| res.is_ok())) {
				Some(Poll::Ready(true)) => break,
				Some(Poll::Ready(false)) | None if concluded => return Poll::Ready(None),
				_ => {}
			}
			if !self.poll_moved(concluded, waiter) {
				return Poll::Pending;
			}
		}
		match self.copies.last_mut().map(|copy| &mut copy.sub) {
			Some(Sub::Ready(sub)) => Poll::Ready(Some(sub)),
			_ => unreachable!("the serving copy answered above"),
		}
	}

	/// Assign the local floor and cap. A copy still waiting on its info takes them when it
	/// resolves; one already reading has to be moved, or a group it skipped stays skipped.
	fn set_range(&mut self, start: u64, end: Option<u64>, delivered: &Delivered) {
		let passed = std::mem::replace(&mut self.groups, (start, end)).0;
		self.capped.wake();
		let front = self.front();
		for copy in &mut self.copies {
			copy.reopen();
			copy.reading(front, (start, end));
			let start = copy.start(start);
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.set_range((Bound::Included(start), end.map_or(Bound::Unbounded, Bound::Excluded)));
			}
		}
		self.backfill(start..passed, false, delivered);
	}

	/// Ask the newest copy's route for the groups in `lowered` under that copy's resume point,
	/// which a lowered floor or a route change newly covers. The copies that cached them may
	/// be gone, and that copy never asked for them, so a bounded copy of the same route asks
	/// for just those. One asked from a `raised` time start also reads the group holding it,
	/// under where it was asked from.
	fn backfill(&mut self, lowered: std::ops::Range<u64>, raised: bool, delivered: &Delivered) {
		let Some(end) = self.copies.last().and_then(|newest| newest.floor) else {
			return;
		};
		let lowered = lowered.start..lowered.end.min(end);
		// An ordered reader never goes back, nor does any reader past its budget.
		if delivered.covers(lowered.clone()) {
			return;
		}
		let newest = self.copies.last().expect("checked above");
		let (generation, track) = (newest.generation, newest.track.clone());
		// What a backfill of this route already failed to get, it would fail to get again.
		if let Some((refused, range)) = &self.refused
			&& *refused == generation
			&& range.start <= lowered.start
			&& lowered.end <= range.end
		{
			return;
		}
		// A floor lowered again asks once.
		let asks =
			|copy: &Copy| copy.track.same_channel(&track) && copy.floor.is_some_and(|floor| floor <= lowered.start);
		if self
			.copies
			.iter()
			.any(|copy| asks(copy) && copy.end().is_none_or(|end| end >= lowered.end))
		{
			return;
		}
		// Resolved as the reader first had them: the newest copy's resolution starts at its
		// resume point, and a bounded copy's own ends at its earlier cap.
		let resolved = self.window().resolved_by_key();
		// A later resume point widens the route's backfill rather than asking again, so flaps
		// over a gap keep one per route, reading again one that ran out. Waited for as long as a
		// new one would be.
		let last = self.copies.len() - 1;
		if let Some(copy) = self.copies[..last]
			.iter_mut()
			.find(|copy| !matches!(copy.done, Some(Err(_))) && copy.end().is_some() && asks(copy))
		{
			copy.until = Some(lowered.end.checked_sub(1));
			copy.since = Some(copy.track.now());
			copy.done = None;
			copy.backfill |= raised;
			copy.fills = true;
			copy.resolved = resolved;
			// Widened past the group it stopped partway through, which it now fills whole.
			match copy.cap.take() {
				None => copy.send(&self.mirrored, self.mirrored.ranges.keys().copied()),
				Some(_) => copy.ask_whole(&self.mirrored),
			}
			return;
		}
		let floor = Some(lowered.start);
		let span = Span {
			floor,
			end: Some(lowered.end),
			resume: None,
		};
		let mut copy = Copy {
			generation,
			sub: Copy::subscribe(&track, &self.mirrored, self.audience, span, &resolved),
			floor,
			backfill: raised,
			fills: true,
			// Below every group handed out, so the reader holds none of the first.
			resume: None,
			resolved,
			// Bounded from the start: everything it may deliver is older than what the reader
			// already read, so it is waited for no longer than the reader's budget.
			replaced: true,
			until: Some(lowered.end.checked_sub(1)),
			cap: None,
			since: Some(track.now()),
			track,
			done: None,
			lease: Arc::new(()),
			feeds: true,
			drains: BTreeSet::new(),
		};
		copy.reading(self.front(), self.groups);
		// The last copy stays the newest route's own.
		self.copies.insert(self.copies.len() - 1, copy);
	}

	/// Re-arm a walk of the whole route once a group a walk left a copy to drain, which the
	/// reader still lacks, no longer drains there: evicted, given up as stale, or its copy
	/// failed or spent its budget. The serving route is then asked for it after all, as a cursor
	/// on the track would ask again. Costs the groups left to drain, each one a copy holds.
	///
	/// With `below`, only the groups under that key, which an ordered read checks before it passes
	/// them: this costs the groups handed out since.
	fn rescan_drains(&mut self, delivered: &Delivered, below: Option<u64>, waiter: &kio::Waiter) {
		let (start, budget) = (self.groups.0, self.mirrored.widest());
		let mut lost = false;
		for copy in &mut self.copies {
			match below {
				Some(_) => {
					while copy.drains.first().is_some_and(|key| delivered.contains(*key)) {
						copy.drains.pop_first();
					}
				}
				None => copy.drains.retain(|key| !delivered.contains(*key)),
			}
			if copy.drains.is_empty() {
				continue;
			}
			let stopped = {
				let taking = match &copy.sub {
					Sub::Ready(sub) => Some(sub.taking()),
					Sub::Pending(_) => None,
				};
				(copy.drains.iter())
					.take_while(|key| below.is_none_or(|below| **key < below))
					.filter(|key| !delivered.contains(**key))
					.any(|key| !copy.may_drain(*key, taking.as_ref(), start, budget, waiter))
			};
			if stopped {
				copy.drains.clear();
				lost = true;
			}
		}
		// A walk of the whole route: one an edit queued for its own ranges starts above the group.
		if lost && !matches!(self.resumed, Some(Resumed::Route)) {
			self.resumed = Some(Resumed::Route);
		}
	}

	/// Take back what a fold of the logical record `delivered` counted as handed out before any
	/// range held it, which the ranges placed so far now owe, even while another still waits on
	/// its anchor.
	fn reopen_folded(&mut self, delivered: &mut Delivered) {
		delivered.reopen(self.window().held());
	}

	/// Ask the serving route for the groups below its copy's resume point that the reader
	/// still lacks: a late or reordered one, one in flight on the route it replaced, or one
	/// widened ranges newly cover, as one cursor on the logical track would still get. From
	/// the lowest gap within the reader's ranges, so groups already handed out are not asked
	/// for again below it. A gap past the reader's budget was already forgotten as handed out.
	/// A time start the resume point raised is asked from its time, so the backfill places it
	/// at the group holding it, as the route would for a plain reader.
	fn backfill_gaps(&mut self, delivered: &mut Delivered, waiter: &kio::Waiter) {
		if self.resumed.is_none() {
			return;
		}
		let placed = self.window().floor();
		let raised = self.raised();
		let resumed = self.copies.last().and_then(|copy| copy.floor);
		// A raised start whose groups from its time the reader already holds or passed owes
		// nothing under the resume point: placed at its time, it hands out what the group
		// holding it would, as none under it goes out.
		let owed: BTreeMap<u64, u64> = raised
			.iter()
			.filter(|(_, time)| resumed.is_some_and(|resumed| !delivered.covers(**time..resumed)))
			.map(|(key, time)| (*key, *time))
			.collect();
		// Kept until a copy places the ranges, but those whose start the resume point raised,
		// which only the backfill places: only then can the gaps they cover be judged.
		if placed.is_none() && (raised.is_empty() || raised.len() != self.window.unsettled().len()) {
			// The gaps wait for the other ranges to place, but an owed raised start is asked
			// now: its backfill places it whatever they wait on, and a later ask finds it.
			if let (Some(resumed), Some(start)) = (resumed, owed.values().min()) {
				self.backfill(*start..resumed, true, delivered);
			}
			return;
		}
		if owed.len() < raised.len() {
			let mut placed = BTreeMap::new();
			for (key, start) in raised.iter().filter(|(key, _)| !owed.contains_key(key)) {
				let end = self.mirrored.ranges[key].end.and_then(|end| end.checked_add(1));
				let at = Resolved {
					start: *start,
					end,
					floored: true,
				};
				placed.insert(*key, at);
			}
			self.resolve(&placed);
			// What the starts placed hold of the history a fold took unjudged is owed before the
			// walk below judges the gaps.
			self.reopen_folded(delivered);
		}
		let Some(resumed_by) = self.resumed.take() else {
			return;
		};
		let Some(resumed) = resumed else {
			return;
		};
		// Placing the covered raised starts may move the floor: read it again. With a range still
		// unplaced, from the lowest group a placed one names; with none placed, only owed raised
		// starts are asked.
		let window = self.window();
		let floor = (window.floor()).or_else(|| window.placed(0).next().map(|run| *run.start()));
		// From the window's floor after a route change, as the JS reader asks. After an edit, from
		// the lowest start of the ranges it added: the rest were judged when they came. A time
		// start is asked from its time, and the group holding it below is read as `raised` says.
		let from = match &resumed_by {
			Resumed::Route => floor,
			// Retired since, so nothing new is covered: only an owed raised start is asked.
			Resumed::Ranges(keys) => (keys.iter())
				.filter_map(|key| self.mirrored.ranges.get(key))
				.filter_map(|range| range.time().or(floor))
				.min(),
		}
		.unwrap_or(resumed);
		let from = from.max(self.groups.0);
		// A group a replaced copy drains (see [`Copy::may_drain`]) is that copy's: the serving
		// route is asked from the lowest one none drains.
		let start = self.groups.0;
		let budget = self.mirrored.widest();
		// Each answered copy's staleness verdict, taken once for the whole walk.
		let taking: Vec<Option<track::Taking<'_>>> = (self.copies.iter())
			.map(|copy| match &copy.sub {
				Sub::Ready(sub) => Some(sub.taking()),
				Sub::Pending(_) => None,
			})
			.collect();
		// The copy left to drain group `key`, if any.
		let drains = |key: u64| {
			(self.copies.iter().zip(&taking))
				.position(|(copy, taking)| copy.may_drain(key, taking.as_ref(), start, budget, waiter))
		};
		let mut left = vec![Vec::new(); self.copies.len()];
		let lowest = (delivered.gaps(from..resumed).into_iter()).find_map(|gap| {
			gap.into_iter().find(|key| match drains(*key) {
				Some(index) => {
					left[index].push(*key);
					false
				}
				None => true,
			})
		});
		drop(taking);
		// Added to what earlier walks left, which one from an edit's ranges never rechecks.
		for (copy, left) in self.copies.iter_mut().zip(left) {
			copy.drains.extend(left);
		}
		// A raised start is asked from its time whatever the local floor, so the backfill
		// places it, and the group holding it is read once the floor lets it.
		if let Some(start) = lowest.into_iter().chain(owed.into_values()).min() {
			// The group holding a time start at or past where it is asked from may lie under it.
			let raised = (self.mirrored.ranges.values())
				.any(|range| range.time().is_some_and(|time| start <= time && time < resumed));
			self.backfill(start..resumed, raised, delivered);
		}
	}

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	fn latest(&self) -> Option<u64> {
		self.copies.iter().filter_map(|copy| copy.track.latest_key()).max()
	}
}

/// Carries a group across route changes; see the module docs.
///
/// Held by a group handed out from a logical track. It is consulted only once the
/// group's copy fails or stalls, so a passthrough read never touches it.
pub(super) struct Recover {
	key: u64,
	/// The reader it was handed out to, followed onto each new route; `None` for a fetch.
	reader: Option<Weak<Mutex<Reader>>>,
	/// The route, watched for [`Self::wants`]: every read of the group that parks asks it
	/// whether the route moved past [`Self::generation`]. Moving that generation any other
	/// way resets the watch, or a read would skip the move.
	route: kio::Watch<Route>,
	/// The route generation of the copy being read, and that copy.
	generation: u64,
	copy: track::Consumer,
	/// The head of the group as that copy holds it, which the copy continuing it adopts,
	/// so the serving route caches the group whole.
	handoff: Arc<group::Handoff>,
	/// Keeps a replaced copy subscribed while this group is read from it.
	lease: Option<Arc<()>>,
	/// Keeps this group on the reader's list of those still read, so the other copies
	/// holding it, or that may yet get it, stay for a failure to continue from.
	out: Option<Arc<()>>,
	/// A fetch's logical track, held while the group is read. A fetch is no subscription,
	/// so without it the last subscriber leaving parks the track, dropping the copy that
	/// still feeds an open group, and the rest of the group never comes.
	logical: Option<kio::Consumer<track::TrackState>>,
	/// A fetch of the rest of the group from the serving route, by its generation.
	fetch: Option<(u64, Fetch)>,
	/// A recovery started and has not ended, so its events are logged once each.
	recovering: bool,
	/// The group being read came from the reader's own fetch, which judged it under the reader's
	/// own terms, or from looking past a copy's too-old verdict once already: its own too old
	/// stands, which bounds the route to one request more per group.
	judged: bool,
	/// The recovery under way looks past a copy's too-old verdict, which the group it adopts
	/// was then asked for.
	excusing: bool,
	/// The index of the serving copy's live groups a pending recovery's expiry searches
	/// within the reader's window, kept across polls so each costs the groups that arrived
	/// since; see [`Self::window`].
	live: Arc<super::track::Live>,
	/// The budget the group went stale under while waiting for a copy to continue it, which
	/// names its drop as a stale one.
	stale_under: Option<Duration>,
}

enum Fetch {
	Pending(Box<track::Fetching>),
	/// The serving route will not fetch it: wait for its subscription instead.
	Refused(Error),
}

impl Clone for Recover {
	fn clone(&self) -> Self {
		Self {
			key: self.key,
			reader: self.reader.clone(),
			route: self.route.clone(),
			generation: self.generation,
			copy: self.copy.clone(),
			handoff: self.handoff.clone(),
			lease: self.lease.clone(),
			out: self.out.clone(),
			logical: self.logical.clone(),
			// A clone reads in parallel, so it asks and logs for itself.
			fetch: None,
			recovering: false,
			judged: self.judged,
			excusing: false,
			live: self.live.clone(),
			stale_under: None,
		}
	}
}

impl Recover {
	/// The group it carries.
	pub(super) fn key(&self) -> u64 {
		self.key
	}

	/// Whether to look past the copy being read: it stalled, closed short, or failed with a
	/// verdict on the group while a newer route serves, or it failed delivering the group, or
	/// it closed short on a route that failed since, or while the front stages the copy to
	/// replace it, which the front is to splice. A route that returns to serve the copy being
	/// read is no change.
	pub(super) fn wants(&mut self, cause: &Cause, waiter: &kio::Waiter) -> bool {
		match cause {
			Cause::Failed(err) if self.undelivered(err) => return true,
			// An explicit Position End back-cut always wants recovery once: even if a
			// Stalled poll after switch-back advanced `self.generation` before the old
			// bare FIN arrived, the copy will not deliver frames past `range_end`.
			Cause::Cut => return true,
			Cause::Stalled if copy_failed(&self.copy) => return true,
			Cause::Closed if route_lost(&self.copy) || self.route.consumer().read().staged.is_some() => return true,
			_ => {}
		}
		while self
			.route
			.poll(waiter, |route| route.moved_past(self.generation))
			.is_ready()
		{
			// A route that returned serves the copy being read again, which the reader reuses
			// for a stalled group. A group that closed short while another route served will
			// not resume on the same subscription, so recover from the serving route.
			let route = self.route.consumer().read();
			if matches!(cause, Cause::Closed)
				|| route.phase.terminal()
				|| !route.copy.as_ref().is_some_and(|copy| copy.same_channel(&self.copy))
			{
				return true;
			}
			self.generation = route.generation;
		}
		false
	}

	/// Log, once per recovery, that the read at frame `index` looks past its copy, and why.
	pub(super) fn recovering(&mut self, index: usize, cause: &Cause) {
		if std::mem::replace(&mut self.recovering, true) {
			return;
		}
		tracing::debug!(
			broadcast = %self.copy.broadcast().path,
			track = self.copy.name(),
			group = self.key,
			frame = index,
			cause = cause.to_string(),
			fetch = self.reader.is_none(),
			read_generation = self.generation,
			serving_generation = self.route.consumer().read().generation,
			"group read recovering",
		);
	}

	/// The read went on without a replacement: its copy answered after all.
	pub(super) fn resumed(&mut self) {
		self.recovering = false;
	}

	/// Log the error a recovery ended the read with, which may differ from its cause.
	pub(super) fn failed(&mut self, index: usize, err: &Error) {
		if std::mem::take(&mut self.recovering) {
			tracing::debug!(
				broadcast = %self.copy.broadcast().path,
				track = self.copy.name(),
				group = self.key,
				frame = index,
				%err,
				read_generation = self.generation,
				serving_generation = self.route.consumer().read().generation,
				"group read recovery failed",
			);
		}
	}

	/// Whether the copy being read failed delivering the group rather than judging it, so
	/// its own route may be asked again. Any other failure would repeat on every copy from
	/// that route, so only another route is asked, which bounds a hostile route to one bad
	/// answer per route change.
	///
	/// A copy that never held the frame read next lags only itself: one asked from that frame
	/// holds it. Too old, evicted, too far behind, and a delivery timeout judge a subscription's
	/// delivery, not whether the group exists, so none is a verdict on a fetch: one answered
	/// from a group still arriving over a subscription asks the route again for the rest when
	/// that delivery gives up on it, as when the publisher preempts the stream. Once per group:
	/// the rest then comes from the fetch's own request, whose giving up stands (`judged`), or
	/// lands in the same copy, which answers a second ask without the route.
	/// Nor is too old one on a reader wider than the copy's upstream may have judged it under,
	/// once per group (see [`Self::excuses`]).
	fn undelivered(&self, err: &Error) -> bool {
		let code = StreamError::from(err);
		err.retryable()
			|| copy_failed(&self.copy)
			|| matches!(err, Error::Lagged)
			|| (self.reader.is_none()
				&& !self.judged
				&& matches!(
					code,
					StreamError::Old | StreamError::Evicted | StreamError::TooFarBehind | StreamError::DeliveryTimeout
				)) || (code == StreamError::Old && self.excuses(&self.copy))
	}

	/// Whether a too-old verdict from `copy` is no verdict on the reader: the reader is wider than
	/// the budget `copy`'s upstream may have judged it under, and the group being read is no
	/// answer to the reader's own request already.
	fn excuses(&self, copy: &track::Consumer) -> bool {
		!self.judged && self.outgrows_judging(copy)
	}

	/// Whether the reader is wider than the narrowest budget `copy`'s upstream asked, which a
	/// group it reset or dropped as too old may have been judged under: that verdict settles a
	/// reader only as a stale drop does (see [`track::settles`]), and the route still delivers
	/// the group to a request under the reader's own terms: caching never breaks stream correctness.
	fn outgrows_judging(&self, copy: &track::Consumer) -> bool {
		let Some(judged) = copy.judged_under() else {
			return false;
		};
		let Some(reader) = self.reader.as_ref().and_then(Weak::upgrade) else {
			return false;
		};
		let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		let budget = reader.budget();
		let cap = reader.groups.1;
		let coverage = reader.window().groups().cloned().map(|groups| (groups, cap));
		!track::settles(&budget, &coverage, self.key, &track::Hole::stale(judged))
	}

	/// Whether the route would answer `err`, a failure of the copy being read, with `err`
	/// again: it still serves that copy, as a clean end or conclusion leaves it, and `err`
	/// judged the group rather than its delivery. The reader's other copies go unasked.
	pub(super) fn repeats(&self, err: &Error) -> bool {
		if self.undelivered(err) {
			return false;
		}
		let route = self.route.consumer().read();
		route.generation == self.generation && !matches!(route.phase, Phase::Failed(_))
	}

	/// Poll for the serving route's copy of the group, positioned at frame `index`, once the
	/// copy being read looks past itself for `cause`.
	///
	/// Returns the error that ends the group when nothing can continue it; for
	/// [`Cause::Closed`], why the close stands.
	pub(super) fn poll(&mut self, index: u64, cause: &Cause, waiter: &kio::Waiter) -> Poll<Result<Replacement>> {
		let failed = cause.error();
		self.excusing =
			failed.is_some_and(|err| StreamError::from(err) == StreamError::Old && self.excuses(&self.copy));
		// The copy being read will deliver nothing more of the group.
		let settled = !matches!(cause, Cause::Stalled);
		// Subscribe the reader to a new route from its newest group, which is this one or
		// later, so that route's subscription delivers the rest of it.
		if let Some(reader) = self.reader.as_ref().and_then(Weak::upgrade) {
			let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
			reader.sync(waiter);
		}
		loop {
			let (generation, serving, end, moves, staged) = {
				let route = self.route.consumer().read();
				(
					route.generation,
					route.copy.clone(),
					route.phase.end(),
					route.phase.moves(),
					route.staged.as_ref().map(|(id, _)| *id),
				)
			};
			// Once no front will replace the copy, nothing comes after it.
			let done = !moves;
			// Registered before looking, so a route change from here on wakes the reader, a
			// finished track's too, and so does a stage coming or going, which a short close
			// waits on. Not through the watch: `generation` is the one just read, not
			// `self.generation`.
			let moved = self
				.route
				.consumer()
				.poll(waiter, |route| {
					let restaged = route.staged.as_ref().map(|(id, _)| *id) != staged;
					match route.generation != generation || restaged || !route.phase.moves() {
						true => Poll::Ready(()),
						false => Poll::Pending,
					}
				})
				.is_ready();
			if moved && moves {
				continue;
			}
			if let Some(Err(err)) = &end {
				return Poll::Ready(Err(err.clone()));
			}
			// A failed or Position-cut group continues from any copy still holding frames past
			// `index`, newest first: its name fixes its content. A stall only moves to the
			// serving copy, so two stalled copies never trade the group back and forth.
			if (failed.is_some() || matches!(cause, Cause::Cut))
				&& let Some(replacement) = self.held(index)
			{
				return Poll::Ready(Ok(replacement));
			}
			// A verdict would repeat from the route that gave it.
			if let Some(err) = failed
				&& generation == self.generation
				&& !self.undelivered(err)
			{
				return Poll::Ready(Err(err.clone()));
			}
			// An unroutable copy waits for another route: asking its own again could only replace
			// the withdrawal's cause with a refusal. None comes once the front is done.
			let withdrawn = failed.filter(|err| generation == self.generation && err.unroutable());
			if let Some(err) = withdrawn
				&& done
			{
				return Poll::Ready(Err(err.clone()));
			}
			let serving = match (serving, cause) {
				(Some(serving), _) => serving,
				// Nothing replaced a copy that closed the group, as when its track parks, so its
				// close stands, unless its route failed: then it waits for a route as a failed
				// copy does, unless none will come.
				(None, Cause::Closed) if done || !route_lost(&self.copy) => {
					return Poll::Ready(Err(Error::Stream(StreamError::NotFound)));
				}
				(None, Cause::Cut) if staged.is_none() || done => {
					return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
				}
				// The track restages: a newer group the copy holds still makes this one stale.
				(None, Cause::Cut) => {
					let budget = ready!(self.poll_old(&self.copy, waiter));
					self.stale_under = Some(budget);
					return Poll::Ready(Err(Error::Stream(StreamError::Old)));
				}
				// Nothing serves: a failed copy waits for a route, unless none will come.
				(None, _) => {
					return match (failed, done) {
						(Some(err), true) => Poll::Ready(Err(err.clone())),
						_ => Poll::Pending,
					};
				}
			};
			if generation == self.generation {
				match cause {
					// The copy being read still serves: only a failure or an explicit
					// Position End cut asks it again for the missing suffix.
					Cause::Stalled => return Poll::Pending,
					// Its route failed, or the front stages the copy to replace it, so that one
					// may hold more, unless none will come.
					Cause::Closed if (route_lost(&self.copy) || staged.is_some()) && !done => {
						return Poll::Pending;
					}
					// It serves on with no front to replace it, so its close stands.
					Cause::Closed => return Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
					Cause::Cut | Cause::Failed(_) => {}
				}
			}
			let mut res = self.poll_serving(generation, &serving, index, settled, withdrawn.is_none(), waiter);
			// A delayed Position-cut FIN arriving while the front stages a replacement route
			// still polls the serving route so an already-available suffix does not stall,
			// deferring only a terminal refusal until the staged route splices or withdraws
			// while still applying the reader's expiry budget below.
			if matches!(cause, Cause::Cut) && staged.is_some() && !done && matches!(res, Poll::Ready(Err(_))) {
				res = Poll::Pending;
			}
			// The serving route failed too, or will not fetch the rest while its subscription
			// will not deliver it either, and no front is left to replace it.
			if res.is_pending() && settled && done && (copy_failed(&serving) || self.refused(generation, &serving)) {
				let fallback = match cause {
					Cause::Cut => Error::Stream(StreamError::Evicted),
					_ => Error::Stream(StreamError::NotFound),
				};
				return Poll::Ready(Err(failed.cloned().unwrap_or(fallback)));
			}
			if res.is_pending() {
				let budget = ready!(self.poll_old(&serving, waiter));
				self.stale_under = Some(budget);
				return Poll::Ready(Err(Error::Stream(StreamError::Old)));
			}
			return res;
		}
	}

	/// Poll for the group falling past the reader's budget on `copy`, resolving to the budget
	/// the verdict is named by. Judged within the reader's window, as a moved group is: the
	/// serving copy's subscription starts at the boundary, and newer groups it holds for others
	/// outside the window supersede nothing of the reader's. A group with no reader has no
	/// reader budget, so it waits for the stage to splice in or drop.
	fn poll_old(&self, copy: &track::Consumer, waiter: &kio::Waiter) -> Poll<Duration> {
		let Some(budget) = self.poll_budget(waiter) else {
			return Poll::Pending;
		};
		copy.poll_stale(self.key, budget.at(self.key), self.window(waiter), &self.live, waiter)
	}

	/// The budget the group went stale under while waiting for a copy to continue it.
	pub(super) fn stale_under(&self) -> Option<Duration> {
		self.stale_under
	}

	/// Whether `serving`, the copy of route `generation`, failed or refused the fetch of the
	/// rest, and is the copy that failed or will not deliver the group otherwise, as
	/// [`Self::poll_fetch`] judges a refusal.
	fn refused(&self, generation: u64, serving: &track::Consumer) -> bool {
		matches!(&self.fetch, Some((asked, Fetch::Refused(_))) if *asked == generation)
			&& (generation == self.generation || serving.poll_group(self.key, &kio::Waiter::noop()).is_ready())
	}

	/// The group from the newest of the reader's other copies that still holds it unfailed,
	/// positioned at frame `index`.
	fn held(&self, index: u64) -> Option<Replacement> {
		let reader = self.reader.as_ref()?.upgrade()?;
		let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		reader.copies.iter().rev().find_map(|copy| {
			if copy.generation == self.generation {
				return None;
			}
			let group = copy.track.peek_group(self.key)?;
			lend_head(&self.handoff, self.key, &copy.track, &group);
			let group = group.with_range(index..);
			(group.index() == index && !group.past_cut(index as usize)).then(|| Replacement {
				group,
				generation: copy.generation,
				copy: copy.track.clone(),
				fetched: false,
			})
		})
	}

	/// [`Self::poll`] once a newer route serves, through its copy `serving`, fetching the rest
	/// from it only if it may `ask`. `settled` says the copy being read delivers no more.
	fn poll_serving(
		&mut self,
		generation: u64,
		serving: &track::Consumer,
		index: u64,
		settled: bool,
		ask: bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Replacement>> {
		// A newer copy's subscription delivered it: continue from there. The copy that
		// failed delivered it already, so its subscription will not again.
		let same = generation == self.generation;
		match serving.poll_group(self.key, waiter) {
			Poll::Ready(Ok(Some(group))) if !same && !serving.same_channel(&self.copy) => {
				lend_head(&self.handoff, self.key, serving, &group);
				let group = group.with_range(index..);
				if group.index() == index && !group.past_cut(index as usize) {
					return Poll::Ready(Ok(Replacement {
						group,
						generation,
						copy: serving.clone(),
						fetched: false,
					}));
				}
			}
			// The serving route gave the group up, which ends a reader's group with that
			// route's error however a fetch of the rest would answer. A drop judges that
			// route's subscription, not whether the group exists, so it is no verdict on a
			// fetch, nor on a reader wider than that subscription's budget; nor is one a copy
			// that failed dropped its open groups with, or a failure of the route it came
			// through.
			Poll::Ready(Err(err)) if self.reader.is_some() && !err.retryable() && !copy_failed(serving) => {
				if StreamError::from(&err) != StreamError::Old || !self.excuses(serving) {
					return Poll::Ready(Err(err));
				}
				self.excusing = true;
			}
			_ => {}
		}

		// Finished history may still continue the group above, and so may a fetch already
		// answered. A subscribed group otherwise follows its track's verdict, even while its
		// fetch is unanswered; an independent fetch judges its own outcome.
		let mut verdict = None;
		if self.reader.is_some()
			&& serving.poll_closed(waiter).is_ready()
			&& let Poll::Ready(Err(err)) = serving.poll_complete(&kio::Waiter::noop())
			&& !err.retryable()
		{
			verdict = Some(err);
		}
		match self.poll_fetch(generation, serving, index, settled, ask && verdict.is_none(), waiter) {
			Poll::Ready(Ok(replacement)) => Poll::Ready(Ok(replacement)),
			res => verdict.map_or(res, |err| Poll::Ready(Err(err))),
		}
	}

	/// Ask `serving` for the rest of the group from frame `index`, unless told not to `ask`, and
	/// poll the answer: the group, a refusal that ends a copy that delivers no more (`settled`),
	/// or nothing yet.
	fn poll_fetch(
		&mut self,
		generation: u64,
		serving: &track::Consumer,
		index: u64,
		settled: bool,
		ask: bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Replacement>> {
		// The subscription may still deliver it first.
		if self.fetch.as_ref().is_none_or(|(asked, _)| *asked != generation) {
			if !ask {
				return Poll::Pending;
			}
			let options = group::Fetch {
				frame_start: index,
				..Default::default()
			};
			self.fetch = Some((
				generation,
				Fetch::Pending(Box::new(serving.fetch_group(self.key, options).into_inner())),
			));
		}
		let Some((_, fetch)) = &mut self.fetch else {
			unreachable!("asked above")
		};
		let err = match fetch {
			// That route failed: the next one is asked.
			Fetch::Refused(err) if err.retryable() || copy_failed(serving) => return Poll::Pending,
			Fetch::Refused(err) => err.clone(),
			Fetch::Pending(pending) => match ready!(kio::Task::poll(&mut **pending, waiter)) {
				Ok(group) => {
					lend_head(&self.handoff, self.key, serving, &group);
					let group = group.with_range(index..);
					if group.index() == index {
						return Poll::Ready(Ok(Replacement {
							group,
							generation,
							copy: serving.clone(),
							fetched: true,
						}));
					}
					*fetch = Fetch::Refused(Error::Stream(StreamError::NotFound));
					Error::Stream(StreamError::NotFound)
				}
				// That route is failing too: wait for the next one.
				Err(err) if err.retryable() || copy_failed(serving) => {
					*fetch = Fetch::Refused(err);
					return Poll::Pending;
				}
				Err(err) => {
					*fetch = Fetch::Refused(err.clone());
					err
				}
			},
		};
		// A refusal is a verdict only for a copy that delivers no more, and once the serving
		// subscription will not deliver the group either.
		let same = generation == self.generation;
		if settled && (same || serving.poll_group(self.key, waiter).is_ready()) {
			return Poll::Ready(Err(err));
		}

		Poll::Pending
	}

	/// The budget for a late group: the reader's current one, or none for a fetch, so that
	/// only the publisher's max age applies.
	pub(super) fn poll_budget(&self, waiter: &kio::Waiter) -> Option<Budget> {
		let Some(reader) = &self.reader else {
			return Some(Budget::uniform(Duration::MAX));
		};
		let reader = reader.upgrade()?;
		let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		// A held group or frame may be the only thing being polled. Mirror and watch
		// preferences here too, before judging its budget against the live edge.
		reader.sync(waiter);
		Some(reader.budget())
	}

	/// The groups the reader's ranges resolve to, `None` while a live join waits on a first
	/// group, and its local exclusive cap: what a group moved onto another copy is judged
	/// within, since that copy's own subscription starts at the switch's boundary, and the copy
	/// the group moved off is capped there. `None` once the reader is gone. Registers `waiter`
	/// for a move of the cap; [`Self::poll_budget`] already did for the ranges.
	pub(super) fn window(&self, waiter: &kio::Waiter) -> Option<(Option<Cover>, Option<u64>)> {
		let reader = self.reader.as_ref()?.upgrade()?;
		let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		waiter.register(&mut reader.capped);
		let cap = reader.groups.1;
		Some((reader.window().groups().cloned(), cap))
	}

	/// Commit the replacement only once the caller has acquired its cursor or frame.
	pub(super) fn adopt(&mut self, replacement: &Replacement) {
		if std::mem::take(&mut self.recovering) {
			tracing::debug!(
				broadcast = %self.copy.broadcast().path,
				track = self.copy.name(),
				group = self.key,
				frame = replacement.group.index(),
				read_generation = self.generation,
				adopted_generation = replacement.generation,
				"group read recovered",
			);
		}
		self.generation = replacement.generation;
		self.judged = replacement.fetched || std::mem::take(&mut self.excusing);
		// The generation moved without `wants` seeing it ready, so it judges the new one.
		self.route.reset();
		self.copy = replacement.copy.clone();
		self.handoff = replacement.group.handoff();
		// A later switch must keep this copy subscribed while the recovered group
		// still reads it, just like a group handed out from that copy directly. The newest of
		// the generation is the route's own copy, not a backfill of it.
		self.lease = self.reader.as_ref().and_then(Weak::upgrade).and_then(|reader| {
			let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
			reader
				.copies
				.iter()
				.rfind(|copy| copy.generation == replacement.generation)
				.map(|copy| copy.lease.clone())
		});
		self.fetch = None;
	}
}

/// Why a group read looks past the copy it reads.
pub(super) enum Cause {
	/// The copy stalled while a newer route serves.
	Stalled,
	/// The copy closed the group short of a known end, a FIN without GROUP_END, after the
	/// front replaced it or while it stages a replacement: the route replacing it may hold
	/// more.
	Closed,
	/// The copy was cut short at a Position End cap (lite-07 bare FIN under a mid-group cap):
	/// another retained copy or a fetch from the serving route can supply the remaining suffix.
	Cut,
	/// The copy failed with this error.
	Failed(Error),
}

impl Cause {
	/// The error the copy failed with, if it did.
	pub(super) fn error(&self) -> Option<&Error> {
		match self {
			Self::Failed(err) => Some(err),
			Self::Stalled | Self::Closed | Self::Cut => None,
		}
	}
}

impl std::fmt::Display for Cause {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Stalled => f.write_str("stalled behind a newer route"),
			Self::Closed => f.write_str("closed short after the route moved"),
			Self::Cut => f.write_str("cut short at a Position End cap"),
			Self::Failed(err) => err.fmt(f),
		}
	}
}

/// Lend the head `handoff` holds to `serving`'s copy of group `key`, `group`, when that
/// starts later: the fetch for the rest asks only from the reader's frame.
fn lend_head(handoff: &group::Handoff, key: u64, serving: &track::Consumer, group: &group::Consumer) {
	if group.first_frame() > 0
		&& let Some(head) = handoff.head()
	{
		serving.adopt_head(key, &head);
	}
}

/// A candidate cursor, committed only when the requested read can use it.
pub(super) struct Replacement {
	pub(super) group: group::Consumer,
	pub(super) copy: track::Consumer,
	generation: u64,
	/// Whether the reader's own fetch delivered it.
	fetched: bool,
}

/// A fetch of one group through whichever route serves the logical track.
pub(super) struct Fetching {
	route: Consumer,
	key: u64,
	options: track::FetchOptions,
	logical: kio::Consumer<track::TrackState>,
	/// The fetch in flight, and the copy it went to.
	pending: Option<Asked>,
	/// The generation of a finished track's last copy that failed this fetch, which leaves
	/// it to the copy served after the end.
	left: Option<u64>,
}

/// Which copy a fetch went to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
	/// The serving copy of a route generation.
	Serving(u64),
	/// A staged copy, by stage id: its info is still in flight.
	Staged(u64),
}

struct Asked {
	target: Target,
	fetch: kio::Pending<track::Fetching>,
	/// What a staged copy answered, held until that copy is spliced.
	answer: Option<Result<group::Consumer>>,
}

impl Fetching {
	/// How the staged copy last asked failed the fetch, if it did.
	fn staged_failure(&mut self, waiter: &kio::Waiter) -> Option<Error> {
		let asked = self.pending.as_mut()?;
		if !matches!(asked.target, Target::Staged(_)) {
			return None;
		}
		if asked.answer.is_none()
			&& let Poll::Ready(result) = kio::Task::poll(&mut *asked.fetch, waiter)
		{
			asked.answer = Some(result);
		}
		match &asked.answer {
			Some(Err(err)) => Some(err.clone()),
			_ => None,
		}
	}

	/// Whether the serving copy or the staged one changed since the snapshot of `generation`
	/// and `staged`.
	fn moved(&self, generation: u64, staged: Option<u64>) -> bool {
		let route = self.route.state.read();
		route.generation != generation || route.staged.as_ref().map(|(id, _)| *id) != staged
	}

	/// Poll for the serving copy or the staged one to change, or for no front to be left to
	/// change it.
	fn poll_moved(&self, generation: u64, staged: Option<u64>, waiter: &kio::Waiter) -> Poll<()> {
		match self.route.state.poll(waiter, |route| {
			let moved = route.generation != generation || route.staged.as_ref().map(|(id, _)| *id) != staged;
			match moved || !route.phase.moves() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}) {
			Poll::Pending => Poll::Pending,
			Poll::Ready(_) => Poll::Ready(()),
		}
	}
}

impl kio::Task for Fetching {
	type Output = Result<group::Consumer>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		loop {
			let (generation, serving, staged, spliced) = {
				let route = self.route.state.read();
				(
					route.generation,
					route.answering().map(|(generation, copy)| (generation, copy.clone())),
					route.staged.clone(),
					route.spliced,
				)
			};
			// A finished track's last copy that failed this fetch leaves it to the copy served
			// after the end.
			let serving = match serving {
				Some((last, _)) if last != generation && self.left == Some(last) => {
					self.route.state.read().copy.clone().map(|copy| (generation, copy))
				}
				serving => serving,
			};
			let staged_id = staged.as_ref().map(|(id, _)| *id);
			// A fetch sent to a staged copy carries on once that copy is spliced.
			if let Some(asked) = &mut self.pending
				&& serving.is_some()
				&& let Target::Staged(id) = asked.target
				&& spliced == Some(id)
			{
				asked.target = Target::Serving(generation);
			}
			// The serving copy answers; with none, the copy whose info is in flight is asked
			// at once rather than a round trip later, and judged once it is spliced.
			let (target, copy) = match (serving, staged) {
				(Some((generation, serving)), _) => (Target::Serving(generation), serving),
				(None, Some((id, copy))) if self.route.moves() => (Target::Staged(id), copy),
				(None, _) => {
					if self.route.moves() {
						ready!(self.poll_moved(generation, staged_id, waiter));
						continue;
					}
					// The route moved since the snapshot, as the front left it.
					if self.moved(generation, staged_id) {
						continue;
					}
					// A fetch whose staged copy failed reports that failure once no route
					// follows, as one the serving copy failed does.
					if let Some(err) = self.staged_failure(waiter) {
						return Poll::Ready(Err(err));
					}
					return match self.route.end() {
						Some(Some(Err(err))) => Poll::Ready(Err(err)),
						_ => Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
					};
				}
			};
			// Re-read whenever the route moved past the snapshot, even if no front is left to
			// move it again: the copy served last may answer what the snapshot's cannot.
			if self.poll_moved(generation, staged_id, waiter).is_ready() && self.moved(generation, staged_id) {
				continue;
			}
			if self.pending.as_ref().is_none_or(|asked| asked.target != target) {
				self.pending = Some(Asked {
					target,
					fetch: copy.fetch_range(self.key, self.options.clone()),
					answer: None,
				});
			}
			let asked = self.pending.as_mut().expect("asked above");
			let result = match asked.answer.take() {
				Some(result) => result,
				None => match kio::Task::poll(&mut *asked.fetch, waiter) {
					Poll::Ready(result) => result,
					Poll::Pending => {
						return match self.route.end() {
							Some(Some(Err(err))) => Poll::Ready(Err(err)),
							_ => Poll::Pending,
						};
					}
				},
			};
			// Never handed out before its copy's info passes the front's check.
			let Target::Serving(served) = target else {
				asked.answer = Some(result);
				return match self.route.end() {
					Some(Some(Err(err))) => Poll::Ready(Err(err)),
					_ => Poll::Pending,
				};
			};
			let serving = copy;
			return match result {
				Ok(group) => {
					// The copy may have widened its fill; the caller still reads only its range.
					let group = group
						.with_range(self.options.options.frame_start..)
						.with_end(self.options.end);
					let handoff = group.handoff();
					Poll::Ready(Ok(group.with_recover(Recover {
						key: self.key,
						reader: None,
						route: self.route.watch(),
						generation: served,
						copy: serving.clone(),
						handoff,
						lease: None,
						out: None,
						logical: Some(self.logical.clone()),
						fetch: None,
						recovering: false,
						judged: false,
						excusing: false,
						live: Arc::default(),
						stale_under: None,
					})))
				}
				// A finished track's last copy failed: the copy served after the end is already
				// there, whether or not a front may still replace it.
				Err(err) if (err.retryable() || copy_failed(&serving)) && served != generation => {
					self.left = Some(served);
					continue;
				}
				// The route failed: ask the next one, unless none will come and none came since
				// the snapshot, which a front may have spliced just before concluding. Kept as
				// the answer, since the same copy is never asked twice.
				Err(err)
					if (err.retryable() || copy_failed(&serving))
						&& (self.route.moves() || self.moved(generation, staged_id)) =>
				{
					if let Some(asked) = &mut self.pending {
						asked.answer = Some(Err(err));
					}
					ready!(self.poll_moved(generation, staged_id, waiter));
					continue;
				}
				Err(err) => Poll::Ready(Err(err)),
			};
		}
	}
}

/// Whether the window's groups `new` take in a key of `span` that `old` left out, or came or
/// went as the window settled or unsettled.
fn widens(old: Option<&Cover>, new: Option<&Cover>, span: &std::ops::Range<u64>) -> bool {
	match (old, new) {
		(Some(old), Some(new)) => span
			.end
			.checked_sub(1)
			.is_some_and(|last| last >= span.start && !new.gained(old, span.start, last).is_empty()),
		(None, None) => false,
		_ => true,
	}
}

/// A window over the reader's ranges, each under its key, a live join already placed there.
fn mirrored_window(reader: &Mirrored) -> Window {
	let ranges = reader.ranges.iter().map(|(key, range)| (*key, *range));
	let joining = |key| reader.joining.get(&key).copied().unwrap_or_default();
	Window::keyed_since(ranges, joining, None, &Unheld)
}

#[cfg(test)]
mod test;
