//! Rival route judging and standby sweep probes.

use super::*;

/// What a judge asked of a track's standby: to sweep its identity's other routes before a verdict
/// ([`crate::model::rival::Sweep`]), and how far it got.
pub(super) struct Sweeping {
	/// The generation of the sweep the judge asks for, or 0 for none.
	pub(super) asked: Arc<AtomicU64>,
	examined: Option<crate::model::rival::Examined>,
	/// When the route the standby watches has had its budget.
	deadline: crate::clock::Deadline,
}

impl Sweeping {
	pub(super) fn new(timers: &Deadlines) -> Self {
		Self {
			asked: Arc::default(),
			examined: None,
			deadline: crate::clock::Deadline::new(timers),
		}
	}

	/// Whether the judge asks for a sweep now, numbered afresh if it is a new one.
	pub(super) fn sync(&mut self) -> bool {
		let asked = self.asked.load(Ordering::Acquire);
		if asked == 0 {
			self.examined = None;
			self.deadline.set(None);
		} else if self
			.examined
			.as_ref()
			.is_none_or(|examined| examined.generation() != asked)
		{
			self.examined = Some(crate::model::rival::Examined::new(asked));
		}
		self.examined.is_some()
	}

	/// Ready once the standby, on `watching` and owing a frame or not, examined the route it
	/// watches under `budget` and has another of `routes` left; registers `waiter` for when the
	/// route it watches had its budget otherwise.
	pub(super) fn poll_move(
		&mut self,
		routes: &[u64],
		watching: Option<crate::model::rival::Watched>,
		owes: bool,
		budget: Duration,
		timers: &Deadlines,
		waiter: &kio::Waiter,
	) -> Poll<()> {
		let Some(examined) = &mut self.examined else {
			return Poll::Pending;
		};
		loop {
			match examined.step(routes, watching, owes, budget, timers.now()) {
				crate::model::rival::Examine::Move => return Poll::Ready(()),
				crate::model::rival::Examine::Until(at) => {
					self.deadline.set(Some(at));
					if self.deadline.poll(waiter).is_pending() {
						return Poll::Pending;
					}
				}
				crate::model::rival::Examine::Done | crate::model::rival::Examine::Wait => {
					self.deadline.set(None);
					return Poll::Pending;
				}
			}
		}
	}

	/// Whether its standby is examining routes for a sweep it has not finished.
	pub(super) fn examining(&self) -> bool {
		self.examined.as_ref().is_some_and(|examined| !examined.is_done())
	}

	/// The latest sweep its standby finished, or 0.
	pub(super) fn swept(&self) -> u64 {
		(self.examined.as_ref())
			.filter(|examined| examined.is_done())
			.map_or(0, crate::model::rival::Examined::generation)
	}
}

/// A track's standby as the front asked for it: on the alternate whose source is `source`
/// (`None` while its route is still asked), reporting quiet after `patience` doublings.
pub(super) struct Watching {
	pub(super) route: u64,
	/// When the standby was sent to `route`: a sweep allows its setup there
	/// [`crate::model::rival::setup`].
	pub(super) sent: Instant,
	pub(super) source: Option<u64>,
	pub(super) patience: u32,
	/// Open only while the track has a payload subscription: a reader holding the track
	/// without one, such as a fetch or a downstream standby's metadata request, subscribes
	/// nothing here.
	pub(super) standby: Option<crate::model::standby::Standby>,
}

impl Watching {
	/// Open the standby on `name`'s metadata copy from `sources` under `budget`.
	pub(super) fn open(
		&self,
		name: &track::Key,
		sources: &HashMap<u64, broadcast::Consumer>,
		budget: Duration,
		timers: &Deadlines,
	) -> crate::model::standby::Standby {
		let meta = track::Key {
			name: name.name.clone(),
			meta: true,
		};
		// No source yet: the standby reports only quiet, once its patience runs out with the
		// route still unanswered.
		let copy = (self.source)
			.map(|source| {
				(sources.get(&source))
					.ok_or(Error::Stream(crate::StreamError::Unroutable))
					.and_then(|source| source_track(source, &meta).map_err(broadcast::Unserved::error))
			})
			.transpose();
		crate::model::standby::Standby::new(copy, budget, self.patience, timers)
	}
}

