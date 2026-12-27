use super::*;

/// A [`Subscriber`] that reads groups in key order.
///
/// Created by [`Subscriber::ordered`], which consumes the subscriber, so a track is read
/// one way or the other and never both. Every group it returns has a higher key
/// than the last, so a late arrival (network reordering, or a gap the cache filled after
/// the fact) is skipped, or reported as a [gap](Item::Gap), rather than delivered out of turn.
///
/// # Age and skipping
///
/// A live join applies the same [budget](Start::Live) as the arrival cursor, and only to avoid
/// blocking: a group that landed since the join is delivered in order however far newer ones ran
/// ahead, and one the read would wait for is given up once it is past the budget.
/// The wall clock starts at the next arrival. Media time measures from a whole
/// group's end or the lowest known timestamp in any higher group, even across holes.
///
/// The same budget follows a group already handed out: once newer content pulls that far
/// ahead, a read still waiting on it ends with `Error::Stream(StreamError::Old)` and the cursor
/// moves on. Frames already here are read first.
///
/// # Gaps
///
/// A missing group is waited for only while the track still owes it: on a copy a
/// subscription feeds, a group that may still land, reordered behind its successor, is
/// read first, until the same budget gives up on it. Without a budget (`None`, which a
/// history or VOD read uses) it waits until the hole resolves. A group the track knows will never land costs nothing:
/// one the publisher dropped, one that arrived and was since evicted or aborted, or one
/// below where the feed starts. A locally produced track owes a key below its newest group
/// only while a [`Requests`] handle may still create it, as a relay's copy of it does; once
/// the last handle drops, those keys are skipped. Append, [`crate::group::Producer::skip`], or
/// [`Requests::skip_groups`] say a key will never come.
///
/// An unlimited or long budget only avoids blocking where the feed signals its gaps:
/// moq-lite, whose publisher sends `SUBSCRIBE_DROP` for every group it won't deliver, or an
/// ordered moq-transport FETCH. A moq-transport SUBSCRIBE signals no gaps, so there a group
/// lost in transit can hold the ordered reader at its hole until the track ends.
///
/// A group this reader gives up on is not lost silently: [`Self::poll_next_item`] returns it as an
/// [`Item::Gap`], so a reader that paces on what was sent counts the loss instead of
/// waiting for a group that will never come. That is every group below the declared end the
/// publisher or a relay dropped, the transport evicted, the budget aged out, a fetch could not find, or that
/// landed after the read passed its key (reported as `Old`). A gap carries the keys it
/// spans and is returned once, after any group the read still owes below it and before
/// the next group above it, or when the track ends. Keys the publisher declared skipped
/// (see [`crate::group::Producer::skip`]) were never groups, so they are no gap;
/// [`Self::is_skipped`] answers for them.
///
/// The budget is updatable mid-stream through [`Self::control`]. [`Duration::ZERO`] (the
/// default) never waits behind a newer group. A consumer that pauses and resumes reads what
/// landed meanwhile, up to the publisher's [`Info::max_age`] and what the cache still holds, so
/// one that plays media at 1x drops what is too late itself.
///
/// # Reading frames
///
/// [`Self::poll_read_frame`] reads frames across groups, for a track whose reader wants the
/// latest value rather than every group: a snapshot, a status, or a renewed token. A group that
/// ends early is passed over, so its caller has no group error to handle:
///
#[cfg_attr(feature = "async", doc = "```no_run")]
#[cfg_attr(not(feature = "async"), doc = "```ignore")]
/// # async fn example(broadcast: moq_net::broadcast::Consumer) -> moq_net::Result<()> {
/// let mut tokens = broadcast.track("token")?.subscribe(None).await?.ordered();
/// while let Some(token) = tokens.read_frame().await? {
///     println!("group {} frame {}: {:?}", token.group, token.index, token.frame.payload);
/// }
/// # Ok(())
/// # }
/// ```
pub struct Ordered {
	pub(super) inner: Subscriber,
	/// A group read and not yet returned, because a gap below it goes first.
	pub(super) held: Option<Box<group::Consumer>>,
	/// The group [`Self::poll_read_frame`] is reading, kept across polls.
	pub(super) reading: Option<Box<group::Consumer>>,
	/// The gaps found and not yet returned, with the verdict that may still be withdrawn.
	pub(super) gaps: BTreeMap<u64, (u64, Hole)>,
	/// One past the highest key returned, as a group or the end of a gap.
	pub(super) at: u64,
	/// Whether the drop record exists. It holds only what happened after it began, so it
	/// starts before the first read.
	pub(super) started: bool,
	/// The read that last parked or ended, answered again until something it registered on
	/// fires.
	pub(super) idle: Option<Box<idle::Idle<Rest>>>,
	/// Opt-in cursor for [`Self::poll_next_skip`], allocated on the first poll.
	pub(super) skips: Option<Box<SkipCursor>>,
}

