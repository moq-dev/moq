//! Coalescing route-event delivery state, update quarantine, and `Routes` stream.

use super::*;

/// A retraction's quarantine, keyed by prefix in its [`Routes`]: the
/// retracted route's publisher (none for an anonymous route, which holds
/// nothing), identity, epoch, and rank, and when the quarantine ends.
#[derive(Clone)]
pub(super) struct Quarantine {
	held: Held,
	publisher: Option<Hop>,
	identity: (Identity, u64),
	rank: (Cost, usize),
}

impl Quarantine {
	/// Whether `meta` could be a stale path to the retracted publisher: the same
	/// first hop, identity (see [`lite06_churn::same_stream`]) and epoch, ranked
	/// strictly worse. A republish ranks the same and a restart carries a new identity
	/// or epoch, so neither waits.
	fn holds(&self, meta: &RouteMeta) -> bool {
		lite06_churn::hunts(&meta.0, meta.6)
			&& self.publisher.is_some_and(|hop| meta.0.iter().next() == Some(&hop))
			&& lite06_churn::same_stream(&meta.3, &self.identity.0)
			&& meta.4 == self.identity.1
			&& (meta.1, meta.0.len()) > self.rank
	}
}

/// What a [`Routes`] last delivered as an announce at a prefix.
pub(super) struct Delivered {
	pub(super) identity: Identity,
	/// The publisher and rank, which tell a hop chain's fall back onto a worse session's
	/// path from a restart; see [`lite06_churn::falls_back`].
	pub(super) publisher: Option<Hop>,
	pub(super) rank: (Cost, usize),
	/// Whether the cursor delivered the route draining; see [`Delivered::drains`].
	draining: bool,
}

impl Delivered {
	fn new(meta: &RouteMeta) -> Self {
		Self {
			identity: meta.3.clone(),
			publisher: lite06_churn::publisher(&meta.0),
			rank: (meta.1, meta.0.len()),
			draining: draining(meta),
		}
	}

	/// Whether `meta` is the route starting to drain, which the update hold never delays: it
	/// damps path hunting, which a drain is not, and a peer closing within the hold would
	/// end the route before the cursor's reader learned it drains.
	fn drains(&self, meta: &RouteMeta) -> bool {
		!self.draining && draining(meta)
	}
}

/// Whether a cursor delivers `meta` draining.
pub(super) fn draining(meta: &RouteMeta) -> bool {
	meta.9.0
}

/// A pending update's hold, kept with it in its [`Routes`]'s queue.
///
/// A consumer reads the origin's clock outside the driver, where it holds the
/// driver's last reading, not the time the update arrived. So a hold first waits
/// for the driver's next reading (armed a nanosecond past the stale one, which
/// wakes the driver at once), and counts from there.
#[derive(Clone, Copy, PartialEq)]
pub(super) enum Held {
	Anchoring(Instant),
	Until(Instant),
}

/// One coalesced update queued for an `Routes`.
///
/// At most one entry exists per prefix, so a slow consumer's pending set is
/// bounded by the number of distinct prefixes. A metadata change on a live route
/// overwrites the pending `Announce` (or is delivered as another active update),
/// a pending `Restart` stays one until delivered whatever metadata follows it,
/// and `UnannounceAnnounce` preserves a real retract-then-announce key.
enum PendingUpdate {
	Announce(RouteMeta),
	/// Another identity replaces the one the consumer holds (`old`), and a retraction before
	/// delivery retracts `old`. `lost` records that `old` was lost when it was replaced, the
	/// only reason a replacement knows for sure: a route merely outranked leaves no reason, so
	/// the retraction then takes the last route's.
	Restart {
		old: RouteMeta,
		lost: bool,
		new: RouteMeta,
	},
	Unannounce(RouteMeta, Gone),
	UnannounceAnnounce {
		old: RouteMeta,
		gone: Gone,
		new: RouteMeta,
	},
}

/// How a route left a cursor: the origin ended it, or this node lost it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gone {
	/// Its origin withdrew it, as far as this node knows: [`RouteKind::End`].
	End,
	/// This node let go of it, such as the session it arrived on closing:
	/// [`RouteKind::Offline`].
	Offline,
}

impl Gone {
	fn kind(self) -> RouteKind {
		match self {
			Self::End => RouteKind::End,
			Self::Offline => RouteKind::Offline,
		}
	}
}

// An update is taken only while collapsing it under the cursor state lock.
pub(super) struct Pending {
	update: Option<PendingUpdate>,
	// A later live event must not consume an earlier snapshot entry's debt.
	owed: bool,
	/// The entry's place in delivery order: when it was queued.
	seq: u64,
	/// When a poll looks at the entry again, in [`OriginConsumerState::parked`],
	/// or `None` while it is in [`OriginConsumerState::due`].
	wake: Option<Instant>,
	/// The update hold, from the first poll that saw the entry as one.
	held: Option<Held>,
	/// For a metadata update queued over a delivered route, what the consumer saw before
	/// it: the cursor moving back to that first cancels the update.
	seen: Option<Seen>,
}

