//! The catalog history shared by live joins on one broadcast.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, ready};

use moq_mux::catalog;

use super::super::{
	driver::Owner,
	limit,
	renditions::{Fanout, Key},
	timestamp,
};
use super::Rendition;

/// The most updates holding another config one search reads.
const MAX_CHANGES: usize = 1 << 16;

/// How much of the window a rendition joins its config decodes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reached {
	Whole,
	/// Only groups starting at or after this time, in nanoseconds.
	From(u128),
	Unknown,
}

/// Only the live catalog changes membership. History snapshots can omit a rendition or
/// refer to a different track without saying anything about its current track.
#[derive(Default)]
pub(in crate::export) struct Since(Mutex<Summary>);

#[derive(Default)]
struct Summary {
	newest: Option<u128>,
	entries: BTreeMap<Key, Entry>,
	/// Keys removed from the latest listing, so a later appearance is scanned for a relist.
	evicted: BTreeSet<Key>,
	/// Once this bound is exceeded, an unknown key is conservatively scanned as a possible relist.
	evicted_overflow: bool,
	/// A single completion notification for all the watchers, including late joiners.
	reading: Option<(Owner, kio::Consumer<()>)>,
}

/// The weak identity supplies the normalized config without copying it or holding up retirement.
struct Entry {
	rendition: Weak<Rendition>,
	status: Status,
	relist: Option<u128>,
}

enum Status {
	Waiting(Option<Search>),
	Scanning(Search),
	Ready { at: u128, reached: Reached, search: Search },
}

#[derive(Clone, Default)]
struct Search {
	/// Each rendition uses the snapshot in force at its own start.
	start: u128,
	/// Whether the last relevant update carries a different config.
	other: Option<bool>,
	changes: usize,
	switched: Option<u128>,
	seen: bool,
	saw_omission: bool,
	demanded: bool,
	last: Option<u128>,
}

impl Search {
	fn update(&mut self, at: u128, other: Option<bool>) {
		if self.last.is_some_and(|last| at <= last) {
			return;
		}
		// History includes the snapshot in force at the start. A shorter window replaces
		// everything before its own such snapshot, even if that snapshot omits this key.
		if at <= self.start {
			let demanded = self.demanded;
			*self = Self {
				start: self.start,
				demanded,
				..Self::default()
			};
		}
		self.last = Some(at);
		let Some(other) = other else {
			self.saw_omission = true;
			return;
		};
		self.seen = true;
		if other {
			self.changes += 1;
		} else if self.other == Some(true) {
			self.switched = Some(at);
		}
		self.other = Some(other);
	}

	fn result(&self) -> Reached {
		if !self.seen {
			return if self.saw_omission {
				Reached::Unknown
			} else {
				Reached::Whole
			};
		}
		if self.changes > MAX_CHANGES || self.other != Some(false) {
			return Reached::Unknown;
		}
		self.switched.map_or(Reached::Whole, Reached::From)
	}
}

impl Since {
	/// Reconcile after the watcher installs the latest identities. A new name after the
	/// first listing may be returning after eviction. Start it at this listing without
	/// keeping tombstones for every name the publisher ever used.
	pub(in crate::export) fn sync(&self, current: &BTreeMap<Key, Arc<Rendition>>, at: Option<u128>) {
		let mut summary = self.0.lock().unwrap();
		let Some(at) = at else {
			*summary = Summary::default();
			return;
		};
		summary.newest = Some(at);
		let removed: Vec<_> = summary
			.entries
			.keys()
			.filter(|key| !current.contains_key(*key))
			.cloned()
			.collect();
		for key in removed {
			summary.entries.remove(&key);
			summary.evicted.insert(key);
		}
		while summary.evicted.len() > limit::RENDITIONS {
			summary.evicted.pop_first();
			summary.evicted_overflow = true;
		}
		for (key, rendition) in current.iter().take(limit::RENDITIONS) {
			let relisted = summary.evicted.remove(key).then_some(at);
			let overflow = summary.evicted_overflow;
			let status = match summary.entries.get(key) {
				// Measurement changes leave the same identity and its search alone.
				Some(entry) if std::ptr::eq(entry.rendition.as_ptr(), rendition.as_ref()) => continue,
				// A replacement on the same track starts here. Another track can have
				// its own earlier switches, so include it in the next shared search.
				Some(entry) => match entry.rendition.upgrade() {
					Some(old) if rendition.continues(&old) && !rendition.matches(&old.config) => Status::Ready {
						at,
						reached: Reached::From(at),
						search: Search::default(),
					},
					_ => Status::Waiting(None),
				},
				None if relisted.is_some() => Status::Ready {
					at,
					reached: Reached::From(at),
					search: Search::default(),
				},
				None if summary.evicted_overflow => Status::Ready {
					at,
					reached: Reached::Unknown,
					search: Search::default(),
				},
				None => Status::Waiting(None),
			};
			if let Some(entry) = summary.entries.get_mut(key) {
				entry.rendition = Arc::downgrade(rendition);
				entry.status = status;
				entry.relist = relisted.or(entry.relist).or_else(|| overflow.then_some(at));
			} else {
				summary.entries.insert(
					key.clone(),
					Entry {
						rendition: Arc::downgrade(rendition),
						status,
						relist: relisted.or_else(|| overflow.then_some(at)),
					},
				);
			}
		}
		debug_assert!(summary.entries.len() <= limit::RENDITIONS);
		if !summary
			.entries
			.values()
			.any(|entry| matches!(entry.status, Status::Scanning(_)))
		{
			summary.reading = None;
		}
	}

