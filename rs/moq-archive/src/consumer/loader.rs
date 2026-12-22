//! Every read of a stored object, through one cache and a fixed number of turns.
//!
//! Reads are shared by object, so any number of fills for one wait on a single GET, and each stops
//! once nobody waits for it. A read nobody else has running waits its turn holding nothing. The
//! refresh reads one object at a time beside those turns, so fills never hold back the live feed.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use futures::FutureExt;
use futures::future::{BoxFuture, Shared, WeakShared};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt};

use super::index::{self, Index, Start};
use crate::layout::Object;
use crate::{Error, Result, Store};

/// How many turns fills share. A fill reading in its own turn takes one more while it does. With the refresh's own read, a replay reads 16 objects at once:
/// at 8 Mbps, the 4 s a producer keeps an object open by default is 4 MB, so they take about what
/// [`Config::cache`](super::Config::cache) keeps by default.
pub(super) const TURNS: usize = 15;

/// What a read found: the object, or `None` once a listing confirmed it gone.
type Loaded = Result<Option<Arc<Object>>>;

/// Where a read stands in line.
#[derive(Clone, Copy)]
pub(super) enum Line {
	/// The caller holds nothing, so the read waits for a turn behind those asked before it.
	Back,
	/// The caller waited for a [`Turn`] already, so its read starts at once.
	Held,
	/// The refresh, or opening the archive, which reads one object at a time and never waits.
	Live,
}

pub(super) struct Loader<S> {
	pub retention: Option<Duration>,
	pub store: Store<S>,
	cache: quick_cache::sync::Cache<Path, Arc<Object>, Weight>,
	lines: Arc<Mutex<Lines>>,
}

/// The turns taken and what waits for one, under one lock.
#[derive(Default)]
struct Lines {
	taken: usize,
	next: u64,
	/// Oldest first; each is set once its turn comes.
	waiting: BTreeMap<u64, kio::Producer<bool>>,
	/// The reads waiting or running, by object.
	reads: HashMap<Path, Read>,
	/// How many [`Hold`]s are out.
	held: usize,
}

struct Read {
	turn: u64,
	loaded: WeakShared<BoxFuture<'static, Loaded>>,
}

impl Lines {
	/// Start the read or fill waiting under `id`, if it still waits.
	fn start(&mut self, id: u64) {
		if let Some(turn) = self.waiting.remove(&id) {
			self.taken += 1;
			if let Ok(mut started) = turn.write() {
				*started = true;
			}
		}
	}

	/// Start whatever has waited longest, while turns are free.
	fn advance(&mut self) {
		while self.taken < TURNS
			&& let Some((&id, _)) = self.waiting.first_key_value()
		{
			self.start(id);
		}
	}
}

/// A place in line, then a turn once [`ready`](Self::ready). Dropping it gives either up.
pub(super) struct Turn {
	lines: Arc<Mutex<Lines>>,
	id: u64,
	/// The object it reads, unless a fill took it.
	path: Option<Path>,
	started: kio::Consumer<bool>,
}

impl Turn {
	/// Take the last place in line, for the caller to queue under the lock it holds.
	fn queue(lines: &Arc<Mutex<Lines>>, state: &mut Lines, path: Option<Path>) -> Self {
		let id = state.next;
		state.next += 1;
		let turn = kio::Producer::new(false);
		let started = turn.consume();
		state.waiting.insert(id, turn);
		state.advance();
		Self {
			lines: lines.clone(),
			id,
			path,
			started,
		}
	}

	async fn ready(&self) {
		// The producer leaves only once it set this.
		let _ = self
			.started
			.wait(|started| match **started {
				true => Poll::Ready(()),
				false => Poll::Pending,
			})
			.await;
	}
}

impl Drop for Turn {
	fn drop(&mut self) {
		let mut lines = self.lines.lock().unwrap();
		// A read abandoned here may have been asked again since.
		if let Some(path) = &self.path
			&& lines.reads.get(path).is_some_and(|read| read.turn == self.id)
		{
			lines.reads.remove(path);
		}
		if lines.waiting.remove(&self.id).is_none() {
			lines.taken -= 1;
			lines.advance();
		}
	}
}

/// Leave to keep an object while a slow reader takes what it holds. As many as there are turns, and
/// apart from them, since a reader may take as long as it likes.
pub(super) struct Hold(Arc<Mutex<Lines>>);

impl Drop for Hold {
	fn drop(&mut self) {
		self.0.lock().unwrap().held -= 1;
	}
}

impl<S: ObjectStore> Loader<S> {
	pub fn new(store: Store<S>, cache: u64, retention: Option<Duration>) -> Self {
		let options = quick_cache::OptionsBuilder::new()
			// An object may take the whole capacity, which more shards would split between them and
			// a share set aside for new objects would cut.
			.shards(1)
			.hot_allocation(1.0)
			.weight_capacity(cache)
			// Only sizes its tables; the byte capacity is the real bound.
			.estimated_items_capacity(1024)
			.build()
			.expect("the capacity is set");
		Self {
			retention,
			store,
			cache: quick_cache::sync::Cache::with_options(options, Weight, Default::default(), Default::default()),
			lines: Default::default(),
		}
	}

