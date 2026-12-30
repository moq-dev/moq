#[cfg(test)]
mod test;

use moq_net::frame::Frame;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use moq_mux::catalog::hang::Extra;
use moq_mux::import;
use tokio::sync::oneshot;

use crate::ffi::OnStatus;
use crate::task::Task;
use crate::{Error, Id, NonZeroSlab, State, moq_demand};

/// A demand watcher's task, plus a handle to read and wait on its track's demand.
struct DemandEntry {
	task: Task,
	demand: moq_net::track::Demand,
	/// Dropped with the entry once the watcher ends, which ends its refresh waits.
	alive: kio::Producer<()>,
}

/// A subscriber's request for a track the broadcast has not declared, kept with the
/// broadcast it was made on so media can be published onto it under that broadcast's catalog.
struct TrackRequest {
	broadcast: Id,
	// Carried, not looked up, so a raw accept learns its broadcast closed even after the id is gone.
	children: Children,
	request: moq_net::track::Request,
}

/// A track request taken to publish an encoder on, under its broadcast's catalog.
pub(crate) struct Requested {
	pub request: moq_net::track::Request,
	pub catalog: moq_mux::catalog::Producer<Extra>,
	/// The broadcast's children, which the encoder joins.
	pub children: Children,
}

/// A request a handler pulled, before it has a handle. A track request is boxed: it is
/// several times the size of a fill.
enum Request {
	Track(Box<TrackRequest>),
	Fill(moq_net::track::FillGroups),
	Datagram(DatagramRequest),
}

/// One group of a fill, handed to C as a group request: the frozen ABI answers fills a
/// group at a time.
struct GroupRequest {
	fill: Arc<moq_net::track::FillGroups>,
	start: u64,
	/// Dropped once the request is answered or freed, so its fill's next group follows.
	_pending: oneshot::Sender<()>,
}

/// Withdraws a group request handed to C once its serving task moves on or is dropped, unless C
/// already answered or freed it, or an explicit cancel left it answerable. Matched by fill and
/// start, so an ID reused since is left alone.
struct Withdraw<'a> {
	id: Id,
	fill: &'a Arc<moq_net::track::FillGroups>,
	start: u64,
	cancelled: &'a std::sync::atomic::AtomicBool,
}

impl Drop for Withdraw<'_> {
	fn drop(&mut self) {
		if self.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
			return;
		}
		let mut state = State::lock();
		let ours = state
			.publish
			.group_request
			.get(self.id)
			.is_some_and(|request| Arc::ptr_eq(&request.fill, self.fill) && request.start == self.start);
		if ours {
			state.publish.group_request.remove(self.id);
		}
	}
}

/// What a request handler serves.
enum Dynamic {
	/// Track requests on a broadcast, remembered so media can be published onto them.
	Broadcast(moq_net::broadcast::Requests, Id, Children),
	/// Group requests (fetches of uncached groups) on a track, shared with [`Publish::writers`],
	/// ended with the track's broadcast.
	Track(Arc<moq_net::track::Requests>, kio::Consumer<()>),
	Datagrams(moq_net::broadcast::DatagramRequests, Children),
}

/// A published broadcast: its producer, its catalog, and the renditions the caller authored by
/// hand.
///
/// Caller-authored configs are tracked separately so removing one cannot retire an importer's
/// rendition with the same name.
struct Broadcast {
	driver: crate::ffi::Background,
	producer: moq_net::broadcast::Producer,
	catalog: moq_mux::catalog::Producer<Extra>,
	video: BTreeMap<String, hang::catalog::VideoConfig>,
	audio: BTreeMap<String, hang::catalog::AudioConfig>,
	children: Children,
	/// Set by [`Publish::catalog_finish`]: the catalog is final, so a close leaves it alone.
	ended: bool,
	/// Shared source timebases, owned here because each holds the catalog, so a handle that
	/// outlives the broadcast cannot keep it alive.
	timebases: std::collections::HashMap<Id, moq_mux::catalog::Timebase<Extra>>,
}

/// A handle publishing tracks on a broadcast, by the table that holds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Child {
	Media(Id),
	Container(Id),
	Track(Id),
	Datagrams(Id),
	Audio(Id),
	Video(Id),
	JsonSnapshot(Id),
	JsonStream(Id),
	JsonWindow(Id),
}

/// What a broadcast holds of its children.
enum Family {
	Open {
		/// Handles that may still publish, ended on close.
		open: HashSet<Child>,
		/// Finished producers, kept so a late subscriber still finds their tracks.
		kept: Vec<Box<dyn Send>>,
	},
	/// The broadcast closed: its children ended and new ones are refused.
	Closed,
}

/// The track-publishing handles of one broadcast.
///
/// Closing the broadcast frees every child still open, releasing its tracks as dropping them
/// does. A finished track stops being served once its last
/// producer drops, and a `*_finish` call frees its handle, so the broadcast keeps the finished
/// producer here instead: a subscriber arriving after the end still finds the track until
/// [`State::publish_close`].
#[derive(Clone)]
pub struct Children {
	family: Arc<std::sync::Mutex<Family>>,
	/// Closed with the broadcast, ending the fill handlers of its tracks, those of a request
	/// never accepted included.
	ended: kio::Producer<()>,
}

/// The family of a standalone broadcast of its own.
#[cfg(test)]
impl Default for Children {
	fn default() -> Self {
		Self::new()
	}
}

impl Children {
	pub(crate) fn new() -> Self {
		Self {
			family: Arc::new(std::sync::Mutex::new(Family::Open {
				open: HashSet::new(),
				kept: Vec::new(),
			})),
			ended: kio::Producer::new(()),
		}
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, Family> {
		self.family.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	/// Insert a new child into `slab`, so the broadcast's close frees it. Once the broadcast
	/// closed, the child is released and refused.
	pub(crate) fn insert<T>(&self, slab: &mut NonZeroSlab<T>, value: T, child: fn(Id) -> Child) -> Result<Id, Error> {
		let id = slab.insert(value)?;
		match &mut *self.lock() {
			Family::Open { open, .. } => {
				open.insert(child(id));
				return Ok(id);
			}
			Family::Closed => {}
		}
		drop(slab.remove(id));
		Err(Error::BroadcastNotFound)
	}

	/// Keep `child`'s finished producer until the broadcast ends, or drop it now if it already
	/// has.
	pub(crate) fn keep(&self, child: Child, producer: impl Send + 'static) {
		let producer: Box<dyn Send> = Box::new(producer);
		let mut family = self.lock();
		if let Family::Open { open, kept } = &mut *family {
			open.remove(&child);
			kept.push(producer);
			return;
		}
		// Dropped outside the lock: the last producer's drop tears its track down.
		drop(family);
		drop(producer);
	}

	/// Whether the broadcast closed, ending its children.
	pub(crate) fn is_closed(&self) -> bool {
		matches!(*self.lock(), Family::Closed)
	}

	/// Stop tracking `child`, which ended on its own.
	pub(crate) fn forget(&self, child: Child) {
		if let Family::Open { open, .. } = &mut *self.lock() {
			open.remove(&child);
		}
	}

	/// Closed once the broadcast closed.
	fn ended(&self) -> kio::Consumer<()> {
		self.ended.consume()
	}

	/// Refuse new children, handing back the open and finished ones, and end the fill handlers of
	/// its tracks.
	pub(crate) fn close(&self) -> (HashSet<Child>, Vec<Box<dyn Send>>) {
		let _ = self.ended.close();
		let family = std::mem::replace(&mut *self.lock(), Family::Closed);
		match family {
			Family::Open { open, kept } => (open, kept),
			Family::Closed => (HashSet::new(), Vec::new()),
		}
	}
}

/// What a producer publishing on a broadcast needs from it.
pub struct Target<'a> {
	pub producer: &'a mut moq_net::broadcast::Producer,
	pub catalog: &'a mut moq_mux::catalog::Producer<Extra>,
	/// The broadcast's children, which the producer joins.
	pub children: &'a Children,
}

/// A raw group handle.
struct GroupEntry {
	inner: crate::state::Shared<moq_net::group::Producer>,
	/// Dropped with the entry, ending a [crate::moq_publish_group_ready] wait that finishing the
	/// group would not wake: a finished group no reader holds never turns ready on its own.
	ended: tokio::sync::watch::Sender<()>,
}

/// A producer handle, with the broadcast that keeps it once finished.
struct Kept<T> {
	inner: T,
	children: Children,
}

impl<T: Send + 'static> Kept<T> {
	fn keep(self, child: Child) {
		self.children.keep(child, self.inner);
	}
}

struct Media {
	track: Box<import::Track>,
	video_priority: Option<i8>,
}

impl std::ops::Deref for Media {
	type Target = import::Track;
	fn deref(&self) -> &Self::Target {
		&self.track
	}
}

impl std::ops::DerefMut for Media {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.track
	}
}

impl<T> std::ops::Deref for Kept<T> {
	type Target = T;

	fn deref(&self) -> &T {
		&self.inner
	}
}

impl<T> std::ops::DerefMut for Kept<T> {
	fn deref_mut(&mut self) -> &mut T {
		&mut self.inner
	}
}

/// A data producer, kept beside its broadcast's children.
struct Data<T> {
	producer: T,
	children: Children,
}

/// A data producer that restates its track for joiners, kept beside the signal that stops its
/// refresh task.
struct Refreshed<T> {
	data: Data<T>,

	/// Closed when the entry is removed, which wakes the refresh task to stop.
	_alive: kio::Producer<()>,
}

struct Container {
	inner: import::Demuxer<Extra>,
	driver: crate::ffi::Background,
	children: Children,
}

#[derive(Default)]
pub struct Publish {
	/// Active broadcast producers for publishing.
	broadcasts: NonZeroSlab<Broadcast>,

	/// Single-codec media importers, fed timestamped frames.
	// Boxed because the codec splitters/imports are much larger than the container ones.
	media: NonZeroSlab<Kept<Media>>,

	/// Container importers, fed whole chunks. A separate space from `media` because a
	/// container publishes several tracks and carries its own timing, so it takes no
	/// per-frame timestamp.
	containers: NonZeroSlab<Container>,

	/// Raw track producers (no media/container/catalog framing).
	tracks: NonZeroSlab<Kept<moq_net::track::Producer>>,
	datagrams: NonZeroSlab<Datagrams>,
	datagram_request: NonZeroSlab<DatagramRequest>,
	datagram_demand: NonZeroSlab<DatagramDemand>,

	/// Raw group producers, created from a raw track producer.
	groups: NonZeroSlab<GroupEntry>,