	/// Start work only on demand from a timed media track. The driver can finish it
	/// after the catalog watcher exits, e.g. for a recording or a deferred include.
	pub(super) fn poll(&self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Reached> {
		let mut summary = self.0.lock().unwrap();
		let (Some(format), Some(newest)) = (rendition.fanout.format.get(), summary.newest) else {
			return Poll::Ready(Reached::Whole);
		};
		let Some(entry) = summary
			.entries
			.get_mut(&rendition.key())
			.filter(|entry| std::ptr::eq(entry.rendition.as_ptr(), rendition))
		else {
			return Poll::Ready(Reached::Unknown);
		};
		if let Status::Ready { at, reached, .. } = entry.status
			&& at >= newest
		{
			// Unknown is conservative for this join, rather than a permanent cache
			// result that prevents a later demand from recovering the window.
			if reached == Reached::Unknown {
				entry.status = Status::Waiting(None);
			}
			return Poll::Ready(reached);
		}
		if let Status::Scanning(search) = &mut entry.status {
			search.demanded = true;
		}
		if summary.reading.is_none() {
			// Freeze the batch before starting the read. A later addition needing an
			// earlier boundary cannot use a partial scan. All such additions share
			// the next read, while settled siblings keep their results.
			let mut start = newest;
			for (key, entry) in summary.entries.iter_mut() {
				let status = std::mem::replace(&mut entry.status, Status::Waiting(None));
				let target = entry.rendition.upgrade();
				let (mut search, target) = match status {
					Status::Waiting(search) => (search.unwrap_or_default(), target),
					Status::Ready { at, search, .. } if at < newest => (search, target),
					Status::Scanning(search) => (search, None),
					other => {
						entry.status = other;
						continue;
					}
				};
				if search.last.is_none()
					&& let Some(target) = target
				{
					search.start = newest.saturating_sub(target.reach().as_nanos());
				}
				if let Some(last) = search.last {
					search.start = search.start.max(last.saturating_add(1));
				}
				search.demanded |= key == &rendition.key();
				start = start.min(search.start);
				entry.status = Status::Scanning(search);
			}
			#[cfg(feature = "_bench")]
			crate::bench::HISTORY_READS.with(|n| n.set(n.get() + 1));
			let broadcast = rendition.source.broadcast();
			let history = catalog::History::new(&broadcast, *format, Some(timestamp(start))..None);
			let done = kio::Producer::new(());
			let wait = done.consume();
			let owner = rendition.fanout.spawn(Scan {
				fanout: Arc::downgrade(&rendition.fanout),
				broadcast,
				history,
				newest,
				_done: done,
				budget: kio::coop::Budget::new(32),
			});
			summary.reading = Some((owner, wait));
		}
		let (_, wait) = summary.reading.as_ref().expect("started above");
		// If the driver dropped without publishing a result, the join is unproven.
		if wait.poll_closed(waiter).is_pending() {
			Poll::Pending
		} else {
			let Some(entry) = summary.entries.get_mut(&rendition.key()) else {
				return Poll::Ready(Reached::Unknown);
			};
			match entry.status {
				Status::Ready { reached, .. } => {
					if reached == Reached::Unknown {
						entry.status = Status::Waiting(None);
					}
					Poll::Ready(reached)
				}
				_ => Poll::Ready(Reached::Unknown),
			}
		}
	}
}

struct Scan {
	fanout: Weak<Fanout>,
	broadcast: moq_net::broadcast::Consumer,
	history: catalog::History,
	newest: u128,
	_done: kio::Producer<()>,
	budget: kio::coop::Budget,
}

impl kio::Task for Scan {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let Some(fanout) = self.fanout.upgrade() else {
			return Poll::Ready(());
		};
		loop {
			ready!(self.budget.poll_yield(waiter));
			let next = ready!(self.history.poll_next(waiter));
			let mut summary = fanout.since.0.lock().unwrap();
			let failure = match next {
				Ok(Some(update)) => {
					#[cfg(feature = "_bench")]
					crate::bench::HISTORY_UPDATES.with(|n| n.set(n.get() + 1));
					let mut searching = false;
					for entry in summary.entries.values_mut() {
						let Status::Scanning(search) = &mut entry.status else {
							continue;
						};
						let Some(rendition) = entry.rendition.upgrade() else {
							continue;
						};
						let Ok(at) = update.at.as_nanos() else {
							search.changes = MAX_CHANGES + 1;
							continue;
						};
						let other = rendition
							.config_of(&update.value)
							.filter(|config| rendition.reads(config))
							.map(|config| !rendition.matches(&config));
						search.update(at, other);
						if search.changes <= MAX_CHANGES {
							searching = true;
						}
					}
					if searching {
						continue;
					}
					None
				}
				Ok(None) => None,
				// An ended broadcast refuses the catalog while the media already held still drains.
				Err(_) if self.broadcast.is_closed() => Some(Reached::Whole),
				Err(err) => {
					tracing::warn!(%err, "joining at the live edge without the catalog's history");
					Some(Reached::Unknown)
				}
			};
			for entry in summary.entries.values_mut() {
				if let Status::Scanning(search) = &entry.status {
					let mut search = search.clone();
					let demanded = search.demanded;
					search.demanded = false;
					let reached = search.result();
					entry.status = match failure {
						Some(reached) if demanded => Status::Ready {
							at: self.newest,
							reached,
							search,
						},
						Some(_) => Status::Waiting(None),
						None => Status::Ready {
							at: self.newest,
							reached: entry.relist.map_or(reached, |at| match reached {
								Reached::Whole => Reached::From(at),
								other => other,
							}),
							search,
						},
					};
				}
			}
			summary.reading = None;
			return Poll::Ready(());
		}
	}
}

#[cfg(test)]
mod test;
