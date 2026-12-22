//! Serve one broadcast's archive as an ordinary broadcast.
//!
//! A [`Consumer`] lists a [`Store`] prefix a [`Producer`](crate::Producer) wrote and creates every
//! stored track on a `moq_net` broadcast, the archived catalog included, with its stored
//! timescale and priority and no max age. [`Config::retention`] can limit playback independently
//! of when the store deletes old objects, even after the archive has finished. Each
//! track's live feed starts at its newest stored sequence, and every older group is served on
//! demand from the store through [`track::Requests`](moq_net::track::Requests) fills.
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
//! Reads of stored objects share one budget: a fixed number run at once, however many readers ask
//! or how often, and everyone after the same object waits for one GET. The live feed's reads never
//! wait behind the readers' fills. A refresh the store fails to list for is tried again a
//! [`Config::refresh`] later, while the replay goes on serving what it knows.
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
//! // Every stored track exists now: announce its publication, then serve it.
//! consumer.run().await?;
//! # Ok(())
//! # }
//! ```

mod index;
mod loader;
mod track;

#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures::FutureExt;
use futures::future::BoxFuture;
use moq_net::broadcast;
use object_store::ObjectStore;

use crate::layout::{self, End};
use crate::{Error, Result, Store};
use index::Index;
use loader::{Line, Loader};

/// How a [`Consumer`] follows and caches its archive.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Treat the opening listing as final even without `.end`. Defaults to false.
	pub finished: bool,
	/// How often a growing archive is listed for new objects and tracks while something reads it.
	/// An unread archive is not listed.
	pub refresh: Duration,
	/// The most bytes of stored objects kept in memory, so neighbouring groups come from one GET. An
	/// object of up to this size is kept. The reads in flight are not counted.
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
	loader: Arc<Loader<S>>,
	broadcast: broadcast::Producer,
	/// Says when the broadcast closed. With no handler, a name the archive does not hold is
	/// not found.
	closed: broadcast::Consumer,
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

struct Track {
	index: Arc<index::Shared>,
	live: track::Live,
	dynamic: moq_net::track::Requests,
}

