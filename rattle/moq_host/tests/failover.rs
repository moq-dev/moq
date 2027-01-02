//! A route that ends while a track is read, over whole nodes: whoever reads gets every frame that some source still has, and none
//! twice.
//!
//! Node 0 publishes, 1 and 2 are relays, 3 is one that reads by way of 1 for as long as that is the better way, and 4 is a
//! viewer of it. A broadcast has an identity of its own only since moq-lite-07, so nothing older goes on with it elsewhere, but
//! its viewers may be of any version.

mod net;

use std::collections::BTreeMap;

use moq_host::{End, Got, Out, Read, Since};
use net::{KIXEL, Net, Random, VERSIONS, few, moqt};

/// The version between all nodes but the viewer, and that of the viewer.
const WITH: &[(u64, u64)] = if cfg!(miri) {
	&[(7, 7)]
} else {
	&[
		(7, 1), (7, 2), (7, 3), (7, 4), (7, 5), (7, 6), (7, 7), (7, 8), (7, KIXEL), (7, moqt(18)), (7, moqt(23)),
		(8, 6), (8, 7), (8, 8), (8, KIXEL), (8, moqt(18)),
		(KIXEL, 6), (KIXEL, 7), (KIXEL, 8), (KIXEL, KIXEL), (KIXEL, moqt(23)),
	]
};

/// Whether a viewer can ask for what is past.
fn may_fetch(version: u64) -> bool {
	version >= 5
}

const SECOND: u64 = 1_000_000_000;

/// Whether a viewer of this version is told where a track ends. Before moq-lite-05, its subscription is over, and that is all.
fn names_end(version: u64) -> bool {
	version >= 5
}

/// How the way by node 1 ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Way {
	/// Its session with the reader is cut.
	Cut,
	/// It loses the publisher, and says so.
	Lost,
	/// It says that it goes.
	Goaway,
	/// There is a better way.
	Better,
	/// It sends nothing, and says nothing of that.
	Stalled,
}

const WAYS: [Way; 5] = [Way::Cut, Way::Lost, Way::Goaway, Way::Better, Way::Stalled];

struct Diamond {
	net: Net,
	number: u32,
	inner: u64,
	/// The sessions of the publisher with 1, and of the reader with 1 and with 2.
	source: u64,
	first: u64,
	second: u64,
}

fn diamond((inner, version): (u64, u64)) -> Diamond {
	woven([inner; 4], version)
}

/// The same, whose sessions of the publisher with 1 and with 2, and of the reader with these, each have a version of their own.
fn woven(inner: [u64; 4], version: u64) -> Diamond {
	let mut net = Net::new(5);
	for node in &mut net.nodes {
		node.origin.watch(SECOND);
	}
	let source = net.link(0, 1, inner[0], false);
	net.link(0, 2, inner[1], false);
	let first = net.dial(3, 1, &[inner[2]], true, 5, None);
	let second = net.dial(3, 2, &[inner[3]], true, 20, None);
	net.link(4, 3, version, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	let number = net.nodes[0].create("room", "cam", "video", false);
	net.run();
	Diamond {
		net,
		number,
		inner: inner[0],
		source,
		first,
		second,
	}
}

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

const LEN: usize = 1000;

fn frame(key: u64, index: u64) -> Vec<u8> {
	let mut bytes = vec![key as u8; LEN];
	bytes[0] = index as u8;
	bytes
}

impl Diamond {
	/// Groups are a hundred apart, so that each has times of its own.
	fn frames(&mut self, key: u64, from: u64, to: u64) {
		for index in from..to {
			self.net.nodes[0].append(self.number, key, index, &frame(key, index), None);
		}
	}

	fn finish(&mut self, key: u64) {
		self.net.nodes[0].end(self.number, key);
	}

	fn group(&mut self, key: u64, count: u64) {
		self.frames(key, 0, count);
		self.finish(key);
	}

	fn end(&mut self, way: Way) {
		match way {
			Way::Cut => self.net.sever(self.first),
			Way::Lost => self.net.sever(self.source),
			Way::Goaway => self.net.nodes[1].goaway(self.first),
			Way::Better => {
				self.net.dial(3, 2, &[self.inner], true, 1, None);
			}
			Way::Stalled => {
				self.net.stalled.insert(self.first);
			}
		}
	}

	/// What the monitor takes to notice, and what older versions take to say that a group doesn't come.
	fn settle(&mut self) {
		self.net.run();
		for _ in 0..6 {
			self.net.wait(SECOND);
		}
	}
}

/// Reads all that a reader gets, frame by frame, and has none of it come twice or in another order.
#[derive(Default)]
struct Reader {
	at: usize,
	id: (u32, usize),
	/// How many frames of each group it had, and whether that is over and all of it.
	groups: BTreeMap<u64, (u64, Option<bool>)>,
	last: Option<Got>,
}

impl Reader {
	fn new(at: usize, id: (u32, usize)) -> Self {
		Reader {
			at,
			id,
			..Reader::default()
		}
	}

	fn read(&mut self, net: &mut Net) {
		loop {
			let got = net.nodes[self.at].poll(self.id);
				if std::env::var("TRACE").is_ok() {
					eprintln!("reader at {}: {got:?}", self.at);
				}
			match got {
				Got::Group { key, frame } => {
					assert_eq!(frame, 0, "group {key} at {} has no start", self.at);
					assert!(self.groups.insert(key, (0, None)).is_none(), "group {key} comes twice");
				}
				Got::Dropped { .. } | Got::Again => {}
				Got::Finished | Got::Failed | Got::Pending => {
					self.last = Some(got);
					break;
				}
			}
		}
		for (key, (count, is_whole)) in &mut self.groups {
			while is_whole.is_none() {
				let mut bytes = Vec::new();
				match net.nodes[self.at].read(self.id, *key, &mut bytes) {
					Read::Frame { index, .. } => {
						assert_eq!((index, &bytes), (*count, &frame(*key, index)), "group {key}");
						*count += 1;
					}
					Read::End { is_complete, .. } => *is_whole = Some(is_complete),
					Read::Lost => *is_whole = Some(false),
					Read::Pending => break,
				}
			}
		}
	}

	/// Up to the end of the track, though it takes asking. Without `has_end`, its version has no word for that.
	fn finish(&mut self, net: &mut Net, has_end: bool) {
		for _ in 0..30 {
			self.read(net);
			if matches!(self.last, Some(Got::Finished | Got::Failed)) && self.groups.values().all(|it| it.1.is_some()) {
				break;
			}
			// No time goes by while something is on its way.
			net.run();
			net.wait(SECOND);
		}
		if has_end {
			assert_eq!(self.last, Some(Got::Finished), "at {}: {:?}", self.at, self.groups);
		}
	}

	fn whole(&self) -> Vec<(u64, u64)> {
		let whole = self.groups.iter().filter(|it| it.1.1 == Some(true));
		whole.map(|(key, it)| (*key, it.0)).collect()
	}
}

/// A group stays open for as long as there are frames, whichever way they come. The other way brings only those that are missing.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn an_open_group_goes_on() {
	for (inner, version) in WITH.iter().copied() {
		for way in few(WAYS) {
			for had in few([1, 12]) {
				let mut it = diamond((inner, version));
				let what = format!("version {version} by {inner}, {way:?}, had {had}");
				let mut readers = [3, 4].map(|at| Reader::new(at, it.net.nodes[at].subscribe("room", "video")));
				it.net.run();
				it.group(0, 2);
				it.net.run();
				it.frames(100, 0, had);
				it.net.run();
				for reader in &mut readers {
					reader.read(&mut it.net);
				}
				let before = it.net.carried.values().sum::<usize>();
				let by_second = it.net.carried.get(&it.second).copied().unwrap_or(0);
				it.end(way);
				it.net.run();
				for index in had..had + 5 {
					it.frames(100, index, index + 1);
					if way == Way::Stalled {
						it.net.wait(SECOND);
					}
					it.net.run();
				}
				it.settle();
				for reader in &mut readers {
					reader.read(&mut it.net);
					assert_eq!(reader.groups[&100].0, had + 5, "{what}, at {}", reader.at);
				}
				if way != Way::Better {
					// Nothing that it had before.
					let more = it.net.carried.get(&it.second).copied().unwrap_or(0) - by_second;
					assert!((5 * LEN..6 * LEN).contains(&more), "{what}: {more} of {before}");
				}
				it.finish(100);
				it.group(200, 3);
				it.settle();
				it.net.nodes[0].finish(it.number, Some(200));
				it.settle();
				for reader in &mut readers {
					reader.finish(&mut it.net, reader.at != 4 || names_end(version));
					assert_eq!(
						reader.whole(),
						[(0, 2), (100, had + 5), (200, 3)],
						"{what}, at {}",
						reader.at
					);
				}
				close(it.net);
			}
		}
	}
}

