use super::*;

/// A cached group plus its bookkeeping in the track's `lookup` map.
///
/// Access times and the evictable-population sample live in the group's own
/// `cache::Charge`, so they share the group's lifecycle exactly: an abort from any
/// handle releases the bytes and the sample together.
pub(super) struct Slot {
	pub(super) group: group::Handle,

	// Incarnation stamp, echoed by this slot's arrival entry (if any). A re-served
	// key (an aborted group re-created by the publisher or re-fetched as
	// backfill) gets a fresh stamp, so a historical arrival entry can't resolve to
	// the replacement and deliver it twice or at the wrong position.
	pub(super) stamp: u32,

	// [`TrackState::cached`] once this incarnation was cached.
	pub(super) cached: u64,

	// Whether this incarnation came from the live publisher and can replace older
	// subscription content. Fetch-only backfill stays cached but never anchors drift.
	pub(super) visible: bool,

	// Whether a fill wrote this incarnation, as a lookup's answer its probe places, even one
	// the live feed then takes as its own.
	pub(super) filled: bool,

	// When the group arrived here, before its first frame: the start of the wall clock for
	// the group before it (see [`TrackState::arrival`]). Read on the pool's clock.
	pub(super) arrived: crate::clock::Instant,

	// A fetched copy of a live `group` that the feed started past the frames a fetch
	// asked for. One that runs to the end of the group is served in the live group's
	// place while it lasts; `group` stays the slot, still written by the feed,
	// so an abandoned fetch leaves the group servable rather than gone. Boxed: rare.
	pub(super) head: Option<Box<group::Handle>>,
}

impl Slot {
	/// Whether the live feed's group still holds this slot.
	pub(super) fn is_live(&self) -> bool {
		self.visible && !self.group.is_aborted()
	}

	/// Whether this slot counts as live content: [`Self::is_live`], and its first frame
	/// opened or it finished. A frameless group is handed to readers, but no judgment
	/// counts it until then: not the live edge, a successor, nor the rejoin wait.
	pub(super) fn is_shown(&self) -> bool {
		self.is_live() && self.group.is_started()
	}

	/// Whether this live-feed group bounds the one before it: no failure took it back, so it
	/// is still held or only aged out of the cache, as an ended track's sweep leaves it in
	/// place. Either way it arrived, as an evicted one did (see [`TrackState::departed_above`]).
	pub(super) fn succeeds(&self) -> bool {
		self.visible && (!self.group.is_aborted() || self.group.is_released())
	}

	/// Whether a group-only reader may treat this slot as reaching the original end.
	pub(super) fn serves_end(&self) -> bool {
		let group = self.serving();
		!group.is_aborted() && !group.back_cut()
	}

	/// Whether the arrival walk hands this slot out: the live feed's, and still serving, a
	/// fetched head counting for an aborted live group.
	pub(super) fn is_walked(&self) -> bool {
		self.visible && self.serves_end()
	}

	/// The copy to hand readers: the fetched head while it lasts, else the live group.
	pub(super) fn serving(&self) -> &group::Handle {
		match &self.head {
			Some(head) if !head.is_aborted() && !head.back_cut() => head,
			_ => &self.group,
		}
	}

	/// Whether the copy serving this slot finished, even one a transport bound cut short, so
	/// nothing it promised a reader is still in flight. A fetched head serving the group to
	/// its end is judged in place of the live copy beside it, which may still be written or
	/// may have been cut or evicted. Once no head serves, an aborted live copy holds the end
	/// open: a session that died mid-group delivered less than the end promised. A failed
	/// fetch-only copy holds nothing open, since the feed never promised it.
	pub(super) fn is_settled(&self) -> bool {
		(!self.visible && self.is_aborted()) || self.serving().is_settled()
	}

	/// Where the group ends whole, as any copy that finished it says: a fetched head can
	/// finish it while the live copy is still open or aborted.
	pub(super) fn end(&self) -> Option<u64> {
		self.copies().find_map(group::Handle::end)
	}

