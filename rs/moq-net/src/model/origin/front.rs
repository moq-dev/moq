//! Remotely-served front failover and logical track I/O.

use super::*;

/// Everything [`FrontServeRun`] owns, queued by [`Consumer::request`].
pub(super) struct FrontTask {
	/// The route table the front selects from.
	pub(super) shared: kio::Shared<SendCell<OriginState>>,
	/// The broadcast the front serves.
	pub(super) broadcast: broadcast::Producer,
	/// Absolute path of the front.
	pub(super) path: Path,
	/// The requesters' horizon, applied to every (re)selection.
	pub(super) horizon: Horizon,
	/// The identity the front serves from the start, for requests naming another one than
	/// the path's winner; see [`FrontKey`].
	pub(super) pin: Option<Identity>,
	/// Wakes the front when a route covering its path changes.
	pub(super) watch: Watch,
	/// Resolves the requesters parked on the front's channel.
	pub(super) request: kio::Producer<PendingFront>,
	pub(super) timers: Deadlines,
}

/// A route asked for its copy of a track: the copy, its info once its query
/// resolved, and a subscription with what the readers want.
pub(super) struct Asked {
	source: u64,
	/// The track instance the query reached, whatever its source serves under the name later.
	copy: track::Consumer,
	/// The front's own demand on the copy, held for as long as the front holds the copy: a
	/// bare handle is no demand, so this stands in for the readers' queries and fetches.
	query: track::Resolving,
	info: Option<track::Info>,
	/// Some sessions only learn a track's info by subscribing (moq-transport's
	/// SUBSCRIBE_OK), and read the demand only then, so the readers' demand rides the
	/// query. Kept once spliced until the last reader leaves, so the copy is never left
	/// with nobody subscribed while readers are still subscribing to it on their own.
	sub: Option<crate::model::resume::Held>,
	/// How far the copy was written when asked: one asked again that has not moved since may be
	/// of a session gone silent.
	written: Option<track::Position>,
	/// The copy staged for fetches while its info is in flight, withdrawn if it is never
	/// spliced.
	staged: crate::model::resume::Staged,
}

/// The driver's side of one logical track: the handles behind the names the
/// machine uses.
pub(super) struct TrackIo {
	/// Queues just this track when a resource it watches changes.
	pub(super) ready: Arc<crate::util::QueueWake<track::Key>>,
	pub(super) park: kio::Park,
	pub(super) logical: Logical,
	/// Whether anyone reads the logical track.
	pub(super) weak: track::TrackWeak,
	/// Which copy serves the track, and how it ends; see [`crate::model::resume`].
	pub(super) routes: crate::model::resume::Producer,
	/// A copy whose info is still in flight.
	pub(super) query: Option<Asked>,
	/// The copy whose info resolved, waiting for the machine to splice it.
	pub(super) staged: Option<Asked>,
	/// The source whose copy serves the track, the copy, and the query holding it; plus the
	/// subscription that query made.
	pub(super) copy: Option<(u64, track::Consumer, track::Resolving)>,
	/// How far the copies of this track that failed were written (see
	/// [`track::Consumer::written`]). A copy delivered only once it reaches past it: a source
	/// keeps a failed track for later lookups while it holds a group, and any source can replay
	/// what failed on a fresh channel, so asking again earns another try only with progress.
	pub(super) reached: Option<track::Position>,
	/// How far the copies another one replaced were written by then: a copy holding no more than
	/// they did brings its readers nothing new.
	pub(super) passed: Option<track::Position>,
	/// The withdrawn source whose accepted copy the track still reads: that copy ends by itself,
	/// and may still have groups in flight.
	pub(super) leaving: Option<u64>,
	pub(super) held: Option<crate::model::resume::Held>,
	/// Whether the track had a reader as of the last demand edge.
	pub(super) wanted: bool,
	/// What the front asked the track's standby to watch; see [`crate::model::standby`].
	pub(super) watch: Option<Watching>,
	/// The sweep of its identity's other routes the judge asked of its standby.
	pub(super) sweep: Sweeping,
}

/// The logical track the front answers its readers with.
pub(super) enum Logical {
	/// Until the first copy says what it is.
	Requested(track::RouteRequest),
	/// Accepted with that copy's info. Nothing writes it: its readers read the serving
	/// route's copy through `routes`.
	Accepted(track::RouteProducer),
	/// Finished, aborted, or refused.
	Ended,
}

impl Logical {
	/// Accept a request still waiting, with the first copy's `info`.
	fn accept(&mut self, info: track::Info) {
		if let Self::Requested(_) = self
			&& let Self::Requested(request) = std::mem::replace(self, Self::Ended)
		{
			*self = Self::Accepted(request.accept(info));
		}
	}
}

impl TrackIo {
	/// Name the copy the track comes from: that of its `upstream`, unless it was asked for
	/// none yet. Only a track no route is left for comes from the copy its readers drain: another
	/// relay may read that one's route through this relay already, and would give up a copy that
	/// comes from here now.
	fn trace(&self, upstream: Upstream) {
		let read = (self.copy.as_ref()).map(|(source, copy, _)| (*source, copy));
		let copy = match upstream {
			Upstream::Asked => None,
			Upstream::Source(source) => (self.query.iter().chain(&self.staged))
				.map(|asked| (asked.source, &asked.copy))
				.chain(read)
				.find_map(|(from, copy)| (from == source).then_some(copy)),
			Upstream::None => read.map(|(_, copy)| copy),
		};
		self.routes.comes_from(copy);
	}

	/// Whether anyone reads the track: a reader of the open track, or anything still holding
	/// a finished one whose reads move with the front, such as a fetch of a group below its
	/// end. A track that failed or concluded owes its holders nothing.
	fn read(&self) -> bool {
		match self.routes.moves() {
			true => self.weak.is_held(),
			false => self.weak.is_wanted(),
		}
	}

	/// Serve the track from `asked`'s copy, accepting it with that copy's info first.
	fn splice(&mut self, asked: Asked) {
		self.ready.wake_by_ref();
		if let Some(info) = asked.info.clone() {
			self.logical.accept(info);
		}
		self.routes.splice(asked.copy.clone(), asked.staged);
		if self.leaving == Some(asked.source) {
			self.routes.withdrew();
		}
		let replaced = self.copy.replace((asked.source, asked.copy, asked.query));
		self.passed = self.passed.max(replaced.and_then(|(_, copy, _)| copy.written()));
		self.held = asked.sub;
	}

	/// What the copy being asked answered with `result`, for the machine, staging it for the splice.
	fn answer(
		&mut self,
		name: &track::Key,
		result: Result<track::Info, Error>,
		sources: &HashMap<u64, broadcast::Consumer>,
	) -> Option<Event> {
		let mut asked = self.query.take()?;
		let source = asked.source;
		// Created since it was asked: keep the demand on the track that answered.
		if let Some(held) = &mut asked.sub {
			held.rejoin();
		}
		// An aborted copy with history still splices, so its readers drain that
		// history before the outcome, as local readers do. One reaching no further
		// than the copies that already failed here, nothing at all on a fresh track,
		// is a refusal, which leaves a draining incumbent serving. The refusal the
		// copy holds says whether its source has no such track.
		let refused = |err: Error| asked.query.refusal().unwrap_or_else(|| err.into());
		let result = match result {
			Ok(info) => match asked.copy.poll_complete(&kio::Waiter::noop()) {
				Poll::Ready(Err(err)) if asked.copy.written() <= self.reached => Err(refused(err)),
				_ => Ok(info),
			},
			Err(err) => Err(refused(err)),
		};
		// Read after the copy's outcome: a subscriber closes a source before it fails
		// that source's copies, so a failure seen above is already reflected here.
		let closing = sources.get(&source).is_some_and(|s| s.is_closing());
		// Staged only while the track has a reader, or a read holds the finished
		// track: without one the machine will not splice, and a held copy would
		// keep the source subscribed.
		if let Ok(info) = &result
			&& (self.wanted || self.routes.ended())
		{
			self.staged = Some(Asked {
				info: Some(info.clone()),
				..asked
			});
		}
		Some(Event::TrackInfo {
			track: name.clone(),
			source,
			closing,
			result,
		})
	}

	/// `source` withdrew, which leaves a copy it accepted to its end: one still being asked
	/// answers now, though its groups may all be in flight, before the source attached next takes
	/// its place.
	fn withdrawn(
		&mut self,
		name: &track::Key,
		source: u64,
		sources: &HashMap<u64, broadcast::Consumer>,
	) -> Option<Event> {
		self.leaving = Some(source);
		if self.copy.as_ref().is_some_and(|(serving, ..)| *serving == source) {
			self.routes.withdrew();
		}
		let asked = self.query.as_mut().filter(|asked| asked.source == source)?;
		match asked
			.info
			.clone()
			.map(Ok)
			.map_or_else(|| asked.query.poll(&kio::Waiter::noop()), Poll::Ready)
		{
			Poll::Ready(Ok(info)) => self.answer(name, Ok(info), sources),
			_ => None,
		}
	}

