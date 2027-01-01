//! Which tracks a broadcast has, as those who ask are told, over any number of nodes.

mod net;

use moq_host::{Out, Told};
use net::{KIXEL, Net, UNROUTABLE, few};

/// The versions that list tracks.
const INNER: [u64; 3] = [7, 8, KIXEL];

/// A publisher that has a broadcast, a relay, and two that ask.
fn hub() -> Net {
	let mut net = Net::new(4);
	net.link(0, 1, 7, false);
	net.link(2, 1, 7, false);
	net.link(3, 1, 7, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	net
}

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// What someone has to hear, and that more may come.
fn hears(net: &mut Net, at: usize, reader: (u32, usize), news: &[&str]) {
	let (heard, last) = net.nodes[at].news(reader);
	assert_eq!(heard, news, "at {at}");
	assert!(matches!(last, Told::Pending), "at {at}");
}

/// Everyone hears of each track that its publisher made, of either kind, and later only of what changes. Where that comes over the
/// wire, there is one list for all.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn everyone_hears_which_tracks_there_are() {
	let mut net = hub();
	let video = net.nodes[0].create("room", "cam", "video", false);
	net.nodes[0].create_cast("room", "cam", "video", 0);
	let readers = [0, 1, 2, 3].map(|at| (at, net.nodes[at].enumerate("room")));
	net.run();
	let kinds = net.nodes[1].lists.len();
	assert_eq!(kinds, 1);
	for (at, reader) in readers {
		hears(&mut net, at, reader, &["+groups video", "+datagrams video", "="]);
	}
	let audio = net.nodes[0].create("room", "cam", "audio", false);
	net.run();
	for (at, reader) in readers {
		hears(&mut net, at, reader, &["+groups audio"]);
	}
	net.nodes[0].finish(video, None);
	net.nodes[0].with(audio, |track, origin, now| track.quit(origin, now));
	net.run();
	for (at, reader) in readers {
		let (mut heard, _) = net.nodes[at].news(reader);
		heard.sort();
		assert_eq!(heard, ["-groups audio", ".groups video"]);
	}
	// Whoever comes late hears of what is left.
	let late = net.nodes[3].enumerate("room");
	net.run();
	hears(&mut net, 3, late, &["+datagrams video", "="]);
	net.nodes[0].with_cast(video, |cast, _, _| cast.finish());
	net.run();
	hears(&mut net, 2, readers[2].1, &[".datagrams video"]);
	for (at, reader) in readers {
		net.nodes[at].forget(reader);
	}
	net.nodes[3].forget(late);
	net.run();
	for node in &net.nodes {
		assert!(node.lists.values().all(|list| list.is_idle()));
	}
	close(net);
}

/// A list asks nobody for a track, and has none that is only there since someone else did.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_list_never_makes_a_track() {
	let mut net = hub();
	let readers = [0, 2].map(|at| (at, net.nodes[at].enumerate("room")));
	net.run();
	assert!(net.nodes[0].asked().is_empty());
	let (_, video) = (
		net.nodes[3].subscribe("room", "video"),
		net.nodes[3].listen("room", "voice", 0),
	);
	net.run();
	let (number, _) = net.nodes[0].asked()[0];
	net.nodes[0].with(number, |track, origin, now| {
		assert!(track.accept(origin, 0, 0, None, false, now))
	});
	let (number, _) = net.nodes[0].cast_requests[0];
	net.nodes[0].with_cast(number, |cast, origin, _| assert!(cast.accept(origin, 0, 0)));
	net.run();
	for (at, reader) in readers {
		hears(&mut net, at, reader, &["="]);
	}
	net.nodes[3].unlisten(video);
	close(net);
}

/// With the broadcast, its list is over too, once all that came before is told.
#[test]
fn a_list_ends_with_its_broadcast() {
	let mut net = Net::new(3);
	net.link(0, 1, 7, false);
	net.link(2, 1, 7, false);
	let route = net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	let video = net.nodes[0].create("room", "cam", "video", false);
	let readers = [0, 1, 2].map(|at| (at, net.nodes[at].enumerate("room")));
	net.run();
	for (at, reader) in readers {
		hears(&mut net, at, reader, &["+groups video", "="]);
	}
	net.nodes[0].finish(video, None);
	net.nodes[0].origin.end(route);
	net.run();
	for (at, reader) in readers {
		let (heard, last) = net.nodes[at].news(reader);
		assert_eq!(heard, [".groups video"], "at {at}");
		assert!(matches!(last, Told::Finished), "at {at}");
		net.nodes[at].forget(reader);
	}
	close(net);
}