	/// The first time no copy of this group places, `None` once one finished; see
	/// [`group::Handle::places`].
	pub(super) fn unplaced_from(&self) -> Option<u64> {
		self.copies()
			.try_fold(0, |from, copy| copy.unplaced_from().map(|own| own.max(from)))
	}

	/// Whether a copy of this group places `time`; see [`group::Handle::places`].
	pub(super) fn places(&self, time: u64) -> bool {
		self.unplaced_from().is_none_or(|from| time < from)
	}

	/// Where a range from `time` starts, this group, at `key`, being the newest starting at or
	/// before it; see [`reached`].
	pub(super) fn reached(&self, key: u64, time: u64) -> u64 {
		reached(key, time, self.end())
	}

	/// Whether a copy finished the group whole, reaching the group's own end rather than a
	/// bound its transport cut it short at.
	pub(super) fn finished_whole(&self) -> bool {
		self.copies().any(|copy| copy.is_settled() && !copy.back_cut())
	}

	/// Every copy this slot holds, the live group first.
	pub(super) fn copies(&self) -> impl Iterator<Item = &group::Handle> {
		std::iter::once(&self.group).chain(self.head.as_deref())
	}

	/// Whether every copy is gone, so the slot has nothing left to serve.
	pub(super) fn is_aborted(&self) -> bool {
		self.copies().all(group::Handle::is_aborted)
	}

	/// Whether the feed delivered this group and every copy of it was given up for now,
	/// rather than released by cache policy: lost to the cache, as an evicted group is, so a
	/// reader still owed it asks for it again.
	pub(super) fn is_abandoned(&self) -> bool {
		self.visible && self.is_aborted() && !self.copies().any(group::Handle::is_released)
	}

	/// The mean access over copies still held, weighed the way each one samples the
	/// pool's average: a maximum would sit above the mean forever, so a lone slot with
	/// two copies could never be evicted.
	pub(super) fn cache_accessed(&self) -> u64 {
		let (sum, count) = self
			.copies()
			.filter(|group| !group.is_aborted())
			.fold((0u128, 0u128), |(sum, count), group| {
				(sum + group.cache_accessed() as u128, count + 1)
			});
		(sum / count.max(1)) as u64
	}

	/// The bytes every copy holds, all freed together.
	pub(super) fn cache_size(&self) -> u64 {
		let mut size = self.group.cache_size();
		if let Some(head) = &self.head {
			size += if head.same_content(&self.group) {
				head.delivery_size()
			} else {
				head.cache_size()
			};
		}
		size
	}

	/// Whether every copy still held sat idle past the scan's expiry window. Asks
	/// each one, so a cleanup scan dates them all.
	pub(super) fn is_expired(&self, scan: &ExpiryScan) -> bool {
		let idle = |group: &group::Handle| {
			group
				.cache_accessed_tick(scan.gc.then_some(scan.now))
				.is_some_and(|tick| scan.now.saturating_sub(tick) > scan.max_ticks)
		};
		let mut expired = true;
		// Not `all`, which stops at the first live copy and leaves the rest undated.
		for group in self.copies().filter(|group| !group.is_aborted()) {
			expired &= idle(group);
		}
		expired
	}

	/// Enter every copy into the evictable population, so the pool's access average
	/// samples whichever one readers use.
	pub(super) fn cache_demote(&self) {
		for group in self.copies() {
			group.cache_demote();
		}
	}

	/// The checked start of whichever copy began at frame 0.
	pub(super) fn bound(&self) -> Option<Timestamp> {
		self.copies().find_map(group::Handle::bound)
	}

	/// Abort every copy this slot holds.
	pub(super) fn abort(&self, abort: impl Into<group::Abort>) {
		let abort = abort.into();
		for group in self.copies() {
			let _ = group.close_aborted(abort.clone());
		}
	}
}

