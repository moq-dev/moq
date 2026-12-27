use super::*;

/// Carries a group across route changes; see the module docs.
///
/// Held by a group handed out from a logical track. It is consulted only once the
/// group's copy fails or stalls, so a passthrough read never touches it.
pub(in super::super) struct Recover {
	pub(super) key: u64,
	/// The reader it was handed out to, followed onto each new route; `None` for a fetch.
	pub(super) reader: Option<Weak<ReaderLock>>,
	/// The route, watched for [`Self::wants`]: every read of the group that parks asks it
	/// whether the route moved past [`Self::generation`]. Moving that generation any other
	/// way resets the watch, or a read would skip the move.
	pub(super) route: kio::Watch<Route>,
	/// The route generation of the copy being read, and that copy.
	pub(super) generation: u64,
	pub(super) copy: track::Consumer,
	/// The head of the group as that copy holds it, which the copy continuing it adopts,
	/// so the serving route caches the group whole.
	pub(super) handoff: Arc<group::Handoff>,
	/// Keeps a replaced copy subscribed while this group is read from it.
	pub(super) lease: Option<Arc<()>>,
	/// Keeps this group on the reader's list of those still read, so the other copies
	/// holding it, or that may yet get it, stay for a failure to continue from.
	pub(super) out: Option<Arc<()>>,
	/// A fetch's logical track, held while the group is read. A fetch is no subscription,
	/// so without it the last subscriber leaving parks the track, dropping the copy that
	/// still feeds an open group, and the rest of the group never comes.
	pub(super) logical: Option<kio::Consumer<track::RoutedState>>,
	/// A fetch of the rest of the group from the serving route, by its generation.
	pub(super) fetch: Option<(u64, Fetch)>,
	/// The route's [`news`](Route::news) when it last asked that route: a refusal that may pass
	/// asks the same route again once there is news since. The subscription may outlive the
	/// group, so nothing else need change for a subscribed one either.
	pub(super) news: u64,
	/// A recovery started and has not ended, so its events are logged once each.
	pub(super) recovering: bool,
	/// The budget of the fill that delivers the copy being read, `None` for its route's live
	/// feed; see [`group::Consumer::filled`]. Its too-old verdict stands for a reader no wider,
	/// so for every reader once it asked under none. It says nothing of another copy's: not the
	/// next route's, nor the live feed's own on the same route.
	pub(super) filled: Option<Duration>,
	/// Last reader priority, retained if the subscriber releases the group.
	pub(super) priority: i8,
	/// The frame a bounded fetch stops before, which every route it moves to is asked up to.
	pub(super) frame_end: Option<u64>,
	/// Charge at issue, even when a reset arrives before the first frame.
	pub(super) attempts: Option<(u64, u8)>,
	/// The budget the group went stale under while waiting for a copy to continue it, which
	/// names its drop as a stale one.
	pub(super) stale_under: Option<Duration>,
}

pub(super) enum Fetch {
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
			news: self.news,
			recovering: false,
			filled: self.filled,
			priority: self.priority,
			frame_end: self.frame_end,
			attempts: self.attempts,
			stale_under: None,
		}
	}
}

fn delivery_loss(err: &Error) -> bool {
	matches!(
		StreamError::from(err),
		StreamError::Evicted | StreamError::TooFarBehind | StreamError::DeliveryTimeout
	)
}

impl Recover {
	/// The group it carries.
	pub(in super::super) fn key(&self) -> u64 {
		self.key
	}

