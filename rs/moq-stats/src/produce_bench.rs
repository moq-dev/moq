//! Test support for the producer bench, enabled by the `bench` feature.

use std::time::Duration;

use kio::clock::Instant;
use moq_net::{Path, origin, stats::Registry, track};

use super::{Drain, Task};

/// Bucket-track frame sizes from one tick, in bytes.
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
	now: Instant,
}

impl Driver {
	/// Publish the node-wide registry on `origin`.
	pub fn new(registry: Registry, origin: origin::Producer) -> Self {
		let task = Task {
			registry,
			origin,
			prefix: Path::from_static(".stats"),
			node: None,
			linger: Duration::from_secs(300),
			interval: Duration::from_secs(1),
			observer: None,
		};
		Self {
			drain: Drain::new(task),
			now: kio::clock::now(),
		}
	}

	/// Hold a broadcast prefix track as a reader would.
	pub fn hold_prefix(&mut self, path: &str) -> track::Subscriber {
		let tick = self.drain.tick;
		let stamp = self.drain.stamp(self.now);
		let node = self.drain.node.as_mut().expect("node announced");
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

	/// Drain the registry and encode every track once, one interval after the last tick.
	pub fn tick(&mut self) -> FrameBytes {
		self.now = self.now.saturating_add(self.drain.task.interval);
		self.drain.collect_at(self.now, false);
		self.drain.publish(self.now);
		self.drain.bucket_frame_bytes()
	}
}
