//! Serve one broadcast's archive as an ordinary broadcast.
//!
//! A [`Consumer`] lists a [`Store`] prefix a [`Producer`](crate::Producer) wrote and serves every
//! stored track on a `moq_net` broadcast, the archived catalog included, with its stored
//! timescale and priority and no max age. [`Config::retention`] can limit playback independently
//! of when the store deletes old objects, even after the archive has finished. A track's first
//! read starts its live feed at its newest stored sequence, and every older group is served on
//! demand from the store through [`track::Requests`](moq_net::track::Requests) fills.
//!
//! Opening an archive downloads no media, and each reader costs only what it reads. A metadata
//! reader downloads the table at the front of each object it covers, up to 4 KiB of it first and
//! twice as much each time that falls short. A payload reader then downloads the groups it asks
//! for, neighbours in one GET. The table of the track's newest group places its live edge, and its
//! payload is downloaded once a reader takes it: until then only the tables of the track's new
//! objects are, and the track's largest position is that group's first frame. From then on, or once
//! a newest group small enough to come with its table was served, new objects are downloaded whole
//! as they are found.
//!
//! A reader's time start older than the newest group is looked up from the object keys, each of
//! which carries where its group starts, so the range starts at the stored group containing it
//! or the oldest retained group for an earlier time, and a time end stops just past the group containing it.
//!
//! A growing archive is listed only while something reads the broadcast. Once it has gone a
//! [`Config::refresh`] unread, listing stops until the next reader, whose arrival lists it at once
//! and moves each track's live feed on to its newest stored group. What was stored meanwhile is
//! served on demand, and a track added meanwhile is found then.
//!
//! Every [`Config::refresh`] while read, one delimiter LIST finds added tracks,
//! and one LIST per track finds new objects. With retention it also includes the last media
//! object and any end-only continuation the recorder may have refreshed. That LIST
//! covers the whole track instead once the objects added since its last whole listing outnumber
//! the ones that listing found, and a read that finds an object gone lists the whole track at
//! once, so a reader attached to a pruned archive indexes about what the store retains. When the
//! prefix holds `.skips/`, each refresh also lists each track's skip-only records after the newest
//! one read, so replay answers the keys they cover as skipped, including keys already answered as
//! not found before the record was listed. A fetch of a group past the newest one stored waits
//! for the recording to reach it. Once the prefix holds `.end`, each track ends as recorded and
//! refreshing stops, and such a fetch reads as the hole up to the track's end. A track recorded
//! without an end, as by a publisher that disconnected, ends cleanly just past its newest stored
//! group, since nothing more can arrive. Without `.end` the archive stays
//! live by default. A host that knows the writer has stopped can set [`Config::finished`] when
//! opening or call [`Finisher::finish`] while serving. Both leave the store untouched.
//!
//! A track directory whose `.info` is gone expired, as under a store lifecycle rule that expires
//! every object by its own age, and is skipped while every other track is served. Each refresh
//! checks a skipped track again, serving it once its `.info` is back.
//!
//! ```no_run
//! # async fn example(broadcast: moq_net::broadcast::Producer) -> moq_archive::Result<()> {
//! use object_store::memory::InMemory;
//!
//! let store = moq_archive::Store::new(InMemory::new(), "recordings/demo");
//! let consumer = moq_archive::Consumer::open(store, broadcast, Default::default()).await?;
//! // Every stored track is listed now: announce the broadcast, then answer its readers.
//! consumer.run().await?;
//! # Ok(())
//! # }
//! ```

mod index;
pub(crate) mod object;
mod track;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use moq_net::broadcast;
use object_store::ObjectStore;

use crate::layout::{self, End};
use crate::{Error, Result, Store};
use index::Index;
use object::{Cached, Key, Weight};
use track::Stage;

/// The most objects a finished track's feed passes over, newest first, looking for one the store
/// can read, so an unreachable store fails the reader rather than being asked for every object.
const MAX_UNREADABLE: usize = 16;

