use super::*;

/// A live subscription to a track, used to read its groups.
///
/// Created via [`Consumer::subscribe`](Consumer::subscribe), or
/// directly from a [`Producer`] for an in-process track. Carries this
/// subscriber's [`Subscription`] preferences, which feed the producer's aggregate.
///
/// # Ranges
///
/// [`Subscription::ranges`], set via [`Self::update`], are both a **request to the publisher**
/// and **this subscriber's read filter**. The publisher sees the union across every live
/// subscriber, but each subscriber reads only the groups its own ranges cover, resolved where
/// it is served: a live join at the latest group, or back as far as its [`Start::Live`] max age
/// reaches (or at the first to arrive, before any exists), again whenever the ranges are replaced.
///
/// A group outside them is held rather than skipped past, so widening them later makes it
/// available again. Within them, a live join's `max` decides what it still delivers, measured
/// against the track's live edge; a history range delivers every group.
pub struct Subscriber {
	pub(super) name: Arc<str>,
	// The broadcast this track belongs to; see [`Self::broadcast`].
	pub(super) broadcast: Arc<broadcast::Info>,
	pub(super) info: Info,
	pub(super) inner: Inner,
	// Egress stats scope, used to meter the groups this subscriber reads. Empty
	// (no-op) for an untagged track.
	pub(super) stats: stats::Scope,
	// The subscription guard: bumps `subscriptions` (and the egress viewer refcount)
	// while held, closing them on drop. Empty (no-op) for an untagged track, and none
	// while the subscriber is a fetch, which counted in `fetches` instead.
	pub(super) stats_sub: Option<stats::Subscription>,
	/// Counts this subscription for the connection it serves, if a session's handle made it.
	pub(super) _seat: Option<Seat>,
	pub(super) largest: Reported,
	/// One past the highest arrival handed out. The delivery record also retires stale keys.
	pub(super) arrival_end: u64,
	/// Whether a read past a bounded window's end parks rather than ending: a wire
	/// publisher's, whose peer would read the end of its stream as the track's.
	pub(super) parks: bool,
	/// A group handed out that its publisher holds waiting for stream credit (see
	/// [`Self::hold`]), which the record's fold leaves above it.
	pub(super) held: Option<u64>,
}

/// What a [`Subscriber`]'s `largest` stream last reported.
#[derive(Default)]
pub(super) struct Reported {
	pub(super) position: Option<Position>,
	// The stream ended: moving the bounds afterwards does not bring it back.
	pub(super) ended: bool,
	// The parked poll, woken when the bounds move. Its registration dies with its waiter,
	// so a dropped `largest()` future leaves nothing behind.
	pub(super) parked: kio::WaiterList,
}

impl Reported {
	/// The bounds moved: wake a parked poll, since the largest may now be within them.
	pub(super) fn bounds_moved(&mut self) {
		self.parked.wake();
	}
}

/// Unread groups a logical reader can still take from a replaced copy.
pub(in super::super) struct Unread<'a> {
	/// Once the cap expires, only a group fresh by its own successor still counts.
	pub after_expiry: Option<&'a kio::Waiter>,
	pub start: u64,
	pub end: Option<u64>,
	pub delivered: &'a Delivered,
}

/// How a [`Subscriber`] reads: its track's own cache, or a front's routes.
#[expect(
	clippy::large_enum_variant,
	reason = "the plain cursor is the hot path, so it stays inline and the front's reader is boxed; an allow, since the size gap varies by build"
)]
pub(super) enum Inner {
	Plain(Cursor),
	/// A front's logical track, read straight from its routes' copies; see
	/// [`super::super::resume`]. Holds the logical track so it counts as a reader.
	/// Boxed: the plain cursor is the hot path.
	Resume(Box<super::super::resume::Subscriber>, Logical),
}

/// A front's logical track, held so it counts as a reader, and what its reader settled.
pub(super) struct Logical {
	pub(super) state: kio::Consumer<RoutedState>,
	pub(super) record: Record,
	/// Whether a publisher polled this reader's drops: only then does its record report what
	/// it hands out. A debt fold raising the floor is no sign of it.
	pub(super) dropping: bool,
	/// Whether an [`Ordered`] reads it, which passes every key below the group it hands out.
	pub(super) key_order: bool,
	/// The end of the newest gap an [`Ordered`] read returned, which it read past as a plain
	/// cursor's next key does. Unlike the delivered floor, a drop reported to it moves nothing.
	pub(super) passed: u64,
	/// Stale gaps reported to an [`Ordered`] and withdrawn on a budget widening, drained by
	/// [`Subscriber::take_withdrawn`].
	pub(super) withdrawn: RangeSet<u64>,
}

/// A group a [`Subscriber`] reserved without handing it out; see
/// [`Subscriber::poll_peek_group`]. It holds the group and the step that moves past it,
/// so taking it never asks the cursor again: a route or bound that moved meanwhile cannot
/// lose it.
pub(in super::super) enum Reserved {
	Plain(Reservation),
	Resume(Box<super::super::resume::Candidate>),
}

impl Reserved {
	pub(in super::super) fn key(&self) -> u64 {
		match self {
			Self::Plain(peeked) => peeked.group.start,
			Self::Resume(candidate) => candidate.key(),
		}
	}

	/// Where a [`Pick::Ranked`] read ranked it.
	pub(in super::super) fn rank(&self) -> Option<Rank> {
		match self {
			Self::Plain(peeked) => peeked.rank,
			Self::Resume(candidate) => candidate.rank(),
		}
	}

	/// Whether it was found in key order rather than arrival order.
	pub(in super::super) fn ordered(&self) -> bool {
		match self {
			Self::Plain(peeked) => peeked.arrival.is_none(),
			Self::Resume(candidate) => candidate.ordered(),
		}
	}
}

/// Which groups a subscriber may still hand out, against the staleness verdict it held when
/// taken; see [`Subscriber::taking`].
pub(in super::super) struct Taking<'a> {
	pub(super) sub: &'a Subscriber,
	/// `None` while the edge is unknown, which judges nothing stale.
	pub(super) drift: Option<Drift>,
}

impl Taking<'_> {
	/// Whether the subscriber may still hand out group `key`: its ranges and floor cover it,
	/// nothing skipped or gave it up, it has not handed it out or passed it, as an ordered read
	/// passes what lies below where it reads next, and it is not stale under the budget, which
	/// skips it when reached, nor written off as stale already, which stays so after the groups
	/// that convicted it leave: only a wider budget offers it again, and at the track's max age
	/// bound none does.
	pub fn may_take(&self, key: u64) -> bool {
		let record = self.sub.record();
		let ahead = match &self.sub.inner {
			Inner::Plain(cursor) => {
				cursor.next_key <= key
					&& match &self.drift {
						None => !record.written_off.contains(&key),
						Some(drift) => {
							let budget = drift.asked.at(key);
							// As [`Cursor::reoffer`] offers it.
							(!record.written_off.contains(&key)
								|| record.skipped.widens(key, budget, drift.bound, u64::MAX))
								&& cursor
									.state
									.read()
									.gives_up(key, &drift.edge, budget, cursor.filter.joined.at())
									.is_none()
						}
					}
			}
			Inner::Resume(..) => true,
		};
		ahead && self.sub.next_in_range(key) == Some(key) && !record.delivered.contains(key)
	}
}

/// A cloneable handle to a subscriber's delivery preferences.
///
/// This updates the same subscription as the owning [`Subscriber`] without
/// borrowing its read cursor, so callers can change delivery priority, the max delay
/// budget, or group bounds while another task is waiting for groups.
#[derive(Clone)]
pub struct Control {
	pub(super) subscription: Preferences,
	/// A plain cursor's servable window, republished when the ranges are replaced, so a
	/// group it handed out is judged against them before the cursor next reads. `None`
	/// for a reader that follows a route, which [`Self::mirror`] serves instead.
	pub(super) republish: Option<Republish>,
	/// A reader that follows a route, whose copies take the new preferences at once.
	pub(super) mirror: Option<super::super::resume::Mirror>,
	/// What [`Self::refresh`] asks.
	pub(super) target: Passive,
}

/// What a [`Control`] needs to republish a plain cursor's [`Published`] budget.
#[derive(Clone)]
pub(super) struct Republish {
	pub(super) state: kio::ConsumerPassive<TrackState>,
	pub(super) published: kio::ProducerPassive<Published>,
}

impl Republish {
	/// Resolve the ranges in `preferences` as the cursor will, and publish their budget, unless
	/// the cursor already published them or newer.
	pub(super) fn publish(&self, preferences: &Preferences) {
		let Some(published) = self.published.upgrade() else {
			return;
		};
		let (ranges, placed, session, revision) = {
			let current = preferences.read();
			let placed = placed_of(&current, current.ranges().map(|(key, _)| key));
			(
				current.ranges().collect::<Vec<_>>(),
				placed,
				current.session,
				current.revision,
			)
		};
		if published.read().revision >= revision {
			return;
		}
		let state = self.state.read();
		let placed = |key: u64| placed.get(&key).copied();
		let window = Window::keyed_placed(ranges, placed, session, state.latest_live(), &*state);
		drop(state);
		if let Ok(mut current) = published.write()
			&& current.revision < revision
		{
			current.budget = window.budget();
			current.revision = revision;
		}
	}
}

impl Control {
	/// This subscriber's current preferences.
	pub fn subscription(&self) -> Subscription {
		self.subscription.read().subscription()
	}

	/// Replace this subscriber's preferences, updating the producer's aggregate.
	///
	/// Returns [`Error::Closed`] if the track already ended; the update is
	/// meaningless at that point and can usually be ignored.
	pub fn update(&self, subscription: Subscription) -> Result<()> {
		self.subscription.update(subscription)?;
		if let Some(republish) = &self.republish {
			republish.publish(&self.subscription);
		}
		if let Some(mirror) = &self.mirror {
			mirror.sync();
		}
		Ok(())
	}

	/// Ask for a group newer than the newest held, as [`Subscriber::refresh`] does.
	pub fn refresh(&self) -> Refreshing {
		self.target.request()
	}
}

impl Subscriber {
	/// Count the payload of the groups taken from now on only as the caller delivers it,
	/// through the returned [`stats::Bill`], rather than as it is read. A reader that drops
	/// some of what it reads, such as a gateway's jitter buffer, takes it before its first
	/// group, so what it drops counts nothing.
	pub fn bill(&mut self) -> stats::Bill {
		self.stats.bill()
	}

	/// The track's [`Info`], resolved when the subscription was established.
	///
	/// Free, unlike [`Consumer::info`]: subscribing already waited for the info
	/// (SUBSCRIBE_OK on the wire), so a subscriber always has it.
	pub fn info(&self) -> &Info {
		&self.info
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	/// Its [`path`](broadcast::Info::path) is what a catalog's relative `broadcast`
	/// references resolve against.
	pub fn broadcast(&self) -> &broadcast::Info {
		&self.broadcast
	}

	/// Attribute the groups the drift budget skipped since the last read.
	pub(super) fn count_stale(&mut self, meter: &stats::Meter) {
		// An untagged subscriber leaves the count where it is.
		if meter.is_tracked() {
			meter.stale(self.take_stale());
		}
	}

	/// The groups the drift budget skipped since the last call; see [`Cursor::take_stale`].
	pub(in super::super) fn take_stale(&mut self) -> stats::Content {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.take_stale(),
			Inner::Resume(resume, _) => resume.take_stale(),
		}
	}

