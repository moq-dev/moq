//! Record every track of one broadcast into a [`Store`].
//!
//! A [`Producer`] lists the broadcast's tracks (TRACKS, [`broadcast::Consumer::tracks`]) and
//! records each through its own ascending SUBSCRIBE, so it holds what the publisher's cache
//! stops serving. It asks for history, so a missing group is waited for only until the publisher
//! drops it or its max age passes, then is a gap, never a stall. TRACKS lists stream tracks only,
//! so a datagram track, which is live-only, is never recorded. The host picks the key prefix, per broadcast path and identity say, and runs one
//! producer per broadcast; the producer stores no identity. See the [crate docs](crate#layout) for
//! what it writes.
//!
//! A producer resumes each track after its last stored frame or declared group end. A prefix
//! holding `.end` is already complete. The producer lists the prefix and reads only listed keys.
//! A track directory without `.info` expired, as under a store lifecycle rule, and is skipped,
//! unless this run lists that track while its directory still holds objects: a fresh `.info`
//! cannot vouch for them, so the run fails with [`Error::NotFound`].
//!
//! A [`Finisher`] taken before [`Producer::run`] stops recording on request, such as when a host
//! stops recording a broadcast that stays live, and leaves the prefix exactly as one whose
//! broadcast ended.
//!
//! The [`Summary`] a run returns says where each track ended, so a host handing a live broadcast
//! to a successor under a fresh prefix starts it there with [`Config::with_starts`].
//!
//! ```no_run
//! # async fn example(broadcast: moq_net::broadcast::Consumer) -> moq_archive::Result<()> {
//! use object_store::memory::InMemory;
//!
//! let store = moq_archive::Store::new(InMemory::new(), "recordings/demo");
//! let config = moq_archive::producer::Config::default();
//! let summary = moq_archive::Producer::new(store, broadcast, config.clone()).run().await?;
//!
//! // Where a successor picks up each track that ended cleanly.
//! let config = config.with_starts(&summary);
//! # let _ = config;
//! # Ok(())
//! # }
//! ```

pub mod budget;
#[cfg(test)]
mod model;
mod resume;
mod track;

#[cfg(test)]
mod backends;
#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use futures_util::future::BoxFuture;
use futures_util::stream::FuturesUnordered;
use futures_util::{FutureExt, StreamExt};
use moq_net::broadcast;
use moq_net::broadcast::{Listed, TracksEvent};
use moq_net::track::Position;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutPayload};

use crate::layout::{self, End};
use crate::path::push;
use crate::{Error, Result, Store};