/// How a [`Consumer`] follows and caches its archive.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Treat the opening listing as final even without `.end`. Defaults to false.
	pub finished: bool,
	/// How often a growing archive is listed for new objects and tracks while something reads it.
	/// An unread archive is not listed.
	pub refresh: Duration,
	/// The most object bytes kept in memory, so neighbouring groups come from one GET and a track's
	/// frame headers are read once.
	pub cache: u64,
	/// Limit reads from this consumer to objects whose store last-modified time is less
	/// than this age behind the kio wall clock. Rewriting an object restarts its window.
	/// Always keep the newest object of each track, track metadata and skip records.
	/// Defaults to no limit. Readers can finish a group they already hold. This cannot
	/// revoke copies already sent to a downstream relay or another independent cache.
	pub retention: Option<Duration>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			finished: false,
			refresh: Duration::from_secs(1),
			cache: 64 * 1024 * 1024,
			retention: None,
		}
	}
}

impl Config {
	/// Set [`finished`](Self::finished).
	pub fn with_finished(mut self, finished: bool) -> Self {
		self.finished = finished;
		self
	}

	/// Set [`refresh`](Self::refresh).
	pub fn with_refresh(mut self, refresh: Duration) -> Self {
		self.refresh = refresh;
		self
	}

	/// Set [`retention`](Self::retention) without changing the store.
	pub fn with_retention(mut self, retention: impl Into<Option<Duration>>) -> Self {
		self.retention = retention.into();
		self
	}

	/// Set [`cache`](Self::cache).
	pub fn with_cache(mut self, bytes: u64) -> Self {
		self.cache = bytes;
		self
	}
}

/// Serves one archived broadcast until the broadcast closes.
pub struct Consumer<S> {
	shared: Arc<Shared<S>>,
	broadcast: broadcast::Producer,
	/// Asks for each copy of a track once something looks it up. A name the archive does not hold
	/// is not found.
	requests: broadcast::Requests,
	/// Lists every stored track, looked up or not.
	lister: broadcast::Lister,
	refresh: Duration,
	tracks: HashMap<String, Track>,
	/// Tracks skipped since a listing confirmed their `.info` gone.
	expired: HashSet<String>,
	finish: kio::Producer<()>,
	/// When the last listing completed.
	listed: kio::clock::Instant,
	/// Every track has ended and nothing is refreshed.
	ended: bool,
}

/// Signals that a [`Consumer`]'s archive will no longer grow. Dropping it does nothing.
pub struct Finisher {
	finish: kio::Producer<()>,
}

impl Finisher {
	/// Ask [`Consumer::run`] to take a final listing after any refresh in progress, read or not, and end
	/// tracks as if `.end` were present. Returns immediately. Replay keeps serving history
	/// without writing to the store. Has no effect once the archive has ended.
	pub fn finish(self) {
		let _ = self.finish.close();
	}
}

struct Shared<S> {
	retention: Option<Duration>,
	store: Store<S>,
	cache: quick_cache::sync::Cache<Key, Cached, Weight>,
}

struct Track {
	index: Arc<Mutex<Index>>,
	info: moq_net::track::Info,
	/// The copy of whole frames, once something looked it up.
	payload: Option<track::Live>,
	/// The copy of frame headers alone, for metadata readers.
	meta: Option<track::Live>,
	/// Once the archive grows no more, how the track ended.
	end: Option<Option<End>>,
}

impl Track {
	/// Each copy, and whether it takes payload.
	fn copies(&mut self) -> impl Iterator<Item = (bool, &mut track::Live)> {
		let payload = self.payload.as_mut().map(|live| (true, live));
		payload.into_iter().chain(self.meta.as_mut().map(|live| (false, live)))
	}

	fn copy(&mut self, payload: bool) -> &mut Option<track::Live> {
		match payload {
			true => &mut self.payload,
			false => &mut self.meta,
		}
	}
}

