use super::*;

/// A cached group plus its bookkeeping in the track's `lookup` map.
///
/// Access times and the evictable-population sample live in the group's own
/// `cache::Charge`, so they share the group's lifecycle exactly: an abort from any
/// handle releases the bytes and the sample together.
pub(super) struct Slot {
	pub(super) group: group::Handle,

	// An archive dates a cached copy by its storage object, independently of arrival here.
	#[cfg(feature = "_archive")]
	pub(super) expires: Option<kio::clock::Wall>,

	// What the archive's table says of the group, before its payload was read here.
	#[cfg(feature = "_archive")]
	pub(super) stored: Option<Stored>,

	// Incarnation stamp, echoed by this slot's arrival entry (if any). A re-served
	// key (an aborted group re-created by the publisher or re-fetched as
	// backfill) gets a fresh stamp, so a historical arrival entry can't resolve to
	// the replacement and deliver it twice or at the wrong position.
	pub(super) stamp: u32,

	// [`CacheState::cached`] once this incarnation was cached.
	pub(super) cached: u64,

	// Whether this incarnation came from the live publisher and can replace older
	// subscription content. Fetch-only backfill stays cached but never anchors drift.
	pub(super) visible: bool,

	// When the group arrived here, before its first frame: the start of the wall clock for
	// the group before it (see [`CacheState::arrival`]). Read on the pool's clock.
	pub(super) arrived: crate::clock::Instant,

	// When the group first arrived, on an earlier copy that got it whole. It only judges the group
	// before this one: this copy's own freshness counts from `arrived`.
	pub(super) carried: Option<crate::clock::Instant>,

	// Whether this incarnation of a received copy sat here whole for the track's max age with
	// nothing to judge it by, before a feed or a successor could again: a new read asks upstream
	// for it (see [`TrackState::mark_lapsed`]).
	pub(super) lapsed: bool,

	// A fetched copy of a live `group` that the feed started past the frames a fetch
	// asked for. One that runs to the end of the group is served in the live group's
	// place while it lasts; `group` stays the slot, still written by the feed,
	// so an abandoned fetch leaves the group servable rather than gone. Boxed: rare.
	pub(super) head: Option<Box<group::Handle>>,
}

/// What an archive stores of an open group, ahead of the frames written here.
#[cfg(feature = "_archive")]
#[derive(Clone, Copy)]
pub(super) struct Stored {
	/// The newest frame's timestamp.
	pub(super) latest: Timestamp,
	/// Where the group ends, once stored whole.
	pub(super) end: Option<u64>,
}

/// Where a group on a timed track starts presenting, and what holds it.
#[derive(Clone, Copy)]
pub(super) struct Stamp {
	/// In the track's timescale, which every frame is written at.
	pub(super) at: u64,
	pub(super) from: StampFrom,
}

