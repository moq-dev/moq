//! What a publisher says of a track and of each frame, which no relay can read, goes on as it is to whoever can have that.

mod net;

use std::collections::BTreeMap;

use moq_host::{End, Got, Out, Since};
use net::raw::Raw;
use net::{KIXEL, Net, moqt};

/// Of the track and of two frames, for a session of moq-lite-08 or kixel-00, where they are no more than bytes.
const OPAQUE: [&[u8]; 3] = [b"\xe1track", b"\xe1one", b"\xe1two"];

/// The same as properties of moq-transport: a codec string, which means the same in each draft, and 0x21, which no draft knows.
const PROPERTIES: [&[u8]; 3] = [b"\x11\x05track\x10\x05TRACK", b"\x11\x03one\x10\x03ONE", b"\x11\x03two\x10\x03TWO"];

fn is_ietf(version: u64) -> bool {
	version != KIXEL && version >= moqt(0)
}

struct Chain {
	net: Net,
	raw: Raw,
	/// The last session of each viewer.
	last: Vec<u64>,
	readers: Vec<Reader>,
}

struct Reader {
	at: usize,
	id: (u32, usize),
	groups: BTreeMap<u64, (Vec<Vec<u8>>, bool)>,
	last: Got,
}

impl Chain {
	/// The publisher is node 0, the relays follow, and the last two nodes are viewers, of which the second comes once all is there.
	fn new(up: u64, between: &[u64], down: u64) -> Self {
		let relays = between.len() + 1;
		let mut net = Net::new(relays + 3);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		for (at, version) in between.iter().enumerate() {
			net.link(at + 2, at + 1, *version, true);
		}
		let raw = Raw::new(&mut net, 1, 0, up, false);
		let last = [1, 2].map(|at| net.link(relays + at, relays, down, false));
		for conn in last {
			net.tapped.insert(conn, Vec::new());
		}
		net.run();
		Self { net, raw, last: last.to_vec(), readers: Vec::new() }
	}

	/// Until nothing more is asked for, either.
	fn run(&mut self) {
		self.net.run();
		while self.raw.answer(&mut self.net) {
			self.net.run();
		}
		for Reader { at, id, groups, last } in &mut self.readers {
			if *last == Got::Finished {
				continue;
			}
			*last = loop {
				match self.net.nodes[*at].poll(*id) {
					Got::Group { key, .. } => {
						groups.insert(key, self.net.nodes[*at].frames(*id, key));
					}
					Got::Dropped { .. } => {}
					got => break got,
				}
			};
		}
		self.net.run();
	}

	fn view(&mut self) {
		let at = self.net.nodes.len() - 2 + self.readers.len();
		let since = if self.readers.is_empty() { Since::Latest } else { Since::Oldest };
		let id = self.net.nodes[at].subscribe_from("room", "video", since, End::None);
		self.readers.push(Reader { at, id, groups: BTreeMap::new(), last: Got::Again });
		self.run();
	}

	/// Two groups for whoever asks, and the end.
	fn publish(&mut self, exts: [&[u8]; 3]) {
		self.raw.ext = exts[0].to_vec();
		self.view();
		let stream = self.raw.wanted(&self.net);
		let frames = vec![(exts[1].to_vec(), b"payload one".to_vec()), (exts[2].to_vec(), b"payload two".to_vec())];
		self.raw.group(&mut self.net, stream, 0, &frames);
		self.run();
		self.raw.group(&mut self.net, stream, 1, &frames);
		self.run();
		self.view();
		self.raw.finish(&mut self.net, stream, 1, &frames);
		self.run();
		// Some versions have no word for the end.
		for _ in 0..12 {
			self.net.wait(1_000_000_000);
			self.run();
		}
	}

	/// All that got to a viewer.
	fn came(&self, viewer: usize) -> Vec<u8> {
		let mut came: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
		for (node, out) in &self.net.tapped[&self.last[viewer]] {
			if let (true, Out::Write { stream, bytes }) = (*node == self.readers[viewer].at, out) {
				came.entry(*stream).or_default().extend(bytes);
			}
		}
		came.into_values().collect::<Vec<_>>().concat()
	}