	/// End the track: cleanly with `Ok`, or failed for good. Readers drain what the
	/// serving copy still holds. A request still waiting is refused as the failure says.
	pub(super) fn end(&mut self, result: Result<(), track::Refusal>) {
		self.ready.wake_by_ref();
		self.query = None;
		self.staged = None;
		self.copy = None;
		self.held = None;
		match std::mem::replace(&mut self.logical, Logical::Ended) {
			// Ended before any route served it: nothing to read, nor to fetch.
			Logical::Requested(request) => {
				self.routes
					.end(result.clone().map_err(|refusal| refusal.error().clone()));
				request.refuse(result.err().unwrap_or(track::Refusal::Absent));
			}
			Logical::Accepted(accepted) => {
				let result = result.map_err(|refusal| refusal.error().clone());
				match &result {
					Ok(()) => accepted.finish(),
					// A failed track refuses newcomers too, so they ask afresh.
					Err(err) => accepted.abort(err.clone()),
				};
				self.routes.end(result);
			}
			Logical::Ended => self.routes.end(result.map_err(|refusal| refusal.error().clone())),
		}
	}
}

/// The front's answer to listings of its broadcast: the serving source's listing,
/// forwarded through the front's [`broadcast::Lister`].
#[derive(Default)]
struct FrontListing {
	/// The source being read.
	source: Option<u64>,
	reader: ListingReader,
	/// The last complete inventory, including subsequent live changes.
	listed: HashSet<(broadcast::Kind, Arc<str>)>,
}

#[derive(Default)]
enum ListingReader {
	Reading {
		tracks: broadcast::Tracks,
		/// Even route news that beats a failure is reason to try the same source again.
		asked: u64,
		/// Until sync, additions are visible but belong only to this attempt.
		partial: Option<Box<PartialListing>>,
	},
	/// Wait for a route change before asking again, even if the same source wins.
	Failed { asked: u64 },
	/// A clean end waits for a different source or the front's own end.
	#[default]
	Ended,
}

struct PartialListing {
	names: HashSet<(broadcast::Kind, Arc<str>)>,
	retried: bool,
}

impl FrontListing {
	fn open(&mut self, source: Option<&broadcast::Consumer>, asked: u64, retried: bool) {
		// A closing source lists nothing more; the front moves off it soon.
		self.reader = match source.and_then(|source| source.tracks().ok()) {
			Some(tracks) => ListingReader::Reading {
				tracks,
				asked,
				partial: Some(Box::new(PartialListing {
					names: HashSet::new(),
					retried,
				})),
			},
			None => ListingReader::Ended,
		};
	}

	fn unlist(&mut self, kind: broadcast::Kind, name: Arc<str>) {
		let key = (kind, name);
		self.listed.remove(&key);
		if let ListingReader::Reading {
			partial: Some(answer), ..
		} = &mut self.reader
		{
			answer.names.remove(&key);
		}
	}

	/// An incomplete answer released its upstream slots. Keep only confirmed names
	/// so repeated failures cannot accumulate one inventory per attempt.
	fn abandon(&mut self, lister: &broadcast::Lister) {
		lister.unsync();
		if let ListingReader::Reading {
			partial: Some(partial), ..
		} = &self.reader
		{
			for (kind, name) in partial.names.difference(&self.listed) {
				let _ = lister.remove(*kind, name.clone());
			}
		}
		self.reader = ListingReader::Ended;
	}
}

/// A track the ended front left in flight, held until its last reader leaves. It
/// keeps none of the driver's wake state, which would queue its name for a driver
/// that is gone.
pub(super) struct InFlight {
	weak: track::TrackWeak,
	routes: crate::model::resume::Producer,
	/// Why the front ended, used if its pending copy cannot answer.
	end: Error,
	// Kept for its readers: the logical track, still owed an answer when the front ended
	// before the copy's info arrived, the query holding its copy, and the copy's
	// subscription, which follows their demand as it did while the front served it.
	logical: Logical,
	query: track::Resolving,
	held: Option<crate::model::resume::Held>,
}

/// Keep the query's subscription on a copy following the readers' demand, and let it go
/// with the last reader. Left behind, its first preferences would mask a later, lower
/// aggregate from the copy's source: a shorter budget, or a demoted priority. With `copy`,
/// a reader arriving subscribes it too.
fn follow_demand(
	held: &mut Option<crate::model::resume::Held>,
	copy: Option<&track::Consumer>,
	weak: &track::TrackWeak,
	routes: &crate::model::resume::Producer,
	waiter: &kio::Waiter,
) {
	if held.is_none() && copy.is_none() {
		return;
	}
	// Woken by the demand changing, which `follow` reads from each reader's own edits, whether
	// or not the logical track was accepted yet.
	weak.watch_subscription(waiter);
	match held {
		Some(hold) => {
			if !routes.follow(hold, weak) {
				*held = None;
			}
		}
		None => {
			*held = weak
				.subscription()
				.and_then(|(subscription, subscribers)| Some(routes.subscribe(copy?, subscription, subscribers)));
		}
	}
}

impl InFlight {
	/// Let go once its last reader left. Nobody reads the logical track any more, so it ends
	/// as a cancel rather than as a producer dropped unfinished.
	fn release(self) {
		self.routes.release();
		match self.logical {
			Logical::Requested(request) => request.reject(Error::Stream(crate::StreamError::Cancel)),
			Logical::Accepted(accepted) => {
				accepted.abort(Error::Stream(crate::StreamError::Cancel));
			}
			Logical::Ended => {}
		}
	}
}

/// Drives one front until it ends, then holds the tracks it left in flight until
/// their last reader leaves, or until nothing owns the origin: a reader never keeps
/// the driver from finishing.
pub(super) struct FrontServeRun {
	state: FrontRunState,
	origin: TasksWeak,
}

#[expect(clippy::large_enum_variant, reason = "a machine's enum is its storage")]
enum FrontRunState {
	/// Not polled yet: the front starts serving on its first poll, so a set that drops
	/// it unpolled never starts it.
	Start(FrontTask),
	Serve(FrontServe),
	/// Each keeps its copy for the readers still on their way, then lets go as an unread
	/// track parks, so the copy never keeps its source subscribed for nobody. Unread once
	/// is unread for good: the front closed its broadcast, which refuses every lookup, so
	/// no reader can arrive once the last one left.
	InFlight(Vec<InFlight>),
}

impl FrontServeRun {
	pub(super) fn new(task: FrontTask, origin: TasksWeak) -> Self {
		Self {
			state: FrontRunState::Start(task),
			origin,
		}
	}
}

/// A front dropped before it ended, as when its origin is torn down, ends the logical tracks it
/// was serving as closed, rather than leave them to warn as producers dropped unfinished.
impl Drop for FrontServeRun {
	fn drop(&mut self) {
		let close = |logical: &mut Logical| {
			if let Logical::Accepted(accepted) = std::mem::replace(logical, Logical::Ended) {
				accepted.abort(Error::Closed);
			}
		};
		match &mut self.state {
			FrontRunState::Start(_) => {}
			FrontRunState::Serve(serve) => {
				serve.tracks.values_mut().for_each(|io| close(&mut io.logical));
				// Closing first tells a front serving from this one that the track goes with it.
				serve.broadcast.close();
				serve.datagrams.abort(Error::Closed);
			}
			FrontRunState::InFlight(in_flight) => in_flight.iter_mut().for_each(|io| close(&mut io.logical)),
		}
	}
}

impl kio::Task for FrontServeRun {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let in_flight = loop {
			match &mut self.state {
				FrontRunState::Start(_) => {
					let FrontRunState::Start(task) =
						std::mem::replace(&mut self.state, FrontRunState::InFlight(Vec::new()))
					else {
						unreachable!("matched above");
					};
					self.state = FrontRunState::Serve(FrontServe::new(task, self.origin.clone()));
				}
				FrontRunState::Serve(serve) => {
					let in_flight = ready!(serve.poll(waiter));
					self.state = FrontRunState::InFlight(in_flight);
				}
				FrontRunState::InFlight(in_flight) => break in_flight,
			}
		};
		// Dropped without a release, so a reader on its way keeps the copy; it stays held
		// only while the logical track's state does, for an origin nobody owns.
		if self.origin.poll_orphaned(waiter).is_ready() {
			for io in in_flight.iter_mut() {
				if let Logical::Requested(_) = io.logical
					&& let Logical::Requested(request) = std::mem::replace(&mut io.logical, Logical::Ended)
				{
					request.reject(io.end.clone());
				}
			}
			return Poll::Ready(());
		}
		for mut io in std::mem::take(in_flight) {
			if let Logical::Requested(request) = &mut io.logical {
				request.watch_subscription(waiter);
				match io.query.poll_ok(waiter) {
					Poll::Ready(Ok(info)) => io.logical.accept(info),
					Poll::Ready(Err(err)) => {
						// No metadata ever arrived: a lost route cannot answer the request.
						let refusal = match err.retryable() {
							true => io.end.clone().into(),
							false => io.query.refusal().unwrap_or_else(|| err.into()),
						};
						io.routes.end(Err(refusal.error().clone()));
						if let Logical::Requested(request) = std::mem::replace(&mut io.logical, Logical::Ended) {
							request.refuse(refusal);
						}
						continue;
					}
					Poll::Pending => {}
				}
			}
			follow_demand(&mut io.held, None, &io.weak, &io.routes, waiter);
			match io.weak.poll_unwanted(waiter) {
				Poll::Pending => in_flight.push(io),
				Poll::Ready(_) => io.release(),
			}
		}
		match in_flight.is_empty() {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
	}
}