	/// Read this subscription's track cache without sharing its cursor.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn consume(&self) -> Consumer {
		Consumer::new(self.name.clone(), self.target())
	}

	/// Keep the copy serving this subscription for a later read of its cache.
	#[cfg(feature = "async")]
	pub(crate) fn serving_copy(&self) -> Consumer {
		let track = self.consume();
		track.serving().unwrap_or(track).with_stats(self.stats.clone())
	}

	/// Create a handle for updating this subscriber's delivery preferences.
	pub fn control(&self) -> Control {
		match &self.inner {
			Inner::Plain(cursor) => Control {
				subscription: cursor.subscription.clone(),
				republish: Some(Republish {
					state: cursor.state.passive(),
					published: cursor.published.passive(),
				}),
				mirror: None,
				target: self.target(),
			},
			Inner::Resume(resume, _) => Control {
				subscription: resume.subscription().clone(),
				republish: None,
				mirror: Some(resume.mirror()),
				target: self.target(),
			},
		}
	}

	pub(super) fn target(&self) -> Passive {
		match &self.inner {
			Inner::Plain(cursor) => Backend::Cached(cursor.state.passive()),
			Inner::Resume(_, logical) => Backend::Routed(logical.state.passive()),
		}
	}

	/// The next group to arrive, picking from those held unread in the subscription's
	/// [`Order`].
	///
	/// Returns each group it delivers once while its ranges hold that group throughout: ranges
	/// [`Self::update`] replaced off a group may forget it, so ranges holding it again may
	/// hand it out again, as a new subscription would. A reader that keeps up gets each group
	/// as it lands, out of key under network reordering or loss. One holding several unread,
	/// a backlog or a replayed cache, gets the newest first unless [`Order::Ascending`]: ask
	/// ascending to read them oldest first. A lower group that lands late is still
	/// delivered. Use [`Self::ordered`] if you only want groups whose key is higher than any
	/// previously returned.
	///
	/// Once means once per key: a group the publisher aborts and re-creates, or that
	/// a second route delivers too, is not handed out again. Once a group is past the
	/// budget below, the subscriber stops expecting every group before it, so a gap that
	/// old is never filled, which holds because a timed track refuses a group whose start
	/// rewinds. Widening the budget retries up to 4,096 runs of groups skipped as stale,
	/// even after eviction. Beyond that limit the lowest runs are forgotten. Request
	/// older history with a new subscription.
	///
	/// Groups are semi-reliable, and a live join's `max` is the other thing (alongside
	/// eviction, the publisher's [`Info::max_age`], and a moving start) that decides which of them
	/// arrive. It only ever skips to avoid blocking: a group that landed since the join and holds
	/// something to read is delivered however far the live edge ran ahead, while one still missing or
	/// empty is given up once it drifts further behind than the widest tolerates. The backlog from
	/// before the join is written off past that budget too, so the default [`Start::LATEST`] starts
	/// at the live edge; a history range (a time, position, or oldest start) reads every group it
	/// covers. [`Consumer::fetch_group`] is the way to ask for one old group outright.
	/// Across same-identity route copies, the first group any copy holds in that order is
	/// delivered first.
	/// The budget remains attached to a returned group: if it stalls while newer data
	/// advances, its pending frame read ends with `Error::Stream(StreamError::Old)`.
	///
	/// Widening the ranges offers the groups they newly cover that the cache still holds,
	/// newest first unless [`Order::Ascending`]. Widening the
	/// budget offers the cached groups it skipped as stale and now covers the same way.
	/// Once the track finishes, a reader with nothing left in range ends.
	///
	/// A reader whose [`Subscription::ranges`] all end ends too, once every group in them
	/// was handed out, dropped, skipped as stale, or given up as unfillable, rather than
	/// waiting for an update to widen them: a reader that wants more keeps a range open. A
	/// track an origin serves from whichever of its routes is up ends
	/// the same way, once no route it left may still deliver a group in range.
	/// Later reads return `Ok(None)` immediately too. Widening the ranges with
	/// [`Self::update`] resumes reading the newly covered groups without replaying any read
	/// while the ranges held it throughout.
	///
	/// A group one of [`Subscription::ranges`] starts or ends inside reads only the frames
	/// they cover there. One missing the frames asked for reads [`Error::Lagged`] rather
	/// than starting short.
	///
	/// A reader that never writes groups off for age remembers each gap between the groups it read
	/// that the publisher never accounted for ([`Producer::append_group`] skips them). Past 4,096
	/// of them it ends with a retryable error, and a new subscription reads on.
	///
	/// Returns `Ok(Some(group))` when a group is available, `Ok(None)` when the track is
	/// finished or the ranges are read, or the error when the track has been aborted. A finished
	/// track whose history could not be recovered ends with the error that recovery failed with,
	/// since its groups may still exist: a new subscription asks for them again.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		self.poll_group(false, waiter)
	}

	/// [`Self::poll_recv_group`], picking the group ranked highest by the policy it would go out
	/// at now ([`Pick::Ranked`]) and handing it out only if it ranks above group `above`, when
	/// given: one refused stays unread, and the read is `Pending` until either may rank
	/// elsewhere or another arrives. Nothing ranked lower holds back one ranked higher.
	///
	/// [`Self::rank`] alone judges both, so with `above` given back and the one handed out in
	/// its place, `above` is refused in turn until a rank moves: two never trade places forever.
	#[cfg(feature = "async")]
	pub(crate) fn poll_recv_group_above(
		&mut self,
		above: Option<u64>,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		loop {
			let mut refused = false;
			let admit = |this: &mut Self, reserved: &Reserved| {
				// One refused is worth another look only once `above` falls.
				let admitted = above.is_none_or(|above| {
					this.rank(reserved.key(), None, &kio::Waiter::noop()) > this.rank(above, None, waiter)
				});
				refused = !admitted;
				admitted
			};
			let res = self.poll_group_in(&mut Scan::Arrival(Pick::Ranked(None)), admit, waiter);
			// The refused one ended the peek before it parked on arrivals, and a better may arrive.
			if !(refused && res.is_pending() && self.take_arrivals(waiter)) {
				return res;
			}
		}
	}

	/// Take in the groups that arrived since the last peek, parking `waiter` on the next, and
	/// return whether any did.
	#[cfg(feature = "async")]
	pub(in super::super) fn take_arrivals(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				// Parked first, so one arriving while this looks wakes it.
				let _ = cursor.state.poll(waiter, |_| Poll::<()>::Pending);
				cursor.take_arrivals().is_some()
			}
			Inner::Resume(resume, _) => resume.take_arrivals(waiter),
		}
	}

	/// Whether this reader, or any copy a front reads, holds the group at `key` unread.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn is_unread(&self, key: u64) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.filter.owed.contains(&key),
			Inner::Resume(resume, _) => resume.is_unread(key),
		}
	}

	/// Where group `key`, handed out or not, ranks now by the ranges still wanting it, or else
	/// the last that did, `None` when none reads it. A front ranks by the best of the copies
	/// holding it, under `ranking`, its outermost reader's, or else its own. Parks `waiter` on
	/// what may lower it.
	#[cfg(feature = "async")]
	pub(in super::super) fn rank(&self, key: u64, ranking: Option<&Ranking>, waiter: &kio::Waiter) -> Option<Rank> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.rank(key, ranking, waiter),
			Inner::Resume(resume, _) => resume.rank(key, ranking, waiter),
		}
	}

	/// The next group an arrival read picks, or in key order for `ordered`, skipping any
	/// already handed out.
	pub(super) fn poll_group(&mut self, ordered: bool, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		self.poll_group_in(&mut Scan::next(ordered), |_, _| true, waiter)
	}

	/// [`Self::poll_group`], picking as `scan` says, and refusing the group picked unless
	/// `admit` takes it.
	pub(super) fn poll_group_in(
		&mut self,
		scan: &mut Scan,
		admit: impl FnOnce(&mut Self, &Reserved) -> bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		if let Some(err) = self.exceeded() {
			return Poll::Ready(Err(err));
		}
		// A parked read returns `Pending` without walking its copies. Do not settle it again,
		// since settlement can change placement bookkeeping and wake unrelated readers even
		// though this read made no progress.
		let parked = match &self.inner {
			Inner::Plain(cursor) => cursor.parked(idle::Walk::new(scan.ordered()), waiter),
			Inner::Resume(resume, _) => resume.parked(idle::Walk::new(scan.ordered()), waiter),
		};
		if parked {
			if let Inner::Plain(cursor) = &self.inner
				&& cursor.stale != stats::Content::default()
				&& self.stats.is_tagged()
			{
				self.count_stale(&self.stats.meter());
			}
			return Poll::Pending;
		}
		let res = self.poll_group_unsettled(scan, admit, waiter);
		// What the read settled is billed now, and pays what it can of its readers' debt. The
		// group it hands out stays above the fold until its reader accounts for it.
		let handed = match &res {
			Poll::Ready(Ok(Some(group))) => {
				self.arrival_end = self.arrival_end.max(group.start + 1);
				Some(group.start)
			}
			_ => None,
		};
		self.settle_record(handed);
		// Nothing would wake a parked read for what this settle found.
		match self.exceeded() {
			Some(err) if res.is_pending() => Poll::Ready(Err(err)),
			_ => res,
		}
	}

	pub(super) fn poll_group_unsettled(
		&mut self,
		scan: &mut Scan,
		admit: impl FnOnce(&mut Self, &Reserved) -> bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<group::Consumer>>> {
		// Ahead of the meter: a read that parks again counts only what a peek skipped.
		let walk = idle::Walk::new(scan.ordered());
		match &self.inner {
			Inner::Plain(cursor) if cursor.parked(walk, waiter) => {
				if cursor.stale != stats::Content::default() && self.stats.is_tagged() {
					self.count_stale(&self.stats.meter());
				}
				return Poll::Pending;
			}
			// A resumed read takes its copies' skips only on a full read, which counts them.
			Inner::Resume(resume, _) if resume.parked(walk, waiter) => return Poll::Pending,
			_ => {}
		}
		let res = match self.poll_peek_group(scan, waiter) {
			Poll::Ready(Ok(Some(reserved))) => match admit(self, &reserved) {
				true => return Poll::Ready(self.take(reserved).map(Some)),
				// Refused, it may age out with nothing else to wake the read, which then passes it.
				false => {
					self.watch_stale(&reserved, waiter);
					Poll::Ready(Ok(Some(reserved)))
				}
			},
			res => res,
		};
		// What the peek skipped for age counts even when nothing is handed out.
		self.count_stale(&self.stats.meter());
		match res {
			Poll::Ready(Ok(None)) => Poll::Ready(Ok(None)),
			// Refused: it stays unread. Picked first, so nothing it stays ahead of is admitted
			// either: by rank for a ranked read, or in the subscription's order.
			Poll::Ready(Ok(Some(_))) => Poll::Pending,
			res => res.map(|res| res.map(|_| None).map_err(Error::from)),
		}
	}

	/// Park `waiter` on group `reserved` going stale, as the read that reserved it judges it.
	pub(in super::super) fn watch_stale(&mut self, reserved: &Reserved, waiter: &kio::Waiter) {
		match (&mut self.inner, reserved) {
			(Inner::Plain(cursor), _) => cursor.watch_stale(reserved.key(), waiter),
			(Inner::Resume(resume, _), Reserved::Resume(candidate)) => resume.watch_stale(candidate, waiter),
			(Inner::Resume(..), Reserved::Plain(_)) => unreachable!("a resumed read reserves through a copy"),
		}
	}

	/// Reserve the next group not yet handed out, without moving past it: [`Self::take`]
	/// hands out that exact group, even if its producer evicted it meanwhile.
	pub(in super::super) fn poll_peek_group(
		&mut self,
		scan: &mut Scan,
		waiter: &kio::Waiter,
	) -> Poll<std::result::Result<Option<Reserved>, Failure>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let ordered = scan.ordered();
				// A front's copy learns it is read in key order only from the read.
				if ordered && !cursor.key_order {
					cursor.key_order = true;
					cursor.count_admitted();
				}
				let walk = idle::Walk::new(ordered);
				if cursor.parked(walk, waiter) {
					return Poll::Pending;
				}
				let mut idle = idle::Idle::start(&mut cursor.idle, waiter);
				// A group this read found due but could not let go.
				let mut kept = None;
				let polled = idle.with_waiter(|parked| {
					loop {
						let peeked = match scan {
							Scan::Arrival(pick) => cursor.poll_peek_recv(*pick, parked),
							Scan::Ordered(_) => cursor.poll_peek_next(scan, parked),
							Scan::Yielded => unreachable!(),
						};
						let peeked = match peeked {
							Poll::Pending if matches!(scan, Scan::Yielded) => break Poll::Pending,
							Poll::Pending => {
								// A read that only skipped since its last hand-out settles its write-offs too.
								cursor.retire_written_off();
								break match !self.parks && cursor.is_exhausted(parked) {
									true => {
										if ordered && let Some(end) = cursor.filter.window.end() {
											cursor.pass_end(cursor.end_key.map_or(end, |cap| cap.min(end)));
										}
										Poll::Ready(Ok(None))
									}
									false => Poll::Pending,
								};
							}
							// Classified by the cursor's own filter, which only its sync just now set.
							Poll::Ready(Err(err)) => {
								break Poll::Ready(Err(match cursor.filter.refused.is_some() {
									true => Failure::Refused(err),
									false => Failure::Ended(err),
								}));
							}
							Poll::Ready(Ok(None)) => break Poll::Ready(Ok(None)),
							Poll::Ready(Ok(Some(peeked))) => peeked,
						};
						// A read takes a group held from before it asked only while the max age keeps it
						// fresh: one that lapsed with no feed to judge it leaves the cache, so the read
						// finds a miss and asks upstream, as it would had the cache never held it. One
						// that stays, as on a closed copy, is served as held.
						let key = peeked.group.start;
						if kept != Some(key) {
							let opened = cursor.subscription.opened();
							let due = cursor.state.read().expiring(key, opened);
							if due.is_some() {
								drop(peeked);
								if !TrackState::expire(due, key, opened) {
									kept = Some(key);
								}
								continue;
							}
						}
						if !cursor.record.delivered.contains(peeked.group.start) {
							break Poll::Ready(Ok(Some(Reserved::Plain(peeked))));
						}
						// A replay advances only this copy's cursor, as an ordinary read would.
						cursor.take(peeked);
					}
				});
				idle.finish(&mut cursor.idle, walk, polled.is_pending());
				polled
			}
			Inner::Resume(resume, logical) => {
				let withdrawn = logical.key_order.then_some(&mut logical.withdrawn);
				let polled = resume.poll_peek_group(scan, self.parks, &mut logical.record, withdrawn, waiter);
				polled.map(|res| res.map(|candidate| candidate.map(|candidate| Reserved::Resume(Box::new(candidate)))))
			}
		}
	}

	/// Whether this route copy accounts for every key of `gaps`, which none of the logical
	/// readers that handed out `logical` did: what this copy took itself, wrote off, or gave
	/// up counts, as [`Cursor::accounts`] has it. A copy that is another front's logical
	/// track judges across its own copies.
	pub(in super::super) fn accounts_for(
		&mut self,
		logical: &[&Delivered],
		gaps: &[ops::Range<u64>],
		waiter: &kio::Waiter,
	) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.accounts(gaps, waiter),
			Inner::Resume(resume, own) => {
				let mut taken = Vec::with_capacity(logical.len() + 1);
				taken.push(&own.record.delivered);
				taken.extend_from_slice(logical);
				let gaps: Vec<ops::Range<u64>> = gaps
					.iter()
					.flat_map(|gap| own.record.delivered.gaps(gap.clone()))
					.collect();
				resume.accounts(&taken, &gaps, waiter)
			}
		}
	}

	/// Ask this route copy's fills for the keys of `unproven` that a front's resumed reader
	/// owes and its track cannot prove skipped, once its feed no longer delivers them, as
	/// [`Cursor::ask_kept_out`] does for a cursor's own: its track forgets a skip it was told
	/// once the pool's expiry window passes, and only a fill asks upstream again. A copy that
	/// is another front's logical track asks its serving copy the same way, one level per nesting.
	///
	/// Returns the keys of `unproven` those fills gave up (refused, unfillable, or stale), which
	/// the reader counts as accounted, as one cursor does.
	pub(in super::super) fn ask_unproven(&mut self, unproven: RangeSet<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.ask_unproven(unproven, waiter),
		};
		let mut kept = cursor.routed_out.take().unwrap_or_default();
		cursor.judge_unproven(&mut kept, unproven.clone(), waiter);
		let given_up = kept.misses.given_up();
		let given_up = unproven
			.iter()
			.flat_map(|run| {
				given_up
					.overlapping(run)
					.map(|gone| gone.start.max(run.start)..gone.end.min(run.end))
			})
			.collect();
		cursor.routed_out = Some(kept);
		given_up
	}

	/// Whether a group in `groups` may still land for this subscriber, by the rule
	/// [`Consumer::may_land`] applies: a front's logical track asks every route copy it still
	/// keeps, since one it replaced may land a group the serving copy never will.
	pub(in super::super) fn may_land(
		&self,
		groups: ops::Range<u64>,
		floor: bool,
		grace: Duration,
		delivered: Option<&Delivered>,
		waiter: &kio::Waiter,
	) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => {
				!cursor.state.is_closed() && cursor.state.read().may_land(groups, floor, grace, delivered, waiter)
			}
			Inner::Resume(resume, _) => resume.may_land(groups, floor, grace, delivered, waiter),
		}
	}

	/// Whether an ordered read here still waits for a group in `groups`: one a fill it asked
	/// has yet to answer, one whose head a bounded window asked for, one it holds and parked
	/// before handing out, any while the time it reads from is not placed or, on a received copy,
	/// while nothing landed there or above for a fill to be asked below, unless it asks below
	/// the feed's start without, or one this received
	/// copy's live feed owes within its arrival grace (see `TrackState::owed`). Parks `waiter`
	/// until that grace folds. A front's logical track asks the route copies it keeps.
	pub(in super::super) fn owes(&self, groups: ops::Range<u64>, waiter: &kio::Waiter) -> bool {
		let cursor = match &self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.owes(groups, waiter),
		};
		if groups.is_empty() {
			return false;
		}
		if cursor.misses.as_ref().is_some_and(|misses| misses.wants(&groups)) {
			return true;
		}
		// The live feed counts a group whose head is still asked for as arrived.
		if (cursor.heads.as_ref()).is_some_and(|heads| heads.fetching.range(groups.clone()).next().is_some()) {
			return true;
		}
		let state = cursor.state.read();
		if cursor.awaits_time(&state, groups.end, waiter) {
			return true;
		}
		// A fill asks only for holes below a group that landed here, so until one does it has yet
		// to ask for these. The first to land, a drop, or the track's end wakes the read. One whose
		// read ends asks below the start with no landing: only what it has yet to judge there is
		// unasked. Below a start that is not resolved it asks only for ranges naming a group there,
		// or for unlimited history once the feed's end is known, as `Misses::judge` does.
		let upstream = &state.data.upstream;
		let named = cursor.filter.window.named();
		let asks = match upstream.start {
			FeedStart::Resolved { .. } => !upstream.fills_from_start,
			start => start.key().is_none_or(|start| {
				start <= groups.start || !upstream.fills_from_start && named.is_some_and(|named| named < start)
			}),
		};
		if upstream.anchors.received()
			&& state.data.max_key.is_none_or(|newest| newest < groups.start)
			&& !state.outcome.is_released()
		{
			let window = &cursor.filter.window;
			let budget = window.budget();
			let mut end = groups.end.min(state.final_key().unwrap_or(u64::MAX));
			if !asks {
				end = end.min(upstream.start.key().unwrap_or(0));
			}
			let asked = (state.fills_below(named, &budget).filter(|_| window.end().is_some()))
				.map_or(groups.start, |start| start.clamp(groups.start, end.max(groups.start)));
			let mut unasked = Vec::new();
			let mut from = groups.start;
			while let Some(run) = window.clip_missable(from..asked) {
				from = run.end;
				match &cursor.misses {
					Some(misses) => unasked.extend(misses.unjudged(&run)),
					None => unasked.push(run),
				}
			}
			unasked.push(asked..end);
			let left_out = state.unasked(groups.start..end.max(groups.start), named, &budget);
			let runs = (unasked.iter())
				.filter(|run| !run.is_empty())
				.flat_map(|run| left_out.gaps(run))
				.map(|run| run.start..=run.end - 1);
			if first_open(runs, |key| state.hole_end(key, true)).is_some() {
				return true;
			}
		}
		// The read parked before the groups it holds from `reached` on, on a key the caller may
		// know was skipped. Its answer wakes the read, which then hands them out or gives them up.
		if let Some(reached) = cursor.reached.filter(|reached| *reached < groups.end)
			&& (groups.contains(&reached)
				|| (state.walk(groups.start, cursor.end_key, &cursor.filter.window).next())
					.is_some_and(|slot| slot.group.start < groups.end))
		{
			return true;
		}
		let Some(owed) = cursor.unanswered(&state, groups) else {
			return false;
		};
		if let Some(folds) = state.data.production.arrivals.folds_at(owed, state.arrival_grace()) {
			state.cache.watch_wall(folds, waiter);
		}
		true
	}

	/// The parts of `groups` the publisher declared skipped, as this subscriber knows them: a
	/// front's logical track counts every route it holds.
	/// Parks `waiter` until a change while some of `groups` is not.
	pub(in super::super) fn skipped_in(&self, groups: ops::Range<u64>, waiter: &kio::Waiter) -> RangeSet<u64> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let mut found = RangeSet::new();
				match cursor.state.poll(waiter, |state| skips(state, &groups, &mut found)) {
					Poll::Ready(Err(state)) => state.skipped_in(groups),
					_ => found,
				}
			}
			Inner::Resume(resume, _) => resume.skipped_in(groups, waiter),
		}
	}

	/// Skip an arrival reservation judged stale by a successor on another copy. Only a
	/// wider budget may offer it again, as for a successor on this copy.
	pub(in super::super) fn skip_stale(&mut self, reserved: Reserved) {
		match (&mut self.inner, reserved) {
			(Inner::Plain(cursor), Reserved::Plain(peeked)) => {
				let key = peeked.group.start;
				cursor.advance_arrival(&peeked.group, peeked.arrival.expect("an unordered reservation"));
				if let Poll::Ready(Ok(drift)) = cursor.poll_drift(&cursor.servable(), &kio::Waiter::noop()) {
					cursor.write_off_stale(key, peeked.group.content(), &drift, Stale::Budget);
				}
			}
			(Inner::Resume(resume, logical), Reserved::Resume(candidate)) => {
				resume.skip_stale(*candidate, &mut logical.record)
			}
			_ => unreachable!("a reservation is skipped on the subscriber that made it"),
		}
	}

	/// Hand out the group a [`Self::poll_peek_group`] on this subscriber reserved.
	pub(in super::super) fn take(&mut self, reserved: Reserved) -> Result<group::Consumer> {
		let meter = self.stats.meter();
		let ordered = reserved.ordered();
		let mut handed = false;
		let res = match (&mut self.inner, reserved) {
			(Inner::Plain(cursor), Reserved::Plain(peeked)) => Ok(cursor.take(peeked)),
			(Inner::Resume(resume, logical), Reserved::Resume(candidate)) if !ordered => {
				handed = true;
				let group = resume.take_unordered(*candidate, &mut logical.record.delivered)?;
				logical.record.skipped.forget(group.start..group.start + 1);
				logical.record.settle_passed();
				Ok(group)
			}
			(Inner::Resume(resume, _), Reserved::Resume(candidate)) => resume.take(*candidate),
			_ => unreachable!("a reservation is taken from the subscriber that made it"),
		};
		if !handed && let Ok(group) = &res {
			self.hand_out(group.start, ordered);
		}
		self.count_stale(&meter);
		res.map(|group| {
			let meter = meter.for_group(self.stats_sub.as_ref(), group.start);
			group.with_meter(meter)
		})
	}

	/// [`Self::take`] for a single-copy resume reader, folding both this subscriber's and the
	/// logical reader's `Delivered` under one track lock when backed by a plain cursor.
	pub(in super::super) fn take_with_logical(
		&mut self,
		reserved: Reserved,
		logical_delivered: &mut Delivered,
		logical_terms: FoldTerms<'_>,
	) -> Result<(group::Consumer, bool)> {
		let meter = self.stats.meter();
		match (&mut self.inner, reserved) {
			(Inner::Plain(cursor), Reserved::Plain(peeked)) => {
				let group = cursor.take(peeked);
				cursor.hand_out_with_logical(group.start, logical_delivered, logical_terms);
				self.count_stale(&meter);
				Ok((group.with_meter(meter), true))
			}
			(inner, reserved) => {
				let _ = inner;
				self.take(reserved).map(|group| (group, false))
			}
		}
	}

	/// Retry an ordered read if a group landed after its scan, even before
	/// the wake reaches it. Each plain cursor snapshots its own cache.
	pub(in super::super) fn reopen_cached(&mut self, groups: &RangeSet<u64>) -> bool {
		let cursor = match &mut self.inner {
			Inner::Resume(resume, _) => return resume.reopen_cached(groups),
			Inner::Plain(cursor) => cursor,
		};
		let Some(seen) = cursor.ordered_seen else { return false };
		let state = cursor.state.read();
		let landed = state.data.cached > seen
			&& groups.iter().any(|run| {
				(state.walk(run.start, cursor.end_key, &cursor.filter.window))
					.take_while(|slot| slot.group.start < run.end)
					.any(|slot| slot.cached > seen)
			});
		if landed {
			cursor.ordered_seen = None;
			idle::Idle::disarm(&mut cursor.idle);
		}
		landed
	}

	/// Pass every key below `end` for good, as an ordered read does once it returns a gap ending
	/// there: no group below it is handed out after the gap, and no fill still owes one. Unlike
	/// [`Cursor::pass_end`], stale convictions below it are let go rather than committed: the read
	/// already accounted for every key below the gap, and the gap itself names those in it, so
	/// committing them would report the same groups twice.
	pub(super) fn pass_gap(&mut self, end: u64) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.skip_ordered(end);
				cursor.record.delivered.pass_below(end);
			}
			Inner::Resume(_, logical) => {
				logical.passed = logical.passed.max(end);
				self.skip_ordered(end);
			}
		}
	}

	/// Whether the track aborted with every group this reader could still get settled, so its end is
	/// clean though the track's is not. A front judges its copies' ends itself.
	pub(in super::super) fn drained(&self) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.drained(),
			Inner::Resume(..) => false,
		}
	}

	/// Pass groups another route copy handed out, preserving the arrival cursor and bounds.
	/// Whether that moved the ordered cursor.
	pub(in super::super) fn skip_ordered(&mut self, floor: u64) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.skip_ordered(floor),
			Inner::Resume(resume, logical) => {
				// What it handed out moves, which nothing it parked on notifies.
				let moves = !logical.record.delivered.covers(0..floor);
				if moves {
					resume.disarm();
				}
				// Its retention decisions also need the containing reader's past prefix.
				// This records what is no longer owed, without handing a group out.
				logical.record.skipped.forget(0..floor);
				logical.record.delivered.pass_below(floor);
				moves
			}
		}
	}

	/// Keep group `key`, handed out and waiting on its publisher for stream credit, out of the
	/// record's fold until it is released with `None` or given back: a group that outranks it
	/// may still take its place, which takes back what its publisher told its wire of it.
	#[cfg(feature = "async")]
	pub(crate) fn hold(&mut self, key: Option<u64>) {
		self.held = key;
		if let Inner::Resume(resume, _) = &mut self.inner {
			resume.hold(key);
		}
	}

	/// Take back group `key`, handed out by an unordered read and never read, so a read hands
	/// it out again while it is cached and wanted, as one never handed out. A publisher whose
	/// stream for it waited for credit leaves it to the cache this way when a higher-ranked
	/// group takes the stream's place.
	#[cfg(feature = "async")]
	pub(crate) fn give_back(&mut self, key: u64) {
		self.held.take_if(|held| *held == key);
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.give_back(key),
			Inner::Resume(resume, logical) => {
				logical.record.delivered.remove(key..key + 1);
				resume.give_back(key);
			}
		}
	}

	/// Take back everything this front's copy settled in `run`, which the front discarded: each
	/// group it handed out is owed again while cached, each verdict is reported again, and
	/// what it gave up is judged again. What it still asks a fill for stays asked. The caller
	/// rescans the drops once for every run; see [`Self::rescan_drops`].
	pub(in super::super) fn take_back(&mut self, run: ops::Range<u64>) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.take_back(run),
			Inner::Resume(resume, logical) => {
				logical.record.take_back(run.clone());
				resume.take_back(run);
			}
		}
	}

	/// Record `key` as handed out. An ordered read never goes back, and any reader
	/// stops expecting what is past its budget, so only the gaps within it cost memory.
	pub(super) fn hand_out(&mut self, key: u64, ordered: bool) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.hand_out(key, ordered),
			Inner::Resume(resume, logical) => {
				let record = &mut logical.record;
				if ordered {
					// What a copy gave up below the group is the reader's gap, reported before the
					// group: taken first, since passing the keys below counts them handed out, and
					// a copy reports none it counts so.
					for (run, hole) in resume.take_drops_below(key, &record.delivered) {
						record.pending.insert(run, Pending::own(hole));
					}
					record.skipped.forget(0..key + 1);
					record.delivered.pass_below(key);
				}
				record.delivered.insert(key);
				resume.forget_past_budget(&mut record.delivered);
				record.settle_passed();
			}
		}
	}

	/// Forget the gaps in `delivered` below each group past the budget of `terms` now: one
	/// landing there would be written off. The terms are the reader's whose `delivered` this is,
	/// which a front's copy, its ranges raised to a resume point, cannot judge by its own. No gap
	/// at or above `keep` is forgotten.
	pub(in super::super) fn forget_past_budget(
		&self,
		delivered: &mut Delivered,
		terms: FoldTerms<'_>,
		keep: Option<u64>,
	) {
		match &self.inner {
			Inner::Plain(cursor) => cursor.forget_past_budget([(delivered, terms)], keep),
			Inner::Resume(resume, _) => resume.forget_past(delivered, terms, keep),
		}
	}

	/// How many runs of groups this subscriber's arrival read owes.
	#[cfg(test)]
	pub(in super::super) fn owed_runs(&self) -> usize {
		match &self.inner {
			Inner::Plain(cursor) => cursor.filter.owed.len(),
			Inner::Resume(..) => 0,
		}
	}

	/// The front's reader this subscriber resumes through.
	#[cfg(all(test, feature = "async"))]
	pub(in super::super) fn resumed(&self) -> &super::super::resume::Subscriber {
		match &self.inner {
			Inner::Resume(resume, _) => resume,
			Inner::Plain(_) => panic!("not a front's subscriber"),
		}
	}

	/// How many runs of handed-out groups this subscriber remembers.
	#[cfg(test)]
	pub(in super::super) fn delivered_runs(&self) -> usize {
		self.record().delivered.runs()
	}

	/// Bill what this reader settled, retire the gaps its ranges left behind, and pay what it
	/// can of the debt its track left its readers.
	pub(in super::super) fn settle_record(&mut self, handed: Option<u64>) {
		let held = self.held;
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let window = &cursor.filter.window;
				let from = window.start().map_or(0, |start| start.max(cursor.min_key));
				let state = &cursor.state;
				let ranges = window
					.is_settled()
					.then(|| window.groups().map(std::borrow::Cow::Borrowed))
					.flatten();
				let placed = (!(window.is_pending() && window.held().is_empty())).then(|| window.held());
				let reader = Standing {
					from,
					handed,
					held,
					ranges,
					reports: cursor.drops.is_some(),
				};
				let skips: Option<&dyn SkipLookup> = cursor.drops.is_none().then_some(state);
				match cursor.misses.as_deref_mut() {
					Some(misses) => cursor
						.record
						.settle_with(|| state.read().cache.clone(), misses, reader, skips),
					None => cursor
						.record
						.settle_with(|| state.read().cache.clone(), &mut (), reader, skips),
				}
				if cursor.record.crowded() {
					let mut gaps = cursor.record.gaps();
					cursor.look_up_gaps(&mut gaps);
					cursor.record.judge_gaps(gaps, cursor.drops.is_some(), placed);
				}
			}
			Inner::Resume(resume, logical) => {
				let state = &logical.state;
				let reports = logical.dropping;
				resume.settle_record(handed, held, reports, &mut logical.record, || {
					state.read().cache.clone()
				});
			}
		}
	}

	/// Judge the gaps against the current placed ranges before a publisher edits them.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "used by async publisher runs"))]
	pub(crate) fn judge_current_gaps(&mut self, reports: bool) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let window = &cursor.filter.window;
				let placed = (!(window.is_pending() && window.held().is_empty())).then(|| window.held());
				let mut gaps = cursor.record.gaps();
				cursor.look_up_gaps(&mut gaps);
				cursor.record.judge_gaps(gaps, reports, placed);
			}
			Inner::Resume(resume, logical) => {
				resume.judge_current_gaps(&mut logical.record, reports);
			}
		}
	}

	/// Whether `err`, which a group read failed with, says only that a finished track's history
	/// could not be recovered: every group handed out before it is good.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn lost_history(&mut self, err: &Error) -> bool {
		err.retryable()
			&& self.exceeded().is_none()
			&& matches!(self.poll_finished(&kio::Waiter::noop()), Poll::Ready(Ok(_)))
	}

	/// Why this reader ended, once its record passed [`MAX_GAPS`](super::super::record::MAX_GAPS):
	/// the publisher left that many starts between the groups it served unnamed. Every group read
	/// fails with it from then on.
	pub(crate) fn exceeded(&self) -> Option<Error> {
		self.record().exceeded()
	}

	/// Set each of `gaps`, between two keys a reader settled, to what is said here of it.
	pub(in super::super) fn look_up_gaps(&self, gaps: &mut [(ops::Range<u64>, Gap)]) {
		match &self.inner {
			Inner::Plain(cursor) => cursor.look_up_gaps(gaps),
			Inner::Resume(resume, _) => resume.look_up_gaps(gaps),
		}
	}

	/// Leave this reader's track's readers `debt` to pay, as a reclaim that found nothing cheaper
	/// to shed would, so the next settle folds what each record settled for good.
	#[cfg(all(test, feature = "async"))]
	pub(crate) fn owe(&self, mut debt: u64) {
		let cache = match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().cache.clone(),
			Inner::Resume(_, logical) => logical.state.read().cache.clone(),
		};
		cache.owe_readers(&mut debt);
	}

	/// What this reader settled.
	pub(crate) fn record(&self) -> &Record {
		match &self.inner {
			Inner::Plain(cursor) => &cursor.record,
			Inner::Resume(_, logical) => &logical.record,
		}
	}

	/// What this reader settled, for its publisher to record what its wire was told.
	pub(crate) fn record_mut(&mut self) -> &mut Record {
		match &mut self.inner {
			Inner::Plain(cursor) => &mut cursor.record,
			Inner::Resume(_, logical) => &mut logical.record,
		}
	}

	/// Forget what this reader reported of `range`, which its publisher never told its wire: a
	/// run given up below where delivery starts. Ranges that later ask for it report it again,
	/// on a front through whichever copy serves then.
	pub(crate) fn untell(&mut self, range: ops::Range<u64>) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.record.untell(range),
			Inner::Resume(resume, logical) => {
				logical.record.untell(range.clone());
				resume.untell(range);
			}
		}
	}

	/// Record `key` as final in `reported` when this subscriber is already tracking drops, so a
	/// front's copy coalesces each handed-out group with the skipped runs between them without
	/// adding runs to a copy that never polls drops.
	pub(in super::super) fn settle_if_dropping(&mut self, key: u64) {
		let Some(end) = key.checked_add(1) else {
			return;
		};
		match &mut self.inner {
			Inner::Plain(cursor) if cursor.drops.is_some() => {
				cursor.record.tell(key..end, Report::Final);
			}
			Inner::Resume(_, logical) if logical.dropping => {
				logical.record.tell(key..end, Report::Final);
			}
			_ => {}
		}
	}

	/// Rescan the track's recorded drops on the next drop poll, once delivery has widened below
	/// where an earlier start held drops back.
	pub(crate) fn rescan_drops(&mut self) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.record.rescan = true,
			// Each copy scans its own drops, and the reader the skips its copies declared.
			Inner::Resume(resume, logical) => {
				logical.record.rescan = true;
				resume.rescan_drops();
			}
		}
	}

	/// How many runs of groups written off as stale this subscriber remembers.
	#[cfg(test)]
	pub(super) fn written_off_runs(&self) -> usize {
		match &self.inner {
			Inner::Plain(cursor) => cursor.record.written_off.iter().count(),
			Inner::Resume(..) => 0,
		}
	}

	/// Whether an unread cached group needs this subscription, without moving its cursor.
	pub(in super::super) fn has_unread_group(&self, unread: &Unread<'_>) -> bool {
		let cursor = match &self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.has_unread_group(unread),
		};
		let state = cursor.state.read();
		let asked = cursor.filter.window.budget();
		let floor = cursor.floor().max(unread.start);
		let budget = asked.clone().clamped(state.max_age_bound());
		let edge = state.drift_edge(&cursor.servable());
		let local = unread
			.after_expiry
			.map(|waiter| (cursor.servable().below(unread.end), waiter));
		let eligible = |key: u64| {
			key >= floor
				&& super::super::subscription::before_end(key, unread.end)
				&& cursor.filter.window.contains(key)
				&& !unread.delivered.contains(key)
				&& state
					.gives_up(key, &edge, asked.at(key), cursor.filter.joined.at())
					.is_none() && local.as_ref().is_none_or(|(servable, waiter)| {
				key >= cursor.next_key
					&& state.arrival(key, servable).is_some()
					&& state
						.poll_stale(
							key,
							&cursor.servable(),
							match state.keeps(key, cursor.filter.joined.at()) {
								true => state.max_age_bound().unwrap_or(Duration::MAX),
								false => budget.at(key),
							},
							None,
							waiter,
						)
						.is_none()
			})
		};
		// What a widening owes, the walk has yet to take in, or lifting the local cap would:
		// a group past it is unread, not gone.
		let owed = cursor.owed(&Admitted::new(&cursor.filter.window, cursor.floor(), None));
		let last = unread.end.map(|end| end.checked_sub(1));
		let owed = || {
			owed.iter().any(|run| {
				let end = match last {
					Some(Some(last)) => (*run.end()).min(last),
					Some(None) => return false,
					None => *run.end(),
				};
				*run.start() <= end
					&& state
						.data
						.lookup
						.range(*run.start()..=end)
						.any(|(key, slot)| eligible(*key) && slot.is_walked())
			})
		};
		// A group a fill brought never arrives, so only a key-order walk reaches it.
		let ahead = || {
			cursor.key_order
				&& (state.walk(floor.max(cursor.next_key), unread.end, &cursor.filter.window))
					.any(|slot| eligible(slot.group.start))
		};
		state.readable()
			&& (state.arrivals_from(cursor.index).any(|entry| {
				eligible(entry.key)
					&& state
						.data
						.lookup
						.get(&entry.key)
						.is_some_and(|slot| slot.stamp == entry.stamp && slot.is_walked())
			}) || owed() || ahead())
	}

	/// The keys that landed on this copy since the last call, below `below`.
	pub(in super::super) fn late(&mut self, below: u64) -> Vec<u64> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.late(below),
			Inner::Resume(resume, _) => resume.late(below),
		}
	}

	/// Report the groups that landed below where this key-order reader had read, which it
	/// never hands out, as given up `Old`. A group it handed out or judged stale is already
	/// settled, so the record blocks it.
	pub(super) fn note_late(&mut self) {
		let mut late = match &mut self.inner {
			Inner::Plain(cursor) => cursor.late(cursor.next_key),
			// Past the newest gap returned and group handed out, as a plain cursor's next key
			// is: a drop reported settles its keys but reads past nothing.
			Inner::Resume(resume, logical) => resume.late(logical.passed.max(resume.next_key())),
		};
		// A copy's window can be wider than this reader's ranges and bounds, so a late key they
		// leave out is no gap of this reader's, as the plain path's window already clips it.
		if matches!(self.inner, Inner::Resume(..)) {
			late.retain(|key| !self.runs_in_range(*key, key.saturating_add(1)).is_empty());
		}
		let record = match &mut self.inner {
			Inner::Plain(cursor) => &mut cursor.record,
			Inner::Resume(_, logical) => &mut logical.record,
		};
		for key in late {
			if let Some(end) = key.checked_add(1) {
				DropCursor::give_up(record, key..end, Hole::superseded());
			}
		}
	}

	/// Record `key` as served, so no cut or drop of it is reported afterwards.
	pub(super) fn settle(&mut self, key: u64) {
		if let Some(end) = key.checked_add(1) {
			self.settle_range(key..end);
		}
	}

	/// The drops reported to an [`Ordered`] and taken back since the last call, which a
	/// widened budget asks again (see [`Cursor::rejudge`]).
	pub(super) fn take_withdrawn(&mut self) -> RangeSet<u64> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.withdrawn.as_mut().map(std::mem::take).unwrap_or_default(),
			Inner::Resume(_, logical) => std::mem::take(&mut logical.withdrawn),
		}
	}

	/// Record `keys` as served or reported, so no cut or drop of them is reported again.
	pub(super) fn settle_range(&mut self, keys: ops::Range<u64>) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.record.tell(keys, Report::Final);
				// The walk parked on these keys may now pass them, and nothing notifies it.
				idle::Idle::disarm(&mut cursor.idle);
			}
			Inner::Resume(resume, logical) => {
				logical.record.tell(keys.clone(), Report::Final);
				resume.settle_own(keys);
			}
		}
	}

	/// The ordered read reading this copy told `keys` as a gap. Where the track's own publisher
	/// still owes them, this copy stops waiting on them (see [`Cursor::unanswered`]); a received
	/// copy's live feed judges its own debt.
	pub(in super::super) fn settle_own(&mut self, keys: ops::Range<u64>) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				if cursor.state.read().own_publisher() {
					cursor.record.tell(keys, Report::Final);
					idle::Idle::disarm(&mut cursor.idle);
				}
			}
			Inner::Resume(resume, _) => resume.settle_own(keys),
		}
	}

	/// Pending while a waiting time start below `end` holds back a gap an [`Ordered`] read at
	/// `from` would return; see [`Cursor::poll_gap_held`]. A resumed reader's own window owes
	/// every key from the read until a copy places its time starts, so [`Self::next_in_range`]
	/// already holds such a gap.
	pub(super) fn poll_gap_held(&mut self, from: u64, end: u64, waiter: &kio::Waiter) -> Poll<()> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.poll_gap_held(from, end, waiter),
			Inner::Resume(..) => Poll::Ready(()),
		}
	}

	/// The key cursor behind [`Ordered`], which owns the only public door to it.
	#[cfg(test)]
	pub(in super::super) fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		self.poll_group(true, waiter)
	}

	/// Feed a front's ordered reader that holds no gap yet; see [`Cursor::fresh_order`]. Only a
	/// drop scan not yet run takes it.
	pub(in super::super) fn feed_fresh_order(&mut self) {
		if let Inner::Plain(cursor) = &mut self.inner {
			cursor.fresh_order = true;
		}
	}

	/// Read this track's groups in key order instead of arrival order.
	///
	/// Consumes the subscriber, so one handle carries exactly one cursor: an
	/// arrival-order [`Subscriber`] or a key-order [`Ordered`], never both at once.
	/// After arrival reads, ordering starts above the highest group handed out.
	/// Lower keys are passed even if they arrive later. [`Ordered::poll_largest`] reports the
	/// current largest location again, whatever [`Self::poll_largest`] already reported.
	pub fn ordered(mut self) -> Ordered {
		self.largest = Reported::default();
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.withdrawn = Some(RangeSet::new());
				cursor.key_order = true;
				cursor.fresh_order = true;
				cursor.count_admitted();
			}
			Inner::Resume(_, logical) => logical.key_order = true,
		}
		let at = self.arrival_end;
		if at > 0 {
			// Both the group walk and the gap scan must start past the arrival reads.
			self.settle_range(0..at);
			self.pass_gap(at);
		}
		Ordered {
			inner: self,
			held: None,
			reading: None,
			gaps: BTreeMap::new(),
			at,
			started: false,
			idle: None,
			skips: None,
		}
	}

	/// Drive time-anchor lookups and register placement wakeups through this subscriber (plain or
	/// nested front), so a caller waiting only on skips still resolves `Start::Time(t)` anchors.
	pub(in super::super) fn poll_place_anchors(&mut self, waiter: &kio::Waiter) {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => {
				resume.poll_place_anchors(waiter);
				return;
			}
		};
		loop {
			let revision = cursor.filter.revision;
			cursor.sync();
			cursor.look_up(waiter);
			if cursor.filter.revision != revision {
				idle::Idle::reopen(&mut cursor.idle);
			}
			if cursor.filter.window.is_settled() || cursor.filter.refused.is_some() {
				return;
			}
			let window = &cursor.filter.window;
			let _ = cursor.state.poll(waiter, |state| {
				state.watch_places(window.asks(), waiter);
				Poll::<()>::Pending
			});
			if cursor.watch_time() {
				idle::Idle::reopen(&mut cursor.idle);
				continue;
			}
			return;
		}
	}

	/// Poll the opt-in skip-run cursor for [`Ordered::poll_next_skip`].
	pub(super) fn poll_next_skip(
		&mut self,
		slot: &mut Option<Box<ordered::SkipCursor>>,
		waiter: &kio::Waiter,
	) -> Poll<Option<ops::Range<u64>>> {
		let (polled, account) = match &mut self.inner {
			Inner::Plain(cursor) => {
				let skips = slot.get_or_insert_with(|| Box::new(ordered::SkipCursor::plain()));
				let polled = loop {
					let revision = cursor.filter.revision;
					cursor.sync();
					cursor.look_up(waiter);
					if cursor.filter.revision != revision {
						idle::Idle::reopen(&mut cursor.idle);
					}
					let _ = cursor.subscription.poll_ref(waiter, |_| Poll::<()>::Pending);
					let window = &cursor.filter.window;
					let window_rev = cursor.filter.revision;
					let (min_key, end_key) = (cursor.min_key, cursor.end_key);
					let mut scan = |state: &TrackState| -> bool {
						let ordered::SkipSource::Plain { seen, scanned } = &mut skips.source else {
							unreachable!("plain subscriber uses plain skip cursor")
						};
						let drops = &state.data.drops;
						let fin = state.final_key().unwrap_or(u64::MAX);
						let span = min_key..end_key.unwrap_or(u64::MAX).min(fin).max(min_key);
						let current = (span.clone(), window_rev);
						let full = scanned.as_ref() != Some(&current);
						if full {
							skips.queued.clear();
							for (run, hole) in drops.map.overlapping(&span) {
								if *hole == Hole::Skip {
									ordered::queue_skips(
										&mut skips.queued,
										&skips.reported,
										run.clone(),
										&span,
										window,
									);
								}
							}
							*scanned = Some(current);
						} else if drops.changes.revision() != *seen {
							for run in drops.changes.since(*seen) {
								if state.skipped(run.start) {
									ordered::queue_skips(&mut skips.queued, &skips.reported, run, &span, window);
								}
							}
						}
						*seen = drops.changes.revision();
						!skips.queued.is_empty()
					};
					let mut closed = false;
					match cursor.state.poll(waiter, |state| match scan(state) {
						true => Poll::Ready(()),
						false => {
							state.watch_places(window.asks(), waiter);
							Poll::Pending
						}
					}) {
						Poll::Ready(Ok(())) => {}
						Poll::Ready(Err(state)) => {
							scan(&state);
							closed = true;
						}
						Poll::Pending => {}
					}
					if let Some(run) = skips.pop() {
						break Poll::Ready(Some(run));
					}
					if cursor.watch_time() {
						idle::Idle::reopen(&mut cursor.idle);
						continue;
					}
					if closed {
						break Poll::Ready(None);
					}
					break Poll::Pending;
				};
				(polled, cursor.state.read().cache.clone())
			}
			Inner::Resume(resume, logical) => {
				let skips = slot.get_or_insert_with(|| Box::new(ordered::SkipCursor::resume()));
				let logical_closed = logical.state.poll(waiter, |_| Poll::<()>::Pending).is_ready();
				let polled = resume.poll_next_skip(skips, logical_closed, waiter);
				(polled, logical.state.read().cache.clone())
			}
		};
		if let Some(skips) = slot.as_deref_mut() {
			skips.settle(|| account);
		}
		polled
	}

	/// Whether `other` was cloned from this subscriber (shares the same underlying state).
	pub fn is_clone(&self, other: &Self) -> bool {
		match (&self.inner, &other.inner) {
			(Inner::Plain(a), Inner::Plain(b)) => a.state.is_clone(&b.state),
			(Inner::Resume(a, _), Inner::Resume(b, _)) => a.subscription().same_channel(b.subscription()),
			_ => false,
		}
	}

	/// Where delivery starts once `opening.first` goes out first: the lowest group below it this
	/// read holds unread and `opening.serves`, or no higher than where the source's feed starts,
	/// passing every group from there that was given up or is held and can't be served. Never
	/// above the first group out, which is served.
	///
	/// A read handing out the newest first has yet to deliver the groups it holds below the
	/// first out, and a newer group's stream can beat where the source's feed starts: resolving
	/// from the first group alone would drop the older ones for good.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn delivery_start<V: Eq + Clone>(&self, opening: Opening<'_, V>) -> u64 {
		let Opening {
			first,
			source,
			given_up,
			serves,
		} = opening;
		let held_below = |from: u64| self.lowest_unread(from).filter(|held| held.start < first);
		let mut lowest = first;
		let mut from = 0;
		while let Some(held) = held_below(from) {
			from = held.start + 1;
			if serves(&held) {
				lowest = held.start;
				break;
			}
		}
		let mut start = source.map_or(lowest, |source| source.min(lowest));
		// This stops at the lowest servable group at the latest. Adjacent runs given up with
		// different errors stay separate, so walk them all.
		while start < first {
			let given_up = given_up.get_key_value(&start).map(|(run, _)| run.end);
			let unservable = || {
				let held = held_below(start)?;
				(held.start == start && !serves(&held)).then_some(start + 1)
			};
			match given_up.or_else(unservable) {
				Some(end) => start = end.min(first),
				None => break,
			}
		}
		start
	}

	/// The lowest group at or above `from` an arrival read holds unread, on any copy it reads:
	/// a read handing out the newest first has yet to deliver it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(in super::super) fn lowest_unread(&self, from: u64) -> Option<group::Consumer> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.lowest_unread(from),
			Inner::Resume(resume, _) => resume.lowest_unread(from),
		}
	}

	/// The lowest group at or above `from` an arrival read holds unread that `delivered` lacks
	/// and some budget still reads: past any one stale even at its track's max age bound,
	/// judged by the read that holds it.
	pub(in super::super) fn lowest_owed(&mut self, from: u64, delivered: &Delivered) -> Option<u64> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.lowest_owed(from, delivered),
			Inner::Resume(resume, _) => resume.lowest_owed(from, delivered),
		}
	}

	/// Poll for where the source's feed starts, raised to this cursor's floor, once
	/// resolved: the first group a publisher tells its peer it serves. A feed starting
	/// below the floor serves the floor's group too, and a fill this cursor waits on starts it
	/// lower still. `None` when the source declares none and no fill is out.
	///
	/// Where a reader that waits on each group in key starts when [`Self::floor`] names
	/// none: groups arrive newest first, so the first to arrive is not the oldest served.
	///
	/// Pending too while a time start waits on the groups held to place it, since where its
	/// range starts is unknown until then, unless the floor sits at or past that time, as a
	/// pre-lite-07 wire's start does: the group containing it is out of range then. Likewise
	/// while a live join waits on its upstream's answer to place it: a start answered before
	/// then names none for it, for good.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "session-only"))]
	pub(crate) fn poll_start(&mut self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		self.poll_start_from(true, waiter)
	}

	/// [`Self::poll_start`] without the fill this cursor waits on: only where the source says
	/// its feed starts, raised to the floor. A pre-lite-06 join at the latest group reaches
	/// below its first group only for that, never for history a reader's fill asks.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "session-only"))]
	pub(crate) fn poll_declared_start(&mut self, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		self.poll_start_from(false, waiter)
	}

	/// [`Self::poll_start`], lowered to the fill this cursor waits on if `fills`.
	pub(in super::super) fn poll_start_from(&mut self, fills: bool, waiter: &kio::Waiter) -> Poll<Option<u64>> {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.poll_start(fills, waiter),
		};
		let start = ready!(Consumer::poll_state_start(&cursor.state, waiter));
		cursor.sync();
		let floor = cursor.min_key;
		// A refused read places nothing more: its next read fails with the refusal.
		let unplaced = |filter: &Filter| {
			filter.refused.is_none() && (filter.window.is_waiting_above(floor) || filter.window.is_reaching())
		};
		if unplaced(&cursor.filter) {
			// Registered before syncing again, so a change placing it after this wakes it, such
			// as the upstream's answer to the range asked, or a group placing a time. A closed
			// track places it at once, since nothing more can arrive.
			let window = &cursor.filter.window;
			let closed = cursor
				.state
				.poll(waiter, |state| {
					state.watch_places(window.asks(), waiter);
					Poll::<()>::Pending
				})
				.is_ready();
			cursor.sync();
			if !closed && unplaced(&cursor.filter) {
				return Poll::Pending;
			}
		}
		let start = start.map(|start| start.max(cursor.floor()));
		let filling = (cursor.misses.as_ref())
			.filter(|_| fills)
			.and_then(|misses| misses.lowest());
		Poll::Ready(match (start, filling) {
			(Some(start), Some(filling)) => Some(start.min(filling)),
			(start, filling) => start.or(filling),
		})
	}

	/// The lowest group this subscriber's ranges name, as resolved here when it last read:
	/// `None` while one reaches back to the oldest group still around, or a live join still
	/// waits on the first group from the live feed.
	///
	/// Where a reader that waits on each group in key starts, rather than at whatever
	/// arrives first, which newest-first delivery makes the latest.
	pub fn floor(&self) -> Option<u64> {
		let start = match &self.inner {
			Inner::Plain(cursor) => cursor.filter.window.start(),
			Inner::Resume(resume, _) => resume.floor(),
		};
		Some(start?.max(self.bounds().start))
	}

	/// Range placements to check since the last call, or all after a rebuild.
	/// Only the owner (a publisher or the parent reader of a copy) drains these IDs.
	pub(crate) fn take_changes(&mut self) -> Option<BTreeSet<u64>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				// A placement check alone need not recount every upstream ask. Reads still
				// check refusals and the serving copy's policy on every sync.
				if cursor.sync_placements() {
					cursor.ask();
				}
				cursor.filter.window.take_changes()
			}
			Inner::Resume(resume, _) => resume.take_changes(),
		}
	}

	/// Each of this subscriber's ranges keyed in `keys` as resolved here, in that order: its
	/// first group and exclusive end, `None` while open, or `None` for one whose start still
	/// waits on the live feed or a lookup, or that isn't held. One empty as given, or that only
	/// resolves empty, ends at or below its start.
	///
	/// A publisher tells its peer where a live join or time start landed, which the peer
	/// can't work out from the groups it receives. Settles the ranges once for the batch, so
	/// asking for k of them costs O(k log n) past that.
	pub(crate) fn resolved_keys(&mut self, keys: impl IntoIterator<Item = u64>) -> Vec<Option<Resolved>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				keys.into_iter()
					.map(|key| cursor.filter.window.resolved_key(key))
					.collect()
			}
			Inner::Resume(resume, _) => resume.resolved_keys(keys),
		}
	}

	/// Whether what this subscriber reads says where the live feed is: a local track does, and a
	/// lite copy once its upstream answered with the edge, or on a wire before lite-07 once it
	/// holds a live group, or once it ended (see [`Producer::await_edge`],
	/// [`Producer::edge_from_groups`]). `false` while a front's reader has no copy serving.
	/// Registers `waiter` for the answer, the end, or the first live group starting.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn knows_edge(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let polled = cursor.state.poll(waiter, |state| match state.knows_edge() {
					true => Poll::Ready(()),
					false => Poll::Pending,
				});
				match polled {
					Poll::Ready(Ok(())) => true,
					Poll::Ready(Err(state)) => state.knows_edge(),
					Poll::Pending => false,
				}
			}
			Inner::Resume(resume, _) => resume.knows_edge(waiter),
		}
	}

	/// Whether [`Self::peek_largest`] is the track's own largest position, `None` a track with no
	/// group, so this hop may tell a peer so: a local track's is, and a wire copy's once its
	/// upstream answered with the edge, or its declared end leaves room for no later group. An
	/// ended copy its upstream never told the largest [`Self::knows_edge`] without vouching for
	/// it. `false` while a front's reader has no copy serving. Registers `waiter` for that.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn vouches_edge(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let polled = cursor.state.poll(waiter, |state| match state.vouches_edge() {
					true => Poll::Ready(()),
					false => Poll::Pending,
				});
				match polled {
					Poll::Ready(Ok(())) => true,
					Poll::Ready(Err(state)) => state.vouches_edge(),
					Poll::Pending => false,
				}
			}
			Inner::Resume(resume, _) => resume.vouches_edge(waiter),
		}
	}

	/// What this subscriber gave up below `below` and queued without judging anything anew, for
	/// a front's ordered read about to pass those keys (see [`resume::Subscriber::take_drops_below`]).
	pub(in super::super) fn take_queued_drops(&mut self, below: u64) -> Vec<(ops::Range<u64>, Hole)> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let mut taken = Vec::new();
				while let Poll::Ready(drop) = cursor.poll_drop(false, &kio::Waiter::noop()) {
					taken.push(drop);
				}
				taken
			}
			Inner::Resume(resume, logical) => {
				let mut taken: Vec<_> = std::iter::from_fn(|| logical.record.next_pending(logical.key_order)).collect();
				taken.extend(resume.take_drops_below(below, &logical.record.delivered));
				taken
			}
		}
	}

	/// [`Consumer::first_arrived`], a front's reader counting every copy it has read.
	pub(in super::super) fn first_arrived(&self) -> Option<u64> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().data.production.arrivals.lowest(),
			Inner::Resume(resume, _) => resume.first_arrived(),
		}
	}

	/// The keys below `below` a fill here refused, which a front's ordered read is about to pass:
	/// the live feed may still deliver one, so [`Self::take_queued_drops`] names none of them.
	pub(in super::super) fn refused_below(&self, below: u64) -> Vec<ops::Range<u64>> {
		match &self.inner {
			Inner::Plain(cursor) => match &cursor.misses {
				Some(misses) => (misses.refused().overlapping(&(0..below)))
					.map(|run| run.start..run.end.min(below))
					.collect(),
				None => Vec::new(),
			},
			Inner::Resume(resume, _) => resume.refused_below(below),
		}
	}

	/// The groups this reader is owed that nothing here brings back, and why.
	pub(in super::super) fn unrecovered(&self) -> Failed {
		match &self.inner {
			Inner::Plain(cursor) => {
				(cursor.misses.as_ref()).map_or_else(Failed::default, |misses| misses.unrecovered().clone())
			}
			Inner::Resume(resume, _) => resume.unrecovered(),
		}
	}

	/// Whether this subscriber reads the track's own publisher's copy, which holds every group
	/// it produced and still keeps, so a range resolved here is what the source answers.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reads_source(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().own_publisher(),
			Inner::Resume(resume, _) => resume.reads_source(waiter),
		}
	}

	/// Where the source starts a range from `start`, below `end` when bounded, for a reader
	/// told of its misses from `reach`, read on the track's own publisher's copy (see
	/// [`Self::reads_source`]).
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn source_start(
		&mut self,
		start: u64,
		reach: u64,
		end: Option<u64>,
		waiter: &kio::Waiter,
	) -> SourceStart {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().source_start(start, reach, end),
			Inner::Resume(resume, _) => resume.source_start(start, reach, end, waiter),
		}
	}

	/// Whether the copy this subscriber reads places a range only where its publisher would,
	/// from that publisher's answer for it or groups proving it, so [`Self::resolved_keys`]
	/// needs no other range answered first. `false` while a front's reader has no copy serving.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn places_as_upstream(&mut self, waiter: &kio::Waiter) -> bool {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().data.upstream.anchors == Anchors::Wire,
			Inner::Resume(resume, _) => resume.places_as_upstream(waiter),
		}
	}

	/// Where a live join placed at `placed` starts under `budget`. A publisher passes
	/// [`Duration::MAX`] so only the serving copy's own bound limits the history it
	/// reports. See [`TrackState::join_start`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn join_start(&self, placed: u64, budget: Duration) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().join_start(placed, budget),
			// Cloned out first, so the logical track's lock is released before the copy's is taken.
			Inner::Resume(_, logical) => {
				let routes = logical.state.read().data.clone();
				routes.serving().map_or(placed, |copy| copy.join_start(placed, budget))
			}
		}
	}

	/// The first group held from `placed` up that `budget` leaves fresh, read on the copy this
	/// subscriber reads; see [`TrackState::fresh_start`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn fresh_start(&self, placed: u64, budget: Duration, cap: Option<u64>) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().fresh_start(placed, budget, cap),
			Inner::Resume(_, logical) => {
				let routes = logical.state.read().data.clone();
				routes
					.serving()
					.map_or(placed, |copy| copy.fresh_start(placed, budget, cap))
			}
		}
	}

	/// The first drop of `run` this subscriber's track holds that settles it, with why, which a
	/// start lowered to it owes once [`Self::untell`] forgot it: a stale one only under the
	/// budget and groups its drop scan judges by. A front's reader reads its retained skips and
	/// its serving copy's drops, less what another copy may still deliver, as its polls report
	/// them. Looked up one at a time, so a caller walking a long history holds none of it.
	/// Pending, parking `waiter`, while a front's serving route has yet to answer: no verdict is
	/// known there yet, which is not the same as none.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn next_settled_drop(
		&self,
		run: ops::Range<u64>,
		waiter: &kio::Waiter,
	) -> Poll<Option<(ops::Range<u64>, Hole)>> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let asked = cursor.filter.window.budget();
				Poll::Ready((cursor.state.read()).next_settled_drop(run, &asked, cursor.judged()))
			}
			Inner::Resume(resume, logical) => resume.next_settled_drop(run, &logical.record.delivered, waiter),
		}
	}

	/// This subscriber's ranges keyed in `keys` while their time starts wait on the groups
	/// held to place them, or on its route copies for a reader following them: each one's
	/// time, and the exclusive end it resolved to. `None` for one that resolved.
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn waiting_keys(&mut self, keys: impl IntoIterator<Item = u64>) -> Vec<Option<(u64, Option<u64>)>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				keys.into_iter()
					.map(|key| cursor.filter.window.waiting_key(key))
					.collect()
			}
			Inner::Resume(resume, _) => resume.waiting_keys(keys),
		}
	}

	/// Each requested range's groups and whether it still awaits placement, in one window.
	/// Returns the [`Self::placements`] it read them at.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn coverage(
		&mut self,
		ids: impl Iterator<Item = u64>,
		visit: impl FnMut(u64, Option<std::ops::RangeInclusive<u64>>, bool),
	) -> u64 {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				let window = &cursor.filter.window;
				window.coverage(ids, |id| window.range(id), visit);
				window.revision()
			}
			Inner::Resume(resume, _) => {
				#[cfg(test)]
				COVERAGE_SYNCS.set(COVERAGE_SYNCS.get() + 1);
				resume.coverage(ids, visit)
			}
		}
	}

	/// Changes whenever [`Self::coverage`] may report other groups for a range, such as once a
	/// live join waiting on its upstream's answer is placed.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn placements(&mut self) -> u64 {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.revision()
			}
			Inner::Resume(resume, _) => resume.placements(),
		}
	}

	/// This subscriber's range keyed `key` as resolved here; see [`Self::resolved_keys`].
	#[cfg(test)]
	pub(crate) fn resolved_range(&mut self, key: u64) -> Option<Resolved> {
		self.resolved_keys([key]).pop().flatten()
	}

	/// The lowest group at or above `from` this subscriber's ranges and
	/// [`Self::with_range`] floor cover, past the starts the publisher declared skipped
	/// (see [`crate::group::Producer::skip`]) and those given up for good, `None` when none does:
	/// the groups between are never read, so a reader waiting on each group in key need not
	/// wait for them. A wire before lite-07 forwards a skip as such a drop. `Some` from there
	/// while a live join waits on the first group, which can't say yet.
	pub(crate) fn next_in_range(&self, from: u64) -> Option<u64> {
		let from = from.max(self.bounds().start);
		match &self.inner {
			Inner::Plain(cursor) => {
				let state = cursor.state.read();
				first_open(cursor.filter.window.runs(from), |key| state.hole_end(key, true))
			}
			Inner::Resume(resume, _) => resume.next_in_range(from),
		}
	}

	/// The newest group held under the exclusive `cap` that any later one could age: the one
	/// [`Self::has_successor`] finds none for. A nested front answers for its serving copy.
	#[cfg(feature = "async")]
	pub(in super::super) fn newest_below(&self, cap: Option<u64>) -> Option<u64> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let state = cursor.state.read();
				state.find_servable(&cursor.servable().below(cap), 0, true, |slot| {
					slot.succeeds().then_some(slot.group.start)
				})
			}
			Inner::Resume(resume, _) => resume.newest_below(cap),
		}
	}

	/// Whether a successor below the copy's cap starts this reader's wall clock for `key`.
	pub(in super::super) fn has_successor(&self, key: u64, cap: Option<u64>) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor
				.state
				.read()
				.arrival(key, &cursor.servable().below(cap))
				.is_some(),
			Inner::Resume(resume, _) => resume.has_successor(key, cap),
		}
	}

	/// Which groups this subscriber may still hand out, judged against one staleness verdict
	/// taken now, so a walk over many keys resolves the edge once; see [`Taking::may_take`].
	pub(in super::super) fn taking(&self) -> Taking<'_> {
		let drift = match &self.inner {
			Inner::Plain(cursor) => match cursor.poll_drift(&cursor.servable(), &kio::Waiter::noop()) {
				Poll::Ready(Ok(drift)) => Some(drift),
				_ => None,
			},
			Inner::Resume(..) => None,
		};
		Taking { sub: self, drift }
	}

	/// Whether the publisher declared every start in `groups` skipped, never to be produced
	/// (see [`Requests::skip_groups`], which appending does between groups), so no group can
	/// arrive there: true for an empty range. This ignores the subscriber's ranges. A copy
	/// knows only the skips its wire forwarded.
	///
	/// What tells a reader that nothing lies between two groups, or before a track's first.
	/// It knows only the skips recorded so far, so `false` means "not known skipped": a skip
	/// still in flight reads `false`, as does one a local producer's cache expired below its
	/// edge. A reader that asks once treats such a group as one with something before it.
	pub fn is_skipped(&self, groups: ops::Range<u64>) -> bool {
		let Some(last) = groups.end.checked_sub(1).filter(|last| *last >= groups.start) else {
			return true;
		};
		let run = std::iter::once(groups.start..=last);
		match &self.inner {
			Inner::Plain(cursor) => {
				let state = cursor.state.read();
				first_open(run, |key| state.hole_end(key, false)).is_none()
			}
			Inner::Resume(resume, _) => resume.is_skipped(run),
		}
	}

	/// Where a run of starts up to the exclusive `end` ends once it takes in the rest of the
	/// span of the group it reaches into, the one starting just below `end`, when the cache
	/// holds that group whole: no other group starts inside a whole group's span, so the run
	/// names those starts with it. `end` itself otherwise.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn span_end(&self, end: u64) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().span_end(end),
			Inner::Resume(resume, _) => resume.span_end(end),
		}
	}

	/// The span of the group the track holds whole that holds `key` strictly past its start, which
	/// no other group starts inside: `None` when no such group is held. Registers `waiter` on an
	/// open candidate group's outcome so finishing it whole wakes the caller.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_whole_around(&self, key: u64, waiter: &kio::Waiter) -> Option<ops::Range<u64>> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().poll_whole_around(key, waiter),
			Inner::Resume(resume, _) => resume.poll_whole_around(key, waiter),
		}
	}

	/// Whether a placed range of this subscriber holds group `key` within its [`Self::with_range`]
	/// bounds (O(log R) point membership without materializing window runs).
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn holds_group(&mut self, key: u64) -> bool {
		let bounds = self.bounds();
		if key < bounds.start || bounds.end.is_some_and(|cap| key >= cap) {
			return false;
		}
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.holds(key)
			}
			Inner::Resume(resume, _) => resume.with_window(|window| window.holds(key)),
		}
	}

	/// The freshness bound the track holds this reader to, whatever budget it asks: `None`
	/// when unlimited. A run stale under it stays stale under any wider budget.
	pub(crate) fn max_age_bound(&self) -> Option<Duration> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().max_age_bound(),
			Inner::Resume(resume, _) => resume.max_age_bound(),
		}
	}

	/// The local cache ceiling, when it rather than the publisher's max age is what bounds this
	/// reader: a verdict under it is this hop's own, since upstream may still hold the group.
	#[cfg(feature = "async")]
	pub(crate) fn ceiling(&self) -> Option<Duration> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().stale_naming_bound(),
			Inner::Resume(resume, _) => resume.ceiling(),
		}
	}

	/// When the latest group the track's cache holds at `keys` landed here, `None` when it
	/// holds none: a group evicted since leaves no trace.
	pub(super) fn landed(&self, keys: ops::Range<u64>) -> Option<crate::clock::Instant> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().landed(keys),
			Inner::Resume(resume, _) => resume.landed(keys),
		}
	}

	/// The groups from `from` up to the exclusive `end` that this subscriber's ranges and
	/// [`Self::with_range`] bounds name, lowest first: the groups it is owed, without the
	/// ones between disjoint ranges.
	pub(crate) fn runs_in_range(&mut self, from: u64, end: u64) -> Vec<ops::Range<u64>> {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		let end = bounds.end.map_or(end, |cap| cap.min(end));
		let runs = match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.runs(from).collect::<Vec<_>>()
			}
			Inner::Resume(resume, _) => resume.runs(from),
		};
		Self::clip(runs, end)
	}

	/// The first group the track's declared end excludes whole, `None` while it is open ended.
	pub(super) fn final_key(&self) -> Option<u64> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().final_key(),
			Inner::Resume(resume, _) => resume.final_key(),
		}
	}

	/// The groups from `from` up to the exclusive `end` that the placed ranges and the bounds
	/// name, lowest first: unlike [`Self::runs_in_range`], a range still to be placed names none.
	pub(crate) fn placed_in_range(&mut self, from: u64, end: u64) -> Vec<ops::Range<u64>> {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		let end = bounds.end.map_or(end, |cap| cap.min(end));
		let runs = match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.placed(from).collect::<Vec<_>>()
			}
			Inner::Resume(resume, _) => resume.with_window(|window| window.placed(from).collect()),
		};
		Self::clip(runs, end)
	}

	/// `runs` up to the exclusive `end`, as half-open ranges.
	pub(super) fn clip(runs: Vec<ops::RangeInclusive<u64>>, end: u64) -> Vec<ops::Range<u64>> {
		runs.into_iter()
			.take_while(|run| *run.start() < end)
			.map(|run| *run.start()..run.end().saturating_add(1).min(end))
			.collect()
	}

	/// What an ordered read does with group `key`, held behind a gap and ending at time `end`
	/// if known, judged in one step: the track's closure, then the first group cached past it,
	/// which bounds its end, then one sync of the ranges, so an answer landing midway can't pass
	/// a group they cover, or hand one out past a refusal. Closure goes first: a close after it
	/// wakes the read, which runs its cursor before judging.
	pub(crate) fn held(&mut self, key: u64, end: Option<u64>) -> Held {
		let bounds = self.bounds();
		let closed = self.is_closed();
		let within = bounds.contains(key);
		let from = key.max(bounds.start);
		// Only placed ranges count: a live join still waiting on a first group names every key.
		let judge = |window: &subscription::Window, end: Option<u64>| {
			let next = window.placed(from).next().map(|run| *run.start());
			(next, within && window.may_hold(key, end))
		};
		let (next, may_hold) = match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				if let Some(err) = cursor.filter.refused.clone() {
					return Held::Refused(err);
				}
				let end = end.or_else(|| cursor.state.read().key_after(key));
				judge(&cursor.filter.window, end)
			}
			// Its own window, which spans every copy, places a range once a copy does.
			Inner::Resume(resume, _) => {
				if let Some(err) = resume.refused() {
					return Held::Refused(err);
				}
				let end = end.or_else(|| resume.key_after(key));
				resume.with_window(|window| judge(window, end))
			}
		};
		// Once the track closed, nothing places a range any more, so one still unplaced holds
		// nothing back.
		match next.filter(|start| bounds.end.is_none_or(|cap| *start < cap)) {
			Some(start) if within && start == key => Held::Keep,
			_ if may_hold && !closed => Held::Placing,
			Some(_) => Held::Pass,
			None => Held::Wait,
		}
	}

	/// How a read with nothing left to hand out ends once the track closed, handing out no group:
	/// a group still buffered stays unread.
	pub(super) fn poll_closed_end(&mut self) -> Poll<Result<Option<group::Consumer>>> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				ready!(cursor.state.read().poll_range_end::<()>(&cursor.filter.window))?;
				// Cleanly if the read reaches only below where a drop or an abort cut the track.
				cursor.end_read()?;
				Poll::Ready(Ok(None))
			}
			// From the logical track's own end, not the serving copy's drain: a group the read
			// leaves unread keeps that copy from draining.
			Inner::Resume(_, logical) => Poll::Ready(match logical.state.read().outcome.cut_off() {
				Some(err) => Err(err.clone()),
				None => Ok(None),
			}),
		}
	}

	/// Whether the track closed: aborted, or every producer gone, so nothing lands or places
	/// any more.
	pub(super) fn is_closed(&self) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().is_closed(),
			Inner::Resume(_, logical) => logical.state.read().is_closed(),
		}
	}

	/// Whether the source ended its track having settled only a range of it, which may leave
	/// [`Self::poll_finished`] pending for good; see [`Producer::settle_range`].
	#[cfg(feature = "async")]
	pub(crate) fn source_ended(&self) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().source_ended(),
			Inner::Resume(resume, _) => resume.source_ended(),
		}
	}

	/// Whether `accounted` holds every group from `from` on that this subscriber's ranges
	/// and [`Self::with_range`] bounds name, once every range has a resolved end: `false`
	/// while one stays open, counts back from a group not seen yet, or ends at a time not
	/// settled yet.
	///
	/// A publisher that accounts for each group it serves or drops learns from it that a
	/// bounded subscription has nothing more to deliver.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn covered(&mut self, from: u64, accounted: &impl Accounted) -> bool {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.covered_by(from, bounds.end, accounted)
			}
			Inner::Resume(resume, _) => resume.covered(from, bounds.end, accounted),
		}
	}

	/// Whether what the wire was told in this subscriber's record holds every group from
	/// `from` on that its bounded ranges name; see [`Self::covered`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn told_covered(&mut self, from: u64) -> bool {
		let bounds = self.bounds();
		let from = from.max(bounds.start);
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.window.covered_by(from, bounds.end, &cursor.record)
			}
			Inner::Resume(resume, logical) => resume.covered(from, bounds.end, &logical.record),
		}
	}

	/// Why this subscriber's ranges can't be served from its track, the error its reads
	/// fail with: for a front's reader, a copy still serving it refusing them.
	pub(in super::super) fn refused(&mut self) -> Option<Error> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
				cursor.filter.refused.clone()
			}
			Inner::Resume(resume, _) => resume.refused(),
		}
	}

	/// The ranges of `subscription` resolved against this track's cache now, by index.
	pub(in super::super) fn resolve_ranges(&self, subscription: &Subscription) -> Vec<Option<Resolved>> {
		match &self.inner {
			Inner::Plain(cursor) => {
				// Released first: the preferences lock is only ever taken before the track's.
				let session = cursor.subscription.read().session;
				let state = cursor.state.read();
				let ranges = (0..).zip(subscription.ranges.iter().copied());
				let placed = |key| subscription.placed.get(&key).copied();
				Window::keyed_placed(ranges, placed, session, state.latest_live(), &*state).resolved()
			}
			Inner::Resume(..) => Vec::new(),
		}
	}

	/// Poll for a run of keys this subscription gave up without serving, with the
	/// error it was given up with, so a publisher can tell its peer not to wait for them.
	///
	/// Stale skips are recorded only once this has been polled, so a reader that never
	/// forwards drops keeps none.
	pub(crate) fn poll_drop(&mut self, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		self.poll_drop_probing(true, waiter)
	}

	/// [`Self::poll_drop`] without judging the live edge again: only the runs a read since
	/// the last judgement gave up, such as a receive that probed after a drop poll found
	/// nothing. That judgement parked `waiter` on everything that could change it.
	pub(crate) fn poll_queued_drop(&mut self, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		self.poll_drop_probing(false, waiter)
	}

	pub(super) fn poll_drop_probing(&mut self, probe: bool, waiter: &kio::Waiter) -> Poll<(ops::Range<u64>, Hole)> {
		// What a publisher told its wire since is billed now.
		self.settle_record(None);
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.poll_drop(probe, waiter),
			// Each copy reports to its own route; the logical record keeps one route's run from
			// going out over what another's already settled.
			Inner::Resume(resume, logical) => {
				logical.dropping = true;
				if !logical.key_order {
					logical.record.delivered.keep_passed();
				}
				// Rejudge once when pulled so stale reports open before polling copies.
				resume.rejudge(&mut logical.record, logical.key_order.then_some(&mut logical.withdrawn));
				loop {
					// What any copy declared skipped, one the front served before too, goes first: a
					// skip is the most authoritative verdict, so a copy's drop of the same keys, such
					// as the serving copy giving up a gap it never received, goes out over none of it.
					if let Poll::Ready(next) = resume.poll_skip(&mut logical.record, waiter) {
						return Poll::Ready(next);
					}
					if let Some(next) = logical.record.next_pending(logical.key_order) {
						return Poll::Ready(next);
					}
					// Letting a copy go may keep its skips, which the next turn reports.
					// If `poll_drop` placed an unplaced live join, re-run `poll_skip` so any
					// skips inside the placed range are reported and `waiter` parks on `Skips`.
					let was_unplaced = resume.is_unplaced_live();
					let (range, hole) = match resume.poll_drop(&mut logical.record, logical.key_order, probe, waiter) {
						Poll::Ready(next) => next,
						Poll::Pending if was_unplaced && !resume.is_unplaced_live() => continue,
						Poll::Pending => return Poll::Pending,
					};
					logical.record.pending.insert(range, Pending::own(hole));
				}
			}
		}
	}

	/// Poll for the track's cache reflecting its live feed (or the track ending), with the
	/// largest position it holds; `None` for a track with nothing yet. A front's logical
	/// track answers for the route serving it. See [`Producer::set_idle`].
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn poll_live(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.poll_live(waiter),
		};
		let res = cursor.state.poll(waiter, |state| {
			match state.readable() && (!state.awaits_archive_edge() || state.knows_edge()) {
				true => Poll::Ready(state.largest()),
				false => Poll::Pending,
			}
		});
		match res {
			Poll::Ready(Ok(largest)) => Poll::Ready(largest),
			Poll::Ready(Err(state)) => Poll::Ready(state.largest()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// The track's declared exclusive end, as [`Self::poll_finished`] reports it, without
	/// registering a wake. A track that never declared one answers without its lock.
	pub(in super::super) fn declared_end(&mut self) -> Option<Position> {
		match &mut self.inner {
			Inner::Plain(cursor) => match cursor.cache.end_declared() {
				true => cursor.state.read().declared(),
				false => None,
			},
			Inner::Resume(..) => match self.poll_finished(&kio::Waiter::noop()) {
				Poll::Ready(Ok(end)) => Some(end),
				_ => None,
			},
		}
	}

	/// Peek a cached group by key without advancing the subscription or refreshing cache order.
	#[cfg(feature = "async")]
	pub(crate) fn peek_group(&self, key: u64) -> Option<group::Consumer> {
		match &self.inner {
			Inner::Plain(cursor) => {
				let state = cursor.state.read();
				let slot = state.data.lookup.get(&key).filter(|slot| slot.serves_end())?;
				Some(slot.serving().consume())
			}
			Inner::Resume(resume, _) => resume.peek_group(key),
		}
	}

	/// The track's declared exclusive end position, or the cause on an abort. See
	/// [`Producer::finish_at`] for what the position means.
	///
	/// Resolves as soon as the end is known, which may be ahead of the live edge
	/// when the producer finished via [`Producer::finish_at`]. This reports the declared
	/// end, not that every group has arrived. A local session close without a declared
	/// end returns [`Error::Closed`]. Read [`Self::poll_recv_group`] (or
	/// [`Ordered::poll_next_group`]) until it yields `None` to observe the track fully drained.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.poll_finished(waiter),
			Inner::Resume(resume, _) => resume.poll_finished(waiter),
		}
	}

	/// Limit subsequent reads to these group keys, returning `self` for chaining.
	///
	/// `2..=5` includes groups 2 through 5; `2..5` excludes group 5, and `..0` is the
	/// empty range. Both bounds are assigned, in either direction: an omitted start is
	/// group 0 and an omitted end removes the cap. Lowering the floor or raising the cap
	/// offers the groups it newly covers that the cache still holds and this reader never
	/// handed out, in its [`Order`]; a group is never handed out twice while the
	/// subscription's ranges hold it (see [`Self::update`]). Groups past the cap stay cached,
	/// and lowering the cap below the cursor waits until it rises again or the track
	/// finishes, unless bounded subscription ranges have nothing left to deliver, which
	/// ends the read. [`Self::poll_largest`] reports within these bounds.
	///
	/// A local filter, not a request: it tells the publisher nothing, so groups outside it
	/// are still delivered and simply not returned. To change what is requested, set
	/// [`Subscription::ranges`] via [`Self::update`]. See [Ranges](Self#ranges). One exception: on a track served
	/// across route changes, lowering the floor asks the serving route again for the groups
	/// it newly covers within those ranges, since the route that delivered them may be gone.
	#[cfg(not(feature = "test-support"))]
	pub(crate) fn with_range(mut self, groups: impl RangeBounds<u64>) -> Self {
		self.set_range(groups);
		self
	}

	/// Return only the groups within `groups`: a local filter that tells the publisher
	/// nothing, so it wastes the bandwidth of what it drops. Set [`Subscription::ranges`]
	/// instead.
	///
	/// Behind the `test-support` feature: a test's door, not an API.
	#[cfg(feature = "test-support")]
	pub fn with_range(mut self, groups: impl RangeBounds<u64>) -> Self {
		self.set_range(groups);
		self
	}

	/// [`Self::with_range`] on a reader held in place.
	/// Park past the end of a bounded window rather than end the read there, as a wire
	/// publisher does: its peer reads the end of a subscription's stream as the track's,
	/// unless the wire ends a covered subscription itself.
	pub(crate) fn parked(mut self) -> Self {
		self.parks = true;
		self
	}

	/// Whether the reader's budget never gives up group `key`: held since its live joins started
	/// with something to read. The track's max age still may.
	pub(in super::super) fn keeps(&self, key: u64) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().keeps(key, cursor.filter.joined.at()),
			Inner::Resume(resume, _) => resume.keeps(key),
		}
	}

	/// The newest group in `keys` it [keeps](Self::keeps) and may still read, which `delivered` lacks.
	pub(in super::super) fn newest_kept(&self, keys: ops::Range<u64>, delivered: &Delivered) -> Option<u64> {
		let cursor = match &self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.newest_kept(keys, delivered),
		};
		let joined = cursor.filter.joined.at()?;
		let state = cursor.state.read();
		let keys = keys.start.max(joined).max(cursor.floor()).max(cursor.next_key)..keys.end;
		if keys.is_empty() {
			return None;
		}
		let edge = state.drift_edge(&cursor.servable());
		state.walked(keys).rev().map(|(&key, _)| key).find(|&key| {
			!delivered.contains(key)
				&& cursor.filter.window.contains(key)
				&& state.keeps(key, Some(joined))
				&& !state.is_stale(key, &edge, Duration::MAX)
		})
	}

	/// Where its live joins started; see [`Joined`].
	pub(in super::super) fn live_from(&self) -> Joined {
		match &self.inner {
			Inner::Plain(cursor) => cursor.filter.joined,
			Inner::Resume(resume, _) => resume.live_from(),
		}
	}

	/// Read for live joins that started at `joined` on an earlier route's copy.
	pub(in super::super) fn set_joined(&mut self, joined: u64) {
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.set_joined(joined),
			Inner::Resume(resume, _) => resume.set_joined(joined),
		}
	}

	pub(crate) fn set_range(&mut self, groups: impl RangeBounds<u64>) {
		let (start, end) = super::super::subscription::key_bounds(groups);
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.min_key = start;
				cursor.end_key = end;
				cursor.update_servable();
			}
			Inner::Resume(resume, logical) => resume.set_range(start, end, &logical.record.delivered),
		}
		self.largest.bounds_moved();
	}

	/// The local bounds `largest` reports within.
	pub(super) fn bounds(&self) -> Bounds {
		match &self.inner {
			Inner::Plain(cursor) => Bounds {
				start: cursor.min_key,
				end: cursor.end_key,
			},
			Inner::Resume(resume, _) => resume.bounds(),
		}
	}

	/// This subscriber's current preferences.
	pub fn subscription(&self) -> Subscription {
		self.control().subscription()
	}

	/// This subscriber's preferences, read by key without materializing them.
	pub(in super::super) fn preferences(&self) -> &Preferences {
		match &self.inner {
			Inner::Plain(cursor) => &cursor.subscription,
			Inner::Resume(resume, _) => resume.subscription(),
		}
	}

	/// Replace this subscriber's delivery preferences.
	///
	/// Stored verbatim; the publisher's max age window is applied to the aggregate, not
	/// here (see [`Producer::subscription`]). Replaced ranges resolve again here, and widening
	/// them offers the cached groups they newly cover, even ones that arrived before the groups
	/// already read. A group read stays read while the ranges hold it; ranges replaced off it
	/// may forget it, so ranges holding it again may hand it out again, as a new subscription
	/// would. Returns [`Error::Closed`] if the track already ended; the update is meaningless
	/// at that point and can usually be ignored.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		self.replace(subscription, true)
	}

	/// [`Self::update`] for a subscription restated whole, as a SUBSCRIBE_UPDATE before
	/// lite-07 restates it: every range is placed afresh, a live join whose `max` alone
	/// changed included, since that wire names no range to retune. What this reader already
	/// handed out or reported stays settled.
	pub(crate) fn restate(&mut self, subscription: Subscription) -> Result<()> {
		self.replace(subscription, false)
	}

	fn replace(&mut self, subscription: Subscription, retune: bool) -> Result<()> {
		let channel = match &self.inner {
			Inner::Plain(cursor) => &cursor.subscription,
			Inner::Resume(resume, _) => resume.subscription(),
		};
		match retune {
			true => channel.update(subscription)?,
			false => channel.restate(subscription)?,
		}
		self.joined();
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
			}
			// The copies take the change now, not on the next read, so it reaches their
			// sources even while nobody reads.
			Inner::Resume(resume, _) => resume.mirror().sync(),
		}
		// Retire the gaps the ranges left behind now, not on the next read.
		self.settle_record(None);
		Ok(())
	}

	/// Forward the outer viewer to the reader that actually owns the live
	/// cache. A replaced nested reader may keep draining, but loses this viewer.
	pub(in super::super) fn follow(&self, frontier: Option<&Arc<stats::Frontier>>) {
		match &self.inner {
			Inner::Plain(cursor) => {
				if let Some(frontier) = frontier {
					frontier.follow(Some(cursor.cache.produced.clone()));
				}
			}
			Inner::Resume(resume, _) => resume.follow(frontier),
		}
	}

	/// Count a fetch a change made live as a subscription and viewer from now on, its fetch
	/// still counted. Once it counts as one, nothing changes that.
	pub(super) fn joined(&mut self) {
		if self.stats_sub.is_none() && !self.preferences().read().fetches() {
			let sub = self.stats.subscribe();
			if let Some(frontier) = &sub.frontier {
				self.follow(Some(frontier));
			}
			self.stats_sub = Some(sub);
		}
	}

	/// Apply `edit` to this subscriber's preferences, costing the ranges it names: only the
	/// ranges it adds resolve, and every other keeps where it resolved; see [`Edit`].
	///
	/// The keys are the caller's. The ranges the subscription started with, or that
	/// [`Self::update`] last gave, are keyed by position.
	pub(crate) fn edit(&mut self, edit: Edit) -> Result<()> {
		let channel = match &self.inner {
			Inner::Plain(cursor) => &cursor.subscription,
			Inner::Resume(resume, _) => resume.subscription(),
		};
		channel.edit(edit)?;
		self.joined();
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.sync();
			}
			Inner::Resume(resume, _) => resume.mirror().sync(),
		}
		// Retire the gaps the ranges left behind now, not on the next read.
		self.settle_record(None);
		Ok(())
	}

	/// Poll for the track's largest location: the current one, then each newer one, and `None`
	/// once the track ends.
	///
	/// The largest is the newest group at the newest frame (0 while empty), as
	/// the source reported it and its live feed delivered since, so nothing reports until
	/// the track's feed is live. A largest past the cap or below the floor reports nothing:
	/// the cache does not stand in for it, so a cap moved below the largest stays pending.
	/// Moving the bounds wakes a parked poll, which reports the largest once it is within
	/// them and newer than the last report.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_largest(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		if self.largest.ended {
			return Poll::Ready(None);
		}
		let bounds = self.bounds();
		let poll = self.poll_largest_within(bounds, waiter);
		// Only a parked poll waits on the bounds; a finished one is not woken by them.
		match poll {
			Poll::Pending => waiter.register(&mut self.largest.parked),
			Poll::Ready(next) => {
				self.largest.parked = kio::WaiterList::new();
				self.largest.ended = next.is_none();
			}
		}
		poll
	}

	pub(super) fn poll_largest_within(&mut self, bounds: Bounds, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		let seen = &mut self.largest.position;
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let state = &cursor.state;
				let cache = state.read().cache.clone();
				poll_largest(
					&cache,
					seen,
					bounds,
					waiter,
					|waiter| state.poll(waiter, |state| largest_live(state, waiter)).map(|_| ()),
					|waiter| state.poll(waiter, |state| largest_ended(state, waiter)).map(|_| ()),
				)
			}
			Inner::Resume(resume, _) => resume.poll_largest(seen, bounds, waiter),
		}
	}

	/// Poll for the publisher's answer to the subscription: the track's largest location, or `None`
	/// while it has no group yet, which [`Self::poll_largest`] waits out.
	///
	/// Ready at once on a local track. A received one is answered once its publisher says where the
	/// live edge is, as `SUBSCRIBE_OK` does on moq-transport and `SUBSCRIBE_START` on moq-lite-07,
	/// where only a range from [`Start::Oldest`] hears that the track is empty: any other hears with
	/// its first group, as does every range on an older moq-lite, whose publishers never say. A
	/// track that ends first counts as answered, and one refused or aborted fails with why.
	///
	/// Waits again while a new route is asked, so poll it again rather than keep an old answer. It
	/// ignores any range this reader was narrowed to.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_answered(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Position>>> {
		let cursor = match &mut self.inner {
			Inner::Plain(cursor) => cursor,
			Inner::Resume(resume, _) => return resume.poll_answered(waiter),
		};
		let answered = ready!(cursor.state.poll(waiter, |state| match state.outcome.cut_off() {
			Some(err) => Poll::Ready(Err(err.clone())),
			None if state.readable() && state.knows_edge() => Poll::Ready(Ok(())),
			None => Poll::Pending,
		}))
		// The last producer left without answering.
		.unwrap_or(Err(Error::Dropped));
		answered?;
		// Read once answered, since the answer records its largest first.
		Poll::Ready(Ok(self.peek_largest()))
	}

	/// The newest group: fetched once [`Self::poll_largest`] names it, so one already evicted
	/// is retrieved from upstream. `None` when the track ends before any group. Keep this
	/// subscriber while reading the group, which carries no demand of its own: dropped, the
	/// feed may end before the group's last frames arrive.
	#[cfg(feature = "async")]
	pub async fn newest_group(&mut self) -> Result<Option<group::Consumer>> {
		let Some(largest) = kio::wait(|waiter| self.poll_largest(waiter)).await else {
			return Ok(None);
		};
		let track = self.consume().with_stats(self.stats.clone());
		track.fetch_group(largest.group, None).await.map(Some)
	}

	/// Whether `position`, the largest, ended there: its group finished or closed, or its
	/// source said so. An aborted group stays open, since it can be recreated or fetched.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn largest_finished(&self, position: Position) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().cache.largest_finished(position),
			Inner::Resume(resume, _) => resume.largest_finished(position),
		}
	}

	/// The track's largest location known now, ignoring [`Self::with_range`], without waiting
	/// or moving [`Self::poll_largest`] on: past what the cache holds once the source
	/// reported a newer one.
	pub(crate) fn peek_largest(&mut self) -> Option<Position> {
		let mut seen = None;
		match &mut self.inner {
			Inner::Plain(cursor) => cursor.state.read().cache.take_largest(&mut seen, Bounds::default()),
			Inner::Resume(resume, _) => match resume.poll_largest(&mut seen, Bounds::default(), &kio::Waiter::noop()) {
				Poll::Ready(largest) => largest,
				Poll::Pending => None,
			},
		}
	}

	/// The parts of `run` this subscriber's track still holds as a received stale run: one
	/// a new upstream subscription superseded is gone (see [`Producer::supersede_stale`]).
	pub(crate) fn stale_held(&self, run: ops::Range<u64>) -> RangeSet<u64> {
		match &self.inner {
			Inner::Plain(cursor) => cursor
				.state
				.read()
				.data
				.drops
				.map
				.overlapping(&run)
				.filter(|(_, hole)| hole.stale_budget().is_some())
				.map(|(held, _)| held.start.max(run.start)..held.end.min(run.end))
				.collect(),
			Inner::Resume(resume, _) => resume.stale_held(run),
		}
	}

	/// Bumped whenever a run [`Self::stale_held`] reported may no longer be held, so a caller
	/// rechecks the runs it holds only after a change.
	/// Whether the copy ended abruptly with an error asking again may cure, as a route
	/// failure does: what it gives up since is no verdict on the groups.
	pub(crate) fn route_failed(&self) -> bool {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().outcome.aborted().is_some_and(Error::retryable),
			Inner::Resume(..) => false,
		}
	}

	pub(crate) fn stale_revision(&self) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().data.drops.stale_revision,
			Inner::Resume(resume, _) => resume.stale_revision(),
		}
	}

	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn latest_key(&self) -> Option<u64> {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().data.max_key,
			Inner::Resume(resume, _) => resume.latest(),
		}
	}

	/// How many keys just below `key` the publisher declared it never produced; see
	/// [`Requests::skip_groups`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn skipped_below(&self, key: u64) -> u64 {
		match &self.inner {
			Inner::Plain(cursor) => cursor.state.read().skipped_below(key),
			Inner::Resume(resume, _) => resume.skipped_below(key),
		}
	}

	/// Ask the publisher for a group starting after the newest one this node holds, judged
	/// by the track's [`Refresh`], resolving once the request is sent.
	///
	/// The request is made now. It is sent once the newest group is old enough, when
	/// whatever serves this node's copy reads it: the session forwarding it upstream, or a
	/// local publisher waiting in [`Demand::poll_refresh`]. Concurrent requests coalesce into one,
	/// and all of them resolve when it is sent. Dropping the future before then withdraws
	/// this caller's request; one already sent stays sent. It resolves at once when there is
	/// nothing to send: a track that does not refresh, a ratio the newest group is under, a
	/// track with no group yet (whose first is already asked for), or a request already
	/// sent. It also resolves when a newer group lands first, which answers it. It errors
	/// if the track closes before then. A front's reader asks the copy serving it, and asks
	/// the next one if that copy closes first.
	///
	/// The answer arrives like any other group: the first group this subscriber receives
	/// that starts after the newest held when it was called. A group already on its way when
	/// the request reached the publisher answers it, so across hops "made after this call"
	/// is best effort; a reader that needs that puts its own marker in the frame.
	pub fn refresh(&self) -> Refreshing {
		self.target().request()
	}

	/// Ask for a new group as `ask`, a request nobody withdraws; a front's reader asks the
	/// copy serving it.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn ask(&self, ask: Ask) {
		match &self.inner {
			Inner::Plain(cursor) => TrackState::ask(cursor.state.read(), ask),
			Inner::Resume(_, logical) => {
				let routes = logical.state.read().data.clone();
				if let Some(copy) = routes.serving() {
					copy.ask(ask);
				}
			}
		}
	}
}