/// Heap the track keeps per cached group, excluding the group itself
/// ([`group::CACHE_OVERHEAD`]).
///
/// One [`Slot`] under its key in `lookup`, its key in `visible`, its start in
/// `starts` once frame 0 arrives, a hint in each of `arrival` and `eviction.order`, plus at most one
/// group let go of above it in `eviction.departed`. Doubled
/// because the containers run half empty in the worst case: a
/// `BTreeMap` node sits between half and fully packed, and a `VecDeque` holds up to
/// twice the entries in it. Half of [`cache::ENTRY_OVERHEAD`]; see it for why this is
/// derived rather than measured.
pub(in super::super) const CACHE_OVERHEAD: u64 = 2
	* (2 * size_of::<u64>()
		+ size_of::<Slot>()
		+ size_of::<(u64, Timestamp)>()
		+ size_of::<Arrived>()
		+ size_of::<(u64, u32)>()
		+ size_of::<(u64, Departed)>()) as u64;

/// Heap the track keeps per run of its drop set: the run and its reason in `drops.map`, at most
/// one coalesced run in each of `drops.keys` and `drops.gone`, and its two entries in `drops.changes`. Doubled for half-full `BTreeMap` nodes, as
/// [`CACHE_OVERHEAD`] is. Billed to the pool, so a peer fragmenting its drops into runs costs
/// what the cache would hold, never more.
pub(in super::super) const RUN_OVERHEAD: u64 = 2
	* (size_of::<(ops::Range<u64>, Hole)>()
		+ 2 * size_of::<ops::Range<u64>>()
		+ size_of::<(u64, (u64, u64))>()
		+ size_of::<(u64, u64)>()) as u64;

/// Where a range from `time` starts, the group at `key` being the newest starting at or before
/// it and `end` where it ended whole, if it did: there, unless it ended at or before the time,
/// then at its End, so at the next group, since no group contains a time past a whole group's
/// span. A time at the group's start names it whatever its End.
pub(super) fn reached(key: u64, time: u64, end: Option<u64>) -> u64 {
	match end {
		Some(end) if time > key && end <= time => end.max(key.saturating_add(1)),
		_ => key,
	}
}

/// Heap the track keeps per entry of its drop set's expiry index, `drops.born`, doubled as
/// [`RUN_OVERHEAD`] is.
pub(in super::super) const BORN_OVERHEAD: u64 = 2 * size_of::<(ops::Range<u64>, u64)>() as u64;

/// The groups this hop holds, for resolving range starts: ordered lookups in the cache, so no
/// query walks more than the groups it answers.
impl Holdings for TrackState {
	fn looks_up(&self) -> bool {
		// A received copy's handler is its session, which fetches by group alone.
		!self.cache_state().upstream.anchors.received() && self.cache_state().fills.read().has_handlers()
	}

	fn containing(&self, time: u64, budget: Duration) -> Containing {
		if self.cache_state().upstream.starts_at_keys {
			return Containing::At(time);
		}
		if self.cache_state().upstream.anchors == Anchors::Wire {
			return self.containing_received(time, budget);
		}
		match self.cache_state().lookup.range(..=time).next_back() {
			// A live group the cache let go of between them starts after it, so this one does
			// not contain the time: a range from it starts there, though nothing is held. A
			// handler that looks it up finds it from the group held instead, as for any group
			// the cache let go of.
			Some((&key, _))
				if !self.looks_up()
					&& let Some((gone, _)) = self.departed_above(key, &Servable::ALL, None)
					&& gone <= time =>
			{
				Containing::At(gone)
			}
			Some((&key, slot)) => Containing::At(slot.reached(key, time)),
			// Every key at or before it is gone, so whichever group held it will never arrive.
			None if self.dropped_cover(0..time.saturating_add(1)) => Containing::Before,
			None if self.cache_state().lookup.is_empty() => Containing::Unknown,
			None => Containing::Before,
		}
	}