/// Where a serving [`Consumer`]'s listing of its archive stands.
enum Listing {
	/// Due a refresh interval after the last, to run if the archive is read by then. A finish runs
	/// it early, unless it is a `retry` of one the store failed.
	Scheduled {
		at: Pin<Box<kio::clock::Sleep>>,
		retry: bool,
	},
	/// Went a refresh interval unread, so the next reader starts one at once.
	Paused,
	/// Always run to completion, since it advances index cursors before its result feeds the tracks.
	Running(BoxFuture<'static, Result<Refreshed>>),
	/// The archive grows no more.
	Ended,
}

/// What one refresh found, applied to the served tracks at once.
#[derive(Default)]
struct Refreshed {
	/// Tracks new since the last refresh, with their index.
	added: Vec<(String, moq_net::track::Info, Arc<index::Shared>)>,
	/// Each track's new objects, fed live from the sequence given.
	pushes: Vec<(String, Vec<track::Update>, u64)>,
	/// Each track's keys answered as not found that skip-only records listed since cover.
	late: Vec<(String, Vec<std::ops::Range<u64>>)>,
	/// Each track's clean end, if it has one, on the final listing.
	ends: Option<Vec<(String, Option<End>)>>,
	/// Every listed track still skipped for its missing `.info`.
	expired: HashSet<String>,
	/// The served tracks a store failure left unlisted, whose feeds stay where they are.
	unlisted: HashSet<String>,
	/// The last store failure, which leaves the rest of the listing for the next refresh.
	failed: Option<Error>,
}

/// A track as a refresh starts: where its listing resumes and where its feed stands.
struct Snapshot {
	name: String,
	index: Arc<index::Shared>,
	/// Whether the feed takes every new object, rather than only the newest stored group.
	started: bool,
	/// The newest group fed before the feed paused, which it never goes back below.
	paused: Option<u64>,
}

impl<S: ObjectStore> Consumer<S> {
	/// List `store`'s prefix and create every stored track on `broadcast`, so a host can announce
	/// it with every track listed.
	///
	/// Fails with [`Error::NotFound`] when the prefix holds no track with its `.info`, and with
	/// [`Error::Path`] when it holds a key the layout does not name.
	pub async fn open(store: Store<S>, broadcast: broadcast::Producer, config: Config) -> Result<Self> {
		let loader = Arc::new(Loader::new(store, config.cache, config.retention));
		let mut consumer = Self {
			loader,
			closed: broadcast.consume(),
			broadcast,
			refresh: config.refresh,
			tracks: HashMap::new(),
			expired: HashSet::new(),
			finish: kio::Producer::new(()),
			listed: kio::clock::now(),
			ended: false,
		};
		let mut refreshed = refresh(consumer.loader.clone(), Vec::new(), HashSet::new(), config.finished).await?;
		// No earlier listing stands in for the first.
		if let Some(err) = refreshed.failed.take() {
			return Err(err);
		}
		if refreshed.added.is_empty() {
			return Err(Error::NotFound(consumer.loader.store.prefix().to_string()));
		}
		consumer.apply(refreshed)?;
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
	/// Fails when the store holds a key or object the layout does not name, or fails to serve the
	/// live feed an object it lists. A failed listing is tried again at the next refresh. The
	/// broadcast then closes before every track still live drops, so their readers end with
	/// [`moq_net::StreamError::Unroutable`] and look for another route. Dropping the consumer instead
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
		let mut listing = self.schedule(false);
		let mut demand = self.broadcast.demand();
		let mut wanted = false;

		enum Event {
			List { finished: bool },
			Pause,
			Refreshed(Box<Result<Refreshed>>),
			Closed,
		}

		loop {
			let event = kio::wait(|waiter| {
				while let Poll::Ready(Ok(now)) = demand.poll_wanted_changed(waiter) {
					wanted = now;
				}
				for track in self.tracks.values() {
					while let Poll::Ready(Ok(Some(fill))) = track.dynamic.poll_requested_fill(waiter) {
						let serve = track::serve(
							self.loader.clone(),
							track.index.clone(),
							track.live.reach(),
							track.dynamic.clone(),
							fill,
						);
						fills.push(task(serve.boxed()));
					}
				}
				let _ = fills.poll(waiter);
				let due = match &mut listing {
					Listing::Running(refresh) => match waiter.poll_future(refresh.as_mut()) {
						Poll::Ready(refreshed) => return Poll::Ready(Event::Refreshed(Box::new(refreshed))),
						Poll::Pending => None,
					},
					Listing::Ended => None,
					Listing::Scheduled { retry: false, .. } | Listing::Paused
						if self.finish.poll_closed(waiter).is_ready() =>
					{
						Some(Event::List { finished: true })
					}
					Listing::Scheduled { at, .. } => match waiter.poll_future(at.as_mut()) {
						Poll::Ready(()) => {
							let finished = self.finish.is_closed();
							Some(match wanted || finished {
								true => Event::List { finished },
								false => Event::Pause,
							})
						}
						Poll::Pending => None,
					},
					Listing::Paused => wanted.then_some(Event::List { finished: false }),
				};
				if let Some(event) = due {
					return Poll::Ready(event);
				}
				self.closed.poll_closed(waiter).map(|()| Event::Closed)
			})
			.await;

			match event {
				Event::List { finished } => {
					let (loader, expired) = (self.loader.clone(), self.expired.clone());
					listing = Listing::Running(refresh(loader, self.snapshots(), expired, finished).boxed());
				}
				// Nobody reads, so nobody loses the live copies let go of.
				Event::Pause => {
					listing = Listing::Paused;
					for track in self.tracks.values_mut() {
						track.live.pause(self.loader.retention.is_some());
					}
				}
				Event::Refreshed(refreshed) => {
					let refreshed = (*refreshed)?;
					if let Some(err) = &refreshed.failed {
						tracing::warn!(prefix = %self.loader.store.prefix(), %err, "archive is unavailable to list, trying again");
					}
					let retry = refreshed.failed.is_some();
					self.apply(refreshed)?;
					listing = self.schedule(retry);
				}
				Event::Closed => return Ok(()),
			}
		}
	}