/// A [`Subscriber::refresh`] request, resolving once it is sent. Dropping it before then
/// withdraws the request.
///
/// Owns its handles, so it borrows no subscriber: a reader keeps reading groups while it waits.
#[must_use = "dropping it withdraws the request"]
pub struct Refreshing {
	pub(super) ticket: Option<Ticket>,
	/// A front's reader follows its logical track's route instead; see [`Failover`].
	pub(super) failover: Option<Box<Failover>>,
	pub(super) park: kio::Park,
}

/// A front reader's request outlives the copy it asked: once that copy closes while the
/// logical track is open, it asks the copy serving next, so only the logical track closing
/// rejects it.
pub(super) struct Failover {
	pub(super) logical: kio::ConsumerPassive<RoutedState>,
	pub(super) routes: super::super::resume::Consumer,
	/// The route generation of the copy last asked.
	pub(super) asked: u64,
	/// The request to that copy, itself a front's when fronts are chained.
	pub(super) copy: Option<Refreshing>,
	/// How that copy's request ended: the track's end once no route serves another.
	pub(super) closed: Error,
}

impl Failover {
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		loop {
			if self.logical.poll_closed(waiter).is_ready() {
				self.copy = None;
				let err = self.logical.read().outcome.aborted().cloned();
				return Poll::Ready(Err(err.unwrap_or(Error::Dropped)));
			}
			if let Some(copy) = &mut self.copy {
				match copy.poll(waiter) {
					Poll::Pending => return Poll::Pending,
					Poll::Ready(Ok(())) => return Poll::Ready(Ok(())),
					Poll::Ready(Err(err)) => {
						self.copy = None;
						self.closed = err;
						continue;
					}
				}
			}
			// The copy asked closed, or none served: ask the next one the route serves.
			let (generation, copy, terminal) = self.routes.answering();
			if generation != self.asked {
				self.asked = generation;
				if let Some(copy) = copy {
					let request = copy.request();
					// The new copy has nothing to send, such as no group yet: its join asks.
					if request.is_done() {
						return Poll::Ready(Ok(()));
					}
					self.copy = Some(request);
				}
				continue;
			}
			if terminal {
				return Poll::Ready(Err(std::mem::replace(&mut self.closed, Error::Dropped)));
			}
			ready!(self.routes.poll_changed(generation, waiter));
		}
	}
}

