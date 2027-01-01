use super::super::record::Gap;
use super::*;

/// One reader's subscription to a logical track; see the module docs.
pub(in super::super) struct Subscriber {
	/// Shared with the groups it hands out, so one stuck on a dead route can follow the
	/// reader onto the next route without the reader polling for groups.
	pub(super) reader: Arc<ReaderLock>,
	pub(super) subscription: track::Preferences,
	/// The group read that last parked, answered again without the walk until something it
	/// parked on fires, once it first parks; see [`super::super::idle`].
	pub(super) idle: Option<Box<Idle<Walk>>>,
}

/// A fill can keep landing groups below the chosen one. Retry a race inline, then yield
/// through the idle gate so the next poll walks the copies again even without another arrival.
pub(super) fn retry<T>(waiter: &kio::Waiter, mut poll: impl FnMut() -> Option<Poll<T>>) -> Poll<T> {
	poll().or_else(poll).unwrap_or_else(|| {
		waiter.waker().wake_by_ref();
		Poll::Pending
	})
}

impl Subscriber {
	/// Rejudge the logical record's stale reports against the current clamped front budget.
	pub(in super::super) fn rejudge(&mut self, record: &mut Record, withdrawn: Option<&mut RangeSet<u64>>) {
		let reopened = self.reader().rejudge(record, withdrawn.is_some());
		if let Some(withdrawn) = withdrawn {
			for range in reopened.iter() {
				withdrawn.insert(range.clone());
			}
		}
	}

	pub(in super::super) fn follow(&self, frontier: Option<&Arc<stats::Frontier>>) {
		let mut reader = self.reader();
		reader.frontier = frontier.map(Arc::downgrade).unwrap_or_default();
		if reader.route.serving().is_some() {
			reader.follow(frontier);
		} else if let Some(frontier) = frontier {
			frontier.follow(None);
		}
	}

	pub(super) fn reader(&self) -> MutexGuard<'_, Reader> {
		self.reader.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The reader's preferences channel, shared with its [`track::Control`].
	pub(in super::super) fn subscription(&self) -> &track::Preferences {
		&self.subscription
	}

	/// A handle that mirrors the reader's preferences into its copies; see [`Mirror`].
	pub(in super::super) fn mirror(&self) -> Mirror {
		Mirror(Arc::downgrade(&self.reader))
	}
}

/// Mirrors a reader's changed preferences into its copies at once, so the change reaches
/// their sources without waiting for the reader's next poll: a reader that demotes a track
/// it has stopped reading would otherwise keep its old priority upstream.
#[derive(Clone)]
pub(in super::super) struct Mirror(pub(super) Weak<ReaderLock>);

impl Mirror {
	pub(in super::super) fn sync(&self) {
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
	pub(in super::super) fn poll_peek_group(
		&mut self,
		scan: &mut track::Scan,
		parks: bool,
		record: &mut Record,
		withdrawn: Option<&mut RangeSet<u64>>,
		waiter: &kio::Waiter,
	) -> Poll<std::result::Result<Option<Candidate>, Failure>> {
		let ordered = scan.ordered();
		let walk = Walk::new(ordered);
		if self.parked(walk, waiter) {
			return Poll::Pending;
		}
		let mut idle = Idle::start(&mut self.idle, waiter);
		let polled = idle.with_waiter(|waiter| {
			let mut reader = self.reader();
			// Registered before looking, so a route change from here on wakes the read,
			// even on a path that parks without looking at the route.
			reader.route.register(waiter);
			// Rejudge before polling copies so a widened budget untells copies before their
			// cursor's `Cursor::rejudge` consumes stale miss verdicts.
			let reopened = reader.rejudge(record, withdrawn.is_some());
			if let Some(withdrawn) = withdrawn {
				for range in reopened.iter() {
					withdrawn.insert(range.clone());
				}
			}
			let polled = retry(waiter, || reader.poll_first(scan, parks, record, waiter));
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
				record.skipped.forget(0..end);
				record.delivered.pass_below(end);
			}
			polled
		});
		idle.finish(&mut self.idle, walk, polled.is_pending());
		polled
	}

	/// Whether a group read in `walk` order would park again at once; see
	/// [`Self::poll_peek_group`].
	pub(in super::super) fn parked(&self, walk: Walk, waiter: &kio::Waiter) -> bool {
		Idle::parked(&self.idle, walk, waiter)
	}

	/// Forget the parked group read: what the reader handed out changed, which nothing
	/// notifies.
	pub(in super::super) fn disarm(&mut self) {
		Idle::disarm(&mut self.idle);
	}