	/// JSON snapshot producers (lossy latest-value tracks), each advertised in its broadcast's
	/// catalog for as long as it lives.
	json_snapshot: NonZeroSlab<Refreshed<moq_mux::json::Snapshot<serde_json::Value>>>,

	/// JSON stream producers (lossless append-log tracks), advertised the same way.
	json_stream: NonZeroSlab<Data<moq_mux::json::Stream<serde_json::Value>>>,

	/// JSON window producers (sliding runs of records), not advertised: the catalog has no window
	/// mode.
	json_window: NonZeroSlab<Refreshed<moq_json::window::Producer<serde_json::Value>>>,

	/// Demand watchers. Close signals shutdown; the task delivers a final callback, then removes itself.
	demand: NonZeroSlab<DemandEntry>,

	/// Track and group request handlers. Close drops the handler, so pending requests
	/// are rejected; the task delivers a final callback, then removes itself.
	dynamic: NonZeroSlab<Task>,

	/// The group request handlers above that write below a track's newest group, by handler id.
	/// Weak, so the task alone keeps the handler, and a stale entry for an id reused by a handler
	/// of another kind is removed as it spawns.
	writers: HashMap<Id, std::sync::Weak<moq_net::track::Requests>>,

	/// The size `writers` sweeps its dead entries at, twice what the last sweep left, so a
	/// handler that ended on its own costs amortized constant work to forget.
	writers_sweep: usize,

	/// Track requests delivered to a handler, freed on accept, abort, or free.
	track_request: NonZeroSlab<TrackRequest>,

	/// Group requests delivered to a handler, freed on accept, abort, or free.
	group_request: NonZeroSlab<GroupRequest>,

	/// Shared source timebases, each naming the broadcast that owns it.
	timebases: NonZeroSlab<Id>,
}

impl Publish {
	fn broadcast(&self, id: Id) -> Result<&Broadcast, Error> {
		let broadcast = self.broadcasts.get(id).ok_or(Error::BroadcastNotFound)?;
		broadcast.driver.check()?;
		Ok(broadcast)
	}

	fn broadcast_mut(&mut self, id: Id) -> Result<&mut Broadcast, Error> {
		let broadcast = self.broadcasts.get_mut(id).ok_or(Error::BroadcastNotFound)?;
		broadcast.driver.check()?;
		Ok(broadcast)
	}

	/// Store an origin-created broadcast producer, attaching the catalog track
	/// every libmoq broadcast carries.
	pub fn create(
		&mut self,
		(mut broadcast, driver): (moq_net::broadcast::Producer, crate::ffi::Background),
	) -> Result<Id, Error> {
		let config = moq_mux::catalog::Config::default()
			.with_catalog(moq_mux::catalog::hang::Catalog::<moq_mux::catalog::hang::Extra>::default());
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config)?;