/// A caller's claim on a pending request: [`Refreshing`] without the parked waiter.
pub(super) struct Ticket {
	pub(super) state: kio::ConsumerPassive<TrackState>,
	pub(super) subscriptions: SubscriptionsLock,
	pub(super) epoch: u64,
}

impl Refreshing {
	pub(super) fn done() -> Self {
		Self {
			ticket: None,
			failover: None,
			park: kio::Park::default(),
		}
	}

	pub(super) fn waiting(ticket: Ticket) -> Self {
		Self {
			ticket: Some(ticket),
			failover: None,
			park: kio::Park::default(),
		}
	}

	/// A request on the logical track `logical`, asking the copy its routes serve.
	pub(super) fn front(logical: &kio::ConsumerPassive<RoutedState>) -> Self {
		let routes = logical.read().data.clone();
		let (asked, copy, _) = routes.answering();
		let copy = copy.map(|copy| copy.request()).filter(|copy| !copy.is_done());
		// A logical track already closed still rejects, as a plain track does.
		if copy.is_none() && !logical.is_closed() {
			return Self::done();
		}
		Self {
			ticket: None,
			failover: Some(Box::new(Failover {
				logical: logical.clone(),
				routes,
				asked,
				copy,
				closed: Error::Dropped,
			})),
			park: kio::Park::default(),
		}
	}