/// Where a serving [`Consumer`]'s listing of its archive stands.
enum Listing {
	/// Due a refresh interval after the last, to run if the archive is read by then.
	Scheduled(Pin<Box<kio::clock::Sleep>>),
	/// Went a refresh interval unread, so the next reader starts one at once.
	Paused,
	/// Always run to completion, since it advances index cursors before its result feeds the tracks.
	Running(BoxFuture<'static, Result<Refreshed>>),
	/// Held up by starting the feeds newly needed from what was listed, and downloading the groups
	/// readers took that weren't yet. Never while a refresh runs, whose objects continue them.
	Feeding(BoxFuture<'static, Fed>),
	/// The archive grows no more.
	Ended,
}

/// What one refresh found, applied to the served tracks at once.
#[derive(Default)]
struct Refreshed {
	/// Tracks new since the last refresh, with their index.
	added: Vec<(String, moq_net::track::Info, Arc<Mutex<Index>>)>,
	/// What each copy's live feed takes.
	pushes: Vec<Push>,
	/// Each track's keys answered as not found that skip-only records listed since cover.
	late: Vec<(String, Vec<std::ops::Range<u64>>)>,
	/// Each track's clean end, if it has one, on the final listing.
	ends: Option<Vec<(String, Option<End>)>>,
	/// Every listed track still skipped for its missing `.info`.
	expired: HashSet<String>,
}

/// What was read for the readers that arrived since the last listing.
struct Fed {
	pushes: Vec<Push>,
	loads: Vec<Loaded>,
}

/// Group `sequence` of track `name`, a reader took before it was downloaded: `None` once pruned.
struct Loaded {
	name: String,
	sequence: u64,
	read: Result<Option<track::Load>>,
}

/// What was read for the live feed of one copy of track `name`.
struct Push {
	name: String,
	payload: bool,
	/// The objects, and the group it takes them from.
	read: Result<(Vec<track::Update>, u64)>,
}

/// A track as a refresh starts: where its listing resumes and where its feeds stand.
struct Snapshot {
	name: String,
	index: Arc<Mutex<Index>>,
	payload: Stage,
	meta: Stage,
	/// The archive grows no more, and says where the track ended.
	finished: bool,
}

impl<S: ObjectStore> Consumer<S> {
	/// List `store`'s prefix and list every stored track on `broadcast`, so a host can announce
	/// it with every track known. Downloads no media.
	///
	/// The consumer answers every track requested of `broadcast` from here on, once [`Self::run`]
	/// runs, so nothing else can handle its [requests](broadcast::Producer::requests) or its
	/// track listing, and it fails with [`moq_net::Error::Duplicate`] when something does list it.
	/// Pass a broadcast nothing reads yet: a metadata reader asks only for frame headers once it
	/// opened.
	///
	/// Fails with [`Error::NotFound`] when the prefix holds no track with its `.info`, and with
	/// [`Error::Path`] when it holds a key the layout does not name.
	pub async fn open(store: Store<S>, broadcast: broadcast::Producer, config: Config) -> Result<Self> {
		let shared = Arc::new(Shared {
			retention: config.retention,
			store,
			cache: quick_cache::sync::Cache::with_weighter(
				// Estimated item count; the byte capacity below is the real bound.
				1024,
				config.cache,
				Weight,
			),
		});
		// Metadata readers get a copy of their own, which no payload is downloaded for.
		broadcast.serve_meta();
		let requests = broadcast.requests();
		let mut consumer = Self {
			shared,
			lister: requests.lister()?,
			requests,
			broadcast,
			refresh: config.refresh,
			tracks: HashMap::new(),
			expired: HashSet::new(),
			finish: kio::Producer::new(()),
			listed: kio::clock::now(),
			ended: false,
		};
		let refreshed = refresh(consumer.shared.clone(), Vec::new(), HashSet::new(), config.finished).await?;
		if refreshed.added.is_empty() {
			return Err(Error::NotFound(consumer.shared.store.prefix().to_string()));
		}
		consumer.apply(refreshed)?;
		consumer.lister.synced();
		Ok(consumer)
	}

	/// A handle to signal the end of recording from any task or synchronous code.
	pub fn finisher(&self) -> Finisher {
		Finisher {
			finish: self.finish.clone(),
		}
	}

	/// Serve the archive until the broadcast closes, following it while it grows.
	///
	/// A track whose newest group can't be read when a reader first asks for it ends its readers
	/// alone, and the next one asks again. One that recorded its end first gives them every group the
	/// store can read. A newest group whose payload fails to download later fails only the
	/// readers that took it. Any other failure of the store, or a key or object the
	/// layout does not name, fails the archive. The broadcast then closes before every track still
	/// live drops, so their readers end with [`moq_net::StreamError::Unroutable`] and look for
	/// another route. Dropping the consumer instead
	/// drops them with the broadcast left open.
	pub async fn run(mut self) -> Result<()> {
		let result = self.serve().await;
		if result.is_err() {
			self.broadcast.close();
		}
		result
	}

	async fn serve(&mut self) -> Result<()> {
		let mut fills = kio::Tasks::new();
		let mut listing = self.schedule();
		let mut demand = self.broadcast.demand();
		let mut wanted = false;

		enum Event {
			List { finished: bool },
			Feed,
			Pause,
			Refreshed(Result<Refreshed>),
			Fed(Fed),
			Closed,
		}

		loop {
			let event = kio::wait(|waiter| {
				while let Poll::Ready(Ok(now)) = demand.poll_wanted_changed(waiter) {
					wanted = now;
				}
				let closed = self.poll_requested(waiter);
				for track in self.tracks.values_mut() {
					let index = track.index.clone();
					for (payload, live) in track.copies() {
						while let Poll::Ready(Ok(Some(fill))) = live.requests().poll_requested_fill(waiter) {
							let serve = track::serve(
								self.shared.clone(),
								index.clone(),
								live.reach(),
								live.requests().clone(),
								fill,
								payload,
							);
							fills.push(task(serve.boxed()));
						}
					}
				}
				let _ = fills.poll(waiter);
				let mut starting = false;
				for track in self.tracks.values_mut() {
					for (_, live) in track.copies() {
						starting |= live.poll_wanted(waiter);
					}
				}
				let due = match &mut listing {
					Listing::Running(refresh) => match waiter.poll_future(refresh.as_mut()) {
						Poll::Ready(refreshed) => return Poll::Ready(Event::Refreshed(refreshed)),
						Poll::Pending => None,
					},
					Listing::Feeding(feed) => match waiter.poll_future(feed.as_mut()) {
						Poll::Ready(fed) => return Poll::Ready(Event::Fed(fed)),
						Poll::Pending => None,
					},
					// A reader arriving at a paused archive lists it first.
					Listing::Scheduled(_) | Listing::Ended if starting => Some(Event::Feed),
					Listing::Ended => None,
					Listing::Scheduled(_) | Listing::Paused if self.finish.poll_closed(waiter).is_ready() => {
						Some(Event::List { finished: true })
					}
					Listing::Scheduled(at) => waiter.poll_future(at.as_mut()).is_ready().then_some(match wanted {
						true => Event::List { finished: false },
						false => Event::Pause,
					}),
					Listing::Paused => wanted.then_some(Event::List { finished: false }),
				};
				if let Some(event) = due {
					return Poll::Ready(event);
				}
				ready!(closed);
				Poll::Ready(Event::Closed)
			})
			.await;

			match event {
				Event::List { finished } => {
					let (shared, expired) = (self.shared.clone(), self.expired.clone());
					// Nobody holds these any more, though something else reads the archive.
					for track in self.tracks.values_mut() {
						let index = track.index.clone();
						for (_, live) in track.copies().filter(|(_, live)| live.is_unread()) {
							live.pause(&index.lock().unwrap());
						}
					}
					listing = Listing::Running(refresh(shared, self.snapshots(), expired, finished).boxed());
				}
				Event::Feed => {
					listing = Listing::Feeding(feed(self.shared.clone(), self.snapshots(), self.loads()).boxed());
				}
				// Nobody reads, so nobody loses the live copies let go of.
				Event::Pause => {
					listing = Listing::Paused;
					for track in self.tracks.values_mut() {
						let index = track.index.clone();
						for (_, live) in track.copies() {
							live.pause(&index.lock().unwrap());
						}
					}
				}
				Event::Refreshed(refreshed) => {
					self.apply(refreshed?)?;
					listing = self.schedule();
				}
				Event::Fed(fed) => {
					for loaded in fed.loads {
						self.load(loaded)?;
					}
					self.feed(fed.pushes)?;
					listing = self.schedule();
				}
				Event::Closed => return Ok(()),
			}
		}
	}

	/// The next listing, a refresh interval after the last.
	fn schedule(&self) -> Listing {
		match self.ended {
			true => Listing::Ended,
			false => Listing::Scheduled(Box::pin(kio::clock::sleep_until(
				self.listed.saturating_add(self.refresh),
			))),
		}
	}

	/// Serve each copy of a track something looked up, until the broadcast closes.
	fn poll_requested(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let Ok(request) = ready!(self.requests.poll_requested_track(waiter)) else {
				return Poll::Ready(());
			};
			let Some(track) = self.tracks.get_mut(request.name()) else {
				request.reject(moq_net::StreamError::NotFound.into());
				continue;
			};
			let payload = !request.meta();
			*track.copy(payload) = Some(track::Live::new(request, track.info.clone()));
		}
	}

	fn snapshots(&mut self) -> Vec<Snapshot> {
		self.tracks
			.iter_mut()
			.map(|(name, track)| {
				let mut stage = |payload| {
					let live = track.copy(payload).as_mut();
					live.map_or(Stage::Idle, |live| live.refresh())
				};
				Snapshot {
					payload: stage(true),
					meta: stage(false),
					finished: track.end.flatten().is_some(),
					name: name.clone(),
					index: track.index.clone(),
				}
			})
			.collect()
	}

	/// The groups readers took that were never downloaded, by track.
	fn loads(&mut self) -> Vec<(String, track::Load)> {
		let tracks = self.tracks.iter_mut();
		tracks
			.filter_map(|(name, track)| Some((name, track.payload.as_mut()?)))
			.flat_map(|(name, live)| live.loads().into_iter().map(|load| (name.clone(), load)))
			.collect()
	}

	/// Write a group a reader took, now that it was downloaded.
	fn load(&mut self, loaded: Loaded) -> Result<()> {
		let track = self.tracks.get_mut(&loaded.name);
		match track.and_then(|track| track.payload.as_mut()) {
			Some(live) => live.load(loaded.sequence, loaded.read),
			None => Ok(()),
		}
	}

	fn apply(&mut self, refreshed: Refreshed) -> Result<()> {
		self.expired = refreshed.expired;
		for (name, info, index) in refreshed.added {
			self.lister.add(name.as_str(), info.clone())?;
			let track = Track {
				index,
				info,
				payload: None,
				meta: None,
				end: None,
			};
			self.tracks.insert(name, track);
		}
		// A skip supersedes the drop that answered the key before its record was listed, so every
		// later read agrees with a consumer opened after.
		for (name, late) in refreshed.late {
			if let Some(track) = self.tracks.get_mut(&name) {
				for (_, live) in track.copies() {
					for run in &late {
						live.requests().skip_groups(run.clone());
					}
				}
			}
		}
		if let Some(ends) = refreshed.ends {
			for (name, end) in ends {
				if let Some(track) = self.tracks.get_mut(&name) {
					track.end = Some(end);
				}
			}
			self.ended = true;
		}
		self.listed = kio::clock::now();
		self.feed(refreshed.pushes)
	}

	/// Feed each copy what a refresh read for it, then settle those it found nothing for.
	fn feed(&mut self, pushes: Vec<Push>) -> Result<()> {
		for push in pushes {
			if let Some(track) = self.tracks.get_mut(&push.name) {
				let index = track.index.clone();
				let copy = track.copy(push.payload);
				if let Some(live) = copy {
					let following = live.is_started();
					let fed =
						(push.read).and_then(|(objects, from)| live.push(&objects, from, &mut index.lock().unwrap()));
					match fed {
						Ok(()) => {}
						Err(err) if following => return Err(err),
						// Only what one reader asked for, so only its track's readers end.
						Err(err) => {
							tracing::warn!(track = %push.name, %err, "archived track can't start");
							*copy = None;
						}
					}
				}
			}
		}
		for track in self.tracks.values_mut() {
			let (index, end) = (track.index.clone(), track.end);
			for (_, live) in track.copies() {
				// A feed nothing was found for stands where it paused.
				live.settle();
				if let Some(end) = end {
					live.end(end, &mut index.lock().unwrap())?;
				}
			}
		}
		Ok(())
	}
}

/// A track marker can be revoked on continuation until the broadcast seals.
pub(crate) fn replay_end<T>(sealed: bool, marker: Option<T>) -> Option<T> {
	marker.filter(|_| sealed)
}

/// List the prefix for added tracks and `.end`, then each track after its newest key, and GET
/// what each live feed takes next, if any. `expired` names the tracks already confirmed to have
/// lost their `.info`.
async fn refresh<S: ObjectStore>(
	shared: Arc<Shared<S>>,
	mut tracks: Vec<Snapshot>,
	expired: HashSet<String>,
	mut ended: bool,
) -> Result<Refreshed> {
	let store = &shared.store;
	let prefix = store.prefix();
	let scope = (!prefix.as_ref().is_empty()).then_some(prefix);
	let listed = store.inner().list_with_delimiter(scope).await?;

	for object in &listed.objects {
		match object.location.filename() {
			Some(layout::BROADCAST_END) => ended = true,
			_ => return Err(Error::Path(object.location.to_string())),
		}
	}

	// Only a v3 writer stores skip-only records, so an archive without any lists none.
	let mut skips = false;
	let mut refreshed = Refreshed::default();
	for dir in listed.common_prefixes {
		let segment = dir.filename().ok_or_else(|| Error::Path(dir.to_string()))?;
		if segment == layout::SKIPS_DIR {
			skips = true;
			continue;
		}
		let name = layout::parse_track(segment)?;
		if tracks.iter().any(|track| track.name == name) {
			continue;
		}
		let Some(stored) = index::info(store.inner(), &dir, expired.contains(&name)).await? else {
			refreshed.expired.insert(name);
			continue;
		};
		let info = track::info(&stored)?;
		let skips_dir = layout::track_skips_dir(prefix, &name)?;
		let mut index = Index::new(dir, skips_dir, &stored)?;
		index.retention = shared.retention;
		let index = Arc::new(Mutex::new(index));
		refreshed.added.push((name.clone(), info, index.clone()));
		tracks.push(Snapshot {
			name,
			index,
			payload: Stage::Idle,
			meta: Stage::Idle,
			finished: false,
		});
	}

	let mut ends = Vec::new();
	for mut track in tracks {
		let listed = index::refresh(store.inner(), &track.index, ended).await?;
		if matches!(track.payload, Stage::Following { .. }) || matches!(track.meta, Stage::Following { .. }) {
			shared.expire(&mut track.index.lock().unwrap());
		} else if shared.retention.is_some() {
			// Preserve fallback candidates until a GET shows the newest object is still there.
			newest(&shared, &track.index, None, None).await?;
		}
		// Listed after the objects, so a skip recorded before them is known when they are fed.
		if skips {
			let late = index::refresh_skips(store.inner(), &track.index).await?;
			if !late.is_empty() {
				refreshed.late.push((track.name.clone(), late));
			}
		}
		if ended {
			ends.push((track.name.clone(), listed.end));
			track.finished = listed.end.is_some();
		}

		push(&shared, &track, &listed.objects, &mut refreshed.pushes).await;
	}
	refreshed.ends = ended.then_some(ends);
	Ok(refreshed)
}

/// GET what each live feed that starts now takes, from what was already listed, and `wanted`, the
/// groups readers took.
async fn feed<S: ObjectStore>(
	shared: Arc<Shared<S>>,
	tracks: Vec<Snapshot>,
	wanted: Vec<(String, track::Load)>,
) -> Fed {
	let mut loads = Vec::with_capacity(wanted.len());
	for (name, wanted) in wanted {
		if let Some(track) = tracks.iter().find(|track| track.name == name) {
			loads.push(Loaded {
				name,
				sequence: wanted.sequence,
				read: load(&shared, &track.index, wanted).await,
			});
		}
	}
	let mut pushes = Vec::new();
	for track in &tracks {
		push(&shared, track, &[], &mut pushes).await;
	}
	Fed { pushes, loads }
}

/// GET the payload of a group a reader took, from exactly the objects its feed recorded, or `None`
/// once any is gone.
async fn load<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	mut load: track::Load,
) -> Result<Option<track::Load>> {
	for (object, position) in &mut load.objects {
		match object::read_taken(shared, index, object.clone(), *position).await? {
			Some(read) => *object = read,
			None => return Ok(None),
		}
	}
	Ok(Some(load))
}