/// What a consumer was shown at a prefix, compared as [`TableCursor::update`] dedupes a
/// winner: its metadata, servability, and for a lookup the entry. It holds the route's
/// credential without presenting it, so an unread cursor keeps no replaced grant alive.
pub(super) struct Seen {
	/// The metadata, less its credential.
	meta: RouteMeta,
	auth: Option<crate::auth::CredentialRef>,
	served: bool,
	/// The winning entry, for a lookup alone.
	id: Option<u64>,
}

impl Seen {
	pub(super) fn new(mut route: CursorRoute, lookup: bool) -> Self {
		let auth = route.meta.5.take().map(|auth| auth.downgrade());
		Self {
			meta: route.meta,
			auth,
			served: route.served,
			id: lookup.then_some(route.id),
		}
	}

	/// Whether the cursor would deliver nothing moving from this to `meta`.
	fn shows(&self, meta: &RouteMeta, served: bool, id: u64) -> bool {
		let auth = match (&self.auth, &meta.5) {
			(None, None) => true,
			(Some(seen), Some(auth)) => seen.is(auth),
			_ => false,
		};
		let (hops, cost, peer, identity, epoch, _, node, available, above, standing) = &self.meta;
		auth && self.served == served
			&& self.id.is_none_or(|seen| seen == id)
			&& (hops, cost, peer, identity, epoch, node, available, above, standing)
				== (
					&meta.0, &meta.1, &meta.2, &meta.3, &meta.4, &meta.6, &meta.7, &meta.8, &meta.9,
				)
	}
}

impl Pending {
	/// When a poll at `now` looks at this held entry again, or `None` once its hold ended.
	fn hold(&mut self, now: Instant, hold: Duration) -> Option<Instant> {
		// The clock reads the driver's last advance, which may be stale: anchor the hold
		// on the first advance after the update arrived, by waking the driver.
		match self.held {
			None => {
				self.held = Some(Held::Anchoring(now));
				Some(now.saturating_add(Duration::from_nanos(1)))
			}
			Some(Held::Anchoring(seen)) if now <= seen => Some(seen.saturating_add(Duration::from_nanos(1))),
			Some(Held::Anchoring(_)) => {
				self.held = Some(Held::Until(now.saturating_add(hold)));
				Some(now.saturating_add(hold))
			}
			Some(Held::Until(until)) => Some(until).filter(|until| *until > now),
		}
	}
}

/// Pending updates keep their insertion order when metadata changes. Fully removing
/// cancelled entries bounds memory by prefixes with outstanding work.
///
/// Every entry sits in exactly one of `due` and `parked`, so a poll touches only
/// what changed or came due since the last one, never the entries it holds back.
#[derive(Default)]
pub(super) struct OriginConsumerState {
	pub(super) pending: HashMap<Path, Pending>,
	/// The entries a poll looks at next, in delivery order: queued or changed since,
	/// or come due.
	due: BTreeMap<u64, Path>,
	/// The entries held back, by when a poll looks at them again.
	parked: BTreeMap<(Instant, u64), Path>,
	next_seq: u64,
	/// Prefixes whose most recently delivered update was an announce, with the
	/// identity it named. A pending `Announce` is ambiguous on its own: it is an
	/// unseen initial announce (a retraction cancels it entirely) or a metadata
	/// update on a route the consumer already observed (a retraction must still be
	/// delivered). The identity tells a restart back to it from one onto another.
	delivered: BTreeMap<Path, Delivered>,
	/// Set by the origin's teardown: the cursor drains `pending`, then reports
	/// the end instead of parking forever on a table that can never fire again.
	ended: bool,
	/// Snapshots in flight that can present on this consumer's cursors, counted
	/// once per cursor they touch. See [`Routes::poll_synced`].
	///
	/// Changed through a read guard, so a session joining wakes none of the cursors it
	/// holds back (nothing waits on losing sync), except the last landing, which
	/// takes the write guard to owe the queue too. Only the table lock changes it.
	pub(super) waiting: AtomicUsize,
	/// Pending entries from before the last snapshot landed. Synced at zero
	/// when no source is `waiting`; held metadata changes are not counted.
	owed: usize,
	/// Entries the polls have looked at, which the CPU a poll costs follows.
	#[cfg(test)]
	pub(super) steps: usize,
}

impl OriginConsumerState {
	/// Whether the consumer has read everything its sources announced before they
	/// synced. A torn-down origin has no sources left to wait on.
	fn synced(&self) -> bool {
		self.sources_synced() && self.owed == 0
	}

	/// Whether every source feeding the consumer has delivered its initial set to the
	/// table, read or not. A torn-down origin has no sources left to wait on.
	fn sources_synced(&self) -> bool {
		self.waiting.load(Ordering::Relaxed) == 0 || self.ended
	}

