//! One session's announce cursors, shared by every stream watching the same routes.

use super::*;
use std::{collections::btree_map, ops::Bound, sync::Mutex};

/// Which routes a [`Feed`] carries: every stream of a session asking for the same shares one.
#[derive(Clone, PartialEq, Eq, Hash)]
pub(crate) struct FeedKey {
	/// The prefix the peer asked for.
	pub prefix: Path,
	/// The peer whose routes are left out.
	pub exclude: Hop,
	/// Whether hidden routes are included.
	pub hidden: bool,
}

/// The feeds one session's streams share, by what they carry.
///
/// A peer may open many streams for one prefix, as released moq-lite-06 clients do. Each
/// distinct prefix costs the origin one cursor however many watch it, so an announcement is
/// ranked once for them all under the origin's lock.
#[derive(Clone, Default)]
pub(crate) struct Feeds(Arc<Mutex<HashMap<FeedKey, std::sync::Weak<SharedFeed>>>>);

impl Feeds {
	/// Watch the routes of `origin`, which must be the same view for equal keys.
	pub fn open(&self, key: FeedKey, origin: &Consumer) -> Feed {
		let mut feeds = self.0.lock().unwrap();
		let shared = match feeds.get(&key).and_then(std::sync::Weak::upgrade) {
			Some(shared) => shared,
			None => {
				let shared = Arc::new(SharedFeed {
					feeds: Arc::downgrade(&self.0),
					key: key.clone(),
					// Each reader counts what it hands its own stream.
					log: Mutex::new(FeedLog::new(origin.untagged().routes())),
				});
				feeds.insert(key, Arc::downgrade(&shared));
				shared
			}
		};
		Feed {
			shared,
			root: origin.root().clone(),
			stats: origin.stats().clone(),
			at: 0,
			held: HashMap::new(),
		}
	}

	/// How many cursors the origin keeps for this session.
	#[cfg(test)]
	pub fn len(&self) -> usize {
		self.0.lock().unwrap().len()
	}
}

struct SharedFeed {
	feeds: std::sync::Weak<Mutex<HashMap<FeedKey, std::sync::Weak<SharedFeed>>>>,
	key: FeedKey,
	log: Mutex<FeedLog>,
}

impl Drop for SharedFeed {
	fn drop(&mut self) {
		let Some(feeds) = self.feeds.upgrade() else { return };
		let mut feeds = feeds.lock().unwrap();
		// A stream may have opened a successor since the last reader left.
		if feeds.get(&self.key).is_some_and(|feed| feed.strong_count() == 0) {
			feeds.remove(&self.key);
			crate::util::shrink(&mut *feeds);
		}
	}
}

/// The latest change at each prefix, in the order they happened.
///
/// A retraction is kept only while a reader still holds the route it ends, so what this holds
/// is bounded by the routes announced now and those the readers have yet to let go of.
struct FeedLog {
	routes: Routes,
	entries: HashMap<Path, FeedEntry>,
	/// The prefix each change is at, by its number.
	changes: BTreeMap<u64, Path>,
	/// The number of the last change. The first is 1.
	last: u64,
	/// The origin closed, and `routes` is drained.
	ended: bool,
}

struct FeedEntry {
	/// The change that left the entry as it is, its key in [`FeedLog::changes`].
	change: u64,
	/// The change that started the stream of broadcasts it names; an update keeps it.
	run: u64,
	/// How the route left, or `None` while it is announced.
	gone: Option<RouteKind>,
	/// The route as last announced.
	route: RouteInfo,
	/// The readers holding a route at the prefix.
	readers: usize,
}

impl FeedLog {
	fn new(routes: Routes) -> Self {
		Self {
			routes,
			entries: HashMap::new(),
			changes: BTreeMap::new(),
			last: 0,
			ended: false,
		}
	}

	/// Take every change that is due.
	fn fill(&mut self) {
		while let Some(event) = self.routes.try_next() {
			self.apply(event);
		}
	}

	/// Take every change that is due, waking `waiter` for the next. Every reader parks here, so
	/// whichever takes a change, the rest are woken to read it from the log.
	fn poll_fill(&mut self, waiter: &kio::Waiter) {
		while !self.ended {
			match self.routes.poll_next(waiter) {
				Poll::Ready(Some(event)) => self.apply(event),
				Poll::Ready(None) => self.ended = true,
				Poll::Pending => return,
			}
		}
	}

	fn apply(&mut self, event: RouteEvent) {
		let RouteEvent {
			kind,
			announce: Announce { prefix, mut route },
		} = event;
		self.last += 1;
		let change = self.last;
		let gone = matches!(kind, RouteKind::End | RouteKind::Offline).then_some(kind);
		if gone.is_some() {
			// A route no longer announced must not keep a credential presented.
			route.auth = None;
		}
		match self.entries.entry(prefix.clone()) {
			std::collections::hash_map::Entry::Vacant(entry) => {
				// No reader was shown a route here, so its end is no news.
				if gone.is_some() {
					return;
				}
				entry.insert(FeedEntry {
					change,
					run: change,
					gone,
					route,
					readers: 0,
				});
			}
			std::collections::hash_map::Entry::Occupied(mut entry) => {
				self.changes.remove(&entry.get().change);
				if gone.is_some() && entry.get().readers == 0 {
					entry.remove();
					crate::util::shrink(&mut self.entries);
					return;
				}
				let entry = entry.get_mut();
				entry.change = change;
				if matches!(kind, RouteKind::Start | RouteKind::Restart) {
					entry.run = change;
				}
				entry.gone = gone;
				entry.route = route;
			}
		}
		self.changes.insert(change, prefix);
	}