/// Whether a broadcast published on this origin under another identity than `identity` wins
/// `path`: a claim of `identity` is then asked only by a request pinned to it, which it cannot
/// answer without starting a second stream there.
pub(super) fn publishes(table: &OriginState, path: &Path, identity: &Identity) -> bool {
	table
		.best_route(path, Horizon::default(), &HashSet::new(), |_| true)
		.is_some_and(|winner| winner.local && winner.identity != *identity)
}

/// The route a front may serve from. `resolved` is the identity the front first
/// resolved, once it has. Its routes serve one continuous key space, so any of them
/// at its newest epoch may take over. The front stays until those routes go, even once
/// another identity wins the path: its subscriptions are sticky, and new requests
/// resolve the winner on a fresh front.
pub(super) fn pick<'a>(
	table: &'a OriginState,
	path: &Path,
	horizon: Horizon,
	front: &Front,
	resolved: Option<&Identity>,
) -> Option<&'a RouteEntry> {
	let excluded = front.excluded_routes();
	match resolved {
		None => table.best_route(path, horizon, excluded, |_| true),
		Some(identity) => table.routes.best_of(path, horizon, excluded, identity),
	}
}

/// What [`FrontServe::poll_step`] returns: one thing that happened.
enum FrontStep {
	/// Boxed, as it dwarfs every other step.
	Assigned(Box<(track::RouteRequest, crate::model::resume::Producer)>),
	Resolved(Result<broadcast::Consumer, Error>),
	SourceClosed(u64),
	Info(track::Key, u64, Result<track::Info, Error>),
	Ended(track::Key, u64, Result<(), Error>, bool),
	Demand(track::Key),
	Holders,
	/// The broadcast closed: nobody can hold it again.
	Closed,
	Deadline,
	Table,
	/// Someone lists the broadcast, or the serving source changed: read its listing.
	Listing,
	/// Nobody lists the broadcast any more.
	Unlisted,
	Listed(Result<Option<broadcast::TracksUpdate>, Error>),
	/// The request through an alternate route resolved.
	AlternateResolved(u64, Result<broadcast::Consumer, Error>),
	/// A track's standby concluded.
	Standby(track::Key, crate::model::standby::Verdict),
	/// A track's standby examined the route it watches for the judge's sweep: on to the next.
	Sweep(track::Key),
}

/// What asking a route for the front's path came to at once.
pub(super) enum Ask {
	/// A source, with the route's identity and epoch when asked.
	Source(broadcast::Consumer, (Identity, u64)),
	/// The route left the table or stopped serving: its refusal speaks for nobody.
	Missing,
	/// The route cannot serve, though it stands.
	Refused,
	/// Its claimant is asked; the answer arrives on the request.
	Pending(FrontUpstream),
}

/// Ask `route` for `path`: a source it already serves, or a request to its claimant. A route that
/// materialized the path attaches without another round trip.
pub(super) fn ask(shared: &kio::Shared<SendCell<OriginState>>, path: &Path, route: u64) -> Ask {
	// The entry and what it serves.
	let (found, published) = {
		let table = shared.read();
		let found = table
			.routes
			.covering(path)
			.find(|entry| entry.id == route && entry.live())
			.map(|entry| {
				let identity = (entry.identity.clone(), entry.epoch);
				(entry.source.clone(), entry.server.clone(), identity)
			});
		let published = found
			.as_ref()
			.is_some_and(|(_, _, (identity, _))| publishes(&table, path, identity));
		(found, published)
	};
	let Some((source, server, identity)) = found else {
		return Ask::Missing;
	};
	if let Some(source) = source {
		return Ask::Source(source, identity);
	}
	let Some(server) = server else {
		return Ask::Refused;
	};
	let mut serve = server.lock();
	// Retracted under us, its handler dropped while the announcement stands, or an
	// application claim asked while a broadcast this origin publishes wins the path (see
	// [`Claim::poll_requested`]): it cannot serve. A retraction leaves the table before it
	// closes the server, so the table tells it apart.
	if serve.closed || (serve.publishing && published) {
		return Ask::Refused;
	}
	// A source this route already materialized for the path attaches without another
	// upstream round trip. Its session retires a source nothing holds, atomically with this
	// mint, so one found closed is gone and the route is asked afresh.
	if let Some(source) = serve
		.served
		.get(path)
		.map(|weak| weak.consume())
		.filter(|source| !source.is_closed())
	{
		drop(serve);
		return Ask::Source(source, identity);
	}
	// A request nobody waits on any more is final: its claimant may already be skipping it,
	// so ask afresh rather than revive it. `join` refuses atomically, since its last reader
	// leaves outside this lock.
	let pending = match serve.requests.join(path).map(|producer| producer.join()) {
		Some(Some(consumer)) => consumer,
		stale => {
			if stale.is_some() {
				serve.requests.take(path);
			}
			let producer = kio::Producer::<PendingBroadcast>::default();
			let consumer = producer.consume();
			match serve.requests.insert(path.clone(), producer) {
				Ok(()) => consumer,
				// No live handler behind the route: it cannot serve, whatever the table says.
				Err(_) => return Ask::Refused,
			}
		}
	};
	Ask::Pending(FrontUpstream {
		route,
		asked: identity,
		pending,
		renewals: serve.renewals.clone(),
		asked_renewals: serve.renewals.load(Ordering::Acquire),
	})
}

/// The candidate the machine knows `entry` by.
pub(super) fn candidate(entry: &RouteEntry) -> Candidate {
	Candidate {
		route: entry.id,
		local: entry.local,
		carried: !entry.identity.is_minted(),
		claim: entry.node.is_some(),
		draining: entry.draining,
	}
}

/// A front's in-flight upstream request.
pub(super) struct FrontUpstream {
	pub(super) route: u64,
	/// The route's identity and epoch when asked.
	pub(super) asked: (Identity, u64),
	pub(super) pending: kio::Consumer<PendingBroadcast>,
	/// The queue's [`ServeState::renewals`], and its count when asked: a renewal
	/// since released the request, whatever it resolved to and whenever.
	pub(super) renewals: Arc<AtomicU64>,
	pub(super) asked_renewals: u64,
}

/// Feeds the world's events to a [`Front`] and performs the actions it returns,
/// until the front ends; resolves to the tracks it ended in flight. The decisions live
/// in the machine; this only waits and executes, so nothing here decides anything
/// twice.
///
/// Declared in drop order: the state the front builds goes before the task's handles it
/// is built from, the newest first.
pub(super) struct FrontServe {
	/// The current wait's waiter. Each wait gets a fresh one: a reused waiter keeps the
	/// registrations an earlier wait left, which wake the front spuriously.
	park: kio::Park,
	/// Once the front picks a route a session received, it asks sessions to keep
	/// discovering its path for as long as it lives, so the route outlives whatever
	/// reader found it, such as a listing that has since closed.
	discovered: Option<Interest>,
	pub(super) events: VecDeque<Event>,
	/// Whether a consumer held the broadcast as of the last edge fed to the machine,
	/// starting with the request that minted the front.
	held: bool,
	/// What the front first resolved; see [`pick`].
	resolved: Option<Identity>,
	/// The watch generation the last selection saw.
	seen: u64,
	deadline: crate::clock::Deadline,
	ready: kio::Queue<track::Key>,
	tracks: HashMap<track::Key, TrackIo>,
	upstream: Option<FrontUpstream>,
	/// The requests in flight through alternate routes, by route.
	alternate_upstreams: HashMap<u64, FrontUpstream>,
	/// The alternates last fed to the machine, and those a selection found changed since.
	alternates: (Vec<Candidate>, Option<Vec<Candidate>>),
	/// The front's place with the judge of the identity it resolved, once it joined one: only
	/// with standbys on, for a front no request pinned. See [`crate::model::rival`].
	judging: Option<Judging>,
	/// Where a judge the front starts runs.
	tasks: TasksWeak,
	next_source: u64,
	/// The identity and epoch each source's route served when it was asked: what its
	/// content is from.
	identities: HashMap<u64, (Identity, u64)>,
	sources: HashMap<u64, broadcast::Consumer>,
	front: Front,
	listing: Option<FrontListing>,
	lister: broadcast::Lister,
	/// The front serves its broadcast on demand: every track a reader names is
	/// handed here, and its readers read it from whichever source serves the path.
	dynamic: broadcast::Requests,
	timers: Deadlines,
	request: kio::Producer<PendingFront>,
	watch: Watch,
	pin: Option<Identity>,
	horizon: Horizon,
	path: Path,
	broadcast: broadcast::Producer,
	shared: kio::Shared<SendCell<OriginState>>,
	/// The front's datagram readers, moved to each source it serves from.
	datagrams: crate::datagram::Front,
}