	pub(super) fn is_done(&self) -> bool {
		self.ticket.is_none() && self.failover.is_none()
	}

	/// Ready once the request is sent, or ended without needing to be: answered by a newer
	/// group. Errors if the track closes first.
	pub fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		Self::poll_request(&mut self.ticket, &mut self.failover, waiter)
	}

	pub(super) fn poll_request(
		slot: &mut Option<Ticket>,
		failover: &mut Option<Box<Failover>>,
		waiter: &kio::Waiter,
	) -> Poll<Result<()>> {
		let Some(front) = failover else {
			return Self::poll_ticket(slot, waiter);
		};
		let result = front.poll(waiter);
		if result.is_ready() {
			*failover = None;
		}
		result
	}

	pub(super) fn poll_ticket(slot: &mut Option<Ticket>, waiter: &kio::Waiter) -> Poll<Result<()>> {
		let Some(ticket) = slot else {
			return Poll::Ready(Ok(()));
		};
		if ticket.subscriptions.lock().requested(ticket.epoch, waiter) {
			*slot = None;
			return Poll::Ready(Ok(()));
		}
		if ticket.state.poll_closed(waiter).is_ready() {
			let err = ticket.state.read().outcome.aborted().cloned().unwrap_or(Error::Dropped);
			// The request can no longer be sent, so dropping the ticket withdraws it.
			*slot = None;
			return Poll::Ready(Err(err));
		}
		Poll::Pending
	}
}

