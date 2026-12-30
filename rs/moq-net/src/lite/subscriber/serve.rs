use super::*;

/// Drives one [`TrackServe`]: the TRACK_INFO fetch, then the serve loop, then
/// the teardown that decides how the origin sees this copy end.
pub(super) struct TrackServeRun {
	pub(super) serve: TrackServe,
	pub(super) state: TrackRunState,
	/// Cancels the track once the session stops allowing its broadcast.
	pub(super) gate: crate::auth::Gate,
	/// Lite-05/06: the name's datagram track, taking the datagrams its subscription carries.
	pub(super) datagrams: Option<SharedDatagrams>,
	/// The copy once the publisher finished it, still serving fills below its end.
	pub(super) finished: Option<Box<FinishedServe>>,
}

/// How many time probes a finished copy keeps waiting on where upstream starts them, each a
/// SUBSCRIBE of its own: readers can wait on thousands of times, far more than any real burst
/// of seeks. The rest queue in [`FinishedServe::asks`].
pub(super) const MAX_UNPLACED_PROBES: usize = 32;

/// A copy whose publisher finished the track, which still takes a group below its end that a
/// reader misses or fetches, as a local [`track::Finished`] does. Its subscription is over,
/// and its tail settled only what that subscription owed: a group read partway, never
/// delivered, or delivered and since evicted continues only through upstream, so the copy
/// stays while anyone reads it or a fill is in flight.
pub(super) struct FinishedServe {
	pub(super) serving: Option<track::Producer>,
	pub(super) demand: track::Demand,
	pub(super) dynamic: track::Requests,
	pub(super) fetches: kio::Tasks<FillServeRun>,
	/// Fills spanning groups, each run on a subscription of its own.
	pub(super) range_fills: RangeFills,
	/// Lite-07: the time starts readers wait on, which the copy can't place, and the
	/// priority they ask with, as its demand last said.
	pub(super) asks: Vec<u64>,
	pub(super) priority: i8,
	/// Those asked on a subscription of its own from that time, as a live copy probes them on
	/// its subscription, by time: at most [`MAX_UNPLACED_PROBES`] that upstream has yet to place.
	pub(super) probes: BTreeMap<u64, Recovery>,
	/// The time to probe from next, wrapping around, so each queued time gets its turn.
	pub(super) next_probe: u64,
	/// Where each probe's publisher started, by time, which places the readers waiting on
	/// it, while they still do.
	pub(super) placed: BTreeMap<u64, Option<u64>>,
	/// The [`track::Producer::drops_revision`] each was last asked at, by time.
	pub(super) asked: BTreeMap<u64, u64>,
	pub(super) doubts: Doubts,
	pub(super) closed: Transport,
}

impl FinishedServe {
	/// Ask upstream for each time start readers wait on that no probe asks yet, up to
	/// [`MAX_UNPLACED_PROBES`], and place those readers once upstream said where it starts and
	/// its group is arriving. A probe that fails before saying fails only the readers waiting on
	/// its time, with upstream's error, as a failed FETCH fails only its fill's groups. `read` is
	/// whether anyone still reads the copy.
	pub(super) fn probe(&mut self, serve: &TrackServe, read: bool, waiter: &kio::Waiter) -> Result<(), Error> {
		let Some(serving) = &mut self.serving else {
			return Ok(());
		};
		while let Poll::Ready(Ok(demand)) = serving.poll_subscription_changed(waiter) {
			(self.priority, self.asks) =
				demand.map_or((0, Vec::new()), |demand| (demand.policy().priority, demand.asks));
		}
		let asks = &self.asks;
		// Sorted, as the demand counts them by time: a copy's readers can wait on thousands.
		let asked = |time: &u64| asks.binary_search(time).is_ok();
		let before = self.placed.len();
		self.doubts.retain(|time| asked(&time));
		let answers = (self.probes.iter()).map(|(&time, probe)| (time, probe.start()));
		let placed = self.placed.iter().map(|(&time, &start)| (time, start));
		self.doubts.watch(serving, answers.chain(placed));
		// One whose answer names a group the publisher skipped since is asked again.
		let again: Vec<_> = (self.placed.iter())
			.filter(|&(&time, &start)| self.doubts.withdraw(serving, time, start, self.asked[&time]))
			.map(|(&time, _)| time)
			.collect();
		for time in again {
			self.placed.remove(&time);
			if let Some(mut probe) = self.probes.remove(&time) {
				probe.end(crate::StreamError::Cancel);
			}
		}
		// A time nobody waits on any more is owed nothing.
		self.placed.retain(|time, _| asked(time));
		let mut moved = self.doubts.retracted(serving) || self.placed.len() != before;
		// Its readers placed or gone, a probe stays only while its group is still arriving to
		// someone reading the copy, which ending it would cut.
		self.probes.retain(|time, probe| {
			let keep = asked(time) || (read && probe.reading());
			if !keep {
				probe.end(crate::StreamError::Cancel);
			}
			keep
		});
		self.asked
			.retain(|time, _| self.probes.contains_key(time) || self.placed.contains_key(time));
		// Counted by what upstream said, not by `placed`, which forgets a time once its readers
		// move on: a probe still delivering its group takes no slot.
		let mut unplaced = self
			.probes
			.values()
			.filter(|probe| probe.poll_landed(waiter).is_pending())
			.count();
		let mut queued = false;
		let (behind, ahead) = asks.split_at(asks.partition_point(|&time| time < self.next_probe));
		for &time in ahead.iter().chain(behind) {
			if self.placed.contains_key(&time) || self.probes.contains_key(&time) {
				continue;
			}
			// `u64::MAX` is reserved past the last valid group key.
			let Some(next) = time.checked_add(1) else {
				serving.refuse_time(time, Error::BoundsExceeded(crate::coding::BoundsExceeded));
				continue;
			};
			if unplaced >= MAX_UNPLACED_PROBES {
				queued = true;
				continue;
			}
			unplaced += 1;
			self.next_probe = next;
			self.asked.insert(time, serving.drops_revision());
			self.probes
				.insert(time, Recovery::probe(serve, serving, time, self.priority));
		}
		let mut done = Vec::new();
		let mut again = false;
		for (&time, probe) in &mut self.probes {
			let refused = match probe.poll(waiter) {
				Poll::Ready(refused) => Some(refused?),
				Poll::Pending => None,
			};
			if asked(&time) && !self.placed.contains_key(&time) {
				// Whether or not its group ever lands.
				if (self.doubts).withdraw(serving, time, probe.start(), self.asked[&time]) {
					probe.end(crate::StreamError::Cancel);
					done.push(time);
					again = true;
					continue;
				}
				match (probe.poll_landed(waiter), &refused) {
					(Poll::Ready(start), _) => {
						self.placed.insert(time, start);
						moved = true;
					}
					// Its readers stop asking, so the time is asked again only for a later one.
					(Poll::Pending, Some(refused)) => {
						let err = refused
							.get(&time)
							.map_or(Error::Stream(crate::StreamError::NotFound), Refusal::error);
						tracing::debug!(track = %serve.name, time, %err, "time probe failed");
						serving.refuse_time(time, err);
					}
					(Poll::Pending, None) => {}
				}
			}
			if refused.is_some() {
				done.push(time);
			}
		}
		for time in done {
			self.probes.remove(&time);
		}
		// Replacing what the subscription last reported, whose ranges are over.
		if moved {
			serving.time_starts(self.placed.iter().map(|(&time, &start)| (time, start)));
		}
		// Fill a freed slot on the next pass, so readers a landed group just placed can stop
		// asking first. Counting them last also waits on each unplaced probe's group to land,
		// which nothing else wakes this for: the cache takes the group before the probe's tail
		// records it.
		let unplaced = self
			.probes
			.values()
			.filter(|probe| probe.poll_landed(waiter).is_pending())
			.count();
		if again || (queued && unplaced < MAX_UNPLACED_PROBES) {
			waiter.waker().wake_by_ref();
		}
		Ok(())
	}

	/// Whole-group fills go on one-shot bounded SUBSCRIBEs (`RangeFills`). On lite-07, frame
	/// slices / flights go on `SubFillRun`. Older wires replay slices as whole groups.
	fn take_fill(&mut self, serve: &TrackServe, fill: track::FillGroups) {
		let Some(serving) = &self.serving else {
			return;
		};
		if whole_groups(&fill) || (!serve.subscriber.version.has_ranges() && replayable(&fill)) {
			self.range_fills.push(fill);
		} else if serve.subscriber.version.has_ranges() {
			let info = FetchInfo::Known(serving.info().clone());
			self.fetches.push(FillServeRun::new(serve.clone(), fill, info));
		} else {
			fill.refuse(Error::Stream(crate::StreamError::NotSupported));
		}
	}

	/// Ready once nobody reads the copy and no fill is in flight, or the session closed.
	pub(super) fn poll(&mut self, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let Some(serving) = &self.serving else {
				return Poll::Ready(());
			};
			match self.dynamic.poll_requested_fill(waiter) {
				Poll::Ready(Ok(Some(fill))) => {
					self.take_fill(serve, fill);
					continue;
				}
				// Ended or aborted through another handle: nothing is left to serve.
				Poll::Ready(Ok(None) | Err(_)) => {
					self.serving = None;
					return Poll::Ready(());
				}
				Poll::Pending => {}
			}
			let _ = self.fetches.poll(waiter);
			let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
			// Recovery closes the session on a violation. Keep the copy until the
			// close below supplies its reason, even if a recovery failed locally.
			if let Err(err) = self.range_fills.poll(serve, serving, None, read, waiter) {
				tracing::debug!(%err,"finished track recovery ended");
			}
			if let Err(err) = self.probe(serve, read, waiter) {
				tracing::debug!(%err,"finished track probe ended");
			}
			if self.serving.is_none() {
				return Poll::Ready(());
			}
			// The groups it already holds stay readable, its clean end too once settled.
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				if let Some(serving) = self.serving.take() {
					serve.close_if_ending();
					let _ = serving.abort(Error::from_transport(err));
				}
				return Poll::Ready(());
			}
			if !self.fetches.is_empty() || !self.range_fills.is_empty() || !self.probes.is_empty() || read {
				return Poll::Pending;
			}
			// No linger: a new reader asks upstream afresh rather than reading this cache, which
			// no subscription keeps. A fetch made afterwards finds a cancelled copy, not a
			// dropped one.
			match self
				.serving
				.take()
				.expect("checked above")
				.abort_unwanted(Error::Stream(crate::StreamError::Cancel))
			{
				Ok(()) => {
					tracing::debug!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "finished track released");
					return Poll::Ready(());
				}
				Err(used) => self.serving = Some(used),
			}
		}
	}
}

#[cfg_attr(
	target_pointer_width = "32",
	expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")
)]
pub(super) enum TrackRunState {
	/// Lite05+ learns the track's immutable properties once, up front, via a
	/// TRACK stream. A SUBSCRIBE and any lite-07 fills go out alongside, rather
	/// than a round trip later: they need the info only to read what they receive.
	Info {
		request: Option<track::Request>,
		info: TrackInfoFetch,
		/// The SUBSCRIBE sent alongside, once anyone subscribes.
		pipelined: Option<Pipelined>,
		dynamic: track::Requests,
		fetches: kio::Tasks<FillServeRun>,
		/// Fills held until TRACK_INFO lands and the copy routes them: on lite-07, whole-group
		/// fills a pipelined SUBSCRIBE may absorb; before it, every fill, since an older wire
		/// asks them only on subscriptions of their own.
		pending_fills: Vec<track::FillGroups>,
		known: crate::util::Learning<track::Info>,
		/// Holds the session busy while the request waits on its TRACK_INFO.
		_working: crate::session::Working,
	},
	Serve(ServeLoop),
	/// Lite-05/06: the publisher finished the track, whose subscription keeps its stream until
	/// the datagram ends apply, see [`Subscriber::end_datagrams`].
	Ending {
		applied: kio::Consumer<()>,
		active: SubStream,
	},
	/// Preserve the completion FIN until the publisher acknowledges it. Lite-07 also reads
	/// on to the publisher's FIN in reply, so dropping our receive half never refuses it.
	Finish {
		/// `None` once the publisher acknowledged our FIN.
		closing: Option<crate::coding::Closing<crate::transport::boxed::SendStream, Version>>,
		reader: Option<Reader<crate::transport::boxed::RecvStream, Version>>,
		/// The subscription keeps the session busy until then.
		_working: crate::session::Working,
	},
	Done,
}