/// The way ends at each step of a fetch, and what is left of that comes over the other one.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_fetch_goes_on() {
	const GROUPS: u64 = 6;
	const COUNT: u64 = 5;
	for (inner, version) in WITH.iter().copied().filter(|with| may_fetch(with.1)) {
		for way in few(WAYS) {
			if way == Way::Stalled && version < 7 {
				// They take it for the end of what they ask for that nothing of it came for so long.
				continue;
			}
			for rounds in few(0..14) {
				let mut it = diamond((inner, version));
				let what = format!("version {version} by {inner}, {way:?} after {rounds}");
				for group in 0..GROUPS {
					it.group(group * 100, COUNT);
				}
				let mut readers = [3, 4].map(|at| {
					Reader::new(
						at,
						it.net.nodes[at].subscribe_from("room", "video", Since::Oldest, End::None),
					)
				});
				for _ in 0..rounds {
					it.net.round();
					for reader in &mut readers {
						reader.read(&mut it.net);
					}
				}
				it.end(way);
				if way == Way::Stalled {
					// Nothing but its end says so of a session that brings no live track.
					it.net.wait(SECOND);
					it.net.sever(it.first);
				}
				it.net.nodes[0].finish(it.number, Some((GROUPS - 1) * 100));
				for reader in &mut readers {
					reader.finish(&mut it.net, true);
					let all: Vec<_> = (0..GROUPS).map(|group| (group * 100, COUNT)).collect();
					assert_eq!(reader.whole(), all, "{what}, at {}: {:?}", reader.at, reader.last);
				}
				close(it.net);
			}
		}
	}
}

/// A publisher, three relays that have all of its groups, and a reader that goes by each of these in turn. Each relay has a reader of
/// its own from the start, so that it has the groups live.
fn relays(groups: &[u64]) -> (Net, u32, [u64; 3]) {
	let mut net = Net::new(5);
	for relay in 1..4 {
		net.link(relay, 0, 7, false);
	}
	let ways = [1, 2, 3].map(|relay| net.dial(4, relay, &[7], true, relay as u64 * 5, None));
	let number = net.nodes[0].publish("room", "cam", "video");
	net.run();
	for relay in 1..4 {
		net.nodes[relay].subscribe("room", "video");
	}
	net.run();
	for key in groups {
		write(&mut net, number, *key);
	}
	(net, number, ways)
}

fn write(net: &mut Net, number: u32, key: u64) {
	net.nodes[0].write(number, key, &[&frame(key, 0)]);
	net.run();
}

/// How the stream of a group of the second subscription of a session begins, which is the fetch.
fn group_of_fetch(key: u8) -> Vec<u8> {
	vec![0, 3, 1, key, 0]
}