/// Heap kept per run in [`SkipCursor`], doubled for half-full `BTreeMap` nodes as
/// [`Record`](super::super::record::Record) bills its runs.
const SKIP_RUN_OVERHEAD: u64 = 2 * size_of::<ops::Range<u64>>() as u64;

/// Source-specific incremental scan state for [`SkipCursor`].
pub(in super::super) enum SkipSource {
	Plain {
		/// The plain track's [`Drops::changes`] revision last folded in.
		seen: u64,
		/// The `(span, window_revision)` last scanned under.
		scanned: Option<(ops::Range<u64>, u64)>,
	},
	Resume {
		/// The front's [`Skips`] revision last folded in.
		seen: u64,
		/// The front's last scanned view: `(span, placed groups)` so widening or moving rescans.
		view: Option<(ops::Range<u64>, Cover)>,
	},
}

/// Opt-in cursor for [`Ordered::poll_next_skip`], decoupled from [`Record`](super::super::record::Record)
/// so late skips overriding an already-returned gap or passed key are still reported.
pub(in super::super) struct SkipCursor {
	/// Incremental scan state for either a plain track or a front/resume reader.
	pub(in super::super) source: SkipSource,
	/// Skip runs clipped to this reader's placed ranges and waiting to be returned, lowest first.
	pub(in super::super) queued: RangeSet<u64>,
	/// Keys already yielded by [`Ordered::poll_next_skip`], billed to the track's cache pool so
	/// memory stays bounded under pool pressure.
	pub(in super::super) reported: RangeSet<u64>,
	/// Pool bill for [`Self::queued`] and [`Self::reported`], opened on the first run.
	bill: Option<cache::Reader>,
}

impl SkipCursor {
	pub(in super::super) fn plain() -> Self {
		Self {
			source: SkipSource::Plain { seen: 0, scanned: None },
			queued: RangeSet::new(),
			reported: RangeSet::new(),
			bill: None,
		}
	}

	pub(in super::super) fn resume() -> Self {
		Self {
			source: SkipSource::Resume { seen: 0, view: None },
			queued: RangeSet::new(),
			reported: RangeSet::new(),
			bill: None,
		}
	}

	/// Queue the parts of `run` within `span` and `placed` that have not already been reported.
	pub(in super::super) fn queue(&mut self, run: ops::Range<u64>, span: &ops::Range<u64>, window: &Window) {
		queue_skips(&mut self.queued, &self.reported, run, span, window);
	}

	/// Pop the lowest queued skip run, recording it as reported.
	pub(in super::super) fn pop(&mut self) -> Option<ops::Range<u64>> {
		let run = self.queued.iter().next()?.clone();
		self.queued.remove(run.clone());
		self.reported.insert(run.clone());
		Some(run)
	}

	/// Bill [`Self::queued`] and [`Self::reported`] to `account`, shedding the lowest reported
	/// runs if the pool owes debt. Call with no track lock held.
	pub(in super::super) fn settle(&mut self, account: impl FnOnce() -> Arc<cache::Track>) {
		let bytes = (self.reported.len() + self.queued.len()) as u64 * SKIP_RUN_OVERHEAD;
		let bill = match &mut self.bill {
			Some(bill) => bill,
			None if bytes == 0 => return,
			None => self.bill.insert(account().reader()),
		};
		bill.set(bytes);
		let debt = bill.debt();
		if debt == 0 {
			return;
		}
		let drop_runs = usize::try_from(debt.div_ceil(SKIP_RUN_OVERHEAD)).unwrap_or(usize::MAX);
		let shed: Vec<_> = self.reported.iter().take(drop_runs).cloned().collect();
		for run in shed {
			self.reported.remove(run);
		}
		let bytes = (self.reported.len() + self.queued.len()) as u64 * SKIP_RUN_OVERHEAD;
		bill.set(bytes);
	}
}