/// The copy of `key` a front's source serves: its metadata copy where it keeps one apart,
/// and otherwise its payload copy, whose headers a metadata reader takes.
pub(super) fn source_track(
	source: &broadcast::Consumer,
	key: &track::Key,
) -> Result<track::Consumer, broadcast::Unserved> {
	source.lookup(&key.name, key.meta)
}

impl FrontServe {
	pub(super) fn new(task: FrontTask, tasks: TasksWeak) -> Self {
		let FrontTask {
			shared,
			broadcast,
			path,
			horizon,
			pin,
			watch,
			request,
			timers,
		} = task;
		let dynamic = broadcast.requests();
		let lister = dynamic
			.lister()
			.expect("only the front answers its broadcast's listings");
		let deadline = crate::clock::Deadline::new(&timers);
		let standby = shared.read().standby;
		let datagrams = crate::datagram::Front::default();
		broadcast.route_datagrams(datagrams.clone());
		let mut serve = Self {
			park: kio::Park::default(),
			discovered: None,
			events: VecDeque::new(),
			held: true,
			resolved: None,
			seen: 0,
			deadline,
			ready: kio::Queue::new(),
			tracks: HashMap::new(),
			upstream: None,
			alternate_upstreams: HashMap::new(),
			alternates: (Vec::new(), None),
			judging: None,
			tasks,
			next_source: 0,
			identities: HashMap::new(),
			sources: HashMap::new(),
			front: Front::new(track::IDLE_LINGER).with_standby(standby),
			listing: None,
			lister,
			dynamic,
			timers,
			request,
			watch,
			pin,
			horizon,
			path,
			broadcast,
			shared,
			datagrams,
		};
		let event = serve.select();
		serve.events.push_back(event);
		serve
	}

	/// Read the table for the machine: the best route and whether
	/// the serving source is on its way out. Also what the watch wakes for.
	pub(super) fn select(&mut self) -> Event {
		let mut table = self.shared.lock();
		if table.closed {
			return Event::Closed;
		}
		// Read alongside the decision, under the lock a poke takes first.
		self.seen = self.watch.seen();
		self.front.retain_routes(|route| table.routes.covers(&self.path, route));
		let best = pick(
			&table,
			&self.path,
			self.horizon,
			&self.front,
			self.resolved.as_ref().or(self.pin.as_ref()),
		);
		// Under the table's lock, which a request reads it under too: a request that
		// sees another winner from here on mints its own front rather than join this one.
		if self.resolved.is_none()
			&& let Some(entry) = best
			&& let Ok(mut pending) = self.request.write()
			&& let PendingFront::Selected(selected) = &*pending
			&& (selected.0 != entry.identity || selected.1 != entry.epoch)
		{
			*pending = PendingFront::Selected(Incarnation(entry.identity.clone(), entry.epoch));
		}
		// Whether another identity than the front's wins the path, through every route this
		// origin holds: a request naming the claim's node still resolves the winner on its own
		// front. A pinned front serves the identity its requests named, so another winning
		// supersedes it too. The front's own horizon may hide the winner, as from a peer or an
		// upstream that holds it itself, which then resolves it on a front of its own once the
		// refusal reaches it. A reader no route ever brings the winner to, such as an upstream
		// when the winner came from another, still gets the claim's refusal: nothing else of the
		// claim's identity will answer, so it ends rather than parks.
		let superseded = (self.resolved.as_ref().or(self.pin.as_ref())).is_some_and(|identity| {
			table
				.best_route(&self.path, Horizon::default(), &HashSet::new(), |_| true)
				.is_some_and(|winner| winner.identity != *identity)
		});
		// Only a received route carries a hop chain or a claiming node: a local one needs
		// no discovery.
		let received = best.is_some_and(|entry| !entry.hops.is_empty() || entry.node.is_some());
		// The other routes of the identity, which the tracks' standbys watch: only with standbys
		// on, once the front resolved an identity that promises one key space across routes.
		if self.front.standby()
			&& let Some(identity) = self.resolved.as_ref().filter(|identity| !identity.is_minted())
		{
			let best = best.map(|entry| entry.id);
			let alternates: Vec<Candidate> = (table.routes)
				.ranked(&self.path, self.horizon, self.front.excluded_routes(), identity)
				.into_iter()
				.filter(|entry| Some(entry.id) != best)
				.map(candidate)
				.collect();
			if alternates != self.alternates.0 {
				self.alternates.1 = Some(alternates);
			}
		}
		let best = best.map(candidate);
		// No candidate irreversibly ends this front, unless it waits on a claim. Leave the
		// cache under the same lock a lookup takes, before a route can return and a newcomer
		// join the broadcast the end actions are about to close. Existing requesters keep
		// their original verdict.
		if best.is_none() && !self.front.waiting() {
			table
				.fronts
				.remove_if(&(self.path.clone(), self.horizon, self.pin.clone()), |front| {
					front.request.is_clone(&self.request)
				});
		}
		let serving_closing = self
			.front
			.serving()
			.and_then(|id| self.sources.get(&id))
			.is_some_and(|source| source.is_closing());
		drop(table);
		if received && self.discovered.is_none() {
			let mut table = self.shared.lock();
			self.discovered = Some(Interest::new(&mut table, &self.shared, self.path.clone()));
		}
		Event::Selected {
			best,
			serving_closing,
			superseded,
		}
	}

	/// Let `name` go from the judge, a payload track the front forgot or replaced: a metadata
	/// track is never a probe, and its payload track stays one.
	fn retire_probe(&self, name: &track::Key) {
		if let Some(judging) = &self.judging
			&& !name.meta
		{
			judging.remove(&name.name);
		}
	}

	/// Join the judge of the identity the front resolved at its path, starting one if none runs:
	/// only with standbys on, for a front no request pinned, since a verdict moves the requests
	/// that resolve the path, not those naming an identity. See [`crate::model::rival`].
	fn join_judge(&mut self) {
		if self.judging.is_some() || !self.front.standby() || self.pin.is_some() {
			return;
		}
		let Some(identity) = self.resolved.clone() else { return };
		let mut table = self.shared.lock();
		if table.closed {
			return;
		}
		let key = (self.path.clone(), identity);
		let (probes, task) = match table.judges.get(&key).and_then(kio::Weak::upgrade) {
			Some(probes) => (probes, None),
			None => {
				let probes = kio::Producer::<Probes>::default();
				table.judges.insert(key.clone(), probes.downgrade());
				let watch = table.watch(&self.shared, &self.path);
				let (path, identity) = key;
				let task = JudgeTask {
					shared: self.shared.clone(),
					path,
					identity,
					probes: probes.consume(),
					watch,
					seen: 0,
					timers: self.timers.clone(),
					horizons: Vec::new(),
					pass: VecDeque::new(),
					turned: false,
					doublings: 0,
					rival: None,
					heard: HashMap::new(),
					sweep: (None, 0),
					quiet: crate::clock::Deadline::new(&self.timers),
				};
				(probes, Some(task))
			}
		};
		drop(table);
		// Outside the table's lock: a set already gone drops the task, which takes it.
		if let Some(task) = task {
			self.tasks.push(task);
		}
		let front = match probes.write() {
			Ok(mut state) => {
				state.next.0 += 1;
				state.next.0
			}
			Err(_) => return,
		};
		self.judging = Some(Judging { probes, front });
		// Each read payload track registers as it looks again.
		self.tracks.values().for_each(|io| io.ready.wake_by_ref());
	}

	/// Whether a route's refusal is the answer: only the current winner speaks for the
	/// path. A retraction resolves like a rejection, and a route beaten while its
	/// request was pending speaks for nobody, so either one re-selects instead.
	fn standing(&self, route: u64) -> bool {
		let table = self.shared.read();
		pick(
			&table,
			&self.path,
			self.horizon,
			&self.front,
			self.resolved.as_ref().or(self.pin.as_ref()),
		)
		.is_some_and(|best| best.id == route)
	}