		let id = self.broadcasts.insert(Broadcast {
			driver,
			children: Children::new(),
			producer: broadcast,
			catalog,
			video: BTreeMap::new(),
			audio: BTreeMap::new(),
			ended: false,
			timebases: Default::default(),
		})?;
		Ok(id)
	}

	/// Drop a fill handle that never reached the caller.
	pub fn discard(&mut self, id: Id) {
		self.broadcasts.remove(id);
	}

	/// The broadcast's track producer.
	pub(crate) fn producer(&mut self, id: Id) -> Result<&mut moq_net::broadcast::Producer, Error> {
		let broadcast = self.broadcast_mut(id)?;
		Ok(&mut broadcast.producer)
	}

	/// The broadcast's catalog producer.
	fn catalog(&mut self, id: Id) -> Result<&mut moq_mux::catalog::Producer<Extra>, Error> {
		let broadcast = self.broadcast_mut(id)?;
		Ok(&mut broadcast.catalog)
	}

	/// The broadcast's current catalog, as consumers would receive it next.
	#[cfg(test)]
	pub fn catalog_snapshot(&mut self, id: Id) -> Result<moq_mux::catalog::hang::Catalog<Extra>, Error> {
		Ok(self.catalog(id)?.snapshot())
	}

	/// What a producer publishing on the broadcast needs from it.
	/// Used by sibling modules (e.g. `audio`) that need to attach a new
	/// track to an existing publish.
	pub fn target(&mut self, id: Id) -> Result<Target<'_>, Error> {
		let broadcast = self.broadcast_mut(id)?;
		Ok(Target {
			producer: &mut broadcast.producer,
			catalog: &mut broadcast.catalog,
			children: &broadcast.children,
		})
	}

	/// End the broadcast for good, then `release` its children, then finalize the catalog stream.
	///
	/// The broadcast first, so a track released next reads to its readers as the broadcast
	/// leaving rather than as a renewal to wait on.
	fn close(mut broadcast: Broadcast, release: impl FnOnce(), kept: Vec<Box<dyn Send>>) -> Result<(), Error> {
		if broadcast.ended {
			broadcast.producer.close();
			release();
			drop(kept);
			return broadcast.driver.check();
		}
		// Close the broadcast before releasing its children, so they end as Unroutable rather than
		// as a renewal to wait on.
		broadcast.producer.close();
		release();
		// Keep finished tracks and caller-authored renditions listed while the catalog ends. Dropping
		// them afterwards sees the finished catalog and therefore does not publish removals.
		let finished = broadcast.catalog.finish();
		drop(kept);
		broadcast.driver.check()?;
		Ok(finished?)
	}

	/// Read the broadcast clock, the epoch every track in the broadcast is stamped in.
	///
	/// Reading it fixes the clock, as [`moq_mux::catalog::Producer::clock`] does.
	pub fn catalog_now(&mut self, broadcast: Id) -> Result<moq_net::Timestamp, Error> {
		Ok(self.catalog(broadcast)?.clock().now())
	}

	/// End the broadcast's content by finishing its catalog, with its entries still listed, so
	/// a late subscriber finds the finished tracks until [`State::publish_close`].
	pub fn catalog_finish(&mut self, broadcast: Id) -> Result<(), Error> {
		let broadcast = self.broadcast_mut(broadcast)?;
		let result = broadcast.catalog.finish();
		broadcast.ended |= result.is_ok();
		broadcast.driver.check()?;
		Ok(result?)
	}

	/// The children of a broadcast.
	fn children(&self, broadcast: Id) -> Result<Children, Error> {
		Ok(self.broadcast(broadcast)?.children.clone())
	}

	/// Insert a media importer as a child of the broadcast `children` belongs to.
	fn insert_media(
		&mut self,
		track: import::Track,
		children: Children,
		video_priority: Option<i8>,
	) -> Result<Id, Error> {
		let media = Kept {
			inner: Media {
				track: Box::new(track),
				video_priority,
			},
			children: children.clone(),
		};
		children.insert(&mut self.media, media, Child::Media)
	}

	/// `interval` is the longest span between the track's group starts, when known (see
	/// [`Reserved::with_interval`]).
	///
	/// [`Reserved::with_interval`]: moq_mux::catalog::Reserved::with_interval
	pub fn audio(
		&mut self,
		broadcast: Id,
		init: import::AudioInit,
		interval: Option<std::time::Duration>,
	) -> Result<Id, Error> {
		let Broadcast {
			producer: broadcast,
			catalog,
			children,
			..
		} = self.broadcast(broadcast)?;
		let broadcast = broadcast.clone();
		let name = broadcast.unique_name(init.format.track_suffix());
		let request = broadcast.reserve_track(name).ok_or(moq_net::Error::Duplicate)?;

		let track = import::Track::audio(request, catalog.reserve().with_interval(interval), init)?;
		let children = children.clone();
		self.insert_media(track, children, None)
	}

	/// `interval` as in [`Self::audio`].
	pub fn video(
		&mut self,
		broadcast: Id,
		init: import::VideoInit,
		interval: Option<std::time::Duration>,
	) -> Result<Id, Error> {
		let Broadcast {
			producer: broadcast,
			catalog,
			children,
			..
		} = self.broadcast(broadcast)?;
		let broadcast = broadcast.clone();
		let name = broadcast.unique_name(init.format.track_suffix());
		let request = broadcast.reserve_track(name).ok_or(moq_net::Error::Duplicate)?;

		let priority = init.priority;
		let track = import::Track::video(request, catalog.reserve().with_interval(interval), init)?;
		let children = children.clone();
		self.insert_media(track, children, Some(priority))
	}

	/// Create a source timebase owned by `broadcast`, for containers that share one offset.
	pub fn timebase(&mut self, broadcast: Id) -> Result<Id, Error> {
		let timebase = self.broadcast(broadcast)?.catalog.timebase();
		let id = self.timebases.insert(broadcast)?;
		self.broadcast_mut(broadcast)?.timebases.insert(id, timebase);
		Ok(id)
	}

	/// Release a source timebase; containers already sharing it keep their offset.
	pub fn timebase_free(&mut self, timebase: Id) -> Result<(), Error> {
		let broadcast = self.timebases.remove(timebase).ok_or(Error::NotFound)?;
		if let Some(broadcast) = self.broadcasts.get_mut(broadcast) {
			broadcast.timebases.remove(&timebase);
		}
		Ok(())
	}

	/// Import a container, from `timebase` when shared, or with an independent offset.
	pub fn container(
		&mut self,
		broadcast: Id,
		init: import::ContainerInit<Extra>,
		timebase: Option<Id>,
	) -> Result<Id, Error> {
		let owner = timebase
			.map(|timebase| self.timebases.get(timebase).copied().ok_or(Error::NotFound))
			.transpose()?;
		if owner.is_some_and(|owner| owner != broadcast) {
			return Err(Error::InvalidConfig("the timebase belongs to another broadcast".into()));
		}
		let Broadcast {
			producer: broadcast,
			catalog,
			driver,
			children,
			timebases,
			..
		} = self.broadcast(broadcast)?;
		let init = match timebase {
			// The owner check above means a missing entry is a broadcast that closed and was reused.
			Some(timebase) => init.with_timebase(timebases.get(&timebase).ok_or(Error::NotFound)?.clone()),
			None => init,
		};
		let container = import::Demuxer::new(broadcast.clone(), catalog.reserve(), &init)?;
		let children = children.clone();
		let container = Container {
			inner: container,
			driver: driver.clone(),
			children: children.clone(),
		};
		children.insert(&mut self.containers, container, Child::Container)
	}

	pub fn media_video_priority(&self, media: Id) -> Result<i8, Error> {
		self.media
			.get(media)
			.ok_or(Error::MediaNotFound)?
			.video_priority
			.ok_or_else(|| Error::InvalidConfig("the lower rendition is not video".into()))
	}

	pub fn media_set_enabled(&mut self, media: Id, enabled: bool) -> Result<(), Error> {
		self.media
			.get_mut(media)
			.ok_or(Error::MediaNotFound)?
			.set_enabled(enabled)?;
		Ok(())
	}

	pub fn media_frame(&mut self, media: Id, data: &[u8], timestamp: hang::container::Timestamp) -> Result<(), Error> {
		let track = self.media.get_mut(media).ok_or(Error::MediaNotFound)?;
		track.decode(data, Some(timestamp))?;
		Ok(())
	}

	/// Mark a timeline break on this media importer.
	pub fn media_discontinuity(&mut self, media: Id) -> Result<(), Error> {
		let track = self.media.get_mut(media).ok_or(Error::MediaNotFound)?;
		track.discontinuity()?;
		Ok(())
	}

	/// Draw a group boundary on this media importer.
	///
	/// This ends the open group; the next frame starts a new one. Audio closes a group on its own
	/// once it holds about 100 ms, and video at its keyframes, so this only closes one early.
	pub fn media_cut(&mut self, media: Id) -> Result<(), Error> {
		let track = self.media.get_mut(media).ok_or(Error::MediaNotFound)?;
		track.cut(None)?;
		Ok(())
	}

	pub fn media_finish(&mut self, media: Id) -> Result<(), Error> {
		let Kept { inner, children } = self.media.remove(media).ok_or(Error::MediaNotFound)?;
		match inner.track.finish() {
			// The broadcast keeps the finished track, so its finish still holds it.
			Ok(finished) => {
				children.keep(Child::Media(media), finished);
				Ok(())
			}
			// A failed finish already dropped the track unfinished.
			Err(err) => {
				children.forget(Child::Media(media));
				Err(err.into())
			}
		}
	}

	/// Release a media track without finishing it; see [`Self::track_free`].
	pub fn media_free(&mut self, media: Id) -> Result<(), Error> {
		let released = self.media.remove(media).ok_or(Error::MediaNotFound)?;
		released.children.forget(Child::Media(media));
		Ok(())
	}

	/// Write a whole chunk of container bytes.
	///
	/// No timestamp: a container carries its tracks' timing itself.
	pub fn container_write(&mut self, container: Id, data: &[u8]) -> Result<(), Error> {
		let container = self.containers.get_mut(container).ok_or(Error::MediaNotFound)?;
		container.driver.check()?;
		let result = container.inner.decode(data);
		container.driver.check()?;
		Ok(result?)
	}

	/// Declare that the next chunk starts a new segment, rolling a group on every track.
	pub fn container_cut(&mut self, container: Id) -> Result<(), Error> {
		let container = self.containers.get_mut(container).ok_or(Error::MediaNotFound)?;
		container.driver.check()?;
		let result = container.inner.cut();
		container.driver.check()?;
		Ok(result?)
	}

	pub fn container_finish(&mut self, container: Id) -> Result<(), Error> {
		let id = container;
		let Container {
			inner,
			driver,
			children,
		} = self.containers.remove(id).ok_or(Error::MediaNotFound)?;
		match inner.finish() {
			Ok(finished) => {
				driver.check()?;
				// A track that failed on its own (only a text cue the input never ended) fails the
				// finish too, while the rest stay finished.
				let failed = !finished.failed().is_empty();
				children.keep(Child::Container(id), finished);
				match failed {
					true => Err(moq_mux::Error::from(moq_mux::container::fmp4::Error::UnendedTextSample).into()),
					false => Ok(()),
				}
			}
			// A failed finish consumes the importer and can leave tracks unfinished.
			Err(err) => {
				children.forget(Child::Container(id));
				driver.check()?;
				Err(err.into())
			}
		}
	}

	/// Insert or replace a caller-authored video rendition in the broadcast's catalog.
	///
	/// Errors if a media importer owns the name, since it publishes and retires its own rendition,
	/// or if the config changes the rendition's track identity, which takes a new name. The catalog
	/// is republished automatically.
	pub fn video_config(&mut self, broadcast: Id, name: &str, config: hang::catalog::VideoConfig) -> Result<(), Error> {
		writable(&config.container, moq_mux::container::Kind::Video)?;
		let broadcast = self.broadcast_mut(broadcast)?;
		if !broadcast.video.contains_key(name) && broadcast.catalog.is_claimed::<hang::catalog::VideoConfig>(name) {
			return Err(Error::Hang(hang::Error::Duplicate(name.to_string())));
		}
		if let Some(previous) = broadcast.video.get(name)
			&& !previous.same_identity(&config)
		{
			return Err(moq_mux::Error::IdentityChanged(name.to_string()).into());
		}
		broadcast.catalog.mutate(
			|catalog| {
				catalog.video.renditions.insert(name.to_string(), config.clone());
			},
			None,
		)?;
		broadcast.video.insert(name.to_string(), config);
		Ok(())
	}

	/// Insert or replace a caller-authored audio rendition in the broadcast's catalog.
	///
	/// Same rules as [`Self::video_config`].
	pub fn audio_config(&mut self, broadcast: Id, name: &str, config: hang::catalog::AudioConfig) -> Result<(), Error> {
		writable(&config.container, moq_mux::container::Kind::Audio)?;
		let broadcast = self.broadcast_mut(broadcast)?;
		if !broadcast.audio.contains_key(name) && broadcast.catalog.is_claimed::<hang::catalog::AudioConfig>(name) {
			return Err(Error::Hang(hang::Error::Duplicate(name.to_string())));
		}
		if let Some(previous) = broadcast.audio.get(name)
			&& !previous.same_identity(&config)
		{
			return Err(moq_mux::Error::IdentityChanged(name.to_string()).into());
		}
		broadcast.catalog.mutate(
			|catalog| {
				catalog.audio.renditions.insert(name.to_string(), config.clone());
			},
			None,
		)?;
		broadcast.audio.insert(name.to_string(), config);
		Ok(())
	}

	/// Remove a caller-authored video rendition from the broadcast's catalog by name.
	///
	/// A no-op for any name the caller didn't author, including one a media importer owns: dropping
	/// the handle is what retires the entry, and the importer holds its own. The catalog is
	/// republished automatically.
	pub fn video_remove(&mut self, broadcast: Id, name: &str) -> Result<(), Error> {
		let broadcast = self.broadcast_mut(broadcast)?;
		if broadcast.video.remove(name).is_some() {
			let mut catalog = broadcast.catalog.modify(None)?;
			catalog.video.renditions.remove(name);
			catalog.commit()?;
		}
		Ok(())
	}

	/// Remove a caller-authored audio rendition from the broadcast's catalog by name.
	///
	/// Same rules as [`Self::video_remove`].
	pub fn audio_remove(&mut self, broadcast: Id, name: &str) -> Result<(), Error> {
		let broadcast = self.broadcast_mut(broadcast)?;
		if broadcast.audio.remove(name).is_some() {
			let mut catalog = broadcast.catalog.modify(None)?;
			catalog.audio.renditions.remove(name);
			catalog.commit()?;
		}
		Ok(())
	}

	/// Replace the properties shared by every video rendition as one catalog update.
	pub fn video_properties(&mut self, broadcast: Id, properties: hang::catalog::VideoProperties) -> Result<(), Error> {
		let catalog = self.catalog(broadcast)?;
		let mut catalog = catalog.modify(None)?;
		catalog.video.set_properties(properties)?;
		catalog.commit()?;
		Ok(())
	}

	/// Insert or replace a top-level application catalog section by name.
	///
	/// `value` is any JSON document. [`hang::catalog::Extra::set`] rejects reserved Hang
	/// and MSF root names, including retired sections. Republishes the catalog automatically.
	pub fn catalog_section_set(&mut self, broadcast: Id, name: &str, value: serde_json::Value) -> Result<(), Error> {
		let catalog = self.catalog(broadcast)?;
		// A reserved name is refused before the edit, which would publish the catalog as it was.
		hang::catalog::Extra::default()
			.set(name, serde_json::Value::Null)
			.map_err(moq_mux::Error::from)?;
		// An edit refused for its size is undone, so it can't hold up the renditions written after it.
		let mut set = Ok(());
		catalog.mutate(|catalog| set = catalog.ext.set(name, value), None)?;
		Ok(set.map_err(moq_mux::Error::from)?)
	}

	/// Remove a top-level application catalog section by name.
	///
	/// A no-op if no section with that name exists. Republishes the catalog if it did.
	pub fn catalog_section_remove(&mut self, broadcast: Id, name: &str) -> Result<(), Error> {
		let catalog = self.catalog(broadcast)?;
		let mut guard = catalog.modify(None)?;
		guard.remove_section(name);
		guard.commit()?;
		Ok(())
	}

	#[cfg(test)]
	pub(crate) fn datagram_producer(&self, id: Id) -> Option<moq_net::datagram::Producer> {
		self.datagrams.get(id).map(|track| track.producer.clone())
	}

	/// The raw track producer behind a handle, for tests that publish what the C API
	/// can't express (a scale-less track).
	#[cfg(test)]
	pub(crate) fn track_producer(&mut self, track: Id) -> Option<&mut moq_net::track::Producer> {
		self.tracks.get_mut(track).map(|raw| &mut raw.inner)
	}

	/// A watch-only handle to a raw track's subscriber demand.
	pub fn track_demand(&self, track: Id) -> Result<moq_net::track::Demand, Error> {
		Ok(self.tracks.get(track).ok_or(Error::TrackNotFound)?.inner.demand())
	}

	/// A watch-only handle to a media importer's subscriber demand.
	///
	/// A container publishes several tracks and so has no single demand; its handle lives in
	/// another slab and is refused here, as moq-ffi refuses it.
	pub fn media_demand(&self, media: Id) -> Result<moq_net::track::Demand, Error> {
		Ok(self.media.get(media).ok_or(Error::MediaNotFound)?.demand())
	}

	/// Watch a track's subscriber demand, reporting the current state and every change.
	///
	/// `on_demand` fires with a [`moq_demand`] value immediately and again on each change, then
	/// once with a terminal code: `0` when the track ends or the watcher is
	/// closed, negative when the track aborts. Seeding with the current state is what makes a late
	/// registration safe: a track that went unused before the watcher existed still reports it.
	pub fn demand(&mut self, demand: moq_net::track::Demand, on_demand: OnStatus) -> Result<Id, Error> {
		let (task, close) = Task::new(on_demand);
		let id = self.demand.insert(DemandEntry {
			task,
			demand: demand.clone(),
			alive: kio::Producer::new(()),
		})?;

		tokio::spawn(async move {
			let res = crate::ffi::run(Self::run_demand(on_demand, demand, close)).await;

			// Deliver one final terminal callback (code <= 0), then drop the entry.
			// Pull it out from under the lock so the callback never runs while held.
			let entry = State::lock().publish.demand.remove(id);
			if let Some(entry) = entry {
				entry.task.callback.call(res);
			}
		});

		Ok(id)
	}

	pub(crate) async fn run_demand(
		callback: OnStatus,
		mut demand: moq_net::track::Demand,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		// The first change is the current state. Close is ignored until it is delivered, so a
		// watcher closed before its first poll still reports USED or UNUSED before the terminal.
		// An application dropping its producer ends the watcher; it does not keep the track
		// alive and reports the close as clean.
		let mut first = true;
		loop {
			let next = if first {
				first = false;
				demand.wanted_changed().await
			} else {
				tokio::select! {
					biased;
					_ = &mut close => return Ok(()),
					res = demand.wanted_changed() => res,
				}
			};
			let state = match next {
				Ok(true) => moq_demand::MOQ_DEMAND_WANTED,
				Ok(false) => moq_demand::MOQ_DEMAND_UNWANTED,
				Err(moq_net::Error::Dropped) => return Ok(()),
				Err(err) => return Err(err.into()),
			};
			callback.call(state as i32);
		}
	}

	/// Whether anyone consumes a demand watcher's track right now, until its terminal callback.
	pub fn demand_wanted(&self, watcher: Id) -> Result<bool, Error> {
		Ok(self.demand.get(watcher).ok_or(Error::NotFound)?.demand.wanted())
	}

	/// Call `on_refresh` once a subscriber of a demand watcher's track asks for a new group:
	/// [`moq_demand::MOQ_DEMAND_REFRESH`], or `0` once the watcher ended first, or negative once
	/// the track aborted.
	pub fn demand_refresh(&self, watcher: Id, on_refresh: OnStatus) -> Result<(), Error> {
		let entry = self.demand.get(watcher).ok_or(Error::NotFound)?;
		let demand = entry.demand.clone();
		let alive = entry.alive.consume();
		tokio::spawn(async move {
			let res = crate::ffi::run(async move {
				tokio::select! {
					biased;
					// The watcher's end first, so a cancelled wait never takes a later request.
					// A track that aborted still reports why, read without waiting.
					_ = alive.closed() => match demand.poll_closed(&kio::Waiter::noop()) {
						std::task::Poll::Ready(Err(moq_net::Error::Dropped)) => Ok(0),
						std::task::Poll::Ready(Err(err)) => Err(err.into()),
						_ => Ok(0),
					},
					res = demand.refresh() => match res {
						Ok(()) => Ok(moq_demand::MOQ_DEMAND_REFRESH as i32),
						// The track ended without an abort, as the watcher reports it.
						Err(moq_net::Error::Dropped) => Ok(0),
						Err(err) => Err(err.into()),
					},
				}
			})
			.await;
			on_refresh.call(res);
		});
		Ok(())
	}

	/// Stop a demand watcher. The task still delivers its terminal callback.
	pub fn demand_close(&mut self, watcher: Id) -> Result<(), Error> {
		self.demand
			.get_mut(watcher)
			.ok_or(Error::NotFound)?
			.task
			.close(Error::NotFound)
	}

	/// Serve subscriber requests for tracks the broadcast has not declared, delivering each as
	/// a track-request handle via `on_request`.
	///
	/// Without a live handler an unknown track name is refused, as before.
	pub fn dynamic(&mut self, broadcast: Id, on_request: OnStatus) -> Result<Id, Error> {
		let dynamic = self.producer(broadcast)?.requests();
		let Broadcast { driver, children, .. } = self.broadcast(broadcast)?;
		let dynamic = Dynamic::Broadcast(dynamic, broadcast, children.clone());
		self.spawn_dynamic(dynamic, on_request, driver.clone())
	}

	/// Serve fetches of uncached groups on a raw track, delivering each as a group-request
	/// handle via `on_group`.
	pub fn track_dynamic(&mut self, track: Id, on_group: OnStatus) -> Result<Id, Error> {
		let track = self.tracks.get(track).ok_or(Error::TrackNotFound)?;
		let dynamic = Dynamic::Track(Arc::new(track.inner.requests()), track.children.ended());
		self.spawn_dynamic(dynamic, on_group, Default::default())
	}

	/// Serve fetches of uncached groups on a track that has not been accepted yet.
	///
	/// A track requested by a fetch has a group request pending from birth; a handler obtained
	/// before [`Self::track_request_accept`] keeps it serviceable across the transition.
	pub fn track_request_dynamic(&mut self, request: Id, on_group: OnStatus) -> Result<Id, Error> {
		let request = self.track_request.get(request).ok_or(Error::NotFound)?;
		let dynamic = Dynamic::Track(Arc::new(request.request.requests()), request.children.ended());
		self.spawn_dynamic(dynamic, on_group, Default::default())
	}

	fn spawn_dynamic(
		&mut self,
		dynamic: Dynamic,
		callback: OnStatus,
		driver: crate::ffi::Background,
	) -> Result<Id, Error> {
		let writer = match &dynamic {
			Dynamic::Track(requests, _) => Some(Arc::downgrade(requests)),
			_ => None,
		};
		let id = self.dynamic.spawn(
			callback,
			|state| &mut state.publish.dynamic,
			|close| async move { driver.watch(Self::run_dynamic(callback, dynamic, close)).await },
		)?;
		// A handler whose task ended on its own leaves a dead entry; sweeping them once the map
		// doubles keeps it within twice the live handlers.
		if self.writers.len() >= self.writers_sweep {
			self.writers.retain(|_, writer| writer.strong_count() > 0);
			self.writers_sweep = (self.writers.len() * 2).max(16);
		}
		match writer {
			Some(writer) => self.writers.insert(id, writer),
			None => self.writers.remove(&id),
		};
		Ok(id)
	}

	/// The live track request handler `dynamic`, for writing below the track's newest group.
	pub(crate) fn writer(&self, dynamic: Id) -> Result<Arc<moq_net::track::Requests>, Error> {
		self.writers
			.get(&dynamic)
			.and_then(std::sync::Weak::upgrade)
			.ok_or(Error::NotFound)
	}

	async fn run_dynamic(
		callback: OnStatus,
		mut dynamic: Dynamic,
		mut close: oneshot::Receiver<()>,
	) -> Result<(), Error> {
		// Each fill hands out its groups one at a time, alongside the other fills.
		let mut fills = kio::Tasks::new();
		// Set by an explicit cancel, which leaves group requests already delivered answerable.
		let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
		let ended = match &dynamic {
			Dynamic::Track(_, ended) => Some(ended.clone()),
			_ => None,
		};
		loop {
			// The handler is owned here, so returning drops it and rejects whatever is pending.
			// `biased` so a pending close always wins over a ready request, and a track's handler
			// ends with its broadcast.
			let res = tokio::select! {
				biased;
				_ = &mut close => {
					cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
					return Ok(());
				}
				_ = kio::wait(|waiter| match &ended {
					Some(ended) => ended.poll_closed(waiter),
					None => std::task::Poll::Pending,
				}) => return Ok(()),
				res = kio::wait(|waiter| {
					let _ = fills.poll(waiter);
					match &mut dynamic {
						Dynamic::Broadcast(dynamic, broadcast, children) => {
							dynamic.poll_requested_track(waiter).map_ok(|request| {
								Some(Request::Track(Box::new(TrackRequest {
									broadcast: *broadcast,
									children: children.clone(),
									request,
								})))
							})
						}
						Dynamic::Datagrams(dynamic, children) => dynamic.poll_requested(waiter).map_ok(|request| Some(Request::Datagram(DatagramRequest { request, children: children.clone() }))),
						Dynamic::Track(dynamic, _) => dynamic.poll_requested_fill(waiter).map_ok(|fill| fill.map(Request::Fill)),
					}
				}) => res,
			};

			// A finished broadcast or track, or its application dropping the producer, ends requests.
			let request = match res {
				Ok(Some(request)) => request,
				Ok(None) => return Ok(()),
				Err(moq_net::Error::Closed | moq_net::Error::Dropped) => return Ok(()),
				Err(err) => return Err(err.into()),
			};

			// Hold the lock only to buffer the request; release it before the callback.
			let id = match request {
				Request::Track(request) => State::lock().publish.track_request.insert(*request)?,
				Request::Datagram(request) => State::lock().publish.datagram_request.insert(request)?,
				Request::Fill(fill) => {
					let mut serve = Box::pin(Self::serve_fill(callback, Arc::new(fill), cancelled.clone()));
					fills.push(move |waiter: &kio::Waiter| waiter.poll_future(serve.as_mut()));
					continue;
				}
			};
			callback.call(id);
		}
	}

	/// Hand `fill` to C a group at a time, each once the one before it reached a reader or
	/// nobody reads it any more, until every group is answered or nobody waits on the fill.
	async fn serve_fill(
		callback: OnStatus,
		fill: Arc<moq_net::track::FillGroups>,
		cancelled: Arc<std::sync::atomic::AtomicBool>,
	) {
		let mut changes = (*fill).clone();
		while let Some(start) = changes.wanted_changed().await {
			let (pending, answered) = oneshot::channel();
			let request = GroupRequest {
				fill: fill.clone(),
				start,
				_pending: pending,
			};
			let Ok(id) = State::lock().publish.group_request.insert(request) else {
				return;
			};
			// Withdrawn as an unread request is if the track ends first, dropping this task
			// before C answers: nothing would watch for its reader leaving any more.
			let _withdraw = Withdraw {
				id,
				fill: &fill,
				start,
				cancelled: &cancelled,
			};
			callback.call(id);
			let unwanted = kio::wait(|waiter| fill.poll_unwanted(start, waiter));
			tokio::select! {
				_ = answered => {}
				// Withdrawn, so answering it fails as not found, and the fill moves on.
				_ = unwanted => {}
			}
		}
	}

	/// Stop a track or group request handler. Pending requests are rejected, and the task
	/// still delivers its terminal callback.
	pub fn dynamic_close(&mut self, dynamic: Id) -> Result<(), Error> {
		self.writers.remove(&dynamic);
		self.dynamic.close(dynamic, Error::NotFound)
	}

	/// The name of a requested track, borrowed from the request's storage.
	pub fn track_request_name(&self, request: Id, dst: &mut crate::moq_string) -> Result<(), Error> {
		let name = self.track_request.get(request).ok_or(Error::NotFound)?.request.name();
		*dst = crate::moq_string {
			data: name.as_ptr().cast::<std::ffi::c_char>(),
			len: name.len(),
		};
		Ok(())
	}

	/// Accept a track request as a raw track, returning a track handle like [`Self::track`].
	pub fn track_request_accept(&mut self, request: Id, info: moq_net::track::Info) -> Result<Id, Error> {
		let TrackRequest { children, request, .. } = self.track_request.remove(request).ok_or(Error::NotFound)?;
		// Refused rather than accepted and released, so its reader learns the broadcast left.
		if children.is_closed() {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
			return Err(Error::BroadcastNotFound);
		}
		let raw = Kept {
			inner: request.accept(info),
			children: children.clone(),
		};
		children.insert(&mut self.tracks, raw, Child::Track)
	}

	/// Check that a track request still waits on an open broadcast, before opening an encoder for
	/// it, without taking it. One whose broadcast closed is taken and rejected as
	/// [`Self::track_request_take`] does.
	pub(crate) fn track_request_check(&mut self, request: Id) -> Result<(), Error> {
		let pending = self.track_request.get(request).ok_or(Error::NotFound)?;
		if pending.children.is_closed() {
			let TrackRequest { request, .. } = self.track_request.remove(request).ok_or(Error::NotFound)?;
			request.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
			return Err(Error::BroadcastNotFound);
		}
		Ok(())
	}

	/// Take a track request to publish an encoder on, with the catalog of the broadcast it was
	/// made on and that broadcast's children.
	///
	/// A request whose broadcast closed is rejected as [`Unroutable`](moq_net::StreamError::Unroutable),
	/// as [`Self::track_request_accept`] does, so its reader learns the broadcast left.
	pub(crate) fn track_request_take(&mut self, request: Id) -> Result<Requested, Error> {
		let TrackRequest {
			broadcast,
			children,
			request,
		} = self.track_request.remove(request).ok_or(Error::NotFound)?;
		if children.is_closed() {
			request.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
			return Err(Error::BroadcastNotFound);
		}
		let catalog = self.catalog(broadcast)?.clone();
		Ok(Requested {
			request,
			catalog,
			children,
		})
	}

	/// Accept a track request as an audio track, returning a media handle like [`Self::audio`].
	pub fn track_request_audio(
		&mut self,
		request: Id,
		init: import::AudioInit,
		interval: Option<std::time::Duration>,
	) -> Result<Id, Error> {
		let Requested {
			request,
			catalog,
			children,
		} = self.track_request_take(request)?;
		let track = import::Track::audio(request, catalog.reserve().with_interval(interval), init)?;
		self.insert_media(track, children, None)
	}

	/// Accept a track request as a video track, returning a media handle like [`Self::video`].
	pub fn track_request_video(
		&mut self,
		request: Id,
		init: import::VideoInit,
		interval: Option<std::time::Duration>,
	) -> Result<Id, Error> {
		let Requested {
			request,
			catalog,
			children,
		} = self.track_request_take(request)?;
		let priority = init.priority;
		let track = import::Track::video(request, catalog.reserve().with_interval(interval), init)?;
		self.insert_media(track, children, Some(priority))
	}

	/// Reject a track request, failing every subscriber waiting on it with `error_code`.
	pub fn track_request_abort(&mut self, request: Id, error_code: u16) -> Result<(), Error> {
		let request = self.track_request.remove(request).ok_or(Error::NotFound)?;
		request
			.request
			.reject(moq_net::Error::Stream(moq_net::StreamError::App(error_code)));
		Ok(())
	}

	/// Drop a track request, which rejects it.
	pub fn track_request_free(&mut self, request: Id) -> Result<(), Error> {
		self.track_request.remove(request).ok_or(Error::NotFound)?;
		Ok(())
	}

	/// The start, priority, and first frame of a requested group.
	pub fn group_request_info(&self, request: Id) -> Result<(u64, i8, u64), Error> {
		let request = self.group_request.get(request).ok_or(Error::NotFound)?;
		Ok((
			request.start,
			request.fill.priority(),
			request.fill.frame_start(request.start),
		))
	}

	/// Accept a group request, returning a group handle like [`Self::track_group`].
	///
	/// The producer is positioned at the request's `frame_start` so frames keep the
	/// indices they have in the group rather than restarting at 0.
	pub fn group_request_accept(&mut self, request: Id) -> Result<Id, Error> {
		let request = self.group_request.remove(request).ok_or(Error::NotFound)?;
		let group = request
			.fill
			.accept(request.start, None)?
			.ok_or(moq_net::Error::Duplicate)?;
		self.insert_group(group)
	}

	/// Refuse a group request, failing the readers waiting on it now as not found, so a later
	/// reader asks again; `error_code` is not delivered. A reader's time start fails with it
	/// until its ranges change, as serving it failed.
	pub fn group_request_abort(&mut self, request: Id, _error_code: u16) -> Result<(), Error> {
		let request = self.group_request.remove(request).ok_or(Error::NotFound)?;
		request.fill.refuse_groups(
			request.start..request.start + 1,
			moq_net::Error::Stream(moq_net::StreamError::NotFound),
		);
		Ok(())
	}

	/// Free a group request unanswered: refused as [`Self::group_request_abort`] refuses it,
	/// except a reader's time start, which is dropped. A C handler knows its groups only by
	/// key, so one lacking the time's key says no group starts there, and its reader starts at
	/// the group below rather than failing.
	pub fn group_request_free(&mut self, request: Id) -> Result<(), Error> {
		let request = self.group_request.remove(request).ok_or(Error::NotFound)?;
		let fill = &request.fill;
		let groups = request.start..request.start + 1;
		match fill.is_time_start() {
			true => fill.drop_groups(groups),
			false => fill.refuse_groups(groups, moq_net::Error::Stream(moq_net::StreamError::NotFound)),
		}
		Ok(())
	}

	/// Create a raw track on a broadcast for arbitrary byte payloads.
	///
	/// No codec, container, or catalog framing. This is the moq-net primitive
	/// for non-media tracks. Pair it with [`Self::video_config`] / [`Self::audio_config`]
	/// if you want to describe the track in the catalog as well.
	///
	/// Errors with `Duplicate` while a live track holds the name, including one a request handler
	/// served whose last producer was released while read and whose handler took its renewal. A
	/// renewal still queued is served by this: with another `info`, its readers end with
	/// `MalformedTrack` and the new track takes the name. A track created here is never asked for
	/// again: released unfinished while read, its readers read `Dropped`.
	pub fn track(&mut self, broadcast: Id, name: &str, info: Option<moq_net::track::Info>) -> Result<Id, Error> {
		let children = self.children(broadcast)?;
		let broadcast = self.producer(broadcast)?;
		let info = info.unwrap_or_default();
		let track = broadcast.create_track(name, info).ok_or(moq_net::Error::Duplicate)?;
		let raw = Kept {
			inner: track,
			children: children.clone(),
		};
		children.insert(&mut self.tracks, raw, Child::Track)
	}

	/// Append the next group to a raw track whose first frame is `payload` at `timestamp`, where
	/// the group starts, returning a group producer.
	pub fn track_group(&mut self, track: Id, timestamp: moq_net::Timestamp, payload: &[u8]) -> Result<Id, Error> {
		let raw = self.tracks.get_mut(track).ok_or(Error::TrackNotFound)?;
		let group = raw
			.inner
			.append_group(Frame::new(timestamp, bytes::Bytes::copy_from_slice(payload)))?;
		self.insert_group(group)
	}

	/// Create a raw group through track request handler `dynamic`, whose first frame is `payload`
	/// at `timestamp`, where the group starts, below the newest group or not.
	pub fn requests_create_group(
		&mut self,
		dynamic: Id,
		timestamp: moq_net::Timestamp,
		payload: &[u8],
	) -> Result<Id, Error> {
		let writer = self.writer(dynamic)?;
		let group = writer.create_group(Frame::new(timestamp, bytes::Bytes::copy_from_slice(payload)))?;
		drop(writer);
		self.insert_group(group)
	}

	/// Declare through track request handler `dynamic` that its track will never produce groups
	/// `start..end`, below the newest group or not.
	pub fn requests_skip(&mut self, dynamic: Id, start: u64, end: u64) -> Result<(), Error> {
		self.writer(dynamic)?.skip_groups(start..end);
		Ok(())
	}

	/// Declare through track request handler `dynamic` that its track will not produce groups
	/// `start..end`, below the newest group or not: each drops as not found.
	pub fn requests_drop(&mut self, dynamic: Id, start: u64, end: u64) -> Result<(), Error> {
		self.writer(dynamic)?.drop_groups(start..end)?;
		Ok(())
	}

	/// Write a single-frame group to a raw track, starting at its frame's timestamp: the
	/// unscaled group key on a scale-less track.
	pub fn track_frame(&mut self, track: Id, timestamp: moq_net::Timestamp, payload: &[u8]) -> Result<(), Error> {
		let raw = self.tracks.get_mut(track).ok_or(Error::TrackNotFound)?;
		#[expect(deprecated, reason = "C keeps this call until libmoq retires")]
		raw.inner
			.write_frame(Frame::new(timestamp, bytes::Bytes::copy_from_slice(payload)))?;
		Ok(())
	}

	/// Finish a raw track. No more groups or frames can be written.
	///
	/// [`Self::track_finish_at`] declares the boundary ahead of time, so this keeps that
	/// boundary and only releases the handle; the broadcast keeps the track.
	pub fn track_finish(&mut self, track: Id) -> Result<(), Error> {
		let id = track;
		let Kept { inner: track, children } = self.tracks.remove(id).ok_or(Error::TrackNotFound)?;
		// The kept handle stays a producer, whose appends the end refuses.
		if track.finished().is_none() {
			drop(track.clone().finish()?);
		}
		Kept { inner: track, children }.keep(Child::Track(id));
		Ok(())
	}

	/// The newest content a raw track holds: its newest group at that group's newest frame
	/// (0 while it is empty), or `None` before any group was written.
	pub fn track_largest(&self, track: Id) -> Result<Option<moq_net::track::Position>, Error> {
		Ok(self.tracks.get(track).ok_or(Error::TrackNotFound)?.inner.largest())
	}

	/// Declare a raw track's exclusive final group start.
	pub fn track_finish_at(&mut self, track: Id, final_start: u64) -> Result<(), Error> {
		let raw = self.tracks.get_mut(track).ok_or(Error::TrackNotFound)?;
		raw.inner.finish_at(moq_net::track::Position::group(final_start))?;
		Ok(())
	}

	/// Release a raw track without finishing it. Nobody wanting it, it ends cleanly; a reader that
	/// still does reads `Dropped`, unless the track served a request and the broadcast's next
	/// request for it serves the reader.
	pub fn track_free(&mut self, track: Id) -> Result<(), Error> {
		let released = self.tracks.remove(track).ok_or(Error::TrackNotFound)?;
		released.children.forget(Child::Track(track));
		Ok(())
	}

	/// Create a track on a broadcast and hand it, with the broadcast's catalog, to `publish`, which
	/// wraps it in a data producer that advertises the track in that catalog.
	///
	/// `refresh` sets the track's [`refresh`](moq_net::track::Info::refresh) ratio.
	fn data_track<T>(
		&mut self,
		broadcast: Id,
		name: &str,
		refresh: Option<u32>,
		publish: impl FnOnce(&moq_mux::catalog::Producer<Extra>, moq_net::track::Producer) -> moq_mux::Result<T>,
	) -> Result<Data<T>, Error> {
		let broadcast = self.broadcast_mut(broadcast)?;
		// Compressed: JSON is small and repetitive.
		let mut info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_compression(moq_net::track::Compression::Deflate);
		info.refresh = moq_net::track::Refresh::default().with_ratio(refresh);
		let track = broadcast
			.producer
			.create_track(name, info)
			.ok_or(moq_net::Error::Duplicate)?;
		let producer = publish(&broadcast.catalog, track)?;
		Ok(Data {
			producer,
			children: broadcast.children.clone(),
		})
	}

	/// Create a JSON snapshot track (lossy latest-value) on a broadcast, advertised in its catalog.
	///
	/// Values published via [`Self::json_snapshot_update`] reach subscribers as a single latest
	/// state; a late joiner only sees the newest value. The catalog entry (`json.tracks.<name>`,
	/// `mode: snapshot`) is written now and retired when the track finishes or fails.
	///
	/// With deltas on, the track carries a refresh ratio of 8: a join after more than eight
	/// snapshots' worth of deltas asks for the value restated in a fresh group, which a task
	/// answers until the track is finished.
	pub fn json_snapshot(&mut self, broadcast: Id, name: &str, config: moq_mux::json::Config) -> Result<Id, Error> {
		let refresh = config.deltas.then_some(8);
		let data = self.data_track(broadcast, name, refresh, |catalog, track| {
			catalog.json_snapshot(track, config)
		})?;
		self.refreshed(
			data,
			|publish| &mut publish.json_snapshot,
			Child::JsonSnapshot,
			|publish, id, waiter| {
				let json = publish.json_snapshot.get(id)?;
				Some(json.data.producer.poll_refresh(waiter).map(|res| res.is_err()))
			},
		)
	}

	/// Insert `data` into the table `slab` picks, then answer its joiners with a task until it is
	/// removed or a refresh fails.
	///
	/// `poll` polls the entry's refresh, `None` once it is gone, and is ready with `true` when the
	/// refresh failed. A failed restatement only stops the refreshes: the error that caused it (a
	/// closed track, a rejected write) reaches the caller through its next edit.
	fn refreshed<T>(
		&mut self,
		data: Data<T>,
		slab: fn(&mut Self) -> &mut NonZeroSlab<Refreshed<T>>,
		child: fn(Id) -> Child,
		poll: fn(&Self, Id, &kio::Waiter) -> Option<std::task::Poll<bool>>,
	) -> Result<Id, Error> {
		let alive = kio::Producer::new(());
		let closed = alive.consume();
		let children = data.children.clone();
		let id = children.insert(slab(self), Refreshed { data, _alive: alive }, child)?;
		crate::ffi::Background::new(async move {
			loop {
				let stop = kio::wait(|waiter| {
					// Check under the state lock that removes the entry, so a removal never slips
					// between the check and the lookup.
					let state = State::lock();
					if closed.poll_closed(waiter).is_ready() {
						return std::task::Poll::Ready(true);
					}
					poll(&state.publish, id, waiter).unwrap_or(std::task::Poll::Ready(true))
				})
				.await;
				if stop {
					return Ok(());
				}
			}
		});
		Ok(id)
	}

	/// Publish a new value to a JSON snapshot track at `timestamp` on the broadcast clock. A no-op
	/// if unchanged.
	pub fn json_snapshot_update(
		&mut self,
		json: Id,
		value: serde_json::Value,
		timestamp: moq_net::Timestamp,
	) -> Result<(), Error> {
		let json = &mut self.json_snapshot.get_mut(json).ok_or(Error::TrackNotFound)?.data;
		json.producer.update(&value, timestamp)?;
		Ok(())
	}

	/// Finish a JSON snapshot track and retire its catalog entry. No more values can be published.
	pub fn json_snapshot_finish(&mut self, json: Id) -> Result<(), Error> {
		let id = json;
		let json = self.json_snapshot.remove(id).ok_or(Error::TrackNotFound)?;
		json.data.children.forget(Child::JsonSnapshot(id));
		json.data.producer.finish(None)?;
		Ok(())
	}

	/// Create a JSON stream track (lossless append-log) on a broadcast, advertised in its catalog.
	///
	/// Every record appended via [`Self::json_stream_append`] is preserved and delivered in order.
	/// The catalog entry (`json.tracks.<name>`, `mode: stream`) lives as long as the track.
	pub fn json_stream(&mut self, broadcast: Id, name: &str, config: moq_mux::json::Config) -> Result<Id, Error> {
		let producer = self.data_track(broadcast, name, None, |catalog, track| {
			catalog.json_stream(track, config)
		})?;
		let children = producer.children.clone();
		children.insert(&mut self.json_stream, producer, Child::JsonStream)
	}

	/// Append one record to a JSON stream track at `timestamp` on the broadcast clock.
	pub fn json_stream_append(
		&mut self,
		stream: Id,
		value: serde_json::Value,
		timestamp: moq_net::Timestamp,
	) -> Result<(), Error> {
		let producer = self.json_stream.get_mut(stream).ok_or(Error::TrackNotFound)?;
		producer.producer.append(&value, timestamp)?;
		Ok(())
	}

	/// Finish a JSON stream track and retire its catalog entry. No more records can be appended.
	pub fn json_stream_finish(&mut self, stream: Id) -> Result<(), Error> {
		let producer = self.json_stream.remove(stream).ok_or(Error::TrackNotFound)?;
		producer.children.forget(Child::JsonStream(stream));
		producer.producer.finish(None)?;
		Ok(())
	}

	/// Create a JSON window track (a sliding run of records) on a broadcast.
	///
	/// Not advertised in the catalog, which has no window mode. The track carries a refresh ratio
	/// of 8: a join after more than eight headers' worth of edits asks for the window restated in a
	/// fresh group, which a task answers until the track is finished.
	pub fn json_window(&mut self, broadcast: Id, name: &str, config: moq_json::window::Config) -> Result<Id, Error> {
		let data = self.data_track(broadcast, name, Some(8), |_, track| {
			Ok(moq_json::window::Producer::new(track, config))
		})?;
		self.refreshed(
			data,
			|publish| &mut publish.json_window,
			Child::JsonWindow,
			|publish, id, waiter| {
				let window = publish.json_window.get(id)?;
				Some(window.data.producer.poll_refresh(waiter).map(|res| res.is_err()))
			},
		)
	}

	/// Append one record to the back of a JSON window at `timestamp` on the broadcast clock.
	pub fn json_window_push(
		&mut self,
		window: Id,
		value: serde_json::Value,
		timestamp: moq_net::Timestamp,
	) -> Result<(), Error> {
		let window = &mut self.json_window.get_mut(window).ok_or(Error::TrackNotFound)?.data;
		window.producer.push(&value, timestamp)?;
		Ok(())
	}

	/// Drop `count` records from the front of a JSON window, clamped to what it holds, at
	/// `timestamp` on the broadcast clock.
	pub fn json_window_pop(&mut self, window: Id, count: u64, timestamp: moq_net::Timestamp) -> Result<(), Error> {
		let window = &mut self.json_window.get_mut(window).ok_or(Error::TrackNotFound)?.data;
		window.producer.pop(count, timestamp)?;
		Ok(())
	}

	/// Close a JSON window's open group, so the next edit opens one restating the window.
	pub fn json_window_cut(&mut self, window: Id) -> Result<(), Error> {
		let window = &mut self.json_window.get_mut(window).ok_or(Error::TrackNotFound)?.data;
		window.producer.cut()?;
		Ok(())
	}

	/// Finish a JSON window track, keeping it so a late subscriber still finds it.
	pub fn json_window_finish(&mut self, window: Id) -> Result<(), Error> {
		let id = window;
		let window = self.json_window.remove(id).ok_or(Error::TrackNotFound)?;
		let Data { producer, children, .. } = window.data;
		match producer.finish() {
			Ok(finished) => {
				children.keep(Child::JsonWindow(id), finished);
				Ok(())
			}
			Err(err) => {
				children.forget(Child::JsonWindow(id));
				Err(err.into())
			}
		}
	}

	/// Write a frame into a raw group, at the group's unscaled key on a scale-less track.
	pub fn group_frame(&mut self, group: Id, timestamp: moq_net::Timestamp, payload: &[u8]) -> Result<(), Error> {
		let group = self.groups.get(group).ok_or(Error::GroupNotFound)?;
		let mut group = group.inner.lock();
		group
			.as_mut()
			.ok_or(Error::GroupNotFound)?
			.write_frame(Frame::new(timestamp, bytes::Bytes::copy_from_slice(payload)))?;
		Ok(())
	}

	fn insert_group(&mut self, group: moq_net::group::Producer) -> Result<Id, Error> {
		self.groups.insert(GroupEntry {
			inner: crate::state::Shared::new(group),
			ended: tokio::sync::watch::Sender::new(()),
		})
	}

	/// A raw group's producer, to wait on it without the global lock, and a receiver whose
	/// `changed` fails once the handle ends.
	pub fn group(
		&self,
		group: Id,
	) -> Result<
		(
			crate::state::Shared<moq_net::group::Producer>,
			tokio::sync::watch::Receiver<()>,
		),
		Error,
	> {
		let entry = self.groups.get(group).ok_or(Error::GroupNotFound)?;
		Ok((entry.inner.clone(), entry.ended.subscribe()))
	}

	/// The start of a raw group, which names it: on a scale-less track, the
	/// unscaled key its frames carry.
	pub fn group_start(&self, group: Id) -> Result<u64, Error> {
		let group = self.groups.get(group).ok_or(Error::GroupNotFound)?;
		let group = group.inner.lock();
		Ok(group.as_ref().ok_or(Error::GroupNotFound)?.start)
	}

	/// Finish a raw group. No more frames can be written.
	pub fn group_finish(&mut self, group: Id) -> Result<(), Error> {
		let group = self
			.groups
			.remove(group)
			.and_then(|group| group.inner.take())
			.ok_or(Error::GroupNotFound)?;
		#[expect(deprecated, reason = "C keeps this call until libmoq retires")]
		group.finish()?;
		Ok(())
	}

	/// Finish a raw group with its exclusive `end` in its track's timescale. No more frames can
	/// be written.
	pub fn group_finish_at(&mut self, group: Id, end: u64) -> Result<(), Error> {
		let group = self
			.groups
			.remove(group)
			.and_then(|group| group.inner.take())
			.ok_or(Error::GroupNotFound)?;
		group.finish_at(end)?;
		Ok(())
	}

	/// Give up a raw group for now, as dropping a [`moq_net::group::Producer`] does.
	pub fn group_abort(&mut self, group: Id) -> Result<(), Error> {
		let group = self
			.groups
			.remove(group)
			.and_then(|group| group.inner.take())
			.ok_or(Error::GroupNotFound)?;
		drop(group);
		Ok(())
	}

	/// Give up a raw group for good; see [`moq_net::group::Producer::skip`].
	pub fn group_skip(&mut self, group: Id) -> Result<(), Error> {
		let group = self
			.groups
			.remove(group)
			.and_then(|group| group.inner.take())
			.ok_or(Error::GroupNotFound)?;
		group.skip();
		Ok(())
	}
}