/// The next source brings the first group before it says where the fetch starts there, and goes as well. So the one after that is
/// asked only for what comes after the group, and the reader has that by then.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_group_that_comes_before_its_start_stays_after_another_way_ends() {
	let (mut net, number, ways) = relays(&[0, 10, 20, 30]);
	net.holds = [0, 10, 20].map(|key| (ways[0], group_of_fetch(key))).to_vec();
	let id = net.nodes[4].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(30));
	let mut reader = Reader::new(4, id);
	for _ in 0..2 {
		net.run();
		reader.read(&mut net);
	}
	assert_eq!(net.held.len(), 3, "not all is fetched");
	assert_eq!(reader.groups.len(), 0);
	// What the second one says of the fetch, and all but the first group.
	net.holds = [10, 20].map(|key| (ways[1], group_of_fetch(key))).to_vec();
	net.holds.push((ways[1], vec![4, 6, 0, 1, 2, 30, 0, 1]));
	net.sever(ways[0]);
	net.run();
	assert_eq!(net.held.len(), 6, "{:?}", net.held);
	net.sever(ways[1]);
	(net.holds, net.held) = Default::default();
	net.nodes[0].finish(number, Some(30));
	reader.finish(&mut net, true);
	assert_eq!(reader.whole(), [(0, 1), (10, 1), (20, 1)]);
	close(net);
}

/// A group of a fetch waits for those before it, whose session ends. The next source is behind and says so, or has lost some, but the
/// reader still gets this one, and hears only of what is missing between.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_group_stays_if_the_next_way_lacks_it() {
	// Where the fetch starts there and the latest group, and then also that some aren't there any more.
	const BEHIND: &[&[u8]] = &[&[4, 6, 0, 1, 2, 20, 0, 1]];
	const LOSSY: &[&[u8]] = &[&[4, 3, 0, 1, 0], &[2, 2, 21, 50]];
	// Or all that is left ended with the group before.
	const ENDED: &[&[u8]] = &[&[4, 3, 0, 1, 0], &[1, 1, 21]];
	for said in few([BEHIND, LOSSY, ENDED]) {
		let (mut net, _, ways) = relays(&[0, 10, 20, 30, 40, 50]);
		net.holds = [0, 10, 20, 30].map(|key| (ways[0], group_of_fetch(key))).to_vec();
		let id = net.nodes[4].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(50));
		let mut reader = Reader::new(4, id);
		for _ in 0..2 {
			net.run();
			reader.read(&mut net);
		}
		assert_eq!(net.held.len(), 4, "not all is fetched");
		assert_eq!(reader.groups.len(), 0);
		net.stalled.insert(ways[1]);
		net.sever(ways[0]);
		net.run();
		let fetch = 9;
		for bytes in said {
			net.inject(4, ways[1], fetch, bytes);
		}
		for key in [0, 10, 20] {
			let stream = 1002 + 4 * key as u64;
			let size = (LEN as u16 + 1 | 0x8000).to_be_bytes();
			let first = [&group_of_fetch(key)[..], &size, &frame(key as u64, 0)].concat();
			net.nodes[4].take(ways[1], Out::Open { stream });
			net.inject(4, ways[1], stream, &first);
			net.inject(4, ways[1], stream, &[0, 1]);
			net.nodes[4].take(ways[1], Out::Fin { stream });
			net.inject(4, ways[1], fetch, &[3, 2, key + 1, key + 10]);
		}
		net.run();
		reader.finish(&mut net, true);
		assert_eq!(reader.whole(), [(0, 1), (10, 1), (20, 1), (40, 1)], "{said:?}");
		close(net);
	}
}

/// However many ways end, whenever they do, and whichever stream goes first, a fetch brings each group once.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_fetch_outlives_any_ways() {
	const GROUPS: u64 = 7;
	const SEEDS: u64 = 400;
	let one = |seed: u64| {
		let keys: Vec<_> = (0..GROUPS).map(|at| at * 10).collect();
		let (mut net, number, ways) = relays(&keys);
		let mut random = Random::new(seed);
		net.random = Some(Random::new(seed + 1_000_000));
		let last = (GROUPS - 1) * 10;
		let id = net.nodes[4].subscribe_from("room", "video", Since::Oldest, End::BeforeKey(last));
		let mut reader = Reader::new(4, id);
		for way in &ways[..2] {
			// Some of its groups are late, and maybe also where its part of the fetch starts.
			let mut late: Vec<_> = keys.iter().map(|key| group_of_fetch(*key as u8)).collect();
			late.retain(|_| random.below(2) == 0);
			if random.below(2) == 0 {
				late.extend((0..64).map(|start| vec![4, 6, 0, start, 2, last as u8, 0, 1]));
			}
			net.holds = late.into_iter().map(|start| (*way, start)).collect();
			for _ in 0..random.below(200) {
				net.round();
				if random.below(2) == 0 {
					reader.read(&mut net);
				}
			}
			net.sever(*way);
		}
		net.nodes[0].finish(number, Some(last));
		reader.finish(&mut net, true);
		let all: Vec<_> = (0..GROUPS - 1).map(|at| (at * 10, 1)).collect();
		assert_eq!(reader.whole(), all, "seed {seed}");
		close(net);
	};
	const WORKERS: u64 = 8;
	std::thread::scope(|scope| {
		for worker in 0..WORKERS {
			scope.spawn(move || (worker..SEEDS).step_by(WORKERS as usize).for_each(one));
		}
	});
}

/// A relay that comes to a group late has only the rest of it live, and still gives all of it to whoever wants that.
#[test]
fn a_cold_relay_has_whole_groups() {
	for (inner, version) in WITH.iter().copied() {
		for way in few(WAYS) {
			let mut it = diamond((inner, version));
			let late = 2;
			let mut first = Reader::new(3, it.net.nodes[3].subscribe("room", "video"));
			it.net.run();
			it.frames(100, 0, 6);
			it.net.run();
			first.read(&mut it.net);
			it.end(way);
			for index in 6..9 {
				it.frames(100, index, index + 1);
				if way == Way::Stalled {
					it.net.wait(SECOND);
				}
				it.net.run();
			}
			it.settle();
			let mut second = Reader::new(late, it.net.nodes[late].subscribe("room", "video"));
			it.net.run();
			second.read(&mut it.net);
			it.frames(100, 9, 11);
			it.finish(100);
			it.net.nodes[0].finish(it.number, Some(100));
			for reader in [&mut first, &mut second] {
				reader.finish(&mut it.net, true);
				assert_eq!(
					reader.whole(),
					[(100, 11)],
					"version {version} by {inner}, {way:?}, at {}",
					reader.at
				);
			}
			close(it.net);
		}
	}
}