	/// Whether an answer `route` gave for `asked` (an identity and its epoch) would serve
	/// another identity than the front's, or an epoch of it that no longer stands: the route
	/// has since moved off it, before the front resolved another identity won the path while
	/// the request was in flight, or a higher epoch of the route's claim did, including one
	/// that replaced the route in the table.
	fn stale(&self, route: u64, asked: &(Identity, u64)) -> bool {
		let table = self.shared.read();
		let entry = table.routes.covering(&self.path).find(|entry| entry.id == route);
		if let Some(entry) = entry
			&& (entry.identity != asked.0 || self.resolved.as_ref().is_some_and(|resolved| *resolved != asked.0))
		{
			return true;
		}
		let best = pick(
			&table,
			&self.path,
			self.horizon,
			&self.front,
			self.resolved.as_ref().or(self.pin.as_ref()),
		);
		best.is_some_and(|best| match entry {
			Some(entry) => best.identity != asked.0 || (best.claimed() == entry.claimed() && best.epoch > entry.epoch),
			// The route left the table: its answer still serves its identity, unless another
			// identity or a higher epoch of it wins now.
			None => best.identity != asked.0 || best.epoch > asked.1,
		})
	}

	/// Ask `route` for the front's path: a source it already serves, or a request to its
	/// claimant. A route that materialized the path attaches without another round trip.
	fn ask(&self, route: u64) -> Ask {
		ask(&self.shared, &self.path, route)
	}
	/// Register `source`, from the route's `identity` and epoch when asked, under a fresh id.
	fn register(&mut self, source: broadcast::Consumer, identity: (Identity, u64)) -> u64 {
		let id = self.next_source;
		self.next_source += 1;
		self.sources.insert(id, source);
		self.identities.insert(id, identity);
		id
	}

	/// What the serving source is to the front's datagram readers, if one serves.
	fn datagram_source(&self) -> Option<crate::datagram::Source> {
		let broadcast = self.sources.get(&self.front.serving()?)?.clone();
		let candidate = self.front.serving_candidate()?;
		Some(crate::datagram::Source {
			broadcast,
			local: candidate.local,
			carried: candidate.carried,
			claim: candidate.claim,
		})
	}

	/// Whether an answer the alternate `route` gave for `asked` would serve another identity
	/// than the front's: the route moved off it, or the front resolved another.
	fn alternate_stale(&self, route: u64, asked: &(Identity, u64)) -> bool {
		let table = self.shared.read();
		let entry = table.routes.covering(&self.path).find(|entry| entry.id == route);
		entry.is_none_or(|entry| entry.identity != asked.0)
			|| self.resolved.as_ref().is_some_and(|resolved| *resolved != asked.0)
	}

	/// Wait for the next thing to happen, the one place the front parks.
	fn poll_step(&mut self, waiter: &kio::Waiter) -> Poll<FrontStep> {
		if let Poll::Ready(Ok(request)) = self.dynamic.poll_routed(waiter) {
			return Poll::Ready(FrontStep::Assigned(Box::new(request)));
		}
		if let Some(upstream) = &self.upstream
			&& let Poll::Ready(result) = upstream.pending.poll(waiter, |p| match &p.resolved {
				Some(result) => Poll::Ready(result.clone()),
				None => Poll::Pending,
			}) {
			return Poll::Ready(FrontStep::Resolved(match result {
				Ok(resolved) => resolved,
				// The queue died unresolved (its handler dropped): the route
				// could not serve.
				Err(_closed) => Err(Error::Stream(crate::StreamError::Unroutable)),
			}));
		}
		for (route, upstream) in &self.alternate_upstreams {
			if let Poll::Ready(result) = upstream.pending.poll(waiter, |p| match &p.resolved {
				Some(result) => Poll::Ready(result.clone()),
				None => Poll::Pending,
			}) {
				return Poll::Ready(FrontStep::AlternateResolved(
					*route,
					result.unwrap_or(Err(Error::Stream(crate::StreamError::Unroutable))),
				));
			}
		}
		for id in self.front.alternate_sources() {
			if self
				.sources
				.get(&id)
				.is_some_and(|source| source.poll_closed(waiter).is_ready())
			{
				return Poll::Ready(FrontStep::SourceClosed(id));
			}
		}
		// The listing first: a source ends its listing before it closes, so this forwards
		// the tracks it finished last before its close detaches it.
		match &mut self.listing {
			None => {
				if self.front.serving().is_some() && matches!(self.lister.poll_wanted(waiter), Poll::Ready(Ok(()))) {
					return Poll::Ready(FrontStep::Listing);
				}
			}
			Some(state) => {
				if self.lister.poll_unwanted(waiter).is_ready() {
					return Poll::Ready(FrontStep::Unlisted);
				}
				if state.source != self.front.serving()
					|| matches!(state.reader, ListingReader::Failed { asked } if asked != self.front.news())
				{
					return Poll::Ready(FrontStep::Listing);
				}
				if let ListingReader::Reading { tracks, .. } = &mut state.reader
					&& let Poll::Ready(result) = tracks.poll_next_update(waiter)
				{
					return Poll::Ready(FrontStep::Listed(result));
				}
			}
		}
		if let Some(id) = self.front.serving()
			&& let Some(source) = self.sources.get(&id)
			&& source.poll_closed(waiter).is_ready()
		{
			return Poll::Ready(FrontStep::SourceClosed(id));
		}
		while let Poll::Ready(Ok(name)) = self.ready.poll_pop(waiter) {
			let Some(io) = self.tracks.get_mut(&name) else { continue };
			io.ready.popped();
			let waker = Waker::from(io.ready.clone());
			let step = io.park.poll(&Context::from_waker(&waker), |waiter| {
				if let Some(asked) = &mut io.query {
					if asked.info.is_none()
						&& let Poll::Ready(result) = asked.query.poll(waiter)
					{
						match result {
							Ok(info) => asked.info = Some(info),
							Err(err) => return Poll::Ready(FrontStep::Info(name.clone(), asked.source, Err(err))),
						}
					}
					// An awaited copy follows the readers, or it may never send the group
					// they now want. That holds before its info too: a subscription joining
					// after the query went out (a bounded one sent with its info request)
					// reaches the copy now, not only once the info it waits on arrives. The
					// readers of an ended track stay on the copy it ended on, so one rerouted
					// for its group reads subscribes nothing.
					if !matches!(io.logical, Logical::Ended) {
						follow_demand(&mut asked.sub, Some(&asked.copy), &io.weak, &io.routes, waiter);
					}
					// While another copy may still deliver, a matching replacement answers only
					// once it delivers or ends: one failing first refuses, and that copy keeps
					// serving. Different metadata is refused at once. With no groups requested,
					// info suffices. A fetch, an ended track's group read, or a reader whose
					// ranges all end below the resume point may need this route to recover a
					// group, but will never cause a delivery on the query's subscription.
					//
					// While a withdrawn copy still runs to its end, a fallback holding
					// only what the track already got must make progress before taking
					// over live demand. Its session may be silent.
					let past = (io.copy.as_ref())
						.filter(|(source, copy, _)| {
							io.leaving == Some(*source) && asked.written <= io.passed.max(copy.written())
						})
						.and(asked.written);
					// A copy that completes ends the track instead, below.
					let gone = (io.copy.as_ref())
						.is_none_or(|(_, copy, _)| matches!(copy.poll_complete(waiter), Poll::Ready(Err(_))));
					if let Some(info) = &asked.info
						&& (matches!(io.logical, Logical::Ended)
							|| gone || matches!(&io.logical, Logical::Accepted(accepted) if accepted.info() != info)
							|| asked.sub.as_ref().is_none_or(|held| !held.wants_groups())
							|| asked.copy.poll_past(past, waiter).is_ready()
							|| asked.copy.poll_complete(waiter).is_ready())
					{
						return Poll::Ready(FrontStep::Info(name.clone(), asked.source, Ok(info.clone())));
					}
				}
				follow_demand(&mut io.held, None, &io.weak, &io.routes, waiter);
				// Settled once the copy closes: a group still open below a declared end is
				// owed until then, and a session closing first means it never came.
				if let Some((source, copy, _)) = &io.copy
					&& copy.poll_closed(waiter).is_ready()
				{
					let result = match copy.poll_complete(&kio::Waiter::noop()) {
						Poll::Ready(result) => result,
						Poll::Pending => {
							// A channel cannot reopen after poll_closed reported its end.
							debug_assert!(false, "closed copy did not report completion");
							Err(Error::Stream(crate::StreamError::Cancel))
						}
					};
					let delivered = copy.written() > io.reached;
					return Poll::Ready(FrontStep::Ended(name.clone(), *source, result, delivered));
				}
				// The readers' budget as it stands, which their edits move. Only a payload
				// subscription opens a standby or makes the track a probe of the judge: a fetch or a
				// downstream standby's info lookup holds the track without one, and gets neither,
				// and a metadata track never has a standby.
				let widest = match (&io.watch, &self.judging) {
					(None, None) => None,
					(None, Some(_)) if name.meta => None,
					_ => io.weak.poll_budget(waiter),
				};
				let copy = io.copy.as_ref().map(|(_, copy, _)| copy);
				let standby = match (&mut io.watch, widest) {
					(None, _) => None,
					(Some(watch), None) => {
						watch.standby = None;
						None
					}
					(Some(watch), Some(widest)) => {
						let budget = crate::model::standby::budget(widest);
						let standby = match &mut watch.standby {
							Some(standby) => standby,
							None => watch
								.standby
								.insert(watch.open(&name, &self.sources, budget, &self.timers)),
						};
						// What it reported so far, so the sweep sees a frame owed as soon as it arrived.
						standby.observe(copy, budget, waiter);
						let watched = crate::model::rival::Watched {
							route: watch.route,
							sent: watch.sent,
							accepted: standby.accepted(),
						};
						Some((watched, standby))
					}
				};
				// Before the standby's verdict, so a route it watched a full budget counts before
				// its own patience moves it on: the sweep the judge asked of it.
				if io.sweep.sync()
					&& let Some(widest) = widest
					&& !name.meta
				{
					let owes = standby.as_ref().is_some_and(|(_, standby)| standby.owes());
					let watching = standby.as_ref().map(|(watched, _)| *watched);
					let routes = self.front.standby_candidates(&name);
					let budget = crate::model::standby::budget(widest);
					if (io
						.sweep
						.poll_move(&routes, watching, owes, budget, &self.timers, waiter))
					.is_ready()
					{
						return Poll::Ready(FrontStep::Sweep(name.clone()));
					}
				}
				if let Some((watched, standby)) = standby
					&& let Some(widest) = widest
				{
					let budget = crate::model::standby::budget(widest);
					// While a sweep waits for the route to answer, the standby stays there that long.
					let settle = (io.sweep.examining() && watched.accepted.is_none())
						.then(|| watched.sent.saturating_add(crate::model::rival::setup(budget)));
					if let Poll::Ready(verdict) = standby.poll(copy, budget, settle, waiter) {
						return Poll::Ready(FrontStep::Standby(name.clone(), verdict));
					}
				}
				// After the standby, as it stands once it read its reports.
				if let Some(judging) = &self.judging
					&& !name.meta
				{
					let probe = widest.map(|_| {
						let owes = (io.watch.as_ref())
							.and_then(|watch| watch.standby.as_ref())
							.is_some_and(crate::model::standby::Standby::owes);
						(io.copy.as_ref().map(|(_, copy, _)| copy), owes, io.sweep.swept())
					});
					judging.sync(&name.name, (&io.weak, &io.sweep.asked, &io.ready), self.horizon, probe);
				}
				// Watch the demand edge in whichever direction is unmet (`TrackIo::read`).
				// Only `Pending` parks, so an answer steps and the handler looks again,
				// polling anew when nothing changed. Any other closed track is unread: it owes
				// one `Unwanted` if recorded read, and is no edge after.
				let edge = match (io.routes.moves(), io.wanted) {
					(true, wanted) => io.weak.poll_held_changed(waiter, wanted).is_ready(),
					(false, true) => io.weak.poll_unwanted(waiter).is_ready(),
					(false, false) => matches!(io.weak.poll_wanted(waiter), Poll::Ready(Ok(()))),
				};
				if edge {
					return Poll::Ready(FrontStep::Demand(name.clone()));
				}
				Poll::Pending
			});
			if let Poll::Ready(step) = step {
				// A ready answer did not park on its next edge. Revisit this track
				// once the machine has consumed the event and applied its actions.
				io.ready.wake_by_ref();
				return Poll::Ready(step);
			}
		}
		// The same for whoever holds the broadcast itself.
		let edge = match self.held {
			true => self.broadcast.poll_unheld(waiter),
			false => self.broadcast.poll_held(waiter),
		};
		match edge {
			Poll::Ready(Ok(())) => return Poll::Ready(FrontStep::Holders),
			// Answers at once from here on, so it must end the front, not be polled again.
			Poll::Ready(Err(_)) => return Poll::Ready(FrontStep::Closed),
			Poll::Pending => {}
		}
		if self.deadline.poll(waiter).is_ready() {
			return Poll::Ready(FrontStep::Deadline);
		}
		self.watch.poll_changed(waiter, self.seen).map(|()| FrontStep::Table)
	}
}