/// How a [`Producer`] cuts, flushes, and prunes its objects.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Target duration for an object with enough payload. Once media time or wall time, whichever
	/// advances faster, reaches it, the next group starts a new object. Small objects batch until
	/// [`Self::flush`]. Only that deadline and a byte ceiling cut an object mid-group.
	pub duration: Duration,
	/// The longest a frame waits in memory before its object is stored, however idle its track.
	/// The object is cut there, mid-group if need be. A pending PUT delays further reads
	/// and writes on its track.
	pub flush: Duration,
	/// Prune old objects (a DVR), or keep everything when `None` (an archive).
	pub dvr: Option<Dvr>,
	/// The host guarantees this producer is the prefix's only writer, so `.info`, objects and
	/// inferred ends use plain overwriting PUTs instead of create-only ones.
	///
	/// For stores without conditional create, such as Backblaze B2, which refuses
	/// `If-None-Match: *`. The promise covers every other process, including an earlier run on the
	/// same prefix: every PUT it issued must have settled and be visible to LIST on restart,
	/// so use a fresh prefix when one's outcome is unknown. The store must keep keys differing
	/// only in case apart. A second writer may silently replace objects. Off by default.
	pub exclusive: bool,
	/// Rewrite each track's `.info` and newest object(s) at this interval while the broadcast is
	/// recorded, so a store lifecycle rule that expires every object by its own age keeps what a
	/// reader needs of every track, idle ones such as a catalog included, while older objects
	/// expire on schedule. `None` writes each once. Off by default; must not be zero.
	///
	/// The newest objects are the track's latest media object and any end-only object after it,
	/// which a [`Dvr`] also keeps. While its track is recorded, they and `.info` are rewritten
	/// together, `.info` first, once the oldest write among them is an interval old, idle or not.
	/// A resumed track's ages are unknown, so it rewrites them as soon as it is listed. Before a track's clean end, and before
	/// a [`Finisher`] marks it, `.info` is rewritten if an object was stored since its last write.
	/// Rewrites stop once the broadcast ends or a [`Finisher`] asks, so an ended archive expires on
	/// schedule, as does a stored track this run never lists. Keep the interval, plus upload time,
	/// below the lifecycle window. Lifecycle rules expire in batches with no promised order, so
	/// `.info` can still vanish shortly before objects of its own batch, and after a crash it can
	/// be up to one interval older than the newest object. A [`Consumer`](crate::Consumer) skips a
	/// track whose `.info` is gone.
	///
	/// Each rewrite PUTs the exact stored bytes with a plain overwrite, even when objects are
	/// created create-only: neither `.info` nor an object ever changes for its key, so it replaces
	/// nothing. A rewrite the store fails is logged and next tried an interval later, while
	/// recording continues. The producer keeps no object in memory for this: each rewrite reads
	/// them back from the store, one at a time, so its credentials need read access and each track
	/// costs one GET per newest object and interval. An object over today's 32 MiB ceiling, which
	/// only earlier releases stored, is copied in parts by a multipart upload instead. Stopping the
	/// producer midway leaves that upload incomplete, its parts stored and billed but never listed,
	/// so give a bucket holding such objects a lifecycle rule that aborts incomplete multipart
	/// uploads (`AbortIncompleteMultipartUpload` on S3 and R2), which expiring objects does not. Under a
	/// [`budget`](Self::budget) a rewrite first waits for room, behind a frame of its track that
	/// already does.
	pub info_refresh: Option<Duration>,
	/// Where each named track starts until this prefix stores a position for it: the group key
	/// its recording begins at, skipping every earlier group, as when another archive already
	/// holds the stream before it. A track this prefix stored media for resumes there instead,
	/// and an unnamed one records every group it can reach.
	pub starts: HashMap<String, u64>,
	/// The group whose share of a [`Budget`](budget::Budget) limits the bytes this producer holds
	/// in memory, or no limit when `None`, the default. At the limit, a track stores the object it
	/// is building early, then waits to read on, which the source's cache absorbs until it evicts
	/// what the track has yet to read. See [`budget`].
	pub budget: Option<budget::Group>,
	/// Binary object version to write ([`VERSION`](crate::VERSION) outside tests).
	version: u64,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			duration: Duration::from_secs(2),
			flush: Duration::from_secs(4),
			dvr: None,
			exclusive: false,
			info_refresh: None,
			starts: HashMap::new(),
			budget: None,
			version: crate::VERSION,
		}
	}
}

impl Config {
	/// Set [`duration`](Self::duration).
	pub fn with_duration(mut self, duration: Duration) -> Self {
		self.duration = duration;
		self
	}

	/// Set [`flush`](Self::flush).
	pub fn with_flush(mut self, flush: Duration) -> Self {
		self.flush = flush;
		self
	}

	/// Set [`dvr`](Self::dvr).
	pub fn with_dvr(mut self, dvr: impl Into<Option<Dvr>>) -> Self {
		self.dvr = dvr.into();
		self
	}

	/// Set [`exclusive`](Self::exclusive).
	pub fn with_exclusive(mut self, exclusive: bool) -> Self {
		self.exclusive = exclusive;
		self
	}

	/// Set [`info_refresh`](Self::info_refresh).
	pub fn with_info_refresh(mut self, interval: impl Into<Option<Duration>>) -> Self {
		self.info_refresh = interval.into();
		self
	}

	/// Set [`budget`](Self::budget).
	pub fn with_budget(mut self, budget: impl Into<Option<budget::Group>>) -> Self {
		self.budget = budget.into();
		self
	}

	/// Start `track` at group key `group` (see [`starts`](Self::starts)).
	pub fn with_start(mut self, track: impl Into<String>, group: u64) -> Self {
		self.starts.insert(track.into(), group);
		self
	}

	/// Start each track where the run `summary` describes cleanly ended it, as a successor
	/// recording the same live broadcast under a fresh prefix does (see [`starts`](Self::starts)).
	///
	/// A track that ended between groups starts at the next one, repeating nothing. One that ended
	/// mid-group, as a [`Finisher`] can leave it, starts at that group, recording it again whole,
	/// since a reader can't play a group without its first frame. [`Summary::end`] tells the two apart. A track
	/// without a clean end keeps the start this config already has, if any.
	///
	/// This only moves a start this config already has forward, so passing on a config a run used keeps
	/// the start of a track that run ended before storing any of it.
	pub fn with_starts(mut self, summary: &Summary) -> Self {
		for (track, end) in summary.tracks() {
			if let Some(end) = end {
				let start = self.starts.entry(track.to_string()).or_default();
				*start = end.group.max(*start);
			}
		}
		self
	}