#[cfg(test)]
impl TrackServeRun {
	/// A track whose TRACK_INFO already answered, now in its serve loop.
	pub(super) fn test(serve: TrackServe, serving: ServeLoop) -> Self {
		let gate = serve.gate();
		Self {
			serve,
			state: TrackRunState::Serve(serving),
			gate,
			datagrams: None,
			finished: None,
		}
	}
}

impl TrackServeRun {
	pub(super) fn new(serve: TrackServe, request: track::Request) -> Self {
		let state = if serve.subscriber.version.has_track_stream() {
			TrackRunState::Info {
				// Registered before accepting: `accept` releases the request's own fetch gate,
				// and a cache-miss fetch queued in the gap would be drained as NotFound.
				dynamic: fill_handler(&serve, &request),
				request: Some(request),
				info: TrackInfoFetch::new(&serve),
				pipelined: None,
				fetches: kio::Tasks::new(),
				pending_fills: Vec::new(),
				known: crate::util::Learning::new(),
				_working: serve.subscriber.session.work().start(),
			}
		} else {
			// Older wires declare no publisher max age, and no timeline: their frames
			// arrive untimed.
			let info = track::Info::default().with_timescale(None).with_max_age(None);
			TrackRunState::Serve(ServeLoop::new(&serve, request, info))
		};
		let gate = serve.gate();
		Self {
			serve,
			state,
			gate,
			datagrams: None,
			finished: None,
		}
	}

	/// End the track with `err` through `abort` and cancel its upstream subscription and fetches,
	/// leaving the rest of the session alone. A subscription that only waits for its FIN to be
	/// acknowledged keeps waiting: `true` once nothing is left to drive.
	fn stop(&mut self, err: Error, abort: fn(track::Producer, Error) -> Result<(), Error>) -> bool {
		// Aborted before its fills drop, which would name what they still owe lost.
		if let Some(mut finished) = self.finished.take()
			&& let Some(serving) = finished.serving.take()
		{
			let _ = abort(serving, err.clone());
		}
		if self.is_ended() {
			return false;
		}
		if let Some(datagrams) = &mut self.datagrams {
			datagrams.end(Err(err.clone()));
		}
		match std::mem::replace(&mut self.state, TrackRunState::Done) {
			TrackRunState::Info {
				request,
				pipelined,
				pending_fills,
				known,
				..
			} => {
				// Each fetch sent alongside resets itself as it drops, seeing the denial.
				known.resolve(Err(err.clone()));
				for fill in pending_fills {
					fill.refuse(err.clone());
				}
				if let Some(request) = request {
					request.reject(err.clone());
				}
				// Reset like a live one.
				if let Some(pipelined) = pipelined {
					pipelined.abort(&self.serve, &err);
				}
			}
			TrackRunState::Serve(serve_loop) => {
				let _ = abort(serve_loop.serving, err.clone());
				// Reset rather than finish, so the publisher reads why instead of a routine
				// unsubscribe. A SUBSCRIBE still opening is on the wire too.
				if let Sub::Active(mut active) = serve_loop.sub {
					self.serve.subscriber.remove_subscribe(active.id);
					active.stream.abort_writer(&err);
				}
				if let ServeMode::Establish(establish) = serve_loop.mode {
					establish.abort(&err);
				}
				// Each fetch in flight resets itself as it drops, seeing the same denial.
			}
			TrackRunState::Ending { .. } | TrackRunState::Finish { .. } | TrackRunState::Done => {}
		}
		true
	}

	/// Whether the subscription ended, and only its FIN is left to be acknowledged.
	fn is_ended(&self) -> bool {
		matches!(self.state, TrackRunState::Ending { .. } | TrackRunState::Finish { .. })
	}
}

impl TrackServeRun {
	/// Finish our side of the subscription, `true` once it waits for the publisher to read it.
	fn finish_sub(&mut self, mut active: SubStream, finished: bool) -> bool {
		let version = self.serve.subscriber.version;
		// On lite-07, a clean FIN means "deliver what was requested and close when done", so
		// ending an unfinished subscription must abort it rather than FIN it.
		if !finished && version.keeps_subscribe_open() {
			active.stream.abort_writer(&Error::Stream(crate::StreamError::Cancel));
			active.stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
			return false;
		}
		let Some(writer) = active.stream.writer.take() else {
			return false;
		};
		// A FIN would cut short an update still waiting on credit, so that resets the stream instead.
		let Ok(closing) = writer.closing() else {
			return false;
		};
		if !finished || !version.waits_for_subscriber_fin() {
			return false;
		}
		self.state = TrackRunState::Finish {
			closing: Some(closing),
			reader: version.keeps_subscribe_open().then_some(active.stream.reader),
			_working: active._working,
		};
		true
	}

	/// Nobody wants the track anymore (the origin failed over, the reader left): stop
	/// waiting on a token or a peer that may never answer, which would otherwise hold
	/// this task, its TRACK stream, and the track for good. Dropping the fetch resets the
	/// stream. Ready once the request is released.
	fn poll_unwanted(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let TrackRunState::Info { request, .. } = &self.state else {
				return Poll::Pending;
			};
			let pending = request.as_ref().expect("request pending");
			ready!(crate::util::poll_unwanted(&mut pending.demand(), waiter));
			if pending.reject_unwanted(Error::Stream(crate::StreamError::Cancel)) {
				if let TrackRunState::Info { pipelined, known, .. } =
					std::mem::replace(&mut self.state, TrackRunState::Done)
				{
					known.resolve(Err(Error::Stream(crate::StreamError::Cancel)));
					if let Some(pipelined) = pipelined {
						pipelined.abort(&self.serve, &Error::Stream(crate::StreamError::Cancel));
					}
				}
				return Poll::Ready(());
			}
			// Demand returned in the gap and won inside `reject_unwanted`: poll again so the
			// unused wait is armed for when it leaves.
		}
	}
}

impl kio::Task for TrackServeRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Nothing is wrong with the route, so it is asked again, as `lost_proof` leaves it. A fill
		// on its way may owe a reader groups below an end that settled, so none ends cleanly.
		if (self.serve.share)
			.take_if(|share| share.poll_cut(waiter).is_ready())
			.is_some()
		{
			tracing::warn!(broadcast = %self.serve.subscriber.log_path(&self.serve.path), track = %self.serve.name, "subscription holds too many runs to prove");
			if self.stop(Error::Stream(crate::StreamError::Cancel), track::Producer::cut) {
				return Poll::Ready(());
			}
		}
		let run = self.poll_run(waiter);
		if let Some(finished) = &mut self.finished
			&& finished.poll(&self.serve, waiter).is_ready()
		{
			self.finished = None;
		}
		match self.finished {
			Some(_) => Poll::Pending,
			None => run,
		}
	}
}

impl TrackServeRun {
	fn poll_run(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		// Checked before the auth wait too, so an abandoned request never parks on a token.
		if self.poll_unwanted(waiter).is_ready() {
			return Poll::Ready(());
		}
		ready!(self.gate.poll_ready(waiter));
		// A finished track only waits for its FIN to be acknowledged: only its finished copy,
		// still serving fetches, is left to revoke. Nothing is on a closed session, whose grants
		// end with it: the session's end decides how its tracks end.
		if (!self.is_ended() || self.finished.is_some())
			&& self.gate.poll_denied(waiter).is_ready()
			&& self.serve.subscriber.session.poll_ending(waiter).is_pending()
		{
			tracing::info!(broadcast = %self.serve.subscriber.log_path(&self.serve.path), track = %self.serve.name, "subscription no longer authorized");
			if self.stop(Error::Stream(crate::StreamError::Unauthorized), track::Producer::abort) {
				return Poll::Ready(());
			}
		}
		loop {
			match &mut self.state {
				TrackRunState::Info {
					request,
					info,
					pipelined,
					dynamic,
					fetches,
					pending_fills,
					known,
					..
				} => {
					// Abandonment was checked at the top of this poll, arming its wait.
					let pending = request.as_mut().expect("request pending");
					// Demand that arrives before the info goes upstream with it, the TRACK
					// first. One that needs the info to say what it asks for waits for it.
					let mut started = Ok(());
					if pipelined.is_none()
						&& let Poll::Ready(Some(pref)) = pending.poll_subscription_changed(waiter)
					{
						started = self
							.serve
							.pipeline(pref, &pending.consume())
							.map(|subscribing| *pipelined = subscribing);
					}
					// A lite-07 fill needs nothing from TRACK_INFO to go out, only to read its answer.
					// It holds whole-group multi-group fills (so they go out as one bounded
					// SUBSCRIBE via RangeFills once TRACK_INFO lands) and single whole-group fills
					// when a pipelined SUBSCRIBE is already opening (so they deduplicate onto it).
					// An older wire's fills wait for the copy, which routes each.
					while let Poll::Ready(Ok(Some(fill))) = dynamic.poll_requested_fill(waiter) {
						let ranged = self.serve.subscriber.version.has_ranges();
						if !ranged || (whole_groups(&fill) && (spans_groups(&fill) || pipelined.is_some())) {
							pending_fills.push(fill);
						} else {
							fetches.push(FillServeRun::new(self.serve.clone(), fill, known.later()));
						}
					}
					pending_fills.retain_mut(|fill| fill.poll_withdrawn(waiter).is_pending());
					// TRACK opens first: its SUBSCRIBE and any fetch that needs its answer wait
					// behind it in line for credit.
					let subscribed = pipelined
						.as_ref()
						.is_some_and(|subscribing| matches!(subscribing.state, PipelinedState::Open(_)));
					let fetched = info.poll_fetch(&self.serve, subscribed, waiter);
					let failed = Pipelined::poll(pipelined, &self.serve, waiter);
					let res = match (started, failed, fetched) {
						(Err(err), _, _) | (_, Poll::Ready(err), _) => Err(err.into()),
						(_, _, Poll::Ready(res)) => res,
						(_, _, Poll::Pending) => {
							let _ = fetches.poll(waiter);
							return Poll::Pending;
						}
					};
					let TrackRunState::Info {
						request,
						pipelined,
						dynamic,
						fetches,
						pending_fills,
						known,
						..
					} = std::mem::replace(&mut self.state, TrackRunState::Done)
					else {
						unreachable!()
					};
					let request = request.expect("request pending");
					match res {
						Ok((info, held)) => {
							// Before the accept, so a relay serving the track on sees it.
							self.datagrams = SharedDatagrams::new(&self.serve, &info);
							let mut serve_loop = ServeLoop::adopt(&self.serve, request, info.clone(), dynamic, fetches);
							serve_loop.held = Some(held);
							if let Some(pipelined) = pipelined {
								serve_loop.adopt_pipelined(&self.serve, pipelined);
							}
							for fill in pending_fills {
								serve_loop.take_fill(&self.serve, fill);
							}
							// Only once accepted: a fetch answered now caches into the accepted copy.
							known.resolve(Ok(info));
							self.state = TrackRunState::Serve(serve_loop);
						}
						Err(refusal) => {
							let err = refusal.error().clone();
							let broadcast = self.serve.subscriber.log_path(&self.serve.path);
							tracing::debug!(%broadcast, track = %self.serve.name, %err, "track info failed");
							// The fetches sent alongside fail with it, resetting their streams.
							known.resolve(Err(err.clone()));
							for fill in pending_fills {
								fill.refuse(err.clone());
							}
							drop(fetches);
							// Rejecting the request lets the origin retry (bounded) on
							// another source; waiting subscribers stall rather than error
							// meanwhile. The SUBSCRIBE sent alongside ends with it.
							if let Some(pipelined) = pipelined {
								pipelined.abort(&self.serve, &err);
							}
							self.serve.close_if_ending();
							request.refuse(refusal);
							return Poll::Ready(());
						}
					}
				}
				TrackRunState::Serve(serve_loop) => {
					let polled = serve_loop.poll(&self.serve, waiter);
					if serve_loop.ended
						&& let Some(datagrams) = &mut self.datagrams
					{
						datagrams.end(Ok(()));
					}
					let teardown = ready!(polled);
					let finished = matches!(teardown, ServeEnd::Finished);
					let TrackRunState::Serve(mut serve_loop) = std::mem::replace(&mut self.state, TrackRunState::Done)
					else {
						unreachable!()
					};

					match teardown {
						ServeEnd::Idle => match serve_loop
							.serving
							.abort_unwanted(Error::Stream(crate::StreamError::Cancel))
						{
							Ok(()) => {
								tracing::debug!(broadcast = %self.serve.subscriber.log_path(&self.serve.path), track = %self.serve.name, "track released (idle)");
							}
							Err(used) => {
								serve_loop.serving = used;
								self.state = TrackRunState::Serve(serve_loop);
								continue;
							}
						},
						ServeEnd::Finished => {
							serve_loop.declare_inclusive(&self.serve);
							// Lite-07 declared the end already, which this leaves as it is.
							let _ = serve_loop.serving.finish_shared();
							// Before lite-05: nothing but the live subscription fills a group.
							if self.serve.subscriber.version.has_track_stream() {
								// The time starts readers waited on already, which the live loop saw.
								let (priority, asks) = (serve_loop.serving.subscription())
									.map_or((0, Vec::new()), |demand| (demand.policy().priority, demand.asks));
								self.finished = Some(Box::new(FinishedServe {
									serving: Some(serve_loop.serving),
									asks,
									priority,
									probes: Default::default(),
									next_probe: 0,
									placed: Default::default(),
									asked: Default::default(),
									doubts: Default::default(),
									demand: serve_loop.demand,
									dynamic: serve_loop.dynamic,
									fetches: serve_loop.fetches,
									range_fills: serve_loop.range_fills.finish_feed(),
									closed: serve_loop.closed,
								}));
							}
							if let Some(datagrams) = &mut self.datagrams {
								datagrams.end(Ok(()));
							}
						}
						ServeEnd::GiveBack(err) => {
							if let Some(datagrams) = &mut self.datagrams {
								datagrams.end(Err(err.clone()));
							}
							self.serve.close_if_ending();
							let _ = serve_loop.serving.abort(err);
						}
					}
					// Nobody reads the stream track: a datagram reader left behind asks again.
					if let Some(datagrams) = &mut self.datagrams {
						datagrams.end(Err(Error::Stream(crate::StreamError::Cancel)));
					}

					if let ServeMode::Establish(establish) = serve_loop.mode {
						establish.abort(&Error::Stream(crate::StreamError::Cancel));
					}

					if let Sub::Active(active) = serve_loop.sub {
						let applied = match finished {
							true => self.serve.subscriber.finish_subscribe(active.id),
							false => {
								self.serve.subscriber.remove_subscribe(active.id);
								None
							}
						};
						// The subscription carries its name's datagrams, which end with it.
						if let Some(applied) = applied {
							self.state = TrackRunState::Ending { applied, active };
							continue;
						}
						if self.finish_sub(active, finished) {
							continue;
						}
					}

					return Poll::Ready(());
				}
				TrackRunState::Ending { applied, .. } => {
					ready!(applied.poll_closed(waiter));
					let TrackRunState::Ending { active, .. } = std::mem::replace(&mut self.state, TrackRunState::Done)
					else {
						unreachable!()
					};
					if self.finish_sub(active, true) {
						continue;
					}
					return Poll::Ready(());
				}
				TrackRunState::Finish { closing, reader, .. } => {
					// Responses after the tail settled change nothing: read past them, yielding
					// to the session's other tasks while a peer streams them.
					let mut budget = kio::coop::Budget::new(32);
					while let Some(stream) = reader
						&& let Poll::Ready(res) = stream.poll_recv::<lite::SubscribeResponse>(waiter)
					{
						match res {
							Recv::Message(_) => {}
							// The publisher's FIN in reply, or a reset: the stream is done.
							Recv::Ended | Recv::Reset(..) | Recv::Truncated(_) => {
								*reader = None;
								break;
							}
							// Malformed bytes are a protocol violation here as on any Subscribe
							// Stream, which closes the session; a reset or a FIN inside a message
							// is not.
							Recv::Malformed(err) => {
								protocol_violation(&self.serve.subscriber.session, err);
								*reader = None;
								break;
							}
						}
						ready!(budget.poll_yield(waiter));
					}
					if let Some(stream) = closing
						&& stream.poll(waiter).is_ready()
					{
						*closing = None;
					}
					if closing.is_some() || reader.is_some() {
						return Poll::Pending;
					}
					self.state = TrackRunState::Done;
				}
				TrackRunState::Done => return Poll::Ready(()),
			}
		}
	}
}