	/// Owe every pending update that changes which prefixes are announced: a start
	/// the consumer has not seen, or an end. A re-price or restart of a delivered
	/// route leaves the set as it is, and may be held, so it is not owed.
	pub(super) fn owe(&mut self) {
		self.owed = 0;
		for (prefix, pending) in &mut self.pending {
			pending.owed = !self.delivered.contains_key(prefix)
				|| matches!(
					pending.update,
					Some(PendingUpdate::Unannounce(..) | PendingUpdate::UnannounceAnnounce { .. })
				);
			self.owed += usize::from(pending.owed);
		}
	}

	/// Queue `update` at `prefix`, or replace the one queued there in its place. A
	/// replaced entry is looked at again on the next poll.
	fn put(&mut self, prefix: Path, update: PendingUpdate) {
		let Some(pending) = self.pending.get_mut(&prefix) else {
			self.insert(prefix, update, false);
			return;
		};
		pending.update = Some(update);
		if let Some(wake) = pending.wake.take() {
			self.parked.remove(&(wake, pending.seq));
			self.due.insert(pending.seq, prefix);
		}
	}

	/// Queue `update` at `prefix`, which has nothing queued, last in delivery order.
	fn insert(&mut self, prefix: Path, update: PendingUpdate, owed: bool) {
		let seq = self.next_seq;
		self.next_seq += 1;
		self.due.insert(seq, prefix.clone());
		self.pending.insert(
			prefix,
			Pending {
				update: Some(update),
				owed,
				seq,
				wake: None,
				held: None,
				seen: None,
			},
		);
	}

	/// Unqueue the entry at `prefix`.
	fn remove(&mut self, prefix: &Path) -> Option<Pending> {
		let pending = self.pending.remove(prefix)?;
		match pending.wake {
			Some(wake) => self.parked.remove(&(wake, pending.seq)),
			None => self.due.remove(&pending.seq),
		};
		Some(pending)
	}

	/// The origin tore down: drain everything queued, holds and all, then end.
	pub(super) fn end(&mut self) {
		self.ended = true;
		for ((_, seq), prefix) in std::mem::take(&mut self.parked) {
			self.pending.get_mut(&prefix).unwrap().wake = None;
			self.due.insert(seq, prefix);
		}
	}

	pub(super) fn apply_announce(&mut self, prefix: Path, meta: RouteMeta) {
		let new = match self.pending.get_mut(&prefix).and_then(|pending| pending.update.take()) {
			// First announce, a stale announce being replaced, or a metadata update.
			None | Some(PendingUpdate::Announce(_)) => PendingUpdate::Announce(meta),
			// The consumer still owes the restart; this only moves its metadata.
			Some(PendingUpdate::Restart { old, lost, .. }) => PendingUpdate::Restart { old, lost, new: meta },
			// Consumer needs to observe the retraction before this announce.
			Some(PendingUpdate::Unannounce(old, gone) | PendingUpdate::UnannounceAnnounce { old, gone, .. }) => {
				PendingUpdate::UnannounceAnnounce { old, gone, new: meta }
			}
		};
		self.put(prefix, new);
	}

	/// The route of one identity at delivered `prefix` moved from `from` onto one that
	/// delivers `meta`, `served`, through entry `id`: a metadata update, unless the cursor
	/// moved back to what the consumer saw before an update it has yet to take, which
	/// then says nothing.
	pub(super) fn apply_move(&mut self, prefix: Path, meta: RouteMeta, from: Seen, served: bool, id: u64) {
		match self.pending.get(&prefix) {
			None if self.delivered.contains_key(&prefix) => {
				self.insert(prefix.clone(), PendingUpdate::Announce(meta), false);
				self.pending.get_mut(&prefix).expect("just queued").seen = Some(from);
			}
			Some(Pending {
				update: Some(PendingUpdate::Announce(_)),
				seen: Some(seen),
				..
			}) if seen.shows(&meta, served, id) => {
				let pending = self.remove(&prefix).expect("queued");
				self.owed -= usize::from(pending.owed);
			}
			_ => self.apply_announce(prefix, meta),
		}
	}

	/// Another identity replaces the route at `prefix`, `old`, which was `lost` if it went
	/// offline, or announces it afresh when the consumer never saw the old one.
	pub(super) fn apply_restart(&mut self, prefix: Path, old: RouteMeta, lost: bool, meta: RouteMeta) {
		let new = match self.pending.get_mut(&prefix).and_then(|pending| pending.update.take()) {
			Some(PendingUpdate::Unannounce(old, gone) | PendingUpdate::UnannounceAnnounce { old, gone, .. }) => {
				PendingUpdate::UnannounceAnnounce { old, gone, new: meta }
			}
			// Back to the identity the consumer holds, before it saw the restart away:
			// one continuous stream, so a metadata update.
			_ if self
				.delivered
				.get(&prefix)
				.is_some_and(|delivered| delivered.identity == meta.3) =>
			{
				PendingUpdate::Announce(meta)
			}
			// The consumer still holds the identity the first restart replaced.
			Some(PendingUpdate::Restart { old, lost, .. }) => PendingUpdate::Restart { old, lost, new: meta },
			_ if self.delivered.contains_key(&prefix) => PendingUpdate::Restart { old, lost, new: meta },
			// The consumer never saw the old identity, so this is its first announce.
			_ => PendingUpdate::Announce(meta),
		};
		self.put(prefix, new);
	}

