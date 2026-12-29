//! Random recordings, written by the real producer across flushes, restarts and re-added tracks,
//! read back as the source described them: live, from history, by fetch and by time, and with
//! their oldest objects pruned.

use std::collections::{BTreeMap, HashSet};

use super::*;

/// What the source said about a key.
#[derive(Clone, Debug, PartialEq)]
enum Key {
	Group { frames: Vec<String>, end: Option<u64> },
	Skipped,
	Dropped,
}

/// What a reader was told, in order.
#[derive(Debug, Default)]
struct Replay {
	groups: Vec<(u64, Key)>,
	lost: HashSet<u64>,
	skipped: HashSet<u64>,
	end: Option<u64>,
}

struct Sim {
	random: u64,
	store: Store<Mock>,
	config: crate::producer::Config,
	version: u64,
	timed: bool,
	source: broadcast::Producer,
	/// `None` only while it is being re-added.
	track: Option<track::Producer>,
	recording: JoinHandle<Result<crate::producer::Summary>>,
	/// Every key the source described, and the first one it has not.
	keys: BTreeMap<u64, Key>,
	next: u64,
	/// Where the track was last re-added. Ending, it says it skipped what came before.
	added: u64,
}

impl Sim {
	fn new(seed: u64) -> Self {
		let store = Store::new(Mock::memory(), "rec");
		let mut random = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
		let version = 2 + step(&mut random, 2);
		let config = crate::producer::Config::default()
			.with_duration(Duration::from_millis(5 + step(&mut random, 50)))
			.with_flush(Duration::from_millis(20 + step(&mut random, 200)))
			.with_version(version);
		let timed = step(&mut random, 3) > 0;
		let source = broadcast::Info::new().produce();
		let track = Some(add(&source, timed));
		Self {
			random,
			recording: tokio::spawn(crate::Producer::new(store.clone(), source.consume(), config.clone()).run()),
			store,
			config,
			version,
			timed,
			source,
			track,
			keys: BTreeMap::new(),
			next: 0,
			added: 0,
		}
	}

	fn pick(&mut self, limit: u64) -> u64 {
		step(&mut self.random, limit)
	}

	fn chance(&mut self, percent: u64) -> bool {
		self.pick(100) < percent
	}

	async fn pause(&mut self, limit: u64) {
		let millis = self.pick(limit);
		sleep(Duration::from_millis(millis)).await;
	}

	/// Skip or drop the keys after the last group, as up to three runs.
	fn hole(&mut self) {
		for _ in 0..self.pick(4) {
			let keys = self.next..self.next + 1 + self.pick(5);
			self.next = keys.end;
			let key = if self.chance(50) {
				self.requests().skip_groups(keys.clone());
				Key::Skipped
			} else {
				self.requests().drop_groups(keys.clone()).unwrap();
				Key::Dropped
			};
			self.keys.extend(keys.map(|at| (at, key.clone())));
		}
	}

	fn frame(&self, at: u64, index: usize) -> (moq_net::frame::Frame, String) {
		let (timestamp, payload) = match self.timed {
			true => (Timestamp::from_millis(at).unwrap(), format!("{index}")),
			false => (Timestamp::unscaled(at), format!("{at}/{index}")),
		};
		let described = describe(&Frame {
			timestamp: self.timed.then_some(at),
			payload: payload.clone().into(),
		});
		(moq_net::frame::Frame::new(timestamp, payload), described)
	}

	/// Produce a group in pieces, which flushes and restarts may split between objects.
	async fn group(&mut self) {
		let start = self.next;
		let (first, described) = self.frame(start, 0);
		let mut group = self.requests().create_group(first).unwrap();
		let mut frames = vec![described];
		let mut last = start;
		for index in 1..=self.pick(5) as usize {
			self.pause(60).await;
			if self.chance(10) {
				self.restart();
			}
			if self.timed {
				last += self.pick(8);
			}
			let (frame, described) = self.frame(last, index);
			group.write_frame(frame).unwrap();
			frames.push(described);
		}
		let end = (self.timed && self.chance(50)).then(|| last + 1 + self.pick(8));
		let _group = match end {
			Some(end) => group.finish_at(end).unwrap(),
			None => group.finish().unwrap(),
		};
		self.next = end.unwrap_or(last + 1);
		// A track may only end past keys it answered for. A known end covers them already, so
		// readers need not be told.
		let inside = start + 1..self.next;
		self.requests().skip_groups(inside.clone());
		if end.is_none() {
			self.keys.extend(inside.map(|at| (at, Key::Skipped)));
		}
		self.keys.insert(start, Key::Group { frames, end });
	}

	/// Kill the producer wherever it is, and start another on the same prefix.
	fn restart(&mut self) {
		self.recording.abort();
		let producer = crate::Producer::new(self.store.clone(), self.source.consume(), self.config.clone());
		self.recording = tokio::spawn(producer.run());
	}