impl Drop for TrackServeRun {
	fn drop(&mut self) {
		// The last unsubscribe removes the map entry before the copy's last reader
		// leaves. End that copy too, after SubscriptionCleanup has settled active tails.
		let copy = match &self.state {
			TrackRunState::Serve(run) => Some(&run.serving),
			_ => self.finished.as_ref().and_then(|run| run.serving.as_ref()),
		};
		if let Some(copy) = copy {
			let end = self.serve.subscriber.ended.lock().clone();
			if let Some(err) = end {
				let _ = copy.clone().abort(err);
			}
			return;
		}
		// Still waiting on TRACK_INFO: the request has no copy for the driver's abort to
		// end. Reject with the session's error.
		let TrackRunState::Info {
			request,
			pipelined,
			known,
			..
		} = &mut self.state
		else {
			return;
		};
		let Some(request) = request.take() else {
			return;
		};
		let err = self.serve.subscriber.end_reason();
		known.resolve(Err(err.clone()));
		if let Some(pipelined) = pipelined.take() {
			pipelined.abort(&self.serve, &err);
		}
		self.serve.close_if_ending();
		request.reject(err);
	}
}

/// Opens a TRACK stream, reads the single TRACK_INFO, and maps it to the
/// model's [`track::Info`], handing back the stream to hold. Lite05+ only. Bails if the
/// session dies meanwhile.
pub(super) struct TrackInfoFetch {
	/// Its place in line for the peer's stream credit while its stream opens.
	open: crate::transport::open::Open,
	validity: crate::model::broadcast::RequestValidity,
	session: Transport,
	// A dedicated close-watch handle for the read.
	closed: Transport,
	state: TrackInfoState,
}

#[kio::machine(self.state: TrackInfoState)]
impl TrackInfoFetch {
	pub(super) fn new(serve: &TrackServe) -> Self {
		let session = serve.subscriber.session.clone();
		Self {
			open: Default::default(),
			validity: serve.validity.start(),
			closed: session.clone(),
			session,
			state: TrackInfoState::Start,
		}
	}

	pub(super) fn poll_fetch(
		&mut self,
		serve: &TrackServe,
		subscribed: bool,
		waiter: &kio::Waiter,
	) -> Poll<Result<(track::Info, HeldTrack), track::Refusal>> {
		#[every_poll]
		if subscribed && matches!(self.state, TrackInfoState::Read(..) | TrackInfoState::Properties(..)) {
			// The request is on the wire: withdrawal leaves it to its answer, just like
			// the SUBSCRIBE sent alongside it. A replacement still invalidates that answer.
			self.validity.check_unanswered(waiter)?;
		} else {
			self.validity.check(waiter)?;
			if withdrawn(serve, waiter) {
				return Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable).into()));
			}
		}

		let mut stream: Stream<Transport, Version> =
			wait!(Open => Stream::poll_open(&self.session, &mut self.open, serve.subscriber.version, waiter))?
				.with_stats(serve.subscriber.origin.stats());
		stream.writer.buffer(&lite::ControlType::Track)?;
		stream.writer.buffer(&lite::Track {
			identity: serve.identity.clone(),
			node: serve.node,
			broadcast: serve.path.clone(),
			track: serve.name.as_str().into(),
		})?;
		wait!(Send => stream.writer.poll_flush(waiter))?;

		let (ietf, info) = wait!(Read => {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err).into()));
			}
			match serve.subscriber.peer_setup.poll_ietf(waiter) {
				Poll::Ready(ietf) => stream.reader.poll_recv::<lite::TrackInfo>(waiter).map(|msg| msg.required(&serve.subscriber.session).map_err(track::Refusal::from)).map_ok(|info| (ietf, info)),
				Poll::Pending => Poll::Pending,
			}
		})?;

		// Publisher Max Age rides on the wire, so the local freshness
		// bound matches what the upstream advertises (relays re-serve with
		// the same bound). `broadcast` is left at its default here;
		// `track::Request::accept` stamps the track's real broadcast.
		let mut info: track::Info = track::Info::from(info);
		if !ietf {
			return Poll::Ready(Ok((info, HeldTrack::new(stream))));
		}

		// Reading the TRACK_PROPERTIES the `ietf` extension sends after TRACK_INFO.
		let properties = wait!(Properties => {
			if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
				return Poll::Ready(Err(Error::from_transport(err).into()));
			}
			stream.reader.poll_recv::<lite::ietf::TrackProperties>(waiter).map(|msg| msg.required(&serve.subscriber.session))
		})?;
		// Refused as moq-transport ingress refuses it.
		if let Some(refusal) = properties.0.as_ref().and_then(|properties| properties.refused(&info)) {
			return Poll::Ready(Err(Error::from(refusal).into()));
		}
		info.properties = properties.0;
		Poll::Ready(Ok((info, HeldTrack::new(stream))))
	}
}