	/// An ordered read told `keys` as a gap: a copy whose own publisher still owes them stops
	/// holding the read on them; see [`track::Subscriber::settle_own`].
	pub(in super::super) fn settle_own(&mut self, keys: std::ops::Range<u64>) {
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
	pub(in super::super) fn skipped_in(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		self.reader().skipped_in(groups, waiter)
	}

	/// Ask the serving copy's fills for `unproven`, kept-out keys a containing front's reader
	/// owes, as that reader asks a plain copy; see [`track::Subscriber::ask_unproven`]. Returns
	/// what those fills gave up, so a key this front's route cannot fill ends the outer read too.
	pub(in super::super) fn ask_unproven(&self, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let mut reader = self.reader();
		let groups = reader.groups;
		match reader.copies.last_mut().map(|copy| copy.poll_ready(groups, waiter)) {
			Some(Poll::Ready(Ok(sub))) => sub.ask_unproven(unproven, waiter),
			_ => RangeSet::new(),
		}
	}

	/// Whether this reader accounts for every key of `gaps`, which none of the readers that
	/// handed out `taken` did, the first of which is its own; see [`Reader::accounts`].
	pub(in super::super) fn accounts(
		&mut self,
		taken: &[&Delivered],
		gaps: &[std::ops::Range<u64>],
		waiter: &kio::Waiter,
	) -> bool {
		let mut reader = self.reader();
		!reader.let_go(taken[0], waiter) && reader.accounts(taken, gaps, waiter)
	}

	/// Hand out the group a [`Self::poll_peek_group`] reserved.
	pub(in super::super) fn take(&mut self, candidate: Candidate) -> Result<group::Consumer> {
		self.disarm();
		self.reader().take(candidate)
	}

	/// [`Self::take`] for an unordered read, folding `logical_delivered` under the same track
	/// lock as the serving copy's record when only one copy is active.
	pub(in super::super) fn take_unordered(
		&mut self,
		candidate: Candidate,
		logical_delivered: &mut Delivered,
	) -> Result<group::Consumer> {
		self.disarm();
		let (group, folded) = self.reader().take_unordered(candidate, logical_delivered)?;
		if !folded {
			logical_delivered.insert(group.start);
			self.forget_past_budget(logical_delivered);
		}
		Ok(group)
	}

	/// One past the newest group handed out, 0 before any.
	pub(in super::super) fn next_key(&self) -> u64 {
		self.reader().newest.map_or(0, |newest| newest.saturating_add(1))
	}

	/// The keys that landed on any copy since the last call, below `below`; see
	/// [`track::Subscriber::note_late`].
	pub(in super::super) fn late(&mut self, below: u64) -> Vec<u64> {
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

	/// Skip a reservation the containing front judged stale, on the copy that offered it.
	pub(in super::super) fn skip_stale(&mut self, candidate: Candidate, record: &mut Record) {
		self.disarm();
		let mut reader = self.reader();
		let (_, sub) = candidate.subscriber(&mut reader);
		sub.skip_stale(candidate.reserved);
		sub.record_mut().skipped.forward(&mut record.skipped, &record.delivered);
	}

	/// Park `waiter` on the group `candidate` reserved going stale, as its copy judges it.
	pub(in super::super) fn watch_stale(&self, candidate: &Candidate, waiter: &kio::Waiter) {
		let mut reader = self.reader();
		let (_, sub) = candidate.subscriber(&mut reader);
		sub.watch_stale(&candidate.reserved, waiter);
	}

	/// [`track::Subscriber::take_arrivals`] on every copy that answered.
	#[cfg(feature = "async")]
	pub(in super::super) fn take_arrivals(&mut self, waiter: &kio::Waiter) -> bool {
		let mut arrived = false;
		for copy in &mut self.reader().copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				arrived |= sub.take_arrivals(waiter);
			}
		}
		if arrived {
			self.disarm();
		}
		arrived
	}

	/// Whether any copy holds group `key` unread.
	#[cfg(all(test, feature = "async"))]
	pub(in super::super) fn is_unread(&self, key: u64) -> bool {
		self.reader().copies.iter().any(|copy| match &copy.sub {
			Sub::Ready(sub) => sub.is_unread(key),
			Sub::Pending(_) => false,
		})
	}

	/// Where group `key` ranks now: see [`track::Subscriber::rank`].
	#[cfg(feature = "async")]
	pub(in super::super) fn rank(
		&self,
		key: u64,
		ranking: Option<&track::Ranking>,
		waiter: &kio::Waiter,
	) -> Option<track::Rank> {
		let mut reader = self.reader();
		reader.window();
		let window = ranking.map_or(&reader.window, |ranking| ranking.window);
		let serving = reader.serving();
		let holds = |copy: &&Copy| copy.track.peek_group(key).is_some();
		// A copy never hands out a group past its cap, though its track may hold it.
		let reaches = |copy: &&Copy| copy.end().is_none_or(|end| key < end);
		// A copy without it cannot tell how far it aged, so it judges only a group none holds.
		let evicted = !reader.copies.iter().filter(reaches).any(|copy| holds(&copy));
		(reader.copies.iter().filter(reaches))
			.filter(|copy| evicted || holds(copy))
			.filter_map(|copy| match &copy.sub {
				Sub::Ready(sub) => {
					let mut aged = ranking.map_or_else(Vec::new, |ranking| ranking.aged.clone());
					aged.extend(copy.aged(key, window, &serving, waiter).map(|policy| (key, policy)));
					sub.rank(key, Some(&track::Ranking { window, aged }), waiter)
				}
				Sub::Pending(_) => None,
			})
			.max()
	}

	/// Whether any copy folded `key` into its record's floor, where giving it back cannot untell it.
	#[cfg(all(test, feature = "async"))]
	pub(super) fn copy_folded(&self, key: u64) -> bool {
		self.reader().copies.iter().any(|copy| match &copy.sub {
			Sub::Ready(sub) => sub.record().folded(key),
			_ => false,
		})
	}