/// With no other way, the readers wait until there is one again. What they had doesn't come again.
#[test]
fn readers_wait_for_a_way() {
	for (inner, version) in WITH.iter().copied() {
		for hops in few(1..=2) {
			for is_told in few([false, true]) {
				let mut net = Net::new(3 + hops);
				let last = hops + 1;
				for node in &mut net.nodes {
					node.origin.watch(SECOND);
				}
				let mut links: Vec<_> = (0..hops).map(|at| net.link(at + 1, at, inner, true)).collect();
				net.link(last, hops, version, false);
				net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
				let number = net.nodes[0].create("room", "cam", "video", false);
				net.run();
				let mut readers = [hops, last].map(|at| Reader::new(at, net.nodes[at].subscribe("room", "video")));
				net.run();
				for index in 0..3 {
					net.nodes[0].append(number, 0, index, &frame(0, index), None);
				}
				net.run();
				readers.iter_mut().for_each(|reader| reader.read(&mut net));
				if is_told {
					net.nodes[0].goaway(links[0]);
					net.run();
				}
				net.sever(links.remove(0));
				for index in 3..5 {
					net.nodes[0].append(number, 0, index, &frame(0, index), None);
				}
				net.run();
				for reader in &mut readers {
					reader.read(&mut net);
					assert_eq!(
						(reader.last, reader.groups[&0]),
						(Some(Got::Pending), (3, None)),
						"{version} by {inner}, {hops}"
					);
				}
				net.link(1, 0, inner, true);
				net.nodes[0].end(number, 0);
				net.nodes[0].finish(number, Some(0));
				for reader in &mut readers {
					reader.finish(&mut net, reader.at != last || names_end(version));
					assert_eq!(
						reader.whole(),
						[(0, 5)],
						"version {version} by {inner}, {hops} hops, at {}",
						reader.at
					);
				}
				close(net);
			}
		}
	}
}

/// Two relays that have each other for neighbours, and each its own way to the publisher until one of these ends. The one that is
/// left without asks the other, which never waits for it in turn.
#[test]
fn relays_never_ask_in_a_circle() {
	for (inner, version) in WITH.iter().copied() {
		let fetches = if may_fetch(version) { 0..14 } else { 0..0 };
		// How far a fetch got by then, or `None` if they only want what is live.
		let all = [None].into_iter().chain(fetches.map(Some));
		for (past, is_first) in few(all.flat_map(|past| [(past, false), (past, true)])) {
			let mut net = Net::new(4);
			for node in &mut net.nodes {
				node.origin.watch(SECOND);
			}
			let first = net.dial(1, 0, &[inner], true, 9, None);
			let second = net.dial(2, 0, &[inner], true, 1, None);
			net.dial(1, 2, &[inner], true, 1, None);
			net.link(3, 1, version, false);
			net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
			let number = net.nodes[0].create("room", "cam", "video", false);
			let write = |net: &mut Net, key: u64, from: u64, to: u64| {
				for index in from..to {
					net.nodes[0].append(number, key, index, &frame(key, index), None);
				}
			};
			write(&mut net, 0, 0, 2);
			net.nodes[0].end(number, 0);
			write(&mut net, 100, 0, 2);
			net.run();
			if is_first {
				net.sever(second);
			}
			let start = if past.is_some() { Since::Oldest } else { Since::Latest };
			let mut readers =
				[1, 2, 3].map(|at| Reader::new(at, net.nodes[at].subscribe_from("room", "video", start, End::None)));
			if past.is_none() {
				net.run();
			}
			for _ in 0..past.unwrap_or(0) {
				net.round();
				readers.iter_mut().for_each(|reader| reader.read(&mut net));
			}
			// Now 2 has no other way than by 1, which goes by 2.
			if !is_first {
				net.sever(second);
			}
			write(&mut net, 100, 2, 4);
			net.nodes[0].end(number, 100);
			net.nodes[0].finish(number, Some(100));
			for reader in &mut readers {
				reader.finish(&mut net, reader.at != 3 || names_end(version));
				let all = [(0, 2), (100, 4)];
				assert_eq!(
					reader.whole(),
					all[usize::from(past.is_none())..],
					"version {version} by {inner}, {past:?} {is_first}, at {}",
					reader.at
				);
			}
			// All that was missing came by the only way that is left.
			assert!(net.carried.get(&first).copied().unwrap_or(0) > 2 * LEN);
			close(net);
		}
	}
}

/// Each of these found something that no lower one did.
const FOUND: [u64; 34] = [
	1185, 1963, 3906, 5133, 5814, 6051, 6897, 6922, 9210, 12902, 13530, 16939, 18305, 31343, 52446, 1000248, 1002394, 1002860, 1003038, 1005173,
	1006178, 1007587, 1027726, 1084653, 1094345, 2000617, 2001176, 2001916, 2004530, 2006147, 2006190,
	2000929, 2003025, 2006097,
];

/// From this seed on, all versions take part.
const NEWER: u64 = 1_000_000;
const INNER: [u64; 3] = [7, 8, KIXEL];
/// From this one on, the sessions between the relays are of different versions, too.
const WOVEN: u64 = 2 * NEWER;

/// Whichever stream goes first, and whenever a way ends, each reader gets each group once and whole.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn any_order_of_streams() {
	let seeds: u64 = std::env::var("SEEDS").map_or(400, |it| it.parse().unwrap());
	// SEED=8 repeats one alone, and SEEDS=100000 runs more.
	if let Ok(seed) = std::env::var("SEED") {
		any_order(seed.parse().unwrap());
		return;
	}
	const WORKERS: usize = 8;
	let mut failed = Vec::new();
	std::thread::scope(|scope| {
		let run = |worker: u64| {
			let one = |seed: &u64| std::panic::catch_unwind(|| any_order(*seed)).is_err();
			let all = (worker..seeds).step_by(WORKERS).chain((NEWER + worker..NEWER + seeds).step_by(WORKERS));
			let all = all.chain((WOVEN + worker..WOVEN + seeds).step_by(WORKERS));
			let found = FOUND
				.into_iter()
				.filter(|it| it % NEWER >= seeds && it % WORKERS as u64 == worker);
			all.chain(found).filter(one).collect::<Vec<_>>()
		};
		let threads: Vec<_> = (0..WORKERS as u64)
			.map(|worker| scope.spawn(move || run(worker)))
			.collect();
		failed.extend(threads.into_iter().flat_map(|it| it.join().unwrap()));
	});
	failed.sort();
	assert!(failed.is_empty(), "failed for the seeds {failed:?}");
}

