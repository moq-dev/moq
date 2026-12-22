//! SPIKE: keep a front's logical track as one cached track state, fed by the serving route.
//!
//! The feed subscribes to the serving copy with the readers' combined demand and puts that
//! copy's own group handles into the logical track, so every reader is a plain cursor on it
//! and reads the source's frames directly. A route change swaps the feed.
use super::*;
use crate::track::{FillGroups, Hole};

/// What a borrowed group handle needs to continue its reads on another route.
pub(in super::super) struct Lent {
	route: Consumer,
	generation: u64,
	copy: track::Consumer,
}

impl Lent {
	pub(in super::super) fn recover(&self, key: u64, handoff: Arc<group::Handoff>) -> Recover {
		Recover {
			key,
			reader: None,
			route: self.route.watch(),
			generation: self.generation,
			copy: self.copy.clone(),
			handoff,
			lease: None,
			out: None,
			logical: None,
			fetch: None,
			news: Some(self.route.state.read().news),
			recovering: false,
			judged: false,
			priority: 0,
			attempts: None,
			live: Arc::default(),
			stale_under: None,
		}
	}
}

struct Source {
	generation: u64,
	copy: track::Consumer,
	sub: Option<(Subscription, track::Subscriber)>,
	/// Kept while pending: dropping it withdraws the demand from a session mid-handshake.
	subscribing: Option<(Subscription, track::Subscribing)>,
	/// The newest live join `sub` was asked for: a join takes only an answer newer than itself.
	joined: Option<u64>,
	lent: Arc<Lent>,
	/// The live subscription returned everything it will.
	drained: bool,
}

/// One fill of the logical track, asked of the serving copy.
struct Filling {
	fill: FillGroups,
	generation: Option<u64>,
	asked: Option<(std::ops::Range<u64>, Asking)>,
	/// The fetched groups, read here until the fill ends: a source cancels a group nobody reads,
	/// and the logical track's reader arrives only after the insert.
	held: Vec<group::Consumer>,
}

enum Asking {
	One(kio::Pending<track::Fetching>),
	Asked(Box<track::Subscribing>),
	Run(Box<track::Subscriber>),
}

pub(in super::super) struct Feed {
	logical: track::Producer,
	requests: track::Requests,
	weak: track::TrackWeak,
	routes: Consumer,
	source: Option<Source>,
	/// Where each range asked was placed, which the next copy is asked from.
	placed: Vec<(track::Range, u64)>,
	/// The groups inserted that have yet to settle.
	open: Vec<(group::Handle, bool)>,
	fills: Vec<Filling>,
	ended: bool,
}

impl Feed {
	pub(in super::super) fn new(
		logical: track::Producer,
		requests: track::Requests,
		weak: track::TrackWeak,
		routes: Consumer,
	) -> Self {
		logical.received();
		logical.front(routes.clone());
		Self {
			requests,
			logical,
			weak,
			routes,
			source: None,
			placed: Vec::new(),
			open: Vec::new(),
			fills: Vec::new(),
			ended: false,
		}
	}

	/// Hand everything the serving copy has ready to the logical track.
	pub(in super::super) fn poll(&mut self, waiter: &kio::Waiter) {
		self.follow_route(waiter);
		self.mirror(waiter);
		self.follow_demand(waiter);
		// Each step can make another ready, such as a group landing for a fill.
		loop {
			let mut progress = self.poll_groups(waiter);
			progress |= self.poll_drops(waiter);
			progress |= self.poll_fills(waiter);
			if !progress {
				break;
			}
		}
		self.poll_open(waiter);
		self.mirror(waiter);
		self.poll_end(waiter);
	}

	fn mirror(&self, waiter: &kio::Waiter) {
		if let Some(source) = &self.source {
			self.logical.mirror(&source.copy, waiter);
		}
	}

	fn follow_route(&mut self, waiter: &kio::Waiter) {
		let (generation, copy) = {
			let mut now = None;
			let _ = self.routes.state.poll(waiter, |route| {
				now = Some((route.generation, route.copy.clone()));
				Poll::<()>::Pending
			});
			match now {
				Some(now) => now,
				None => {
					let route = self.routes.state.read();
					(route.generation, route.copy.clone())
				}
			}
		};
		if self.source.as_ref().map(|source| source.generation) == copy.as_ref().map(|_| generation) {
			return;
		}
		self.place();
		// What the former copy gave up judged its own route, unless it was a skip.
		self.logical.forget_verdicts();
		self.source = copy.map(|copy| Source {
			generation,
			lent: Arc::new(Lent {
				route: self.routes.clone(),
				generation,
				copy: copy.clone(),
			}),
			copy,
			sub: None,
			subscribing: None,
			joined: None,
			drained: false,
		});
	}