/// GET what each of `track`'s live feeds takes next, given the `objects` just listed.
async fn push<S: ObjectStore>(
	shared: &Shared<S>,
	track: &Snapshot,
	objects: &[index::Listing],
	pushes: &mut Vec<Push>,
) {
	// Payload first, since the GET of a new object brings the table the headers come from.
	for (payload, stage) in [(true, track.payload), (false, track.meta)] {
		let read = next(shared, &track.index, objects, stage, payload, track.finished).await;
		if !matches!(&read, Ok((objects, _)) if objects.is_empty()) {
			pushes.push(Push {
				name: track.name.clone(),
				payload,
				read,
			});
		}
	}
}

/// GET what a live feed at `stage` takes next, and the group it takes it from: all of `objects`
/// once it follows, or the newest stored group to start it. It takes tables alone until a reader
/// takes the newest group, which [`load`] then downloads.
///
/// A `finished` track starts it at the newest group the store can read, since nothing newer is
/// coming to start it at. Fills answer for the groups past it, up to its recorded end. Without one,
/// only the newest object says where the track ends, so failing to read it fails the start.
async fn next<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	objects: &[index::Listing],
	stage: Stage,
	payload: bool,
	finished: bool,
) -> Result<(Vec<track::Update>, u64)> {
	let paused = match stage {
		Stage::Idle => return Ok((Vec::new(), 0)),
		Stage::Following { lazy } => {
			let objects = objects.iter().map(|(start, stored)| (*start, stored.path.clone()));
			let read = updates(shared, index, objects.collect(), 0, payload && !lazy).await?;
			return Ok((read, 0));
		}
		Stage::Starting(paused) => paused,
	};
	let mut below = None;
	let mut failed: Option<Error> = None;
	for _ in 0..MAX_UNREADABLE {
		let tried = index.lock().unwrap().newest(below).map(|(start, _)| start.0);
		let read = async {
			let Some((objects, from)) = newest(shared, index, paused, below).await? else {
				return Ok((Vec::new(), 0));
			};
			let mut updates = updates(shared, index, objects, from, false).await?;
			// The object unread continues whatever group reaches it, so the feed leaves that to a fill
			// rather than end it short.
			for update in &mut updates {
				if let (track::Update::Media(object), Some(below)) = (update, below) {
					object.truncate(below);
				}
			}
			Ok((updates, from))
		};
		match read.await {
			// Nothing older is left to start at.
			Ok((objects, _)) if objects.is_empty() && failed.is_some() => break,
			Ok(read) => return Ok(read),
			Err(err) if !finished => return Err(err),
			Err(err) => {
				tracing::warn!(dir = %index.lock().unwrap().dir, %err, "an archived track's end can't be read");
				failed.get_or_insert(err);
				below = tried;
			}
		}
	}
	Err(failed.expect("every read failed"))
}

