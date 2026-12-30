use super::*;
use crate::ledger::MAX_RUNS;

/// What changed in a reader's preferences, for its copies to mirror.
pub(super) enum Change {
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
pub(super) enum Resumed {
	/// The route changed, or a copy's late group or failure left a gap only its route fills.
	Route,
	/// The ranges keyed here were added, and may cover groups below the resume point.
	Ranges(BTreeSet<u64>),
}

/// What backfills of one route failed to get.
pub(super) struct Refused {
	/// The route's generation.
	pub(super) generation: u64,
	/// The groups the last one was asked for, which that route is not asked for again until the
	/// route or the reader's preferences change: a backfill it refuses would only fail again, and
	/// asking each poll would spin.
	pub(super) asked: std::ops::Range<u64>,
	/// The ones the reader is owed though the track finished, which end its read with an error.
	pub(super) lost: track::Failed,
}

/// A verdict queued by a subscription on the serving route.
struct Verdict {
	run: std::ops::Range<u64>,
	hole: track::Hole,
	/// A stale run held by the route came from upstream and can be superseded.
	received: bool,
}

impl Verdict {
	fn new(sub: &track::Subscriber, run: std::ops::Range<u64>, hole: track::Hole) -> Option<Self> {
		// Losing the route says nothing about the group.
		if hole == track::Hole::Drop && sub.route_failed() {
			return None;
		}
		let received = hole.stale_budget().is_some() && !sub.stale_held(run.clone()).is_empty();
		Some(Self { run, hole, received })
	}

	/// Probe the live edge at most once, then take just what the subscription queued.
	fn drain(copy: &mut Copy, mut probe: bool, waiter: &kio::Waiter, out: &mut Vec<Self>) {
		let Sub::Ready(sub) = &mut copy.sub else { return };
		loop {
			let polled = match std::mem::take(&mut probe) {
				true => sub.poll_drop(waiter),
				false => sub.poll_queued_drop(waiter),
			};
			let Poll::Ready((run, hole)) = polled else { break };
			// The serving copy already reports the route's skips below its resume
			// point through Reader::keep_floor_skips, even before a backfill opens.
			if !copy.fills || hole != track::Hole::Skip {
				out.extend(Self::new(sub, run, hole));
			}
		}
	}
}

/// Each of `keys` with what `resolved` holds in its place, leaving out the unresolved.
pub(super) fn keyed_resolution(
	keys: impl IntoIterator<Item = u64>,
	resolved: Vec<Option<Resolved>>,
) -> BTreeMap<u64, Resolved> {
	keys.into_iter()
		.zip(resolved)
		.filter_map(|(key, resolved)| Some((key, resolved?)))
		.collect()
}

/// A [`Subscriber`]'s state.
pub(super) struct Reader {
	pub(super) frontier: Weak<stats::Frontier>,
	/// The first exclusive end any copy declared, refined by a matching mid-group end. A copy
	/// declaring another breaks the track's identity, which hurts only its own broadcast, so
	/// nothing checks that copies agree.
	pub(super) declared: Option<Position>,
	/// What keys it in the [`Fold`]s it is folded into, unique within the process.
	pub(super) id: u64,
	pub(super) this: Weak<ReaderLock>,
	pub(super) route: Consumer,
	/// The reader's own preferences, mirrored into every copy's subscription.
	pub(super) subscription: track::Preferences,
	/// The connection the reader serves, which each copy's subscription counts in.
	pub(super) audience: Option<track::Audience>,
	pub(super) mirrored: Mirrored,
	/// The preferences' revision [`Self::mirrored`] holds.
	pub(super) revision: u64,
	/// The route generation last read.
	pub(super) generation: Option<u64>,
	/// Oldest first, except that a backfill goes before the copy of the route it backfills: the
	/// last one is the serving route's own, when it is subscribed.
	pub(super) copies: Vec<Copy>,
	/// The newest group handed out: a switch's boundary is never below it.
	pub(super) newest: Option<u64>,
	/// Borrow the newest group’s salvaged prefix while its reader still holds it for recovery.
	pub(super) head: Weak<group::Handoff>,
	/// The lowest group the reader knows the track to have, one handed out or that arrived on a
	/// copy, kept past that copy being let go; see [`Reader::learn_first`].
	pub(super) first: Option<u64>,
	/// The rest of the span of the last group handed out in key order, past its start, kept past
	/// the copy that held it whole being let go; see [`Reader::outside_spans`].
	pub(super) spanned: std::ops::Range<u64>,
	/// The skipped run from the start of each key run the local floor or cap keeps out of a gap
	/// under the serving copy's resume point, recorded as the copies declare it, so it outlives
	/// the copy and the cache that held it. Only that run, at most two a gap however many routes
	/// come and go: the rest is asked of the serving route again; see [`Reader::asking`].
	pub(super) skipped: RangeSet<u64>,
	/// Set once the serving copy's resume point may pass over groups the reader lacks: the
	/// route changed, or the ranges did. Kept until the gaps are backfilled: see
	/// [`Reader::backfill_gaps`].
	pub(super) resumed: Option<Resumed>,
	/// The time starts a route was last asked to place though every group from there was judged:
	/// each is declared skipped, and no group handed out is known to hold it.
	pub(super) unheld: BTreeSet<u64>,
	/// What the serving route's backfills failed to get.
	pub(super) refused: Option<Refused>,
	/// The reader's ranges resolved; see [`Reader::window`].
	pub(super) window: Window,
	/// The local floor and exclusive cap; see [`track::Subscriber::with_range`].
	pub(super) groups: (u64, Option<u64>),
	/// The groups moved onto another copy, which judge their expiry within [`Self::groups`]'
	/// cap ([`Recover::cap`]), woken when it moves. The ranges wake them through
	/// [`Self::subscription`].
	pub(super) capped: kio::WaiterList,
	/// Whether groups were ever asked for; until then the reader keeps no replaced copy.
	pub(super) groups_read: bool,
	/// The group the last ordered read parked before handing out, since a fill owed one below
	/// it. A front reading this one as a copy counts it as owed; see [`Subscriber::owes`].
	pub(super) withheld: Option<u64>,
	/// The groups handed out, by key, held while each is read.
	pub(super) out: Vec<(u64, Weak<()>)>,
	/// Runs the serving route gave up that the reader has yet to report; see
	/// [`Reader::poll_drop`].
	pub(super) drops: RangeMap<u64, track::Hole>,
	/// Conservative hint: true while [`Self::drops`] may hold a stale drop that a widening could reopen.
	pub(super) stale_drops: bool,
	/// The effective `(budget, withdrawable)` pair [`Self::rejudge`] last ran under, so steady-state
	/// polls skip rescanning queued drops and records in O(1).
	pub(super) rejudged: Option<(Budget, bool)>,
	/// The last resolved copy freshness bound, kept across route switches while the newest copy's
	/// track info is still resolving so buffered stale reports are not falsely unclamped mid-switch.
	pub(super) max_age_bound: Option<Duration>,
	/// The part of [`Self::drops`] that is a received stale run the serving copy held, which
	/// a new upstream subscription can supersede. Kept apart so a poll costs these runs, not every queued one.
	pub(super) received: RangeSet<u64>,
	/// The serving copy's [`track::Subscriber::stale_revision`] when [`Self::received`] was
	/// last checked against it, so a poll rechecks those runs only after one may be gone.
	/// `None` until the serving copy is first checked.
	pub(super) received_checked: Option<u64>,
	/// Whether a copy fed this reader's drops in key order yet: until then it holds no gap from
	/// any copy, so the first copy's first scan may fold only what it may miss.
	pub(super) fed: bool,
	/// The [`Skips`] revision a drop poll last folded in.
	pub(super) skips_seen: u64,
	/// The local bounds and the window's groups a drop poll last folded [`Skips`] in under: a
	/// run they left out is folded in again once they take in more.
	pub(super) skips_view: Option<(std::ops::Range<u64>, Option<Cover>)>,
	/// Runs of [`Skips`] folded in and not reported yet. Filled only by a drop poll, from what
	/// [`Skips`] holds, so it never outgrows that.
	pub(super) skips_queued: RangeSet<u64>,
	/// When an ordered read began waiting for the groups below a held one, each step for the keys
	/// under its `end` past the step before, lowest first; see [`Self::clock_gaps`].
	pub(super) waits: Vec<GapWait>,
	/// Breaks [`Reader::let_go`] for a model to catch: each replaced copy waits by its own skips.
	#[cfg(test)]
	pub(super) forgets_skips: bool,
}

/// Since when an ordered read waits for the keys below `end`, up to the [`GapWait`] before it.
pub(super) struct GapWait {
	end: u64,
	since: Instant,
}

impl Drop for Reader {
	/// The skips its copies declared outlive the reader, as they do a copy it lets go of. The
	/// copy the front still serves is left to the front, which keeps its skips as it lets go
	/// of it: harvesting it here would copy every run once per reader that leaves.
	fn drop(&mut self) {
		for copy in &self.copies {
			if !self.route.serves(&copy.track) {
				copy.keep_skips(&self.route.skips);
			}
		}
	}
}

impl Reader {
	/// Only the serving subscription feeds lag. Backfills and copies still
	/// draining under a cap no longer describe the live edge.
	pub(super) fn follow(&mut self, frontier: Option<&Arc<stats::Frontier>>) {
		let Some(copy) = self.copies.last_mut() else { return };
		match &mut copy.sub {
			Sub::Ready(sub) => sub.follow(frontier),
			Sub::Pending(pending) => {
				if pending.follow(frontier) {
					// Register the inner reader now, even when the viewer is blocked
					// on stream credit. A pending answer attaches it on resolution.
					let _ = copy.poll_ready(self.groups, &kio::Waiter::noop());
				}
			}
		}
	}

	pub(super) fn next_id() -> u64 {
		static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
		NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
	}

	/// The front this reader reads through, which its copies count for until it reads them.
	pub(super) fn front(&self) -> track::Front {
		self.route.front
	}