/// The read payload tracks of every front serving one identity at one path, which the judge of
/// that identity there weighs; see [`crate::model::rival`]. Each front keeps its own tracks registered
/// while a reader reads their payload, and takes them with it when it goes.
#[derive(Default)]
pub(super) struct Probes {
	/// How many fronts joined, which numbers each, and how many probes registered, which numbers
	/// each.
	pub(super) next: (u64, u64),
	/// Each front's probes, by track name.
	fronts: BTreeMap<u64, HashMap<Arc<str>, Probe>>,
}

/// One read payload track of a front, as its judge weighs it.
pub(super) struct Probe {
	/// Numbers it among the judge's probes for as long as it stays registered.
	id: u64,
	/// Its front's horizon: it watches a rival only through a route that horizon admits.
	horizon: Horizon,
	/// Its readers' demand and budget.
	weak: track::TrackWeak,
	/// The serving identity's copy it reads, if any.
	copy: Option<track::Consumer>,
	/// Whether its own standby owes a frame.
	owes: bool,
	/// The latest sweep its standby finished, or 0.
	swept: u64,
	/// Asks its standby for a sweep by generation, 0 for none, which `wake` makes its front see.
	sweep: Arc<AtomicU64>,
	wake: Waker,
}

/// A front's place with the judge of the identity it serves; see [`Probes`].
pub(super) struct Judging {
	pub(super) probes: kio::Producer<Probes>,
	pub(super) front: u64,
}

impl Judging {
	/// Keep `name`, a payload track of the front, registered as `probe` has it: its copy, whether
	/// its standby owes a frame, and the latest sweep its standby finished; or let it go with
	/// `None`, once nobody reads its payload. `track` is the driver's side of it: its readers, the
	/// judge's ask for a sweep, and the wake that makes the front see that ask.
	pub(super) fn sync(
		&self,
		name: &Arc<str>,
		track: (
			&track::TrackWeak,
			&Arc<AtomicU64>,
			&Arc<crate::util::QueueWake<track::Key>>,
		),
		horizon: Horizon,
		probe: Option<(Option<&track::Consumer>, bool, u64)>,
	) {
		// Unchanged, it tells the judge nothing, which a write would wake.
		let same = {
			let state = self.probes.read();
			let current = state.fronts.get(&self.front).and_then(|probes| probes.get(&**name));
			match (current, &probe) {
				(None, None) => true,
				(Some(current), Some((copy, owes, swept))) => {
					current.owes == *owes
						&& current.swept == *swept
						&& match (&current.copy, copy) {
							(None, None) => true,
							(Some(current), Some(copy)) => current.same_channel(copy),
							_ => false,
						}
				}
				_ => false,
			}
		};
		if same {
			return;
		}
		let Ok(mut state) = self.probes.write() else { return };
		let Probes { next, fronts } = &mut *state;
		let probes = fronts.entry(self.front).or_default();
		match probe {
			None => {
				// A sweep it was asked for ends with it, so readers that return start none.
				if probes.remove(&**name).is_some() {
					track.1.store(0, Ordering::Release);
				}
			}
			Some((copy, owes, swept)) => match probes.get_mut(&**name) {
				Some(current) => {
					current.copy = copy.cloned();
					current.owes = owes;
					current.swept = swept;
				}
				None => {
					next.1 += 1;
					let (weak, sweep, ready) = track;
					probes.insert(
						name.clone(),
						Probe {
							id: next.1,
							horizon,
							weak: weak.clone(),
							copy: copy.cloned(),
							owes,
							swept,
							sweep: sweep.clone(),
							wake: Waker::from(ready.clone()),
						},
					);
				}
			},
		}
	}

	/// Let `name` go, a track the front forgot.
	pub(super) fn remove(&self, name: &str) {
		let registered = (self.probes.read().fronts.get(&self.front)).is_some_and(|probes| probes.contains_key(name));
		if registered
			&& let Ok(mut state) = self.probes.write()
			&& let Some(probes) = state.fronts.get_mut(&self.front)
		{
			probes.remove(name);
		}
	}
}