	/// The next listing, a refresh interval after the last.
	fn schedule(&self, retry: bool) -> Listing {
		match self.ended {
			true => Listing::Ended,
			false => Listing::Scheduled {
				at: Box::pin(kio::clock::sleep_until(self.listed.saturating_add(self.refresh))),
				retry,
			},
		}
	}

	fn snapshots(&self) -> Vec<Snapshot> {
		self.tracks
			.iter()
			.map(|(name, track)| Snapshot {
				name: name.clone(),
				index: track.index.clone(),
				started: track.live.is_started(),
				paused: track.live.paused(),
			})
			.collect()
	}

	fn apply(&mut self, refreshed: Refreshed) -> Result<()> {
		self.expired = refreshed.expired;
		for (name, info, index) in refreshed.added {
			let producer = self
				.broadcast
				.create_track(name.as_str(), info)
				.ok_or(moq_net::Error::Duplicate)?;
			// The store serves a fill from any frame of a stored group.
			let dynamic = producer.requests().partial_groups();
			self.tracks.insert(
				name,
				Track {
					index,
					live: track::Live::new(producer, dynamic.clone()),
					dynamic,
				},
			);
		}
		for (name, objects, from) in refreshed.pushes {
			if let Some(track) = self.tracks.get_mut(&name) {
				let mut index = track.index.lock().unwrap();
				track.live.push(&objects, from, &mut index)?;
			}
		}
		// The listing is in, so a feed it found nothing for stands where it paused.
		for (name, track) in &mut self.tracks {
			if !refreshed.unlisted.contains(name) {
				track.live.resume();
			}
		}
		// A skip supersedes the drop that answered the key before its record was listed, so every
		// later read agrees with a consumer opened after.
		for (name, late) in refreshed.late {
			if let Some(track) = self.tracks.get(&name) {
				for run in late {
					track.dynamic.skip_groups(run);
				}
			}
		}
		if let Some(ends) = refreshed.ends {
			for (name, end) in ends {
				if let Some(track) = self.tracks.get_mut(&name) {
					let mut index = track.index.lock().unwrap();
					track.live.end(end, &mut index)?;
				}
			}
			self.ended = true;
		}
		self.listed = kio::clock::now();
		Ok(())
	}
}

/// A track marker can be revoked on continuation until the broadcast seals.
pub(crate) fn replay_end<T>(sealed: bool, marker: Option<T>) -> Option<T> {
	marker.filter(|_| sealed)
}

/// List the prefix for added tracks and `.end`, then each track after its newest key, and GET
/// what each track's live feed takes next. `expired` names the tracks already confirmed to have
/// lost their `.info`. A store failure while listing leaves what it kept from being read for the
/// next refresh, and so the end too.
async fn refresh<S: ObjectStore>(
	loader: Arc<Loader<S>>,
	mut tracks: Vec<Snapshot>,
	expired: HashSet<String>,
	mut ended: bool,
) -> Result<Refreshed> {
	let store = &loader.store;
	let prefix = store.prefix();
	let scope = (!prefix.as_ref().is_empty()).then_some(prefix);
	let mut refreshed = Refreshed::default();
	let listed = match store.inner().list_with_delimiter(scope).await {
		Ok(listed) => listed,
		Err(err) => {
			refreshed.expired = expired;
			refreshed.unlisted = tracks.into_iter().map(|track| track.name).collect();
			refreshed.failed = Some(err.into());
			return Ok(refreshed);
		}
	};

	for object in &listed.objects {
		match object.location.filename() {
			Some(layout::BROADCAST_END) => ended = true,
			_ => return Err(Error::Path(object.location.to_string())),
		}
	}

	// Only a v3 writer stores skip-only records, so an archive without any lists none.
	let mut skips = false;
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
		let stored = match index::info(store.inner(), &dir, expired.contains(&name)).await? {
			Ok(Some(stored)) => stored,
			Ok(None) => {
				refreshed.expired.insert(name);
				continue;
			}
			Err(err) => {
				refreshed.failed = Some(err.into());
				continue;
			}
		};
		let info = track::info(&stored)?;
		let skips_dir = layout::track_skips_dir(prefix, &name)?;
		let mut index = Index::new(dir, skips_dir, &stored)?;
		index.retention = loader.retention;
		let index = Arc::new(index::Shared::new(index));
		refreshed.added.push((name.clone(), info, index.clone()));
		tracks.push(Snapshot {
			name,
			index,
			started: false,
			paused: None,
		});
	}