impl Future for Refreshing {
	type Output = Result<()>;

	fn poll(self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> Poll<Self::Output> {
		let this = self.get_mut();
		this.park.poll(cx, |waiter| {
			Refreshing::poll_request(&mut this.ticket, &mut this.failover, waiter)
		})
	}
}

impl Drop for Ticket {
	fn drop(&mut self) {
		let wakes = self.subscriptions.lock().withdraw(self.epoch);
		for mut wakes in wakes {
			wakes.wake();
		}
	}
}

/// A requested track being written before any subscriber sees it; see [`Request::stage`].
///
/// Write through it as through the [`Producer`] it derefs to. Subscribers waiting on the
/// request resolve only at [`Self::commit`], with everything written by then. Dropping it
/// uncommitted rejects the request with [`Error::Dropped`].
#[must_use = "a staged track is rejected unless committed"]
pub(crate) struct Staged {
	// Taken only by `commit`.
	pub(super) producer: Option<Producer>,
	// The request's fetch claim, held until the track is published like an unanswered
	// request's: a cache miss meanwhile waits rather than racing its own handler.
	pub(super) _dynamic: Requests,
}

impl Staged {
	/// Publish the track: every waiting subscriber resolves now, with what was written.
	pub(crate) fn commit(mut self) -> Producer {
		let producer = self.producer.take().expect("taken only by commit");
		if let Ok(mut state) = producer.state.write() {
			state.commit();
		}
		producer
	}
}

impl ops::Deref for Staged {
	type Target = Producer;