	pub(super) fn apply_unannounce(&mut self, prefix: Path, last: RouteMeta, gone: Gone) {
		match self.pending.get_mut(&prefix).and_then(|pending| pending.update.take()) {
			// The pending announce was never delivered and neither was any earlier
			// one, so the pair cancels entirely, and nothing is owed for it.
			Some(PendingUpdate::Announce(_)) if !self.delivered.contains_key(&prefix) => {
				let pending = self.remove(&prefix).unwrap();
				self.owed -= usize::from(pending.owed);
			}
			// Either nothing is pending or the pending announce was a metadata
			// update on a delivered route; the consumer still owes a retraction.
			None | Some(PendingUpdate::Announce(_) | PendingUpdate::Unannounce(..)) => {
				self.put(prefix, PendingUpdate::Unannounce(last, gone));
			}
			// The replacement was never delivered: retract the identity the consumer
			// holds, offline if it was lost, and otherwise for the last route's reason.
			Some(PendingUpdate::Restart { old, lost, .. }) => {
				let gone = if lost { Gone::Offline } else { gone };
				self.put(prefix, PendingUpdate::Unannounce(old, gone));
			}
			// The embedded announce cancels with this retraction; the consumer still
			// needs the leading one. Its reason is the later one only when both carry
			// one identity; otherwise the later reason is for a route never delivered.
			Some(PendingUpdate::UnannounceAnnounce { old, gone: prior, new }) => {
				let gone = if old.3 == new.3 { gone } else { prior };
				self.put(prefix, PendingUpdate::Unannounce(old, gone));
			}
		}
	}

	/// Whether a poll at `now` has an entry to look at: one queued, changed, or come
	/// due since the last, or the end of a torn-down origin.
	fn due(&self, now: Instant) -> bool {
		!self.due.is_empty()
			|| self.parked.first_key_value().is_some_and(|((wake, _), _)| *wake <= now)
			|| (self.ended && self.pending.is_empty())
	}

	/// When the next held entry is due, if any is held.
	fn wake(&self) -> Option<Instant> {
		self.parked.first_key_value().map(|((wake, _), _)| *wake)
	}

	/// The first pending prefix ready to deliver at `now`, or when the next held one
	/// is. Each entry looked at is either ready or parked until it could be.
	///
	/// A metadata change to a route the consumer holds waits out the update hold
	/// (see [`Config::update_hold`]), which starts the first time a poll sees it. A
	/// restart onto another identity goes at once. A stale path to a retracted
	/// publisher waits out its quarantine in `retracted`, settled against `now`.
	fn scan(
		&mut self,
		retracted: &HashMap<Path, Quarantine>,
		now: Instant,
		hold: Duration,
	) -> Result<Path, Option<Instant>> {
		while let Some(entry) = self.parked.first_entry()
			&& entry.key().0 <= now
		{
			let ((_, seq), prefix) = entry.remove_entry();
			self.pending.get_mut(&prefix).unwrap().wake = None;
			self.due.insert(seq, prefix);
		}
		while let Some(entry) = self.due.first_entry() {
			#[cfg(test)]
			{
				self.steps += 1;
			}
			let prefix = entry.get();
			if hold.is_zero() || self.ended {
				return Ok(prefix.clone());
			}
			let pending = self.pending.get_mut(prefix).unwrap();
			let wake = match pending.update.as_ref().unwrap() {
				PendingUpdate::Announce(meta)
					if self
						.delivered
						.get(prefix)
						.is_some_and(|delivered| !delivered.drains(meta))
						&& lite06_churn::hunts(&meta.0, meta.6) =>
				{
					pending.hold(now, hold)
				}
				PendingUpdate::Restart { new: meta, .. }
					if self
						.delivered
						.get(prefix)
						.is_some_and(|delivered| lite06_churn::falls_back(delivered, meta)) =>
				{
					pending.hold(now, hold)
				}
				PendingUpdate::Announce(meta) => match retracted.get(prefix).filter(|q| q.holds(meta)) {
					Some(Quarantine {
						held: Held::Anchoring(seen),
						..
					}) => Some(seen.saturating_add(Duration::from_nanos(1))),
					Some(Quarantine {
						held: Held::Until(until),
						..
					}) => Some(*until).filter(|until| *until > now),
					None => None,
				},
				_ => None,
			};
			let Some(wake) = wake else {
				return Ok(prefix.clone());
			};
			pending.wake = Some(wake);
			let (seq, prefix) = entry.remove_entry();
			self.parked.insert((wake, seq), prefix);
		}
		Err(self.wake())
	}