	/// Override the binary object version this producer writes (for tests of archives older producers wrote).
	#[cfg(test)]
	pub(crate) fn with_version(mut self, version: u64) -> Self {
		self.version = version;
		self
	}

	/// How `.info` and objects are written.
	fn put_mode(&self) -> PutMode {
		match self.exclusive {
			true => PutMode::Overwrite,
			false => PutMode::Create,
		}
	}
}

/// A DVR's pruning, for hosts without bucket lifecycle rules.
///
/// A delete the store fails is logged and not retried, while recording and pruning continue. The
/// object stays until a producer resumes the prefix with a DVR and prunes it again.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Dvr {
	/// How long an object stays after a newer media object in its track supersedes it.
	pub window: Duration,
	/// How much longer it stays, so readers that already listed it finish their GETs.
	pub grace: Duration,
}

impl Dvr {
	/// Delete each superseded object `window + grace` after it was superseded.
	pub fn new(window: Duration, grace: Duration) -> Self {
		Self { window, grace }
	}
}

/// What a [`Producer::run`] left in its prefix: every track it holds and where each ended.
///
/// It covers the whole prefix, including tracks only an earlier run recorded, but not one whose
/// `.info` expired, which no reader serves.
#[derive(Clone, Debug)]
pub struct Summary {
	/// Each held track's clean end.
	ends: BTreeMap<String, Option<Position>>,
}

impl Summary {
	/// The exclusive position `track` cleanly ended at, as its `end` stores it. A nonzero frame
	/// means it ended mid-group, where the publisher declared or a [`Finisher`] stopped it. `None`
	/// if the prefix does not hold the track, or it stopped without a clean end.
	pub fn end(&self, track: &str) -> Option<Position> {
		self.ends.get(track).copied().flatten()
	}

	/// Every track the prefix holds, with its clean [`end`](Self::end) if it has one.
	pub fn tracks(&self) -> impl Iterator<Item = (&str, Option<Position>)> {
		self.ends.iter().map(|(name, end)| (name.as_str(), *end))
	}
}

/// Records every track of one broadcast until the broadcast ends, or a [`Finisher`] asks.
pub struct Producer<S> {
	shared: Arc<Shared<S>>,
}

/// Asks a [`Producer`]'s [`run`](Producer::run) to stop and mark its archive complete.
///
/// Dropping it without calling [`finish`](Self::finish) requests nothing.
pub struct Finisher {
	finish: kio::Producer<bool>,
}

impl Finisher {
	/// Stop recording: store every frame read so far, end each stored track at the position
	/// just past its last stored frame or group end, keeping an `end` it already has, and write
	/// the broadcast's `.end`, as when the broadcast ends. A track the store refused gets no
	/// new marker. An empty prefix gets nothing. Returns at once. `run` returns once the markers
	/// are written. Once the broadcast ended and `run` began writing its markers, a finish is
	/// too late to seal tracks the run never listed. If a resumed position still needs budget,
	/// `run` fails without sealing the prefix. Retry the same prefix once there is room.
	pub fn finish(self) {
		// Only fails once closed, which this handle prevents.
		if let Ok(mut finish) = self.finish.write() {
			*finish = true;
		}
	}
}

struct Shared<S> {
	store: Store<S>,
	broadcast: broadcast::Consumer,
	config: Config,
	/// This producer's share of [`Config::budget`].
	share: budget::Share,
	/// Whether a [`Finisher`] asked to finish. Held here, so the channel never closes.
	finish: kio::Producer<bool>,
}