fn any_order(seed: u64) {
	// Those that have the older versions alone go by moq-lite-07, as when they were found.
	let (inner, version) = if seed < NEWER {
		(7, 1 + seed % 7)
	} else {
		(INNER[(seed / 13 % 3) as usize], VERSIONS[(seed % 13) as usize % VERSIONS.len()])
	};
	let mut it = if seed < WOVEN {
		diamond((inner, version))
	} else {
		woven([1, 3, 9, 27].map(|by| INNER[(seed / 13 / by % 3) as usize]), version)
	};
	let mut random = Random::new(seed);
	it.net.random = Some(Random::new(seed + 1_000_000));
	for (at, node) in it.net.nodes.iter_mut().enumerate() {
		node.lazy = Some(Random::new(seed + (at as u64 + 2) * 1_000_000));
	}
	let mut counts = BTreeMap::new();
	let (mut key, mut count) = (0, 0);
	let mut readers: Vec<(Reader, Since)> = Vec::new();
	let mut ended = None;
	// Nobody waits for a live group for longer than a second once a later one came.
	let mut patience = SECOND / 2;
	for _ in 0..if cfg!(miri) { 20 } else { 60 } {
		match random.below(12) {
			0 if count > 0 => {
				it.finish(key);
				counts.insert(key, count);
				(key, count) = (key + 100, 0);
			}
			1..=4 => {
				it.frames(key, count, count + 1);
				count += 1;
			}
			5 if readers.len() < 5 => {
				let at = 1 + random.below(4) as usize;
				let may_fetch = at < 4 || may_fetch(version);
				let start = if may_fetch && random.below(2) == 0 {
					Since::Oldest
				} else {
					Since::Latest
				};
				let id = it.net.nodes[at].subscribe_from("room", "video", start, End::None);
				readers.push((Reader::new(at, id), start));
			}
			6 if ended.is_none() && random.below(3) == 0 => {
				// These viewers take it for the end of what they ask for that nothing of it came for so long.
				let is_hasty = may_fetch(version) && version < 7;
				let way = WAYS[random.below(if is_hasty { 4 } else { 5 }) as usize];
				it.end(way);
				ended = Some(way);
			}
			7 => {
				let some = random.below(SECOND / 10).min(patience);
				patience -= some;
				it.net.wait(some);
			}
			_ => {
				for _ in 0..random.below(20) {
					it.net.round();
				}
				for (reader, _) in &mut readers {
					reader.read(&mut it.net);
				}
			}
		}
	}
	if count > 0 {
		it.finish(key);
		counts.insert(key, count);
	}
	it.net.run();
	if ended == Some(Way::Stalled) {
		it.net.wait(SECOND);
		it.net.sever(it.first);
	}
	let last = counts.keys().next_back().copied();
	it.net.nodes[0].finish(it.number, last);
	let is_hasty = version < 7 && readers.iter().any(|(reader, _)| reader.at == 4);
	// Such a viewer has no patience until it knows where it starts, so the next group may take the place of its first live one by
	// then. It reads what came before from elsewhere, so that isn't always the first it has. The relays on its way read that group
	// once for all, so all lack the same one.
	let mut cut = None;
	for (reader, start) in &mut readers {
		reader.finish(&mut it.net, reader.at != 4 || names_end(version));
		let whole: BTreeMap<_, _> = reader.whole().into_iter().collect();
		// Whichever group was the latest where it was asked, which may be behind.
		let first = reader.groups.keys().next().copied().or(last);
		let from = if *start == Since::Oldest { 0 } else { first.unwrap_or(0) };
		for (key, count) in counts.range(from..) {
			if is_hasty && !whole.contains_key(key) && *cut.get_or_insert(*key) == *key {
				continue;
			}
			assert_eq!(
				whole.get(key),
				Some(count),
				"seed {seed}: {key} at {} of {version} from {start:?}, after {ended:?}: {:?} of {counts:?}",
				reader.at,
				reader.groups,
			);
		}
	}
	close(it.net);
}

/// A relay asks another for what is past, and gets a better way before that is there. The other one goes by this one since, and
/// asks it for the same. Neither waits for what it is asked for itself.
#[test]
fn fetches_that_cross_never_wait_for_each_other() {
	for with_live in few([true, false]) {
		let mut net = Net::new(3);
		net.dial(1, 0, &[7], true, 9, None);
		let between = net.dial(1, 2, &[7], true, 1, None);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		let number = net.nodes[0].create("room", "cam", "video", false);
		for key in [0, 100, 200] {
			net.nodes[0].append(number, key, 0, &frame(key, 0), None);
			net.nodes[0].end(number, key);
		}
		net.run();
		let subscribe = |net: &mut Net, at: usize| {
			Reader::new(
				at,
				net.nodes[at].subscribe_from("room", "video", Since::Oldest, End::None),
			)
		};
		let mut second = subscribe(&mut net, 2);
		if with_live {
			net.run();
		}
		// SUBSCRIBE is on its way for as long as it takes.
		net.holds = vec![(between, vec![2])];
		second.read(&mut net);
		net.run();
		let held = net.held.len();
		assert!(held > 0);
		net.dial(2, 0, &[7], true, 1, None);
		let mut first = subscribe(&mut net, 1);
		net.run();
		first.read(&mut net);
		net.run();
		assert!(net.held.len() > held);
		(net.holds, net.held) = Default::default();
		net.nodes[0].finish(number, Some(200));
		for reader in [&mut first, &mut second] {
			reader.finish(&mut net, true);
			assert_eq!(
				reader.whole(),
				[(0, 1), (100, 1), (200, 1)],
				"at {}: {:?}",
				reader.at,
				reader.last
			);
		}
		close(net);
	}
}