impl kio::Task for FrontServe {
	type Output = Vec<InFlight>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Vec<InFlight>> {
		loop {
			while let Some(event) = self.events.pop_front() {
				let refused = matches!(
					&event,
					Event::Resolved {
						result: Err(Refusal { standing: true, .. }),
						..
					}
				);
				let answered = match &event {
					Event::TrackInfo { track, source, .. } => Some((track.clone(), *source)),
					_ => None,
				};
				// Every transition, for telling how a front ended a track in a run that failed.
				let traced = tracing::enabled!(tracing::Level::DEBUG).then(|| format!("{event:?}"));
				let selected = matches!(event, Event::Selected { .. });
				let news = self.front.news();
				let previous = self.front.serving();
				let asked = self.front.asking();
				let mut moved: Vec<track::Key> = event.track().cloned().into_iter().collect();
				let actions = self.front.step(event);
				let serving = self.front.serving();
				let switched = serving != previous
					|| self.front.asking() != asked
					|| actions.iter().any(|action| matches!(action, Action::Detach { .. }));
				moved.extend(actions.iter().filter_map(Action::moves).cloned());
				if serving != previous {
					// Before Resolve exposes the broadcast. Losing the source parks its readers
					// below, once no event left may end the front instead.
					if let Some(source) = self.datagram_source() {
						self.datagrams.serve(Some(source), self.front.claim_lost());
					}
					if self.resolved.is_some()
						&& let Ok(mut pending) = self.request.write()
						&& let PendingFront::Serving(last) | PendingFront::Detached(last) = &*pending
					{
						*pending = match serving.and_then(|id| self.identities.get(&id)) {
							Some((_, epoch)) => PendingFront::Serving(Incarnation(last.0.clone(), *epoch)),
							None => PendingFront::Detached(last.clone()),
						};
					}
				}
				if selected {
					let stands = serving.is_some() && serving == previous && self.front.asking().is_none();
					self.datagrams.selected(self.front.claim_lost(), stands);
				}
				// The table moved while the serving route still wins: news for every group
				// waiting on a route that lost it.
				if self.front.news() != news {
					for io in self.tracks.values() {
						io.routes.news();
					}
				}
				if let Some(event) = traced {
					tracing::debug!(path = %self.path, %event, ?actions, "front step");
				}
				if selected && let Some(routes) = self.alternates.1.take() {
					self.alternates.0 = routes.clone();
					self.events.push_front(Event::Alternates { routes });
					// Each probe tells the judge how many routes its standby takes turns on.
					if self.judging.is_some() {
						self.tracks.values().for_each(|io| io.ready.wake_by_ref());
					}
				}
				for action in actions {
					match action {
						Action::Reselect => {
							let event = self.select();
							self.events.push_back(event);
						}
						Action::Request { route } => {
							let event = match self.ask(route) {
								Ask::Source(source, identity) => Event::Resolved {
									route,
									result: Ok(self.register(source, identity)),
								},
								Ask::Missing => Event::Resolved {
									route,
									result: Err(Refusal {
										err: Error::Stream(crate::StreamError::Unroutable),
										standing: false,
									}),
								},
								Ask::Refused => Event::Resolved {
									route,
									result: Err(Refusal {
										err: Error::Stream(crate::StreamError::Unroutable),
										standing: self.standing(route),
									}),
								},
								Ask::Pending(upstream) => {
									self.upstream = Some(upstream);
									continue;
								}
							};
							self.events.push_back(event);
						}
						Action::RequestAlternate { route } => {
							let result = match self.ask(route) {
								Ask::Source(source, identity) => Ok(self.register(source, identity)),
								Ask::Missing | Ask::Refused => Err(Error::Stream(crate::StreamError::Unroutable)),
								Ask::Pending(upstream) => {
									self.alternate_upstreams.insert(route, upstream);
									continue;
								}
							};
							self.events.push_back(Event::AlternateResolved { route, result });
						}
						Action::Watch {
							track: name,
							route,
							source,
							patience,
						} => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							// The route answering keeps the time the standby was sent there.
							let sent = (io.watch.as_ref())
								.filter(|watch| watch.route == route)
								.map_or_else(|| self.timers.now(), |watch| watch.sent);
							io.watch = Some(Watching {
								route,
								sent,
								source,
								patience,
								standby: None,
							});
						}
						Action::Unwatch { track: name } => {
							if let Some(io) = self.tracks.get_mut(&name) {
								// Its standby owes nothing from here on, which its probe tells.
								io.ready.wake_by_ref();
								io.watch = None;
							}
						}
						Action::Detach { source, drain } => {
							self.sources.remove(&source);
							self.identities.remove(&source);
							for (name, io) in &mut self.tracks {
								if drain {
									self.events.extend(io.withdrawn(name, source, &self.sources));
								}
								if !drain && io.query.as_ref().is_some_and(|asked| asked.source == source) {
									io.query = None;
								}
								if !drain && io.staged.as_ref().is_some_and(|asked| asked.source == source) {
									io.staged = None;
								}
								// Any source leaving is rare: drop every parked shortcut rather
								// than track which source each came from.
								io.routes.unpark();
							}
						}
						Action::Resolve => {
							// The broadcast is whatever its first source serves, from the identity
							// its route had when asked.
							let Some(source) = self.front.serving() else {
								continue;
							};
							let Some((identity, epoch)) = self.identities.get(&source).cloned() else {
								continue;
							};
							self.resolved = Some(identity.clone());
							if let Ok(mut pending) = self.request.write()
								&& matches!(*pending, PendingFront::Selected(_))
							{
								*pending = PendingFront::Serving(Incarnation(identity, epoch));
							}
							// The identity names the routes standbys watch, which a selection
							// before it could not: read them now, not on the table's next change.
							if self.front.standby() {
								self.join_judge();
								let event = self.select();
								self.events.push_back(event);
							}
						}
						Action::Query { track: name, source } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							let closing = self.sources.get(&source).is_some_and(|s| s.is_closing());
							match self.sources.get(&source).map(|s| source_track(s, &name)) {
								Some(Ok(lookup)) => {
									// Subscribe before the query exposes upstream demand, and query
									// that same identity even if the broadcast changes meanwhile.
									let sub = io
										.weak
										.subscription()
										.map(|(demand, subscribers)| io.routes.subscribe(&lookup, demand, subscribers));
									let query = match &sub {
										Some(sub) => sub.info(),
										None => lookup.info().into_inner(),
									};
									let copy = query.track();
									io.query = Some(Asked {
										source,
										written: copy.written(),
										staged: io.routes.stage(copy.clone()),
										copy,
										query,
										info: None,
										sub,
									});
								}
								Some(Err(unserved)) => self.events.push_back(Event::TrackInfo {
									track: name,
									source,
									closing,
									result: Err(unserved.into()),
								}),
								None => {}
							}
						}
						Action::Reroute { track: name, source } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							// Nothing reads it any more, so nothing would continue on the copy.
							if !io.weak.is_held() {
								continue;
							}
							io.ready.wake_by_ref();
							let closing = self.sources.get(&source).is_some_and(|s| s.is_closing());
							let lookup = match self.sources.get(&source).map(|s| source_track(s, &name)) {
								Some(Ok(lookup)) => lookup,
								// Refused before any lookup, as a query would be: the front judges
								// it the same way, so a held fetch is not left waiting on it.
								Some(Err(unserved)) => {
									self.events.push_back(Event::TrackInfo {
										track: name,
										source,
										closing,
										result: Err(unserved.into()),
									});
									continue;
								}
								None => continue,
							};
							// No subscription: the track is over, and a read that continues on the
							// copy asks it for what it needs.
							let query = lookup.info().into_inner();
							let copy = query.track();
							io.query = Some(Asked {
								source,
								written: copy.written(),
								staged: io.routes.stage(copy.clone()),
								copy,
								query,
								info: None,
								sub: None,
							});
						}
						Action::Conclude { track: name } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							io.routes.conclude();
							io.query = None;
							io.staged = None;
						}
						Action::Splice { track: name, source } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							let Some(asked) = io.staged.take() else {
								continue;
							};
							if asked.source != source {
								continue;
							}
							io.splice(asked);
						}
						Action::Park { track: name } => {
							let Some(io) = self.tracks.get_mut(&name) else { continue };
							io.ready.wake_by_ref();
							// Drop the copy so its source goes idle at once. A returning
							// reader gets a fresh one, so nothing cached can be stale.
							io.routes.park();
							io.query = None;
							io.staged = None;
							io.copy = None;
							io.held = None;
						}
						Action::Forget { track: name } => {
							// A reader that looked the track up since the machine decided keeps
							// it, as does one still holding it once it finished. Feed its `Wanted`
							// edge here: the demand poll only sees the current level, so a reader
							// gone before the next poll would otherwise leave the track unread
							// with no linger armed.
							if let Some(io) = self.tracks.get_mut(&name)
								&& (!io.weak.abort_unwanted(Error::Stream(crate::StreamError::Cancel)) || io.read())
							{
								if !io.wanted {
									io.wanted = true;
									self.events.push_back(Event::Wanted { track: name });
								}
								continue;
							}
							// Nobody reads it, so nobody follows its copy: let the route go idle.
							if let Some(io) = self.tracks.remove(&name) {
								io.routes.park();
							}
							self.retire_probe(&name);
							self.events.push_back(Event::Forgotten { track: name });
						}
						Action::Finish { track: name } => {
							if let Some(io) = self.tracks.get_mut(&name) {
								io.end(Ok(()));
							}
						}
						Action::Abort { track: name, refusal } => {
							if let Some(io) = self.tracks.get_mut(&name) {
								tracing::debug!(name = %name, err = %refusal.error(), "aborting track");
								io.end(Err(refusal));
							}
						}
						Action::Arm { at } => self.deadline.set(at),
						Action::Retire => {
							// Closing refuses every holder from here on, atomically with minting
							// one: a request that joined first keeps the front, and one after
							// finds it closed and mints a fresh one.
							let event = match self.broadcast.close_unheld() {
								true => Event::Retired,
								false => {
									self.held = true;
									Event::Held
								}
							};
							self.events.push_back(event);
						}
						Action::End { err } => {
							// Leave the table before anything shows the end, whatever ended the
							// front: a requester seeing it re-requests, and must mint a fresh
							// front rather than join this one again. A successor already in the
							// slot stays.
							self.shared
								.lock()
								.fronts
								.remove_if(&(self.path.clone(), self.horizon, self.pin.clone()), |front| {
									front.request.is_clone(&self.request)
								});
							if let Ok(mut pending) = self.request.write()
								&& matches!(*pending, PendingFront::Selected(_))
							{
								*pending = PendingFront::Failed {
									error: err.clone(),
									refused,
								};
							}
							// Ending the broadcast only retracts it: no new requesters or
							// tracks, and a newcomer at the path gets a fresh front. Tracks
							// in flight carry on (moq-lite: retraction does not disturb
							// subscriptions already in flight): their readers follow the copy
							// they read to its end, since no front is left to replace it.
							self.broadcast.close();
							self.datagrams.conclude(err.clone());
							let mut in_flight = Vec::new();
							for (name, mut io) in self.tracks.drain() {
								let wanted = io.weak.is_wanted();
								let err = self.front.lost(&name).unwrap_or_else(|| err.clone());
								// A reader still waiting on its source's answer is in flight
								// too: serve it the copy it asked, so it ends as that copy does.
								let waiting = io.staged.take().or_else(|| io.query.take());
								if io.copy.is_none()
									&& wanted && let Some(asked) = waiting
								{
									io.splice(asked);
								}
								let (_, copy, query) = match io.copy.take() {
									Some(copy) if wanted => copy,
									// Nothing in flight: unread, or nothing serving it.
									copy => {
										io.copy = copy;
										// A track that already ended keeps its copy, which subscribes
										// nothing any more, so a fetch still reads what it cached.
										let ended = io.routes.ended();
										io.end(Err(err.clone().into()));
										// An unread track the front has not parked yet still holds
										// its copy, which would keep its source subscribed.
										if !wanted && !ended {
											io.routes.release();
										}
										continue;
									}
								};
								io.routes.conclude();
								io.routes.comes_from(Some(&copy));
								let TrackIo {
									weak,
									routes,
									logical,
									held,
									..
								} = io;
								in_flight.push(InFlight {
									weak,
									routes,
									end: err.clone(),
									logical,
									query,
									held,
								});
							}
							return Poll::Ready(in_flight);
						}
					}
				}
				if switched {
					for (name, io) in &self.tracks {
						io.trace(self.front.upstream(name));
					}
				} else {
					for name in &moved {
						if let Some(io) = self.tracks.get(name) {
							io.trace(self.front.upstream(name));
						}
					}
				}
				let front = &self.front;
				self.alternate_upstreams
					.retain(|route, _| front.asking_alternate(*route));
				// The machine stopped asking the route this request went to, by asking another or
				// giving the switch up: drop it, so its claimant learns nobody waits on it.
				if self
					.upstream
					.as_ref()
					.is_some_and(|asked| self.front.asking() != Some(asked.route))
				{
					self.upstream = None;
				}
				// A staged copy the machine did not splice was refused or is no longer wanted:
				// let it go, or its source stays subscribed for nobody.
				if let Some((name, source)) = answered
					&& let Some(io) = self.tracks.get_mut(&name)
					&& io.staged.as_ref().is_some_and(|asked| asked.source == source)
				{
					io.staged = None;
				}
			}
			if self.front.serving().is_none() {
				self.datagrams.serve(None, false);
			}

			let mut park = std::mem::take(&mut self.park);
			let Poll::Ready(step) = park.poll(&waiter.context(), |waiter| self.poll_step(waiter)) else {
				self.park = park;
				return Poll::Pending;
			};

			let event = match step {
				FrontStep::Assigned(request) => {
					let (request, routes) = *request;
					let name = request.key().clone();
					let track_ready = crate::util::QueueWake::new(name.clone(), self.ready.clone());
					track_ready.wake_by_ref();
					self.tracks.insert(
						name.clone(),
						TrackIo {
							ready: track_ready,
							park: Default::default(),
							weak: request.weak(),
							logical: Logical::Requested(request),
							routes,
							query: None,
							staged: None,
							copy: None,
							reached: None,
							passed: None,
							leaving: None,
							held: None,
							wanted: false,
							watch: None,
							sweep: Sweeping::new(&self.timers),
						},
					);
					// A track replacing one by its name is a new probe: the judge weighs its readers,
					// not the ones the old one had.
					self.retire_probe(&name);
					Event::TrackAssigned {
						track: name,
						now: self.timers.now(),
					}
				}
				FrontStep::Resolved(result) => {
					let Some(FrontUpstream {
						route,
						asked,
						renewals,
						asked_renewals,
						..
					}) = self.upstream.take()
					else {
						continue;
					};
					// Counted rather than read off the request, which an answer just before
					// the change already took out of the queue, and rather than compared by
					// identity, which may have come back since.
					let released = renewals.load(Ordering::Acquire) != asked_renewals;
					match result {
						// An identity change released the request, the route moved to another
						// identity, or another won the path, while the request was in flight:
						// ask again rather than resolve requesters onto a broadcast that is
						// already replaced.
						_ if released => Event::Resolved {
							route,
							result: Err(Refusal {
								err: Error::Stream(crate::StreamError::Unroutable),
								standing: false,
							}),
						},
						Ok(_) if self.stale(route, &asked) => Event::Resolved {
							route,
							result: Err(Refusal {
								err: Error::Stream(crate::StreamError::Unroutable),
								standing: false,
							}),
						},
						Ok(source) => Event::Resolved {
							route,
							result: Ok(self.register(source, asked)),
						},
						Err(err) => Event::Resolved {
							route,
							result: Err(Refusal {
								err,
								standing: self.standing(route),
							}),
						},
					}
				}
				FrontStep::SourceClosed(source) => Event::SourceClosed { source },
				FrontStep::AlternateResolved(route, result) => {
					let Some(FrontUpstream {
						asked,
						renewals,
						asked_renewals,
						..
					}) = self.alternate_upstreams.remove(&route)
					else {
						continue;
					};
					let released = renewals.load(Ordering::Acquire) != asked_renewals;
					let result = match result {
						_ if released => Err(Error::Stream(crate::StreamError::Unroutable)),
						Ok(_) if self.alternate_stale(route, &asked) => {
							Err(Error::Stream(crate::StreamError::Unroutable))
						}
						Ok(source) => Ok(self.register(source, asked)),
						Err(err) => Err(err),
					};
					Event::AlternateResolved { route, result }
				}
				FrontStep::Sweep(track) => Event::Sweep { track },
				FrontStep::Standby(track, crate::model::standby::Verdict::Lagged) => Event::Lagged { track },
				FrontStep::Standby(track, crate::model::standby::Verdict::Quiet) => Event::Quiet { track },
				FrontStep::Info(name, source, result) => {
					let Some(io) = self.tracks.get_mut(&name) else { continue };
					let Some(event) = io.answer(&name, result, &self.sources) else {
						continue;
					};
					debug_assert!(matches!(&event, Event::TrackInfo { source: from, .. } if *from == source));
					event
				}
				FrontStep::Ended(name, source, result, delivered) => {
					let closing = self.sources.get(&source).is_some_and(|s| s.is_closing());
					let Some(io) = self.tracks.get_mut(&name) else { continue };
					if let Some((_, copy, _)) = io.copy.take()
						&& result.is_err()
					{
						io.reached = io.reached.max(copy.written());
					}
					io.held = None;
					// A copy that failed may have failed with its route, which the table can
					// already have replaced: the front takes that change first, so it fails over
					// to the replacement rather than giving up on the route that died.
					if result.is_err() && self.watch.poll_changed(&kio::Waiter::noop(), self.seen).is_ready() {
						let selected = self.select();
						self.events.push_back(selected);
					}
					Event::TrackEnded {
						track: name,
						source,
						closing,
						result,
						delivered,
					}
				}
				FrontStep::Demand(name) => {
					let Some(io) = self.tracks.get_mut(&name) else { continue };
					// Read again: the edge may have flipped back since it fired, and the next
					// wait parks on it.
					if io.read() == io.wanted {
						continue;
					}
					io.wanted = !io.wanted;
					// Nothing will be spliced now: let go of the copies a query holds, or the
					// source stays subscribed with nobody reading. An ended track's query is a
					// reroute for the reads still holding it, which subscribes nothing: finishing
					// is what closes the track, so its edge may come only after the reroute.
					if !io.wanted && !io.routes.ended() {
						io.query = None;
						io.staged = None;
					}
					match io.wanted {
						true => Event::Wanted { track: name },
						false => Event::Unwanted {
							track: name,
							now: self.timers.now(),
						},
					}
				}
				FrontStep::Holders => {
					// Read again: the edge may have flipped back since it fired.
					if self.broadcast.is_held() == self.held {
						continue;
					}
					self.held = !self.held;
					match self.held {
						true => Event::Held,
						false => Event::Unheld,
					}
				}
				FrontStep::Closed => Event::Retired,
				FrontStep::Deadline => {
					// Cleared here so a fired deadline cannot keep firing; the machine
					// re-arms what is still parked.
					self.deadline.set(None);
					Event::Deadline { now: self.timers.now() }
				}
				FrontStep::Table => self.select(),
				FrontStep::Listing => {
					// A route claiming a prefix names no broadcast, so a path it serves on request
					// has no inventory to list, also where a claim limited to exact paths is filed
					// beneath its prefix. A claim a grant clipped to a prefix beneath it names the
					// broadcast at that prefix, as on a route filed there.
					let covering = self.front.serving_route().is_some_and(|route| {
						self.shared
							.read()
							.routes
							.covering(&self.path)
							.find(|entry| entry.id == route)
							.is_some_and(|entry| {
								(entry.below > 0 && !entry.exact.is_whole()) || entry.prefix != self.path
							})
					});
					if covering {
						self.listing = None;
						self.lister.abort(Error::Stream(crate::StreamError::NotFound));
						continue;
					}
					let state = self.listing.get_or_insert_default();
					state.abandon(&self.lister);
					state.source = self.front.serving();
					state.open(
						state.source.and_then(|id| self.sources.get(&id)),
						self.front.news(),
						false,
					);
					continue;
				}
				FrontStep::Unlisted => {
					self.listing = None;
					self.lister.clear();
					continue;
				}
				FrontStep::Listed(result) => {
					let Some(state) = &mut self.listing else { continue };
					let ListingReader::Reading { asked, partial, .. } = &mut state.reader else {
						continue;
					};
					// The lister refuses only once the broadcast ended, which ends the front too.
					match result {
						Ok(Some(broadcast::TracksUpdate::Event(broadcast::TracksEvent::Added { name, info }))) => {
							let key = (info.kind(), name);
							let added = match partial {
								Some(answer) => answer.names.insert(key.clone()) && !state.listed.contains(&key),
								None => state.listed.insert(key.clone()),
							};
							if added {
								let _ = self.lister.add(key.1, info);
							}
						}
						Ok(Some(broadcast::TracksUpdate::Event(broadcast::TracksEvent::Removed { kind, name }))) => {
							state.unlist(kind, name.clone());
							let _ = self.lister.remove(kind, name);
						}
						Ok(Some(broadcast::TracksUpdate::Event(broadcast::TracksEvent::Finished { kind, name }))) => {
							state.unlist(kind, name.clone());
							let _ = self.lister.finish(kind, name);
						}
						// This stream keeps its names and sends deltas through recovery.
						Ok(Some(broadcast::TracksUpdate::Incomplete)) => self.lister.unsync(),
						Ok(Some(broadcast::TracksUpdate::Event(broadcast::TracksEvent::Synced))) => {
							if let Some(answer) = partial.take() {
								for (kind, name) in state.listed.difference(&answer.names) {
									let _ = self.lister.remove(*kind, name.clone());
								}
								state.listed = answer.names;
							}
							self.lister.synced();
						}
						Ok(None) => state.abandon(&self.lister),
						// A route failure can beat its withdrawal. Let a replacement
						// reconcile the last complete inventory or the front end it.
						Err(err) if err.unroutable() || err.closing() => {
							let asked = *asked;
							state.abandon(&self.lister);
							state.reader = ListingReader::Failed { asked };
						}
						// A stream reset need not move the route. Retry once per
						// setup, including the first, then surface a repeated failure.
						Err(err) if err.transient() && !partial.as_ref().is_some_and(|answer| answer.retried) => {
							state.abandon(&self.lister);
							state.open(
								state.source.and_then(|id| self.sources.get(&id)),
								self.front.news(),
								true,
							);
						}
						Err(err) => {
							self.listing = None;
							self.lister.abort(err);
						}
					}
					continue;
				}
			};
			self.events.push_back(event);
		}
	}
}
