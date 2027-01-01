//! A publisher and a viewer of any two versions, with a relay between them. What the two ends can carry gets through, and what one of
//! them can't is missed in a way that they can say.

mod net;

use moq_host::{End, Finish, Got, Read, Since};
use net::Net;

/// Does this for each pair, and says all of those for which it fails.
fn each(test: impl Fn((u64, u64)) + std::panic::RefUnwindSafe) {
	let mut failed = Vec::new();
	for pair in net::pairs() {
		if std::panic::catch_unwind(|| test(pair)).is_err() {
			failed.push(pair);
		}
	}
	assert!(failed.is_empty(), "from and to: {failed:?}");
}

/// The latest group on.
const LIVE: Since = Since::Live { max_delay: None };

const SECOND: u64 = 1_000_000_000;

struct Chain {
	net: Net,
	up: u64,
	track: u32,
}

impl Chain {
	fn new((up, down): (u64, u64)) -> Self {
		let mut net = Net::new(3);
		let up = net.link(0, 1, up, false);
		net.link(2, 1, down, false);
		let track = net.nodes[0].publish("room", "cam", "video");
		net.run();
		Self { net, up, track }
	}

	fn view(&mut self, since: Since) -> (u32, usize) {
		let reader = self.net.nodes[2].subscribe_from("room", "video", since, End::None);
		self.net.run();
		reader
	}

	/// All that comes, for as long as something may.
	fn drain(&mut self, reader: (u32, usize)) -> Seen {
		let mut seen = Seen::default();
		let mut quiet = 0;
		while quiet < 12 {
			match self.net.nodes[2].poll(reader) {
				Got::Group { key, frame } => {
					let frames = self.frames(reader, key);
					seen.groups.push((key, frame, frames.0, frames.1));
				}
				Got::Dropped { start, end, permanent } => seen.lost.push((start, end, permanent)),
				Got::Pending => {
					quiet += 1;
					self.net.wait(SECOND);
				}
				Got::Again => {}
				last => {
					seen.last = Some(last);
					break;
				}
			}
		}
		seen.groups.sort();
		seen
	}

	/// The frames of a group with the time of each, and whether that is all of them.
	fn frames(&mut self, reader: (u32, usize), key: u64) -> (Vec<(u64, Vec<u8>)>, bool) {
		let mut frames = Vec::new();
		let mut quiet = 0;
		loop {
			let mut bytes = Vec::new();
			match self.net.nodes[2].read(reader, key, &mut bytes) {
				Read::Frame { ts, .. } => frames.push((ts, bytes)),
				Read::End { is_complete, .. } => return (frames, is_complete),
				Read::Pending if quiet < 12 => {
					quiet += 1;
					self.net.wait(SECOND);
				}
				Read::Lost => return (frames, false),
				Read::Pending => panic!("{key} never ends: {frames:?}"),
			}
		}
	}

	fn close(mut self) {
		for (at, node) in self.net.nodes.iter_mut().enumerate() {
			assert!(node.close(), "node {at} leaks");
		}
	}
}

type Frames = Vec<(u64, Vec<u8>)>;

#[derive(Default, Debug)]
struct Seen {
	/// Each group with its first frame, all that came of it, and whether that is whole.
	groups: Vec<(u64, u64, Frames, bool)>,
	lost: Vec<(u64, u64, bool)>,
	last: Option<Got>,
}

impl Seen {
	/// And then this.
	fn add(&mut self, mut then: Seen) {
		self.groups.append(&mut then.groups);
		self.lost.append(&mut then.lost);
		self.last = then.last;
	}
}

/// Whether a node hears from a peer of this version when each frame is. Those of moq-lite-05 and -06 say so, but number their groups, so
/// what comes from them counts as a track without times.
fn is_timed(version: u64) -> bool {
	version >= 7
}

/// Whether one says that there is nothing between two groups.
fn says_gaps(version: u64) -> bool {
	version >= 7
}

/// Whether one can be asked for what is over.
fn has_past(version: u64) -> bool {
	version >= 5
}

/// The two frames of [`net::Node::write`], as they come over these versions. Without times, each is as late as its group.
fn whole(way: (u64, u64), key: u64) -> Frames {
	let is_timed = is_timed(way.0) && is_timed(way.1);
	[b"one", b"two"]
		.iter()
		.enumerate()
		.map(|(at, bytes)| (if is_timed { key + at as u64 } else { key }, bytes.to_vec()))
		.collect()
}

#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn live_groups() {
	each(|way| {
		let mut chain = Chain::new(way);
		let reader = chain.view(LIVE);
		for key in [0, 10, 20] {
			chain.net.nodes[0].write(chain.track, key, &[b"one", b"two"]);
			chain.net.run();
		}
		let seen = chain.drain(reader);
		let expected = [0, 10, 20].map(|key| (key, 0, whole(way, key), true));
		assert_eq!(seen.groups, expected, "{way:?}");
		assert_eq!(seen.last, None, "{way:?}");
		// Only what is proven is said for good.
		for (start, end, permanent) in seen.lost {
			assert!(![0, 10, 20].iter().any(|key| (start..end).contains(key)), "{way:?}: {start}..{end}");
			assert!(!permanent || says_gaps(way.0) && says_gaps(way.1), "{way:?}: {start}..{end}");
		}
		chain.close();
	});
}