	/// Drop the objects past retention from `index` and the cache.
	pub fn expire(&self, index: &mut Index) {
		index.expire(|path| {
			self.cache.remove(path);
		});
	}

	/// Whether the cache holds every object at `paths`.
	pub fn cached<'a>(&self, mut paths: impl Iterator<Item = &'a Path>) -> bool {
		paths.all(|path| self.cache.contains_key(path))
	}

	/// Wait for a turn, which covers holding objects while reading more of them one at a time with
	/// [`Line::Held`].
	pub async fn turn(&self) -> Turn {
		let turn = Turn::queue(&self.lines, &mut self.lines.lock().unwrap(), None);
		turn.ready().await;
		turn
	}

	/// Leave to keep an object while waiting on a reader, or `None` when enough are kept: let go of
	/// it then, and ask for it again after.
	pub fn hold(&self) -> Option<Hold> {
		let mut lines = self.lines.lock().unwrap();
		if lines.held == TURNS {
			return None;
		}
		lines.held += 1;
		Some(Hold(self.lines.clone()))
	}

	/// The object at `path`, from the cache or one GET shared by everyone waiting for it, checked
	/// against the key it is listed under. Only a confirming listing turns an unavailable object
	/// into a retention gap. Dropping this leaves the line, or stops the read once nobody else
	/// waits for it.
	pub async fn object(
		self: &Arc<Self>,
		index: &Arc<index::Shared>,
		path: &Path,
		start: Start,
		timed: bool,
		line: Line,
	) -> Loaded {
		if self.retention.is_some() && !index.lock().unwrap().contains(start) {
			return Ok(None);
		}
		let loaded = match self.cache.get(path) {
			Some(object) => Some(object),
			None => self.read(index, path, start, timed, line).await?,
		};
		// A read can wait for storage across the cutoff, or race another's pruning.
		if self.retention.is_some() && loaded.is_some() {
			let mut index = index.lock().unwrap();
			self.expire(&mut index);
			if !index.contains(start) {
				self.cache.remove(path);
				return Ok(None);
			}
		}
		Ok(loaded)
	}

	/// Join the read of `path`, or put one in line.
	fn read(
		self: &Arc<Self>,
		index: &Arc<index::Shared>,
		path: &Path,
		start: Start,
		timed: bool,
		line: Line,
	) -> Shared<BoxFuture<'static, Loaded>> {
		let mut lines = self.lines.lock().unwrap();
		let joined = lines
			.reads
			.get(path)
			.and_then(|read| Some((read.turn, read.loaded.upgrade()?)));
		let (id, loaded) = match joined {
			Some(joined) => joined,
			None => {
				let turn = Turn::queue(&self.lines, &mut lines, Some(path.clone()));
				let id = turn.id;
				let (loader, index, key) = (self.clone(), index.clone(), path.clone());
				let loaded = async move {
					turn.ready().await;
					let loaded = loader.fetch(&index, &key, start, timed).await;
					// Cached before the turn drops, so whoever asks next finds the object or its read.
					if let Ok(Some(object)) = &loaded
						&& (loader.retention.is_none() || index.lock().unwrap().contains(start))
					{
						loader.cache.insert(key, object.clone());
					}
					drop(turn);
					loaded
				}
				.boxed()
				.shared();
				let read = Read {
					turn: id,
					loaded: loaded.downgrade().expect("it has not run"),
				};
				lines.reads.insert(path.clone(), read);
				(id, loaded)
			}
		};
		if !matches!(line, Line::Back) {
			lines.start(id);
		}
		loaded
	}

	async fn fetch(&self, index: &index::Shared, path: &Path, start: Start, timed: bool) -> Loaded {
		let store = self.store.inner();
		let read = async {
			let bytes = store.get(path).await?.bytes().await?;
			let object = Object::decode(bytes, timed)?;
			let found = object.start()?;
			if (found.group, found.frame) != start {
				return Err(Error::Path(path.to_string()));
			}
			Ok(Arc::new(object))
		};
		let err = match read.await {
			Ok(object) => return Ok(Some(object)),
			Err(err) => err,
		};
		match index.pruned(store, start).await {
			Ok(true) => Ok(None),
			Ok(false) => {
				tracing::warn!(%path, %err, "archived object is unavailable");
				Err(err)
			}
			Err(list) => {
				tracing::warn!(%path, %err, %list, "archived object is unavailable to read or list");
				Err(err)
			}
		}
	}
}

/// Weighs a cached object by the memory it takes.
#[derive(Clone)]
struct Weight;

impl quick_cache::Weighter<Path, Arc<Object>> for Weight {
	fn weight(&self, _path: &Path, object: &Arc<Object>) -> u64 {
		object.weight()
	}
}