	/// Keep group `key` out of every copy's fold too, since a copy that handed it out settled
	/// it in its own record; see [`track::Subscriber::hold`].
	#[cfg(feature = "async")]
	pub(in super::super) fn hold(&mut self, key: Option<u64>) {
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
	pub(in super::super) fn give_back(&mut self, key: u64) {
		for copy in &mut self.reader().copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.give_back(key);
				sub.untell(key..key + 1);
			}
		}
		self.disarm();
	}

	/// Take back what every copy settled in `run`; see [`track::Subscriber::take_back`].
	pub(in super::super) fn take_back(&mut self, run: std::ops::Range<u64>) {
		{
			let mut reader = self.reader();
			reader.remove_drop(run.clone());
			for copy in &mut reader.copies {
				if let Sub::Ready(sub) = &mut copy.sub {
					sub.take_back(run.clone());
				}
				copy.reopen();
			}
		}
		self.disarm();
	}

	/// Forget the gaps in `delivered` below each group past the reader's budget, as
	/// [`Self::forget_past`] does; see [`track::Subscriber::forget_past_budget`].
	pub(in super::super) fn forget_past_budget(&self, delivered: &mut Delivered) {
		let mut reader = self.reader();
		let budget = reader.budget();
		Self::forget_past_locked(&mut reader, delivered, budget, None);
	}

	/// Forget the gaps in `delivered` below each group past the budget of `terms`, an outer
	/// reader's whose `delivered` this is, judged on the newest copy that answered, but never
	/// past a group a replaced copy the reader still reads, or would under a wider budget, holds
	/// unread: as one cursor keeps what it owes, since a late group there may be fresh by its
	/// own successor on that copy. Nor past `keep`, an outer reader's own such group.
	pub(in super::super) fn forget_past(
		&self,
		delivered: &mut Delivered,
		terms: track::FoldTerms<'_>,
		keep: Option<u64>,
	) {
		let mut reader = self.reader();
		let Some(newest) = (reader.copies.iter()).rposition(|copy| matches!(copy.sub, Sub::Ready(_))) else {
			return;
		};
		let mut kept = keep;
		for index in 0..newest {
			if (reader.reads(&reader.copies[index], Duration::MAX, delivered, &kio::Waiter::noop())).is_none() {
				continue;
			}
			let owed = match &mut reader.copies[index].sub {
				Sub::Ready(sub) => sub.lowest_owed(delivered.floor(), delivered),
				Sub::Pending(_) => None,
			};
			let has_successor = owed.is_some_and(|owed| match &reader.copies[index].sub {
				Sub::Ready(sub) => sub.has_successor(owed, reader.copies[index].end()),
				Sub::Pending(_) => false,
			});
			if let Some(owed) = owed
				&& (has_successor
					|| !reader.copies.get(newest).is_some_and(|copy| {
						copy.track.max_age_bound().is_some()
							&& copy
								.track
								.poll_stale(owed, Duration::MAX, None, &kio::Waiter::noop())
								.is_ready()
					})) {
				kept = Some(kept.map_or(owed, |kept| kept.min(owed)));
			}
		}
		if let Sub::Ready(newest) = &reader.copies[newest].sub {
			newest.forget_past_budget(delivered, terms, kept);
		}
	}

	fn forget_past_locked(
		reader: &mut Reader,
		delivered: &mut Delivered,
		budget: crate::model::subscription::Budget,
		keep: Option<u64>,
	) {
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
			let owed = match &mut reader.copies[index].sub {
				Sub::Ready(sub) => sub.lowest_owed(delivered.floor(), delivered),
				Sub::Pending(_) => None,
			};
			let has_successor = owed.is_some_and(|owed| match &reader.copies[index].sub {
				Sub::Ready(sub) => sub.has_successor(owed, reader.copies[index].end()),
				Sub::Pending(_) => false,
			});
			if let Some(owed) = owed
				&& (has_successor
					|| !reader.copies.get(newest).is_some_and(|copy| {
						copy.track.max_age_bound().is_some()
							&& copy
								.track
								.poll_stale(owed, Duration::MAX, None, &kio::Waiter::noop())
								.is_ready()
					})) {
				kept = Some(kept.map_or(owed, |kept| kept.min(owed)));
			}
		}
		let terms = track::FoldTerms {
			budget,
			ranges: reader.window.groups(),
			missable: reader.window.missable_groups(),
			named: reader.window.named(),
		};
		if let Sub::Ready(newest) = &reader.copies[newest].sub {
			newest.forget_past_budget(delivered, terms, kept);
		}
	}

	/// Peek a cached group by key from any active copy without advancing the subscription.
	#[cfg(feature = "async")]
	pub(in super::super) fn peek_group(&self, key: u64) -> Option<group::Consumer> {
		let reader = self.reader();
		reader.copies.iter().rev().find_map(|copy| copy.track.peek_group(key))
	}

	/// Poll for the track's declared exclusive end.
	pub(in super::super) fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		self.reader().poll_finished(waiter)
	}

	/// The lowest group at or above `from` any copy's arrival read holds unread; see
	/// [`track::Subscriber::lowest_unread`]. Of the copies holding it, the one serving the
	/// most of it, so which copy holds a group never decides whether it can be served: one
	/// that can fetch its head serves any frame, and below its first frame a copy that can't
	/// fetches nothing, so the lowest first frame serves the rest.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn lowest_unread(&self, from: u64) -> Option<group::Consumer> {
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
	pub(in super::super) fn lowest_owed(&self, from: u64, delivered: &Delivered) -> Option<u64> {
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
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn poll_start(&mut self, fills: bool, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let mut reader = self.reader();
		let sub = ready!(reader.poll_serving(waiter));
		match sub {
			Some(sub) => sub.poll_start_from(fills, waiter),
			None => Poll::Ready(None),
		}
	}

	/// The lowest group the reader's ranges name; see [`track::Subscriber::floor`].
	pub(in super::super) fn floor(&self) -> Option<u64> {
		self.reader().window().start()
	}

	/// Whether the serving copy places ranges as its publisher would; see
	/// [`track::Subscriber::places_as_upstream`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn knows_edge(&mut self, waiter: &kio::Waiter) -> bool {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.knows_edge(waiter),
			_ => false,
		}
	}

	/// Whether the serving copy's largest is the track's own; see
	/// [`track::Subscriber::vouches_edge`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn vouches_edge(&mut self, waiter: &kio::Waiter) -> bool {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.vouches_edge(waiter),
			_ => false,
		}
	}

	pub(in super::super) fn places_as_upstream(&mut self, waiter: &kio::Waiter) -> bool {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.places_as_upstream(waiter),
			_ => false,
		}
	}

	/// Whether the copy serving the reader is the track's own publisher's; see
	/// [`track::Subscriber::reads_source`].
	pub(in super::super) fn reads_source(&mut self, waiter: &kio::Waiter) -> bool {
		let mut reader = self.reader();
		match reader.poll_serving(waiter) {
			Poll::Ready(Some(sub)) => sub.reads_source(waiter),
			_ => false,
		}
	}

	/// Where the source starts a range on the copy serving the reader; see
	/// [`track::Subscriber::source_start`].
	pub(in super::super) fn source_start(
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

	/// Range placements to check since the last call, or all after a rebuild.
	/// Only the owner (a publisher or the parent reader of a copy) drains these IDs.
	pub(in super::super) fn take_changes(&mut self) -> Option<BTreeSet<u64>> {
		let mut reader = self.reader();
		reader.window();
		reader.window.take_changes()
	}

	/// The reader's ranges keyed in `keys` resolved; see [`track::Subscriber::resolved_keys`].
	pub(in super::super) fn resolved_keys(&self, keys: impl IntoIterator<Item = u64>) -> Vec<Option<Resolved>> {
		let mut reader = self.reader();
		let window = reader.window();
		keys.into_iter().map(|key| window.resolved_key(key)).collect()
	}

	/// Whether a group in `groups` may still land on a copy the reader keeps, past where that
	/// copy starts and under its cap; see [`track::Subscriber::may_land`].
	pub(in super::super) fn may_land(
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

	/// Settle the reader once for the entire batch, using the original join bounds.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn coverage(
		&self,
		ids: impl Iterator<Item = u64>,
		visit: impl FnMut(u64, Option<std::ops::RangeInclusive<u64>>, bool),
	) -> u64 {
		let mut reader = self.reader();
		reader.window();
		let reader = &*reader;
		reader
			.window
			.coverage(ids, |id| reader.mirrored.ranges().get(&id), visit);
		reader.window.revision()
	}

	/// The reader's window's revision once settled; see [`track::Subscriber::placements`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn placements(&self) -> u64 {
		self.reader().window().revision()
	}

	/// Whether an ordered read of a copy the reader keeps still waits for a group in `groups`,
	/// past where that copy starts and under its cap, or this read parked before handing one out;
	/// see [`track::Subscriber::owes`].
	pub(in super::super) fn owes(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> bool {
		let reader = self.reader();
		if reader.withheld.is_some_and(|withheld| groups.contains(&withheld)) {
			return true;
		}
		reader.copies.iter().any(|copy| {
			let groups = copy.start(groups.start)..groups.end.min(copy.end().unwrap_or(u64::MAX));
			!groups.is_empty()
				&& match &copy.sub {
					Sub::Pending(pending) => !matches!(pending.info().poll_ok(waiter), Poll::Ready(Err(_))),
					Sub::Ready(sub) => sub.owes(groups, waiter),
				}
		})
	}

	/// Reopen every gate on the path to a group cached after its copy parked.
	pub(in super::super) fn reopen_cached(&mut self, groups: &RangeSet<u64>) -> bool {
		let landed = self.reader().copies.iter_mut().any(|copy| match &mut copy.sub {
			Sub::Ready(sub) => sub.reopen_cached(groups),
			Sub::Pending(_) => false,
		});
		if landed {
			self.disarm();
		}
		landed
	}

	/// The reader's ranges keyed in `keys` while their time starts wait; see
	/// [`track::Subscriber::waiting_keys`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn waiting_keys(
		&self,
		keys: impl IntoIterator<Item = u64>,
	) -> Vec<Option<(u64, Option<u64>)>> {
		let mut reader = self.reader();
		reader.window();
		let reader = &mut *reader;
		// Only the serving copy places one: the reader's own window holds no groups. Its
		// subscription keys each range as the reader does.
		let indices: Vec<Option<u64>> = keys
			.into_iter()
			.map(|key| match reader.window.resolved_key(key) {
				Some(_) => None,
				None => reader.mirrored.ranges().contains_key(&key).then_some(key),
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
	pub(in super::super) fn next_in_range(&self, from: u64) -> Option<u64> {
		let mut reader = self.reader();
		reader.window();
		track::first_open(reader.window.runs(from), |key| reader.hole_end(key, true))
	}

	/// Whether every group of `run` was declared skipped, by any copy of the track; see
	/// [`track::Subscriber::is_skipped`].
	pub(in super::super) fn is_skipped(&self, run: impl Iterator<Item = std::ops::RangeInclusive<u64>>) -> bool {
		let reader = self.reader();
		track::first_open(run, |key| reader.hole_end(key, false)).is_none()
	}

	/// Where a run of starts up to `end` ends with the span the serving copy knows it reaches
	/// into; see [`track::Subscriber::span_end`].
	pub(in super::super) fn span_end(&self, end: u64) -> u64 {
		let serving = self.reader().copies.last().map(|copy| copy.track.clone());
		serving.map_or(end, |serving| serving.span_end(end))
	}

	/// The span of the whole group the serving copy holds around `key`, registering `waiter` on an
	/// open candidate's outcome; see [`track::Subscriber::poll_whole_around`].
	pub(in super::super) fn poll_whole_around(&self, key: u64, waiter: &kio::Waiter) -> Option<std::ops::Range<u64>> {
		let serving = self.reader().copies.last().map(|copy| copy.track.clone());
		serving.and_then(|serving| serving.poll_whole_around(key, waiter))
	}

	/// A nested front judges expiry on its serving copy.
	pub(in super::super) fn has_successor(&self, key: u64, cap: Option<u64>) -> bool {
		self.reader()
			.copies
			.last()
			.is_some_and(|copy| matches!(&copy.sub, Sub::Ready(sub) if sub.has_successor(key, cap)))
	}

	/// See [`track::Subscriber::newest_below`].
	#[cfg(feature = "async")]
	pub(in super::super) fn newest_below(&self, cap: Option<u64>) -> Option<u64> {
		match &self.reader().copies.last()?.sub {
			Sub::Ready(sub) => sub.newest_below(cap),
			Sub::Pending(_) => None,
		}
	}

	/// The freshness bound the serving copy holds its readers to; see
	/// [`track::Subscriber::max_age_bound`].
	pub(in super::super) fn max_age_bound(&self) -> Option<std::time::Duration> {
		let serving = self.reader().copies.last().map(|copy| copy.track.clone());
		serving.and_then(|serving| serving.max_age_bound())
	}

	/// The local cache ceiling the serving copy judges by; see [`track::Subscriber::ceiling`].
	#[cfg(feature = "async")]
	pub(in super::super) fn ceiling(&self) -> Option<std::time::Duration> {
		let serving = self.reader().copies.last().map(|copy| copy.track.clone());
		serving.and_then(|serving| serving.ceiling())
	}

	/// The parts of `run` the serving copy still holds as a received stale run; see
	/// [`track::Subscriber::stale_held`].
	pub(in super::super) fn stale_held(&self, run: std::ops::Range<u64>) -> RangeSet<u64> {
		let reader = self.reader();
		let Some(copy) = reader
			.copies
			.last()
			.filter(|copy| Some(copy.generation) == reader.generation)
		else {
			return RangeSet::new();
		};
		match &copy.sub {
			Sub::Ready(sub) => sub.stale_held(run),
			Sub::Pending(..) => RangeSet::new(),
		}
	}

	/// Bumped whenever [`Self::stale_held`] may have changed, including across inner route switches;
	/// see [`track::Subscriber::stale_revision`].
	pub(in super::super) fn stale_revision(&self) -> u64 {
		let reader = self.reader();
		let generation = reader.generation.unwrap_or(0);
		let rev = reader
			.copies
			.last()
			.filter(|copy| Some(copy.generation) == reader.generation)
			.map_or(0, |copy| match &copy.sub {
				Sub::Ready(sub) => sub.stale_revision(),
				Sub::Pending(..) => 0,
			});
		generation.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ rev
	}

	/// When the latest group any copy caches at `keys` landed: a group a replaced copy
	/// delivered landed all the same.
	pub(in super::super) fn landed(&self, keys: std::ops::Range<u64>) -> Option<crate::clock::Instant> {
		let copies: Vec<_> = self.reader().copies.iter().map(|copy| copy.track.clone()).collect();
		copies.iter().filter_map(|track| track.landed(keys.clone())).max()
	}

	/// The first key any copy caches past `key`: the same key is the same group on every copy,
	/// so it bounds group `key` whichever copy holds it.
	pub(in super::super) fn key_after(&self, key: u64) -> Option<u64> {
		let copies: Vec<_> = self.reader().copies.iter().map(|copy| copy.track.clone()).collect();
		copies.iter().filter_map(|track| track.key_after(key)).min()
	}

	/// Why a copy still serving the reader refuses its ranges, which every read fails with until
	/// they change; see [`track::Subscriber::refused`].
	pub(in super::super) fn refused(&self) -> Option<Error> {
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
	pub(in super::super) fn runs(&self, from: u64) -> Vec<std::ops::RangeInclusive<u64>> {
		self.reader().window().runs(from).collect()
	}

	/// Read the reader's own window, synced, as [`Self::runs`] does.
	pub(in super::super) fn with_window<R>(&self, read: impl FnOnce(&Window) -> R) -> R {
		read(self.reader().window())
	}

	/// Whether `accounted` holds every group the reader's bounded ranges name from `from`
	/// up to `cap`; see [`track::Subscriber::covered`].
	pub(in super::super) fn covered(&self, from: u64, cap: Option<u64>, accounted: &impl Accounted) -> bool {
		let mut reader = self.reader();
		reader.window();
		reader.window.covered_by(from, cap, accounted)
	}

	/// Poll for keys the serving copy gave up that no copy may still deliver; see
	/// [`track::Subscriber::poll_drop`]. `record` is the logical reader's, read in key order
	/// when `key_order` (see [`Reader::next_drop`]).
	pub(in super::super) fn poll_drop(
		&mut self,
		record: &mut Record,
		key_order: bool,
		probe: bool,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		let mut reader = self.reader();
		reader.poll_drop(record, key_order, probe, waiter)
	}

	/// The lowest group this reader knows the track to have; see [`Reader::learn_first`].
	pub(in super::super) fn first_arrived(&self) -> Option<u64> {
		self.reader().learn_first()
	}

	/// The keys below `below` a fill of the serving route refused; see
	/// [`track::Subscriber::refused_below`].
	pub(in super::super) fn refused_below(&self, below: u64) -> Vec<std::ops::Range<u64>> {
		let reader = self.reader();
		(reader
			.copies
			.iter()
			.filter(|copy| Some(copy.generation) == reader.generation))
		.filter_map(|copy| match &copy.sub {
			Sub::Ready(sub) => Some(sub.refused_below(below)),
			Sub::Pending(_) => None,
		})
		.flatten()
		.collect()
	}

	/// The groups this reader is owed that no copy brings back; see
	/// [`track::Subscriber::unrecovered`].
	pub(in super::super) fn unrecovered(&self) -> track::Failed {
		self.reader().unrecovered()
	}

	/// Take the serving copy's queued runs below `below`; see [`Reader::take_drops_below`].
	pub(in super::super) fn take_drops_below(
		&mut self,
		below: u64,
		delivered: &Delivered,
	) -> Vec<(std::ops::Range<u64>, track::Hole)> {
		self.reader().take_drops_below(below, delivered)
	}

	/// Poll for a skip any copy of the track declared that `record` has yet to report; see
	/// [`Reader::poll_skip`].
	pub(in super::super) fn poll_skip(
		&mut self,
		record: &mut Record,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		self.reader().poll_skip(record, waiter)
	}

	/// Whether a live join is still waiting on its first group with no placed ranges yet.
	pub(in super::super) fn is_unplaced_live(&self) -> bool {
		let reader = self.reader();
		reader.window.is_pending() && reader.window.held().is_empty()
	}

	/// Poll the opt-in skip-run cursor for [`track::Ordered::poll_next_skip`].
	pub(in super::super) fn poll_next_skip(
		&mut self,
		skips: &mut track::SkipCursor,
		logical_closed: bool,
		waiter: &kio::Waiter,
	) -> Poll<Option<std::ops::Range<u64>>> {
		self.reader().poll_next_skip(skips, logical_closed, waiter)
	}

	/// Drive time-anchor lookups and register placement wakeups through this front; see
	/// [`Reader::poll_place_anchors`].
	pub(in super::super) fn poll_place_anchors(&mut self, waiter: &kio::Waiter) {
		self.reader().poll_place_anchors(waiter);
	}

	/// The first drop of `run` that settles the reader and no copy may still deliver; see
	/// [`track::Subscriber::next_settled_drop`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn next_settled_drop(
		&self,
		run: std::ops::Range<u64>,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) -> Poll<Option<(std::ops::Range<u64>, track::Hole)>> {
		self.reader().next_settled_drop(run, delivered, waiter)
	}

	/// Forget every copy's report of `range`; see [`track::Subscriber::untell`].
	pub(in super::super) fn untell(&mut self, range: std::ops::Range<u64>) {
		self.reader().untell(range)
	}

	/// Rescan drops on every copy; see [`track::Subscriber::rescan_drops`].
	pub(in super::super) fn rescan_drops(&mut self) {
		self.reader().rescan_drops()
	}
}

impl Reader {
	/// Set each of `gaps` to what the copies say of it. Any of them may hold it, but only the
	/// serving one accounts for it, from where it starts: what another gave up, or one whose route
	/// failed, is that route's own verdict.
	fn look_up_gaps(&self, gaps: &mut [(std::ops::Range<u64>, Gap)]) {
		for (gap, is) in gaps.iter_mut() {
			let skipped = self.route.skips.hole_end(gap.start).is_some_and(|end| gap.end <= end);
			*is = match skipped || self.drops.overlaps(gap) {
				true => Gap::Held,
				false => Gap::Open,
			};
		}
		for copy in &self.copies {
			let Sub::Ready(sub) = &copy.sub else { continue };
			let mut said = gaps.to_vec();
			sub.look_up_gaps(&mut said);
			let accounts = Some(copy.generation) == self.generation && !sub.route_failed();
			let start = copy.start(self.groups.0);
			for ((gap, is), (_, said)) in gaps.iter_mut().zip(said) {
				if said == Gap::Held || (said == Gap::Given && *is == Gap::Open && accounts && start <= gap.start) {
					*is = said;
				}
			}
		}
	}
}

impl super::super::record::SkipLookup for Reader {
	fn with_skips(&self, f: &mut dyn FnMut(super::super::record::SkipEnd<'_>)) {
		if let Some(copy) = self.copies.last() {
			copy.track.with_skips(f);
		}
	}
}

impl Subscriber {
	/// Settle `record` under a single lock of the resume reader, borrowing its settled
	/// range cover without cloning. `reports` says whether the reader polls drops.
	pub(in super::super) fn settle_record(
		&mut self,
		handed: Option<u64>,
		held: Option<u64>,
		reports: bool,
		record: &mut super::super::record::Record,
		account: impl FnOnce() -> Arc<super::super::cache::Track>,
	) {
		let mut guard = self.reader();
		// Before the record reopens what a placed range now owes on its own, which no copy hears of.
		let reopened = guard.reopen_folded(&mut record.delivered);
		let _ = guard.window();
		let from = guard.window.start().map_or(0, |start| start.max(guard.groups.0));
		let ranges = guard
			.window
			.is_settled()
			.then(|| guard.window.groups().map(std::borrow::Cow::Borrowed))
			.flatten();
		let placed = (!(guard.window.is_pending() && guard.window.held().is_empty())).then(|| guard.window.held());
		// Nothing beside the logical record is given up, so whether it reports matters not.
		let standing = super::super::record::Standing {
			from,
			handed,
			held,
			ranges,
			reports: false,
		};
		let skips: Option<&dyn super::super::record::SkipLookup> = Some(&*guard);
		record.settle_with(account, &mut (), standing, skips);
		if record.crowded() {
			let mut gaps = record.gaps();
			guard.look_up_gaps(&mut gaps);
			record.judge_gaps(gaps, reports, placed);
		}
		// A copy's own record may hold gaps another route's groups fill in this one.
		let exceeded = |copy: &Copy| matches!(&copy.sub, Sub::Ready(sub) if sub.exceeded().is_some());
		if guard.copies.iter().any(exceeded) {
			record.exceed();
		}
		drop(guard);
		// The group read parked before the copies took anything back walks them again.
		if reopened {
			Idle::reopen(&mut self.idle);
		}
	}

	/// Set each of `gaps` to what the copies say of it; see [`track::Subscriber::look_up_gaps`].
	pub(in super::super) fn look_up_gaps(&self, gaps: &mut [(std::ops::Range<u64>, Gap)]) {
		self.reader().look_up_gaps(gaps)
	}

	/// Assign the local read floor and exclusive cap; see [`track::Subscriber::with_range`].
	/// `delivered` says which groups a lowered floor newly owes.
	pub(in super::super) fn set_range(&mut self, start: u64, end: Option<u64>, delivered: &Delivered) {
		// A moved range notifies nothing a parked read waits on.
		self.disarm();
		self.reader().set_range(start, end, delivered)
	}

	/// See [`track::Subscriber::joined`].
	pub(in super::super) fn live_from(&self) -> track::Joined {
		let mut reader = self.reader();
		reader.learn_joined();
		(reader.mirrored.joined).map_or(track::Joined::Never, track::Joined::At)
	}

	/// See [`track::Subscriber::set_joined`].
	pub(in super::super) fn set_joined(&mut self, joined: u64) {
		let mut reader = self.reader();
		reader.mirrored.joined = Some(joined);
		for copy in &mut reader.copies {
			copy.set_joined(joined);
		}
	}

	/// See [`track::Subscriber::keeps`].
	pub(in super::super) fn keeps(&self, key: u64) -> bool {
		self.reader()
			.copies
			.iter()
			.any(|copy| matches!(&copy.sub, Sub::Ready(sub) if sub.keeps(key)))
	}

	/// See [`track::Subscriber::newest_kept`].
	pub(in super::super) fn newest_kept(&self, keys: std::ops::Range<u64>, delivered: &Delivered) -> Option<u64> {
		let reader = self.reader();
		let kept = reader.copies.iter().filter_map(|copy| match &copy.sub {
			Sub::Ready(sub) => sub.newest_kept(keys.clone(), delivered),
			Sub::Pending(_) => None,
		});
		kept.max()
	}

	/// Whether any subscribed copy still has a group matching `unread`.
	pub(in super::super) fn has_unread_group(&self, unread: &track::Unread<'_>) -> bool {
		self.reader().copies.iter().any(|copy| match &copy.sub {
			Sub::Ready(sub) => sub.has_unread_group(unread),
			Sub::Pending(_) => false,
		})
	}

	/// The newest key any copy has.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn latest(&self) -> Option<u64> {
		self.reader().latest()
	}

	/// The longest run of keys just below `key` any copy knows were never produced.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn skipped_below(&self, key: u64) -> u64 {
		let reader = self.reader();
		(reader.copies.iter())
			.map(|copy| copy.track.skipped_below(key))
			.max()
			.unwrap_or(0)
			.max(reader.route.skips.skipped_below(key))
	}

	/// Whether `position` is the serving copy's largest and its group ended there.
	pub(in super::super) fn largest_finished(&self, position: Position) -> bool {
		self.reader().route.largest_finished(position)
	}

	/// Poll for a largest location within `bounds` newer than `seen`; see [`Consumer::poll_largest`].
	pub(in super::super) fn poll_largest(
		&mut self,
		seen: &mut Option<Position>,
		bounds: track::Bounds,
		waiter: &kio::Waiter,
	) -> Poll<Option<Position>> {
		let route = self.reader().route.clone();
		route.poll_largest(seen, bounds, waiter)
	}

	/// The serving route's answer to the subscription; see [`track::Subscriber::poll_answered`].
	pub(in super::super) fn poll_answered(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Position>>> {
		self.reader().poll_answered(waiter)
	}

	/// [`track::Subscriber::source_ended`], of the serving copy.
	#[cfg(feature = "async")]
	pub(in super::super) fn source_ended(&self) -> bool {
		let reader = self.reader();
		let serving = reader
			.copies
			.last()
			.filter(|copy| Some(copy.generation) == reader.generation);
		serving.is_some_and(|copy| matches!(&copy.sub, Sub::Ready(sub) if sub.source_ended()))
	}

	/// The first group the logical track's declared end excludes whole, reached or not.
	pub(in super::super) fn final_key(&self) -> Option<u64> {
		let mut reader = self.reader();
		reader.learn_end(None);
		reader.declared?.final_key()
	}

	/// The local group filter, as [`track::Subscriber::poll_largest`] reports within it.
	pub(in super::super) fn bounds(&self) -> track::Bounds {
		let mut reader = self.reader();
		reader.sync(&kio::Waiter::noop());
		let (start, end) = reader.groups;
		// Requested ranges move independently of the explicit local cursor bounds.
		let start = start.max(reader.window().floor().unwrap_or(0));
		track::Bounds { start, end }
	}

	/// The groups the copies' drift budget skipped since the last call, counted against
	/// the logical track: the copies themselves are untagged.
	pub(in super::super) fn take_stale(&mut self) -> stats::Content {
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn poll_live(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let mut reader = self.reader();
		let sub = ready!(reader.poll_serving(waiter));
		match sub {
			Some(sub) => sub.poll_live(waiter),
			None => Poll::Ready(None),
		}
	}

	/// Judge the gaps against the current placed ranges before a publisher edits them.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "used by async publisher runs"))]
	pub(in super::super) fn judge_current_gaps(&mut self, record: &mut super::super::record::Record, reports: bool) {
		let guard = self.reader();
		let placed = (!(guard.window.is_pending() && guard.window.held().is_empty())).then(|| guard.window.held());
		let mut gaps = record.gaps();
		guard.look_up_gaps(&mut gaps);
		record.judge_gaps(gaps, reports, placed);
	}
}

/// A group a [`Reader`] reserved on one of its copies.
pub(in super::super) struct Candidate {
	/// Its copy's lease, which names that copy: one route can back several. A route may
	/// change before the caller takes this candidate, so it also keeps that exact copy
	/// alive until then.
	pub(super) lease: Arc<()>,
	/// The copy's own reservation, which taking hands out whatever the copy's cursor did
	/// since: a route returning to it moves its bounds.
	pub(super) reserved: track::Reserved,
}

impl Candidate {
	pub(super) fn subscriber<'a>(&self, reader: &'a mut Reader) -> (usize, &'a mut track::Subscriber) {
		let (index, copy) = reader
			.copies
			.iter_mut()
			.enumerate()
			.find(|(_, copy)| Arc::ptr_eq(&copy.lease, &self.lease))
			.expect("the candidate's lease retains its copy");
		let Sub::Ready(sub) = &mut copy.sub else {
			unreachable!("a candidate comes from a copy that answered")
		};
		(index, sub)
	}

	pub(in super::super) fn key(&self) -> u64 {
		self.reserved.key()
	}

	pub(in super::super) fn ordered(&self) -> bool {
		self.reserved.ordered()
	}

	pub(in super::super) fn rank(&self) -> Option<track::Rank> {
		self.reserved.rank()
	}
}

/// Where every reader resumes the newest group it handed out, past the frames a copy holds
/// of it: the lowest of those and the hand-off holding them, folded in one reader at a time.
/// `None` unless every reader resumes, as in a track's own demand.
#[derive(Default)]
pub(super) enum Resume {
	#[default]
	Empty,
	Lowest(Position, Arc<group::Handoff>),
	/// A reader resumes nothing, so neither does the aggregate.
	Whole,
}

impl Resume {
	pub(super) fn add(&mut self, reader: &Reader) {
		if matches!(self, Self::Whole) {
			return;
		}
		*self = match (std::mem::take(self), reader.held_at(reader.boundary())) {
			(_, None) => Self::Whole,
			(Self::Lowest(at, handoff), Some((next, _))) if at <= next => Self::Lowest(at, handoff),
			(_, Some((next, handoff))) => Self::Lowest(next, handoff),
		};
	}

	pub(super) fn lowest(self) -> Option<(Position, Arc<group::Handoff>)> {
		match self {
			Self::Lowest(at, handoff) => Some((at, handoff)),
			_ => None,
		}
	}
}

/// A subscription on a copy asking for its readers' demand, as [`Producer::subscription`]
/// folds it, kept current by [`Producer::follow`].
pub(in super::super) struct Held {
	pub(super) sub: kio::Pending<track::Subscribing>,
	/// How the subscription's ranges map to the readers' once every reader is here, so a
	/// reader's change reaches it as an edit. `None` while it was last asked whole.
	pub(super) fold: Option<Fold>,
}

impl Held {
	pub(in super::super) fn new(sub: kio::Pending<track::Subscribing>) -> Self {
		Self { sub, fold: None }
	}

	/// Ask the created track that took the copy's request over, if one did.
	pub(in super::super) fn rejoin(&mut self) {
		self.sub.rejoin();
	}

	/// Whether any range still asks for groups after resuming the readers on this copy.
	pub(in super::super) fn wants_groups(&self) -> bool {
		self.sub.preferences().read().wants_groups()
	}

	/// Resolve the copy's info with this subscription registered.
	pub(in super::super) fn info(&self) -> track::Resolving {
		self.sub.info()
	}
}