	/// Remember where the serving copy placed each range.
	fn place(&mut self) {
		let Some(Source { sub: Some((_, sub)), .. }) = &mut self.source else {
			return;
		};
		let ranges: Vec<_> = (sub.preferences().read().ranges())
			.map(|(key, range)| (key, range.clone()))
			.collect();
		for (key, range) in ranges {
			if let Some(resolved) = sub.resolved_range(key)
				&& !self.placed.iter().any(|(held, _)| *held == range)
			{
				self.placed.push((range, resolved.start));
			}
		}
	}

	/// The readers' demand, each range from where a copy already placed it.
	fn demand(&mut self) -> Option<Subscription> {
		let Some((mut demand, _)) = self.weak.subscription() else {
			self.placed.clear();
			return None;
		};
		self.placed.retain(|(range, _)| demand.ranges.contains(range));
		for (index, range) in demand.ranges.iter_mut().enumerate() {
			let Some((_, start)) = self.placed.iter().find(|(held, _)| held == range) else {
				continue;
			};
			match range.time() {
				Some(time) => range.start = track::Start::Time(time.min(*start)),
				None => {
					demand.placed.entry(index as u64).or_insert(*start);
				}
			}
		}
		Some(demand)
	}

	fn follow_demand(&mut self, waiter: &kio::Waiter) {
		self.weak.watch_subscription(waiter);
		let demand = self.demand();
		let Some(source) = &mut self.source else { return };
		let Some(demand) = demand else {
			source.sub = None;
			source.subscribing = None;
			return;
		};
		let joined = demand.joins.iter().map(|join| join.since).max();
		let newer = joined > source.joined;
		if newer || source.subscribing.is_some() || source.sub.is_none() {
			if newer {
				source.joined = joined;
				source.subscribing = None;
			}
			let (asked, mut subscribing) = source
				.subscribing
				.take()
				.unwrap_or_else(|| (demand.clone(), source.copy.subscribe(demand.clone()).into_inner()));
			match kio::Task::poll(&mut subscribing, waiter) {
				Poll::Pending => source.subscribing = Some((asked, subscribing)),
				// A failed copy ends through `poll_end`, or a route replaces it.
				Poll::Ready(Err(_)) => {}
				Poll::Ready(Ok(sub)) => {
					source.sub = Some((asked, sub));
					source.drained = false;
				}
			}
		}
		if let Some((asked, sub)) = &mut source.sub
			&& *asked != demand
		{
			let _ = sub.update(demand.clone());
			*asked = demand;
			source.drained = false;
		}
	}

	fn insert(&mut self, groups: Vec<(u64, bool)>, start: Option<u64>) -> bool {
		let Some(source) = &self.source else { return false };
		let mut handles = Vec::new();
		for (key, live) in groups {
			if let Some(handle) = source.copy.lend(key, start) {
				handles.push((handle.lend(source.lent.clone()), live));
			}
		}
		if handles.is_empty() {
			return false;
		}
		for handle in self.logical.insert_shared(handles) {
			let started = handle.is_started();
			self.open.push((handle, started));
		}
		true
	}

	fn poll_groups(&mut self, waiter: &kio::Waiter) -> bool {
		let mut groups = Vec::new();
		let mut held = Vec::new();
		if let Some(source) = &mut self.source
			&& !source.drained
			&& let Some((_, sub)) = &mut source.sub
		{
			loop {
				match sub.poll_recv_group(waiter) {
					Poll::Ready(Ok(Some(group))) => {
						groups.push((group.start, true));
						// Held until the logical track has it, so its source sees no gap in demand.
						held.push(group);
					}
					Poll::Ready(_) => {
						source.drained = true;
						break;
					}
					Poll::Pending => break,
				}
			}
		}
		self.insert(groups, None)
	}

	fn poll_drops(&mut self, waiter: &kio::Waiter) -> bool {
		let mut progress = false;
		if let Some(source) = &mut self.source
			&& !copy_failed(&source.copy)
			&& let Some((_, sub)) = &mut source.sub
		{
			while let Poll::Ready((run, hole)) = sub.poll_drop(waiter) {
				// What it handed over it no longer owes, whoever read it.
				let runs = match hole {
					Hole::Skip => vec![run],
					_ => self.logical.unarrived(run),
				};
				for run in runs {
					self.logical.give_up(run, hole.clone());
				}
				progress = true;
			}
		}
		progress
	}

	fn poll_fills(&mut self, waiter: &kio::Waiter) -> bool {
		while let Poll::Ready(Ok(Some(fill))) = self.requests.poll_requested_fill(waiter) {
			self.fills.push(Filling {
				fill,
				generation: None,
				asked: None,
				held: Vec::new(),
			});
		}
		let mut progress = false;
		let mut fills = std::mem::take(&mut self.fills);
		fills.retain_mut(|filling| self.poll_fill(filling, &mut progress, waiter));
		self.fills = fills;
		progress
	}