impl State {
	/// Release a broadcast and every child still open on it, returning what is left to end it.
	///
	/// Its children's handles are freed here and released by [`Closing::run`], as freeing each
	/// would, so none outlives the broadcast it publishes on.
	pub fn publish_close(&mut self, broadcast: Id) -> Result<Closing, Error> {
		let broadcast = self
			.publish
			.broadcasts
			.remove(broadcast)
			.ok_or(Error::BroadcastNotFound)?;
		let mut children: Vec<Box<dyn FnOnce() + Send>> = Vec::new();
		fn release(children: &mut Vec<Box<dyn FnOnce() + Send>>, child: Option<impl Send + 'static>) {
			if let Some(child) = child {
				children.push(Box::new(move || drop(child)));
			}
		}
		let (open, kept) = broadcast.children.close();
		for child in open {
			match child {
				Child::Media(id) => release(&mut children, self.publish.media.remove(id)),
				Child::Container(id) => release(&mut children, self.publish.containers.remove(id)),
				Child::Datagrams(id) => release(&mut children, self.publish.datagrams.remove(id)),
				Child::Track(id) => release(&mut children, self.publish.tracks.remove(id)),
				// Taken outside the global lock, which waits out a codec call holding the encoder,
				// so no call keeps its producer, and with it the track, past the close.
				Child::Audio(id) => {
					if let Ok(audio) = self.audio.remove(id) {
						children.push(Box::new(move || drop(audio.take())));
					}
				}
				Child::Video(id) => {
					if let Ok(video) = self.video.remove(id) {
						children.push(Box::new(move || drop(video.take())));
					}
				}
				Child::JsonSnapshot(id) => release(&mut children, self.publish.json_snapshot.remove(id)),
				Child::JsonStream(id) => release(&mut children, self.publish.json_stream.remove(id)),
				Child::JsonWindow(id) => release(&mut children, self.publish.json_window.remove(id)),
			}
		}
		Ok(Closing {
			children,
			kept,
			broadcast,
		})
	}
}