	/// Only times [`Self::containing`] can't place, but those `time_starts` places directly.
	fn unplaced(&self) -> Option<Unplaced> {
		let none = Unplaced::NONE;
		// The times at or after `from` whose keys from `from` through them drops do not all
		// cover. As in `dropped_cover`, the last time checks the keys below it only, so a run
		// from the last key covers nothing and leaves nothing unplaced.
		let uncovered = |from: u64| match self.cache_state().drops.keys.get(&from) {
			_ if from == u64::MAX => none.clone(),
			Some(run) if run.end == u64::MAX => none.clone(),
			Some(run) => run.end..=u64::MAX,
			None => from..=u64::MAX,
		};
		let [below, above] = if self.cache_state().upstream.starts_at_keys {
			[none.clone(), none]
		} else {
			match (
				self.cache_state().lookup.first_key_value(),
				self.cache_state().lookup.last_key_value(),
			) {
				// Before any group, only a time whose keys down to 0 were all dropped is placed.
				(None, _) | (_, None) => [uncovered(0), none],
				(Some(_), Some(_)) if self.cache_state().upstream.anchors != Anchors::Wire => [none.clone(), none],
				// A copy places a time below its groups only once the keys down to 0 were
				// dropped, and one above them only once the keys down to the newest were.
				(Some((&first, _)), Some((&last, slot))) => {
					let below = uncovered(0);
					let below = *below.start()..=(*below.end()).min(first.saturating_sub(1));
					let below = match first {
						0 => none.clone(),
						_ => below,
					};
					// Past the newest group, a time is unplaced until the drops reach it, and past
					// that group's newest frame until it finishes.
					let above = match last.checked_add(1) {
						Some(next) => {
							let drops = uncovered(TrackState::past_span(last, slot));
							match slot.unplaced_from().map(|from| from.max(next)) {
								None => drops,
								Some(from) if drops.is_empty() => from..=u64::MAX,
								Some(from) => from.min(*drops.start())..=u64::MAX,
							}
						}
						None => none,
					};
					[below, above]
				}
			}
		};
		Some(Unplaced {
			runs: [below, above, Unplaced::NONE, Unplaced::NONE],
			mark: self.cache_state().upstream.placing,
		})
	}

	fn next_start(&self, from: u64) -> Option<u64> {
		self.cache_state().lookup.range(from..).next().map(|(&key, _)| key)
	}

	fn containing_live(&self, time: u64, budget: Duration) -> Containing {
		match self.cache_state().lookup.range(..=time).next_back() {
			Some((_, slot)) if slot.filled => Containing::Unknown,
			_ => self.containing(time, budget),
		}
	}

	fn complete(&self) -> bool {
		// A finished lite-07 copy still served takes what it can't place from its upstream,
		// which its session asks (see [`Subscriber::asks`]).
		self.outcome.is_final()
			&& !(self.cache_state().upstream.anchors == Anchors::Wire && self.cache_state().fills.read().has_handlers())
	}

