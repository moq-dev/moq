//! Bench hooks into a track's private state: drop sets, objects, edges, and copies.

use super::*;

/// A track holding a fragmented drop set, read by wire cursors, for the drop-set bench.
pub struct DropSet {
	_broadcast: broadcast::Producer,
	track: track::Producer,
	readers: Vec<track::Subscriber>,
	shape: (usize, u64, u64, u64),
	/// Runs added since the track was built, and since the readers subscribed.
	added: u64,
	fresh: u64,
	next: u64,
	waiter: kio::Waiter,
}

impl DropSet {
	/// `runs` disjoint dropped runs of `span` keys each, read by `readers` wire cursors
	/// whose ranges hold the newest `reported` of them, each already reported.
	pub fn new(readers: usize, runs: u64, reported: u64, span: u64) -> Self {
		let broadcast = broadcast::Producer::new(broadcast::Info::default());
		let track = broadcast.create_track("drops", track::Info::default()).unwrap();
		// One run short: subscribing adds it.
		let built = runs.saturating_sub(1);
		for run in 0..built {
			track.drop_groups(run * (span + 1)..run * (span + 1) + span);
		}
		let mut set = Self {
			_broadcast: broadcast,
			track,
			readers: Vec::new(),
			shape: (readers, runs, reported, span),
			added: 0,
			fresh: 0,
			next: built * (span + 1),
			waiter: kio::Waiter::noop(),
		};
		set.subscribe();
		set.added = 0;
		set
	}

	/// Replace every reader with one holding the newest `reported` runs, each reported.
	///
	/// The newest run is dropped after they subscribe, so the first drop a caller times
	/// does not carry the one-off cost of a fresh track or cursor.
	fn subscribe(&mut self) {
		let (readers, _, reported, span) = self.shape;
		self.readers.clear();
		let from = self.next.saturating_sub(reported.saturating_sub(1) * (span + 1));
		for _ in 0..readers {
			let mut reader = self.track.subscribe(None).with_range(from..);
			while reader.poll_drop(&self.waiter).is_ready() {}
			self.readers.push(reader);
		}
		self.drop_one();
		self.fresh = 0;
	}

	/// Restore the counts `new` was given before either grows by more than a sixteenth:
	/// rebuild the track once its runs have, otherwise resubscribe once the readers' have.
	pub fn hold(&mut self) {
		let (readers, runs, reported, span) = self.shape;
		if self.added >= (runs / 16).max(1) {
			*self = Self::new(readers, runs, reported, span);
		} else if self.fresh >= (reported / 16).max(1) {
			self.subscribe();
		}
	}

	/// Drop one more run above the rest, and have every reader report it.
	pub fn drop_one(&mut self) {
		let span = self.shape.3;
		let start = self.next;
		self.next += span + 1;
		self.track.drop_groups(start..start + span);
		for reader in &mut self.readers {
			assert!(reader.poll_drop(&self.waiter).is_ready(), "the new run is owed");
			assert!(reader.poll_drop(&self.waiter).is_pending(), "nothing else is");
		}
		self.added += 1;
		self.fresh += 1;
	}
}

/// Build a cached group with optional private object fields for model benchmarks.
pub fn object_group(frames: usize, properties: bool) -> (broadcast::Producer, track::Producer, group::Finished) {
	let broadcast = broadcast::Producer::new(broadcast::Info::default());
	// Object properties come from a moq-transport publisher, whose draft serialized them.
	let info = track::Info {
		properties: properties.then(|| {
			std::sync::Arc::new(crate::model::object::TrackProperties {
				version: ietf::Version::Draft22,
				values: Vec::new(),
			})
		}),
		..Default::default()
	};
	let track = broadcast.received_track("objects", info).unwrap();
	let mut group = track.append_next().unwrap();
	let payload = Bytes::from_static(&[0; 64]);
	for id in 0..frames {
		let fields = properties.then(|| {
			std::sync::Arc::new(crate::model::object::Fields {
				id: id as u64,
				properties: crate::model::object::Properties {
					block: crate::ietf::object::block(
						&[crate::model::object::Property {
							id: 0x80,
							value: crate::model::object::Value::Int(96_000),
						}],
						ietf::Version::Draft22,
					)
					.unwrap(),
				},
			})
		});
		let header = frame::Header {
			info: frame::Info {
				size: payload.len() as u64,
				timestamp: crate::Timestamp::unscaled(group.start),
			},
			fields,
			inflated: None,
		};
		let mut frame = group.create_object(header).unwrap();
		frame.write(payload.clone()).unwrap();
		group = frame.finish().unwrap();
	}
	(broadcast, track, group.finish().unwrap())
}