/// Another way takes over once the one before is gone, and whoever listens hears only that the list may lack some until then, and of
/// what is different.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_list_goes_on_over_another_way() {
	for is_told in few([false, true]) {
		let mut net = Net::new(5);
		let first = net.dial(0, 1, &[7], false, 1, None);
		net.dial(0, 2, &[7], false, 9, None);
		net.link(3, 1, 7, true);
		net.link(3, 2, 7, true);
		net.link(4, 3, 7, false);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.run();
		let video = net.nodes[0].create("room", "cam", "video", false);
		net.nodes[0].create("room", "cam", "audio", false);
		let readers = [3, 4].map(|at| (at, net.nodes[at].enumerate("room")));
		net.run();
		for (at, reader) in readers {
			hears(&mut net, at, reader, &["+groups audio", "+groups video", "="]);
		}
		if is_told {
			// It says that it goes, so the other way is there before this one isn't.
			net.nodes[1].goaway(first);
		} else {
			net.cut(first);
		}
		net.run();
		for (at, reader) in readers {
			let (heard, _) = net.nodes[at].news(reader);
			assert!(heard.is_empty() || heard == ["~", "="], "at {at}: {heard:?}");
		}
		net.nodes[0].finish(video, None);
		net.nodes[0].create("room", "cam", "text", false);
		net.run();
		for (at, reader) in readers {
			hears(&mut net, at, reader, &[".groups video", "+groups text"]);
		}
		close(net);
	}
}

/// The same if a peer says of the list that it has no way, and has yet to say so of the broadcast.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_list_that_is_unroutable_goes_on_over_another_way() {
	for inner in few(INNER) {
		let mut net = Net::new(4);
		net.dial(0, 1, &[inner], false, 1, None);
		net.dial(0, 2, &[inner], false, 9, None);
		let near = net.link(3, 1, inner, true);
		net.tapped.insert(near, Vec::new());
		net.link(3, 2, inner, true);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.run();
		net.nodes[0].create("room", "cam", "video", false);
		let reader = net.nodes[3].enumerate("room");
		net.run();
		hears(&mut net, 3, reader, &["+groups video", "="]);
		// The peer answers its latest request.
		let asked = net.tapped[&near].iter().rev().find_map(|it| match it {
			(1, Out::Open { stream }) if stream & 2 == 0 => Some(*stream),
			_ => None,
		});
		let (stream, code) = (asked.expect("a request") ^ 1, UNROUTABLE);
		net.nodes[3].take(near, Out::Reset { stream, code });
		net.run();
		assert!(
			net.nodes[1].lists.values().all(|list| list.is_idle()),
			"it asks the same again"
		);
		net.nodes[0].create("room", "cam", "text", false);
		net.run();
		let (heard, _) = net.nodes[3].news(reader);
		assert!(heard.contains(&"+groups text".to_string()), "{heard:?}");
		close(net);
	}
}

/// A track that its publisher ended is said to be, also if the reader was yet to hear that when its source went.
#[test]
fn an_end_is_still_told_after_the_source_went() {
	let mut net = Net::new(4);
	let first = net.dial(0, 1, &[7], false, 1, None);
	net.dial(0, 2, &[7], false, 9, None);
	net.link(3, 1, 7, true);
	net.link(3, 2, 7, true);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	let video = net.nodes[0].create("room", "cam", "video", false);
	let audio = net.nodes[0].create("room", "cam", "audio", false);
	let reader = net.nodes[3].enumerate("room");
	net.run();
	hears(&mut net, 3, reader, &["+groups audio", "+groups video", "="]);
	net.nodes[0].finish(video, None);
	net.nodes[0].with(audio, |track, origin, now| track.quit(origin, now));
	net.run();
	net.cut(first);
	hears(&mut net, 3, reader, &["-groups audio", ".groups video"]);
	close(net);
}

