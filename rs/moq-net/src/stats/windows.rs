//! Bounded history independent of traffic row retirement.

use std::{
	collections::{HashMap, HashSet, VecDeque},
	sync::{Arc, Weak},
};

use kio::{Lock, clock::Wall};

use super::{Config, Instant, Path, Registry, Tier, TrackKey};
use crate::{Identity, util::SendCell};

impl Config {
	/// Observe the union of accepted egress readers on these tiers, independently of
	/// [`Self::track_activity`]. A reader keeps its opening tier across session retags.
	///
	/// A full registry retains up to `limit` distinct live (path, track) pairs and the
	/// last `limit` completed windows across the node. Zero or no tiers disables it.
	/// Read via [`Registry::activity_windows`]. Neither collection nor reads add demand.
	pub fn with_activity_windows(mut self, tiers: impl IntoIterator<Item = Tier>, limit: usize) -> Self {
		let tiers: HashSet<_> = tiers.into_iter().collect();
		self.windows = (limit > 0 && !tiers.is_empty()).then(|| Arc::new(Selection { tiers, limit }));
		self
	}
}

impl Registry {
	/// Observe selected tiers without draining [`Self::report`]. Only full registries
	/// configured with [`Config::with_activity_windows`] have this handle.
	pub fn activity_windows(&self) -> Option<ActivityWindows> {
		Some(ActivityWindows(Arc::downgrade(self.full()?.windows.as_ref()?)))
	}
}

/// A passive view of one registry. Readers share history without consuming it.
#[derive(Clone)]
pub struct ActivityWindows(Weak<Source>);

/// Selected activity on one node, sampled under one lock.
///
/// To combine nodes, map each endpoint `t` to `wall.checked_sub(at - t)` and union
/// overlapping intervals by path and name. This assumes synchronized node clocks.
/// Count absence as idle only inside every contributing node's known coverage.
/// Replace a node's history when its source changes.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ActivitySnapshot {
	/// Fresh for every registry, including one built from the same config.
	pub source: Identity,
	/// Monotonic sample time on this source.
	pub at: Instant,
	/// Wall time corresponding to [`Self::at`].
	pub wall: Wall,
	/// Start of complete coverage through [`Self::at`]. Eviction advances this past
	/// lost history. While any reader omitted at capacity remains live, this is `None`.
	pub since: Option<Instant>,
	/// Known active intervals, unordered. Positive observations can predate complete coverage.
	pub windows: Vec<ActivityWindow>,
}

/// One uninterrupted interval with at least one selected reader.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ActivityWindow {
	/// Absolute broadcast path.
	pub path: Path,
	/// Track within the broadcast.
	pub name: Arc<str>,
	/// First reader joined.
	pub start: Instant,
	/// Last reader left, exclusive. `None` means still active at [`ActivitySnapshot::at`].
	pub end: Option<Instant>,
}

impl ActivityWindows {
	/// Read retained windows, or `None` once the source has gone away.
	pub fn snapshot(&self) -> Option<ActivitySnapshot> {
		let source = self.0.upgrade()?;
		let state = source.state.lock();
		let at = Instant::now();
		let wall = Wall::now();
		let live = state.live.iter().map(|(key, live)| ActivityWindow {
			path: key.path.clone(),
			name: key.name.clone(),
			start: live.start,
			end: None,
		});
		Some(ActivitySnapshot {
			source: source.id.clone(),
			at,
			wall,
			since: (state.omitted == 0).then_some(state.since),
			windows: state.closed.iter().cloned().chain(live).collect(),
		})
	}
}

#[derive(Debug)]
pub(super) struct Selection {
	tiers: HashSet<Tier>,
	limit: usize,
}

pub(super) struct Source {
	id: Identity,
	selection: Arc<Selection>,
	state: Lock<State>,
}

struct State {
	limit: usize,
	since: Instant,
	live: HashMap<TrackKey, Live>,
	closed: VecDeque<ActivityWindow>,
	omitted: usize,
}

struct Live {
	start: Instant,
	readers: usize,
}

impl Source {
	pub(super) fn new(selection: &Arc<Selection>) -> Arc<Self> {
		Arc::new(Self {
			id: Identity::random(),
			selection: selection.clone(),
			state: Lock::new(State {
				limit: selection.limit,
				since: Instant::now(),
				live: HashMap::new(),
				closed: VecDeque::new(),
				omitted: 0,
			}),
		})
	}

	pub(super) fn recorder(&self, path: &Path, tier: &Tier) -> Option<SendCell<Recorder>> {
		self.selection.tiers.contains(tier).then(|| {
			SendCell::new(Recorder {
				state: self.state.clone(),
				path: path.clone(),
			})
		})
	}
}

pub(super) struct Recorder {
	state: Lock<State>,
	path: Path,
}

// A later reader of an omitted name may get a slot before this reader leaves.
pub(super) enum Admission {
	Tracked,
	Omitted,
}

impl Recorder {
	pub(super) fn open(&self, name: &Arc<str>) -> Admission {
		let mut state = self.state.lock();
		let key = TrackKey {
			path: self.path.clone(),
			name: name.clone(),
		};
		if let Some(live) = state.live.get_mut(&key) {
			live.readers += 1;
		} else if state.live.len() < state.limit {
			state.live.insert(
				key,
				Live {
					start: Instant::now(),
					readers: 1,
				},
			);
		} else {
			state.omitted += 1;
			return Admission::Omitted;
		}
		Admission::Tracked
	}

	pub(super) fn close(&self, name: &Arc<str>, admission: Admission) {
		let mut state = self.state.lock();
		if let Admission::Omitted = admission {
			state.omitted -= 1;
			if state.omitted == 0 {
				state.since = Instant::now();
			}
			return;
		}

		let key = TrackKey {
			path: self.path.clone(),
			name: name.clone(),
		};
		let live = state.live.get_mut(&key).expect("open window");
		live.readers -= 1;
		if live.readers > 0 {
			return;
		}
		let start = live.start;
		state.live.remove(&key);
		let end = Instant::now();
		if state.closed.len() == state.limit {
			let oldest = state.closed.pop_front().expect("nonzero limit");
			state.since = state.since.max(oldest.end.expect("completed window"));
		}
		state.closed.push_back(ActivityWindow {
			path: key.path,
			name: key.name,
			start,
			end: Some(end),
		});
	}
}