/// Ready once no group stream that beat `sub`'s accept still waits to be read: they arrived
/// before whatever ends the subscription, so they are delivered first.
pub(super) fn poll_unparked(sub: &Sub, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<()> {
	let Sub::Active(active) = sub else {
		return Poll::Ready(());
	};
	match serve.subscriber.subscribes.lock().get(&active.id) {
		Some(TrackEntry {
			parked: Some(parked), ..
		}) => parked.poll_closed(waiter),
		_ => Poll::Ready(()),
	}
}

/// Whether the advertisement that minted `serve`'s source was withdrawn.
pub(super) fn withdrawn(serve: &TrackServe, waiter: &kio::Waiter) -> bool {
	serve
		.route
		.as_ref()
		.is_some_and(|route| route.poll_closed(waiter).is_ready())
}

/// An answered TRACK stream, kept open as interest in the track: the publisher holds the
/// track for us until we FIN it, which dropping this does. Held until the SUBSCRIBE that
/// follows has its first response, or until nobody wants this copy, so demand never
/// lapses between the two streams at any hop.
pub(super) struct HeldTrack(
	/// Taken by the drop.
	Option<Stream<Transport, Version>>,
);

impl HeldTrack {
	pub(super) fn new(stream: Stream<Transport, Version>) -> Self {
		Self(Some(stream))
	}
}

impl Drop for HeldTrack {
	fn drop(&mut self) {
		if let Some(stream) = self.0.take() {
			let _ = stream.writer.closing();
		}
	}
}

/// The serve loop proper: owns this session's copy of the track (pumped into
/// the origin's logical track), driving the single upstream subscription
/// (opened lazily on the first downstream subscriber, canceled when the last
/// one leaves) concurrently with any number of one-shot fetches.
pub(super) struct ServeLoop {
	/// This session's copy, accepted with the resolved info. The origin pumps
	/// it into the logical track; demand from the logical subscribers arrives
	/// through the producer's aggregate (including the resume floor after a source
	/// change).
	pub(super) serving: track::Producer,
	/// Follows `serving`'s largest, to announce a wanted group once one lands below it.
	edge: track::Consumer,
	largest: Option<u64>,
	/// Watches `serving`'s subscribers, to release the copy once nobody reads it.
	pub(super) demand: track::Demand,
	/// Serve on-demand fetches of uncached groups from this session.
	pub(super) dynamic: track::Requests,
	pub(super) sub: Sub,
	pub(super) fetches: kio::Tasks<FillServeRun>,
	/// Fetches a pre-lite-05 upstream has no FETCH for, held for the live feed.
	feed_fetches: FeedFetches,
	/// Fills a lite-07 upstream serves through the subscription.
	pub(super) range_fills: RangeFills,
	// A dedicated close-watch handle for the session-died arm.
	pub(super) closed: Transport,
	// SUBSCRIBE_UPDATE only exists on Lite03+, so older peers can't carry a
	// preference change to an established subscription.
	supports_update: bool,
	pub(super) mode: ServeMode,
	/// Armed while nobody holds the copy: it stays, cache and all, for a returning
	/// reader until this fires.
	pub(super) linger: crate::clock::Deadline,
	/// The TRACK stream that answered, until a SUBSCRIBE has a response or nobody holds
	/// the copy.
	pub(super) held: Option<HeldTrack>,
	/// A demand or fill change that arrived while an update was still flushing, applied once
	/// that one is on the wire.
	pub(super) deferred: bool,
	/// A yield cut a burst of verdicts short: the fills wait for the rest of it, which settles
	/// them together, rather than each verdict costing an update and a recovery of its own.
	burst: bool,
	/// History groups the subscription is still delivering to their own readers when
	/// nothing asks for it any more: its cancel waits until each is final or owed to no
	/// reader, since it would cut them mid-stream.
	draining: Vec<group::Handle>,
	/// Lite-07: a cancel or a lowered cap waits for the subscription continuing this one to be
	/// answered.
	handing: bool,
	/// What [`ServeLoop::poll`] last passed to [`track::Producer::set_fed_beside`].
	last_fed: FedState,
	/// The publisher ended the track, though the copy outlives the range its feed settled: the
	/// name's datagrams end, since none follows a SUBSCRIBE_END.
	ended: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FedState {
	Unset,
	None,
	All,
	Active,
}

pub(super) enum ServeMode {
	/// Selecting the next event.
	Select,
	/// Driving an upstream SUBSCRIBE open. The demand arms wait meanwhile.
	/// Keep setup off the live track's task slot while it waits in Select.
	Establish(Box<Establish>),
	/// The publisher FINned once the track ended, as before lite-07, but QUIC does not order
	/// streams: keep the subscription routable until every owed group is accounted for. The
	/// grace bounds an unaccounted key. Lite-07 keeps serving
	/// instead, settling its tail in [`SubStream::finishing`].
	Tail {
		settle: Settle,
		/// The demand's end when the tail started, which bounds the groups owed.
		requested_end: Option<u64>,
	},
	/// The upstream subscription failed with `err`. Every group stream whose header arrived
	/// before it, parked on the accept or not, is read to its end first, as a group ends on
	/// its own stream's FIN or reset: then the track is given back.
	Failed {
		err: Error,
		/// The subscription's tail, whose readers say which streams are still being read.
		tail: kio::Consumer<Tail>,
	},
}

/// Fills nothing on the wire asks of the upstream (any fill before lite-05, and part of a
/// group on lite-05/06), held while the live subscription may still deliver their groups. A group the feed delivers lands in the cache, where the fill
/// answers it.
///
/// A fill waits on one group at a time, the next it still owes. Each verdict on that group
/// also settles, by run, every group of the fill the feed gave up on, so a fill a peer
/// made wide costs what the cache and ledger hold rather than its width.
///
/// There is at most one held entry per model fill, shared by its readers. Network readers
/// own request streams (bounded by their downstream transport's credit); local readers
/// own their demand. The last reader leaving wakes `poll` to release the fill, so holding
/// it adds state proportional to existing demand, not another allowance on this upstream.
pub(super) struct FeedFetches {
	/// Each fill, by the group it waits on. Fills from different frames of one group, as
	/// readers at different positions in it ask, wait on that group together.
	pub(super) held: BTreeMap<u64, Vec<HeldFetch>>,
	pub(super) ready: kio::Shared<BTreeSet<u64>>,
	arrivals: Option<track::Arrivals>,
	/// Only gaps containing a held group arm the earliest fold.
	pub(super) fold: crate::clock::Deadline,
	#[cfg(test)]
	pub(super) polled: usize,
}

pub(super) struct HeldFetch {
	fill: track::FillGroups,
	waiter: kio::Waiter,
	/// Not judged yet: what the feed already gave up on is settled at once.
	fresh: bool,
}

pub(super) struct FetchWake {
	pub(super) key: u64,
	pub(super) ready: kio::Shared<BTreeSet<u64>>,
}

impl std::task::Wake for FetchWake {
	fn wake(self: Arc<Self>) {
		self.wake_by_ref();
	}
	fn wake_by_ref(self: &Arc<Self>) {
		self.ready.lock().insert(self.key);
	}
}

impl FeedFetches {
	pub(super) fn new(clock: &crate::clock::Deadlines) -> Self {
		Self {
			held: Default::default(),
			ready: Default::default(),
			arrivals: None,
			fold: crate::clock::Deadline::new(clock),
			#[cfg(test)]
			polled: 0,
		}
	}

	/// Hold `fill` for the live feed.
	pub(super) fn push(&mut self, fill: track::FillGroups, feed: &track::Consumer) {
		let Some(arrivals) = feed.arrivals() else {
			fill.drop_groups(fill.start().group..fill.end());
			return;
		};
		if let Some(previous) = &self.arrivals {
			assert!(previous.same_channel(&arrivals), "held fetches belong to one track");
		} else {
			self.arrivals = Some(arrivals);
		}
		self.hold(fill, true);
	}

	/// Before lite-07 the subscription gave up `groups` as stale without the track recording
	/// it, as a whole-group fill's recovery answers them: each fill waiting on the feed for
	/// one of them, a flight that recovery does not serve, moves past it with Old.
	fn give_up_stale(&mut self, groups: &rangemap::RangeSet<u64>) {
		let keys: Vec<u64> = groups
			.iter()
			.flat_map(|run| self.held.range(run.clone()).map(|(key, _)| *key))
			.collect();
		for key in keys {
			for held in self.held.remove(&key).into_iter().flatten() {
				if held.fill.wanted() == Some(key) {
					held.fill.group(key).reject(Error::Stream(crate::StreamError::Old));
				}
				self.hold(held.fill, false);
			}
		}
	}

	/// Wait on the next group `fill` still owes, if any.
	fn hold(&mut self, fill: track::FillGroups, fresh: bool) {
		let Some(key) = fill.wanted() else {
			return;
		};
		let waiter = kio::Waiter::new(std::task::Waker::from(Arc::new(FetchWake {
			key,
			ready: self.ready.clone(),
		})));
		self.held
			.entry(key)
			.or_default()
			.push(HeldFetch { fill, waiter, fresh });
		self.ready.lock().insert(key);
	}

	pub(super) fn poll(&mut self, sub: &Sub, now: crate::clock::Instant, waiter: &kio::Waiter) {
		let Sub::Active(_) = sub else {
			for held in std::mem::take(&mut self.held).into_values().flatten() {
				held.fill.drop_groups(held.fill.start().group..held.fill.end());
			}
			let mut ready = self.ready.lock();
			if !ready.is_empty() {
				ready.clear();
			}
			drop(ready);
			self.arrivals = None;
			self.fold.set(None);
			return;
		};
		let Some(arrivals) = &self.arrivals else {
			return;
		};
		// One shared read arms the batch for new gaps, without copying the ledger or
		// re-polling held groups whose verdict did not change.
		let arrivals = arrivals.poll(waiter);
		if arrivals.is_closed() {
			self.ready.lock().extend(self.held.keys().copied());
		}
		for (gap, at) in arrivals.folds() {
			if at <= now {
				let mut groups = self.held.range(gap).map(|(key, _)| *key);
				if let Some(first) = groups.next() {
					let mut ready = self.ready.lock();
					ready.insert(first);
					ready.extend(groups);
				}
			}
		}
		// Drained until seen empty, which alone registers `waiter`: a key readied after a take, as a
		// fill's waker fires on another thread, is taken here or wakes it.
		let mut ready = BTreeSet::new();
		while let Poll::Ready(mut more) = self.ready.poll(waiter, |ready| match ready.is_empty() {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}) {
			ready.append(&mut more);
		}
		let mut unused = Vec::new();
		let mut settled = Vec::new();
		for key in ready {
			let Some(group) = self.held.remove(&key) else {
				continue;
			};
			let mut waiting = Vec::new();
			for mut held in group {
				#[cfg(test)]
				{
					self.polled += 1;
				}
				if held.fill.poll_withdrawn(&held.waiter).is_ready() {
					unused.push(held.fill);
					continue;
				}
				let verdict = arrivals.poll_group(key, now, &held.waiter);
				if verdict.is_pending() && !held.fresh {
					waiting.push(held);
					continue;
				}
				let gone = arrivals.given_up(held.fill.start().group..held.fill.end(), now);
				if verdict.is_pending() && gone.is_empty() {
					held.fresh = false;
					waiting.push(held);
					continue;
				}
				// Never coming is a miss; a group given up keeps the error it was given up with.
				let decided = match verdict {
					Poll::Ready(res) => Some((key, res.err().unwrap_or(Error::Stream(crate::StreamError::NotFound)))),
					Poll::Pending => None,
				};
				settled.push((held.fill, decided, gone));
			}
			if !waiting.is_empty() {
				self.held.insert(key, waiting);
			}
		}
		let fold = arrivals
			.folds()
			.filter_map(|(gap, at)| self.held.range(gap).next().map(|_| at))
			.min();
		// Fills own track producers: answering or releasing one takes the track lock too.
		drop(arrivals);
		drop(unused);
		for (fill, decided, gone) in settled {
			// The group waited on is settled, so the fill moves past it: one landed without
			// the frames the fill starts from is no answer, and the cache serves what it has.
			// Answered before the bulk give-up, which knows no reason, so a drop's own error
			// reaches the fetch.
			if let Some((key, err)) = decided
				&& fill.wanted() == Some(key)
			{
				fill.group(key).reject(err);
			}
			for groups in gone.iter() {
				fill.drop_groups(groups.clone());
			}
			// Waits on the next group it owes, judged on the poll its readiness wakes.
			self.hold(fill, false);
		}
		self.fold.set(fold);
		let _ = self.fold.poll(waiter);
	}
}

impl ServeLoop {
	/// Serve a reader's or a fetch's `fill`:
	/// - On lite-07: whole-group fills ride the active subscription (or one-shot bounded
	///   SUBSCRIBE) via `range_fills`; frame slices / flights use one-shot SUBSCRIBE (`SubFillRun`).
	/// - On lite-05/06: whole groups ride a subscription of their own via `range_fills`, as do
	///   frame slices, whose readers stop at their own cap; flights wait on the live feed, as
	///   there is no FETCH.
	/// - Before lite-05: wait on the live feed.
	fn take_fill(&mut self, serve: &TrackServe, fill: track::FillGroups) {
		if serve.subscriber.version.has_ranges() {
			let has_active_sub = !matches!(self.sub, Sub::None) || matches!(self.mode, ServeMode::Establish(_));
			let within_live = self
				.serving
				.largest()
				.is_some_and(|largest| fill.end() <= largest.group.saturating_add(1));
			if whole_groups(&fill) && (spans_groups(&fill) || (has_active_sub && within_live)) {
				self.range_fills.push(fill);
			} else {
				let info = FetchInfo::Known(self.serving.info().clone());
				self.fetches.push(FillServeRun::new(serve.clone(), fill, info));
			}
		} else if serve.subscriber.version.has_track_stream() && replayable(&fill) {
			self.range_fills.push(fill);
		} else {
			// Nothing on the wire asks for part of a group: wait for the live feed, which a
			// subscription arriving alongside may still be opening.
			self.feed_fetches.push(fill, &self.serving.consume());
		}
	}

	pub(super) fn new(serve: &TrackServe, request: track::Request, info: track::Info) -> Self {
		// Register the fetch handler before accepting: `accept` releases the request's own
		// fetch gate, and a cache-miss fetch queued in the gap would be drained as NotFound.
		let dynamic = fill_handler(serve, &request);
		Self::adopt(serve, request, info, dynamic, kio::Tasks::new())
	}

	/// Accept `request` with `info`, serving fetches through `dynamic`, registered before the
	/// accept, and carrying on with the `fetches` already in flight.
	fn adopt(
		serve: &TrackServe,
		request: track::Request,
		info: track::Info,
		dynamic: track::Requests,
		fetches: kio::Tasks<FillServeRun>,
	) -> Self {
		// Lite-06+ resolves each subscription's start from its budget, so the floor
		// the SUBSCRIBE asks for is not where delivery begins until SUBSCRIBE_START says.
		let request = match serve.subscriber.version.resolves_start() {
			true => request.request_start(None),
			false => request,
		};
		// Marked received before any reader sees it, so none resolves an anchor this wire dropped,
		// nor reads the live edge from what lands before the upstream says where it is.
		let serving = request.stage(info);
		serving.received();
		if serve.subscriber.version.has_ranges() {
			serving.await_edge();
			serving.anchored();
			// Lite-07 names every start, so the copy waits for its wire rather than a grace.
			serving.proven();
		} else {
			serving.edge_from_groups();
			// The wire's publisher starts a time at the first group at or after it, so its
			// readers do too, rather than at an earlier group the copy happens to hold.
			serving.starts_at_keys();
		}
		if serve.subscriber.version.fills_from_start() {
			serving.fills_from_start();
		}
		let serving = serving.commit();
		Self {
			edge: serving.consume(),
			largest: None,
			demand: serving.demand(),
			serving,
			dynamic,
			sub: Sub::None,
			fetches,
			feed_fetches: FeedFetches::new(&serve.subscriber.runtime),
			range_fills: RangeFills::new(serve.subscriber.version, &serve.subscriber.runtime),
			closed: serve.subscriber.session.clone(),
			supports_update: !matches!(serve.subscriber.version, Version::Lite01 | Version::Lite02),
			mode: ServeMode::Select,
			linger: crate::clock::Deadline::new(&serve.subscriber.runtime),
			held: None,
			deferred: false,
			burst: false,
			draining: Vec::new(),
			handing: false,
			last_fed: FedState::Unset,
			ended: false,
		}
	}

	/// Resume the parked group streams into the accepted copy.
	fn unpark(&mut self, serve: &TrackServe) {
		if let Sub::Active(active) = &mut self.sub
			&& std::mem::take(&mut active.parked)
		{
			serve.accept_pipelined(active.id, &self.serving, narrowest(&active.live));
		}
	}

	/// Take over the SUBSCRIBE sent alongside the TRACK, now that its copy is accepted. Its
	/// demand counts as asked for, so only a change since goes out as an update.
	fn adopt_pipelined(&mut self, serve: &TrackServe, pipelined: Pipelined) {
		let floor = match &pipelined.state {
			PipelinedState::Opening(establish) => establish.subscription.start(),
			PipelinedState::Open(active) => active.requested,
		};
		serve.request_floor(&mut self.serving, floor);
		// The tail's grace waited on the max age the accepted copy now carries.
		let tail = match &pipelined.state {
			PipelinedState::Opening(establish) => &establish.tail,
			PipelinedState::Open(active) => &active.tail,
		};
		if let Ok(mut tail) = tail.write() {
			tail.follow(&self.serving, pipelined.pref.widest());
		}
		self.serving.seen_subscription(Some(pipelined.pref));
		match pipelined.state {
			PipelinedState::Opening(mut establish) => {
				establish.parked = true;
				self.mode = ServeMode::Establish(Box::new(establish));
			}
			PipelinedState::Open(mut active) => {
				active.parked = true;
				self.sub = Sub::Active(active);
			}
		}
	}

	/// Release a setup that no longer has demand, including the demand it acted on.
	pub(super) fn abandon_setup(&mut self) {
		let ServeMode::Establish(est) = std::mem::replace(&mut self.mode, ServeMode::Select) else {
			unreachable!()
		};
		est.abort(&Error::Stream(crate::StreamError::Cancel));
		self.held = None;
		self.serving.seen_subscription(None);
	}

	/// Whether applying `pref` cancels the subscription: neither the demand nor the fills ask
	/// for anything. A cancel sends no update, so it never waits for one to flush.
	fn cancels(&self, pref: &Option<Subscription>) -> bool {
		pref.is_none() && self.range_fills.ask.is_empty()
	}

	/// Whether applying `pref` cuts groups the subscription may be sending: it cancels, or stops
	/// at a lower cap.
	fn narrows(&self, pref: &Option<Subscription>) -> bool {
		let Sub::Active(active) = &self.sub else {
			return false;
		};
		let Some(pref) = pref else {
			return self.cancels(pref);
		};
		let asked = active.demand.as_ref().and_then(|demand| demand.cap);
		pref.cap.is_some_and(|cap| asked.is_none_or(|asked| cap < asked))
	}

	/// Whether the active subscription is still delivering an open history group owed to a
	/// reader, within the history the copy reached, which cancelling it would cut: such a
	/// read leaves the demand once the copy reached it, but waits on the stream already
	/// arriving. Only the group's own readers count, a cursor that admits it but has not
	/// picked it up yet included, so a reader elsewhere in the track never holds the
	/// subscription for it. Keeps those groups in `draining`. Costs the groups the cache
	/// holds in what the subscription feeds.
	fn drains(&mut self) -> bool {
		self.draining.clear();
		let Sub::Active(active) = &self.sub else {
			return false;
		};
		let Some(reached) = self.serving.reached_end() else {
			return false;
		};
		let fed = match active.fed() {
			track::Fed::All => std::iter::once(0..reached).collect(),
			track::Fed::Groups(fed) => fed,
		};
		for run in fed.overlapping(&(0..reached)) {
			(self.draining).extend(self.serving.owed_groups(run.start..run.end.min(reached)));
		}
		!self.draining.is_empty()
	}

	/// Apply a demand change: open, update, or cancel the upstream subscription.
	pub(super) fn begin(&mut self, serve: &TrackServe, pref: Option<Subscription>) -> Result<(), Error> {
		// A read of history the copy already reached opens no feed: its fills answer it, which
		// lite-07 asks on a subscription's ranges whatever groups they span.
		let pref = pref.filter(|pref| !serve.subscriber.version.has_ranges() || !self.serving.reached(pref));
		// Nor does one within the range an ended subscription accounted for.
		let pref = pref.filter(|pref| {
			let start = || wire_span(pref.clone()).start();
			!matches!(self.sub, Sub::None) || !self.serving.settled(start(), pref.end(), pref.widest())
		});
		if self.cancels(&pref) && self.drains() {
			return Ok(());
		}
		self.draining.clear();
		self.handing = self.narrows(&pref)
			&& matches!(&self.sub, Sub::Active(active)
				if (serve.subscriber.handovers).poll_released(active.id, &kio::Waiter::noop()).is_pending());
		if self.handing {
			return Ok(());
		}
		// A pre-lite-07 bounded feed cannot prove the live edge when a LATEST reader
		// joins. Once the bounded reader has drained, replace that stream with a fresh
		// live-only SUBSCRIBE. Its START is the edge witness the legacy wire lacks in an
		// update. Keeping the old stream while it still owes groups preserves its tail.
		if !serve.subscriber.version.has_ranges()
			&& let Some(pref) = &pref
			&& pref.ranges.iter().any(track::Range::is_live)
			&& let Sub::Active(active) = &self.sub
			&& active.demand.is_some()
			&& !active.has_live_join()
			&& active.requested_cap.is_some()
			&& !self.drains()
		{
			let live = pref
				.clone()
				.with_ranges(pref.ranges.iter().copied().filter(track::Range::is_live));
			let Sub::Active(mut active) = std::mem::replace(&mut self.sub, Sub::None) else {
				unreachable!()
			};
			serve.subscriber.handovers.leave(active.id);
			let entry = serve.subscriber.subscribes.lock().remove(&active.id);
			drop(entry);
			if active.stream.is_ready() {
				let _ = active.stream.finish();
			} else {
				active.stream.abort_writer(&Error::Stream(crate::StreamError::Cancel));
				active.stream.reader.abort(&Error::Stream(crate::StreamError::Cancel));
			}
			return self.begin(serve, Some(live));
		}
		match serve.begin_subscription(
			&mut self.serving,
			&mut self.sub,
			pref,
			&mut self.range_fills,
			self.supports_update,
		)? {
			Begin::Establish(est) => {
				self.linger.set(None);
				// A fresh subscription may deliver what the last one would not.
				self.range_fills.forget_refused();
				self.mode = ServeMode::Establish(Box::new(est));
			}
			Begin::None => {}
		}
		// A change held back for an update applies to the subscription that update was on, so
		// none outlives it: a fresh one asks for the demand as it is then.
		if matches!(self.sub, Sub::None) {
			self.deferred = false;
		}
		// A finished track's tail waits a fresh grace for what an update newly asked for,
		// rather than a deadline that may have passed while an earlier stream was read.
		if let Sub::Active(active) = &mut self.sub
			&& active.finishing.is_some()
		{
			let settle = Self::settle(serve, &self.serving, active);
			active.finishing = Some(settle);
		}
		Ok(())
	}

	/// Keep the copy past a subscription that ended short of the track, up to `cap`: what it
	/// delivered says nothing of the groups from there on, so the copy goes idle with its declared
	/// end still to reach, and wider demand subscribes again.
	fn outlive(&mut self, serve: &TrackServe, cap: u64) -> Result<(), Error> {
		self.declare_inclusive(serve);
		self.mode = ServeMode::Select;
		if let Sub::Active(active) = &self.sub {
			active.settle(&self.serving, cap);
			// The datagrams received with the end still route.
			let _ = serve.subscriber.finish_subscribe(active.id);
		}
		self.ended = true;
		serve.begin_subscription(
			&mut self.serving,
			&mut self.sub,
			None,
			&mut self.range_fills,
			self.supports_update,
		)?;
		// Demand may have widened while the tail settled, or crossed the publisher's FIN.
		let pref = self.serving.subscription();
		self.serving.seen_subscription(pref.clone());
		self.begin(serve, pref)
	}

	/// A lite-05 end may be inclusive, so it is declared only once the tail drained. A copy that
	/// reached the group below it (or an end of 0) reads it as exclusive, so a complete feed
	/// forwards the end it was given; otherwise it ends just past the group named, which stays
	/// fetchable upstream (one past an exclusive end answers as missing). A higher group received
	/// ends the track at the highest instead.
	fn declare_inclusive(&mut self, serve: &TrackServe) {
		if serve.subscriber.version == Version::Lite05
			&& let Sub::Active(active) = &self.sub
			&& let Some(end) = &active.end
		{
			let reached = (self.serving.largest()).is_some_and(|largest| largest.group.saturating_add(1) >= end.group);
			let at = match end.group == 0 || reached {
				true => Some(end.group),
				false => end.group.checked_add(1),
			};
			if let Some(at) = at {
				let _ = self.serving.finish_at(Position::group(at));
			}
		}
	}

	/// Lite-07: record where one range starts, from a SUBSCRIBE_START, without yet publishing
	/// the full starts table to the track. Returns whether the range is still live. A range
	/// that follows the live edge is answered with where the edge is.
	pub(super) fn record_start(&mut self, serve: &TrackServe, start: &lite::SubscribeStart) -> Result<bool, Error> {
		let Sub::Active(active) = &mut self.sub else {
			return Ok(false);
		};
		let id = start.id;
		let range = active.live.get(id).copied();
		if !active.live.assigned(id)
			|| active.starts.contains_key(&id)
			|| (start.largest == lite::Edge::Unknown && range.is_some_and(|range| range.follows_live()))
		{
			tracing::warn!(track = %serve.name, id, "unexpected subscribe start");
			return Err(protocol_violation(
				&serve.subscriber.session,
				"unexpected SUBSCRIBE_START",
			));
		}
		// One retired since is owed nothing.
		if range.is_none() {
			return Ok(false);
		}
		active.starts.insert(id, start.start);
		active.fed_dirty = true;
		let now = serve.subscriber.runtime.now();
		// An older peer can raise a Joined start to its delivery floor. The
		// omitted prefix may still be fresh on a separate subscription.
		if let Some(groups) = active.fill_range(id) {
			let skipped = groups.start..start.start.unwrap_or(groups.end).clamp(groups.start, groups.end);
			if !skipped.is_empty()
				&& matches!(
					range.and_then(|r| r.start),
					Some(lite::Anchor::Joined { max: Some(_), .. })
				) {
				self.range_fills.refuse(skipped, Refusal::Stale);
			} else {
				self.range_fills.skip(groups, skipped);
			}
		}
		// The tail judges what is owed again.
		if let Ok(mut tail) = active.tail.write() {
			tail.expire(now);
		}
		Ok(true)
	}

	/// Lite-07: apply to the copy what a burst of SUBSCRIBE_STARTs said once their ranges are
	/// recorded: where the live feed starts, the newest `largest` among them, and, when
	/// `moved`, where each live range starts.
	pub(super) fn apply_starts(&mut self, serve: &TrackServe, largest: lite::Edge, moved: bool) -> Result<(), Error> {
		let Sub::Active(active) = &mut self.sub else {
			return Ok(());
		};
		// Where the live feed starts so far: the lowest start the demand's ranges report.
		let served = active.feed_start().and_then(|(start, _)| start);
		active.started = Some(served);
		// One answered while another waits already serves every group from its start on, so the cache
		// has no gap after it.
		let served = served.into_iter().chain(active.fed_from()).min();
		// Before the copy goes live, since a reader's live join resolves only then: where the
		// publisher placed it, rather than at whichever group landed first.
		if moved {
			active.report_starts(&self.serving);
		}
		let (position, ended) = match largest {
			lite::Edge::Largest(largest) => {
				self.serving.report_edge(largest.position.group);
				(Some(largest.position), Some(largest.ended))
			}
			lite::Edge::Empty | lite::Edge::Unknown => (None, None),
		};
		// The copy goes live at the first answer saying where the live feed is, or at the first
		// answer at all when the demand never follows it; a later one only moves the edge above
		// and the largest below. An answer behind the copy's cache fails it.
		if active.demand.is_some() && !active.went_live {
			let follows = active
				.live
				.iter()
				.any(|(id, range)| active.feeds(id) && range.follows_live());
			match (largest, active.never_serves(position)) {
				(lite::Edge::Unknown, _) if follows => Ok(()),
				(lite::Edge::Unknown, _) => self.serving.set_live_ahead(None, None, served),
				(_, Some(largest)) => self.serving.set_live_ahead(Some(largest), ended, served),
				(_, None) => self.serving.set_live(position, ended, served),
			}
			.inspect_err(|err| tracing::warn!(track = %serve.name, %err, "subscribe start behind the cache"))?;
			active.went_live = largest != lite::Edge::Unknown || !follows;
		} else if let lite::Edge::Largest(largest) = largest {
			// Recorded whole, as going live did, so this copy's own answers forward it.
			self.serving.report_largest(largest.position, largest.ended);
		}
		// An answer saying where the live feed is, or that the track holds nothing, tells this
		// copy's own readers too, once what it said is recorded above: they would read an edge
		// known before then as an empty track.
		if largest != lite::Edge::Unknown {
			self.serving.report_latest(active.latest());
			self.serving.answer_edge();
		}
		// Only a live fill's or probe's Range ID matters from here.
		let live = &active.live;
		active.fill_ids.retain(|id| live.get(*id).is_some());
		active.probe_ids.retain(|id| live.get(*id).is_some());
		active.fed_dirty = true;
		active.declare(&mut self.serving);
		Ok(())
	}

	/// Apply one response read from the upstream subscription.
	pub(super) fn apply_response(&mut self, serve: &TrackServe, msg: lite::SubscribeResponse) -> Result<(), Error> {
		let Sub::Active(active) = &mut self.sub else {
			return Ok(());
		};
		match &msg {
			// SUBSCRIBE_END declares the track's exclusive final
			// key, which may arrive while trailing groups are
			// still in flight. Record it on this segment's producer so
			// consumers learn the boundary early; the tail then waits for
			// the groups below it.
			lite::SubscribeResponse::End(end) => {
				if active.end.is_some() {
					tracing::warn!(track = %serve.name, group = end.group, "duplicate subscribe finish");
					return Err(protocol_violation(&serve.subscriber.session, "duplicate SUBSCRIBE_END"));
				}
				// Lower groups may still be on the wire, behind a higher
				// one, so the end holds readers at a hole until it fills or
				// its grace passes. finish_at rejects a boundary at or below a group
				// already received. lite-05 specified an inclusive end,
				// and `@moq/net` 0.1.3 to 0.1.9 sent one, so there the
				// end is not set early, which would refuse a final group
				// still in flight: the FIN finishes the track. Later
				// drafts made it exclusive, so a contradicting end is the
				// publisher's violation.
				if serve.subscriber.version != Version::Lite05
					&& let Err(err) = self.serving.finish_at(Position::group(end.group))
				{
					tracing::warn!(track = %serve.name, group = end.group, %err, "subscribe end below a received group");
					return Err(protocol_violation(
						&serve.subscriber.session,
						"SUBSCRIBE_END below a received group",
					));
				}
				active.end = Some(end.clone());
				self.ended |= active.settle_unserved(&mut self.serving);
				// Lite-07 keeps the stream open past it, so its tail starts now rather
				// than at a FIN, while demand and responses keep flowing.
				if serve.subscriber.version.keeps_subscribe_open() {
					let settle = Self::settle(serve, &self.serving, active);
					active.finishing = Some(settle);
				}
			}
			// Lite-07 answers each range on its own: where its delivery starts, and what the
			// publisher knows of the largest position.
			lite::SubscribeResponse::Start(start) if serve.subscriber.version.has_ranges() => {
				let moved = self.record_start(serve, start)?;
				self.apply_starts(serve, start.largest, moved)?;
			}
			// Before lite-07, SUBSCRIBE_START names where the one range's delivery starts, the
			// first group this feed serves: the publisher skipped everything below it (e.g. it
			// could not serve the requested frame). Record it as a drop signal, so a reader
			// waiting on a skipped group fails over instead of stalling on a live route.
			lite::SubscribeResponse::Start(start) => {
				let start = start.start;
				// An update may have retired the range already, whose start says nothing now, though
				// it still says where the SUBSCRIBE's demand was served from.
				if active.live.get(0).is_some() {
					active.starts.insert(0, start);
				}
				let now = serve.subscriber.runtime.now();
				let served = match active.fill_range(0) {
					Some(groups) => {
						let skipped = groups.start..start.unwrap_or(groups.end).clamp(groups.start, groups.end);
						if let Ok(mut tail) = active.tail.write() {
							tail.account(skipped.clone(), now);
						}
						self.range_fills.skip(groups, skipped);
						None
					}
					// A fill an update retired since says nothing of the live feed either, nor
					// does a probe.
					None if !active.feeds(0) => None,
					None => start,
				};
				active.started = Some(served);
				if active.has_live_join() {
					self.serving.clear_legacy_bounded();
				}
				// Only a live fill's or probe's Range ID matters from here.
				let live = &active.live;
				active.fill_ids.retain(|id| live.get(*id).is_some());
				active.probe_ids.retain(|id| live.get(*id).is_some());
				active.fed_dirty = true;
				if active.demand.is_some()
					&& let Some(entry) = serve.subscriber.subscribes.lock().get_mut(&active.id)
				{
					entry.answered(served, None);
				}
				// A START describes the demand the SUBSCRIBE carried.
				// It applies only while the current start still matches
				// that demand (updates get no fresh START, so an update
				// that moved the start makes it stale, and one that
				// moved back restores it); elsewhere the
				// request-tracked floor stands rather than a guess.
				if active.start == active.requested && active.demand.is_some() {
					let _ = match (serve.subscriber.version.resolves_start(), served, active.drop_budget) {
						// It names none of the groups below that the max age left out, so a reader
						// within it would wait on them.
						(true, Some(served), Some(budget)) => self.serving.start_limited(
							served,
							active.requested.unwrap_or(0)..served,
							&track::Hole::stale(budget).capped(active.stale_cap),
						),
						(true, Some(served), None) => self.serving.start_unlimited(served, active.requested),
						_ => self.serving.start_at(served),
					};
				}
				self.ended |= active.settle_unserved(&mut self.serving);
				// The groups the SUBSCRIBE asked for below it are not
				// waited for, whatever the demand asks later. One that
				// still arrives is delivered, so they are not dropped.
				if let Some(requested) = active.requested
					&& let Some(served) = served
					&& let Ok(mut tail) = active.tail.write()
				{
					tail.account(requested..served, serve.subscriber.runtime.now());
				}
			}
			// The publisher will never send these groups on this subscription, so each of the
			// three is accounted for without a stream, and is final on the subscription.
			//
			// A recovery may already be streaming the same key on another subscription.
			lite::SubscribeResponse::Drop(dropped) => {
				let groups = dropped.groups.clone();
				if groups.is_empty() {
					return Ok(());
				}
				kio::sim_sometimes!("a subscription is told SUBSCRIBE_DROP");
				let now = serve.subscriber.runtime.now();
				let version = serve.subscriber.version;
				if !version.has_track_stream() {
					if let Ok(mut tail) = active.tail.write() {
						tail.account(groups.clone(), now);
					}
					self.serving.give_up(groups, track::Hole::superseded());
					return Ok(());
				}
				let writers = active
					.tail
					.write()
					.map(|mut tail| tail.drop_groups(groups.clone(), now))
					.unwrap_or_default();
				if version.has_skip() {
					self.serving.drop_received(groups.clone(), writers);
					self.range_fills.refuse(groups, Refusal::Scoped);
					return Ok(());
				}
				track::Producer::abort_legacy(writers);
				if let Some(budget) = active.drop_budget {
					// Wider readers and independent fetches can still ask for these groups.
					self.serving
						.give_up(groups, track::Hole::stale(budget).capped(active.stale_cap));
				} else {
					// Unbounded feeds must settle ordered gaps without a recovery per gap.
					let owed = self.serving.fills_owe(groups.clone());
					for gap in owed.gaps(&groups) {
						self.serving.legacy_gap(gap);
					}
					self.feed_fetches.give_up_stale(&owed);
					self.range_fills.refuse(groups, Refusal::Stale);
				}
			}
			// Lite-07: starts never produced. A skip ends no reader, replaces any drop of the same
			// groups, and supersedes a copy that did not finish the group.
			lite::SubscribeResponse::Skip(skipped) => {
				let groups = skipped.groups.clone();
				if groups.is_empty() {
					return Ok(());
				}
				kio::sim_sometimes!("a subscription is told SUBSCRIBE_SKIP");
				if let Ok(mut tail) = active.tail.write() {
					tail.account(groups.clone(), serve.subscriber.runtime.now());
				}
				// A fill owing them is answered: the source never had them.
				self.range_fills.refuse(groups.clone(), Refusal::Skipped);
				// A group that finished here was produced after all, so the skip contradicts it:
				// it keeps the group, and the session goes on, since the draft requires no more.
				let cached = self.serving.skip_received(groups.clone());
				if let Some(first) = cached.iter().next() {
					tracing::warn!(
						track = %serve.name,
						?groups,
						cached = first.start,
						"protocol error: SUBSCRIBE_SKIP names a group that finished; keeping the group"
					);
				}
			}
			// Lite-07 judged it stale, recorded under the max age the drop names it judged under.
			// A reader no wider settles on it; a wider one asks for the group on a request of its
			// own, since this subscription never delivers it. That holds for a group a fill asked for
			// too: its recovery ends with that fill's readers, and left unrecorded it would look owed
			// by the live feed to the readers after them. A key already skipped stays skipped, and one
			// whose group arrived keeps it.
			lite::SubscribeResponse::Old(old) => {
				let groups = old.groups.clone();
				if groups.is_empty() {
					return Ok(());
				}
				kio::sim_sometimes!("a subscription is told SUBSCRIBE_OLD");
				if let Ok(mut tail) = active.tail.write() {
					tail.account(groups.clone(), serve.subscriber.runtime.now());
				}
				self.serving.give_up(groups.clone(), track::Hole::stale(old.max_age));
				self.range_fills.refuse(groups, Refusal::Stale);
			}
			// OK just resolves the range (the producer already orders
			// groups), and a path never gets here.
			lite::SubscribeResponse::Ok(_) | lite::SubscribeResponse::Path(_) => {
				tracing::debug!(track = %serve.name, ?msg, "subscribe response")
			}
		}
		Ok(())
	}

	/// Start waiting out `active`'s tail once the publisher ended the track. The effective
	/// max delay is the stopgap grace: the wrong clock (it bounds presentation-time drift),
	/// but it is how long the subscriber was willing to wait for a late group anyway.
	fn settle(serve: &TrackServe, serving: &track::Producer, active: &SubStream) -> Settle {
		let budget = serving.subscription().map(|sub| sub.widest());
		if let Ok(mut tail) = active.tail.write() {
			// Lite-05+ declared the end with SUBSCRIBE_END instead.
			if !serve.subscriber.version.has_track_stream() {
				tail.end();
			}
			tail.follow(serving, budget.unwrap_or_default());
			tail.expire(serve.subscriber.runtime.now());
		}
		Settle::new(&serve.subscriber.runtime, active.tail.consume())
	}

	/// Whether the tail of a lite-07 subscription the publisher finished has settled, so the
	/// copy can FIN it: every owed group accounted for, or the grace passed. An error once the
	/// tail lost the proof for what is owed, which no waiting settles.
	fn poll_finishing(&mut self, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let Sub::Active(active) = &mut self.sub else {
			return Poll::Pending;
		};
		if active.finishing.is_none() {
			return Poll::Pending;
		}
		// Nothing says which groups are owed until SUBSCRIBE_START says where delivery starts,
		// so until then only the grace settles.
		let owed = match active.awaits_start() {
			true => None,
			false => active.owed(self.serving.subscription().and_then(|sub| sub.end())),
		};
		let Some(settle) = &mut active.finishing else {
			return Poll::Pending;
		};
		// The settle watches the tail, so a run it forgets wakes this.
		let mut lost = false;
		ready!(settle.poll(waiter, |tail, now| {
			lost = owed.as_ref().is_some_and(|owed| tail.lost(owed, now));
			lost || owed
				.as_ref()
				.is_some_and(|owed| owed.iter().all(|owed| tail.covers(owed.clone())))
		}));
		match lost {
			true => Poll::Ready(Err(lost_proof(serve))),
			false => Poll::Ready(Ok(())),
		}
	}

	pub(super) fn poll(&mut self, serve: &TrackServe, waiter: &kio::Waiter) -> Poll<ServeEnd> {
		// Immutable TRACK_INFO stays usable locally after withdrawal. Its wire hold
		// is only a bridge to SUBSCRIBE while this source is still advertised.
		if self.held.is_some() && withdrawn(serve, waiter) {
			self.held = None;
		}
		let mut budget = kio::coop::Budget::new(32);
		loop {
			// Only a subscription carrying demand feeds a copy, marked before its SUBSCRIBE goes
			// out, and only the groups its ranges cover. A bounded read's holes in history no
			// subscription feeds are misses its fills answer at once, so a read of history the
			// copy reached never subscribes upstream, while a cold copy's read waits for the
			// subscription it asks for. One still opening may feed any group.
			match (&self.mode, &mut self.sub) {
				(ServeMode::Establish(est), _) if est.demand.is_some() => {
					if self.last_fed != FedState::All {
						self.serving.set_fed(track::Fed::All);
						self.last_fed = FedState::All;
					}
				}
				(ServeMode::Establish(_), _) => {
					if self.last_fed != FedState::None {
						self.serving.set_fed(track::Fed::none());
						self.last_fed = FedState::None;
					}
				}
				(_, Sub::Active(active)) if active.demand.is_some() => {
					if self.last_fed != FedState::Active || active.fed_dirty {
						self.serving
							.set_fed_beside_with_live(active.fed(), active.unplaced(), active.has_live_join());
						active.fed_dirty = false;
						self.last_fed = FedState::Active;
					}
				}
				_ => {
					if self.last_fed != FedState::None {
						self.serving.set_fed(track::Fed::none());
						self.last_fed = FedState::None;
					}
				}
			}
			match &mut self.mode {
				ServeMode::Establish(est) => {
					let _ = self.fetches.poll(waiter);
					let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
					match self
						.range_fills
						.poll(serve, &self.serving, Some(&est.tail), read, waiter)
					{
						Ok(changed) => est.fills_changed |= changed,
						Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
					}
					// TRACK requesters own a Resolving handle through metadata acceptance
					// until they attach a reader or cancel. That ownership is demand too,
					// so no observed-arrival history is needed to bridge the handoff.
					// Older wires obtain metadata on SUBSCRIBE itself.
					if serve.subscriber.version.has_track_stream()
						&& self.fetches.is_empty()
						&& self.range_fills.is_empty()
						&& !read
					{
						self.abandon_setup();
						continue;
					}
					let res = ready!(est.poll(waiter));
					let id = est.id;
					let fills_changed = est.fills_changed;
					self.mode = ServeMode::Select;
					match res {
						Ok(active) => {
							self.sub = Sub::Active(active);
							if fills_changed && let Err(err) = self.begin(serve, self.serving.subscription()) {
								return Poll::Ready(ServeEnd::GiveBack(err));
							}
						}
						Err(err) => {
							// Opening the upstream failed (usually the session dying): hand
							// the track back for another route to resume.
							serve.subscriber.remove_subscribe(id);
							return Poll::Ready(ServeEnd::GiveBack(err));
						}
					}
				}
				ServeMode::Failed { .. } => {
					// The accept counts each parked stream as read until its group settles, so
					// the wait below covers the ones it opens.
					self.unpark(serve);
					let ServeMode::Failed { tail, .. } = &self.mode else {
						unreachable!()
					};
					let drained = tail
						.poll(waiter, |tail| match tail.is_reading() {
							true => Poll::Pending,
							false => Poll::Ready(()),
						})
						.is_ready();
					let _ = self.fetches.poll(waiter);
					self.feed_fetches
						.poll(&self.sub, serve.subscriber.runtime.now(), waiter);
					if !drained {
						// The groups are drained only for a reader: once nobody holds the
						// copy, a stream the publisher never finishes must not hold it.
						if self.fetches.is_empty()
							&& self.range_fills.is_empty()
							&& crate::util::poll_unwanted(&mut self.demand, waiter).is_ready()
						{
							return Poll::Ready(ServeEnd::Idle);
						}
						return Poll::Pending;
					}
					let ServeMode::Failed { err, .. } = std::mem::replace(&mut self.mode, ServeMode::Select) else {
						unreachable!()
					};
					return Poll::Ready(ServeEnd::GiveBack(err));
				}
				ServeMode::Tail { .. } => {
					// A reader's miss is history the tail does not settle, such as a group the copy
					// evicted, so it goes upstream. Before lite-07 it goes on a subscription of its
					// own, which the finished copy takes over. Lite-07's would ride this subscription,
					// which the publisher already ended, so it waits for the finished copy.
					if !serve.subscriber.version.has_ranges() {
						match self.dynamic.poll_requested_fill(waiter) {
							Poll::Ready(Ok(Some(fill))) => {
								self.take_fill(serve, fill);
								continue;
							}
							Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
							Poll::Ready(Ok(None)) => return Poll::Ready(ServeEnd::GiveBack(Error::Dropped)),
							Poll::Pending => {}
						}
					}
					let ServeMode::Tail { settle, requested_end } = &mut self.mode else {
						unreachable!()
					};
					// The tail waits for groups, parked ones included.
					if let Sub::Active(active) = &mut self.sub
						&& std::mem::take(&mut active.parked)
					{
						serve.accept_pipelined(active.id, &self.serving, narrowest(&active.live));
					}
					let owed = match &self.sub {
						Sub::Active(active) => active.owed(*requested_end),
						Sub::None => None,
					};
					let _ = self.fetches.poll(waiter);
					self.feed_fetches
						.poll(&self.sub, serve.subscriber.runtime.now(), waiter);
					// Before lite-07 each run is recovered on a subscription of its own, which
					// outlives this one: nothing here changes with it.
					let accounted = match &self.sub {
						Sub::Active(active) => Some(active.tail.clone()),
						Sub::None => None,
					};
					let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
					if let Err(err) = self
						.range_fills
						.poll(serve, &self.serving, accounted.as_ref(), read, waiter)
					{
						return Poll::Ready(ServeEnd::GiveBack(err));
					}
					// The original feed ends with its tail. A separate recovery carries on
					// in FinishedServe, even if its reader is still waiting for it.
					let mut lost = false;
					if settle
						.poll(waiter, |tail, now| {
							lost = owed.as_ref().is_some_and(|owed| tail.lost(owed, now));
							lost || owed
								.as_ref()
								.is_some_and(|owed| owed.iter().all(|owed| tail.covers(owed.clone())))
						})
						.is_ready()
					{
						if lost {
							return Poll::Ready(ServeEnd::GiveBack(lost_proof(serve)));
						}
						let short = match &self.sub {
							Sub::Active(active) => active.short(),
							Sub::None => None,
						};
						let Some(cap) = short else {
							return Poll::Ready(ServeEnd::Finished);
						};
						if let Err(err) = self.outlive(serve, cap) {
							return Poll::Ready(ServeEnd::GiveBack(err));
						}
						continue;
					}

					if self.fetches.is_empty()
						&& self.range_fills.is_empty()
						&& crate::util::poll_unwanted(&mut self.demand, waiter).is_ready()
					{
						return Poll::Ready(ServeEnd::Idle);
					}
					// The tail is still unsettled, so a session that dies now cuts the track
					// off, even one the publisher ended: the abort ends readers cleanly only
					// once the declared end settled. Before lite-05 the FIN is that end, as in
					// `SubscriptionCleanup`.
					if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
						if poll_unparked(&self.sub, serve, waiter).is_pending() {
							return Poll::Pending;
						}
						if !serve.subscriber.version.has_track_stream() {
							let _ = self.serving.finish_shared();
						}
						return Poll::Ready(ServeEnd::GiveBack(Error::from_transport(err)));
					}
					return Poll::Pending;
				}
				ServeMode::Select => {
					// A SUBSCRIBE still unanswered once another identity takes the path may have
					// resolved it: refuse it. A withdrawal alone leaves it to its answer. Checked
					// before reading the stream, so an answer that only arrived alongside the
					// replacement cannot claim it, and before the flush, so an update parked on
					// flow control cannot hold the refusal back.
					if let Sub::Active(active) = &self.sub
						&& let Some(validity) = &active.unanswered
						&& let Err(err) = validity.check_unanswered(waiter)
					{
						tracing::debug!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "unanswered subscribe refused: identity replaced");
						return Poll::Ready(ServeEnd::GiveBack(err));
					}

					// Deliver any buffered SUBSCRIBE_UPDATE. One the publisher has no credit for yet
					// holds back the next demand change, so withholding credit costs one update's
					// buffer, but nothing else waits on it: a publisher blocked writing responses
					// while it reads none of ours needs them read.
					let flushing = match &mut self.sub {
						Sub::Active(active) => match active.stream.poll_flush(waiter) {
							Poll::Ready(Ok(())) => false,
							// The publisher stopped reading, as it does once it finishes the
							// track. The update is dropped, and the responses decide how the
							// subscription ends: cleanly at the FIN, or with a reset's error.
							Poll::Ready(Err(err)) => {
								tracing::debug!(track = %serve.name, %err, "subscribe update dropped");
								false
							}
							Poll::Pending => true,
						},
						Sub::None => false,
					};
					if !flushing && std::mem::take(&mut self.deferred) {
						// Acted on whole, so the change it folded in is not reported again.
						let pref = self.serving.subscription();
						self.serving.seen_subscription(pref.clone());
						if let Err(err) = self.begin(serve, pref) {
							return Poll::Ready(ServeEnd::GiveBack(err));
						}
						continue;
					}

					// Biased: demand first, then completions, then closures.

					// (1) Track demand: a fetch, a subscription change, or the origin
					// handing the track to another route.

					// A fill is bounded and serves readers already waiting, so serve it ahead of
					// subscription churn.
					match self.dynamic.poll_requested_fill(waiter) {
						Poll::Ready(Ok(Some(fill))) => {
							self.take_fill(serve, fill);
							continue;
						}
						// A live clone can abort the producer with a specific cause.
						Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
						Poll::Ready(Ok(None)) => return Poll::Ready(ServeEnd::GiveBack(Error::Dropped)),
						Poll::Pending => {}
					}
					match self.serving.poll_subscription_changed(waiter) {
						// Polled again until it parks, so a later change such as a cancel still wakes us.
						Poll::Ready(Ok(pref)) if flushing && !self.cancels(&pref) => {
							self.deferred = true;
							continue;
						}
						Poll::Ready(Ok(pref)) => {
							// Updating the upstream failed: hand the track back for another
							// route to resume.
							if let Err(err) = self.begin(serve, pref) {
								return Poll::Ready(ServeEnd::GiveBack(err));
							}
							continue;
						}
						Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
						Poll::Pending => {}
					}

					// The wanted group is subscription state: an update announces each new one
					// past our largest, and every later update restates it. Joins asking for
					// the same group coalesce into that one update.
					if serve.subscriber.version.has_refresh()
						&& let Sub::Active(active) = &mut self.sub
						&& !flushing
					{
						if self.largest.is_none() {
							while let Poll::Ready(Some(largest)) = self.edge.poll_largest(waiter) {
								self.largest = Some(largest.group);
							}
						}
						// A new request waits on the live joins out when it was first seen, so the
						// joiners read the cached group before the fresh one; later joins don't hold it.
						let newer = self.largest.and_then(|largest| {
							(self.demand.peek_asked(waiter))
								.filter(|&wanted| wanted > largest && active.wanted != Some(wanted))
						});
						// Each request keeps its own cutoff: a new one, or none, replaces the last.
						let held = match newer {
							Some(wanted) => {
								let held = match active.held {
									Some(held) if held.wanted == wanted => held,
									_ => HeldRefresh {
										wanted,
										before: active.live.next(),
									},
								};
								active.held = Some(held);
								active.joining(held.before)
							}
							None => {
								active.held = None;
								false
							}
						};
						// Asking marks the refresh sent, so ask only once an update can go out. Once
						// known, the edge is re-read only when a refresh is asked.
						if self.largest.is_some()
							&& !held && let Some(wanted) = self.demand.poll_asked(waiter)
							&& active.wanted != Some(wanted)
						{
							while let Poll::Ready(Some(largest)) = self.edge.poll_largest(&kio::Waiter::noop()) {
								self.largest = Some(largest.group);
							}
							if let Some(largest) = self.largest
								&& wanted > largest
							{
								active.wanted = Some(wanted);
								active.held = None;
								let ranges = active.live.unchanged();
								if let Err(err) = buffer_update(active, ranges) {
									return Poll::Ready(ServeEnd::GiveBack(err));
								}
								continue;
							}
						}
					}

					// A cancel waiting on the history groups still arriving goes once each is final
					// or owed to no reader.
					if !self.draining.is_empty() {
						(self.draining).retain(|group| group.poll_released(waiter).is_pending());
						if self.draining.is_empty() {
							let pref = self.serving.subscription();
							if let Err(err) = self.begin(serve, pref) {
								return Poll::Ready(ServeEnd::GiveBack(err));
							}
							continue;
						}
					}

					// As does one waiting for the subscription continuing this one.
					if self.handing
						&& match &self.sub {
							Sub::Active(active) => {
								(serve.subscriber.handovers).poll_released(active.id, waiter).is_ready()
							}
							Sub::None => true,
						} {
						self.handing = false;
						let pref = self.serving.subscription();
						if let Err(err) = self.begin(serve, pref) {
							return Poll::Ready(ServeEnd::GiveBack(err));
						}
						continue;
					}

					// (2) In-flight fetches; completions just retire. The demand is settled,
					// so a held fetch with no feed open is a miss.
					let _ = self.fetches.poll(waiter);
					self.feed_fetches
						.poll(&self.sub, serve.subscriber.runtime.now(), waiter);
					// A stream still arriving on a recovery is kept only for someone reading it.
					let read = crate::util::poll_unwanted(&mut self.demand, waiter).is_pending();
					if !self.range_fills.is_idle() && !self.burst {
						// A fill asking for other groups changes the subscription.
						let accounted = match &self.sub {
							Sub::Active(active) => Some(active.tail.clone()),
							Sub::None => None,
						};
						let polled = self
							.range_fills
							.poll(serve, &self.serving, accounted.as_ref(), read, waiter);
						match polled {
							Ok(true) => {
								let pref = self.serving.subscription();
								if flushing && !self.cancels(&pref) {
									self.deferred = true;
								} else {
									if let Err(err) = self.begin(serve, pref) {
										return Poll::Ready(ServeEnd::GiveBack(err));
									}
									continue;
								}
							}
							Ok(false) => {}
							Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
						}
					}

					// Only the original feed's tail gates its FIN. FinishedServe keeps
					// servicing fills on separate subscriptions after it closes.
					match self.poll_finishing(serve, waiter) {
						Poll::Ready(Err(err)) => return Poll::Ready(ServeEnd::GiveBack(err)),
						Poll::Ready(Ok(())) => return Poll::Ready(ServeEnd::Finished),
						Poll::Pending => {}
					}

					// (3) Nobody holds this copy anymore. Its upstream subscription already
					// went with the last subscriber, so it lingers, cache and all, for a
					// reader or fetch that asks again soon, then is dropped. In-flight
					// fetches keep it alive: work already accepted still gets finished.
					if !read && self.fetches.is_empty() && self.range_fills.is_empty() {
						self.held = None;
						if self.linger.deadline().is_none() {
							let now = serve.subscriber.runtime.now();
							self.linger.set(now.checked_add(track::IDLE_LINGER));
						}
						// A reader returning restarts the countdown when it next leaves.
						if self.linger.poll(waiter).is_ready() {
							return Poll::Ready(ServeEnd::Idle);
						}
					} else if self.linger.deadline().is_some() {
						self.linger.set(None);
					}

					// (4) The upstream subscribe stream closed, or carried a START/END/DROP.
					// Partial message bytes persist in the reader's buffer across turns.
					let burst = std::mem::take(&mut self.burst);
					if let Sub::Active(active) = &mut self.sub
						&& let Poll::Ready(res) = active.answers.poll(&mut active.stream.reader, waiter)
					{
						let res = match res {
							Ok(res) => res,
							Err(looped) => return Poll::Ready(ServeEnd::GiveBack(looped.into())),
						};
						// The publisher answered the SUBSCRIBE, so its demand stands on the
						// subscription now. A query still held once that subscription ends
						// stays local: nothing reopens the TRACK for it.
						self.held = None;
						active.unanswered = None;
						serve.subscriber.handovers.answered(active.id);
						let mut next = Some(res);
						let mut repoll = false;
						while let Some(res) = next.take() {
							match res {
								Recv::Message(lite::SubscribeResponse::Start(first))
									if serve.subscriber.version.has_ranges() =>
								{
									repoll = true;
									let mut dirty = match self.record_start(serve, &first) {
										Ok(changed) => changed,
										Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
									};
									let mut largest = first.largest;
									// Drain the rest of the burst before applying it: applied in pieces,
									// each piece re-fits the demand, and an update sent between them
									// retires ranges whose answers are still unread. Each SUBSCRIBE_START
									// answers a Range ID this side assigned, at most once, so the drain
									// stops at that many rather than at the task budget.
									let mut left = match &self.sub {
										Sub::Active(active) => active.live.next(),
										Sub::None => 0,
									};
									while left > 0 {
										left -= 1;
										let Sub::Active(active) = &mut self.sub else {
											break;
										};
										match active.answers.poll(&mut active.stream.reader, waiter) {
											Poll::Ready(Err(looped)) => {
												return Poll::Ready(ServeEnd::GiveBack(looped.into()));
											}
											Poll::Ready(Ok(Recv::Message(lite::SubscribeResponse::Start(start)))) => {
												match self.record_start(serve, &start) {
													Ok(changed) => dirty |= changed,
													Err(err) => return Poll::Ready(ServeEnd::GiveBack(err)),
												}
												largest = newer(largest, start.largest);
											}
											Poll::Ready(Ok(other)) => {
												next = Some(other);
												break;
											}
											Poll::Pending => break,
										}
									}
									if let Err(err) = self.apply_starts(serve, largest, dirty) {
										return Poll::Ready(ServeEnd::GiveBack(err));
									}
									if next.is_none() {
										ready!(budget.poll_yield(waiter));
									}
								}
								Recv::Message(msg) => {
									let quiet = matches!(
										msg,
										lite::SubscribeResponse::Skip(_)
											| lite::SubscribeResponse::Drop(_)
											| lite::SubscribeResponse::Old(_)
									);
									if let Err(err) = self.apply_response(serve, msg) {
										return Poll::Ready(ServeEnd::GiveBack(err));
									}
									// A peer streaming responses must not hold the session's other
									// tasks, and the yield leaves the burst whole.
									self.burst = quiet;
									ready!(budget.poll_yield(waiter));
									self.burst = false;
									// Drain the burst before anything acts on it, which only fills or
									// a tail do.
									if quiet && let Sub::Active(active) = &mut self.sub {
										let acts = !self.range_fills.is_idle()
											|| !self.draining.is_empty() || active.finishing.is_some();
										match active.answers.poll(&mut active.stream.reader, waiter) {
											Poll::Ready(Ok(more)) => next = Some(more),
											Poll::Ready(Err(looped)) => {
												return Poll::Ready(ServeEnd::GiveBack(looped.into()));
											}
											Poll::Pending => {}
										}
										repoll |= acts;
									} else {
										repoll = true;
									}
								}
								Recv::Ended => {
									repoll = true;
									let Sub::Active(active) = &mut self.sub else {
										break;
									};
									// The publisher ends the subscription only once it declared the
									// track's end: with SUBSCRIBE_END from lite-05, which lite-07
									// reads into the tail without a FIN.
									if serve.subscriber.version.has_track_stream() && active.end.is_none() {
										return Poll::Ready(ServeEnd::GiveBack(protocol_violation(
											&serve.subscriber.session,
											"missing SUBSCRIBE_END",
										)));
									}
									tracing::debug!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "subscribe complete");
									// Upstream FIN'd the subscription: the publisher only FINs
									// once the track's final key is known and every group
									// stream finished, so the logical track is over for good
									// (bounded demand alone never FINs; the publisher parks, since
									// a cap can be raised). Those streams can still be in flight,
									// so wait for the tail before finishing.
									self.mode = ServeMode::Tail {
										settle: Self::settle(serve, &self.serving, active),
										requested_end: self.serving.subscription().and_then(|sub| sub.end()),
									};
								}
								// Malformed bytes are a protocol violation, which closes the session at
								// once: draining the groups first would drop the close if every reader
								// left meanwhile. A reset gives up the subscription with its reason.
								Recv::Malformed(err) => {
									tracing::warn!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, %err, "subscribe error");
									return Poll::Ready(ServeEnd::GiveBack(protocol_violation(
										&serve.subscriber.session,
										err,
									)));
								}
								Recv::Reset(err, _) | Recv::Truncated(err) => {
									repoll = true;
									let Sub::Active(active) = &mut self.sub else {
										break;
									};
									if serve.subscriber.session.closing().is_local() {
										tracing::info!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, "subscription closed");
									} else {
										tracing::warn!(broadcast = %serve.subscriber.log_path(&serve.path), track = %serve.name, %err, "subscribe error");
									}
									self.mode = ServeMode::Failed {
										err,
										tail: active.tail.consume(),
									};
								}
							}
						}
						if let Poll::Ready(res) = self.poll_finishing(serve, waiter) {
							return Poll::Ready(match res {
								Ok(()) => ServeEnd::Finished,
								Err(err) => ServeEnd::GiveBack(err),
							});
						}
						if repoll {
							continue;
						}
					} else if burst {
						// The burst ended at the yield: settle the fills that waited for it.
						continue;
					}

					// Every response that beat the accept is read.
					self.unpark(serve);

					// (5) The session died: hand the track back for another route, with
					// the session's error in case none takes it.
					if let Poll::Ready(err) = self.closed.poll_closed(waiter) {
						if poll_unparked(&self.sub, serve, waiter).is_pending() {
							return Poll::Pending;
						}
						return Poll::Ready(ServeEnd::GiveBack(Error::from_transport(err)));
					}

					return Poll::Pending;
				}
			}
		}
	}
}