/// A front leaving takes its probes with it.
impl Drop for Judging {
	fn drop(&mut self) {
		if let Ok(mut state) = self.probes.write() {
			state.fronts.remove(&self.front);
		}
	}
}

/// The route of another identity a judge may watch in turn as its rival, and the horizons of its
/// probes' fronts that admit it: a probe watches a rival only through a route its front sees.
#[derive(Clone)]
pub(super) struct Rival {
	pub(super) route: u64,
	pub(super) identity: Identity,
	pub(super) horizons: Vec<Horizon>,
}

/// The rival a judge watches; see [`crate::model::rival`].
pub(super) struct RivalIo {
	route: u64,
	identity: Identity,
	/// The horizons of the probes' fronts that see its route.
	horizons: Vec<Horizon>,
	reach: RivalReach,
	silence: crate::model::rival::Silence,
	/// Each probe's watch on the rival's copy of its track, by the probe's id.
	watches: HashMap<u64, crate::model::rival::Watch>,
}

/// How far asking the rival's route for the judge's path got.
enum RivalReach {
	/// Not asked: asked once a reader wants it.
	Idle,
	Asking(FrontUpstream),
	Attached(broadcast::Consumer),
	/// It refused, failed, or its source closed: it reports nothing until the rival moves on.
	Spent,
}

/// What a judge's look at its probes came to.
pub(super) enum Judged {
	/// The serving identity showed no progress, the standbys it asked swept its other routes and
	/// found none, and the rival, this identity, reported a frame afresh.
	Silent(Identity),
	/// Neither identity showed progress for the patience: the rival moves on.
	Quiet,
	/// The rival's route is to be asked.
	Ask(u64),
	Waiting,
}

/// The judge of one identity at one path, shared by every front serving it; see
/// [`crate::model::rival`]. It runs while any front serving the identity there lives: only with standbys
/// on, for fronts no request pinned.
pub(super) struct JudgeTask {
	pub(super) shared: kio::Shared<SendCell<OriginState>>,
	pub(super) path: Path,
	pub(super) identity: Identity,
	pub(super) probes: kio::Consumer<Probes>,
	/// Wakes the judge when a route covering its path changes.
	pub(super) watch: Watch,
	/// The watch generation the last selection saw.
	pub(super) seen: u64,
	pub(super) timers: Deadlines,
	/// The horizons of the fronts whose probes have a reader, as the last selection saw them: a
	/// rival none of them sees is never watched.
	pub(super) horizons: Vec<Horizon>,
	/// The other identities whose turn as the rival is still to come this pass, best first, as the
	/// path ranked them when the pass began: one that arrives since waits for the next pass, so
	/// every pass ends.
	pub(super) pass: VecDeque<Identity>,
	/// Whether a rival's turn ended quiet this pass, so the next pass doubles the patience.
	pub(super) turned: bool,
	/// How many passes ended with a quiet turn since either identity last showed progress, which
	/// doubles the patience.
	pub(super) doublings: u32,
	pub(super) rival: Option<RivalIo>,
	/// The serving identity's progress on each probe as last seen, by the probe's id.
	pub(super) heard: HashMap<u64, crate::model::rival::Seen>,
	/// The sweep the judge asked of its silent probes' standbys, by probe id, and how many it
	/// asked, which numbers each.
	pub(super) sweep: (Option<crate::model::rival::Sweep<u64>>, u64),
	/// When neither identity has shown progress for long enough to move the rival on.
	pub(super) quiet: crate::clock::Deadline,
}