	/// End the track, then publish it again to continue where it stopped.
	async fn re_add(&mut self) {
		// What the recorder has not read of a dropped track is lost.
		sleep(Duration::from_secs(1)).await;
		drop(self.track.take().unwrap().finish().unwrap());
		sleep(Duration::from_secs(1)).await;
		self.track = Some(add(&self.source, self.timed));
		self.added = self.next;
	}

	/// End the broadcast past a last hole, and wait for the archive to be sealed.
	async fn finish(&mut self) {
		self.hole();
		// A producer that just restarted still has to subscribe.
		sleep(Duration::from_millis(10)).await;
		let mut track = self.track.take().unwrap();
		track.finish_at(Position::group(self.next)).unwrap();
		self.source.clone().close();
		let recording = timeout(Duration::from_secs(60), &mut self.recording).await;
		recording.expect("the recording ends").unwrap().unwrap();
	}

	fn requests(&self) -> track::Requests {
		self.track.as_ref().unwrap().requests()
	}

	/// Every group keyed at or past `from`.
	fn groups(&self, from: u64) -> Vec<(u64, Key)> {
		let groups = self.keys.range(from..);
		let groups = groups.filter(|(_, key)| matches!(key, Key::Group { .. }));
		groups.map(|(at, key)| (*at, key.clone())).collect()
	}

	/// Check a whole replay: every group from `from` on, and nothing in between but what the
	/// source said, where the archive's version records it.
	fn check(&self, replay: &Replay, from: u64, what: &str) {
		assert_eq!(replay.groups, self.groups(from), "{what}");
		assert_eq!(replay.end, Some(self.next), "{what}");
		// Pruning took what the objects said of the keys before the oldest group left.
		let first = match from {
			0 => 0,
			_ => replay.groups.first().map_or(self.next, |(at, _)| *at),
		};
		for (at, key) in self.keys.range(first..) {
			let told = (replay.skipped.contains(at), replay.lost.contains(at));
			let expected = match key {
				Key::Group { .. } => continue,
				// Version 2 records no holes, so either answer does.
				_ if self.version == 2 => (!told.1, told.1),
				Key::Dropped if *at < self.added => (!told.1, told.1),
				Key::Skipped => (true, false),
				Key::Dropped => (false, true),
			};
			assert_eq!(told, expected, "{what}: key {at} was {key:?}");
		}
	}

	/// The groups a read of the times from `from` to `to` delivers, out of `groups`: from the one
	/// playing at `from`, or else the oldest, up to the last one starting by `to`.
	fn range(groups: &[(u64, Key)], from: u64, to: u64) -> Vec<u64> {
		let playing = groups.iter().rposition(|(at, _)| *at <= from).map_or(0, |index| {
			let Key::Group { end, .. } = &groups[index].1 else {
				unreachable!()
			};
			index + usize::from(end.is_some_and(|end| end <= from))
		});
		let starts = groups[playing..].iter().map(|(at, _)| *at);
		starts.take_while(|at| *at <= to).collect()
	}

	/// Check time ranges against the groups from `first` on. Asked before anything else is read,
	/// they are looked up in the store rather than answered from the cache.
	async fn check_seeks(&mut self, broadcast: &broadcast::Producer, first: u64, what: &str) {
		let groups = self.groups(first);
		for _ in 0..4 {
			let start = self.pick(self.next + 2);
			let end = start + self.pick(40);
			assert_eq!(
				read_range(broadcast, "t", from(start).with_end(end)).await,
				Self::range(&groups, start, end),
				"{what}: {start}..={end} of {groups:?}"
			);
		}
	}