	/// How often this got to a viewer.
	fn count(&self, viewer: usize, what: &[u8]) -> usize {
		self.came(viewer).windows(what.len()).filter(|it| *it == what).count()
	}

	fn close(mut self) {
		for (at, node) in self.net.nodes.iter_mut().enumerate() {
			assert!(node.close(), "node {at} leaks");
		}
	}
}

const ENDS: &[u64] = if cfg!(miri) { &[8] } else { &[8, KIXEL, moqt(18), moqt(20), moqt(22), moqt(23)] };
const BETWEEN: &[&[u64]] = if cfg!(miri) {
	&[&[KIXEL]]
} else {
	&[&[], &[8], &[KIXEL], &[moqt(20)], &[moqt(23)], &[7], &[KIXEL, KIXEL], &[KIXEL, 8], &[7, KIXEL], &[KIXEL, 6]]
};
const VIEWERS: &[u64] = if cfg!(miri) { &[8] } else { &[8, KIXEL, moqt(18), moqt(20), moqt(22), moqt(23), 7, 6, 3] };

#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn an_ext_goes_on_as_it_is() {
	if let Ok(case) = std::env::var("CASE") {
		let all: Vec<u64> = case.split(',').map(|it| it.parse().unwrap()).collect();
		return check(all[0], &all[1..all.len() - 1], all[all.len() - 1]);
	}
	let mut failed = Vec::new();
	for up in ENDS.iter().copied() {
		for between in BETWEEN.iter().copied() {
			for down in VIEWERS.iter().copied() {
				let run = || check(up, between, down);
				if std::panic::catch_unwind(run).is_err() {
					eprintln!("^ from {up} by {between:?} to {down}");
					failed.push((up, between, down));
				}
			}
		}
	}
	assert!(failed.is_empty(), "{failed:?}");
}

fn check(up: u64, between: &[u64], down: u64) {
	let mut chain = Chain::new(up, between, down);
	let exts = if is_ietf(up) { PROPERTIES } else { OPAQUE };
	chain.publish(exts);
	let ways = || between.iter().copied().chain([down]);
	// None of these has a field for it.
	let is_lost = ways().any(|version| version < 8);
	for viewer in 0..2 {
		let Reader { groups, last, .. } = &chain.readers[viewer];
		assert_eq!(*last, Got::Finished, "viewer {viewer}");
		let frames = [b"payload one".to_vec(), b"payload two".to_vec()].to_vec();
		let mut whole = BTreeMap::from([(0, (frames.clone(), true)), (chain.raw.key(1), (frames, true))]);
		// The second viewer comes after the first group, and has to ask for that.
		let count = if viewer == 1 && down < 5 { 1 } else { 2 };
		whole.retain(|key, _| *key > 0 || count == 2);
		assert_eq!(*groups, whole, "viewer {viewer}");
		for (index, ext) in exts.iter().enumerate() {
			let what = format!("{ext:?} for viewer {viewer}");
			let count = if index == 0 { 1 } else { count };
			if !is_ietf(up) {
				// Only a session of moq-transport has an ext that another one can read.
				let is_there = !is_lost && ways().all(|version| !is_ietf(version));
				assert_eq!(chain.count(viewer, ext) >= count, is_there, "{what}");
				assert_eq!(chain.count(viewer, ext) > 0, is_there, "{what}");
				continue;
			}
			let is_same = ways().all(|version| !is_ietf(version) || version == up);
			let (known, unknown) = ext.split_at(ext.len() / 2);
			// The second one says how far its key is from the one before.
			assert_eq!(chain.count(viewer, known) >= count, !is_lost, "{what}");
			assert_eq!(chain.count(viewer, unknown) >= count, !is_lost && is_same, "{what}");
			assert_eq!(chain.count(viewer, &unknown[2..]) > 0, !is_lost && is_same, "{what}");
		}
	}
	chain.close();
}