/// Both sources of a track are there for a while. The first one brings all of the last group, and the other one says where the track
/// ends before its own stream of that group begins. Nothing of that stream is needed, but the reader hears that it has all.
#[test]
fn a_track_ends_though_the_stream_of_its_last_group_is_late() {
	let mut net = Net::new(4);
	net.nodes[3].origin.watch(SECOND);
	net.link(1, 0, 7, false);
	net.link(2, 0, 7, false);
	let first = net.dial(3, 1, &[7], true, 5, None);
	let number = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let mut reader = Reader::new(3, net.nodes[3].subscribe("room", "video"));
	net.run();
	net.nodes[0].append(number, 0, 0, &frame(0, 0), None);
	net.run();
	// Of the next source, the stream of the group from its second frame on. Of the first one, what it says of the subscription.
	let second = first + 1;
	net.holds = vec![(second, vec![0, 3, 0, 0, 1])];
	net.held.insert((first, 9));
	assert_eq!(net.dial(3, 2, &[7], true, 1, None), second);
	assert!(net.held.contains(&(second, 10)), "{:?}", net.held);
	net.nodes[0].append(number, 0, 1, &frame(0, 1), None);
	net.nodes[0].end(number, 0);
	net.nodes[0].finish(number, Some(0));
	net.run();
	reader.read(&mut net);
	assert_eq!((reader.whole(), reader.last), (vec![(0, 2)], Some(Got::Pending)));
	net.holds.clear();
	net.held.remove(&(second, 10));
	net.run();
	reader.read(&mut net);
	assert_eq!(reader.last, Some(Got::Finished));
	// Nobody watches over the sources of a track that is over.
	let before = net.carried.clone();
	for _ in 0..6 {
		net.wait(SECOND);
	}
	assert_eq!(net.carried, before);
	close(net);
}

/// What a track is comes on a stream of its own, and here only after the end of the track, which has no groups. Nobody watches over
/// its source after that either.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_track_that_ended_before_it_is_known_is_not_watched() {
	let mut net = Net::new(4);
	net.nodes[3].origin.watch(SECOND);
	net.link(1, 0, 7, false);
	net.link(2, 0, 7, false);
	let first = net.dial(3, 1, &[7], true, 1, None);
	net.dial(3, 2, &[7], true, 5, None);
	let number = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].finish(number, None);
	net.run();
	net.held.insert((first, 5));
	let mut reader = Reader::new(3, net.nodes[3].subscribe("room", "video"));
	net.run();
	reader.read(&mut net);
	assert_eq!(reader.last, Some(Got::Pending));
	net.held.clear();
	net.run();
	reader.read(&mut net);
	assert_eq!((reader.whole(), reader.last), (vec![], Some(Got::Finished)));
	let before = net.carried.clone();
	for _ in 0..6 {
		net.wait(SECOND);
	}
	assert_eq!(net.carried, before);
	close(net);
}

/// An in-flight historical fetch on a stalled peer fails over once that peer is penalized, and a delayed backfill
/// running on the healthy fallback peer is not yanked back onto the still-stalled peer when its penalty expires after track end.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_backfill_fetch_survives_stall_and_penalty_expiry() {
	let mut it = diamond((7, 7));
	it.group(0, 2);
	it.frames(100, 0, 2);
	it.net.run();
	// Hold historical group 0 across candidate subscription IDs on both relays so the Oldest reader has an in-flight
	// backfill fetch on node 1 first and then on node 2 after failover.
	it.net.holds = (0..8)
		.flat_map(|sub| [(it.first, vec![0, 3, sub, 0, 0]), (it.second, vec![0, 3, sub, 0, 0])])
		.collect();
	let mut reader = Reader::new(3, it.net.nodes[3].subscribe_from("room", "video", Since::Oldest, End::None));
	it.net.run();
	reader.read(&mut it.net);
	it.net.run();
	assert!(
		it.net.held.iter().any(|(conn, _)| *conn == it.first),
		"node 1 backfill stream must be held before stall: {:?}",
		it.net.held
	);
	assert_eq!(reader.last, Some(Got::Pending));
	// Stall node 1 and advance until the monitor penalizes node 1 and fails over both live and backfill to node 2.
	it.end(Way::Stalled);
	let mut next = 2;
	while next < 5 {
		it.frames(100, next, next + 1);
		next += 1;
		it.net.wait(SECOND);
		it.net.run();
		if it.net.held.iter().any(|(conn, _)| *conn == it.second) {
			break;
		}
	}
	for _ in 0..6 {
		if it.net.held.iter().any(|(conn, _)| *conn == it.second) {
			break;
		}
		it.net.wait(SECOND);
		it.net.run();
	}
	assert!(
		it.net.held.iter().any(|(conn, _)| *conn == it.second),
		"node 2 fallback backfill stream must be held before track end: {:?}",
		it.net.held
	);
	// Finish any remaining live frames and end the track while node 2's backfill of group 0 is still held in-flight.
	it.frames(100, next, next + 1);
	next += 1;
	it.finish(100);
	it.net.nodes[0].finish(it.number, Some(100));
	it.net.run();
	reader.read(&mut it.net);
	assert_eq!(reader.last, Some(Got::Pending), "reader must still wait on held node 2 backfill");
	// Let node 1's stall penalty expire while node 1 is still stalled: the healthy fetch on node 2 must stay put.
	for _ in 0..65 {
		it.net.wait(SECOND);
	}
	// Release the held backfill stream on node 2; the reader must finish with both groups.
	it.net.holds.clear();
	it.net.held.clear();
	reader.finish(&mut it.net, true);
	assert_eq!(reader.whole(), [(0, 2), (100, next)]);
	close(it.net);
}