#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn the_past() {
	each(|way| {
		let mut chain = Chain::new(way);
		for key in [0, 10, 20] {
			chain.net.nodes[0].write(chain.track, key, &[b"one", b"two"]);
		}
		chain.net.run();
		let reader = chain.view(Since::Oldest);
		let seen = chain.drain(reader);
		let keys: &[u64] = if has_past(way.0) && has_past(way.1) { &[0, 10, 20] } else { &[20] };
		let expected: Vec<_> = keys.iter().map(|key| (*key, 0, whole(way, *key), true)).collect();
		assert_eq!(seen.groups, expected, "{way:?}: {:?}", seen.lost);
		assert_eq!(seen.last, None, "{way:?}");
		if keys.len() == 1 {
			// They may be there, so nobody says that they aren't.
			assert!(seen.lost.iter().any(|it| it.0 == 0 && !it.2), "{way:?}: {:?}", seen.lost);
		}
		chain.close();
	});
}

/// Nobody waits for a group that its publisher doesn't have, and all others come. Whoever reads hears that it lacks one, or at least that
/// this wasn't all.
#[test]
fn a_missing_group() {
	each(|way| {
		let mut chain = Chain::new(way);
		let reader = chain.view(LIVE);
		// Before moq-lite-07 one can only fail the whole subscription for it, so what isn't through by then goes with that.
		let is_at_once = way.0 >= 7 && way.1 >= 7;
		let mut seen = Seen::default();
		for key in [0, 10, 20] {
			match key {
				10 => chain.net.nodes[0].passed(chain.track, key),
				_ => chain.net.nodes[0].write(chain.track, key, &[b"one", b"two"]),
			}
			if !is_at_once {
				chain.net.run();
				seen.add(chain.drain(reader));
			}
		}
		chain.net.nodes[0].finish(chain.track, Some(20));
		chain.net.run();
		seen.add(chain.drain(reader));
		let expected = [0, 20].map(|key| (key, 0, whole(way, key), true));
		assert_eq!(seen.groups, expected, "{way:?}");
		let mut lost = seen.lost.iter().filter(|it| (it.0..it.1).contains(&10));
		assert!(lost.clone().all(|it| !it.2), "{way:?}: {:?}", seen.lost);
		let is_named = lost.next().is_some();
		assert!(
			seen.last == Some(Got::Failed) || seen.last == Some(Got::Finished) && is_named,
			"{way:?}: {:?} without {:?}",
			seen.last,
			seen.lost
		);
		chain.close();
	});
}

#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_clean_end() {
	each(|way| {
		let mut chain = Chain::new(way);
		let reader = chain.view(LIVE);
		chain.net.nodes[0].write(chain.track, 0, &[b"one", b"two"]);
		chain.net.run();
		chain.net.nodes[0].finish(chain.track, Some(0));
		chain.net.run();
		let seen = chain.drain(reader);
		assert_eq!(seen.groups, [(0, 0, whole(way, 0), true)], "{way:?}");
		assert_eq!(seen.last, Some(Got::Finished), "{way:?}: {:?}", seen.lost);
		chain.close();
	});
}

/// What came of a group that is cut gets there, and that it isn't all of it.
#[test]
fn a_cut_group() {
	each(|way| {
		let mut chain = Chain::new(way);
		let reader = chain.view(LIVE);
		let track = chain.track;
		chain.net.nodes[0].append(track, 0, 0, b"one", None);
		chain.net.run();
		assert_eq!(chain.net.nodes[2].poll(reader), Got::Group { key: 0, frame: 0 }, "{way:?}");
		let mut bytes = Vec::new();
		assert!(matches!(chain.net.nodes[2].read(reader, 0, &mut bytes), Read::Frame { .. }), "{way:?}");
		assert_eq!(bytes, b"one", "{way:?}");
		chain.net.nodes[0].with(track, |track, _, now| track.end(0, Finish::Cut, now));
		chain.net.run();
		// A publisher that gives a group up ends its stream. Since moq-lite-07 that says that it isn't whole, and before nobody can tell.
		let is_whole = way.0 >= 7 && way.1 < 7;
		assert_eq!(chain.frames(reader, 0), (vec![], is_whole), "{way:?}");
		// The track goes on.
		chain.net.nodes[0].write(track, 10, &[b"one", b"two"]);
		chain.net.run();
		let seen = chain.drain(reader);
		assert_eq!(seen.groups, [(10, 0, whole(way, 10), true)], "{way:?}");
		assert_eq!(seen.last, None, "{way:?}");
		chain.close();
	});
}

/// Whoever reads hears that the way to the publisher is gone, and goes on once there is another one.
#[test]
fn a_cut_session() {
	each(|way| {
		let mut chain = Chain::new(way);
		let reader = chain.view(LIVE);
		chain.net.nodes[0].write(chain.track, 0, &[b"one", b"two"]);
		chain.net.run();
		chain.net.cut(chain.up);
		let seen = chain.drain(reader);
		assert_eq!(seen.groups, [(0, 0, whole(way, 0), true)], "{way:?}");
		assert_ne!(seen.last, Some(Got::Finished), "{way:?}");
		chain.net.nodes[2].unsubscribe(reader);
		chain.net.link(0, 1, way.0, false);
		chain.net.run();
		let reader = chain.view(LIVE);
		chain.net.nodes[0].write(chain.track, 10, &[b"one", b"two"]);
		chain.net.run();
		let seen = chain.drain(reader);
		assert_eq!(seen.groups.last(), Some(&(10, 0, whole(way, 10), true)), "{way:?}: {seen:?}");
		chain.close();
	});
}