impl JudgeTask {
	/// Look at the path afresh: no rival unless the identity wins it for an unpinned request
	/// through a route a probe costs no payload through. The rival in turn is watched through the
	/// same route while that one still is one ([`RouteTable::rival_at`]), so a route change
	/// elsewhere at the path, its own identity's other routes repricing included, costs a lookup
	/// and keeps the evidence. Once it is not, as when it left or a newer epoch of its identity
	/// superseded it, the turn ends there and the pass's next identity takes its turn, so no
	/// churn of one identity's routes holds a pass up; the identity comes again next pass.
	fn select(&mut self) {
		let shared = self.shared.clone();
		let table = shared.lock();
		self.seen = self.watch.seen();
		let winner = (table.routes).best_route(&self.path, Horizon::default(), &HashSet::new(), |_| true);
		let judged =
			!table.closed && winner.is_some_and(|winner| winner.identity == self.identity && winner.probeable());
		if !judged {
			drop(table);
			self.rival = None;
			return;
		}
		if let Some(rival) = &mut self.rival
			&& let Some(still) = (table.routes).rival_at(&self.path, &self.horizons, &self.identity, rival.route)
			&& still.identity == rival.identity
			// A broader probe view can reveal a better route than the current rival.
			&& still.horizons == rival.horizons
		{
			return;
		}
		let next = self.next_rival(&table.routes);
		drop(table);
		self.watch_rival(next);
	}

	/// The next identity of the pass that still has a route to watch, or, once none is left, the
	/// first of a new pass, which ranks the path afresh and doubles the patience when a turn of
	/// the last one ended quiet.
	fn next_rival(&mut self, routes: &RouteTable) -> Option<Rival> {
		for fresh in [false, true] {
			while let Some(identity) = self.pass.pop_front() {
				if let Some(rival) = routes.rival(&self.path, &self.horizons, &self.identity, &identity) {
					return Some(rival);
				}
			}
			if fresh {
				break;
			}
			if std::mem::take(&mut self.turned) {
				self.doublings = self.doublings.saturating_add(1);
			}
			self.pass = routes.rival_identities(&self.path, &self.horizons, &self.identity);
		}
		None
	}

	/// Watch `picked` as the rival from here on. Another route or another identity starts the
	/// watching over, so no answer or verdict outlives the route it came from.
	fn watch_rival(&mut self, picked: Option<Rival>) {
		let now = self.timers.now();
		self.rival = picked.map(|picked| RivalIo {
			route: picked.route,
			identity: picked.identity,
			horizons: picked.horizons,
			reach: RivalReach::Idle,
			silence: crate::model::rival::Silence::new(now),
			watches: HashMap::new(),
		});
	}

	/// Whether an answer the rival's `route` gave for `asked` would serve another identity than
	/// the rival's: the route moved off it, or another rival took its place.
	fn rival_stale(&self, route: u64, asked: &(Identity, u64)) -> bool {
		let table = self.shared.read();
		let entry = table.routes.covering(&self.path).find(|entry| entry.id == route);
		entry.is_none_or(|entry| entry.identity != asked.0)
			|| self.rival.as_ref().is_none_or(|rival| rival.identity != asked.0)
	}