/// The moq-timestamp Object ID of a timed group's last frame, which a moq-transport join
/// reports as its Largest Object.
pub fn last_timed_id(group: &group::Consumer) -> Option<u64> {
	group.last_object_edge().map(|object| object.id)
}

/// A private frame batch for the model's batch read and write benchmarks.
#[derive(Default)]
pub struct FrameBatch<const N: usize>(frame::Buffer<N>);

impl<const N: usize> FrameBatch<N> {
	/// An empty batch for the private frame benchmark.
	pub fn new() -> Self {
		Self(frame::Buffer::new())
	}
	/// Queue a whole frame for the batch write benchmark.
	pub fn push(&mut self, frame: frame::Frame) -> Result<(), frame::Frame> {
		self.0.push(frame)
	}
	/// Write the queued frames through the private batch writer.
	pub fn write(&mut self, group: &mut group::Producer) -> crate::Result<()> {
		group.write_frames(&mut self.0)
	}
	/// Read through the private whole-frame batch reader.
	pub async fn read(&mut self, group: &mut group::Consumer) -> crate::Result<&mut [frame::Frame]> {
		group.read_frames(&mut self.0).await
	}
}

/// The relay's private object batch, including metadata, for delivery benchmarks.
#[derive(Default)]
pub struct ObjectBatch<const N: usize>(arrayvec::ArrayVec<frame::Object, N>);

impl<const N: usize> ObjectBatch<N> {
	/// An empty relay object batch.
	pub fn new() -> Self {
		Self(arrayvec::ArrayVec::new())
	}
	/// Fill the batch exactly as relay egress does, preserving all object fields.
	pub fn poll_read(
		&mut self,
		waiter: &kio::Waiter,
		group: &mut group::Consumer,
	) -> std::task::Poll<crate::Result<usize>> {
		group.poll_read_objects(waiter, &mut self.0)
	}
	/// Visit every object without discarding its relay metadata.
	pub fn inspect(&self) {
		for object in &self.0 {
			std::hint::black_box(object);
		}
	}
}

/// Private canonical-owner fixture for size and final-storage cleanup benchmarks.
pub struct CanonicalStorage(crate::model::group::StorageBench);

impl CanonicalStorage {
	/// Heap and bill for an attached, indexed group, excluding sibling vector capacity.
	#[cfg(feature = "_fuzz")]
	pub fn group_heap(live: fn() -> usize) -> (usize, u64) {
		crate::model::group::StorageBench::group_heap(live)
	}

	/// A group of `frames` 64-byte frames, each held by `views` extra owners.
	pub fn new(frames: usize, views: usize) -> Self {
		Self(crate::model::group::StorageBench::new(frames, views))
	}

	/// A group of `frames` 64-byte frames, each streamed in two chunks.
	pub fn chunked(frames: usize) -> Self {
		Self(crate::model::group::StorageBench::chunked(frames))
	}

	/// The group's stored bytes.
	pub fn size(&self) -> u64 {
		self.0.size()
	}
}

/// A session at its live-edge budget whose every write reclaims, for the edges bench.
pub struct LiveEdges(crate::model::track::EdgesBench);

impl LiveEdges {
	/// `quiet` edges holding a `frame`-byte frame nobody read, and one written edge.
	pub fn new(quiet: usize, frame: usize) -> Self {
		Self(crate::model::track::EdgesBench::new(quiet, frame))
	}

	/// Write a `frame`-byte frame to the written edge and read it.
	pub fn write(&mut self) {
		self.0.write()
	}
}

/// A ranked read draining a backlog stale for its live join, for the publisher bench.
pub struct RankedDrain(crate::model::track::RankedBench);

impl RankedDrain {
	/// A backlog of `backlog` groups, all but the newest two stale for the live join.
	pub fn new(backlog: u64) -> Self {
		Self(crate::model::track::RankedBench::new(backlog))
	}