/// A broadcast released by [`State::publish_close`], ended by [`Closing::run`] once the global
/// lock is released.
///
/// An encoder holds its own lock across a codec call, a drain included, so ending one under the
/// global lock would stall every unrelated call behind that codec.
#[must_use = "the broadcast ends only once run"]
pub struct Closing {
	children: Vec<Box<dyn FnOnce() + Send>>,
	kept: Vec<Box<dyn Send>>,
	broadcast: Broadcast,
}

impl Closing {
	/// End the broadcast, then release its children, waiting out any encoder call in flight.
	pub fn run(self) -> Result<(), Error> {
		let children = self.children;
		Publish::close(
			self.broadcast,
			move || {
				for release in children {
					release();
				}
			},
			self.kept,
		)
	}
}

#[cfg(test)]
mod children_tests {
	use super::*;

	const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

	/// A standalone broadcast with one raw track and one media importer, each read by a subscriber.
	async fn children(state: &mut State) -> (Id, Id, Id, [moq_net::track::Subscriber; 2]) {
		let broadcast = state
			.publish
			.create((moq_net::broadcast::Info::new().produce(), Default::default()))
			.unwrap();
		let consumer = state.publish.broadcast(broadcast).unwrap().producer.consume();
		let track = state.publish.track(broadcast, "raw", None).unwrap();
		let mut head = b"OpusHead".to_vec();
		head.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
		let media = state
			.publish
			.audio(broadcast, import::AudioInit::new(import::AudioFormat::Opus, head), None)
			.unwrap();
		let name = state.publish.media_demand(media).unwrap().name().to_string();
		let readers = [
			consumer.track("raw").unwrap().subscribe(None).await.unwrap(),
			consumer.track(&name).unwrap().subscribe(None).await.unwrap(),
		];
		(broadcast, track, media, readers)
	}