	/// Take one step, ready while something changed, so the judge looks again.
	fn step(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.watch.poll_changed(waiter, self.seen).is_ready() {
			self.select();
			return Poll::Ready(());
		}
		// The rival's answer, and its source's end, need no probe.
		let answered = match self.rival.as_ref().map(|rival| &rival.reach) {
			Some(RivalReach::Asking(upstream)) => upstream
				.pending
				.poll(waiter, |pending| match &pending.resolved {
					Some(result) => Poll::Ready(result.clone()),
					None => Poll::Pending,
				})
				.map(|result| Some(result.unwrap_or(Err(Error::Stream(crate::StreamError::Unroutable))))),
			Some(RivalReach::Attached(source)) => source.poll_closed(waiter).map(|()| None),
			_ => Poll::Pending,
		};
		if let Poll::Ready(answered) = answered {
			let Some(rival) = &mut self.rival else {
				return Poll::Ready(());
			};
			let reach = match (std::mem::replace(&mut rival.reach, RivalReach::Spent), answered) {
				(RivalReach::Asking(upstream), Some(Ok(source)))
					if upstream.renewals.load(Ordering::Acquire) == upstream.asked_renewals
						&& !self.rival_stale(upstream.route, &upstream.asked) =>
				{
					RivalReach::Attached(source)
				}
				_ => RivalReach::Spent,
			};
			if let Some(rival) = &mut self.rival {
				rival.reach = reach;
			}
			return Poll::Ready(());
		}
		let judged = {
			// Woken by any probe registering, changing, or leaving, and by its readers' demand.
			let _ = self.probes.poll(waiter, |_| Poll::<()>::Pending);
			let state = self.probes.read();
			// The probes a reader reads the payload of, with their readers' budget.
			let active: Vec<(&Arc<str>, &Probe, Duration)> = (state.fronts.values())
				.flat_map(HashMap::iter)
				.filter_map(|(name, probe)| {
					let widest = probe.weak.poll_budget(waiter)?;
					Some((name, probe, crate::model::standby::budget(widest)))
				})
				.collect();
			let mut horizons: Vec<Horizon> = Vec::new();
			for (_, probe, _) in &active {
				if !horizons.contains(&probe.horizon) {
					horizons.push(probe.horizon);
				}
			}
			// A rival nobody wants is let go, and one they can reach picked once they return.
			if horizons.len() != self.horizons.len() || horizons.iter().any(|horizon| !self.horizons.contains(horizon))
			{
				drop(active);
				drop(state);
				self.horizons = horizons;
				self.select();
				return Poll::Ready(());
			}
			self.heard
				.retain(|id, _| active.iter().any(|(_, probe, _)| probe.id == *id));
			match &mut self.rival {
				None => {
					self.quiet.set(None);
					end_sweep(&mut self.sweep.0, &active);
					return Poll::Pending;
				}
				Some(rival) if matches!(rival.reach, RivalReach::Idle) => Judged::Ask(rival.route),
				Some(rival) => {
					let mut judge = Judge {
						heard: &mut self.heard,
						sweep: &mut self.sweep,
						doublings: &mut self.doublings,
						quiet: &mut self.quiet,
					};
					judge.judge(rival, &active, self.timers.now(), waiter)
				}
			}
		};
		match judged {
			Judged::Ask(route) => {
				let reach = match ask(&self.shared, &self.path, route) {
					Ask::Source(source, _) => RivalReach::Attached(source),
					Ask::Missing | Ask::Refused => RivalReach::Spent,
					Ask::Pending(upstream) => RivalReach::Asking(upstream),
				};
				if let Some(rival) = &mut self.rival {
					rival.reach = reach;
				}
				Poll::Ready(())
			}
			Judged::Silent(live) => {
				let silent = self.identity.clone();
				tracing::info!(path = %self.path, %silent, %live, "demoting a silent identity");
				self.shared.lock().demote(&self.path, silent, live);
				self.rival = None;
				self.pass.clear();
				self.turned = false;
				self.doublings = 0;
				Poll::Ready(())
			}
			Judged::Quiet => {
				// Asked afresh even when the same identity's turn comes again.
				if let Some(rival) = self.rival.take() {
					tracing::debug!(path = %self.path, rival = %rival.identity, "moving a quiet rival on");
					self.turned = true;
				}
				let shared = self.shared.clone();
				let table = shared.lock();
				let next = self.next_rival(&table.routes);
				drop(table);
				self.watch_rival(next);
				Poll::Ready(())
			}
			Judged::Waiting => Poll::Pending,
		}
	}
}

/// Call off `sweep`, telling the `active` probes it asked to stop.
fn end_sweep(sweep: &mut Option<crate::model::rival::Sweep<u64>>, active: &[(&Arc<str>, &Probe, Duration)]) {
	let Some(sweep) = sweep.take() else { return };
	for (_, probe, _) in active.iter().filter(|(_, probe, _)| sweep.asks(&probe.id)) {
		if probe.sweep.swap(0, Ordering::AcqRel) != 0 {
			probe.wake.wake_by_ref();
		}
	}
}

/// What a judge weighs its probes with, besides the rival.
struct Judge<'a> {
	heard: &'a mut HashMap<u64, crate::model::rival::Seen>,
	sweep: &'a mut (Option<crate::model::rival::Sweep<u64>>, u64),
	doublings: &'a mut u32,
	quiet: &'a mut crate::clock::Deadline,
}