	/// Check a fetch of every key against the groups from `first` on.
	async fn check_fetches(&self, broadcast: &broadcast::Producer, first: u64, what: &str) {
		for at in 0..self.next + 2 {
			let fetched = fetch(broadcast, "t", at).await;
			match self.keys.get(&at) {
				// A pruned object took what it recorded of its holes with it.
				_ if at < first => assert!(fetched.is_err(), "{what}: {at}"),
				Some(Key::Group { frames, .. }) => assert_eq!(fetched.unwrap(), *frames, "{what}"),
				Some(Key::Skipped | Key::Dropped) if self.version == 2 => assert!(fetched.is_err(), "{what}: {at}"),
				Some(Key::Dropped) if at < self.added => assert!(fetched.is_err(), "{what}: {at}"),
				Some(Key::Skipped) => assert!(
					matches!(fetched, Err(moq_net::Error::Stream(moq_net::StreamError::Skip))),
					"{what}: {at}: {fetched:?}"
				),
				None if at < self.next => assert!(fetched.is_err(), "{what}: {at}"),
				key => assert!(
					matches!(fetched, Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
					"{what}: {at} {key:?}: {fetched:?}"
				),
			}
		}
	}

	/// Delete the oldest objects, as retention would, returning where the oldest group left starts.
	async fn prune(&mut self) -> u64 {
		let dir = layout::track_dir(self.store.prefix(), "t").unwrap();
		let objects = self.store.inner().list(Some(&dir));
		let mut objects: Vec<_> = objects
			.try_filter_map(|meta| async move {
				Ok(match layout::Name::parse(meta.location.filename().unwrap()).unwrap() {
					layout::Name::Object(start) => Some((start.group, start.frame, meta.location)),
					_ => None,
				})
			})
			.try_collect()
			.await
			.unwrap();
		objects.sort();
		let kept = self.pick(objects.len() as u64) as usize;
		for (_, _, path) in &objects[..kept] {
			self.store.inner().delete(path).await.unwrap();
		}
		let (group, frame, _) = objects[kept];
		group + u64::from(frame > 0)
	}
}

/// A xorshift step, below `limit`.
fn step(random: &mut u64, limit: u64) -> u64 {
	*random ^= *random << 13;
	*random ^= *random >> 7;
	*random ^= *random << 17;
	(*random >> 32) % limit
}

fn add(source: &broadcast::Producer, timed: bool) -> track::Producer {
	let info = track::Info::default().with_priority(3).with_max_age(None);
	let info = if timed {
		info.with_timescale(Timescale::MILLI)
	} else {
		info
	};
	source.create_track("t", info).unwrap()
}

/// Read everything from the first key on, until the track ends.
async fn replay(broadcast: broadcast::Producer) -> Replay {
	let mut reader = subscribe(&broadcast, "t").await;
	let mut replay = Replay::default();
	while let Some(item) = reader.next_item().await.unwrap() {
		match item {
			track::Item::Group(mut group) => {
				let mut frames = Vec::new();
				while let Some(frame) = group.read_frame().await.unwrap() {
					frames.push(read(frame.timestamp, frame.payload));
				}
				replay.groups.push((
					group.start,
					Key::Group {
						frames,
						end: group.end(),
					},
				));
			}
			track::Item::Gap { range, .. } => replay.lost.extend(range),
			_ => unreachable!(),
		}
	}
	let end = reader.finished().await.unwrap().group;
	replay.skipped = (0..end)
		.filter(|at| !replay.lost.contains(at) && reader.is_skipped(*at..*at + 1))
		.collect();
	replay.end = Some(end);
	replay
}

#[tokio::test(start_paused = true)]
async fn every_replay_matches_what_the_source_described() {
	for seed in 1..=30 {
		let mut sim = Sim::new(seed);
		if sim.chance(30) {
			sim.store.inner().deny_missing();
		}
		if sim.chance(30) {
			sim.store.inner().unordered();
		}
		let mut follower = None;
		for _ in 0..12 {
			// Always before a group: a track may only end past keys it answered for.
			if sim.chance(10) {
				sim.re_add().await;
			}
			sim.hole();
			sim.group().await;
			sim.pause(200).await;
			if sim.chance(10) {
				sim.restart();
			}
			if follower.is_none() && sim.chance(30) {
				sleep(Duration::from_secs(1)).await;
				let (broadcast, _run) = serve(&sim.store).await;
				follower = Some(tokio::spawn(replay(broadcast)));
			}
		}
		sim.finish().await;

		let what = format!("seed {seed}");
		if let Some(follower) = follower {
			let replay = timeout(Duration::from_secs(60), follower).await.unwrap().unwrap();
			sim.check(&replay, 0, &format!("{what} live"));
		}
		let (broadcast, _run) = serve(&sim.store).await;
		let info = broadcast.consume().track("t").unwrap().info().await.unwrap();
		assert_eq!(
			(info.priority, info.timescale.is_some(), info.max_age),
			(3, sim.timed, None),
			"{what}"
		);
		sim.check_seeks(&broadcast, 0, &what).await;
		sim.check(&replay(broadcast.clone()).await, 0, &what);
		sim.check_fetches(&broadcast, 0, &what).await;

		// Both the reader that listed the pruned objects and one that never saw them.
		let stale = broadcast::Info::new().produce();
		let _stale = open(&sim.store, &stale, Config::default().with_cache(0)).await;
		let first = sim.prune().await;
		let (fresh, _run) = serve(&sim.store).await;
		for (broadcast, what) in [(stale, "stale"), (fresh, "fresh")] {
			let what = format!("seed {seed} pruned below {first}, {what}");
			sim.check_seeks(&broadcast, first, &what).await;
			sim.check(&replay(broadcast.clone()).await, first, &what);
			sim.check_fetches(&broadcast, first, &what).await;
		}
	}
}