	/// Take the pending update at `prefix` for delivery, along with whether a `Restart`
	/// replaced an identity that went offline (as opposed to ending explicitly).
	fn take_prefix(&mut self, prefix: Path) -> (RouteEvent, bool) {
		let (event, owed, lost) = self.take_update(prefix);
		// A trailing announce left pending is still owed.
		if owed && !self.pending.contains_key(&event.announce.prefix) {
			self.owed -= 1;
		}
		(event, lost)
	}

	fn take_update(&mut self, prefix: Path) -> (RouteEvent, bool, bool) {
		let pending = self.remove(&prefix).unwrap();
		let owed = pending.owed;
		let (meta, kind, lost) = match pending.update.unwrap() {
			PendingUpdate::Announce(meta) => {
				// The consumer has seen this prefix before, so it is a metadata update.
				let kind = match self.delivered.insert(prefix.clone(), Delivered::new(&meta)) {
					None => RouteKind::Start,
					Some(_) => RouteKind::Update,
				};
				(meta, kind, false)
			}
			PendingUpdate::Restart { lost, new: meta, .. } => {
				self.delivered.insert(prefix.clone(), Delivered::new(&meta));
				(meta, RouteKind::Restart, lost)
			}
			PendingUpdate::Unannounce(meta, gone) => {
				self.delivered.remove(&prefix);
				(meta, gone.kind(), false)
			}
			PendingUpdate::UnannounceAnnounce { old, gone, new } => {
				// Deliver the retraction now; leave the trailing announce pending so
				// the next take returns it for the same prefix.
				self.delivered.remove(&prefix);
				self.insert(prefix.clone(), PendingUpdate::Announce(new), owed);
				(old, gone.kind(), false)
			}
		};
		let announce = Announce {
			prefix,
			route: RouteInfo {
				hops: meta.0,
				cost: meta.1,
				via: Hop::UNKNOWN,
				peer_node: meta.2,
				identity: Some(meta.3),
				epoch: meta.4,
				auth: meta.5,
				node: meta.6,
				draining: meta.9.0,
				available: meta.7,
				// A ranked cursor's link priority rides the lane's, which
				// [`OwnClaims::apply`] reads: it ranks the route where the route layer's would.
				lane: Lane {
					above: meta.8,
					priority: meta.9.1.map(|priority| priority.value()),
					..Lane::default()
				},
				marked: false,
			},
		};
		(RouteEvent { kind, announce }, owed, lost)
	}
}

/// Receives every route change for a scope, for relays and stats.
///
/// Created by [`Consumer::routes`].
/// Drop to unregister.
pub struct Routes {
	// One registration per table cursor feeding `state`: more than one when the
	// consumer reads through a mount.
	ids: Vec<ConsumerId>,
	shared: kio::Shared<SendCell<OriginState>>,
	root: Path,

	// Pending updates queued for this cursor. Coalesced so a slow consumer
	// can't accumulate redundant announce/retract pairs.
	pub(super) state: kio::Producer<OriginConsumerState>,

	// Egress stats context (empty for an untagged stream). Announce events drive the
	// per-prefix announce guards below.
	stats: stats::Session,

	// Live egress announce guards, keyed by absolute prefix. An announce
	// opens one (bumping `announces_started` + `announced_bytes`); the matching retraction
	// drops it (bumping `announces_ended` + `announced_bytes`).
	guards: HashMap<Path, stats::Announce>,

	// Holds the waiter a `Stream` poll registered; disjoint from `state` so the
	// borrow never collides with the body's.
	#[cfg(feature = "async")]
	park: kio::Park,

	// Held updates (see [`Config::update_hold`]): the hold, the clock it counts
	// on, and the timer that wakes the next.
	update_hold: Duration,
	// Quarantines by prefix, and their retractions in clock order: first waiting
	// for a fresh reading (by the stale one), then quarantined (by when each ends).
	pub(super) retracted: HashMap<Path, Quarantine>,
	pub(super) anchoring: VecDeque<(Instant, Path)>,
	expiring: VecDeque<(Instant, Path)>,
	timers: Deadlines,
	hold: crate::clock::Deadline,
}