impl<S> Shared<S> {
	/// Ready once a [`Finisher`] asked to finish.
	fn poll_finish(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.finish
			.poll_ref(waiter, |finish| match **finish {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.map(drop)
	}

	/// Take available room even when finishing, so a resume can still seal the prefix.
	/// Never wait for another recorder to free room after a finish.
	async fn charge(&self, bytes: usize) -> Option<budget::Charge> {
		let mut claim = self.share.claim(bytes);
		kio::wait(|waiter| {
			if let Poll::Ready(charge) = claim.poll(waiter) {
				return Poll::Ready(Some(charge));
			}
			self.poll_finish(waiter).map(|()| None)
		})
		.await
	}

	fn finishing(&self) -> bool {
		*self.finish.read()
	}
}

/// What one track's recorder reports once it stopped and stored everything.
struct Recorded {
	name: String,
	/// The track as stored, or `None` when the prefix holds nothing of it.
	held: Option<Held>,
	/// The `end` an earlier run stored that this one left in place.
	stored: Option<End>,
	/// Why the store refused the track, which stopped it.
	refused: Option<object_store::Error>,
}

/// A stored track as its last run left it.
enum Held {
	Finished(End),
	/// Just past the last stored frame or group end, where a finish can seal it.
	Unfinished(Position),
	/// Some of this track is stored, but no end can be vouched for.
	Refused,
}

impl<S: ObjectStore> Producer<S> {
	/// Record `broadcast` under `store`'s prefix.
	pub fn new(store: Store<S>, broadcast: broadcast::Consumer, config: Config) -> Self {
		Self {
			shared: Arc::new(Shared {
				store,
				broadcast,
				share: budget::Share::new(config.budget.as_ref()),
				config,
				finish: kio::Producer::new(false),
			}),
		}
	}

	/// A handle that asks [`run`](Self::run) to finish, usable from any task or sync code.
	pub fn finisher(&self) -> Finisher {
		Finisher {
			finish: self.shared.finish.clone(),
		}
	}

	/// Record until the broadcast ends, or a [`Finisher`] asks, then write track ends and the
	/// broadcast's `.end`. Returns a [`Summary`] of every track the prefix holds and where each
	/// ended. An empty prefix stays empty: this returns an empty summary when there was
	/// nothing to record, or the first refusal, such as [`Error::Store`], if the store refused any.
	///
	/// A finish interrupts a wait for resume memory. If a track position is still unknown,
	/// this returns an error without writing markers. Retry the same prefix before handing
	/// off to a successor. If only DVR retention data remains, the stored tracks are sealed.
	///
	/// Before restarting, ensure LIST sees the previous run's media, or use a fresh prefix when
	/// you cannot (see the crate docs). A finish infers the position from visible objects. A different end hidden from LIST causes
	/// [`Error::Conflict`] in create-only mode. Restart once the marker is visible.
	///
	/// Fails at once with [`Error::InfoRefresh`] when [`Config::info_refresh`] is zero. When the
	/// prefix already holds `.end`, records nothing and returns the summary it stores, so retrying a
	/// finished producer still reports its ends. A refused TRACKS
	/// listing (including not found) fails the recording unless a finish was requested first,
	/// in which case the producer seals the stored tracks. A store refusal while recording or
	/// sealing a track is logged and stops just that track without writing its end, even on a
	/// requested finish. A failed [`Dvr`] delete or [`Config::info_refresh`] rewrite is only
	/// logged. Configure retries and timeouts on the store, which never resends a create after a
	/// timeout or reset, so this sends a failed one once more. Resume failures, conflicting
	/// content, changed properties and failure to write the broadcast marker fail the recording.
	/// Dropping the future stops recording without markers, so the archive reads as still growing.
	pub async fn run(self) -> Result<Summary> {
		let shared = self.shared;
		if shared.config.info_refresh == Some(Duration::ZERO) {
			return Err(Error::InfoRefresh);
		}
		let mut stored = match resume::load(&shared).await? {
			resume::Prefix::Open(stored) => stored,
			resume::Prefix::Complete(ends) => return Ok(Summary { ends }),
		};

		// A finish asked already seals what is stored, even once the broadcast is gone.
		let mut listing = match shared.broadcast.tracks() {
			Ok(listing) => Some(listing),
			Err(_) if shared.finishing() => None,
			Err(err) => return Err(source(err)),
		};
		let mut queues: HashMap<String, kio::Queue<moq_net::track::Info>> = HashMap::new();
		let mut recorders: FuturesUnordered<BoxFuture<'static, Result<Recorded>>> = FuturesUnordered::new();
		let mut held: Vec<(String, Held, Option<End>)> = Vec::new();
		let mut first_refusal = None;
		let mut finishing = false;

		enum Event {
			Finish,
			Listed(moq_net::Result<Option<TracksEvent>>),
			Recorded(Result<Recorded>),
			Done,
		}

		loop {
			let event = kio::wait(|waiter| {
				if !finishing && shared.poll_finish(waiter).is_ready() {
					return Poll::Ready(Event::Finish);
				}
				if let Poll::Ready(Some(recorded)) = recorders.poll_next_unpin(&mut waiter.context()) {
					return Poll::Ready(Event::Recorded(recorded));
				}
				match listing.as_mut() {
					Some(listing) => listing.poll_next(waiter).map(Event::Listed),
					None if recorders.is_empty() => Poll::Ready(Event::Done),
					None => Poll::Pending,
				}
			})
			.await;

			match event {
				// No track is added from here on, and each recorder stops on its own.
				Event::Finish => {
					finishing = true;
					listing = None;
					for queue in queues.values() {
						queue.close();
					}
				}
				Event::Listed(Ok(Some(TracksEvent::Added {
					name,
					info: Listed::Track(info),
					..
				}))) => {
					let queue = queues.entry(name.to_string()).or_insert_with(|| {
						let queue = kio::Queue::new();
						let record = track::record(
							shared.clone(),
							name.to_string(),
							queue.clone(),
							stored.remove(name.as_ref()),
						);
						recorders.push(record.boxed());
						queue
					});
					// Only the newest info matters, so one still queued is replaced: a blocked
					// recorder holds at most one, however often its track is re-added.
					let _ = queue.try_pop();
					// A closed queue belongs to a track the store already refused.
					let _ = queue.try_push(info);
				}
				// A datagram track is never cached, so there is nothing of it to archive, nor of
				// a listing change that is not a track of groups.
				Event::Listed(Ok(Some(_))) => {}
				Event::Listed(Ok(None)) => {
					listing = None;
					for queue in queues.values() {
						queue.close();
					}
				}
				Event::Listed(Err(err)) => return Err(source(err)),
				Event::Recorded(recorded) => {
					let recorded = recorded?;
					first_refusal = first_refusal.or(recorded.refused);
					if let Some(track) = recorded.held {
						held.push((recorded.name, track, recorded.stored));
					}
				}
				Event::Done => break,
			}
		}

		// A finish asked after the listing ended still seals what is stored.
		let finished = finishing || shared.finishing();
		let store = &shared.store;
		let mut complete = true;
		// Whether the prefix holds any track, so a finish has something to seal.
		let mut holds = !held.is_empty();
		let mut ends = BTreeMap::new();
		for (name, resumed) in stored {
			let resume::Resumed::Held(track) = resumed else {
				// An expired track holds nothing a reader serves, so it neither gets an end nor
				// holds back `.end`.
				continue;
			};
			holds = true;
			match seal(finished, track.end) {
				// An end an earlier run stored stays as it is.
				Seal::Preserve => {
					ends.insert(name, track.end.map(End::position));
				}
				// The host declared the archive done, so a track that may have dropped mid-run ends
				// where it stopped, as a recorder that never ran leaves it.
				Seal::Finish => {
					let queue = kio::Queue::new();
					queue.close();
					let recorded =
						track::record(shared.clone(), name, queue, Some(resume::Resumed::Held(track))).await?;
					held.extend(recorded.held.map(|track| (recorded.name, track, recorded.stored)));
				}
				// A stored track never listed again may still grow: without an `end`, it may have
				// dropped or its recorder may have stopped mid-run.
				Seal::Wait => {
					complete = false;
					ends.insert(name, None);
				}
			}
		}

		if !holds {
			// An empty prefix stays empty: a reader refuses one anyway. A refusal makes that a
			// failure, unlike a broadcast that had nothing to record.
			return first_refusal.map_or(Ok(Summary { ends }), |err| Err(err.into()));
		}
		for (name, track, mut stored_end) in held {
			if let Some((end, mode)) = track.marker(finished, &shared.config) {
				let path = push(&layout::track_dir(store.prefix(), &name)?, layout::TRACK_END)?;
				let written = match store.write(&path, &end.encode()?, mode).await {
					Ok(false) => Ok(Some(store.get_bytes(&path).await?)),
					written => written.map(|_| None),
				};
				match written {
					Ok(Some(stored)) if End::decode(&stored)? != end => return Err(Error::Conflict(path.to_string())),
					Ok(_) => stored_end = Some(end),
					Err(stop) => drop(stop.report(&name)?),
				}
			}
			ends.insert(name, stored_end.map(End::position));
		}
		if complete {
			let path = push(store.prefix(), layout::BROADCAST_END)?;
			store.inner().put(&path, PutPayload::new()).await?;
		}
		Ok(Summary { ends })
	}
}

impl Held {
	fn marker(&self, finished: bool, config: &Config) -> Option<(End, PutMode)> {
		match *self {
			Self::Finished(end) => Some((end, PutMode::Overwrite)),
			// A stale resume listing can hide a durable end. Conditional creation
			// protects it from a position inferred from only the visible media.
			Self::Unfinished(reached) if finished => Some((End::Finish(reached.into()), config.put_mode())),
			Self::Unfinished(_) | Self::Refused => None,
		}
	}
}

/// What a restart owes a stored track that the source did not continue.
enum Seal {
	Preserve,
	Finish,
	Wait,
}

fn seal(finished: bool, end: Option<End>) -> Seal {
	match end {
		Some(_) => Seal::Preserve,
		None if finished => Seal::Finish,
		None => Seal::Wait,
	}
}

fn source(err: moq_net::Error) -> Error {
	Error::Source(format!("source: {err}"))
}