	/// Whether to look past the copy being read: it stalled, closed short, or failed with a
	/// verdict on the group while a newer route serves, or it failed delivering the group, or
	/// it closed short on a route that failed since, or while the front stages the copy to
	/// replace it, which the front is to splice. A route that returns to serve the copy being
	/// read is no change.
	pub(in super::super) fn wants(&mut self, cause: &Cause, waiter: &kio::Waiter) -> bool {
		match cause {
			Cause::Failed(err) if self.undelivered(err) => return true,
			// An explicit Position End back-cut always wants recovery once: even if a
			// Stalled poll after switch-back advanced `self.generation` before the old
			// bare FIN arrived, the copy will not deliver frames past `range_end`.
			Cause::Cut | Cause::LegacyDrop => return true,
			Cause::Stalled if copy_failed(&self.copy) => return true,
			Cause::Closed
				if route_lost(&self.copy)
					|| (self.route.consumer().read().replacing() && !copy_finished(&self.copy, waiter)) =>
			{
				return true;
			}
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
	pub(in super::super) fn recovering(&mut self, index: usize, cause: &Cause) {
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
	pub(in super::super) fn resumed(&mut self) {
		self.recovering = false;
	}

	/// Log the error a recovery ended the read with, which may differ from its cause.
	pub(in super::super) fn failed(&mut self, index: usize, err: &Error) {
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
	pub(super) fn undelivered(&self, err: &Error) -> bool {
		err.retryable()
			|| copy_failed(&self.copy)
			|| delivery_loss(err)
			|| (StreamError::from(err) == StreamError::Old
				&& match self.filled {
					Some(Duration::MAX) => false,
					Some(budget) => self.reader.is_none() || self.outgrows(budget),
					None => self.reader.is_none() || self.excuses_old(&self.copy),
				})
	}

	/// Whether an OLD verdict of `copy`'s live feed is too narrow for this reader. An OLD drop
	/// carries the budget that produced it. A reset has no carried budget and uses the copy's
	/// narrowest judging instead.
	fn excuses_old(&self, copy: &track::Consumer) -> bool {
		match copy.stale_drop(self.key) {
			Some(budget) => self.outgrows(budget),
			None => self.outgrows_judging(copy),
		}
	}

	/// Whether the reader is wider than the narrowest budget `copy`'s upstream asked, which a
	/// group it reset or dropped as too old may have been judged under: that verdict settles a
	/// reader only as a stale drop does (see [`track::settles`]), and the route still delivers
	/// the group to a request under the reader's own terms: caching never breaks stream correctness.
	pub(super) fn outgrows_judging(&self, copy: &track::Consumer) -> bool {
		let Some(judged) = copy.judged_under() else {
			return false;
		};
		self.outgrows(judged)
	}

	fn outgrows(&self, judged: Duration) -> bool {
		let Some(reader) = self.reader.as_ref().and_then(Weak::upgrade) else {
			return false;
		};
		let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		let budget = reader.budget();
		let end = reader.groups.1;
		let against = (!reader.window().is_pending()).then_some(track::Servable { end });
		!track::settles(
			&budget,
			against,
			self.key..self.key.saturating_add(1),
			&track::Hole::stale(judged),
		)
	}

	/// A local pool eviction stays on a flight until this copy or its route fails or moves.
	pub(in super::super) fn serves_copy(&self) -> bool {
		if copy_failed(&self.copy) {
			return false;
		}
		let route = self.route.consumer().read();
		route.generation == self.generation && !matches!(route.phase, Phase::Failed(_))
	}

	/// Whether a reader's group read stalls on the serving copy of a track that ended cleanly,
	/// which no standby moves it off: once the stall outlasts the reader's budget, the read
	/// continues on another copy that gives it progress, rather than going stale.
	pub(in super::super) fn stalls_ended(&self) -> bool {
		let route = self.route.consumer().read();
		self.reader.is_some()
			&& matches!(route.phase.end(), Some(Ok(())))
			&& route.generation == self.generation
			&& !copy_failed(&self.copy)
	}

	/// Poll for the serving route's copy of the group, positioned at frame `index`, once the
	/// copy being read looks past itself for `cause`.
	///
	/// Returns the error that ends the group when nothing can continue it; for
	/// [`Cause::Closed`], why the close stands.
	pub(in super::super) fn poll(
		&mut self,
		index: u64,
		cause: &Cause,
		waiter: &kio::Waiter,
	) -> Poll<Result<Replacement>> {
		let failed = cause.error();
		// The copy being read will deliver nothing more of the group.
		let settled = !matches!(cause, Cause::Stalled);
		// Subscribe the reader to a new route from its newest group, which is this one or
		// later, so that route's subscription delivers the rest of it.
		if let Some(reader) = self.reader.as_ref().and_then(Weak::upgrade) {
			let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
			reader.sync(waiter);
			self.priority = reader.mirrored.policy().priority;
		}
		loop {
			let (generation, serving, end, moves, staged, news, replacing, settles) = {
				let route = self.route.consumer().read();
				(
					route.generation,
					route.copy.clone(),
					route.phase.end(),
					route.phase.moves(),
					route.staged.as_ref().map(|(id, _)| *id),
					route.news,
					route.replacing(),
					matches!(cause, Cause::Closed).then(|| route.settling()).flatten(),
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
					let renewed = route.news != news;
					match route.generation != generation || restaged || renewed || !route.phase.moves() {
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
			// serving copy, so two stalled copies never trade the group back and forth. A read
			// whose budget lapsed on an ended track looks past that in `group::Consumer::poll_resumed`.
			if (failed.is_some() || matches!(cause, Cause::Cut))
				&& let Some(replacement) = self.held(index, |_| true)
			{
				return Poll::Ready(Ok(replacement));
			}
			// A verdict would repeat from the route that gave it.
			if let Some(err) = failed
				&& generation == self.generation
				&& !matches!(cause, Cause::LegacyDrop)
				&& !self.undelivered(err)
			{
				return Poll::Ready(Err(err.clone()));
			}
			// An unroutable copy waits for another route, or for news of its own: asking it
			// again before could only replace the withdrawal's cause with a refusal. None comes
			// once the front is done.
			let withdrawn = failed.filter(|err| generation == self.generation && err.unroutable());
			if let Some(err) = withdrawn
				&& done
			{
				return Poll::Ready(Err(err.clone()));
			}
			let (answers, serving) = match (&settles, serving, cause) {
				(Some((answers, copy)), ..) => (*answers, copy.clone()),
				(None, Some(serving), _) => (generation, serving),
				// Nothing replaced a copy that closed the group, as when its track parks, so its
				// close stands, unless its route failed: then it waits for a route as a failed
				// copy does, unless none will come.
				(None, None, Cause::Closed) if done || !route_lost(&self.copy) => {
					return Poll::Ready(Err(Error::Stream(StreamError::NotFound)));
				}
				(None, None, Cause::Cut) if staged.is_none() || done => {
					return Poll::Ready(Err(Error::Stream(StreamError::Evicted)));
				}
				// The track restages: a newer group the copy holds still makes this one stale.
				(None, None, Cause::Cut) => {
					let budget = ready!(self.poll_old(&self.copy, waiter));
					self.stale_under = Some(budget);
					return Poll::Ready(Err(Error::Stream(StreamError::Old)));
				}
				// Nothing serves: a failed copy waits for a route, unless none will come.
				(None, None, _) => {
					return match (failed, done) {
						(Some(err), true) => Poll::Ready(Err(err.clone())),
						_ => Poll::Pending,
					};
				}
			};
			let generation = answers;
			if generation == self.generation {
				match cause {
					// The copy being read still serves: only a failure or an explicit
					// Position End cut asks it again for the missing suffix.
					Cause::Stalled => return Poll::Pending,
					// Its route failed, or the front stages the copy to replace it, so that one
					// may hold more, unless none will come or the route finished the track.
					Cause::Closed
						if (route_lost(&self.copy) || (replacing && !copy_finished(&self.copy, waiter))) && !done =>
					{
						return Poll::Pending;
					}
					// It serves on with no front to replace it, so its close stands.
					Cause::Closed => return Poll::Ready(Err(Error::Stream(StreamError::NotFound))),
					Cause::Cut | Cause::LegacyDrop | Cause::Failed(_) => {}
				}
			}
			// A peer can make one frame of progress per reset. Replaying a compressed
			// prefix after every such reset would cost quadratic work.
			if self.charged(generation) >= 2 && self.fetch.is_none() {
				return Poll::Ready(Err(failed.cloned().unwrap_or(Error::Stream(StreamError::Evicted))));
			}
			let mut res = self.poll_serving(generation, &serving, index, cause, withdrawn.is_none(), waiter);
			// A delayed Position-cut FIN arriving while the front stages a replacement route
			// still polls the serving route so an already-available suffix does not stall,
			// deferring only a terminal refusal until the staged route splices or withdraws
			// while still applying the reader's expiry budget below.
			if matches!(cause, Cause::Cut) && staged.is_some() && !done && matches!(res, Poll::Ready(Err(_))) {
				res = Poll::Pending;
			}
			// The serving route failed too, or will not fetch the rest while its subscription
			// will not deliver it either, and no front is left to replace it, or it finished the
			// track, so no route holds more. The latter is final even for a read stalled on the
			// copy that route replaced, whose silent session may never say so, if that route took
			// the group over: one below its start is still the replaced copy's to finish. A route
			// going away gives no verdict, a withdrawn copy was never asked, and a fetch without a
			// reader still moves to the next route.
			let refused = self.refused(generation, &serving);
			let last = (settled && (done || settles.is_some()))
				|| (refused
					&& self.reader.is_some()
					&& (failed.is_some() || (matches!(cause, Cause::Stalled) && self.took_over(generation)))
					&& withdrawn.is_none()
					&& !matches!(&self.fetch, Some((_, Fetch::Refused(err))) if err.closing())
					&& copy_finished(&serving, waiter));
			if res.is_pending() && last && (refused || copy_failed(&serving)) {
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
	/// the verdict is named by. Judged below the reader's local cap, as a moved group is. A group
	/// with no reader has no reader budget, so it waits for the stage to splice in or drop.
	pub(super) fn poll_old(&self, copy: &track::Consumer, waiter: &kio::Waiter) -> Poll<Duration> {
		let Some(budget) = self.poll_budget(waiter) else {
			return Poll::Pending;
		};
		copy.poll_stale(self.key, budget.at(self.key), self.cap(waiter), waiter)
	}

	/// The budget the group went stale under while waiting for a copy to continue it.
	pub(in super::super) fn stale_under(&self) -> Option<Duration> {
		self.stale_under
	}

	/// Whether `serving`, the copy of route `generation`, failed or refused the fetch of the
	/// rest, and is the copy that failed or will not deliver the group otherwise, as
	/// [`Self::poll_fetch`] judges a refusal.
	pub(super) fn refused(&self, generation: u64, serving: &track::Consumer) -> bool {
		matches!(&self.fetch, Some((asked, Fetch::Refused(_))) if *asked == generation)
			&& (generation == self.generation || serving.poll_group(self.key, &kio::Waiter::noop()).is_ready())
	}

	/// Whether route `generation`'s own subscription was asked for the group, so the copy it
	/// replaced was stopped at what that route continues. A backfill asks only for what is missing.
	fn took_over(&self, generation: u64) -> bool {
		let Some(reader) = self.reader.as_ref().and_then(Weak::upgrade) else {
			return false;
		};
		let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		(reader.copies.iter())
			.filter(|copy| copy.generation == generation && !copy.backfill && !copy.fills)
			.any(|copy| copy.floor.is_some_and(|floor| floor <= self.key))
	}

	/// The group from the newest of the reader's other copies that still holds it unfailed,
	/// positioned at frame `index`.
	pub(in super::super) fn held(&self, index: u64, accepts: impl Fn(&group::Consumer) -> bool) -> Option<Replacement> {
		let reader = self.reader.as_ref()?.upgrade()?;
		let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		reader.copies.iter().rev().find_map(|copy| {
			if copy.generation == self.generation {
				return None;
			}
			let group = copy.track.peek_group(self.key)?;
			lend_head(&self.handoff, self.key, &copy.track, &group);
			let group = group.with_range(index..);
			(group.index() == index && !group.past_cut(index as usize) && accepts(&group)).then(|| Replacement {
				group,
				generation: copy.generation,
				copy: copy.track.clone(),
				fetched: false,
			})
		})
	}

	/// The most frames a copy the group may continue from, even one that failed, shows it holds,
	/// if past `at`, to a reader at `index`: its reader's copies, or the serving route's.
	pub(in super::super) fn shown_past(&self, at: usize, index: usize) -> Option<usize> {
		let shown = |track: &track::Consumer| track.shown_past(self.key, at, index);
		let held = self.reader.as_ref().and_then(Weak::upgrade).and_then(|reader| {
			let reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
			reader.copies.iter().filter_map(|copy| shown(&copy.track)).max()
		});
		let serving = self.route.consumer().read().copy.clone();
		held.max(serving.as_ref().and_then(shown))
	}

	/// [`Self::poll`] once a newer route serves, through its copy `serving`, fetching the rest
	/// from it only if it may `ask`.
	pub(super) fn poll_serving(
		&mut self,
		generation: u64,
		serving: &track::Consumer,
		index: u64,
		cause: &Cause,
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
			Poll::Ready(Err(err))
				if self.reader.is_some()
					&& !err.retryable()
					&& !copy_failed(serving)
					&& !delivery_loss(&err)
					&& (StreamError::from(&err) != StreamError::Old
						|| !(self.excuses_old(serving)
							|| (same
								&& (matches!(cause, Cause::LegacyDrop)
									|| cause.error().is_some_and(delivery_loss))
								&& serving.superseded(self.key)))) =>
			{
				return Poll::Ready(Err(err));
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
		match self.poll_fetch(
			generation,
			serving,
			index,
			!matches!(cause, Cause::Stalled),
			ask && verdict.is_none(),
			waiter,
		) {
			Poll::Ready(Ok(replacement)) => Poll::Ready(Ok(replacement)),
			res => verdict.map_or(res, |err| Poll::Ready(Err(err))),
		}
	}

	/// Requests already issued to the route at `generation` for this group.
	fn charged(&self, generation: u64) -> u8 {
		self.attempts
			.filter(|(route, _)| *route == generation)
			.map_or(0, |(_, count)| count)
	}

	/// Whether the table moved since `serving`'s route was last asked while it still wins, and
	/// that copy still serves: a failed one waits for the copy replacing it.
	fn renewed(&self, serving: &track::Consumer) -> bool {
		self.news != self.route.consumer().read().news && !copy_failed(serving)
	}

	/// Whether `serving` may answer now what it refused with `err`: its route has news, as the
	/// front asks a track stranded on it, or only the request's stream failed. A refusal past the route's
	/// request limit that may be asked again is its verdict instead.
	fn again(&self, serving: &track::Consumer, err: &Error) -> bool {
		(err.stream_failed() && !route_lost(serving)) || (err.retryable() && self.renewed(serving))
	}

	/// Ask `serving` for the rest of the group from frame `index`, noting the news it was asked at.
	/// Each ask counts against the route's limit when issued, until refused as unroutable.
	fn ask(&mut self, generation: u64, serving: &track::Consumer, index: u64) -> Fetch {
		self.news = self.route.consumer().read().news;
		self.attempts = Some((generation, self.charged(generation) + 1));
		let request = track::FetchOptions {
			options: group::Fetch {
				frame_start: index,
				priority: self.priority,
				..Default::default()
			},
			// A reader that lifted its cap reads on past the frames first asked for.
			end: self.frame_end.filter(|end| *end > index),
		};
		Fetch::Pending(Box::new(serving.fetch_frames(self.key, request).into_inner()))
	}

	/// Ask `serving` for the rest of the group from frame `index`, unless told not to `ask`, and
	/// poll the answer: the group, a refusal that ends a copy that delivers no more (`settled`),
	/// or nothing yet.
	pub(super) fn poll_fetch(
		&mut self,
		generation: u64,
		serving: &track::Consumer,
		index: u64,
		settled: bool,
		ask: bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<Replacement>> {
		loop {
			let spent = self.charged(generation) >= 2;
			let stale = match &self.fetch {
				Some((asked, Fetch::Refused(err))) if *asked == generation => !spent && self.again(serving, err),
				Some((asked, Fetch::Pending(_))) if *asked == generation => false,
				// The subscription may still deliver it first.
				_ if !ask && (spent || !self.renewed(serving)) => return Poll::Pending,
				_ => true,
			};
			if stale {
				self.fetch = Some((generation, self.ask(generation, serving, index)));
			}
			let charged = self.charged(generation);
			// That route failed: the next one is asked, or this one again on news.
			if let Some((_, Fetch::Refused(err))) = &self.fetch
				&& (copy_failed(serving) || (err.retryable() && !self.again(serving, err)))
			{
				return Poll::Pending;
			}
			let Some((_, fetch)) = &mut self.fetch else {
				unreachable!("asked above")
			};
			let err = match fetch {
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
					// That route is failing too, which the next turn judges.
					Err(err) if err.retryable() || copy_failed(serving) => {
						// It had no route to ask, so it sent nothing the limit bounds.
						if err.unroutable() {
							self.attempts = Some((generation, charged - 1));
						}
						*fetch = Fetch::Refused(err);
						continue;
					}
					Err(err) => {
						let lost = pending.lost_answer();
						let accepted = lost.is_some();
						let err = lost.unwrap_or(err);
						if delivery_loss(&err) && charged == 1 && accepted {
							self.fetch = None;
							continue;
						}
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
			return Poll::Pending;
		}
	}

	/// The budget for a late group: the reader's current one, or none for a fetch, so that
	/// only the publisher's max age applies.
	pub(in super::super) fn poll_budget(&self, waiter: &kio::Waiter) -> Option<Budget> {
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

	/// The reader's local exclusive cap, which a group moved onto another copy is judged below:
	/// the copy it moved off is capped at the switch's boundary instead. `None` without one, or
	/// once the reader is gone. Registers `waiter` for a move of the cap.
	pub(in super::super) fn cap(&self, waiter: &kio::Waiter) -> Option<u64> {
		let reader = self.reader.as_ref()?.upgrade()?;
		let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
		waiter.register(&mut reader.capped);
		reader.groups.1
	}

	/// The track can expose the answer through its cache before the pending
	/// fetch is polled again. Retire it now so a later reset asks afresh.
	pub(in super::super) fn successor(&mut self, group: &group::Consumer) {
		if matches!(self.fetch, Some((generation, Fetch::Pending(_))) if generation == self.generation) {
			self.fetch = None;
		}
		lend_head(&self.handoff, self.key, &self.copy, group);
		self.handoff = group.handoff();
		if let Some(reader) = self.reader.as_ref().and_then(Weak::upgrade) {
			let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
			reader.continues(self.key, &self.handoff);
		}
	}

	/// The read continues on a copy a fill delivers, or not; see [`Self::filled`].
	pub(in super::super) fn reads(&mut self, filled: Option<Duration>) {
		self.filled = filled;
	}

	/// Commit the replacement only once the caller has acquired its cursor or frame.
	pub(in super::super) fn adopt(&mut self, replacement: &Replacement) {
		kio::sim_sometimes!(
			replacement.generation != self.generation && replacement.group.index() > 0,
			"a group read moves to another route partway"
		);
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
		if !replacement.fetched {
			self.news = self.route.consumer().read().served_at;
		}
		self.filled = replacement.group.filled();
		// The generation moved without `wants` seeing it ready, so it judges the new one.
		self.route.reset();
		self.copy = replacement.copy.clone();
		self.handoff = replacement.group.handoff();
		// A later switch must keep this copy subscribed while the recovered group
		// still reads it, just like a group handed out from that copy directly. The newest of
		// the generation is the route's own copy, not a backfill of it.
		self.lease = self.reader.as_ref().and_then(Weak::upgrade).and_then(|reader| {
			let mut reader = reader.lock().unwrap_or_else(PoisonError::into_inner);
			reader.continues(self.key, &self.handoff);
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
pub(in super::super) enum Cause {
	/// The copy stalled while a newer route serves.
	Stalled,
	/// The copy closed the group short of a known end, a FIN without GROUP_END, after the
	/// front replaced it or while it stages a replacement: the route replacing it may hold
	/// more.
	Closed,
	/// The copy was cut short at a Position End cap (lite-07 bare FIN under a mid-group cap):
	/// another retained copy or a fetch from the serving route can supply the remaining suffix.
	Cut,
	/// A legacy DROP gives up delivery without an explicit OLD reset.
	LegacyDrop,
	/// The copy failed with this error.
	Failed(Error),
}

impl Cause {
	/// The error the copy failed with, if it did.
	pub(in super::super) fn error(&self) -> Option<&Error> {
		match self {
			Self::Failed(err) => Some(err),
			Self::LegacyDrop => Some(&Error::Stream(StreamError::Old)),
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
			Self::LegacyDrop => f.write_str("legacy subscription drop"),
			Self::Failed(err) => err.fmt(f),
		}
	}
}

/// Lend the head `handoff` holds to `serving`'s copy of group `key`, `group`, when that
/// starts later: the fetch for the rest asks only from the reader's frame.
pub(super) fn lend_head(handoff: &group::Handoff, key: u64, serving: &track::Consumer, group: &group::Consumer) {
	if group.first_frame() > 0 {
		serving.adopt_head(key, handoff);
	}
}

/// A candidate cursor, committed only when the requested read can use it.
pub(in super::super) struct Replacement {
	pub(in super::super) group: group::Consumer,
	pub(in super::super) copy: track::Consumer,
	pub(super) generation: u64,
	/// Whether this replacement came from this recovery's own fill request.
	pub(super) fetched: bool,
}