	let mut ends = Vec::new();
	'tracks: for track in tracks {
		let timed = track.index.lock().unwrap().timed();
		let listed = match index::refresh(store.inner(), &track.index, ended).await? {
			Ok(listed) => listed,
			Err(err) => {
				refreshed.unlisted.insert(track.name);
				refreshed.failed = Some(err.into());
				continue;
			}
		};
		// On opening, preserve fallback candidates until the newest GET succeeds.
		if track.started {
			loader.expire(&mut track.index.lock().unwrap());
		}
		// Listed after the objects, so a skip recorded before them is known when they are fed.
		if skips {
			let (late, read) = index::refresh_skips(store.inner(), &track.index).await?;
			if !late.is_empty() {
				refreshed.late.push((track.name.clone(), late));
			}
			// Without them the feed would report a recorded skip as lost, so its objects wait too.
			if let Err(err) = read {
				track.index.lock().unwrap().rewind(listed);
				refreshed.unlisted.insert(track.name);
				refreshed.failed = Some(err.into());
				continue;
			}
		}
		if ended {
			ends.push((track.name.clone(), listed.end));
		}

		let (objects, from, newest) = match track.started {
			true => (
				listed
					.objects
					.into_iter()
					.map(|(start, stored)| (start, stored.path))
					.collect(),
				0,
				None,
			),
			false => {
				// A lifecycle batch may expire the newest before older objects.
				// Walk strictly backwards, even if reconciliation finds newer keys.
				let mut candidate = track.index.lock().unwrap().newest();
				loop {
					let Some((start, path)) = candidate else {
						continue 'tracks;
					};
					let Some(newest) = loader.object(&track.index, &path, start, timed, Line::Live).await? else {
						candidate = track.index.lock().unwrap().at(start);
						continue;
					};
					let sequence = newest.entries.last().ok_or(Error::Empty)?.sequence;
					if Some(sequence) < track.paused {
						continue 'tracks;
					}
					let holding = track.index.lock().unwrap().holding(sequence, 0).0;
					break (holding, sequence, Some((start, newest)));
				}
			}
		};
		let mut fetched = Vec::with_capacity(objects.len());
		for (start, path) in objects {
			let loaded = match &newest {
				Some((key, object)) if *key == start => Some(object.clone()),
				_ => loader.object(&track.index, &path, start, timed, Line::Live).await?,
			};
			match loaded {
				Some(object) => fetched.push(track::Update::Media(object)),
				None if start.1 > 0 => fetched.push(track::Update::LostContinuation(start.0)),
				None => {}
			}
		}
		if !fetched.is_empty() {
			refreshed.pushes.push((track.name, fetched, from));
		}
	}
	refreshed.ends = (ended && refreshed.failed.is_none()).then_some(ends);
	Ok(refreshed)
}

/// Adapt a boxed future into a [`kio::Tasks`] task.
fn task(mut future: BoxFuture<'static, ()>) -> impl FnMut(&kio::Waiter) -> Poll<()> + Send {
	move |waiter| waiter.poll_future(future.as_mut())
}