/// The next source may say that a track ended before it has said all that there is. What it said last of a track counts.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn an_end_counts_before_the_next_source_said_all() {
	const SYNCED: &[u8] = &[4, 0];
	// The kind of the track and its name, and for one that is there what it is.
	let tell = |kind: u8, name: &str| {
		let mut body = vec![0, name.len() as u8];
		body.extend(name.bytes());
		if kind == ADD {
			body.extend([7, 128, 0, 131, 232, 0, 0, 0]);
		}
		[&[kind, body.len() as u8], &body[..]].concat()
	};
	const ADD: u8 = 0;
	const REMOVE: u8 = 1;
	const FINISH: u8 = 2;
	for (said, news) in few([
		(&[ADD, FINISH][..], &[".groups video"][..]),
		(&[ADD, REMOVE], &["-groups video"]),
		(&[ADD, FINISH, ADD], &[]),
		(&[ADD, FINISH, ADD, REMOVE], &["-groups video"]),
		(&[], &["-groups video"]),
	]) {
		let mut net = Net::new(4);
		net.dial(0, 1, &[7], false, 1, None);
		net.dial(0, 2, &[7], false, 9, None);
		let near = net.link(3, 1, 7, true);
		let far = net.link(3, 2, 7, true);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.run();
		net.nodes[0].create("room", "cam", "video", false);
		let reader = net.nodes[3].enumerate("room");
		net.run();
		hears(&mut net, 3, reader, &["+groups video", "="]);
		net.stalled.insert(far);
		net.cut(near);
		// A track that nobody here knew of is of no matter.
		let other = [tell(ADD, "text"), tell(FINISH, "text")].concat();
		net.inject(3, far, 5, &other);
		for kind in said {
			net.inject(3, far, 5, &tell(*kind, "video"));
		}
		net.inject(3, far, 5, SYNCED);
		net.run();
		hears(&mut net, 3, reader, news);
		close(net);
	}
}

/// While there is no way, the list stays as it was, and then changes to what there is by now.
#[test]
fn a_list_waits_for_a_way() {
	let mut net = Net::new(3);
	let first = net.link(0, 1, 7, false);
	net.link(2, 1, 7, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	let video = net.nodes[0].create("room", "cam", "video", false);
	net.nodes[0].create("room", "cam", "audio", false);
	let readers = [1, 2].map(|at| (at, net.nodes[at].enumerate("room")));
	net.run();
	for (at, reader) in readers {
		hears(&mut net, at, reader, &["+groups audio", "+groups video", "="]);
	}
	net.cut(first);
	net.nodes[0].with(video, |track, origin, now| track.quit(origin, now));
	net.run();
	for (at, reader) in readers {
		hears(&mut net, at, reader, &["~"]);
	}
	net.nodes[0].create("room", "cam", "text", false);
	net.link(0, 1, 7, false);
	net.run();
	for (at, reader) in readers {
		hears(&mut net, at, reader, &["-groups video", "+groups text", "="]);
	}
	close(net);
}

/// Nobody lists over a version that has no lists, and whoever asks is told so.
#[test]
fn older_versions_have_no_lists() {
	for version in few(1..7) {
		let mut net = Net::new(3);
		net.link(0, 1, version, false);
		net.link(2, 1, 7, false);
		net.nodes[0].publish("room", "cam", "video");
		net.run();
		let readers = [1, 2].map(|at| (at, net.nodes[at].enumerate("room")));
		net.run();
		for (at, reader) in readers {
			let (heard, last) = net.nodes[at].news(reader);
			assert_eq!(heard, [""; 0], "version {version} at {at}");
			assert!(matches!(last, Told::Failed), "version {version} at {at}");
		}
		close(net);
	}
}

/// A broadcast with more tracks than any stream has room for gets to a peer whole.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_long_list_waits_for_room() {
	const COUNT: usize = if cfg!(miri) { 20 } else { 2000 };
	let mut net = hub();
	for at in 0..COUNT {
		net.nodes[0].create_cast("room", "cam", &format!("{at:0>200}"), 0);
	}
	let reader = net.nodes[2].enumerate("room");
	net.run();
	let (heard, _) = net.nodes[2].news(reader);
	assert_eq!(heard.len(), COUNT + 1);
	assert_eq!(heard.last().unwrap(), "=");
	close(net);
}