	/// Closing a broadcast ends every child still open on it the way a publisher leaving does,
	/// and releases the child handles.
	#[tokio::test(start_paused = true)]
	async fn closing_a_broadcast_ends_its_open_tracks() {
		let mut state = State::new();
		let (broadcast, track, media, readers) = children(&mut state).await;
		state.publish_close(broadcast).unwrap().run().unwrap();
		for mut reader in readers {
			let read = kio::clock::timeout(TIMEOUT, reader.recv_group()).await;
			assert!(matches!(
				read.expect("the track carried on"),
				Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))
			));
		}
		assert!(matches!(state.publish.track_finish(track), Err(Error::TrackNotFound)));
		assert!(matches!(state.publish.media_finish(media), Err(Error::MediaNotFound)));
	}

	/// A failed catalog edit still closes the broadcast before releasing its children.
	#[tokio::test(start_paused = true)]
	async fn a_failed_catalog_retire_still_ends_children_unroutable() {
		let mut state = State::new();
		let broadcast = state
			.publish
			.create((moq_net::broadcast::Info::new().produce(), Default::default()))
			.unwrap();
		let consumer = state.publish.broadcast(broadcast).unwrap().producer.consume();
		state
			.publish
			.video_config(
				broadcast,
				"cam",
				hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
			)
			.unwrap();
		state.publish.track(broadcast, "raw", None).unwrap();
		let mut reader = consumer.track("raw").unwrap().subscribe(None).await.unwrap();
		// A refused commit keeps the edit in memory, so retiring "cam" republishes it and fails too.
		let mut deep = serde_json::Value::Null;
		for _ in 0..200 {
			deep = serde_json::Value::Array(vec![deep]);
		}
		let refused = state.publish.catalog_section_set(broadcast, "video", deep.clone());
		assert!(matches!(
			refused,
			Err(Error::Mux(moq_mux::Error::Hang(hang::Error::ReservedSection(_))))
		));
		let mut guard = state.publish.catalog(broadcast).unwrap().modify(None).unwrap();
		guard.set_section("deep", deep).unwrap();
		guard.commit().unwrap_err();

		state.publish_close(broadcast).unwrap().run().unwrap();
		let read = kio::clock::timeout(TIMEOUT, reader.recv_group()).await;
		assert!(matches!(
			read.expect("the track carried on"),
			Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))
		));
	}

	/// Clean close keeps finished media and caller-authored renditions until the catalog ends, while
	/// unfinished media is released.
	#[tokio::test(start_paused = true)]
	async fn clean_close_preserves_finished_catalog_entries() {
		let mut state = State::new();
		let broadcast = state
			.publish
			.create((moq_net::broadcast::Info::new().produce(), Default::default()))
			.unwrap();
		let catalog = state.publish.catalog(broadcast).unwrap().clone();
		let init = || {
			let mut head = b"OpusHead".to_vec();
			head.extend_from_slice(&[1, 2, 0, 0, 0x80, 0xbb, 0, 0, 0, 0, 0]);
			import::AudioInit::new(import::AudioFormat::Opus, head)
		};
		let finished = state.publish.audio(broadcast, init(), None).unwrap();
		let finished_name = state.publish.media_demand(finished).unwrap().name().to_string();
		let unfinished = state.publish.audio(broadcast, init(), None).unwrap();
		let unfinished_name = state.publish.media_demand(unfinished).unwrap().name().to_string();
		state.publish.media_finish(finished).unwrap();
		state
			.publish
			.video_config(
				broadcast,
				"caller-video",
				hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
			)
			.unwrap();
		state
			.publish
			.audio_config(
				broadcast,
				"caller-audio",
				hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
			)
			.unwrap();

		state.publish_close(broadcast).unwrap().run().unwrap();
		let snapshot = catalog.snapshot();
		assert!(snapshot.audio.renditions.contains_key(&finished_name));
		assert!(snapshot.video.renditions.contains_key("caller-video"));
		assert!(snapshot.audio.renditions.contains_key("caller-audio"));
		assert!(!snapshot.audio.renditions.contains_key(&unfinished_name));
	}

	/// Closing a broadcast ends its data tracks the way it ends media ones, and releases their
	/// handles.
	#[tokio::test(start_paused = true)]
	async fn closing_a_broadcast_ends_its_open_data_tracks() {
		let mut state = State::new();
		let broadcast = state
			.publish
			.create((moq_net::broadcast::Info::new().produce(), Default::default()))
			.unwrap();
		let consumer = state.publish.broadcast(broadcast).unwrap().producer.consume();
		let json = moq_mux::json::Config::default;
		let json_snapshot = state.publish.json_snapshot(broadcast, "json-snapshot", json()).unwrap();
		let json_stream = state.publish.json_stream(broadcast, "json-stream", json()).unwrap();
		let mut readers = Vec::new();
		for name in ["json-snapshot", "json-stream"] {
			readers.push(consumer.track(name).unwrap().subscribe(None).await.unwrap());
		}

		state.publish_close(broadcast).unwrap().run().unwrap();
		for mut reader in readers {
			let read = kio::clock::timeout(TIMEOUT, reader.recv_group()).await;
			assert!(matches!(
				read.expect("the track carried on"),
				Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))
			));
		}
		let json = serde_json::Value::Null;
		assert!(matches!(
			state
				.publish
				.json_snapshot_update(json_snapshot, json.clone(), moq_net::Timestamp::ZERO),
			Err(Error::TrackNotFound)
		));
		assert!(matches!(
			state
				.publish
				.json_stream_append(json_stream, json, moq_net::Timestamp::ZERO),
			Err(Error::TrackNotFound)
		));
	}

	/// A track finished before its broadcast closes ends cleanly.
	#[tokio::test(start_paused = true)]
	async fn finishing_before_close_ends_tracks_cleanly() {
		let mut state = State::new();
		let (broadcast, track, media, readers) = children(&mut state).await;
		state.publish.track_finish(track).unwrap();
		state.publish.media_finish(media).unwrap();
		state.publish_close(broadcast).unwrap().run().unwrap();
		for mut reader in readers {
			let read = kio::clock::timeout(TIMEOUT, reader.recv_group()).await;
			assert!(matches!(read.expect("the track carried on"), Ok(None)));
		}
	}

	/// A child made after its broadcast closed is refused and released, as freeing it would be.
	#[tokio::test(start_paused = true)]
	async fn a_child_of_a_closed_broadcast_is_refused() {
		let children = Children::default();
		children.close();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("late", None).unwrap();
		let datagrams = broadcast.create_datagrams("late", Default::default()).unwrap();
		let mut reader = track.subscribe(None);
		let mut datagram_reader = datagrams.consume();
		let mut tracks = NonZeroSlab::default();
		let kept = Kept {
			inner: track,
			children: children.clone(),
		};
		assert!(matches!(
			children.insert(&mut tracks, kept, Child::Track),
			Err(Error::BroadcastNotFound)
		));
		assert!(matches!(reader.recv_group().await, Err(moq_net::Error::Dropped)));
		let mut producers = NonZeroSlab::default();
		let datagrams = Datagrams::new(datagrams, children.clone());
		assert!(matches!(
			children.insert(&mut producers, datagrams, Child::Datagrams),
			Err(Error::BroadcastNotFound)
		));
		assert!(matches!(datagram_reader.recv().await, Err(moq_net::Error::Dropped)));
	}
}