	/// Returns whether the fill still owes a group.
	fn poll_fill(&mut self, filling: &mut Filling, progress: &mut bool, waiter: &kio::Waiter) -> bool {
		loop {
			if filling.fill.poll_withdrawn(waiter).is_ready() {
				return false;
			}
			// Arms every input, and answers from the logical cache what landed since.
			if let Poll::Ready(None) = filling.fill.poll_wanted_changed(waiter) {
				return false;
			}
			let Some(run) = filling.fill.next_run() else { return true };
			let Some(source) = &self.source else {
				filling.asked = None;
				// Nothing will serve it once no front may.
				if !self.routes.moves() {
					filling.fill.refuse_groups(run, Error::Stream(StreamError::NotFound));
					*progress = true;
					continue;
				}
				return true;
			};
			if filling.generation != Some(source.generation) {
				filling.asked = None;
				filling.generation = Some(source.generation);
			}
			let one = run.end - run.start == 1;
			if filling.asked.is_none() {
				let asking = match one {
					true => Asking::One(source.copy.fetch_group(
						run.start,
						group::Fetch {
							frame_start: filling.fill.frame_start(run.start),
							priority: filling.fill.priority(),
						},
					)),
					false => {
						let range = track::Range::span(Some(run.start), Some(run.end)).unwrap_or(track::Range::ALL);
						let demand = Subscription::default().with_ranges([range]);
						Asking::Asked(Box::new(source.copy.subscribe(demand).into_inner()))
					}
				};
				filling.asked = Some((run.clone(), asking));
			}
			let (asked, asking) = filling.asked.as_mut().expect("asked above");
			let asked = asked.clone();
			let failed = copy_failed(&source.copy);
			match asking {
				Asking::One(fetch) => match kio::Task::poll(&mut **fetch, waiter) {
					Poll::Pending => return true,
					Poll::Ready(Ok(held)) => {
						filling.held.push(held);
						filling.asked = None;
						*progress = true;
						if !self.insert(vec![(asked.start, false)], Some(filling.fill.frame_start(asked.start))) {
							filling
								.fill
								.refuse_groups(asked, Error::Stream(StreamError::NotFound));
						}
					}
					Poll::Ready(Err(err)) => {
						// The route failed rather than refused: the next one is asked.
						if self.routes.moves() && (err.retryable() || failed) {
							return true;
						}
						filling.asked = None;
						*progress = true;
						match err {
							Error::Stream(StreamError::Skip) => filling.fill.skip_groups(asked),
							err => filling.fill.reject_groups(asked, err),
						}
					}
				},
				Asking::Asked(subscribing) => match kio::Task::poll(&mut **subscribing, waiter) {
					Poll::Ready(Ok(sub)) => *asking = Asking::Run(Box::new(sub)),
					_ => return true,
				},
				Asking::Run(sub) => {
					while let Poll::Ready((run, hole)) = sub.poll_drop(waiter) {
						if failed {
							break;
						}
						*progress = true;
						match hole {
							Hole::Skip => filling.fill.skip_groups(run),
							Hole::Drop => filling.fill.drop_groups(run),
							Hole::Old { .. } => filling.fill.refuse_groups(run, Error::Stream(StreamError::Old)),
						}
					}
					match sub.poll_recv_group(waiter) {
						Poll::Pending => return true,
						Poll::Ready(Ok(Some(group))) => {
							*progress = true;
							let key = group.start;
							filling.held.push(group);
							if !self.insert(vec![(key, false)], None) {
								filling
									.fill
									.refuse_groups(key..key + 1, Error::Stream(StreamError::NotFound));
							}
						}
						Poll::Ready(Ok(None)) => {
							filling.asked = None;
							*progress = true;
							filling
								.fill
								.refuse_groups(asked, Error::Stream(StreamError::NotFound));
						}
						Poll::Ready(Err(err)) => {
							if self.routes.moves() && (err.retryable() || failed) {
								return true;
							}
							filling.asked = None;
							*progress = true;
							filling.fill.refuse_groups(asked, err);
						}
					}
				}
			}
		}
	}

	/// A borrowed handle tells only its own track that it started, ended, or failed.
	fn poll_open(&mut self, waiter: &kio::Waiter) {
		let logical = &self.logical;
		self.open.retain_mut(|(group, started)| {
			if !*started && group.poll_started(waiter).is_ready() {
				*started = true;
				logical.reveal_shared(group);
			}
			match group.poll_closed(waiter) {
				Poll::Pending => true,
				Poll::Ready(_) => {
					logical.settle_shared(group);
					false
				}
			}
		});
	}

	fn poll_end(&mut self, waiter: &kio::Waiter) {
		if self.ended {
			return;
		}
		let Some(source) = &self.source else { return };
		let Poll::Ready(result) = source.copy.poll_complete(waiter) else {
			return;
		};
		if let Err(err) = result {
			// No front will replace it, so its failure is the track's.
			if !self.routes.moves() {
				let _ = self.logical.clone().abort(err);
				self.ended = true;
			}
			return;
		}
		if let Some(end) = source.copy.declared_end() {
			let mut logical = self.logical.clone();
			let _ = logical.finish_at(end);
			let _ = logical.finish_shared();
			self.ended = true;
		}
	}
}