impl Judge<'_> {
	/// Weigh the `active` probes against `rival` at `now`: the serving identity's progress on any
	/// probe restarts the window and calls off a sweep, and a rival report a full budget into a
	/// silent one has the silent probes' standbys sweep the identity's other routes; once they all
	/// did, the next such report makes the identity silent. Progress on either side brings the
	/// patience back to one budget. Arms `quiet` with the patience the widest budget asks now.
	fn judge(
		&mut self,
		rival: &mut RivalIo,
		active: &[(&Arc<str>, &Probe, Duration)],
		now: Instant,
		waiter: &kio::Waiter,
	) -> Judged {
		let widest = (active.iter())
			.map(|(_, _, budget)| *budget)
			.max()
			.unwrap_or(crate::model::standby::DEFAULT_BUDGET);
		let mut reported = false;
		let mut ready = false;
		match &rival.reach {
			RivalReach::Attached(source) => {
				let horizons = &rival.horizons;
				let watched = |id: &u64| {
					(active.iter()).any(|(_, probe, _)| probe.id == *id && horizons.contains(&probe.horizon))
				};
				rival.watches.retain(|id, _| watched(id));
				for (name, probe, budget) in active {
					if !horizons.contains(&probe.horizon) {
						continue;
					}
					let watch = rival.watches.entry(probe.id).or_insert_with(|| {
						let meta = track::Key {
							name: Arc::clone(name),
							meta: true,
						};
						crate::model::rival::Watch::new(
							source_track(source, &meta).map_err(broadcast::Unserved::error),
							*budget,
						)
					});
					match watch.poll(&mut rival.silence, *budget, now, waiter) {
						crate::model::rival::Report::Ready => {
							reported = true;
							ready = true;
						}
						crate::model::rival::Report::Reported => reported = true,
						crate::model::rival::Report::Pending => {}
					}
				}
			}
			_ => rival.watches.clear(),
		}
		let mut progress = false;
		for (_, probe, _) in active {
			let seen = crate::model::rival::Seen::new(probe.copy.as_ref(), waiter);
			progress |= seen.heard(self.heard.insert(probe.id, seen), probe.owes);
		}
		if progress {
			rival.silence.hear(now);
			end_sweep(&mut self.sweep.0, active);
		}
		if progress || reported {
			*self.doublings = 0;
		}
		if ready && rival.silence.silent(now, widest) {
			let (sweep, sweeps) = &mut *self.sweep;
			match sweep {
				None => {
					*sweeps += 1;
					let generation = *sweeps;
					for (_, probe, _) in active {
						probe.sweep.store(generation, Ordering::Release);
						probe.wake.wake_by_ref();
					}
					*sweep = Some(crate::model::rival::Sweep::new(
						generation,
						active.iter().map(|(_, probe, _)| probe.id),
					));
				}
				Some(sweep) => {
					if sweep.done(active.iter().map(|(_, probe, _)| (probe.id, probe.swept))) {
						end_sweep(&mut self.sweep.0, active);
						return Judged::Silent(rival.identity.clone());
					}
				}
			}
		}
		let patience = crate::model::rival::patience(widest, *self.doublings);
		if rival.silence.quiet(now, patience) {
			return Judged::Quiet;
		}
		self.quiet.set(Some(rival.silence.deadline(patience)));
		match self.quiet.poll(waiter) {
			Poll::Ready(()) => Judged::Quiet,
			Poll::Pending => Judged::Waiting,
		}
	}
}

impl kio::Task for JudgeTask {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			// Every front serving the identity at the path is gone.
			if self.probes.poll_closed(waiter).is_ready() {
				return Poll::Ready(());
			}
			if self.step(waiter).is_pending() {
				return Poll::Pending;
			}
		}
	}
}

/// A judge that ends leaves the origin's judges, unless a successor took its place.
impl Drop for JudgeTask {
	fn drop(&mut self) {
		let mut table = self.shared.lock();
		let key = (self.path.clone(), self.identity.clone());
		if (table.judges.get(&key)).is_some_and(|probes| probes.upgrade().is_none()) {
			table.judges.remove(&key);
		}
	}
}