/// Queue the parts of `run` within `span` and `window`'s placed ranges not yet in `reported`.
pub(in super::super) fn queue_skips(
	queued: &mut RangeSet<u64>,
	reported: &RangeSet<u64>,
	run: ops::Range<u64>,
	span: &ops::Range<u64>,
	window: &Window,
) {
	let start = run.start.max(span.start);
	let end = run.end.min(span.end);
	if start >= end {
		return;
	}
	for placed in window.placed(start) {
		if *placed.start() >= end {
			break;
		}
		let part = (*placed.start()).max(start)..placed.end().saturating_add(1).min(end);
		if part.is_empty() {
			continue;
		}
		for fresh in reported.gaps(&part) {
			queued.insert(fresh);
		}
	}
}

/// The answer an [`Ordered`] read repeats while nothing it registered on fired.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Rest {
	/// It parked.
	Pending,
	/// It ended cleanly, which only new ranges undo: a caller polling past the end, as one
	/// reading the groups it holds does, pays nothing for it.
	End,
}

/// What [`Ordered::poll_next_item`] returns next.
#[non_exhaustive]
pub enum Item {
	/// A group, with a higher key than any group returned before.
	Group(group::Consumer),
	/// Groups this reader gave up on, which it will not return.
	#[non_exhaustive]
	Gap {
		/// The keys given up, as group starts.
		range: ops::Range<u64>,
		/// Why: what a read of those groups would have ended with.
		error: Error,
		/// When the latest of those groups landed here, `None` when none did or the cache
		/// has since evicted it: a reader timing arrivals learns when what it never read came
		/// in, such as a join's backlog skipped as stale.
		landed: Option<crate::clock::Instant>,
	},
}

/// A frame [`Ordered::poll_read_frame`] read, with where it lies in the track.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct OrderedFrame {
	/// The key of the frame's group.
	pub group: u64,
	/// The frame's position within its group, from 0.
	pub index: u64,
	/// The frame itself.
	pub frame: frame::Frame,
}

impl Ordered {
	/// The lowest resolved start of the ranges as of the last read. See [`Subscriber::floor`].
	pub fn floor(&self) -> Option<u64> {
		self.inner.floor()
	}

	/// The track's [`Info`], resolved when the subscription was established.
	pub fn info(&self) -> &Info {
		self.inner.info()
	}

	/// The track's name, unique within its broadcast.
	pub fn name(&self) -> &str {
		self.inner.name()
	}

	/// The broadcast this track belongs to, as reached through the handle it came from.
	pub fn broadcast(&self) -> &broadcast::Info {
		self.inner.broadcast()
	}

