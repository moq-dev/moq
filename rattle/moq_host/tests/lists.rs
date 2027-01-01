//! Which tracks a broadcast has, as whoever asks over any version is told.

mod net;

use moq_host::Told;
use net::{KIXEL, Net, few, moqt};

/// The versions that list the tracks of a broadcast.
const LISTING: [u64; 3] = [KIXEL, 8, 7];

fn hub(up: u64, down: u64) -> Net {
	let mut net = Net::new(4);
	net.link(0, 1, up, false);
	net.link(2, 1, down, false);
	net.link(3, 1, down, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	net
}

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// Everyone hears of each track, of either kind, and later only of what changes, and that is the same over every version that has lists.
#[test]
fn everyone_hears_which_tracks_there_are() {
	for (up, down) in few(LISTING.iter().flat_map(|up| LISTING.map(|down| (*up, down)))) {
		let what = format!("{up} {down}");
		let mut net = hub(up, down);
		let video = net.nodes[0].create("room", "cam", "video", false);
		let voice = net.nodes[0].create_cast("room", "cam", "video", 0);
		let readers = [2, 3].map(|at| (at, net.nodes[at].enumerate("room")));
		net.run();
		assert_eq!(net.nodes[1].lists.len(), 1, "{what}: one for both");
		let expect = |net: &mut Net, expected: &[&str]| {
			for (at, reader) in readers {
				let (mut heard, last) = net.nodes[at].news(reader);
				heard.sort();
				assert_eq!(heard, expected, "{what} at {at}");
				assert!(matches!(last, Told::Pending), "{what} at {at}");
			}
		};
		expect(&mut net, &["+datagrams video", "+groups video", "="]);
		let audio = net.nodes[0].create("room", "cam", "audio", false);
		net.run();
		expect(&mut net, &["+groups audio"]);
		net.nodes[0].finish(video, None);
		net.nodes[0].with(audio, |track, origin, now| track.quit(origin, now));
		net.run();
		expect(&mut net, &["-groups audio", ".groups video"]);
		net.nodes[0].with_cast(voice, |cast, _, _| cast.finish());
		net.run();
		expect(&mut net, &[".datagrams video"]);
		for (at, reader) in readers {
			net.nodes[at].forget(reader);
		}
		net.run();
		assert!(net.nodes.iter().all(|node| node.lists.values().all(|list| list.is_idle())), "{what}");
		close(net);
	}
}

/// With the broadcast, its list is over too, once all that came before is told.
#[test]
fn a_list_ends_with_its_broadcast() {
	for (up, down) in few(LISTING.iter().flat_map(|up| LISTING.map(|down| (*up, down)))) {
		let what = format!("{up} {down}");
		let mut net = Net::new(3);
		net.link(0, 1, up, false);
		net.link(2, 1, down, false);
		let route = net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.run();
		let video = net.nodes[0].create("room", "cam", "video", false);
		let reader = net.nodes[2].enumerate("room");
		net.run();
		assert_eq!(net.nodes[2].news(reader).0, ["+groups video", "="], "{what}");
		net.nodes[0].finish(video, None);
		net.nodes[0].origin.end(route);
		net.run();
		let (heard, last) = net.nodes[2].news(reader);
		assert_eq!(heard, [".groups video"], "{what}");
		assert!(matches!(last, Told::Finished), "{what}");
		close(net);
	}
}

/// A broadcast with more tracks than any stream has room for gets to a peer whole.
#[test]
fn a_long_list_waits_for_room() {
	const COUNT: usize = if cfg!(miri) { 20 } else { 2000 };
	for (up, down) in few(LISTING.iter().flat_map(|up| LISTING.map(|down| (*up, down)))) {
		let mut net = hub(up, down);
		for at in 0..COUNT {
			net.nodes[0].create_cast("room", "cam", &format!("{at:0>200}"), 0);
		}
		let reader = net.nodes[2].enumerate("room");
		net.run();
		let (heard, _) = net.nodes[2].news(reader);
		assert_eq!(heard.len(), COUNT + 1, "{up} {down}");
		assert_eq!(heard.last().unwrap(), "=", "{up} {down}");
		close(net);
	}
}

/// Nobody lists over a version that has no lists, on either side of a relay, and whoever asks is told so.
#[test]
fn a_version_without_lists_says_so() {
	for other in few([moqt(18), moqt(20), moqt(22), moqt(23), 6, 5, 4, 3, 2, 1]) {
		for (up, down) in few(LISTING).flat_map(|version| [(other, version), (version, other)]) {
			let mut net = hub(up, down);
			net.nodes[0].create("room", "cam", "video", false);
			let reader = net.nodes[2].enumerate("room");
			net.run();
			let (heard, last) = net.nodes[2].news(reader);
			assert_eq!(heard, [""; 0], "{up} {down}");
			assert!(matches!(last, Told::Failed), "{up} {down}");
			close(net);
		}
	}
}