	/// In media time, from the newest frame held, or the newest group still served when it
	/// starts later, never a group given up, as a time the window resolves like any range start;
	/// on a scale-less track, by arrival on this hop's clock, as expiry measures it.
	///
	/// A received lite-07 copy places it only where its upstream answered a range asking the
	/// same join (see [`Self::answered_join`]): the live edge is the upstream's, which no group held
	/// here measures, and a start past groups a narrower `max` expired would skip groups this
	/// reader still wants. Otherwise it waits on its upstream, which its session asks with a range
	/// of its own, until the copy completes: a session settles a lite-07 copy's tail only once
	/// every range it asked is answered. Another copy whose wire reports where its ranges start,
	/// or a lite-07 copy once complete, places it only where the groups it holds prove, and waits
	/// otherwise, until its end is declared and settled: then the join resolves as a time start.
	///
	/// An idle copy waits as [`Self::latest_live`] does: what an ended feed left measures no
	/// live edge, and the groups it missed since leave a hole the next feed may not fill.
	fn join(&self, min: Option<Duration>, end: Option<u64>, budget: Duration, since: u64) -> Join {
		// Once the copy completes, nothing more is answered: it places as the groups held
		// measure it, unless an answer already named a group (see `Window::place_range`).
		if self.joins_answered() {
			return match self.join_answer(min, end, budget, since) {
				Some(answer) => answer.start.map_or(Join::Empty, Join::Group),
				None => Join::Unknown,
			};
		}
		if !self.readable() {
			return Join::Unknown;
		}
		let oldest = || self.walked(..).next().map(|(&key, _)| Join::Group(key));
		let Some(info) = self.info.as_ref() else {
			return Join::Unknown;
		};
		let wire = self.cache_state().upstream.anchors == Anchors::Wire;
		// Nothing more arrives, so the read ends as the groups held stand, as the arrival walk
		// ends it: every group below the end arrived, even one still filling.
		let ended = self.outcome.is_final() || self.is_complete();
		let Some(scale) = info.timescale else {
			let aged = min.and_then(|min| self.walked(..).rev().find(|(_, slot)| self.aged(slot.arrived, min)));
			return match aged {
				Some((&key, _)) => Join::Group(key),
				// This copy's arrivals don't reach back that far yet, but its upstream's may. One with
				// no lag limit, which no arrival ever reaches, waits only on an upstream that answers
				// joins, whose answer may still land until the read ends.
				None if wire && (min.is_some() || (self.cache_state().upstream.answers_joins && !ended)) => {
					Join::Unknown
				}
				// It reaches back past every arrival, so it starts where a time start from 0
				// does, taking a lower group that arrives late as the oldest group would. On a copy
				// that asks upstream for any lower group the copy lacks, as on a timed track.
				None => Join::Time(0),
			};
		};
		// The newest group's newest frame, held, expired in place by an ended track's sweep, or
		// let go of by the cache: its publisher reached it. An older group's later frames don't
		// move it, held or not.
		// Held or released alike, down to the first that presents a frame: a group with none,
		// still cached or not, measures nothing, as `live_edge` skips it.
		let expired = self
			.cache_state()
			.lookup
			.iter()
			.rev()
			.filter(|(_, slot)| slot.succeeds() && slot.group.is_started())
			.find_map(|(&key, slot)| Some((key, slot.group.latest().or_else(|| self.started_at(slot))?)));
		let newest = self
			.live_edge(&Servable::ALL)
			.map(|edge| (edge.key, edge.timestamp))
			.into_iter()
			.chain(expired)
			.chain(self.cache_state().eviction.departed_edge)
			.reduce(|held, gone| if gone > held { gone } else { held })
			.and_then(|(_, edge)| edge.convert(scale).ok())
			.map(Timestamp::value);
		// Rounded up to whole ticks, so the start is never newer than the lag allows; one past
		// every timestamp, or with no lag limit, reaches back to the oldest group.
		let back = min.map_or(u64::MAX, |min| {
			u64::try_from(
				min.as_nanos()
					.saturating_mul(u128::from(scale.as_u64()))
					.div_ceil(1_000_000_000),
			)
			.unwrap_or(u64::MAX)
		});
		if self.cache_state().upstream.anchors == Anchors::Refused || self.cache_state().upstream.starts_at_keys {
			// Keys that aren't times: by when each group's first frame presented. No group
			// presents before time 0, so a join reaching back that far starts as the oldest group
			// does, taking a lower group that arrives late rather than starting at the oldest group
			// this hop happens to hold. One with no lag limit needs no frame to measure it by, so
			// groups whose frames are still on their way place it all the same.
			let target = match newest {
				_ if min.is_none() => 0,
				Some(newest) => newest.saturating_sub(back),
				// No frame measures the edge yet, and the read ends before one must: it starts at
				// the oldest group held.
				None if ended => 0,
				None => return Join::Unknown,
			};
			if target == 0 {
				return Join::Oldest;
			}
			let started = |slot: &Slot| {
				self.started_at(slot)
					.and_then(|start| start.convert(scale).ok())
					.is_some_and(|start| start.value() <= target)
			};
			let key = self.walked(..).rev().find(|(_, slot)| started(slot));
			return key
				.map(|(&key, _)| Join::Group(key))
				.or_else(oldest)
				.unwrap_or(Join::Unknown);
		}
		// Keys are group starts, so the newest group held starts no later than the edge, and
		// on a copy so does the newest group its upstream answered with: one still filling in
		// older groups measures from where its upstream's feed is, not from them.
		let held = self.walked(..).next_back().map(|(&key, _)| key);
		let answered = match self.cache_state().upstream.feed {
			Feed::Live { edge, .. } if wire => edge,
			_ => None,
		};
		let Some(edge) = newest.max(held).max(answered) else {
			return Join::Unknown;
		};
		let target = edge.saturating_sub(back);
		// No group starts before time 0, so a join reaching back that far starts where a time
		// start from 0 does, whatever a copy holds.
		if target == 0 || !wire || self.containing_received(target, budget) != Containing::Unknown {
			return Join::Time(target);
		}
		// Groups never overlap in time, so one held starting by the target with a frame at or
		// past it contains it: every later group starts after that frame.
		let holder = self.walked(..=target).next_back();
		let through = |slot: &Slot| slot.group.latest().and_then(|latest| latest.convert(scale).ok());
		match holder {
			Some((&key, slot)) if through(slot).is_some_and(|through| through.value() >= target) => Join::Group(key),
			// Once every group below the declared end arrived or was given up, the edge is final
			// and no more groups will prove it: a time start asks upstream.
			_ if ended => Join::Time(target),
			_ => Join::Unknown,
		}
	}

