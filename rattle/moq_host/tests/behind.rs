//! What a subscription of moq-transport gets of the groups that were over before it came, each on a stream of its own.

mod net;

use std::collections::BTreeMap;

use moq_host::Out;
use net::{Net, moqt};

/// A publisher of these groups of two frames each, and a relay with whoever asks it by hand, which has nothing of them yet.
fn relay(keys: &[u64]) -> (Net, u64, u64) {
	let mut net = Net::new(3);
	let up = net.link(1, 0, 8, false);
	let raw = net.link(2, 1, moqt(22), false);
	let track = net.nodes[0].publish("room", "cam", "video");
	for key in keys {
		net.nodes[0].write(track, *key, &[frame(*key, 'a').as_bytes(), frame(*key, 'b').as_bytes()]);
	}
	net.run();
	net.deaf = [2].into();
	(net, up, raw)
}

fn frame(key: u64, part: char) -> String {
	format!("<{key}{part}>")
}

/// A SUBSCRIBE for all groups from the first one on, and these parameters besides.
fn subscribe(more: &[u8]) -> Vec<u8> {
	let body = [&b"\x02\x01\x04room\x05video"[..], &[1 + !more.is_empty() as u8, 0x21, 2, 0, 0], more].concat();
	[&[3, 0, body.len() as u8][..], &body].concat()
}

/// How often something came, over any stream.
fn count(net: &Net, what: &str) -> usize {
	let all: Vec<u8> = net
		.unheard
		.iter()
		.filter_map(|(_, out)| if let Out::Write { bytes, .. } = out { Some(bytes.clone()) } else { None })
		.flatten()
		.collect();
	times(&all, what)
}

fn times(all: &[u8], what: &str) -> usize {
	all.windows(what.len()).filter(|it| *it == what.as_bytes()).count()
}

fn close(mut net: Net, raw: u64) {
	net.cut(raw);
	net.wait(1_000_000_000);
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// A fill brings what it names and no more, so all else that the subscription asks for comes with that.
#[test]
fn a_fill_takes_nothing_from_the_subscription() {
	// FILL_PARAMETERS with a filter of its own, or an order that a fill can't have.
	let from = |start: u8, object: u8| vec![2, 5, 1, 0x21, 2, start, object];
	let range = |start: u8, last: u8| vec![2, 6, 1, 0x21, 3, start, 0, last - start];
	let descending = vec![2, 3, 1, 0x22, 2];
	// What each has, and what the subscription has.
	let all = &[0, 10, 20, 30][..];
	let cases: [(_, &[u8], &[u8]); 10] = [
		(range(0, 10), &[0, 10], &[20, 30]),
		(range(10, 10), &[10], &[0, 20, 30]),
		(range(10, 20), &[10, 20], &[0, 30]),
		// That ends with what there is of the live group, which goes on with the subscription.
		(range(0, 30), all, &[30]),
		(from(0, 0), all, &[]),
		(from(20, 0), &[20, 30], &[0, 10]),
		(vec![2, 1, 0], all, &[]),
		(descending, &[], all),
		(vec![], &[], all),
		// It has none of the first group from there on, so that comes whole with the subscription.
		(from(10, 11), &[20, 30], &[0, 10]),
	];
	for (fill, filled, rest) in net::few(cases) {
		let (mut net, _, raw) = relay(&[0, 10, 20, 30]);
		net.inject(1, raw, 100, &subscribe(&fill));
		net.run();
		let mut streams: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
		for (_, out) in &net.unheard {
			if let Out::Write { stream, bytes } = out {
				streams.entry(*stream).or_default().extend(bytes);
			}
		}
		// The stream of a fill starts with the type of a FETCH.
		let (fills, groups): (Vec<_>, Vec<_>) = streams.into_values().partition(|bytes| bytes[0] == 5);
		for (streams, keys) in [(fills, filled), (groups, rest)] {
			for key in all {
				for part in ['a', 'b'] {
					let count: usize = streams.iter().map(|bytes| times(bytes, &frame(*key as u64, part))).sum();
					assert_eq!(count, keys.contains(key) as usize, "{key}{part} of {keys:?} with {fill:?}");
				}
			}
		}
		close(net, raw);
	}
}

/// One that its source is slow with holds back none of the others.
#[test]
fn a_late_group_holds_none_back() {
	let (mut net, up, raw) = relay(&[0, 10, 20, 30]);
	// The stream of the first group, which the relay fetches. moq-lite-07 would hand on the others after it.
	net.holds = vec![(up, vec![5, 2, 0, 0, 0, 0])];
	net.inject(1, raw, 100, &subscribe(&[]));
	net.run();
	assert_eq!(net.held.len(), 1);
	assert_eq!([0, 10, 20, 30].map(|key| count(&net, &frame(key, 'b'))), [0, 1, 1, 1]);
	(net.holds, net.held) = Default::default();
	net.run();
	assert_eq!([0, 10, 20, 30].map(|key| count(&net, &frame(key, 'b'))), [1; 4]);
	close(net, raw);
}

/// Nor does one that the peer reads no more of, and it gets the rest of that once it does again.
#[test]
#[cfg_attr(miri, ignore = "as slow as its frames are long")]
fn an_unread_group_holds_none_back() {
	let mut net = Net::new(2);
	let raw = net.link(1, 0, moqt(22), false);
	let track = net.nodes[0].publish("room", "cam", "video");
	let long = vec![b'.'; 30_000];
	let last = b"<the last>";
	net.nodes[0].write(track, 0, &[b"<the first>", &long, &long, &long, &long, last]);
	for key in [10, 20, 30] {
		net.nodes[0].write(track, key, &[frame(key, 'a').as_bytes(), frame(key, 'b').as_bytes()]);
	}
	net.run();
	net.deaf = [1].into();
	net.nodes[0].clogs = Some(b"<the first>".to_vec());
	net.inject(0, raw, 100, &subscribe(&[]));
	net.run();
	assert!(!net.nodes[0].clogged.is_empty());
	assert_eq!(count(&net, "<the last>"), 0);
	assert_eq!([10, 20, 30].map(|key| count(&net, &frame(key, 'b'))), [1; 3]);
	net.nodes[0].unclog();
	net.run();
	assert_eq!(count(&net, "<the last>"), 1);
	assert!(count(&net, ".") >= 4 * long.len());
	close(net, raw);
}