impl Routes {
	#[cfg(test)]
	pub(super) async fn expect_next(&mut self) -> RouteEvent {
		#[cfg(feature = "async")]
		{
			return kio::wait(|waiter| self.poll_next(waiter)).await.expect("no next");
		}
		#[cfg(not(feature = "async"))]
		{
			kio::wait(|waiter| self.poll_next(waiter))
				.now_or_never()
				.expect("next should not block")
				.expect("no next")
		}
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_active(
		&mut self,
		expected: impl TryInto<Path, Error: std::fmt::Debug>,
	) -> RouteInfo {
		let event = self.expect_next().await;
		Self::active(event, &expected.try_into().expect("expected path"))
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_restarted(
		&mut self,
		expected: impl TryInto<Path, Error: std::fmt::Debug>,
	) -> RouteInfo {
		match self.expect_next().await {
			RouteEvent {
				kind: RouteKind::Restart,
				announce,
			} => {
				assert_eq!(
					announce.prefix,
					expected.try_into().expect("expected path"),
					"wrong prefix"
				);
				announce.route
			}
			other => panic!("should be a restart: got {other:?}"),
		}
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_ended(&mut self, expected: impl TryInto<Path, Error: std::fmt::Debug>) {
		match self.expect_next().await {
			RouteEvent {
				kind: RouteKind::End,
				announce,
			} => assert_eq!(
				announce.prefix,
				expected.try_into().expect("expected path"),
				"wrong prefix"
			),
			other => panic!("should be a retraction: got {other:?}"),
		}
	}

	#[cfg(test)]
	pub(crate) async fn expect_next_offline(&mut self, expected: impl TryInto<Path, Error: std::fmt::Debug>) {
		match self.expect_next().await {
			RouteEvent {
				kind: RouteKind::Offline,
				announce,
			} => assert_eq!(
				announce.prefix,
				expected.try_into().expect("expected path"),
				"wrong prefix"
			),
			other => panic!("should go offline: got {other:?}"),
		}
	}

	pub(super) fn new(
		root: Path,
		cursors: Vec<TableCursor>,
		state: kio::Producer<OriginConsumerState>,
		stats: stats::Session,
		shared: &kio::Shared<SendCell<OriginState>>,
		timers: Deadlines,
	) -> Self {
		let mut ids = Vec::with_capacity(cursors.len());
		let update_hold;
		{
			let mut table = shared.lock();
			update_hold = table.update_hold;
			if table.closed {
				// A cursor on a dead origin is born ended.
				if let Ok(mut state) = state.write() {
					state.ended = true;
				}
			} else {
				for cursor in cursors {
					let id = ConsumerId::new();
					table.register_cursor(shared, id, cursor);
					ids.push(id);
				}
			}
			// Under the table lock, so no snapshot lands between the count and this.
			if let Ok(mut state) = state.write()
				&& state.waiting.load(Ordering::Relaxed) == 0
			{
				state.owe();
			}
		}

		Self {
			ids,
			shared: shared.clone(),
			root,
			state,
			stats,
			guards: HashMap::new(),
			#[cfg(feature = "async")]
			park: kio::Park::default(),
			update_hold,
			retracted: HashMap::new(),
			anchoring: VecDeque::new(),
			expiring: VecDeque::new(),
			hold: crate::clock::Deadline::new(&timers),
			timers,
		}
	}

	/// Start a retraction's quarantine, a [`lite06_churn`] mitigation. A delivered
	/// announcement leaves it to expire: later ones for the prefix are updates, which it
	/// never holds.
	fn quarantine(&mut self, event: &RouteEvent, now: Instant) {
		let RouteEvent {
			kind: RouteKind::End | RouteKind::Offline,
			announce: update,
		} = event
		else {
			return;
		};
		if self.update_hold.is_zero() || !lite06_churn::hunts(&update.route.hops, update.route.node) {
			return;
		}
		// An anonymous route names no publisher, so its quarantine holds nothing.
		let publisher = lite06_churn::publisher(&update.route.hops);
		// The reading may be stale; [`Self::settle`] starts the quarantine on a fresh one.
		let quarantine = Quarantine {
			held: Held::Anchoring(now),
			publisher,
			identity: (
				update
					.route
					.identity
					.clone()
					.expect("a delivered route has an identity"),
				update.route.epoch,
			),
			rank: (update.route.cost, update.route.hops.len()),
		};
		let replaced = self.retracted.insert(update.prefix.clone(), quarantine);
		// Lite-06 churn (see [`lite06_churn`]): a prefix retracted again at the same
		// reading is already queued, so churn between clock readings can't grow the queue
		// past one entry per prefix.
		if !replaced.is_some_and(|q| q.held == Held::Anchoring(now)) {
			self.anchoring.push_back((now, update.prefix.clone()));
		}
	}

	/// Start the quarantines of retractions the clock has since moved past, and
	/// forget ended ones. Returns when to wake to read the clock again, if any remain.
	fn settle(&mut self, now: Instant) -> Option<Instant> {
		// Both queues are in clock order, so only their fronts can be due. An entry
		// whose prefix was since announced or retracted again no longer matches.
		while let Some((seen, prefix)) = self.anchoring.front() {
			if *seen >= now {
				break;
			}
			if let Some(quarantine) = self.retracted.get_mut(prefix)
				&& quarantine.held == Held::Anchoring(*seen)
			{
				quarantine.held = Held::Until(now.saturating_add(RETRACT_QUARANTINE));
				self.expiring
					.push_back((now.saturating_add(RETRACT_QUARANTINE), prefix.clone()));
			}
			self.anchoring.pop_front();
		}
		while let Some((until, prefix)) = self.expiring.front() {
			if *until > now {
				break;
			}
			if self
				.retracted
				.get(prefix)
				.is_some_and(|q| q.held == Held::Until(*until))
			{
				self.retracted.remove(prefix);
			}
			self.expiring.pop_front();
		}
		let anchoring = self
			.anchoring
			.front()
			.map(|(seen, _)| seen.saturating_add(Duration::from_nanos(1)));
		earliest(anchoring, self.expiring.front().map(|(until, _)| *until))
	}

	/// Drive the egress announce guards for one update.
	fn hand_out(&mut self, event: RouteEvent) -> RouteEvent {
		match &event {
			RouteEvent {
				kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
				announce,
			} => {
				let scope = self.stats.egress(self.root.rejoin(&announce.prefix));
				self.guards
					.entry(announce.prefix.clone())
					.or_insert_with(|| scope.announce());
			}
			RouteEvent {
				kind: RouteKind::End | RouteKind::Offline,
				announce,
			} => {
				self.guards.remove(&announce.prefix);
			}
		}
		event
	}

	/// The next route announcement, update, or retraction, its prefix relative to
	/// this cursor's root, or `None` once the cursor is closed.
	///
	/// A retraction is only delivered for a previously announced prefix, and a
	/// repeated announcement for the same prefix is a metadata update. With the
	/// `async` feature, the consumer is also a `futures::Stream` of the same events.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<RouteEvent>> {
		self.poll_next_with_lost(waiter).map(|opt| opt.map(|(event, _)| event))
	}

	/// [`Self::poll_next`], also reporting whether a `Restart` replaced an offline identity.
	pub(super) fn poll_next_with_lost(&mut self, waiter: &kio::Waiter) -> Poll<Option<(RouteEvent, bool)>> {
		loop {
			let now = self.timers.now();
			let settling = self.settle(now);
			let mut wake = None;
			// Decided without touching the queue: parking what it holds back is a write,
			// which would wake whoever waits on it, this poll included.
			let mut state = match self.state.poll(waiter, |state| match state.due(now) {
				true => Poll::Ready(()),
				false => {
					wake = state.wake();
					Poll::Pending
				}
			}) {
				Poll::Ready(Ok(state)) => state,
				// Closed: discard the Ref so its MutexGuard doesn't escape this call.
				Poll::Ready(Err(_)) => return Poll::Ready(None),
				Poll::Pending => {
					self.hold.set(earliest(wake, settling));
					ready!(self.hold.poll(waiter));
					continue;
				}
			};
			if state.pending.is_empty() {
				// Ended by the origin's teardown, pending updates already drained; close
				// the channel so every closure signal agrees.
				state.close();
				return Poll::Ready(None);
			}
			// Whatever was due may all be held, parked until a later poll.
			let Ok(prefix) = state.scan(&self.retracted, now, self.update_hold) else {
				continue;
			};
			let (event, lost) = state.take_prefix(prefix);
			drop(state);
			self.quarantine(&event, now);
			return Poll::Ready(Some((self.hand_out(event), lost)));
		}
	}

	/// [`Self::try_next`], also reporting whether a `Restart` replaced an offline identity.
	pub(super) fn try_next_with_lost(&mut self) -> Option<(RouteEvent, bool)> {
		let now = self.timers.now();
		let settling = self.settle(now);
		// Read first, so a call with nothing due writes nothing; see `poll_next`.
		let idle = {
			let state = self.state.read();
			(!state.due(now) || state.pending.is_empty()).then(|| state.wake())
		};
		let scanned = match idle {
			Some(wake) => Err(wake),
			None => {
				let mut state = self.state.write().ok()?;
				state
					.scan(&self.retracted, now, self.update_hold)
					.map(|prefix| state.take_prefix(prefix))
			}
		};
		let (event, lost) = match scanned {
			Ok(taken) => taken,
			Err(wake) => {
				// Arm the hold even though nothing polls it: the armed timer wakes the
				// driver, so its clock reaches the deadline for a later call to see.
				self.hold.set(earliest(wake, settling));
				return None;
			}
		};
		self.quarantine(&event, now);
		Some((self.hand_out(event), lost))
	}

	/// Returns the next event without blocking.
	///
	/// Returns None if there is no event available; NOT because the cursor is closed.
	/// Use [`Self::is_closed`] to check if the cursor is closed.
	pub fn try_next(&mut self) -> Option<RouteEvent> {
		self.try_next_with_lost().map(|(event, _)| event)
	}

	/// Returns true if the cursor is closed (no more updates will arrive).
	pub fn is_closed(&self) -> bool {
		let state = self.state.read();
		state.is_closed() || state.ended
	}

	/// Whether this consumer has synced; see [`Self::poll_synced`].
	#[cfg(test)]
	pub(crate) fn is_synced(&self) -> bool {
		let state = self.state.read();
		state.is_closed() || state.synced()
	}

	/// Wait until this consumer has synced with what its sources announced.
	///
	/// Synced means every session feeding this scope has delivered its peer's
	/// announcements as of when it answered, and this consumer has read every event
	/// queued before then. A prefix not announced by then is not announced, rather
	/// than not heard yet. A session joining the scope later, such as a reconnect,
	/// takes this back until it syncs too; routes published on this origin
	/// itself never wait. On moq-lite-07 a session syncs only once this origin
	/// shows every claim its peer sent.
	///
	/// Synced is relative to the session's peer, never global: a relay answers with
	/// what it holds without waiting on its own upstreams. Versions that cannot mark
	/// the boundary (moq-lite-03/04, and moq-transport without MoQ Active Count) catch
	/// up once the peer accepts the request, or once it is sent when nothing answers.
	///
	/// Level-triggered: ready whenever synced, and once the cursor is closed.
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state
			.poll(waiter, |state| match state.synced() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|_| ())
	}

	/// Whether every source feeding this consumer has delivered its initial set to the
	/// origin, whether or not this consumer has read it yet: the table then ranks every
	/// route those sources announced. See [`Self::poll_synced`].
	pub(crate) fn sources_synced(&self) -> bool {
		self.state.read().sources_synced()
	}

	/// Poll until [`Self::sources_synced`], registering `waiter` until then.
	pub(crate) fn poll_sources_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.state
			.poll(waiter, |state| match state.sources_synced() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(|_| ())
	}

	// The wire sender uses this only to bound its initial replay.
	#[cfg(feature = "async")]
	pub(crate) fn pending_len(&self) -> usize {
		self.state.read().pending.len()
	}

	// A wider wire grant must reuse pending slots, rather than bypass the initial queue.
	#[cfg(feature = "async")]
	pub(crate) fn replay<'a>(&mut self, advertised: impl IntoIterator<Item = &'a Path>, revoked: &HashSet<Path>) {
		let advertised: HashSet<_> = advertised.into_iter().collect();
		let table = self.shared.lock();
		let Ok(mut state) = self.state.write() else {
			return;
		};
		for id in &self.ids {
			let Some(cursor) = table.cursors.get(id) else {
				continue;
			};
			for (presented, CursorRoute { meta, .. }) in &cursor.current {
				let prefix = cursor.under.rejoin(presented);
				if revoked.contains(&prefix) {
					state.apply_unannounce(prefix, meta.clone(), Gone::End);
					continue;
				}
				if advertised.contains(&prefix) {
					if state.pending.get(&prefix).is_some_and(|pending| {
						matches!(
							pending.update,
							Some(PendingUpdate::Unannounce(..) | PendingUpdate::UnannounceAnnounce { .. })
						)
					}) {
						state.apply_announce(prefix, meta.clone());
					}
					continue;
				}
				// The wire never sent this route, so it is a fresh start without a hold.
				state.delivered.remove(&prefix);
				self.retracted.remove(&prefix);
				state.put(prefix, PendingUpdate::Announce(meta.clone()));
			}
		}
	}