	fn deref(&self) -> &Producer {
		self.producer.as_ref().expect("taken only by commit")
	}
}

impl ops::DerefMut for Staged {
	fn deref_mut(&mut self) -> &mut Producer {
		self.producer.as_mut().expect("taken only by commit")
	}
}

impl Drop for Staged {
	fn drop(&mut self) {
		let Some(producer) = self.producer.take() else {
			return;
		};
		// Aborted like the producer it derefs to, so a group written through it ends too.
		let _ = producer.abort(Error::Dropped);
	}
}

/// A subscriber asked for a track this broadcast doesn't have yet.
///
/// Yielded by [`poll_requested_track`](crate::broadcast::Requests::poll_requested_track),
/// or created up front with [`broadcast::Producer::reserve_track`](crate::broadcast::Producer::reserve_track).
/// Subscribers block until the request is
/// resolved: call [`accept`](Self::accept) to serve it with a [`Producer`], or
/// [`reject`](Self::reject) to fail them. Dropping it without either rejects with
/// [`Error::Dropped`].
///
/// Concurrent requests for the same name and copy coalesce. With separate metadata
/// serving, a name can have one payload and one metadata request at once.
pub struct Request {
	pub(super) name: Arc<str>,
	// The parent broadcast's info, threaded into the [`Producer`] on accept.
	pub(super) broadcast: Arc<broadcast::Info>,
	pub(super) state: kio::Producer<TrackState>,