#[cfg(test)]
mod supervision_tests;

/// A datagram producer and the signal ending its demand watchers.
struct Datagrams {
	producer: moq_net::datagram::Producer,
	children: Children,
	alive: kio::Producer<()>,
	/// Each demand watcher's producer clone, emptied when this handle goes so no watcher keeps
	/// the track open past it, however late its task runs.
	watchers: Vec<std::sync::Weak<Watched>>,
}

impl Datagrams {
	fn new(producer: moq_net::datagram::Producer, children: Children) -> Self {
		Self {
			producer,
			children,
			alive: kio::Producer::new(()),
			watchers: Vec::new(),
		}
	}
}

impl Drop for Datagrams {
	fn drop(&mut self) {
		for watcher in self.watchers.drain(..) {
			if let Some(watcher) = watcher.upgrade() {
				// Dropped once the slot is unlocked, since ending the track wakes its watcher.
				let producer = watcher
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner)
					.producer
					.take();
				drop(producer);
			}
		}
	}
}

/// What a demand watcher reads its track through.
type Watched = std::sync::Mutex<Watch>;

struct Watch {
	/// The watcher's producer clone, `None` once the track's handle went.
	producer: Option<moq_net::datagram::Producer>,
	/// The priority the watcher last delivered (or is delivering), which a callback reads once the
	/// handle went: the task may still deliver an event it captured before then.
	delivered: Option<i8>,
}