	fn answers_joins(&self) -> bool {
		self.joins_answered()
	}

	fn answered_join(
		&self,
		min: Option<Duration>,
		end: Option<u64>,
		budget: Duration,
		since: u64,
	) -> Option<Option<u64>> {
		Some(self.join_answer(min, end, budget, since)?.start)
	}

	fn never_produced(&self, keys: ops::Range<u64>) -> bool {
		// Skip runs coalesce, so a gap between two held groups is one run unless the cache
		// evicted a group inside it.
		keys.is_empty()
			|| self
				.cache_state()
				.drops
				.map
				.get_key_value(&keys.start)
				.is_some_and(|(run, hole)| *hole == Hole::Skip && run.end >= keys.end)
	}
}

/// The heads lent to a copy for the groups its readers resumed it at, by key, each held as a
/// failed copy's head is (see [`group::Handoff::lent`]); see [`Consumer::lend_head`].
#[derive(Default)]
pub(super) struct Lent {
	pub(super) loans: BTreeMap<u64, Arc<group::Handoff>>,
	/// How many loans it holds before it next forgets those the pool reclaimed: twice what
	/// the last pass kept, so a pass costs no more than the loans added since.
	pub(super) prune_at: usize,
}

impl Lent {
	/// Hold `head` for group `key`, billed to `cache`. Of two loans for one group the longer
	/// stands.
	pub(super) fn lend(&mut self, key: u64, head: &Arc<group::Head>, cache: &Arc<cache::Track>) {
		let held = |head: &group::Head| head.frames_from_first().unwrap_or_default();
		let standing = self.loans.get(&key).and_then(|loan| loan.head());
		if standing.is_some_and(|slot| held(&slot) >= held(head)) {
			return;
		}
		// Forget the loans the pool reclaimed, so the map grows no further than twice the loans
		// it bills, however many groups readers resume a copy at that never arrive.
		if self.loans.len() >= self.prune_at {
			self.loans.retain(|_, loan| loan.head().is_some());
			self.prune_at = 2 * self.loans.len() + 1;
		}
		if let Some(loan) = group::Handoff::lent(head.clone(), cache) {
			self.loans.insert(key, loan);
		}
	}

	/// The head lent for group `key`, unless its pool reclaimed it.
	pub(super) fn take(&mut self, key: u64) -> Option<Arc<group::Head>> {
		self.loans.remove(&key)?.head()
	}

	/// The head lent for group `key`, left in place, unless its pool reclaimed it.
	pub(super) fn peek(&self, key: u64) -> Option<Arc<group::Head>> {
		self.loans.get(&key)?.head()
	}

	pub(super) fn retain(&mut self, keep: impl Fn(u64) -> bool) {
		self.loans.retain(|key, _| keep(*key));
	}
}