/// GET `objects` for a live feed taking its groups from `from` on, `whole` or their tables alone.
async fn updates<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	objects: Vec<(index::Start, object_store::path::Path)>,
	from: u64,
	whole: bool,
) -> Result<Vec<track::Update>> {
	let mut fetched = Vec::with_capacity(objects.len());
	for (start, path) in objects {
		match object(shared, index, start, &path, from, whole).await? {
			Some(object) => fetched.push(track::Update::Media(object)),
			None if start.1 > 0 => fetched.push(track::Update::LostContinuation(start)),
			None => {}
		}
	}
	Ok(fetched)
}

/// The newest stored group, `below` a sequence if given, and the objects holding it, oldest first,
/// or `None` when the track holds none, or none at or past the group a feed `paused` at.
async fn newest<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	paused: Option<u64>,
	below: Option<u64>,
) -> Result<Option<(Vec<(index::Start, object_store::path::Path)>, u64)>> {
	let timed = index.lock().unwrap().timed();
	// A lifecycle batch may expire the newest before older objects. Reading one that is gone drops
	// it from the index for good, so only a store pruning as fast as it is read keeps this going.
	loop {
		let Some((start, path)) = index.lock().unwrap().newest(below) else {
			return Ok(None);
		};
		let Some(newest) = object::open(shared, index, &path, start, timed, false).await? else {
			continue;
		};
		// A group the object unread continues can't be served whole.
		let sequence = (newest.table.entries.iter().rev())
			.map(|entry| entry.sequence)
			.find(|sequence| below.is_none_or(|below| *sequence < below))
			.ok_or(Error::Empty)?;
		if Some(sequence) < paused {
			return Ok(None);
		}
		let holding = index.lock().unwrap().holding(sequence, 0).0;
		return Ok(Some((holding, sequence)));
	}
}

/// An object for a live feed taking its groups from `from` on, with every payload if `whole`, else
/// those already at hand.
async fn object<S: ObjectStore>(
	shared: &Shared<S>,
	index: &Mutex<Index>,
	start: index::Start,
	path: &object_store::path::Path,
	from: u64,
	whole: bool,
) -> Result<Option<object::Object>> {
	let timed = index.lock().unwrap().timed();
	let Some(mut object) = object::open(shared, index, path, start, timed, whole).await? else {
		return Ok(None);
	};
	if !whole {
		object::cached(shared, &mut object, from);
		return Ok(Some(object));
	}
	let wanted = 0..object.table.entries.len();
	Ok(object::read(shared, index, object, wanted, |_| true).await?)
}

/// Adapt a boxed future into a [`kio::Tasks`] task.
fn task(mut future: BoxFuture<'static, ()>) -> impl FnMut(&kio::Waiter) -> Poll<()> + Send {
	move |waiter| waiter.poll_future(future.as_mut())
}
