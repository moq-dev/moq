//! Test support for the producer bench, enabled by the `bench` feature: one producer tick,
//! without the publish interval, over a registry the bench filled itself.

use std::time::Duration;

use kio::clock::Instant;
use moq_net::{Path, origin, stats::Registry, track};

use super::{Drain, Task};

/// Bucket-track frame sizes from one tick, in bytes.
///
/// `held` is the largest snapshot any bucket's track is still holding (idle
/// paths included). `wrote` is the largest frame this tick wrote, a snapshot
/// or a merge-patch delta, or zero when every bucket was unchanged. Each is a
/// max across buckets, so a single frame can be compared with the cache cap.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameBytes {
	/// Largest bucket snapshot still held.
	pub held: usize,
	/// Largest bucket frame written this tick.
	pub wrote: usize,
}

/// A stats publisher, driven one drain at a time.
pub struct Driver {
	drain: Drain,
	/// The last drain's instant. Each tick is one interval later, so it may open a group.
	now: Instant,
}

impl Driver {
	/// Publish the levels `registry` holds on `origin`, with one bucket track per `depth`
	/// leading path segments, the way [`crate::Producer::new`] does.
	pub fn new(registry: Registry, origin: origin::Producer, depth: usize) -> Self {
		let task = Task {
			_whole: registry.level(Path::empty()),
			registry,
			origin,
			prefix: Path::from_static(".stats"),
			node: None,
			depth,
			linger: Duration::from_secs(300),
			interval: Duration::from_secs(1),
			observer: None,
		};
		Self {
			drain: Drain::new(task),
			now: kio::clock::now(),
		}
	}

	/// Read every view's totals and buckets but the whole node's, so every tick encodes them.
	/// Keep the returned subscribers: a view nobody reads encodes nothing.
	pub fn hold_views(&mut self) -> Vec<track::Subscriber> {
		let stamp = self.drain.stamp(self.now);
		let mut held = Vec::new();
		for node in self.drain.views.values_mut().filter_map(|view| view.node.as_mut()) {
			node.adopt_totals(None, stamp);
			let totals = node.totals.output.as_ref().unwrap();
			held.push(totals.snapshot.track.as_ref().unwrap().subscribe(None));
			let buckets: Vec<String> = node.buckets.keys().cloned().collect();
			for bucket in buckets {
				node.adopt_bucket(&bucket, None, stamp);
				let snapshot = node.buckets[&bucket].snapshot.as_ref().unwrap();
				held.push(snapshot.track.as_ref().unwrap().subscribe(None));
			}
		}
		held
	}

	/// Drain the registry and encode every track once, one interval after the last tick.
	pub fn tick(&mut self) -> FrameBytes {
		self.now = self.now.saturating_add(self.drain.task.interval);
		self.drain.collect();
		self.drain.publish(self.now);
		self.drain.bucket_frame_bytes()
	}

	/// Hold `label`'s presence track of the whole node as a reader would, so every tick updates
	/// it. Tick once first, with the empty level held. Keep the returned subscriber: dropping it
	/// lets a tick reclaim the track.
	pub fn hold_presence(&mut self, label: &str) -> track::Subscriber {
		let stamp = self.drain.stamp(self.now);
		let node = self.drain.top.as_mut().expect("the empty level is held");
		let node = node.node.as_mut().expect("announced");
		let label = Path::new(label).expect("label fits");
		node.adopt_presence(&self.drain.report, label.clone(), None, stamp);
		node.presence[&label]
			.output
			.snapshot
			.track
			.as_ref()
			.unwrap()
			.subscribe(None)
	}

	/// Hold broadcast prefix `path`'s track as a reader would; see
	/// [`Self::hold_presence`].
	pub fn hold_prefix(&mut self, path: &str) -> track::Subscriber {
		let tick = self.drain.tick;
		let stamp = self.drain.stamp(self.now);
		let node = self.drain.top.as_mut().expect("the empty level is held");
		let node = node.node.as_mut().expect("announced");
		node.adopt_prefix(
			&self.drain.report,
			Path::new(path).expect("path fits"),
			None,
			tick,
			stamp,
		);
		node.prefixes[path]
			.output
			.snapshot
			.track
			.as_ref()
			.unwrap()
			.subscribe(None)
	}
}