	/// One group ready among `count` ranges at two priorities.
	pub fn ranges(count: u64) -> Self {
		Self(crate::model::track::RankedBench::ranges(count, false))
	}

	/// Only the lower priority has groups, in every gap of the higher priority.
	pub fn gaps(count: u64) -> Self {
		Self(crate::model::track::RankedBench::ranges(count, true))
	}

	/// A descending backlog after adding empty ranges above it.
	pub fn edited(count: u64) -> Self {
		Self(crate::model::track::RankedBench::edited(count))
	}

	/// Hand out every stale group by rank.
	pub fn drain(&mut self) {
		self.0.drain()
	}
}

/// Fetches parked on groups a subscription still feeds, for the track bench.
pub struct MissProbe(crate::model::track::MissBench);

impl MissProbe {
	/// `readers` fetches, each awaiting groups that `runs` skipped keys split apart.
	pub fn skipped(readers: usize, runs: u64) -> Self {
		Self::new(readers, runs, MissRuns::Skipped)
	}

	/// [`Self::skipped`], split by keys the feed dropped for itself alone.
	pub fn dropped(readers: usize, runs: u64) -> Self {
		Self::new(readers, runs, MissRuns::Dropped)
	}

	/// [`Self::skipped`], split by keys the feed's ranges leave out.
	pub fn unfed(readers: usize, runs: u64) -> Self {
		Self::new(readers, runs, MissRuns::Unfed)
	}

	fn new(readers: usize, runs: u64, kind: MissRuns) -> Self {
		Self(crate::model::track::MissBench::new(readers, runs, kind))
	}

	/// Run every reader's miss probe with nothing changed since its last.
	pub fn probe(&mut self) {
		self.0.probe()
	}

	/// Skip one more awaited group, and have every reader's miss probe take it in.
	pub fn skip(&mut self) {
		self.0.skip()
	}

	/// Restore the runs `new` was given once skips grow them by a sixteenth.
	pub fn hold(&mut self) {
		self.0.hold()
	}
}

/// A track whose live join judges a run of empty groups, for the track bench.
pub struct EmptyJoin(crate::model::track::JoinBench);

impl EmptyJoin {
	/// `empty` empty groups beneath a stamped edge whose span outruns the join's budget.
	pub fn new(empty: u64) -> Self {
		Self(crate::model::track::JoinBench::new(empty))
	}

	/// Read from the first empty group, newest first.
	pub fn reader(&self) -> track::Subscriber {
		self.0.reader()
	}

	/// Place a live join at the oldest group, returning where it starts.
	pub fn join(&self) -> u64 {
		self.0.join()
	}
}

/// A front with standbys on, for the standby bench.
pub struct Standbys(crate::model::StandbyBench);

impl Standbys {
	/// `tracks` read tracks, each watching one of `alternates` alternate routes.
	pub fn new(tracks: usize, alternates: usize) -> Self {
		Self(crate::model::StandbyBench::new(tracks, alternates))
	}

	/// A reader arriving on one more track and leaving it.
	pub fn churn(&mut self) {
		self.0.churn()
	}
}

/// A judge's path stacked with other identities, for the rivals bench.
pub struct Rivals(crate::model::RivalBench);

impl Rivals {
	/// The judged identity winning a path with `identities` others announced behind it.
	pub fn new(identities: usize) -> Self {
		Self(crate::model::RivalBench::new(identities))
	}

	/// One more identity announcing at the path and leaving it, the judge looking again after each.
	pub fn churn(&mut self) {
		self.0.churn()
	}

	/// A pass beginning, walking the path's ranking once for its members.
	pub fn pass(&self) -> usize {
		self.0.pass()
	}
}

/// An origin holding a verdict at each of many paths, for the rivals bench.
pub struct Verdicts(crate::model::VerdictBench);

impl Verdicts {
	/// `verdicts` paths, each with a silent identity demoted for a live one.
	pub fn new(verdicts: usize) -> Self {
		Self(crate::model::VerdictBench::new(verdicts))
	}

	/// A route announcing at a path no verdict holds at, and leaving it.
	pub fn churn(&mut self) {
		self.0.churn()
	}
}