	/// Returns the root that is automatically stripped from emitted prefixes.
	pub fn root(&self) -> &Path {
		&self.root
	}

	/// Converts an emitted prefix back to one rooted at the origin.
	pub fn absolute(&self, prefix: impl TryInto<Path, Error: Into<Error>>) -> Result<Path, Error> {
		Ok(self.root.join(&path::convert(prefix)?)?)
	}
}

#[cfg(feature = "async")]
impl futures::Stream for Routes {
	type Item = RouteEvent;

	fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Option<Self::Item>> {
		let this = self.get_mut();
		let mut park = std::mem::take(&mut this.park);
		let result = park.poll(cx, |waiter| this.poll_next(waiter));
		this.park = park;
		result
	}
}

impl Drop for Routes {
	fn drop(&mut self) {
		let mut state = self.shared.lock();
		for id in &self.ids {
			if let Some(cursor) = state.cursors.remove(id) {
				for head in &cursor.heads {
					state.routes.remove_cursor(head, *id);
					if cursor.interested {
						state.remove_interest(&self.shared, head);
					}
				}
				if cursor.ranks_above() {
					state.routes.remove_root(&cursor.root);
				}
			}
		}
	}
}

#[cfg(test)]
use futures::FutureExt;

#[cfg(test)]
#[expect(missing_docs, reason = "test-only assertion helpers")]
impl Routes {
	/// The route of an active event at `expected`.
	pub(super) fn active(event: RouteEvent, expected: &Path) -> RouteInfo {
		match event {
			RouteEvent {
				kind: RouteKind::Start | RouteKind::Update | RouteKind::Restart,
				announce,
			} => {
				assert_eq!(announce.prefix, *expected, "wrong prefix");
				announce.route
			}
			other => panic!("should be an active route: got {other:?}"),
		}
	}

	/// The next update must be an active route at `expected`; returns it.
	pub fn assert_next_active(&mut self, expected: impl TryInto<Path, Error: std::fmt::Debug>) -> RouteInfo {
		let event = kio::wait(|waiter| self.poll_next(waiter))
			.now_or_never()
			.expect("next blocked")
			.expect("no next");
		Self::active(event, &expected.try_into().expect("expected path"))
	}

	pub fn assert_next_wait(&mut self) {
		if let Some(event) = kio::wait(|waiter| self.poll_next(waiter)).now_or_never() {
			panic!("next should block: got {event:?}");
		}
	}
}