	/// The ranges in `preferences`, from the reader's own, each as a new copy is asked for
	/// it: from the boundary a switch splits at, its anchors where the serving copy placed
	/// them.
	pub(super) fn resumed(&mut self, preferences: &[(u64, AskedRange)]) -> Vec<(u64, AskedRange)> {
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
	pub(super) fn budget(&mut self) -> Budget {
		self.window();
		self.window.budget_of(self.mirrored.ranges())
	}

	/// The reader's ranges resolved, a live join as the first ready copy to answer for them
	/// placed it, whatever its failover cap: that bounds what the copy delivers, not where the
	/// ranges resolve. Kept once resolved, past that copy being let go. Pending while a live
	/// join waits on a copy to place it. After the first check only changed placements need another look.
	pub(super) fn window(&mut self) -> &Window {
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
			let (cap, floor, fills) = (copy.end(), copy.floor, copy.fills);
			let Sub::Ready(sub) = &mut copy.sub else {
				continue;
			};
			// Each copy has its own subscriber. Its first snapshot (or a full replacement)
			// may place any pending range. Later changes cannot move an existing answer.
			let keys = match sub.take_changes() {
				None => self.window.unsettled(),
				Some(mut keys) => {
					keys.retain(|&key| self.window.resolved_key(key).is_none());
					keys
				}
			};
			if keys.is_empty() {
				continue;
			}
			let mirrored = &self.mirrored;
			// A failover cap at or below where a range starts empties the copy's range, which
			// then says nothing of where the reader's own range starts. One at or below where
			// it ends cut that end short, so it says nothing of where the reader's range ends.
			// A backfill asked from at or below a range's time start is capped past it, so one
			// answering at or past its cap still says where the range starts.
			let resolved: BTreeMap<u64, Resolved> = keys
				.iter()
				.copied()
				.zip(sub.resolved_keys(keys.iter().copied()))
				.filter_map(|(key, resolved)| {
					let range = mirrored.ranges().get(&key)?;
					// A copy asked from above a range's time start says nothing of where it starts:
					// a backfill asked from below places it; see `backfill_gaps`.
					if raised(range, floor).is_some() {
						return None;
					}
					let resolved = resolved?;
					let places = fills && range.time().is_some_and(|time| cap.is_some_and(|cap| time < cap));
					if cap.is_some() && !places && resolved.end.is_some_and(|end| end <= resolved.start) {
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
	pub(super) fn raised(&self) -> BTreeMap<u64, u64> {
		let floor = self.copies.last().and_then(|copy| copy.floor);
		if floor.is_none() || self.window.is_settled() {
			return BTreeMap::new();
		}
		self.window
			.unsettled()
			.into_iter()
			.filter_map(|key| Some((key, raised(self.mirrored.ranges().get(&key)?, floor)?)))
			.collect()
	}

	/// Place each unsettled [`Self::window`] range where a copy resolved it, on its own: one
	/// whose start still waits leaves the rest placed, so a publisher names their starts.
	pub(super) fn resolve(&mut self, resolved: &BTreeMap<u64, Resolved>) {
		let (mut placed, mut reached) = (Vec::new(), Vec::new());
		for (&key, &resolved) in resolved {
			let Some(range) = self.mirrored.ranges().get(&key).copied() else {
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
			let start = match resolved.floored {
				true => track::Start::Time(resolved.start),
				false if range.time().is_some() => {
					reached.push((key, track::Range { end, ..range }));
					continue;
				}
				false => track::Start::Oldest,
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
		// Placed as a time start, a live join still ranks its groups by its `max`.
		for (key, _) in placed.iter().chain(&reached) {
			if let Some(range) = self.mirrored.ranges().get(key) {
				self.window.rank_as(*key, range);
			}
		}
	}

	/// Follow the route: subscribe to a new copy, mark the ones it replaced, and mirror
	/// the reader's preferences into each. A change to the ranges costs the ranges it
	/// touched, in the reader and in each copy alike.
	pub(super) fn sync(&mut self, waiter: &kio::Waiter) {
		// Learn before a swap or retention drops the only copy that knows the end.
		self.learn_end(None);
		self.learn_joined();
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
					track::Changes::Overflowed => Some(sub.differ(mirrored.ranges(), &mirrored.placed)),
					track::Changes::Restated => None,
				};
				let ranges = match keys {
					Some(keys) => Ok(keys
						.into_iter()
						.map(|key| (key, sub.range(key).map(|range| (range, sub.placed(key)))))
						.collect::<Vec<_>>()),
					None => Err(sub
						.ranges()
						.map(|(key, range)| (key, (range, sub.placed(key))))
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
						let old = self.mirrored.ranges().get(key);
						if old.is_none_or(|old| old == range || old.with_policy(range.policy()) != *range) {
							return true;
						}
						self.mirrored.retune(*key, *range);
						self.window.rank_as(*key, range);
						retuned.insert(*key);
						false
					});
					for (key, range) in &edited {
						match range {
							Some((range, placed)) => self.mirrored.insert(*key, *range, *placed),
							None => self.mirrored.remove(*key),
						}
					}
					let added: Vec<(u64, track::Range)> = edited
						.iter()
						.filter_map(|(key, range)| Some((*key, (*range)?.0)))
						.collect();
					let mirrored = &self.mirrored;
					self.window.edit_placed(
						edited.iter().map(|(key, _)| *key),
						&added,
						|key| mirrored.placed(key),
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
							Some(Resumed::Route) => self.mirrored.ranges().keys().copied().collect(),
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
					mirrored.clear();
					for (key, (range, placed)) in ranges {
						mirrored.insert(key, range, placed);
					}
					self.window.replace(mirrored_window(&self.mirrored));
					// The serving copy's resume point may cut off groups the new ranges cover,
					// judged by the reader's window.
					self.resumed = Some(Resumed::Ranges(self.mirrored.ranges().keys().copied().collect()));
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

		let (generation, serving, harvest) = {
			let route = self.route.state.read();
			let (generation, serving, harvest) = match &route.phase {
				Phase::Finished {
					last: (generation, copy),
					harvest,
					..
				} => (*generation, copy, harvest),
				_ => (route.generation, &route.copy, &route.harvest),
			};
			if self.generation == Some(generation) {
				return;
			}
			(generation, serving.clone(), harvest.clone())
		};
		self.generation = Some(generation);
		// Capture the outgoing copy's resolved bound before the new copy (possibly unresolved)
		// takes over or `let_go` drops the old copy.
		if let Some(resolved) = self
			.copies
			.iter()
			.rev()
			.find_map(|copy| copy.track.resolved_max_age_bound())
		{
			self.max_age_bound = resolved;
		}
		// What a former route gave up is no verdict on the one that serves now.
		self.drops = RangeMap::new();
		self.stale_drops = false;
		self.received = RangeSet::new();
		self.received_checked = None;
		if serving.is_some() && self.copies.last().is_some_and(|copy| copy.generation == generation) {
			return;
		}
		let frontier = self.frontier.upgrade();
		if frontier.is_some() {
			// Stop listening to switches on a copy that may keep draining.
			self.follow(None);
		}
		let Some(track) = serving else {
			if let Some(frontier) = frontier {
				frontier.follow(None);
			}
			return;
		};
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
				self.learn_first();
				for copy in self.copies.drain(..) {
					copy.keep_skips(&self.route.skips);
				}
			}
		}
		if let Some((resolved, mut copy)) = returning {
			copy.generation = generation;
			copy.harvest = harvest;
			copy.fills = false;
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
				true => copy.send(&self.mirrored, self.mirrored.ranges().keys().copied()),
				// An edit carries no resume nor cap, so a new one is asked whole.
				false => {
					copy.resume = resume;
					copy.ask_whole(&self.mirrored);
				}
			}
			self.copies.push(copy);
			if let Some(frontier) = frontier {
				self.follow(Some(&frontier));
			}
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
			joined: self.mirrored.joined,
			generation,
			harvest,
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
			skips_seen: track::SkipsSeen::default(),
		};
		copy.reading(self.front(), self.groups);
		self.copies.push(copy);
		if let Some(frontier) = frontier {
			self.follow(Some(&frontier));
		}
		self.learn_end(None);
	}

	/// Ask `track` to resume group `key` past the frames held of it (see [`Self::held_at`]),
	/// lending it those frames, so once the rest arrives it holds the group whole for a
	/// reader that joins later, after the copies holding them are gone.
	pub(super) fn resume_at(&self, key: Option<u64>, track: &track::Consumer) -> Option<Position> {
		let (resume, handoff) = self.held_at(key)?;
		track.lend_head(resume.group, &handoff);
		Some(resume)
	}

	/// Where a new copy asked from group `key` resumes it: past the most frames of it a copy
	/// holds from its first, which the reader already has or reads locally, and that copy's
	/// hand-off. A route switch behind the same next hop then sends none of them again, only the
	/// rest of a group still arriving, and nothing of a finished one. What a failed copy held of the
	/// newest group handed out counts too, while a read of the group keeps it. `None` while
	/// nothing holds its first frame.
	pub(super) fn held_at(&self, key: Option<u64>) -> Option<(Position, Arc<group::Handoff>)> {
		let key = key?;
		let head = self.head.upgrade().filter(|_| self.newest == Some(key));
		(self.copies.iter())
			.filter_map(|copy| Some(copy.track.peek_group(key)?.handoff()))
			.chain(head.filter(|handoff| handoff.salvaged()))
			.filter_map(|handoff| Some((handoff.extent()?.frames_from_first()?, handoff)))
			.max_by_key(|(frames, _)| *frames)
			.map(|(frames, handoff)| (Position::new(key, frames), handoff))
	}

	/// Keep where the serving copy started the live joins, for the copies asked after it.
	pub(super) fn learn_joined(&mut self) {
		if let Some(Copy {
			sub: Sub::Ready(sub), ..
		}) = self.copies.last()
		{
			match sub.live_from() {
				track::Joined::At(joined) => self.mirrored.joined = Some(joined),
				track::Joined::Never => self.mirrored.joined = None,
				track::Joined::Waiting(_) | track::Joined::Tail(_) => {}
			}
		}
	}

	/// One logical track has one end, whichever route first reports it.
	pub(super) fn learn_end(&mut self, waiter: Option<&kio::Waiter>) {
		// A mid-group end is final; a group-boundary end may still be refined to one.
		if waiter.is_none() && self.declared.is_some_and(|declared| declared.frame != 0) {
			return;
		}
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
	pub(super) fn let_go(&mut self, delivered: &Delivered, waiter: &kio::Waiter) -> bool {
		self.learn_end(None);
		self.window();
		if !self.copies.iter().any(|copy| copy.replaced) {
			if !self.out.is_empty() {
				self.out.retain(|(_, out)| out.strong_count() > 0);
			}
			return false;
		}
		self.out.retain(|(_, out)| out.strong_count() > 0);
		self.learn_first();
		// Cloned, since the copies are taken out to judge each; see [`Self::serving`].
		let newest = self.copies.last().map(|copy| copy.track.clone());
		let asking = self.asking(delivered, waiter);
		let serving = self.copies.last().filter(|copy| !copy.replaced);
		let current = serving.is_some_and(|copy| Some(copy.generation) == self.generation);
		let asked = asking.zip(serving).and_then(|(key, serving)| {
			(self.copies.iter().enumerate())
				.filter(|(_, copy)| copy.replaced && copy.asked_for(&serving.track, key))
				.max_by_key(|(_, copy)| copy.end().unwrap_or(u64::MAX))
				.map(|(index, _)| index)
		});
		// Only a fill may still deliver what the reader lacks under the resume point: let go
		// early, nothing asks the route for it again, bounded window or not.
		let (owed, fed) = match self.copies.iter().any(|copy| copy.fills) {
			true => self.owed(delivered, waiter),
			false => Default::default(),
		};
		// Only a replaced copy has an end.
		let capped = (self.copies.iter())
			.filter(|copy| copy.done.is_none())
			.filter_map(|copy| copy.end())
			.max();
		let mut skipped = match capped {
			Some(end) => self.skipped_in(self.groups.0..end, waiter),
			None => RangeSet::new(),
		};
		// Only the end of the track waits on every key, so until one is declared this spares the
		// walk of each copy.
		if let Some(end) = capped.filter(|_| self.declared.is_some()) {
			self.settle_spans(&mut skipped, self.groups.0..end, delivered, waiter);
		}
		#[cfg(test)]
		if self.forgets_skips {
			skipped = RangeSet::new();
		}
		let reader = Retain {
			groups: self.groups,
			window: &self.window,
			widest: self.mirrored.widest(),
			groups_read: self.groups_read,
			serving: Serving {
				track: newest.as_ref(),
				cap: self.groups.1,
			},
			delivered,
			out: &self.out,
			owed: &owed,
			fed: &fed,
			skipped: &skipped,
			unheld: &self.unheld,
			waiter,
		};
		let mut waits = false;
		let mut gave_up = false;
		let mut verdicts = Vec::new();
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
					let floor = delivered.floor();
					let end = copy.track.span_end(floor);
					if floor < end {
						self.spanned = floor..end;
					}
					// Including what it learned since it was replaced, under its cap or not.
					copy.keep_skips(&self.route.skips);
					// The fill can run out on the last verdict before the next drop poll.
					if current && copy.fills && newest.as_ref().is_some_and(|track| copy.track.same_channel(track)) {
						Verdict::drain(&mut copy, false, &kio::Waiter::noop(), &mut verdicts);
					}
				}
			}
		}
		for verdict in verdicts {
			self.insert_drop(verdict);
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
	pub(super) fn skipped_in(&self, groups: std::ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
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
	pub(super) fn hole_end(&self, key: u64, dropped: bool) -> Option<u64> {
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
	pub(super) fn poll_skip(
		&mut self,
		record: &mut Record,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		self.window();
		// A live join with no placed ranges yet does not want historical skips below its start.
		if self.window.is_pending() && self.window.held().is_empty() {
			return Poll::Pending;
		}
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

	/// Poll the opt-in skip-run cursor for [`track::Ordered::poll_next_skip`], reading both the
	/// logical track's harvested [`Skips`] and every active route copy, decoupled from [`Record`].
	pub(super) fn poll_next_skip(
		&mut self,
		skips: &mut track::SkipCursor,
		logical_closed: bool,
		waiter: &kio::Waiter,
	) -> Poll<Option<std::ops::Range<u64>>> {
		loop {
			self.sync(waiter);
			let _ = self.poll_serving(waiter);
			self.learn_end(Some(waiter));
			// Verify `self.generation` still matches the route before checking terminal state or
			// scanning skip sources; a concurrent route move loops to sync the new copy first.
			let route_ended = {
				let route = self.route.state.read();
				let generation = match &route.phase {
					Phase::Finished {
						last: (generation, _), ..
					} => *generation,
					_ => route.generation,
				};
				if self.generation != Some(generation) {
					drop(route);
					continue;
				}
				self.route.state.is_closed() || route.phase.terminal()
			};
			self.window();
			if !self.window.is_settled() {
				for copy in &mut self.copies {
					if let Sub::Ready(sub) = &mut copy.sub {
						sub.poll_place_anchors(waiter);
					}
				}
				self.window();
			}
			let fin = self.declared.and_then(|end| end.final_key()).unwrap_or(u64::MAX);
			let (start, end) = self.groups;
			let span = start..end.unwrap_or(u64::MAX).min(fin).max(start);
			{
				let track::SkipSource::Resume { seen, view } = &mut skips.source else {
					unreachable!("resumed subscriber uses resume skip cursor")
				};
				let rescan = !view
					.as_ref()
					.is_some_and(|(s, h)| *s == span && h == self.window.held());
				if rescan {
					skips.queued.clear();
					*view = Some((span.clone(), self.window.held().clone()));
					for copy in &mut self.copies {
						copy.skips_seen = track::SkipsSeen::default();
					}
				}
				let harvested = self.route.skips.since(seen, rescan, &span, waiter);
				for run in harvested.iter() {
					track::queue_skips(&mut skips.queued, &skips.reported, run.clone(), &span, &self.window);
				}
			}
			let mut all_copies_closed = true;
			for copy in &mut self.copies {
				let runs = copy.track.skips_since(&mut copy.skips_seen, span.end, waiter);
				for run in runs.iter() {
					skips.queue(run.clone(), &span, &self.window);
				}
				if copy.track.poll_closed(waiter).is_pending() {
					all_copies_closed = false;
				}
			}
			if let Some(run) = skips.pop() {
				return Poll::Ready(Some(run));
			}
			// Register for route changes past `self.generation`; if the route already moved (or
			// concluded) since `sync`, re-sync before returning `None` or parking.
			if self.poll_moved(route_ended, waiter) {
				continue;
			}
			let terminal = logical_closed || (route_ended && all_copies_closed);
			return match terminal {
				true => Poll::Ready(None),
				false => Poll::Pending,
			};
		}
	}

	/// Drive time-anchor lookups and register placement wakeups through this front and its copies,
	/// including nested fronts, so a skip-only reader above it wakes when an anchor settles.
	pub(crate) fn poll_place_anchors(&mut self, waiter: &kio::Waiter) {
		loop {
			self.sync(waiter);
			let _ = self.poll_serving(waiter);
			self.window();
			if self.window.is_settled() {
				return;
			}
			for copy in &mut self.copies {
				if let Sub::Ready(sub) = &mut copy.sub {
					sub.poll_place_anchors(waiter);
				}
			}
			self.window();
			if self.window.is_settled() {
				return;
			}
			let route_ended = {
				let route = self.route.state.read();
				let generation = match &route.phase {
					Phase::Finished {
						last: (generation, _), ..
					} => *generation,
					_ => route.generation,
				};
				if self.generation != Some(generation) {
					drop(route);
					continue;
				}
				self.route.state.is_closed() || route.phase.terminal()
			};
			if self.poll_moved(route_ended, waiter) {
				continue;
			}
			return;
		}
	}

	/// Keep in [`Skips`] what the serving copy declared skipped below the floor it was asked
	/// from: its own drop poll starts at that floor, so a group the reader still owes under it,
	/// as after a switch, would otherwise never be reported skipped. Reads only the copy's runs
	/// that changed since the last poll, and parks `waiter` on the copy, subscribed yet or not.
	pub(super) fn keep_floor_skips(&self, waiter: &kio::Waiter) {
		let serving = (self.copies.iter().rev()).find(|copy| !copy.replaced && !copy.backfill && !copy.fills);
		let Some(copy) = serving else {
			return;
		};
		let Some(floor) = copy.floor.filter(|floor| *floor > 0) else {
			return;
		};
		copy.harvest.keep(&copy.track, &self.route.skips, floor, waiter);
	}

	/// What [`Retain::owed`] holds: the gaps [`Self::lacking`] finds, less what a copy still
	/// read holds and may hand out or declared skipped. Separately track what a replaced
	/// copy still feeds: keep a fill for it in case that copy gives up before it lands.
	pub(super) fn owed(&self, delivered: &Delivered, waiter: &kio::Waiter) -> (RangeSet<u64>, RangeSet<u64>) {
		// The copy is let go as a whole, so it waits out the widest budget any group gets.
		let (start, budget) = (self.groups.0, self.mirrored.widest());
		let mut owed = RangeSet::new();
		let mut fed = RangeSet::new();
		for gap in self.lacking(delivered) {
			owed.insert(gap.clone());
			for run in self.skipped_in(gap.clone(), waiter).iter() {
				owed.remove(run.clone());
			}
			for copy in &self.copies {
				// Only a copy `poll_first` still reads delivers: not ran out, failed, or past
				// the budget.
				if copy.done.is_some() || copy.is_spent(budget, start, delivered, waiter) {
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
					let span = from.max(gap.start)..until.min(gap.end);
					if !span.is_empty() {
						fed.extend(copy.track.fed_in(span));
					}
				}
			}
		}
		(owed, fed)
	}

	/// The gaps of `delivered` in the reader's window under the serving copy's resume point:
	/// where a key the local floor or cap keeps out stays owed until a copy declares it
	/// skipped, and a fill may still deliver one it admits. See [`Self::asking`] and
	/// [`Self::owed`].
	pub(super) fn lacking(&self, delivered: &Delivered) -> Vec<std::ops::Range<u64>> {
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
	pub(super) fn kept_out(
		&self,
		gap: &std::ops::Range<u64>,
		resumed: u64,
	) -> impl Iterator<Item = std::ops::Range<u64>> {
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
	pub(super) fn asking(&mut self, delivered: &Delivered, waiter: &kio::Waiter) -> Option<u64> {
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
	pub(super) fn drained(&mut self) -> bool {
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
	pub(super) fn boundary(&self) -> Option<u64> {
		(self.copies.iter())
			.filter_map(|copy| copy.track.latest_key())
			.max()
			.max(self.newest)
	}

	/// What judges the groups the replaced copies still hold: the newest copy, or the last one
	/// between routes.
	pub(super) fn serving(&self) -> Serving<'_> {
		Serving {
			track: self.copies.last().map(|copy| &copy.track),
			cap: self.groups.1,
		}
	}

	/// Whether the window and the local bounds name a group from `floor` up to `key` the reader
	/// lacks and that may yet land on copy `index`: one outside the local bounds never lands on a
	/// copy, nor one that copy declares skipped, nor any on a failed copy, which receives nothing
	/// more.
	pub(super) fn owes_below(&mut self, index: usize, floor: u64, key: u64, delivered: &Delivered) -> bool {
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

	/// The keys of `groups` within the window that `delivered` lacks, where a group may still
	/// start: neither recorded skipped by the reader or a copy, nor inside the span of a group a
	/// copy holds whole.
	fn open_in(&mut self, groups: std::ops::Range<u64>, delivered: &Delivered, waiter: &kio::Waiter) -> RangeSet<u64> {
		let mut open: RangeSet<u64> = (self.window().runs(groups.start))
			.take_while(|run| *run.start() < groups.end)
			.flat_map(|run| delivered.gaps(*run.start()..run.end().saturating_add(1).min(groups.end)))
			.collect();
		for run in self.skipped_in(groups, waiter).iter() {
			open.remove(run.clone());
		}
		self.outside_spans(open)
	}

	/// Add to `settled` the keys of `groups` that `delivered` lacks inside the span of a group any
	/// copy holds whole: its end proves no group starts there, on every route. Parks `waiter` on
	/// the open groups that may yet end past a key left, which wake no track.
	fn settle_spans(
		&mut self,
		settled: &mut RangeSet<u64>,
		groups: std::ops::Range<u64>,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) {
		let mut inside: RangeSet<u64> = (self.window().runs(groups.start))
			.take_while(|run| *run.start() < groups.end)
			.flat_map(|run| delivered.gaps(*run.start()..run.end().saturating_add(1).min(groups.end)))
			.collect();
		for run in settled.iter() {
			inside.remove(run.clone());
		}
		// Watched around each run: the lowest may be one no copy waits on, such as history before the
		// first group. A group ending while this looks is judged again.
		let open = loop {
			let open = self.outside_spans(inside.clone());
			let ended = (open.iter())
				.any(|run| (self.copies.iter()).any(|copy| copy.track.poll_whole_around(run.start, waiter).is_some()));
			if !ended {
				break open;
			}
		};
		for run in open.iter() {
			inside.remove(run.clone());
		}
		settled.extend(inside.iter().cloned());
	}

	/// The keys of `open` outside the span of every group held whole, where one may still start.
	fn outside_spans(&self, mut open: RangeSet<u64>) -> RangeSet<u64> {
		if !self.spanned.is_empty() {
			open.remove(self.spanned.clone());
		}
		for copy in &self.copies {
			open = (open.iter())
				.flat_map(|run| copy.track.outside_spans(run.clone()))
				.collect();
		}
		open
	}

	/// Start the wait for every key below `key`, which an ordered read is about to hold back, that
	/// no lower group already started it for: from when a successor first arrived on any copy still
	/// held. It outlives those copies, so the routes a reader is switched through share one budget
	/// for a gap rather than each starting its own.
	fn clock_gaps(&mut self, key: u64, offering: &track::Consumer) {
		if key == 0 || self.waits.last().is_some_and(|last| key <= last.end) {
			return;
		}
		let serving = self.serving();
		let since = (self.copies.iter())
			.filter_map(|copy| copy.track.superseded_at(key - 1, serving.cap))
			.min();
		let mut since = since.unwrap_or_else(|| offering.now());
		// Past the bound the newest step grows, on the later clock, so no key waits short.
		if self.waits.len() >= MAX_RUNS
			&& let Some(last) = self.waits.pop()
		{
			since = since.max(last.since);
		}
		self.waits.push(GapWait { end: key, since });
	}

	/// [`Self::open_in`], less the keys the reader waited its whole budget for, whichever routes it
	/// waited on, by the clock of `track`. Parks `waiter` until the next one runs out.
	fn owed_in(
		&mut self,
		groups: std::ops::Range<u64>,
		track: &track::Consumer,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) -> RangeSet<u64> {
		let open = self.open_in(groups, delivered, waiter);
		if self.waits.is_empty() || open.is_empty() {
			return open;
		}
		let budget = self.budget();
		let mut owed = RangeSet::new();
		for (run, budget) in open.iter().flat_map(|gap| budget.runs(gap.clone())) {
			let mut from = run.start;
			let first = self.waits.partition_point(|wait| wait.end <= from);
			for wait in &self.waits[first..] {
				if from >= run.end {
					break;
				}
				let to = wait.end.min(run.end);
				let passed = (wait.since.checked_add(budget)).is_some_and(|at| track.poll_wall(at, waiter).is_ready());
				if !passed {
					owed.insert(from..to);
				}
				from = to;
			}
			if from < run.end {
				owed.insert(from..run.end);
			}
		}
		owed
	}

	/// Move copy `index`, whose ordered read waits, up to the lowest group it holds that the reader
	/// wants, once the reader waited its budget out for every key it lacks below: a new route's copy
	/// clocks them afresh. Never the live serving copy, which ends the wait for a hole in its own feed
	/// itself and reports it. Whether that moved it.
	fn pass_waited_out(&mut self, index: usize, floor: u64, delivered: &Delivered, waiter: &kio::Waiter) -> bool {
		let Some(end) = self.waits.last().map(|wait| wait.end) else {
			return false;
		};
		let (start, cap) = self.groups;
		let copy = &self.copies[index];
		if !copy.replaced && !copy_failed(&copy.track) {
			return false;
		}
		let from = floor.max(copy.start(start));
		let to = (end.saturating_add(1))
			.min(copy.end().unwrap_or(u64::MAX))
			.min(cap.unwrap_or(u64::MAX));
		if from >= to {
			return false;
		}
		let track = copy.track.clone();
		let held = track.cached_groups(from..to).into_iter().find(|&key| {
			Self::deliverable(&self.copies[index], key, delivered)
				&& self.window().contains(key)
				&& !self.superseded(index, key)
		});
		let Some(held) = held else { return false };
		let below = floor.max(start)..held;
		if self.open_in(below.clone(), delivered, waiter).is_empty()
			|| !self.owed_in(below, &track, delivered, waiter).is_empty()
		{
			return false;
		}
		match &mut self.copies[index].sub {
			Sub::Ready(sub) => sub.skip_ordered(held),
			Sub::Pending(_) => false,
		}
	}

	/// Whether the serving route died with a group from `floor` below `first` that the reader is
	/// still owed within its budget: the route replacing it is asked for that group, so an
	/// ordered read waits for the switch rather than pass it. Judged on the dead copy and on the
	/// one offering `first`, since the dead one may hold nothing newer. Parks `waiter` until the
	/// budget gives the group up; the caller parks on the route.
	fn died_owing_below(&mut self, floor: u64, first: &Candidate, delivered: &Delivered, waiter: &kio::Waiter) -> bool {
		let died = (self.copies.last()).is_some_and(|copy| !copy.replaced && copy_failed(&copy.track));
		if !died || self.route.end().is_some() {
			return false;
		}
		let (start, cap) = self.groups;
		let below = floor.max(start)..first.key().min(cap.unwrap_or(u64::MAX));
		let track = self.offering(first);
		let open = self.owed_in(below, &track, delivered, waiter);
		let budget = self.budget();
		let serving = self.serving();
		let offering = Serving {
			track: Some(&track),
			..serving
		};
		// By its newest key, since an older one may be past the budget alone.
		(open.iter().flat_map(|gap| budget.runs(gap.clone()))).any(|(run, budget)| {
			let key = run.end - 1;
			!serving.stale(key, budget, waiter) && !offering.stale(key, budget, waiter)
		})
	}

	/// The track of the copy that offers `first`.
	fn offering(&self, first: &Candidate) -> track::Consumer {
		(self.copies.iter())
			.find(|copy| Arc::ptr_eq(&copy.lease, &first.lease))
			.expect("a candidate comes from a held copy")
			.track
			.clone()
	}

	/// Whether a fill in `waiting`, each one whose read waits on its route this pass,
	/// still owes a group from `floor` below
	/// the candidate `first` that the reader lacks, the local bounds admit, and the reader or a
	/// copy has not recorded skipped, as its own ordered read waits for it: one a fill of its
	/// route has yet to answer, one whose head it asked for, or one its received route's live
	/// feed owes within the arrival grace. Each fill judges its own drops: another route giving
	/// a group up says nothing of this one. A fill still unanswered owes what it was asked, and
	/// one a group reached since its read is read again. Parks `waiter` until that grace folds;
	/// the answer, the group landing, or its drop wakes the fill's own read.
	pub(super) fn fill_owes_below(
		&mut self,
		waiting: &[usize],
		first: &Candidate,
		floor: u64,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) -> Below {
		let (start, cap) = self.groups;
		let track = self.offering(first);
		for &index in waiting {
			let copy = &self.copies[index];
			if Arc::ptr_eq(&copy.lease, &first.lease) {
				continue;
			}
			let from = floor.max(copy.start(start));
			let below = first
				.key()
				.min(copy.end().unwrap_or(u64::MAX))
				.min(cap.unwrap_or(u64::MAX));
			let open = self.owed_in(from..below, &track, delivered, waiter);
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
				&& sub.reopen_cached(&open)
			{
				return Below::Landed;
			}
		}
		Below::Clear
	}

	/// Whether group `key`, which copy `index` offers, fell past the reader's budget for it; see
	/// [`Copy::superseded`]. Never parks: a group still within its budget is offered now, and the
	/// next read judges it again.
	pub(super) fn superseded(&mut self, index: usize, key: u64) -> bool {
		let copy = &self.copies[index];
		// Before the budget, which settles the window: a reader following one route pays nothing.
		if !copy.replaced || copy.fills {
			return false;
		}
		let budget = self.budget().at(key);
		self.copies[index].superseded(key, budget, &self.serving(), &kio::Waiter::noop())
	}

	/// The groups copy `index` ranks below its own verdict (see [`track::Ranking::aged`]): what
	/// `outer` says of them, and the copy's last once a switch replaced it. Never parks, as
	/// [`Self::superseded`].
	#[cfg(feature = "async")]
	fn aged(&self, index: usize, outer: Option<&track::Ranking>) -> Vec<(u64, track::Policy)> {
		let mut aged = outer.map_or_else(Vec::new, |outer| outer.aged.clone());
		let copy = &self.copies[index];
		// Before the lookup: a reader following one route pays nothing.
		if copy.replaced
			&& let Sub::Ready(sub) = &copy.sub
			&& let Some(key) = sub.newest_below(copy.end())
		{
			let window = outer.map_or(&self.window, |outer| outer.window);
			let left = copy.aged(key, window, &self.serving(), &kio::Waiter::noop());
			aged.extend(left.map(|left| (key, left)));
		}
		aged
	}

	pub(super) fn deliverable(copy: &Copy, key: u64, delivered: &Delivered) -> bool {
		let replaced = copy.until.is_some_and(|until| until.is_none_or(|until| key > until));
		!replaced && !delivered.contains(key)
	}

	/// The read of group `key` moved to the copy `handoff` hands off, whose head the next copy
	/// resumes past if that one fails too.
	pub(super) fn continues(&mut self, key: u64, handoff: &Arc<group::Handoff>) {
		if self.newest == Some(key) {
			self.head = Arc::downgrade(handoff);
		}
	}

	pub(super) fn hand_out(&mut self, index: usize, group: group::Consumer) -> group::Consumer {
		let key = group.start;
		if let Some(refused) = &mut self.refused {
			refused.lost.remove(key..key.saturating_add(1));
		}
		let handoff = group.handoff();
		if self.newest.is_none_or(|newest| key >= newest) {
			self.newest = Some(key);
			self.head = Arc::downgrade(&handoff);
		}
		self.first = Some(self.first.map_or(key, |first| first.min(key)));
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
		let filled = group.filled();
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
			news: self.route.state.read().served_at,
			recovering: false,
			filled,
			priority: self.mirrored.policy().priority,
			frame_end: None,
			attempts: None,
			stale_under: None,
		})
	}

	/// Hand out the group `candidate` reserved. Selection reserves the exact group, so
	/// eviction can abort that group but cannot substitute a later one and advance the
	/// logical reader past a gap.
	pub(super) fn take(&mut self, candidate: Candidate) -> Result<group::Consumer> {
		let (index, sub) = candidate.subscriber(self);
		let mut group = sub.take(candidate.reserved)?;
		sub.settle_if_dropping(group.start);
		sub.settle_record(Some(group.start));
		// A mid-group end caps the group it falls in, as it caps a direct track's.
		if let Some(end) = self.declared.filter(|end| end.frame != 0 && end.group == group.start) {
			group = group.with_end(end.frame);
		}
		Ok(self.hand_out(index, group))
	}

	/// [`Self::take`] for an unordered read, also inserting `group.start` into `logical_delivered`
	/// and folding both delivered maps under one track lock when only a single copy is held.
	pub(super) fn take_unordered(
		&mut self,
		candidate: Candidate,
		logical_delivered: &mut Delivered,
	) -> Result<(group::Consumer, bool)> {
		if self.copies.len() == 1 {
			let budget = self.budget();
			let Reader {
				copies,
				window,
				declared,
				..
			} = self;
			let Sub::Ready(sub) = &mut copies[0].sub else {
				unreachable!("a candidate comes from a copy that answered")
			};
			let terms = track::FoldTerms {
				budget,
				ranges: window.groups(),
				missable: window.missable_groups(),
				named: window.named(),
			};
			let (mut group, folded) = sub.take_with_logical(candidate.reserved, logical_delivered, terms)?;
			sub.settle_if_dropping(group.start);
			sub.settle_record(Some(group.start));
			if let Some(end) = declared.filter(|end| end.frame != 0 && end.group == group.start) {
				group = group.with_end(end.frame);
			}
			return Ok((self.hand_out(0, group), folded));
		}
		self.take(candidate).map(|group| (group, false))
	}

	/// Whether [`Self::poll_first`] reads `copy` now, given the reader's [`Mirrored::widest`]
	/// budget: `Some(true)` when it ran out cleanly but a late group reopened it.
	pub(super) fn reads(
		&self,
		copy: &Copy,
		widest: Duration,
		delivered: &Delivered,
		waiter: &kio::Waiter,
	) -> Option<bool> {
		// A fully handed-out bounded copy still backs groups being read, but cannot
		// supply another one. Keep its recovery lease without polling its empty range.
		// A backfill must first place its time start, even below the local floor.
		let spent = copy.end().is_some_and(|end| {
			delivered.covers(self.groups.0..end) && !copy.places_raised(&self.window, delivered, &self.unheld, end)
		});
		// A copy that ran out cleanly still takes a group in flight below its end while the
		// read stays open, as a cursor still reading it would.
		let ran_out = match &copy.done {
			None => false,
			Some(Ok(drained)) if !spent && copy.track.poll_arrived(*drained, waiter).is_ready() => true,
			Some(_) => return None,
		};
		// What a drained or backfill copy holds is past the reader's budget a full budget after
		// that started. A copy is let go as a whole, so it waits out the widest budget any group
		// gets. Each group a switch's copy offers is judged on its own; see [`Self::superseded`].
		if spent || copy.is_spent(widest, self.groups.0, delivered, waiter) {
			return None;
		}
		Some(ran_out)
	}

	/// Choose without consuming a candidate, so a newer copy cannot overtake a group still
	/// buffered on an older one that goes first: the lowest for an `ordered` read, else the
	/// first in the subscription's Group Order. A tie favors the newer copy.
	pub(super) fn poll_first(
		&mut self,
		scan: &mut track::Scan,
		parks: bool,
		record: &mut Record,
		waiter: &kio::Waiter,
	) -> Option<Poll<std::result::Result<Option<Candidate>, Failure>>> {
		let ordered = scan.ordered();
		// What a ranked read's copies rank by, if not this reader's window.
		let ranking = match scan {
			track::Scan::Arrival(track::Pick::Ranked(ranking)) => Some(*ranking),
			_ => None,
		};
		self.sync(waiter);
		self.groups_read = true;
		self.withheld = None;
		let delivered = &mut record.delivered;
		if !ordered && !record.skipped.is_empty() {
			let serving = self.copies.last().map(|copy| &copy.track);
			let bound = serving.and_then(track::Consumer::max_age_bound);
			// The route may have switched from the copy whose floor skipped a group.
			let floor = serving.map_or(0, track::Consumer::live_floor);
			for run in record.skipped.widened(&self.budget(), bound, floor) {
				delivered.remove(*run.start()..run.end().saturating_add(1));
				self.resumed = Some(Resumed::Route);
			}
		}
		// Before any copy's group is judged against it, not when the read settles: one may have
		// landed under an update another handle made since the last read.
		self.reopen_folded(delivered);
		self.backfill_gaps(delivered, waiter);
		// A failed copy can queue a route walk during the scan itself.
		let resumed = self.resumed.is_some();
		let groups = self.groups;
		let widest = self.mirrored.widest();
		let floor = if ordered { delivered.floor() } else { 0 };
		if ordered {
			self.waits.retain(|wait| wait.end > floor);
		}
		let ascending = ordered || self.mirrored.policy().order == track::Order::Ascending;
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
				// Settled first: every copy ranks by it.
				#[cfg(feature = "async")]
				let aged = ranking.map(|outer| {
					self.window();
					self.aged(index, outer)
				});
				#[cfg(not(feature = "async"))]
				let aged = ranking.map(|_| Vec::new());
				let copy = &mut self.copies[index];
				let fills = ordered && copy.fills;
				let sub = match copy.poll_ready(groups, waiter) {
					Poll::Pending => {
						// Unanswered, it owes what it was asked: nothing it cached is read.
						if fills {
							waiting.push(index);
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
				// The copy's own record bills to its track as a direct reader's does, including
				// what a peek skipped before it parked.
				let res = match (ranking, aged) {
					(Some(outer), Some(aged)) => {
						let window = outer.map_or(&self.window, |outer| outer.window);
						let ranking = track::Ranking { window, aged };
						sub.poll_peek_group(&mut track::Scan::Arrival(track::Pick::Ranked(Some(&ranking))), waiter)
					}
					_ => sub.poll_peek_group(scan, waiter),
				};
				sub.record_mut().skipped.forward(&mut record.skipped, delivered);
				sub.settle_record(None);
				match res {
					Poll::Pending => {
						if ordered && self.pass_waited_out(index, floor, delivered, waiter) {
							continue;
						}
						if fills {
							waiting.push(index);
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
						let stale = deliverable && self.superseded(index, key);
						if !deliverable || stale || !self.window().contains(key) {
							// Skipping an ordered cursor past a group the window still owes below
							// would lose it, though it may yet land on this copy: leave it there.
							// The peek returned the held group, so only the copy's arrivals wake
							// the read when the owed one lands: one already landed is peeked again.
							if ordered && deliverable && !stale && self.owes_below(index, floor, key, delivered) {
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
							} else if stale {
								sub.skip_stale(reserved);
								sub.record_mut().skipped.forward(&mut record.skipped, delivered);
							} else {
								let _ = sub.take(reserved);
							}
							continue;
						}
						// A ranked read takes the copies' best by rank, all ranked by one window.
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
					// A parked subscription that reads to the end judges the result for
					// its own range. A capped copy can run out before the track does, so
					// its route still needs to report a delivery failure, unless every group from
					// where this reader starts settled first.
					Poll::Ready(Ok(None)) => {
						let drained = sub.drained();
						// Counted before the read, so a group landing during it is read again.
						let capped = groups.1.is_some() || copy.end().is_some() || self.window.end().is_some();
						copy.done = Some(
							if capped
								&& !drained && let Poll::Ready(end) = copy.track.poll_complete(&kio::Waiter::noop())
							{
								end.map(|()| arrivals)
							} else {
								Ok(arrivals)
							},
						);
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
						let lost = self.copies[index].lost();
						// Lacking only what the reader has from another copy, it owes nothing.
						let owes = lost.is_empty() || !Self::unmet(lost, delivered, ordered).is_empty();
						self.copies[index].done = Some(match owes {
							true => Err(failure.into()),
							false => Ok(arrivals),
						});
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
				let generation = copy.generation;
				let missing = Self::unmet(copy.lost(), delivered, ordered);
				let mut lost = match &mut self.refused {
					Some(refused) if refused.generation == generation => std::mem::take(&mut refused.lost),
					_ => track::Failed::default(),
				};
				lost.extend(missing);
				self.refused = Some(Refused {
					generation,
					asked: floor..end,
					lost,
				});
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
			// Clearing copy.done consumed the late arrival. Rearm its route even
			// when scanning this copy yielded before finding a candidate.
			if matches!(scan, track::Scan::Yielded) {
				return Some(Poll::Pending);
			}
		}
		// A later copy placed the window this pass: a group held back above may now go first.
		if held && !self.window().is_pending() {
			return None;
		}
		if let Some(first) = first {
			// An ordered hand-out passes every key below it: a group a copy was left to drain
			// there and no longer drains is asked of the serving route first. The candidate
			// itself is the reserved group, handed out as it is.
			if ordered {
				self.rescan_drains(delivered, Some(first.key()), waiter);
				if !resumed && self.resumed.is_some() && self.window().floor().is_some() {
					return None;
				}
				let dead = (self.copies.last()).is_some_and(|copy| !copy.replaced && copy_failed(&copy.track));
				if first.key() > floor && (dead || !waiting.is_empty()) {
					let track = self.offering(&first);
					self.clock_gaps(first.key(), &track);
				}
				if self.died_owing_below(floor, &first, delivered, waiter) {
					self.withheld = Some(first.key());
					return Some(Poll::Pending);
				}
				match self.fill_owes_below(&waiting, &first, floor, delivered, waiter) {
					Below::Clear => {}
					// The fill's answer, its track giving the group up, or the budget wakes the read.
					Below::Owed => {
						self.withheld = Some(first.key());
						return Some(Poll::Pending);
					}
					Below::Landed => return None,
				}
			}
			return Some(Poll::Ready(Ok(Some(first))));
		}
		// A copy placing a range this pass takes back what it offered before: read that first.
		if self.reopen_folded(delivered) {
			return None;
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
			Some(Poll::Ready(Ok(None))) => Some(Poll::Ready(self.end_clean())),
			end => end.map(|end| end.map(|end| end.map_err(Failure::Ended))),
		}
	}

	/// The parts of `lost` the reader was not handed by another copy. An `ordered` read's record
	/// counts the groups it passed over too, but it asks no copy for one below its last.
	fn unmet(mut lost: track::Failed, delivered: &Delivered, ordered: bool) -> track::Failed {
		if !ordered {
			lost.retain(|run| delivered.gaps(run));
		}
		lost
	}

	/// End the read, which nothing is left to deliver to: cleanly, unless the serving route's
	/// backfill failed to bring back groups the reader still asks for, which its copy never owed.
	fn end_clean<T>(&self) -> std::result::Result<Option<T>, Failure> {
		let Some(refused) = (self.refused.as_ref()).filter(|refused| Some(refused.generation) == self.generation)
		else {
			return Ok(None);
		};
		let (start, cap) = self.groups;
		let cap = cap.unwrap_or(u64::MAX);
		let runs = (self.window.runs(start))
			.map(|run| *run.start()..run.end().saturating_add(1).min(cap))
			.filter(|run| !run.is_empty());
		match refused.lost.within(runs) {
			Some(err) => Err(Failure::Ended(err.clone())),
			None => Ok(None),
		}
	}

	/// The groups this reader is owed that no copy brings back; see
	/// [`track::Subscriber::unrecovered`].
	pub(super) fn unrecovered(&self) -> track::Failed {
		let serving = |generation| Some(generation) == self.generation;
		let mut lost = track::Failed::default();
		for copy in self.copies.iter().filter(|copy| serving(copy.generation)) {
			if let Sub::Ready(sub) = &copy.sub {
				lost.extend(sub.unrecovered());
			}
		}
		if let Some(refused) = self.refused.as_ref().filter(|refused| serving(refused.generation)) {
			lost.extend(refused.lost.clone());
		}
		lost
	}

	/// Where the reader's window ends, once it is placed and bounded.
	pub(super) fn bounded_end(&mut self) -> Option<u64> {
		let window = self.window();
		window.end().filter(|_| !window.is_pending())
	}

	/// Whether a bounded window has nothing left to deliver, once no replaced copy may still
	/// deliver a group under its bound: every group of the whole window is handed out (in any
	/// of `taken`, the logical readers' records, the reader's own first) or accounted for, as
	/// [`Self::accounts`] judges.
	pub(super) fn exhausted(&mut self, taken: &[&Delivered], waiter: &kio::Waiter) -> bool {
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
	pub(super) fn accounts(
		&mut self,
		taken: &[&Delivered],
		gaps: &[std::ops::Range<u64>],
		waiter: &kio::Waiter,
	) -> bool {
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
	pub(super) fn ask(&mut self, open: &RangeSet<u64>, delivered: &Delivered, waiter: &kio::Waiter) -> RangeSet<u64> {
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
	pub(super) fn poll_end<T>(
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
			// Nor does the front replace a copy whose track ended: what it lost of its history, as
			// a handler still held refuses, no other route is asked for.
			Some(Err(err))
				if serving.is_some_and(|copy| matches!(copy.track.poll_complete(waiter), Poll::Ready(Ok(())))) =>
			{
				return Some(Poll::Ready(Err(err)));
			}
			_ => {}
		}
		let end = self.route.end();
		let ended = end.is_some();
		match end {
			Some(Some(Err(err))) => return Some(Poll::Ready(Err(err))),
			// Ended cleanly: once the serving copy (if any) drained, which a copy that lost what it
			// owed the reader never did. No other route is asked for the rest.
			Some(Some(Ok(()))) => match serving.map(&done) {
				None => return Some(Poll::Ready(Ok(None))),
				Some(Some(end)) => return Some(Poll::Ready(end.map(|()| None))),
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
	pub(super) fn poll_moved(&self, ended: bool, waiter: &kio::Waiter) -> bool {
		!ended
			&& self
				.route
				.poll_changed(self.generation.unwrap_or_default(), waiter)
				.is_ready()
	}

	pub(super) fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		self.poll_copy(
			waiter,
			|reader| {
				reader.learn_end(Some(waiter));
				reader.declared
			},
			|sub| sub.poll_finished(waiter),
		)
	}

	/// The serving route's answer to the subscription; see [`track::Subscriber::poll_answered`].
	pub(super) fn poll_answered(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Position>>> {
		self.poll_copy(waiter, |_| None, |sub| sub.poll_answered(waiter))
	}

	/// What `poll` reads of the serving copy, unless the reader `knows` it already. A failed copy
	/// says nothing while the front may still replace it.
	fn poll_copy<T>(
		&mut self,
		waiter: &kio::Waiter,
		knows: impl Fn(&mut Self) -> Option<T>,
		poll: impl Fn(&mut track::Subscriber) -> Poll<Result<T>>,
	) -> Poll<Result<T>> {
		loop {
			self.sync(waiter);
			if let Some(known) = knows(self) {
				return Poll::Ready(Ok(known));
			}
			let groups = self.groups;
			let concluded = self.route.end();
			if let Some(Some(Err(err))) = concluded {
				return Poll::Ready(Err(err));
			}
			let serving = self.generation;
			if let Some(copy) = self.copies.last_mut().filter(|copy| Some(copy.generation) == serving) {
				match copy.poll_ready(groups, waiter) {
					Poll::Ready(Ok(sub)) => match poll(sub) {
						Poll::Ready(Ok(read)) => return Poll::Ready(Ok(read)),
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

	/// The next run the serving route gave up that `delivered` lacks and no other copy may
	/// still deliver. Only that route's verdicts count, and a route failure is none:
	/// another route may still deliver the group, and a failed group it buffered continues
	/// through its [`Recover`]. A copy it replaced may still deliver what is under its bound,
	/// so a run there waits until that copy no longer feeds.
	pub(super) fn poll_drop(
		&mut self,
		record: &mut Record,
		key_order: bool,
		probe: bool,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		self.collect_drops(key_order, probe, waiter);
		self.next_drop(record, key_order, waiter)
	}

	/// A new upstream subscription can supersede a received stale verdict, leaving those
	/// keys unknown again. Check only when a run may have changed: scanning all received
	/// runs per drop poll would cost quadratic work to drain them.
	fn forget_superseded_drops(&mut self) {
		if self.received.is_empty() {
			return;
		}
		let Some(copy) = self
			.copies
			.last()
			.filter(|copy| Some(copy.generation) == self.generation)
		else {
			return;
		};
		let Sub::Ready(sub) = &copy.sub else { return };
		let current = sub.stale_revision();
		if self.received_checked == Some(current) {
			return;
		}
		self.received_checked = Some(current);
		let mut superseded = Vec::new();
		for run in self.received.iter() {
			superseded.extend(sub.stale_held(run.clone()).gaps(run));
		}
		for run in superseded {
			self.remove_drop(run);
		}
	}

	/// Queue what the serving route gave up since the last look, judging its live edge first
	/// only when `probe`, for a key-order reader when `key_order`.
	pub(super) fn collect_drops(&mut self, key_order: bool, probe: bool, waiter: &kio::Waiter) {
		if !matches!(self.poll_serving(waiter), Poll::Ready(Some(_))) {
			return;
		}
		self.forget_superseded_drops();
		let mut given_up = Vec::new();
		// The serving copy's subscription, borrowed apart from the received runs it checks.
		if let Some((serving, copies)) = self.copies.split_last_mut()
			&& let Sub::Ready(sub) = &mut serving.sub
		{
			if key_order && !std::mem::replace(&mut self.fed, true) {
				sub.feed_fresh_order();
			}
			Verdict::drain(serving, probe, waiter, &mut given_up);
			// The serving subscription starts at the resume point. Only its route's
			// backfills hear the verdicts for the groups below it. Drain what
			// their reads learned without judging the live edge again.
			for copy in copies {
				if copy.fills && copy.track.same_channel(&serving.track) {
					Verdict::drain(copy, false, waiter, &mut given_up);
				}
			}
		}
		for verdict in given_up {
			self.insert_drop(verdict);
		}
	}

	/// The copies that may still deliver a run the serving copy gave up: each one replaced
	/// that still feeds, over the keys under its bound.
	pub(super) fn feeding(&self) -> RangeSet<u64> {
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

	/// Take every run below `below` that `delivered` lacks and was given up, before an ordered read
	/// hands out the group at `below`: passing it counts every key under it as handed out, so no
	/// copy delivers one afterwards and a run left there would never be reported.
	pub(super) fn take_drops_below(
		&mut self,
		below: u64,
		delivered: &Delivered,
	) -> Vec<(std::ops::Range<u64>, track::Hole)> {
		// Only what the serving copy already queued: polling for the serving route here would
		// take a wake meant for the read.
		self.forget_superseded_drops();
		let serving = self.generation;
		let mut bound = None;
		let mut given_up = Vec::new();
		let mut refused = Vec::new();
		if let Some(copy) = self.copies.last_mut().filter(|copy| Some(copy.generation) == serving)
			&& let Sub::Ready(sub) = &mut copy.sub
		{
			bound = sub.max_age_bound();
			let route_failed = sub.route_failed();
			// What its own fills refused, its feed may still deliver, but the read passes it now.
			if !route_failed {
				refused.extend(sub.refused_below(below));
			}
			for (run, hole) in sub.take_queued_drops(below) {
				given_up.extend(Verdict::new(sub, run, hole));
			}
		}
		// A refusal says nothing of a key another route declared skipped.
		for run in refused {
			for open in self.skipped_in(run.clone(), &kio::Waiter::noop()).gaps(&run) {
				given_up.push(Verdict {
					run: open,
					hole: track::Hole::Drop,
					received: false,
				});
			}
		}
		for verdict in given_up {
			self.insert_drop(verdict);
		}
		// As the serving copy judges it: the copy asks upstream no wider than its own bound.
		let budget = self.gap_budget().clamped(bound);
		let (start, end) = self.groups;
		let mut taken = Vec::new();
		for (run, hole) in self.drops.overlapping(&(0..below)) {
			let run = run.start.max(start)..run.end.min(below).min(end.unwrap_or(u64::MAX));
			if run.is_empty() {
				continue;
			}
			// The copy reports both holes it waited out itself and stale verdicts it received
			// upstream. Either is a gap unless the reader has since widened past that budget.
			if let Some(judged) = hole.stale_budget() {
				for (part, within) in budget.runs(run) {
					if within <= judged {
						taken.extend(delivered.gaps(part).map(|gap| (gap, hole.clone())));
					}
				}
			} else {
				taken.extend(delivered.gaps(run).map(|gap| (gap, hole.clone())));
			}
		}
		for (run, _) in &taken {
			self.remove_drop(run.clone());
		}
		let mut lost = self.lost_below(below, delivered);
		for (run, _) in &taken {
			lost.remove(run.clone());
		}
		for run in lost.iter() {
			let key = run.end - 1;
			// Waited out across routes, though the serving copy's own clock for it may be fresh.
			let waited_out = (self.copies.last().map(|copy| copy.track.clone())).is_some_and(|track| {
				let waiter = &kio::Waiter::noop();
				self.owed_in(key..run.end, &track, delivered, waiter).is_empty()
			});
			let hole = match waited_out || self.serving().stale(key, budget.at(key), &kio::Waiter::noop()) {
				true => track::Hole::superseded(),
				false => track::Hole::Drop,
			};
			taken.push((run.clone(), hole));
		}
		taken
	}

	/// The keys below `below` a route change left owed that the reader lacks: those up to the group
	/// the serving copy resumed at, which a backfill or a replaced copy delivers, and every one
	/// while no route replaced a dead copy. The serving copy judges the keys above, but a route that
	/// never held the group it resumed at takes it for history before the track's start. However the read stopped waiting for one, by its
	/// budget, a refusal, or a failure, passing it is a gap. A reader following one live route has
	/// none: its copy judges what it passes.
	fn lost_below(&mut self, below: u64, delivered: &Delivered) -> RangeSet<u64> {
		let Some(copy) = self.copies.last() else {
			return RangeSet::new();
		};
		let end = match copy_failed(&copy.track) {
			true => below,
			false => copy.floor.map_or(0, |floor| floor.saturating_add(1)).min(below),
		};
		let start = delivered.floor().max(self.groups.0);
		if start >= end {
			return RangeSet::new();
		}
		// The track may just start above the keys below: none is lost under the first group the
		// reader knows of, one handed out, one that arrived, even if cut since, or where a live
		// join was placed.
		let first = self.learn_first().into_iter().chain(self.joined()).min().unwrap_or(end);
		if first >= end {
			return RangeSet::new();
		}
		self.open_in(start.max(first)..end, delivered, &kio::Waiter::noop())
	}

	/// Fold what the copies received into [`Self::first`], and return it.
	pub(super) fn learn_first(&mut self) -> Option<u64> {
		let arrived = self.copies.iter().filter_map(|copy| match &copy.sub {
			Sub::Ready(sub) => sub.first_arrived(),
			Sub::Pending(_) => copy.track.first_arrived(),
		});
		self.first = arrived.chain(self.first).min();
		self.first
	}

	/// The lowest group a live join of the reader was placed at.
	fn joined(&mut self) -> Option<u64> {
		self.window();
		(self.mirrored.ranges().iter())
			.filter(|(_, range)| matches!(range.start, track::Start::Live { .. }))
			.filter_map(|(key, _)| self.window.resolved_key(*key))
			.filter(|resolved| resolved.floored)
			.map(|resolved| resolved.start)
			.min()
	}

	/// The next queued run that `record` has not delivered and no other copy may still
	/// deliver. A drop of keys the reader already handed out or passed goes unreported (see
	/// [`Self::passes`]).
	pub(super) fn next_drop(
		&mut self,
		record: &mut Record,
		key_order: bool,
		waiter: &kio::Waiter,
	) -> Poll<(std::ops::Range<u64>, track::Hole)> {
		// A delivered run goes once a scan reaches it, never in a pass over the whole queue:
		// each poll reports one run, so such a pass would cost the queue squared to drain it,
		// and a new reader can be handed one run per cached group and per gap between them.
		while let Some((run, hole)) = (self.drops.first_range_value()).map(|(run, hole)| (run.clone(), hole.clone()))
			&& Self::passes(record, key_order, &run, &hole)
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
			if Self::passes(record, key_order, run, err) {
				passed.push((run.clone(), err.clone()));
				return None;
			}
			let run = run.start.max(start)..run.end.min(end.unwrap_or(u64::MAX));
			if run.is_empty() {
				return None;
			}
			let open = match err {
				track::Hole::Skip => feeding.gaps(&run).next()?,
				// A superseded run an arrival-order reader passed without telling, which `passes`
				// keeps. Any other covered run, such as one clipped to the cap, is no news.
				track::Hole::Old { max_age: None, .. } if !key_order && delivered.covers(run.clone()) => {
					let mut from = run.start;
					std::iter::from_fn(|| {
						let gap = record.first_untold(from..run.end)?;
						from = gap.end;
						Some(gap)
					})
					.find_map(|gap| feeding.gaps(&gap).next())?
				}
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
		// Queued under what the reader asked then, which it may have widened since.
		let (open, err) = match err.stale_budget() {
			Some(_) => {
				let asked = self.asked_budget();
				let ceiling = self.copies.last().and_then(|copy| copy.track.ceiling());
				track::named_settled(&asked, self.max_age_bound, ceiling, open, &err)
			}
			None => (open, err),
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
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(super) fn next_settled_drop(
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
		// A budget fold passes groups without reporting the holes between them.
		// A lowered start still owes those verdicts. The publisher intersects the
		// result with its exact wire record before naming anything.
		let gaps = |run: std::ops::Range<u64>| {
			let folded = delivered.unreported();
			let from = folded.start.clamp(run.start, run.end);
			let to = folded.end.clamp(from, run.end);
			delivered
				.gaps(run.start..from)
				.chain((from < to).then_some(from..to))
				.chain(delivered.gaps(to..run.end))
		};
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
						open = gaps(clipped.clone()).next();
						rest = clipped.end..rest.end;
					}
					open
				}
				// A drop from a copy whose route failed is no verdict, as the drop poll judges it:
				// another route may deliver.
				track::Hole::Drop if route_failed => None,
				_ => gaps(held.clone()).find_map(|gap| feeding.gaps(&gap).next()),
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

	/// The reader's budget clamped to the serving copy's max-age bound, matching what the serving
	/// copy can ask upstream. Retains the last resolved bound while a new route's info is still
	/// resolving, even if the replaced copy has already been let go.
	pub(super) fn gap_budget(&mut self) -> Budget {
		self.asked_budget().clamped(self.max_age_bound)
	}

	/// [`Self::gap_budget`] as the reader asked it, before the bound clamps it, resolving
	/// [`Self::max_age_bound`] on the way.
	fn asked_budget(&mut self) -> Budget {
		if let Some(resolved) = self
			.copies
			.iter()
			.rev()
			.find_map(|copy| copy.track.resolved_max_age_bound())
		{
			self.max_age_bound = resolved;
		}
		let mirrored = self.mirrored.ranges().clone();
		let resolved = {
			let window = self.window();
			window.resolved_by_key()
		};
		let ranges = gap_ranges(&mirrored, &resolved);
		let layers = if let Some(latest_pending) = mirrored
			.iter()
			.filter_map(|(key, range)| (!resolved.contains_key(key)).then(|| range.time()).flatten())
			.max()
		{
			let groups = self
				.copies
				.iter()
				.flat_map(|copy| copy.track.cached_groups(0..latest_pending.saturating_add(1)))
				.collect::<Vec<_>>();
			gap_history_layers(&mirrored, &resolved, groups, self.latest())
		} else {
			Vec::new()
		};
		self.window().budget_of(&ranges).with_layers(layers)
	}

	/// Rejudge stale pending runs, queued copy drops, and (when `withdrawable`) unreturned stale
	/// reports against the current clamped front budget, untelling copies before their next poll
	/// so widened fills ask again.
	pub(super) fn rejudge(&mut self, record: &mut Record, withdrawable: bool) -> RangeSet<u64> {
		if !record.has_stale(withdrawable) && !self.stale_drops {
			self.rejudged = None;
			return RangeSet::new();
		}
		self.sync(&kio::Waiter::noop());
		let budget = self.gap_budget();
		if self
			.rejudged
			.as_ref()
			.is_some_and(|(last, prev)| *prev == withdrawable && *last == budget)
		{
			return RangeSet::new();
		}
		self.rejudged = Some((budget.clone(), withdrawable));
		let mut reopened = record.rejudge(&budget, withdrawable);
		if self.stale_drops {
			let mut has_stale = false;
			let mut drops = Vec::new();
			for (range, hole) in self.drops.iter() {
				let Some(judged) = hole.stale_budget() else {
					continue;
				};
				for (part, within) in budget.runs(range.clone()) {
					if within > judged {
						drops.push(part);
					} else {
						has_stale = true;
					}
				}
			}
			self.stale_drops = has_stale;
			for range in drops {
				self.remove_drop(range.clone());
				for untold in record.untold(range) {
					reopened.insert(untold);
				}
			}
		}
		if reopened.is_empty() {
			return reopened;
		}
		for range in reopened.iter() {
			self.untell(range.clone());
		}
		self.rescan_drops();
		reopened
	}

	/// Record a queued copy drop, marking `stale_drops` and invalidating `rejudged` if a stale
	/// drop enters narrower than the last rejudged budget.
	fn insert_drop(&mut self, Verdict { run, hole, received }: Verdict) {
		match received {
			true => self.received.insert(run.clone()),
			false => self.received.remove(run.clone()),
		}
		if let Some(judged) = hole.stale_budget() {
			self.stale_drops = true;
			if self
				.rejudged
				.as_ref()
				.is_some_and(|(budget, _)| budget.runs(run.clone()).into_iter().any(|(_, within)| within > judged))
			{
				self.rejudged = None;
			}
		}
		self.drops.insert(run, hole);
	}

	/// Forget every copy's report of `range`, so the copy serving when the reader's ranges ask
	/// for it again reports it again: each copy's record would otherwise hold it as reported.
	pub(super) fn untell(&mut self, range: std::ops::Range<u64>) {
		self.remove_drop(range.clone());
		for copy in &mut self.copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.untell(range.clone());
			}
		}
	}

	pub(super) fn rescan_drops(&mut self) {
		for copy in &mut self.copies {
			if let Sub::Ready(sub) = &mut copy.sub {
				sub.rescan_drops();
			}
		}
	}

	/// Forget `run` as queued, received or not.
	pub(super) fn remove_drop(&mut self, run: std::ops::Range<u64>) {
		self.received.remove(run.clone());
		self.drops.remove(run);
		if self.drops.is_empty() {
			self.stale_drops = false;
		}
	}

	/// Whether a queued drop goes unreported, as keys `record` already handed out or passed.
	/// Declared skips never do, even when `delivered` covers them (for example after an
	/// ordered read's `forget_below` or debt compaction), so the logical `reported` map still
	/// receives and coalesces them rather than fragmenting per group. Nor does a superseded
	/// run an arrival-order reader passed without telling, as its budget fold passes the keys
	/// between a lite-05/06 track's groups: a front's copy reads in arrival order, and the
	/// front above it coalesces only what the copy reports, as a plain cursor reports it.
	fn passes(record: &Record, key_order: bool, run: &std::ops::Range<u64>, hole: &track::Hole) -> bool {
		match hole {
			track::Hole::Skip => false,
			_ if !record.delivered.covers(run.clone()) => false,
			track::Hole::Old { max_age: None, .. } if !key_order => record.first_untold(run.clone()).is_none(),
			_ => true,
		}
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
	pub(super) fn pass_drop(
		&mut self,
		record: &mut Record,
		key_order: bool,
		run: std::ops::Range<u64>,
		hole: &track::Hole,
	) {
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
	pub(super) fn poll_serving(&mut self, waiter: &kio::Waiter) -> Poll<Option<&mut track::Subscriber>> {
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
	pub(super) fn set_range(&mut self, start: u64, end: Option<u64>, delivered: &Delivered) {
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
	pub(super) fn backfill(&mut self, lowered: std::ops::Range<u64>, raised: bool, delivered: &Delivered) {
		let Some(end) = self.copies.last().and_then(|newest| newest.floor) else {
			return;
		};
		let lowered = lowered.start..lowered.end.min(end);
		// Raised starts already checked judged coverage. Their folded keys may still need placement.
		if !raised && delivered.covers(lowered.clone()) {
			return;
		}
		let newest = self.copies.last().expect("checked above");
		let (generation, track, harvest) = (newest.generation, newest.track.clone(), newest.harvest.clone());
		// What a backfill of this route already failed to get, it would fail to get again.
		if let Some(refused) = self.refused.as_mut().filter(|refused| refused.generation == generation) {
			if refused.asked.start <= lowered.start && lowered.end <= refused.asked.end {
				return;
			}
			// Its next answer decides afresh.
			refused.lost.remove(lowered.clone());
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
				None => copy.send(&self.mirrored, self.mirrored.ranges().keys().copied()),
				Some(_) => copy.ask_whole(&self.mirrored),
			}
			return;
		}
		kio::sim_sometimes!("a backfill asks a new route for what lies under its resume point");
		let floor = Some(lowered.start);
		let span = Span {
			floor,
			end: Some(lowered.end),
			resume: None,
		};
		let mut copy = Copy {
			joined: self.mirrored.joined,
			generation,
			harvest,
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
			skips_seen: track::SkipsSeen::default(),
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
	pub(super) fn rescan_drains(&mut self, delivered: &Delivered, below: Option<u64>, waiter: &kio::Waiter) {
		let (start, budget) = (self.groups.0, self.mirrored.widest());
		let mut lost = false;
		for index in 0..self.copies.len() {
			let copy = &mut self.copies[index];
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
				let (copy, serving) = (&self.copies[index], self.serving());
				let taking = match &copy.sub {
					Sub::Ready(sub) => Some(sub.taking()),
					Sub::Pending(_) => None,
				};
				(copy.drains.iter())
					.take_while(|key| below.is_none_or(|below| **key < below))
					.filter(|key| !delivered.contains(**key))
					.any(|key| !copy.may_drain(*key, taking.as_ref(), start, budget, &serving, waiter))
			};
			if stopped {
				self.copies[index].drains.clear();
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
	///
	/// Each copy takes back what it settled there too. While the anchor was awaited the fold
	/// covered these keys, so a group a copy offered or a verdict it reported was discarded
	/// here, and a copy that kept them as settled would never offer or report them again: the
	/// reader would wait on them until the track ends. Returns whether any key was taken back.
	pub(super) fn reopen_folded(&mut self, delivered: &mut Delivered) -> bool {
		let reopened = delivered.reopen(self.window().held());
		if reopened.is_empty() {
			return false;
		}
		for run in reopened {
			self.remove_drop(run.clone());
			for copy in &mut self.copies {
				if let Sub::Ready(sub) = &mut copy.sub {
					sub.take_back(run.clone());
				}
				copy.reopen();
			}
		}
		self.rescan_drops();
		true
	}

	/// The parts of `groups` declared skipped right after a group the reader judged, in it or
	/// below: no group starts there, so a route asked for one would send that group again, or
	/// nothing once it ended before the run.
	fn passed_skips(&self, delivered: &Delivered, groups: std::ops::Range<u64>) -> RangeSet<u64> {
		// From the group judged last below `groups`, so a run reaching in is seen from its start.
		let below = groups.start.checked_sub(1).and_then(|key| delivered.last_at(key));
		let from = below.map_or(groups.start, |key| key + 1);
		let follows = |key: u64| key.checked_sub(1).is_some_and(|below| delivered.judged(below..key));
		(self.skipped_in(from..groups.end, &kio::Waiter::noop()).iter())
			.filter(|run| follows(run.start) && run.end > groups.start)
			.map(|run| run.start.max(groups.start)..run.end)
			.collect()
	}

	/// Where a time start at `time`, which the resume point `resumed` raised, is placed without
	/// asking a route, once the reader judged every group from there: at the group handed out
	/// that holds it, when all from that group through `time` is declared skipped and a copy
	/// proves its span reaches `time`. Never at a key declared skipped, which no group starts at.
	/// `None` when only a route can say.
	fn place_raised(&self, delivered: &Delivered, time: u64, resumed: u64) -> Option<u64> {
		let span = time..resumed;
		let judged = delivered.judged(span.clone());
		if !judged && (self.passed_skips(delivered, span.clone()).gaps(&span)).any(|run| !delivered.judged(run)) {
			return None;
		}
		let skipped = |groups: std::ops::Range<u64>| {
			groups.is_empty()
				|| (self
					.skipped_in(groups.clone(), &kio::Waiter::noop())
					.gaps(&groups)
					.next())
				.is_none()
		};
		// A copy may have closed the group without the End another holds, so none may say it stops short.
		let spans = |key: u64| {
			let mut said = (self.copies.iter())
				.filter_map(|copy| copy.track.spans(key, time))
				.peekable();
			said.peek().is_some() && said.all(|spans| spans)
		};
		let read = delivered.read_at(time);
		if let Some(read) = read.filter(|read| *read == time || (skipped(read + 1..time + 1) && spans(*read))) {
			return Some(read);
		}
		// Handed out or passed whole, so none of it goes out wherever the range starts.
		(judged && !skipped(time..time + 1)).then_some(time)
	}

	/// Ask the serving route for the groups below its copy's resume point that the reader
	/// still lacks: a late or reordered one, one in flight on the route it replaced, or one
	/// widened ranges newly cover, as one cursor on the logical track would still get. From
	/// the lowest gap within the reader's ranges, so groups already handed out are not asked
	/// for again below it, past any [`Self::passed_skips`]. A gap past the reader's budget was already
	/// forgotten as handed out.
	/// A time start the resume point raised is asked from its time, so the backfill places it
	/// at the group holding it, as the route would for a plain reader.
	pub(super) fn backfill_gaps(&mut self, delivered: &mut Delivered, waiter: &kio::Waiter) {
		if self.resumed.is_none() {
			return;
		}
		let placed = self.window().floor();
		let raised = self.raised();
		let resumed = self.copies.last().and_then(|copy| copy.floor);
		// A raised start whose groups from its time the reader already holds or passed owes
		// nothing under the resume point: placed here, it hands out what the group holding it
		// would, as none under it goes out.
		let (mut owed, mut settled) = (BTreeMap::new(), BTreeMap::new());
		if let Some(resumed) = resumed {
			for (key, time) in &raised {
				match self.place_raised(delivered, *time, resumed) {
					Some(start) => settled.insert(*key, start),
					None => owed.insert(*key, *time),
				};
			}
			self.unheld = (owed.values().copied())
				.filter(|time| delivered.judged(*time..resumed))
				.collect();
		}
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
		if !settled.is_empty() {
			let placed = (settled.into_iter())
				.map(|(key, start)| {
					let end = self.mirrored.ranges()[&key].end.and_then(|end| end.checked_add(1));
					let floored = true;
					(key, Resolved { start, end, floored })
				})
				.collect();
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
				.filter_map(|key| self.mirrored.ranges().get(key))
				.filter_map(|range| range.time().or(floor))
				.min(),
		}
		.unwrap_or(resumed);
		let from = from.max(self.groups.0);
		// A group a replaced copy drains (see [`Copy::may_drain`]) is that copy's: the serving
		// route is asked from the lowest one none drains.
		let start = self.groups.0;
		let budget = self.mirrored.widest();
		let serving = self.serving();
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
				.position(|(copy, taking)| copy.may_drain(key, taking.as_ref(), start, budget, &serving, waiter))
		};
		let mut left = vec![Vec::new(); self.copies.len()];
		let mut open: RangeSet<u64> = delivered.gaps(from..resumed).collect();
		if !open.is_empty() {
			for run in self.passed_skips(delivered, from..resumed).iter() {
				open.remove(run.clone());
			}
		}
		let open = self.outside_spans(open);
		let lowest = open.iter().find_map(|gap| {
			gap.clone().find(|key| match drains(*key) {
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
			let raised = (self.mirrored.ranges().values())
				.any(|range| range.time().is_some_and(|time| start <= time && time < resumed));
			self.backfill(start..resumed, raised, delivered);
		}
	}

	pub(super) fn latest(&self) -> Option<u64> {
		self.copies.iter().filter_map(|copy| copy.track.latest_key()).max()
	}
}

/// The ranges whose max-age can still judge a group currently held by a copy. Pending time starts
/// are represented by the floor layers below, so their budgets do not cover every older group.
pub(super) fn gap_ranges(
	ranges: &BTreeMap<u64, track::Range>,
	resolved: &BTreeMap<u64, Resolved>,
) -> BTreeMap<u64, track::Range> {
	ranges
		.iter()
		.filter(|(key, range)| resolved.contains_key(key) || range.time().is_none())
		.map(|(key, range)| (*key, *range))
		.collect()
}

/// The history budgets a pending time start still gives from the highest known group at or below
/// its time through the range's end. Groups below that floor are judged by the other ranges alone.
pub(super) fn gap_history_layers(
	ranges: &BTreeMap<u64, track::Range>,
	resolved: &BTreeMap<u64, Resolved>,
	mut groups: Vec<u64>,
	latest: Option<u64>,
) -> Vec<(Duration, Cover)> {
	groups.sort_unstable();
	groups.dedup();
	ranges
		.iter()
		.filter_map(|(key, range)| {
			if resolved.contains_key(key) {
				return None;
			}
			let time = range.time()?;
			let floor = groups
				.partition_point(|group| *group <= time)
				.checked_sub(1)
				.map_or(0, |index| groups[index]);
			let floor = latest
				.filter(|latest| *latest <= time)
				.map_or(floor, |latest| floor.max(latest));
			let end = range.end.unwrap_or(u64::MAX);
			if floor > end {
				return None;
			}
			let mut cover = Cover::default();
			cover.add(floor..=end, 1);
			Some((Duration::MAX, cover))
		})
		.collect()
}