impl Watch {
	/// The track's priority while its handle is held, else the one last delivered.
	fn priority(&self) -> Option<i8> {
		match &self.producer {
			Some(producer) => producer.priority(),
			None => self.delivered,
		}
	}
}

struct DatagramRequest {
	request: moq_net::datagram::Request,
	children: Children,
}

/// Refuse a container this build can read but not write, as a catalog does before it advertises a
/// rendition, so no subscriber is told of frames the library can't produce.
fn writable(container: &hang::catalog::Container, kind: moq_mux::container::Kind) -> Result<(), Error> {
	// Every CMAF is writable, and building its wire would parse an init the caller vouches for.
	if let hang::catalog::Container::Cmaf { .. } = container {
		return Ok(());
	}
	let wire = moq_mux::catalog::hang::Wire::new(container, kind)?;
	moq_mux::container::Container::writable(&wire)
		.map_err(|err| Error::UnsupportedConfig(format!("{container:?} container: {err}")))
}

struct DatagramDemand {
	task: Task,
	producer: Arc<Watched>,
}

impl Publish {
	pub fn datagrams(&mut self, broadcast: Id, name: &str, info: moq_net::datagram::Info) -> Result<Id, Error> {
		let children = self.children(broadcast)?;
		let producer = self
			.producer(broadcast)?
			.create_datagrams(name, info)
			.ok_or(moq_net::Error::Duplicate)?;
		children.insert(
			&mut self.datagrams,
			Datagrams::new(producer, children.clone()),
			Child::Datagrams,
		)
	}

	pub fn datagrams_write(&mut self, track: Id, timestamp: moq_net::Timestamp, payload: &[u8]) -> Result<(), Error> {
		Ok(self
			.datagrams
			.get_mut(track)
			.ok_or(Error::TrackNotFound)?
			.producer
			.write(moq_net::datagram::Datagram::new(
				timestamp,
				bytes::Bytes::copy_from_slice(payload),
			))?)
	}

	pub fn datagrams_priority(&self, track: Id) -> Result<Option<i8>, Error> {
		Ok(self
			.datagrams
			.get(track)
			.ok_or(Error::TrackNotFound)?
			.producer
			.priority())
	}

	pub fn datagrams_finish(&mut self, id: Id) -> Result<(), Error> {
		let entry = self.datagrams.remove(id).ok_or(Error::TrackNotFound)?;
		entry.children.forget(Child::Datagrams(id));
		entry.producer.clone().finish();
		Ok(())
	}

	/// Release a datagram track without finishing it: its readers end with `Dropped`, and its
	/// demand watchers end too.
	pub fn datagrams_free(&mut self, id: Id) -> Result<(), Error> {
		let entry = self.datagrams.remove(id).ok_or(Error::TrackNotFound)?;
		entry.children.forget(Child::Datagrams(id));
		Ok(())
	}

	pub fn datagrams_dynamic(&mut self, broadcast: Id, callback: OnStatus) -> Result<Id, Error> {
		let broadcast = self.broadcast(broadcast)?;
		let dynamic = Dynamic::Datagrams(broadcast.producer.requests().datagrams(), broadcast.children.clone());
		let driver = broadcast.driver.clone();
		self.spawn_dynamic(dynamic, callback, driver)
	}

	pub fn datagram_request_name(&self, id: Id, dst: &mut crate::moq_string) -> Result<(), Error> {
		let name = self.datagram_request.get(id).ok_or(Error::NotFound)?.request.name();
		*dst = crate::moq_string {
			data: name.as_ptr().cast(),
			len: name.len(),
		};
		Ok(())
	}

	pub fn datagram_request_priority(&self, id: Id) -> Result<Option<i8>, Error> {
		Ok(self.datagram_request.get(id).ok_or(Error::NotFound)?.request.priority())
	}

	pub fn datagram_request_accept(&mut self, id: Id, info: moq_net::datagram::Info) -> Result<Id, Error> {
		let request = self.datagram_request.remove(id).ok_or(Error::NotFound)?;
		if request.children.is_closed() {
			request
				.request
				.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));
			return Err(Error::BroadcastNotFound);
		}
		let entry = Datagrams::new(request.request.accept(info), request.children.clone());
		request.children.insert(&mut self.datagrams, entry, Child::Datagrams)
	}

	pub fn datagram_request_abort(&mut self, id: Id, code: u16) -> Result<(), Error> {
		self.datagram_request
			.remove(id)
			.ok_or(Error::NotFound)?
			.request
			.reject(moq_net::Error::Stream(moq_net::StreamError::App(code)));
		Ok(())
	}

	pub fn datagram_request_free(&mut self, id: Id) -> Result<(), Error> {
		self.datagram_request.remove(id).ok_or(Error::NotFound)?;
		Ok(())
	}

	pub fn datagrams_demand(&mut self, track: Id, callback: OnStatus) -> Result<Id, Error> {
		let entry = self.datagrams.get_mut(track).ok_or(Error::TrackNotFound)?;
		let priority = entry.producer.priority();
		let watched = Arc::new(Watched::new(Watch {
			producer: Some(entry.producer.clone()),
			delivered: priority,
		}));
		entry.watchers.retain(|watcher| watcher.strong_count() > 0);
		entry.watchers.push(Arc::downgrade(&watched));
		let alive = entry.alive.consume();
		let (task, mut close) = Task::new(callback);
		let id = self.datagram_demand.insert(DatagramDemand {
			task,
			producer: watched.clone(),
		})?;
		tokio::spawn(async move {
			let res = crate::ffi::run(async move {
				let mut priority = priority;
				loop {
					watched
						.lock()
						.unwrap_or_else(std::sync::PoisonError::into_inner)
						.delivered = priority;
					callback.call(match priority {
						Some(_) => moq_demand::MOQ_DEMAND_WANTED as i32,
						None => moq_demand::MOQ_DEMAND_UNWANTED as i32,
					});
					priority = tokio::select! {
					 biased;
					 _ = &mut close => return Ok(()),
					 _ = alive.closed() => return Ok(()),
					 next = kio::wait(|waiter| {
						 let mut watched = watched.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
						 // Emptied only as `alive` closes, which wakes this task to end.
						 let Some(producer) = watched.producer.as_mut() else {
							 return std::task::Poll::Pending;
						 };
						 loop {
							 let next = std::task::ready!(producer.poll_priority_changed(waiter));
							 if next != priority {
								 return std::task::Poll::Ready(next);
							 }
						 }
					 }) => next,
					};
				}
			})
			.await;
			let entry = State::lock().publish.datagram_demand.remove(id);
			if let Some(entry) = entry {
				entry.task.callback.call(res);
			}
		});
		Ok(id)
	}

	pub fn datagram_demand_priority(&self, id: Id) -> Result<Option<i8>, Error> {
		let entry = self.datagram_demand.get(id).ok_or(Error::NotFound)?;
		let watch = entry.producer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		Ok(watch.priority())
	}

	pub fn datagram_demand_close(&mut self, id: Id) -> Result<(), Error> {
		self.datagram_demand
			.get_mut(id)
			.ok_or(Error::NotFound)?
			.task
			.close(Error::NotFound)
	}
}