/// A relay can add a live range to an idle subscription on its downstream.
/// That range has to use the other upstream, with waiters of its own.
#[test]
fn a_range_edit_moves_its_waiter_to_the_other_upstream() {
	let mut graph = diamond((7, 7));
	let _reader = graph.net.nodes[4].subscribe("room", "video");
	graph.group(1, 1);
	let net = &mut graph.net;
	net.run();
	let number = net.nodes[3].origin.number("room", "cam", "video").unwrap();
	net.deaf.insert(1);
	// A bounded range for a cached group parks on the existing primary.
	net.inject(
		3,
		graph.first,
		100,
		b"\x02\x1a\x0a\x04room\x03cam\0\0\x05video\x01\x80\x01\0\x02\x02\0\0",
	);
	net.run();
	assert_eq!(net.nodes[3].requests(number), 2);
	// Add a live range. Asking node 1 for its own subscription would loop.
	net.inject(3, graph.first, 100, &[10, 0, 1, 128, 1, 3, 1, 0, 0, 0, 0]);
	net.run();
	let second = net.nodes[2].origin.number("room", "cam", "video").unwrap();
	assert_eq!(net.nodes[2].requests(second), 1);
	net.nodes[0].write(graph.number, 100, &[b"via the other upstream"]);
	net.run();
	assert!(net.unheard.iter().any(|(to, out)| {
		*to == 1 && matches!(out, Out::Write { bytes, .. } if bytes == b"via the other upstream")
	}));
	net.inject_reset(3, graph.first, 100);
	net.run();
	assert_eq!(net.nodes[3].requests(number), 1);
	close(graph.net);
}

/// Encodes a moq-lite-07 `SUBSCRIBE` for `("room", "cam", "audio")` asking for bounded historical range
/// `[Anchor::None, Anchor::Position { group: end_group, frame: 0 })` (ascending, non-meta).
fn lite07_bounded_audio_subscribe(sub_id: u8, end_group: u8) -> Vec<u8> {
	let mut bytes = b"\x02\x1a\x00\x04room\x03cam\0\0\x05audio\x01\x80\x01\0\x02\x00\0\0".to_vec();
	bytes[2] = sub_id;
	bytes[25] = end_group;
	bytes
}

/// Track A (live) stalls and penalizes `peer`, while Track B on the same broadcast holds only a single
/// known-upstream in-flight historical fetch on `peer` with no live `TrackBridge` and no other waiting request.
/// Track B must receive the route wakeup, reroute its fetch onto the healthy fallback peer, and deliver the groups.
#[test]
fn fetch_only_track_reroutes_when_sibling_live_track_penalizes_peer() {
	let mut it = diamond((7, 7));
	let viewer = it.second + 1;
	// Publish Track A ("video") live and Track B ("audio") with historical groups 0 and 10 (plus 20 as upper bound).
	it.group(0, 2);
	it.frames(100, 0, 2);
	let audio = it.net.nodes[0].create("room", "cam", "audio", false);
	for key in [0u64, 10, 20] {
		it.net.nodes[0].write(audio, key, &[&frame(key, 0)]);
	}
	it.net.run();

	// Node 3 watches Track A live (gives Track A a live TrackBridge + health monitor).
	let mut live_a = Reader::new(3, it.net.nodes[3].subscribe("room", "video"));
	it.net.run();
	live_a.read(&mut it.net);
	assert_eq!(it.net.nodes[3].origin.waiting(), 1, "only Track A holds a bridge ticket initially");

	// Hold Track B's historical fetch group 0 on node 1 so Track B has an in-flight fetch on node 1.
	it.net.holds = (0..8).map(|sub| (it.first, vec![0, 3, sub, 0, 0])).collect();
	// Node 4 sends a bounded historical SUBSCRIBE [None, Position(20, 0)) for Track B ("audio") to Node 3.
	// Track B has no live TrackBridge and no waiting request, only this single known-upstream fetch on node 1.
	it.net.deaf.insert(4);
	it.net.inject(3, viewer, 100, &lite07_bounded_audio_subscribe(10, 20));
	it.net.inject_end(3, viewer, 100);
	it.net.run();

	let audio_at_3 = it.net.nodes[3].origin.number("room", "cam", "audio").unwrap();
	assert_eq!(it.net.nodes[3].requests(audio_at_3), 1);
	assert!(
		it.net.held.iter().any(|(conn, _)| *conn == it.first),
		"Track B's historical fetch must be in flight on node 1: {:?}",
		it.net.held
	);
	assert_eq!(
		it.net.nodes[3].origin.waiting(),
		2,
		"Track B must register a route watch for its in-flight fetch alongside Track A's bridge ticket"
	);

	// Now stall node 1 and feed live frames on Track A so Track A's monitor penalizes node 1.
	it.net.unheard.clear();
	it.end(Way::Stalled);
	for index in 2..7 {
		it.frames(100, index, index + 1);
		it.net.wait(SECOND);
		it.net.run();
		if it.net.nodes[3].requests(audio_at_3) == 0 {
			break;
		}
	}
	for _ in 0..6 {
		if it.net.nodes[3].requests(audio_at_3) == 0 {
			break;
		}
		it.net.wait(SECOND);
		it.net.run();
	}

	assert_eq!(
		it.net.nodes[3].requests(audio_at_3),
		0,
		"Track B's bounded fetch must reroute to node 2 and complete once Track A penalizes node 1"
	);
	assert!(
		it.net.unheard.iter().any(|(to, out)| {
			*to == 4 && matches!(out, Out::Write { bytes, .. } if bytes == &frame(0, 0))
		}),
		"Track B must deliver historical group 0 to node 4 via fallback peer"
	);
	assert!(
		it.net.unheard.iter().any(|(to, out)| {
			*to == 4 && matches!(out, Out::Write { bytes, .. } if bytes == &frame(10, 0))
		}),
		"Track B must deliver historical group 10 to node 4 via fallback peer"
	);
	assert_eq!(
		it.net.nodes[3].origin.waiting(),
		1,
		"Track B must release its route watch once its fetch completes, leaving only Track A's bridge ticket"
	);
	assert!(it.net.nodes[3].is_idle(audio_at_3), "Track B must be idle after completion");
	close(it.net);
}