	/// A reader let go of the route at `prefix`.
	fn release(&mut self, prefix: &Path) {
		let entry = self.entries.get_mut(prefix).expect("a held route has an entry");
		entry.readers -= 1;
		if entry.readers == 0 && entry.gone.is_some() {
			self.changes.remove(&entry.change);
			self.entries.remove(prefix);
			crate::util::shrink(&mut self.entries);
		}
	}

	/// The first change after `at`.
	fn after(&self, at: u64) -> btree_map::Range<'_, u64, Path> {
		self.changes.range((Bound::Excluded(at), Bound::Unbounded))
	}
}

/// One stream's place in the changes to a prefix its session watches, made by [`Feeds::open`].
///
/// Yields what [`Routes`] does, coalesced to the latest state of each prefix, at its own pace.
pub(crate) struct Feed {
	shared: Arc<SharedFeed>,
	root: Path,
	stats: stats::Session,
	/// The last change looked at.
	at: u64,
	/// The routes handed out and not retracted since.
	held: HashMap<Path, HeldRoute>,
}

struct HeldRoute {
	/// The change last handed out, or `None` to hand the route out afresh.
	seen: Option<u64>,
	run: u64,
	_announced: stats::Announce,
}

impl Feed {
	/// A feed no other stream shares.
	#[cfg(test)]
	pub fn alone(origin: &Consumer) -> Self {
		let key = FeedKey {
			prefix: Path::empty(),
			exclude: Hop::UNKNOWN,
			hidden: false,
		};
		Feeds::default().open(key, origin)
	}

	/// The next change, or `None` once the origin closed.
	pub fn poll_next(&mut self, waiter: &kio::Waiter) -> Poll<Option<RouteEvent>> {
		let shared = self.shared.clone();
		let mut log = shared.log.lock().unwrap();
		if let Some(event) = self.take(&mut log) {
			return Poll::Ready(Some(event));
		}
		log.poll_fill(waiter);
		match self.take(&mut log) {
			Some(event) => Poll::Ready(Some(event)),
			None if log.ended => Poll::Ready(None),
			None => Poll::Pending,
		}
	}

	/// The next change if there is one now.
	pub fn try_next(&mut self) -> Option<RouteEvent> {
		let shared = self.shared.clone();
		let mut log = shared.log.lock().unwrap();
		log.fill();
		self.take(&mut log)
	}

	/// At most how many changes [`Self::try_next`] would return now.
	pub fn pending_len(&self) -> usize {
		let mut log = self.shared.log.lock().unwrap();
		log.fill();
		log.after(self.at).count()
	}

	/// Hand out again, as if never seen, every route but those the stream `kept`: the ones it
	/// withheld, which it may now send.
	pub fn replay<'a>(&mut self, kept: impl IntoIterator<Item = &'a Path>) {
		let kept: HashSet<_> = kept.into_iter().collect();
		for (prefix, held) in &mut self.held {
			if !kept.contains(prefix) {
				held.seen = None;
			}
		}
		self.at = 0;
	}

	fn take(&mut self, log: &mut FeedLog) -> Option<RouteEvent> {
		loop {
			let (&change, prefix) = log.after(self.at).next()?;
			let prefix = prefix.clone();
			self.at = change;
			let entry = log.entries.get_mut(&prefix).expect("a change has an entry");
			let kind = match (entry.gone, self.held.get_mut(&prefix)) {
				(Some(_), None) => continue,
				(Some(gone), Some(_)) => gone,
				(None, Some(held)) => {
					let kind = match held.seen {
						Some(seen) if seen == change => continue,
						Some(_) if held.run == entry.run => RouteKind::Update,
						Some(_) => RouteKind::Restart,
						None => RouteKind::Start,
					};
					held.seen = Some(change);
					held.run = entry.run;
					kind
				}
				(None, None) => {
					entry.readers += 1;
					let held = HeldRoute {
						seen: Some(change),
						run: entry.run,
						_announced: self.stats.egress(self.root.rejoin(&prefix)).announce(),
					};
					self.held.insert(prefix.clone(), held);
					RouteKind::Start
				}
			};
			let route = entry.route.clone();
			if entry.gone.is_some() {
				self.held.remove(&prefix);
				crate::util::shrink(&mut self.held);
				log.release(&prefix);
			}
			return Some(RouteEvent {
				kind,
				announce: Announce { prefix, route },
			});
		}
	}
}

impl Drop for Feed {
	fn drop(&mut self) {
		let mut log = self.shared.log.lock().unwrap();
		for prefix in self.held.keys() {
			log.release(prefix);
		}
	}
}

#[cfg(test)]
#[path = "feed_test.rs"]
mod test;