/// What a [`Stamp`] lasts as long as.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StampFrom {
	/// The cached slot at the key.
	Held,
	/// A live group that left the cache.
	Departed,
	/// A fetched copy whose key proves its start. It outlives the slot, since abandoning the
	/// fetch must not make the groups below look fresh again.
	Fetched,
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
		self.visible && self.bounds()
	}

	/// When this group superseded the one before it: its first arrival here, even on an earlier copy.
	pub(super) fn superseded_at(&self) -> crate::clock::Instant {
		self.carried.unwrap_or(self.arrived)
	}

	/// [`Self::succeeds`], counting a fetched copy too: its start bounds the reach of the group
	/// before it, though it starts no wall clock.
	pub(super) fn bounds(&self) -> bool {
		!self.group.is_aborted() || self.group.is_released()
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

	/// Where the group's span ends: [`Self::finished_end`], or where an archive says it will. No
	/// other group starts before it, though this copy may not hold the group whole.
	pub(super) fn end(&self) -> Option<u64> {
		let end = self.finished_end();
		#[cfg(feature = "_archive")]
		let end = end.or(self.stored.and_then(|stored| stored.end));
		end
	}

	/// The live group's newest timestamp, or that of the newest frame an archive says it stores.
	pub(super) fn latest(&self) -> Option<Timestamp> {
		let latest = self.group.latest();
		#[cfg(feature = "_archive")]
		let latest = match self.stored {
			Some(stored) if latest.is_none_or(|latest| latest < stored.latest) => Some(stored.latest),
			_ => latest,
		};
		latest
	}

	/// Where the group ends whole, as any copy that finished it says: a fetched head can
	/// finish it while the live copy is still open or aborted.
	pub(super) fn finished_end(&self) -> Option<u64> {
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

	/// Whether a copy holds the group whole, every frame from its first to its end still held,
	/// as a read nothing can fill takes it.
	pub(super) fn holds_whole(&self) -> bool {
		self.copies()
			.any(|copy| copy.finished_holding(group::Bounds::default()))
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
		self.visible && self.has_failed()
	}

	/// Whether every copy failed or was given up, the feed's or a fill's, rather than released by
	/// cache policy.
	pub(super) fn has_failed(&self) -> bool {
		self.is_aborted() && !self.copies().any(group::Handle::is_released)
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
/// One [`Slot`] under its key in `lookup`, its key in `visible`, its stamp and, above
/// it in `stamps`, one departed and one fetched, a hint in each of `arrival` and `eviction.order`, plus at most one
/// group let go of above it in `eviction.departed`. Doubled
/// because the containers run half empty in the worst case: a
/// `BTreeMap` node sits between half and fully packed, and a `VecDeque` holds up to
/// twice the entries in it. Half of [`cache::ENTRY_OVERHEAD`]; see it for why this is
/// derived rather than measured.
pub(in super::super) const CACHE_OVERHEAD: u64 = 2
	* (2 * size_of::<u64>()
		+ size_of::<Slot>()
		+ 3 * size_of::<(u64, Stamp)>()
		+ size_of::<Arrived>()
		+ size_of::<(u64, u32)>()
		+ size_of::<(u64, Departed)>()) as u64;

/// Heap the track keeps per run of its drop set: the run and its reason in `drops.map`, at most
/// one coalesced run in each of `drops.keys`, `drops.gone`, and `drops.old`, and its two entries
/// in `drops.changes`. Doubled for the spare room a window or a half-full `BTreeMap` node keeps, as
/// [`CACHE_OVERHEAD`] is. Billed to the pool only for stale runs. Final runs have their own count
/// bound.
pub(in super::super) const RUN_OVERHEAD: u64 = 2
	* (size_of::<(ops::Range<u64>, Hole)>()
		+ 3 * size_of::<ops::Range<u64>>()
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

/// Heap the track keeps per entry of either expiry index, doubled as
/// [`RUN_OVERHEAD`] is.
pub(in super::super) const BORN_OVERHEAD: u64 = 2 * size_of::<(ops::Range<u64>, u64)>() as u64;

/// The groups this hop holds, for resolving range starts: ordered lookups in the cache, so no
/// query walks more than the groups it answers.
impl Holdings for TrackState {
	fn looks_up(&self) -> bool {
		// A received copy's handler is its session, which fetches by group alone.
		!self.data.upstream.anchors.received() && self.data.fills.read().has_handlers()
	}

	fn containing(&self, time: u64, _: Duration) -> Containing {
		if self.data.upstream.starts_at_keys {
			return Containing::At(time);
		}
		if self.data.upstream.anchors == Anchors::Wire {
			return self.containing_received(time);
		}
		match self.data.lookup.range(..=time).next_back() {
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
			None if self.data.lookup.is_empty() => Containing::Unknown,
			None => Containing::Before,
		}
	}

	fn cutoff(&self, latest: u64, budget: Duration) -> Option<u64> {
		let scale = self.timescale()?;
		if !self.looks_up()
			|| self.data.upstream.starts_at_keys
			|| self.data.upstream.anchors == Anchors::Refused
			|| budget == Duration::MAX
		{
			return None;
		}
		// Never past the track's max age, which clamps every budget.
		let budget = self.max_age_bound().map_or(budget, |bound| bound.min(budget));
		// The edge expiry judged by as the join was made, wherever a range ends: the newest frame
		// presented through the latest group then, so an aborted or empty one moves neither, nor
		// does what landed before the join first reads. With none held, where the latest starts.
		let through = Servable {
			end: latest.checked_add(1),
		};
		let edge = (self.live_edge(&through))
			.and_then(|edge| edge.timestamp.convert(scale).ok())
			.map_or(latest, |newest| newest.value());
		// Rounded up, so the group right at the budget is looked up too.
		let ticks = budget
			.as_nanos()
			.saturating_mul(scale.as_u64().into())
			.div_ceil(1_000_000_000);
		Some(edge.saturating_sub(ticks.try_into().unwrap_or(u64::MAX)))
	}

	/// Only times [`Self::containing`] can't place, but those `time_starts` places directly.
	fn unplaced(&self) -> Option<Unplaced> {
		let none = Unplaced::NONE;
		// Use the same proof as containing: on a wire copy only skips rule out group starts.
		// The last time checks only the keys below it, as in dropped_cover.
		let uncovered = |from: u64| {
			let end = if self.data.upstream.anchors == Anchors::Wire {
				self.skip_end(from)
			} else {
				self.data.drops.cover(from).map(|run| run.end)
			};
			match end.unwrap_or(from) {
				u64::MAX => none.clone(),
				start => start..=u64::MAX,
			}
		};
		let [below, above] = if self.data.upstream.starts_at_keys {
			[none.clone(), none]
		} else {
			match (self.data.lookup.first_key_value(), self.data.lookup.last_key_value()) {
				// Before any group, the proof must reach all the way down to 0.
				(None, _) | (_, None) => [uncovered(0), none],
				(Some(_), Some(_)) if self.data.upstream.anchors != Anchors::Wire => [none.clone(), none],
				// A copy places a time below its groups only once the keys down to 0 were
				// skipped, and one above them only once the keys down to the newest were.
				(Some((&first, _)), Some((&last, slot))) => {
					let below = uncovered(0);
					let below = *below.start()..=(*below.end()).min(first.saturating_sub(1));
					let below = match first {
						0 => none.clone(),
						_ => below,
					};
					// Past the newest group, a time is unplaced until the skips reach it, and past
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
			mark: self.data.upstream.placing,
		})
	}

	fn next_start(&self, from: u64) -> Option<u64> {
		self.data.lookup.range(from..).next().map(|(&key, _)| key)
	}

	fn complete(&self) -> bool {
		// A finished lite-07 copy still served takes what it can't place from its upstream,
		// which its session asks (see [`Subscriber::asks`]).
		self.outcome.is_final()
			&& !(self.data.upstream.anchors == Anchors::Wire && self.data.fills.read().has_handlers())
	}

	/// A lite-07 copy holds only the groups its feed brought, so its upstream says which is the
	/// oldest, and it reaches back over what it holds only once nothing more can say.
	fn reach(&self, end: Option<u64>) -> Reach {
		match self.data.upstream.oldest {
			Some(oldest) if oldest.covers(end) => Reach::Upstream(oldest.group),
			_ if self.awaits_oldest() => Reach::Unknown,
			// Groups keyed by sequence say nothing of when one still to come below those held presents.
			_ if self.timescale().is_some()
				&& (self.data.upstream.anchors == Anchors::Refused || self.data.upstream.starts_at_keys) =>
			{
				Reach::Held(None)
			}
			_ => Reach::Held(Some(self.past_departures())),
		}
	}

	fn awaits_latest(&self, end: Option<u64>) -> bool {
		self.awaits_latest(end) || self.tail_asks().next().is_some()
	}

	fn never_produced(&self, keys: ops::Range<u64>) -> bool {
		// Adjacent skips coalesce even when they came from different sources.
		keys.is_empty() || self.skip_end(keys.start).is_some_and(|end| end >= keys.end)
	}

	fn gone(&self, keys: ops::Range<u64>) -> bool {
		self.gone_cover(keys)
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
	/// Whether a head of `extent` would be held for group `key`: of two loans for one group
	/// the longer stands, and `cache` must have room to bill it.
	pub(super) fn wants(&self, key: u64, extent: &group::Extent, cache: &cache::Track) -> bool {
		let held = |extent: &group::Extent| extent.frames_from_first().unwrap_or_default();
		let standing = self.loans.get(&key).and_then(|loan| loan.extent());
		standing.is_none_or(|loan| held(&loan) < held(extent)) && cache.fits(extent.bytes)
	}

	/// Hold `head` for group `key`, billed to `cache`, if it [`Self::wants`] it.
	pub(super) fn lend(&mut self, key: u64, head: &Arc<group::Head>, cache: &Arc<cache::Track>) {
		if !self.wants(key, &head.extent, cache) {
			return;
		}
		// Forget the loans the pool reclaimed, so the map grows no further than twice the loans
		// it bills, however many groups readers resume a copy at that never arrive.
		if self.loans.len() >= self.prune_at {
			self.loans.retain(|_, loan| loan.extent().is_some());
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