	// The previous subscription that was combined, used to detect changes.
	pub(super) prev_subscription: Option<Subscription>,
	pub(super) seen_demand: SeenDemand,

	// Shared with the accepted [`Producer`] and every [`Requests`]: its `Drop` is the
	// teardown, and it stays inert until a producer is minted.
	pub(super) alive: Arc<Alive>,

	// A requested track is served on demand, so it counts as fetch-capable from
	// birth: a consumer's cache-miss `fetch_group` waits to be served instead of
	// racing the producer (e.g. a relay) into creating its own handler. Released
	// when the request is accepted or dropped; by then the relay holds its own.
	pub(super) _dynamic: Requests,

	// Ingress stats scope, threaded into the accepted [`Producer`]. Empty (no-op)
	// unless this request was reserved on a tagged broadcast.
	pub(super) stats: stats::Scope,

	// Where the accepted track's start is pending; see [`Self::request_start`].
	pub(super) requested_start: RequestedStart,

	// Whether the accepted track starts idle; see [`Self::idle`].
	pub(super) idle: bool,

	// A track the producer reserved, listed by its broadcast once accepted.
	pub(super) list: Option<broadcast::ListOnAccept>,

	// Asked for again after its last producer dropped while read; see [`Self::renew`].
	pub(super) renewed: bool,
}

/// Whether a [`Request`] asked for its accepted track's start to be pending.
pub(super) enum RequestedStart {
	/// The track starts as [`Request::accept`] leaves it.
	Unset,
	/// Pending at this floor, `None` for the live edge, until the source resolves it.
	Pending(Option<u64>),
}

impl Request {
	/// What the track's upstream says of the relays it comes through.
	#[cfg(feature = "async")]
	pub(crate) fn told(&self) -> super::super::via::Told {
		self.state.read().cache.via.told()
	}

	pub(in super::super) fn new(broadcast: Arc<broadcast::Info>, key: impl Into<Key>) -> Self {
		let key = key.into();
		Self::with_state(key.name, TrackState::spawn(broadcast, key.meta))
	}

	/// Ask for a track again on the state its last producer left, so the readers still
	/// waiting on it are served by the producer accepting this. Its handle of `generation` was
	/// already counted in by [`FillState::retire`](fill::FillState::retire).
	pub(super) fn renew(
		name: Arc<str>,
		state: kio::Producer<TrackState>,
		home: broadcast::Home,
		generation: u64,
	) -> Self {
		let fills = state.read().data.fills.clone();
		let dynamic = Requests {
			name: name.clone(),
			state: state.clone(),
			fills,
			generation,
			partial: false,
		};
		let request = Self {
			renewed: true,
			..Self::with_requests(name, state, dynamic).homed(home)
		};
		request.alive.renewal.store(true, Ordering::Relaxed);
		request
	}

	pub(super) fn with_state(name: Arc<str>, state: kio::Producer<TrackState>) -> Self {
		let dynamic = Requests::new(name.clone(), state.clone());
		Self::with_requests(name, state, dynamic)
	}

	pub(super) fn with_requests(name: Arc<str>, state: kio::Producer<TrackState>, dynamic: Requests) -> Self {
		let broadcast = state.read().broadcast.clone();
		let alive = Alive::new(name.clone(), state.clone());
		Self {
			name,
			broadcast,
			state,
			prev_subscription: None,
			seen_demand: Default::default(),
			alive,
			_dynamic: dynamic,
			stats: stats::Scope::default(),
			requested_start: RequestedStart::Unset,
			idle: false,
			list: None,
			renewed: false,
		}
	}

	/// List the track in its broadcast once accepted: the producer reserved it.
	pub(in super::super) fn listed(mut self, list: broadcast::ListOnAccept) -> Self {
		self.list = Some(list);
		self
	}

	/// Leave the listing to the caller, which lists the track under the broadcast's lock that
	/// an accept listing it would take again.
	pub(in super::super) fn unlisted(mut self) -> Self {
		self.list = None;
		self
	}

	/// Tie the track to `home`, the broadcast it was requested in; see [`Producer::homed`].
	pub(in super::super) fn homed(self, home: broadcast::Home) -> Self {
		let _ = self.alive.home.set(home);
		self
	}

	/// Ask the track's home for it again if its last producer leaves while a reader wants it:
	/// for a request a [`broadcast::Requests`] handler took, never a track created upfront.
	pub(in super::super) fn renewable(self) -> Self {
		self.alive.renewable.store(true, Ordering::Relaxed);
		self
	}

	/// Accept the track with its start pending at `floor`, the first group its source was
	/// asked for (`None` for the live edge), until the source says where its feed starts
	/// with [`Producer::start_at`].
	///
	/// Nothing below `floor` arrives, as with [`Producer::start_at`], and groups are read
	/// as they arrive, but a relay serving the track waits for the resolved start before
	/// declaring its own. Applied atomically with [`Self::accept`], before any reader can
	/// see the track.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn request_start(mut self, floor: impl Into<Option<u64>>) -> Self {
		self.requested_start = RequestedStart::Pending(floor.into());
		self
	}

	/// Accept the track idle, as a copy that no live feed fills yet: readers get nothing
	/// from it until the feed goes live. Applied atomically with [`Self::accept`].
	#[cfg_attr(not(any(feature = "async", test)), expect(dead_code, reason = "async-only"))]
	pub(crate) fn idle(mut self) -> Self {
		self.idle = true;
		self
	}

	/// Attach an ingress stats scope, which meters every group the track takes, including
	/// fills answered before accept. Set by a tagged [`broadcast::Producer::reserve_track`].
	pub(in super::super) fn with_stats(mut self, scope: stats::Scope) -> Self {
		if let Ok(mut state) = self.state.write() {
			state.attach_ingress(scope.clone());
		}
		self.stats = scope;
		self
	}

	/// The requested track name.
	pub fn name(&self) -> &str {
		&self.name
	}

	/// A [`Consumer`] for the eventual track, usable before the request is accepted.
	pub fn consume(&self) -> Consumer {
		Consumer::new(
			self.name.clone(),
			Backend::Cached(self.state.passive().consume_passive()),
		)
	}

	/// Create a [`Requests`] handle that serves on-demand fetches of uncached
	/// groups, before [`Self::accept`] is even called. A relay creates one to fetch
	/// past groups from upstream while (or instead of) serving a live subscription.
	pub fn requests(&self) -> Requests {
		Requests::new(self.name.clone(), self.state.clone())
	}

	/// Watch subscriber demand without keeping the track alive.
	pub fn demand(&self) -> Demand {
		Demand::new(self.name.clone(), Backend::Cached(self.state.passive()))
	}

	/// The track being requested, without joining its demand.
	pub(in super::super) fn peek(&self) -> Passive {
		Backend::Cached(self.state.passive().consume_passive())
	}

	/// Mark this request as taken by a dynamic handler, which alone decides its answer.
	pub(in super::super) fn claim(self) -> Self {
		if let Ok(mut state) = self.state.write() {
			state.claim();
		}
		self
	}

	/// Reject only while no consumer needs this pending track. Demand and the check
	/// share one lock, so demand returning after `Demand::wanted` went to `None` wins the race, and the
	/// close under that lock stops a later consumer attaching to a dead request.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn reject_unwanted(&self, err: Error) -> bool {
		match self.state.write_unwanted() {
			kio::Unwanted::Idle(guard) => {
				commit_abort(guard, err, None).abort();
				true
			}
			kio::Unwanted::Closed => true,
			kio::Unwanted::Wanted => false,
		}
	}

	/// Serve the request with the given track, resolving every waiting subscriber.
	///
	/// The name is taken from [`Self::name`]; `info` supplies the remaining knobs
	/// (`None` for the defaults). A track asked for again because its last producer dropped
	/// while read must be accepted with the info it was first accepted with, which its
	/// readers already hold: a different `info` aborts the track with [`Error::MalformedTrack`],
	/// so those readers end and a later lookup asks for the track afresh. Such a track also
	/// keeps the groups its last producer finished, so continue past them, as
	/// [`Producer::append_group`] does, rather than numbering from zero again. If the track was
	/// already aborted, or is aborted that way, the returned [`Producer`] is inert: writes
	/// fail with the abort error, as if it had been aborted immediately after accepting.
	pub fn accept(self, info: impl Into<Option<Info>>) -> Producer {
		self.stage(info.into().unwrap_or_default().authored()).commit()
	}

	/// Mint the track's [`Producer`] without resolving any subscriber yet, so content
	/// written through the returned [`Staged`] is there when the first reader looks.
	///
	/// For a relay that already holds groups of the track: write them, then
	/// [`Staged::commit`]. Dropping the [`Staged`] uncommitted rejects the request with
	/// [`Error::Dropped`].
	pub(crate) fn stage(self, info: impl Into<Option<Info>>) -> Staged {
		let info = info.into().unwrap_or_default();
		let conflicts = self.conflicts(&info);
		// A closed state means the track was aborted under us. Mirror `reject` and
		// tolerate it: the Producer we hand back simply can't write.
		let open = match self.state.write() {
			// Its readers, and the peers they forward to, already hold the info the track was
			// first accepted with, which nothing may change under them. Aborted as a producer
			// would abort it: a fill answered before this accept may have opened groups. A cause
			// every version carries as terminal, so a relay stops rather than asks again.
			Ok(state) if conflicts => {
				commit_abort(state, Error::MalformedTrack, None).abort();
				false
			}
			Ok(mut state) => {
				state.stage(info.clone());
				if let RequestedStart::Pending(floor) = self.requested_start {
					state.set_start(FeedStart::Pending(floor));
				}
				if self.idle {
					state.set_idle();
				}
				true
			}
			Err(_) => false,
		};
		// Accepting the request creates the track producer: count it as one ingress
		// subscription (closed when the last handle drops). No-op when untagged.
		self.alive.publish(Some(&self.stats));
		// An aborted track already left the table, so it is never listed.
		if let Some(list) = self.list.filter(|_| open) {
			self.alive.list(list.list(&info));
		}
		Staged {
			producer: Some(Producer {
				name: self.name,
				info,
				broadcast: self.broadcast,
				state: self.state,
				prev_subscription: None,
				seen_demand: Default::default(),
				alive: self.alive,
			}),
			_dynamic: self._dynamic,
		}
	}

	/// Whether accepting with `info` would change the info a renewed track's readers hold.
	pub(in super::super) fn conflicts(&self, info: &Info) -> bool {
		self.renewed && self.state.read().info.as_ref().is_some_and(|held| held != info)
	}

	/// Whether this asks again for a track accepted before; see [`Self::renew`].
	pub(in super::super) fn is_renewal(&self) -> bool {
		self.renewed
	}

	/// Whether everyone who asked for a track nobody accepted has left.
	pub(in super::super) fn is_abandoned(&self) -> bool {
		!self.renewed && !self.state.wanted()
	}

	/// Turn a metadata request nobody accepted into one for the payload copy, whose headers
	/// its readers take, so a created track can serve it.
	pub(in super::super) fn into_payload(self) -> Self {
		debug_assert!(!self.renewed, "a renewed metadata copy holds headers alone");
		if let Ok(mut state) = self.state.write() {
			state.meta = false;
		}
		self
	}

	/// Close this request, which nobody accepted, handing every handle waiting on it over to
	/// `track`: each joins its demand and reads it once it next polls.
	pub(in super::super) fn hand_over(&self, track: &Producer) {
		debug_assert!(!self.renewed, "a renewed track's readers hold its groups");
		if let Ok(mut state) = self.state.write() {
			state.release_ingress();
			state.data.successor = Some(track.state.passive().consume_passive());
			state.close_cache();
			state.close();
		}
	}

	/// Reject the request, waking all waiting subscribers with `err`.
	///
	/// `Error::Stream(StreamError::NotFound)` says the broadcast has no track of this name, so
	/// a session offering the name as another kind, such as a datagram track, may answer with
	/// that instead.
	pub fn reject(self, err: Error) {
		self.refuse(err.into());
	}

	/// Refuse the request, closing it.
	pub(crate) fn refuse(self, refusal: Refusal) {
		if let Ok(mut state) = self.state.write() {
			state.reject(refusal);
			// Closed here rather than by the last handle: a `Requests` taken from this request
			// keeps none open, so its fill loop ends and the name frees.
			state.close();
		}
	}

	/// The delivery preferences aggregated across everyone waiting on this request,
	/// or `None` if nobody is waiting. Useful for sizing the track before accepting.
	pub fn subscription(&self) -> Option<Subscription> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);
		snapshot_subscription(&subs, bound)
	}

	/// The aggregate [`subscription`](Self::subscription) once it changes, or `None` once
	/// nobody is waiting.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_subscription_changed(&mut self, waiter: &kio::Waiter) -> Poll<Option<Subscription>> {
		let state = self.state.read();
		let (subs, bound) = (state.subscriptions.clone(), state.demand_bound());
		drop(state);

		poll_combined_changed(&subs, bound, &mut self.prev_subscription, &mut self.seen_demand, waiter)
	}

	pub(in super::super) fn weak(&self) -> TrackWeak {
		TrackWeak::new(self.name.clone(), &self.state)
	}

	/// Whether this request is for the metadata copy, which takes frame headers alone.
	/// See [`broadcast::Producer::serve_meta`].
	pub fn meta(&self) -> bool {
		self.state.read().meta
	}
}

#[cfg(test)]
#[expect(missing_docs, reason = "test-only assertion helpers")]
impl Subscriber {
	pub fn assert_group(&mut self) -> group::Consumer {
		kio::wait(|waiter| self.poll_recv_group(waiter))
			.now_or_never()
			.expect("group would have blocked")
			.expect("would have errored")
			.expect("track was closed")
	}

	pub fn assert_no_group(&mut self) {
		assert!(
			kio::wait(|waiter| self.poll_recv_group(waiter))
				.now_or_never()
				.is_none(),
			"recv_group would not have blocked"
		);
	}

	pub fn assert_not_closed(&mut self) {
		assert!(
			kio::wait(|waiter| self.poll_finished(waiter)).now_or_never().is_none(),
			"should not be closed"
		);
	}

	pub fn assert_closed(&mut self) {
		assert!(
			kio::wait(|waiter| self.poll_finished(waiter)).now_or_never().is_some(),
			"should be closed"
		);
	}

	pub fn assert_is_clone(&self, other: &Self) {
		assert!(self.is_clone(other), "should be clone");
	}

	pub fn assert_not_clone(&self, other: &Self) {
		assert!(!self.is_clone(other), "should not be clone");
	}
}

/// How far [`Consumer::skips_since`] read, so the next call reads only what changed.
#[derive(Default)]
pub(in super::super) struct SkipsSeen {
	/// A plain track's drop revision, or a front's kept-skips revision.
	pub(in super::super) revision: u64,
	/// A front's serving copy, by generation, and how far it was read.
	pub(in super::super) serving: Option<(u64, Box<SkipsSeen>)>,
}

/// Read into `found` the parts of `groups` `state` holds skipped: ready once they cover
/// `groups`, so a poll parks only while some of it is not.
pub(super) fn skips(state: &TrackState, groups: &ops::Range<u64>, found: &mut RangeSet<u64>) -> Poll<()> {
	*found = state.skipped_in(groups.clone());
	match found.gaps(groups).next() {
		None => Poll::Ready(()),
		Some(_) => Poll::Pending,
	}
}

#[cfg(test)]
thread_local! { static COVERAGE_SYNCS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
#[cfg(all(test, feature = "async"))]
impl Subscriber {
	pub(crate) fn take_coverage_syncs() -> usize {
		COVERAGE_SYNCS.replace(0)
	}
}