	/// The next group with a higher key than any previously returned, passing over any gap
	/// [`Self::poll_next_item`] would report below it.
	///
	/// Returns `Ok(Some(group))` when a group is available, and otherwise ends as
	/// [`Self::poll_next_item`] does.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		loop {
			match ready!(self.poll_next_item(waiter)?) {
				Some(Item::Group(group)) => return Poll::Ready(Ok(Some(group))),
				Some(Item::Gap { .. }) => continue,
				None => return Poll::Ready(Ok(None)),
			}
		}
	}

	/// The next frame across groups, in key order, with its group and its position there.
	///
	/// A group that ends early is a gap this read continues past, whatever ended it: the budget
	/// giving up on it, the cache evicting it, or its publisher aborting it. The frames already
	/// here are read first, then the next group's. So a reader of the latest value never handles
	/// a group's error; read with [`Self::poll_next_item`] and each group's own
	/// [`poll_read_frame`](group::Consumer::poll_read_frame) to learn why one failed.
	///
	/// Shares the cursor of [`Self::poll_next_group`] and [`Self::poll_next_item`]: a group they
	/// return is not read here, and taking one abandons what is left of the group this was
	/// reading, so frames never run backwards. Cancelling a read loses nothing.
	///
	/// Returns `Ok(Some(frame))` when a frame is available, and otherwise ends as
	/// [`Self::poll_next_group`] does: a track that aborted still hands out the groups it
	/// finished before its error.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_read_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<OrderedFrame>>> {
		loop {
			let group = match &mut self.reading {
				Some(group) => group,
				None => match ready!(self.poll_next_group(waiter)?) {
					Some(group) => self.reading.insert(Box::new(group)),
					None => return Poll::Ready(Ok(None)),
				},
			};
			match ready!(group.poll_read_frame(waiter)) {
				Ok(Some(frame)) => {
					return Poll::Ready(Ok(Some(OrderedFrame {
						group: group.start,
						// The reader now names the frame after it.
						index: group.index() - 1,
						frame,
					})));
				}
				// Read whole, or that group's gap: only the track's own end, from the next group
				// read, ends this read.
				Ok(None) | Err(_) => self.reading = None,
			}
		}
	}

	/// The next group with a higher key than any previously returned, or a gap this reader
	/// gave up on (see [Gaps](Self#gaps)).
	///
	/// Ranges that all end end the read once they are accounted for, as for
	/// [`Subscriber::poll_recv_group`].
	/// Later reads return `Ok(None)` immediately too; widening the ranges with
	/// [`Self::update`] resumes reading above the end the read passed (or the cap, when that
	/// was lower), so a group created below that end afterward is never handed out.
	///
	/// Returns `Ok(Some(item))` when a group or gap is available, `Ok(None)` when the track is
	/// finished (including a session reset after its declared end settled) or the ranges are
	/// read, or the error when the track ended short of its end or history this reader was owed
	/// could not be recovered.
	/// Every gap below the declared end is returned before the end, even a clean one.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_item(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Item>>> {
		if idle::Idle::parked(&self.idle, Rest::Pending, waiter) {
			return Poll::Pending;
		}
		if idle::Idle::parked(&self.idle, Rest::End, waiter) {
			return Poll::Ready(Ok(None));
		}
		let mut idle = idle::Idle::start(&mut self.idle, waiter);
		let (polled, rest) = idle.with_waiter(|parked| {
			let polled = self.poll_item(parked);
			let rest = match &polled {
				Poll::Pending => Some(Rest::Pending),
				Poll::Ready(Ok(None)) => {
					// A widening update can reopen an end. Stay parked on the ranges until then.
					let _ = self.inner.preferences().poll_ref(parked, |_| Poll::<()>::Pending);
					Some(Rest::End)
				}
				Poll::Ready(_) => None,
			};
			(polled, rest)
		});
		idle.finish(&mut self.idle, rest.unwrap_or(Rest::Pending), rest.is_some());
		polled
	}

	pub(super) fn poll_item(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Item>>> {
		// Gaps are recorded only once polled for, so before the first read.
		if !self.started {
			self.started = true;
			self.find_gap(true, waiter);
		}
		let mut scan = Scan::next(true);
		let read = self.read(&mut scan, waiter);
		if matches!(scan, Scan::Yielded) {
			return Poll::Pending;
		}
		// After the read, which judged what it walked past: a group it handed out leaves only
		// what that queued, and anything else judges the live edge for the gaps it parks on.
		self.find_gap(!matches!(read, Poll::Ready(Ok(Some(_)))), waiter);
		// No group exists at or past the declared end, so no gap there is owed: a drop the
		// publisher recorded there before it finished goes unreported, as a peer past its
		// SUBSCRIBE_END never names one.
		if !self.gaps.is_empty()
			&& let Some(fin) = self.inner.final_key()
		{
			self.forget_gaps(fin..u64::MAX);
		}
		match read {
			Poll::Ready(Ok(Some(group))) => {
				let key = group.start;
				// One cursor: a frame read must not go back to a group below this one.
				self.reading = None;
				match self.lowest_gap() {
					// The gap lies wholly below it, or around it: the part below goes first.
					Some((at, span)) if span.start < key => {
						// What lies above the group, or above the run when it ends before it, waits.
						let resume = if span.end <= key {
							span.end
						} else {
							key.saturating_add(1)
						};
						let below = span.start..span.end.min(key);
						let item = self.take_gap(at, below, resume);
						// The cursor hands out nothing below a group it handed out in key order, so
						// any group read while one is held lies below it and goes out first.
						debug_assert!(self.held.is_none(), "a group is held past {key}");
						self.held = Some(Box::new(group));
						Poll::Ready(Ok(Some(item)))
					}
					// A group handed out is no gap, even one a drop also named, as a cut group is.
					lowest => {
						if let Some((at, span)) = lowest
							&& span.start == key
						{
							self.cut_gap(at, span.start, key.saturating_add(1));
						}
						self.at = self.at.max(key.saturating_add(1));
						Poll::Ready(Ok(Some(Item::Group(group))))
					}
				}
			}
			// What the read still owes lies above the gap, so the gap goes first.
			Poll::Pending => match self.next_gap(waiter) {
				Some(item) => Poll::Ready(Ok(Some(item))),
				None => Poll::Pending,
			},
			// Every gap below the declared end is returned before the end, but none past a group
			// still held.
			Poll::Ready(end) => match self.lowest_gap() {
				Some((at, span)) if !self.held_below(span.start) => {
					let resume = span.end;
					Poll::Ready(Ok(Some(self.take_gap(at, span, resume))))
				}
				_ => Poll::Ready(end.map(|_| None)),
			},
		}
	}

	/// The next group in key order: the one held behind a gap, if the ranges still cover it.
	pub(super) fn read(&mut self, scan: &mut Scan, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>>> {
		if let Some(group) = self.held.take() {
			let key = group.start;
			// One step: the cursor runs first, refusing every group past this one, then the group
			// is judged. A group below goes first, as the read never goes back, and a front's
			// backfill is asked. Running first registers the read on the track and on the group
			// finishing, whose end may rule a range out, so whatever changes after the judgment
			// wakes it. A closed track skips the run, draining what it holds before its abort.
			let mut failed = None;
			// What the run came to short of a group: it parked, or the read ended.
			let mut run = None;
			if !self.inner.is_closed() {
				let _ = group.poll_closed(waiter);
				match self.inner.poll_group_in(scan, |_, lower| lower.key() < key, waiter) {
					Poll::Pending if matches!(scan, Scan::Yielded) => {
						self.held = Some(group);
						return Poll::Pending;
					}
					Poll::Pending => run = Some(Poll::Pending),
					Poll::Ready(Ok(None)) => run = Some(Poll::Ready(Ok(None))),
					Poll::Ready(Ok(Some(lower))) => {
						self.held = Some(group);
						self.inner.settle(lower.start);
						return Poll::Ready(Ok(Some(lower)));
					}
					// Held until the judgment knows whether the ranges cover the group: one they
					// cover goes out first, and the next read runs into the failure again.
					Poll::Ready(Err(err)) => failed = Some(err),
				}
			}
			// Registered before the judgment: a closed track's read may end waiting for the ranges
			// to widen, and nothing else wakes it.
			if self.inner.is_closed() {
				let _ = self.inner.preferences().poll_ref(waiter, |_| Poll::<()>::Pending);
			}
			match self.inner.held(key, group.end()) {
				Held::Keep => return Poll::Ready(Ok(Some(*group))),
				// Neither handed out nor passed until the range places: it may or may not name
				// it, and the read never goes back. Its cap or the track's declared end does not
				// end the read meanwhile, since an upstream still answers where the start lies.
				Held::Placing => {
					self.held = Some(group);
					return failed.map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
				}
				// A range moved off it with nothing in range above waits for the range to widen
				// again, and the read waits or ends as it does for capped ranges, taking no group past
				// it: the run, capped at it, saw the read park or end. A closed track skipped the run,
				// so it runs capped now: a group below goes first, and a group past it, refused, stays
				// unread while the read ends as the track did, keeping this one for a widening.
				Held::Wait => {
					self.held = Some(group);
					if let Some(err) = failed {
						return Poll::Ready(Err(err));
					}
					if let Some(run) = run {
						return run;
					}
					let mut refused = false;
					let read = self.inner.poll_group_in(
						scan,
						|_, lower| {
							refused = lower.key() >= key;
							!refused
						},
						waiter,
					);
					return match read {
						Poll::Ready(Ok(Some(lower))) => {
							self.inner.settle(lower.start);
							Poll::Ready(Ok(Some(lower)))
						}
						Poll::Pending if refused => self.inner.poll_closed_end(),
						read => read,
					};
				}
				Held::Pass => {}
				// Kept, so the ranges changing again judges it afresh.
				Held::Refused(err) => {
					self.held = Some(group);
					return Poll::Ready(Err(err));
				}
			}
			if let Some(err) = failed {
				return Poll::Ready(Err(err));
			}
		}
		let read = self.inner.poll_group_in(scan, |_, _| true, waiter);
		if let Poll::Ready(Ok(Some(group))) = &read {
			// Handed out, so no later cut or drop of it is a gap.
			self.inner.settle(group.start);
		}
		read
	}

	/// The lowest run of a gap the placed ranges cover now, as the gap's key in `gaps` and the
	/// keys of it that run covers, since the ranges may have moved since the gap was found. A gap
	/// they exclude waits, in case they widen again, and so does one only a range still to be
	/// placed may name, as a held group does.
	pub(super) fn lowest_gap(&mut self) -> Option<(u64, ops::Range<u64>)> {
		self.gaps.iter().find_map(|(start, (end, _))| {
			let span = self.inner.placed_in_range(*start, *end).into_iter().next()?;
			Some((*start, span))
		})
	}

	/// Take `given` from the gap `lowest_gap` found, as an item. What lies from `resume` on stays
	/// a gap, to be clipped and returned later, as does what lies below `given`.
	pub(super) fn take_gap(&mut self, at: u64, given: ops::Range<u64>, resume: u64) -> Item {
		let hole = self.cut_gap(at, given.start, resume);
		self.give(given, hole.error().into())
	}

	/// Remove `from..resume` from the gap held at `at`, returning its error. What lies below
	/// `from`, which the ranges leave out, and from `resume` on stay gaps, to be clipped and
	/// returned later.
	pub(super) fn cut_gap(&mut self, at: u64, from: u64, resume: u64) -> Hole {
		let (end, hole) = self.gaps.remove(&at).expect("the lowest gap is held");
		if at < from {
			self.gaps.insert(at, (from, hole.clone()));
		}
		if end > resume {
			self.gaps.insert(resume, (end, hole.clone()));
		}
		hole
	}

	/// Look for every drop recorded, in whatever order they come.
	pub(super) fn find_gap(&mut self, judge: bool, waiter: &kio::Waiter) {
		self.inner.note_late();
		loop {
			let polled = match judge {
				true => self.inner.poll_drop(waiter),
				false => self.inner.poll_queued_drop(waiter),
			};
			// Taken back by a widening, before or during this poll, so before what it reported.
			for run in self.inner.take_withdrawn().iter() {
				self.forget_gaps(run.clone());
			}
			let Poll::Ready((range, hole)) = polled else {
				return;
			};
			match hole {
				Hole::Drop | Hole::Old { .. } => {
					// A final drop replaces a stale one still waiting, rather than overlap it.
					self.forget_gaps(range.clone());
					self.gaps.insert(range.start, (range.end, hole));
				}
				// A skip was never a group: nothing was given up, and it replaces a drop
				// still waiting. That is all a skip does here, so a fresh reader's first drop scan
				// may leave out every skip outside what it may miss (see `Cursor::fresh_order`).
				Hole::Skip => self.forget_gaps(range),
			}
		}
	}

	/// Remove `skipped` from the gaps waiting, splitting those it only partly covers.
	pub(super) fn forget_gaps(&mut self, skipped: ops::Range<u64>) {
		// The gaps never overlap, so their ends rise with their starts: walk down from the
		// highest one that starts below the skip's end, and stop at the first that ends before it.
		let hit: Vec<u64> = self
			.gaps
			.range(..skipped.end)
			.rev()
			.take_while(|(_, (end, _))| *end > skipped.start)
			.map(|(start, _)| *start)
			.collect();
		for start in hit {
			let (end, error) = self.gaps.remove(&start).expect("the gap was just found");
			if start < skipped.start {
				self.gaps.insert(start, (skipped.start, error.clone()));
			}
			if end > skipped.end {
				self.gaps.insert(skipped.end, (end, error));
			}
		}
	}

	/// The lowest gap, once nothing the read still owes lies below it, and no time start still
	/// waiting below its end may resolve to a group below it.
	pub(super) fn next_gap(&mut self, waiter: &kio::Waiter) -> Option<Item> {
		let (_, span) = self.lowest_gap()?;
		if self.held_below(span.start) {
			return None;
		}
		if self.inner.poll_gap_held(self.at, span.end, waiter).is_pending() {
			return None;
		}
		let (at, span) = self.lowest_gap()?;
		let ready = span.start <= self.at || self.inner.next_in_range(self.at).is_none_or(|owed| owed >= span.start);
		let resume = span.end;
		ready.then(|| self.take_gap(at, span, resume))
	}

	/// Whether a group still held lies below `key`: what lies past it waits for the read to
	/// hand it out or pass it, since the read never goes back.
	pub(super) fn held_below(&self, key: u64) -> bool {
		self.held.as_ref().is_some_and(|held| held.start < key)
	}

	/// A gap as an item, which the read has now moved past.
	pub(super) fn give(&mut self, range: ops::Range<u64>, error: Error) -> Item {
		self.at = self.at.max(range.end);
		// Told once: no later drop of these keys is a gap again.
		self.inner.settle_range(range.clone());
		let landed = self.inner.landed(range.clone());
		self.inner.pass_gap(range.end);
		Item::Gap { range, error, landed }
	}

	/// Narrow subsequent reads to these group keys, as [`Subscriber::with_range`] does: a
	/// read in key order never goes back, so lowering the floor below a group it already
	/// returned offers nothing.
	#[cfg(test)]
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn with_range(mut self, groups: impl RangeBounds<u64>) -> Self {
		self.set_range(groups);
		self
	}

	/// [`Self::with_range`] on a reader held in place.
	#[cfg(test)]
	pub(super) fn set_range(&mut self, groups: impl RangeBounds<u64>) {
		// A moved range notifies nothing a parked read waits on.
		idle::Idle::disarm(&mut self.idle);
		self.inner.set_range(groups);
	}

	/// Create a handle for updating this subscriber's delivery preferences without
	/// borrowing the read cursor.
	pub fn control(&self) -> Control {
		self.inner.control()
	}

	/// Ask for a group newer than the newest held; see [`Subscriber::refresh`].
	pub fn refresh(&self) -> Refreshing {
		self.inner.refresh()
	}

	/// This subscriber's current preferences.
	pub fn subscription(&self) -> Subscription {
		self.inner.subscription()
	}

	/// Replace this subscriber's delivery preferences.
	///
	/// Returns [`Error::Closed`] if the track already ended.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		idle::Idle::disarm(&mut self.idle);
		self.inner.update(subscription)
	}

	/// The exclusive end position, once the track declares its end.
	///
	/// See [`Subscriber::poll_finished`]: this reports the declared end, not that every group
	/// has arrived.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<Result<Position>> {
		self.inner.poll_finished(waiter)
	}

	/// The track's largest location; see [`Subscriber::poll_largest`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_largest(&mut self, waiter: &kio::Waiter) -> Poll<Option<Position>> {
		self.inner.poll_largest(waiter)
	}

	/// The publisher's answer to the subscription: the largest location, or `None` for a track with
	/// no group yet; see [`Subscriber::poll_answered`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_answered(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Position>>> {
		self.inner.poll_answered(waiter)
	}

	/// Whether the publisher declared every start in `groups` skipped, never to be produced
	/// (see [`Requests::skip_groups`], which appending does between groups), so no group can
	/// arrive there: true for an empty range. Unlike the gaps, this ignores the ranges. A copy
	/// knows only the skips its wire forwarded.
	///
	/// What tells a reader that nothing lies between two groups, or before a track's first.
	/// It knows only the skips recorded so far, so `false` means "not known skipped": a skip
	/// still in flight reads `false`, as does one a local producer's cache expired below its
	/// edge. A reader that asks once treats such a group as one with something before it.
	pub fn is_skipped(&self, groups: ops::Range<u64>) -> bool {
		self.inner.is_skipped(groups)
	}

	/// The next run of group keys the publisher declared skipped (`SUBSCRIBE_SKIP`,
	/// [`crate::group::Producer::skip`], or [`Requests::skip_groups`]), within this subscription's
	/// placed ranges.
	///
	/// Opt-in: readers that never poll this keep no skip cursor. Unlike [`Self::poll_next_item`],
	/// this channel is independent of the key-ordered cursor, so a late skip (one replacing an
	/// earlier drop or aged-out gap below a group already handed out) is still reported here and
	/// may lie below keys already returned, overriding the earlier gap. Each skipped key is
	/// normally yielded once; under pool pressure a coalesced run may overlap an earlier one, so
	/// callers should union returned runs idempotently.
	///
	/// Returns `Poll::Ready(Some(range))` for each declared skip run, `Poll::Pending` while the
	/// track is open and no new skip run is available, and `Poll::Ready(None)` once the track has
	/// closed and every recorded skip has been drained.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_next_skip(&mut self, waiter: &kio::Waiter) -> Poll<Option<ops::Range<u64>>> {
		self.inner.poll_next_skip(&mut self.skips, waiter)
	}

	/// Whether `other` reads the same underlying track state.
	pub fn is_clone(&self, other: &Self) -> bool {
		self.inner.is_clone(&other.inner)
	}
}