/// A fetch-only track (no live `TrackBridge`) releases its route watch with no waiter left across
/// completion, cancellation, and direct track close.
#[test]
fn fetch_only_track_releases_route_watch_on_completion_cancel_and_close() {
	// 1) Completion releases the route watch.
	{
		let mut it = diamond((7, 7));
		let viewer = it.second + 1;
		let audio = it.net.nodes[0].create("room", "cam", "audio", false);
		for key in [0u64, 10, 20] {
			it.net.nodes[0].write(audio, key, &[&frame(key, 0)]);
		}
		it.net.run();
		assert_eq!(it.net.nodes[3].origin.waiting(), 0);

		it.net.holds = (0..8).map(|sub| (it.first, vec![0, 3, sub, 0, 0])).collect();
		it.net.deaf.insert(4);
		it.net.inject(3, viewer, 100, &lite07_bounded_audio_subscribe(10, 20));
		it.net.inject_end(3, viewer, 100);
		it.net.run();

		let audio_at_3 = it.net.nodes[3].origin.number("room", "cam", "audio").unwrap();
		assert_eq!(it.net.nodes[3].origin.waiting(), 1, "in-flight fetch must hold a route watch");

		// Release held stream and let the fetch complete.
		it.net.holds.clear();
		it.net.held.clear();
		it.net.run();

		assert_eq!(it.net.nodes[3].requests(audio_at_3), 0);
		assert_eq!(it.net.nodes[3].origin.waiting(), 0, "completion must release the route watch");
		assert!(it.net.nodes[3].is_idle(audio_at_3));
		close(it.net);
	}

	// 2) Cancellation (`Call::Reset`) releases the route watch.
	{
		let mut it = diamond((7, 7));
		let viewer = it.second + 1;
		let audio = it.net.nodes[0].create("room", "cam", "audio", false);
		for key in [0u64, 10, 20] {
			it.net.nodes[0].write(audio, key, &[&frame(key, 0)]);
		}
		it.net.run();

		it.net.holds = (0..8).map(|sub| (it.first, vec![0, 3, sub, 0, 0])).collect();
		it.net.deaf.insert(4);
		it.net.inject(3, viewer, 100, &lite07_bounded_audio_subscribe(10, 20));
		it.net.run();

		let audio_at_3 = it.net.nodes[3].origin.number("room", "cam", "audio").unwrap();
		assert_eq!(it.net.nodes[3].origin.waiting(), 1, "in-flight fetch must hold a route watch");

		// Downstream peer cancels the subscription before the fetch finishes.
		it.net.inject_reset(3, viewer, 100);
		it.net.run();

		assert_eq!(it.net.nodes[3].requests(audio_at_3), 0);
		assert_eq!(it.net.nodes[3].origin.waiting(), 0, "cancellation must release the route watch");
		assert!(it.net.nodes[3].is_idle(audio_at_3));
		close(it.net);
	}

	// 3) Direct `Track::close` while the fetch is in flight releases the route watch.
	{
		let mut it = diamond((7, 7));
		let viewer = it.second + 1;
		let audio = it.net.nodes[0].create("room", "cam", "audio", false);
		for key in [0u64, 10, 20] {
			it.net.nodes[0].write(audio, key, &[&frame(key, 0)]);
		}
		it.net.run();

		it.net.holds = (0..8).map(|sub| (it.first, vec![0, 3, sub, 0, 0])).collect();
		it.net.deaf.insert(4);
		it.net.inject(3, viewer, 100, &lite07_bounded_audio_subscribe(10, 20));
		it.net.run();

		let audio_at_3 = it.net.nodes[3].origin.number("room", "cam", "audio").unwrap();
		assert_eq!(it.net.nodes[3].origin.waiting(), 1, "in-flight fetch must hold a route watch");

		// Close the track directly while the fetch is still in flight.
		assert!(it.net.nodes[3].close_track(audio_at_3));
		assert_eq!(it.net.nodes[3].origin.waiting(), 0, "close must release the route watch");
		close(it.net);
	}
}

/// Cancelling a non-ranged (`moq-lite-08`) upstream fetch must leave `(conn, sub)` in `parts.ties`
/// until `Errand::Unsubscribe` or `Session::untie` actually releases the session's slab ownership,
/// so `Track::is_idle()` stays `false` if `Track::left` drops the queued unsubscribe before `untie`.
#[test]
fn cancelled_non_ranged_fetch_stays_non_idle_until_session_unties() {
	let mut net = Net::new(3);
	let up = net.link(1, 0, 8, true);
	let down = net.link(2, 1, 7, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	let audio = net.nodes[0].create("room", "cam", "audio", false);
	for key in [0u64, 10, 20] {
		net.nodes[0].write(audio, key, &[&frame(key, 0)]);
	}
	net.run();

	// Stall the upstream moq-lite-08 link so the relay's fetch opens on node 1's upstream session
	// (inserting `(up, sub)` into `parts.ties` with no live TrackBridge) without completing.
	net.stalled.insert(up);
	net.deaf.insert(2);
	net.inject(1, down, 100, &lite07_bounded_audio_subscribe(10, 20));
	net.run();
	let audio_at_1 = net.nodes[1].origin.number("room", "cam", "audio").unwrap();
	assert_eq!(net.nodes[1].requests(audio_at_1), 1);
	assert!(!net.nodes[1].is_idle(audio_at_1));

	// Cancel the downstream fetch (`Call::Reset` -> `Parts::cancel_fetch`) without dispatching
	// `Errand::Unsubscribe` to `up`, then drop queued errands via `Track::left` before `Session::untie`.
	net.nodes[1].reset_pending(down, 100, audio_at_1);
	assert_eq!(net.nodes[1].requests(audio_at_1), 0);
	net.nodes[1].track_left(audio_at_1, up);
	assert!(
		!net.nodes[1].is_idle(audio_at_1),
		"track must remain non-idle while session still holds the cancelled non-ranged fetch tie"
	);

	// Once the upstream session leaves and unties the track, `ties` clears and the track becomes idle.
	net.nodes[1].leave(up);
	assert!(
		net.nodes[1].is_idle(audio_at_1),
		"track must become idle after session.untie releases the tie"
	);
	close(net);
}
