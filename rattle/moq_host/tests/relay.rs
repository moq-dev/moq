//! A publisher, a relay and a subscriber, over every version of moq-lite below 8.

mod net;

use moq_host::{End, Got, Out, Request, Since};
use net::{KIXEL, Net, few, moqt};

/// A publisher, a relay and a subscriber.
fn chain(version: u64) -> Net {
	let mut net = Net::new(3);
	net.link(0, 1, version, false);
	net.link(2, 1, version, false);
	net
}

fn close(mut net: Net) {
	for (at, node) in net.nodes.iter_mut().enumerate() {
		assert!(node.close(), "node {at} leaks");
	}
}

/// Every group goes through whole, and as it comes.
fn groups(version: u64) {
	let mut net = chain(version);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	assert_eq!(net.nodes[2].poll(reader), Got::Pending);
	for key in [0, 10, 20] {
		net.nodes[0].write(track, key, &[b"one", b"two"]);
		net.run();
		let mut empty = key.saturating_sub(9);
		let group = loop {
			match net.nodes[2].poll(reader) {
				// Only since version 7 does anyone say that there is nothing between two groups, and not all of it at once. Before that
				// it may come after the group.
				Got::Dropped { start, end, permanent } => {
					assert!(
						![0, 10, 20].iter().any(|key| (start..end).contains(key)),
						"{start}..{end} is no gap"
					);
					assert_eq!(permanent, version >= 7);
					if start <= empty {
						empty = empty.max(end);
					}
				}
				got => break got,
			}
		};
		// A group of version 8 says itself which one is before it.
		if version == 7 {
			assert_eq!(empty, key);
		}
		assert_eq!(group, Got::Group { key, frame: 0 });
		assert_eq!(net.nodes[2].frames(reader, key).0, [b"one", b"two"]);
		assert!(matches!(
			net.nodes[2].poll(reader),
			Got::Pending | Got::Dropped { permanent: false, .. }
		));
	}
	close(net);
}

/// A second reader costs the publisher nothing, and the last one to go ends the subscription.
fn shared(version: u64) {
	let mut net = Net::new(4);
	net.link(0, 1, version, false);
	net.link(2, 1, version, false);
	net.link(3, 1, version, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let readers = [
		(2, net.nodes[2].subscribe("room", "video")),
		(3, net.nodes[3].subscribe("room", "video")),
	];
	net.run();
	net.nodes[0].write(track, 0, &[b"one"]);
	net.run();
	for (at, reader) in readers {
		assert_eq!(net.nodes[at].poll(reader), Got::Group { key: 0, frame: 0 });
		assert_eq!(net.nodes[0].requests(track), 1);
		net.nodes[at].unsubscribe(reader);
		net.run();
	}
	assert_eq!(net.nodes[0].requests(track), 0);
	close(net);
}

/// The end of a track gets to those that read it.
fn end(version: u64) {
	let mut net = chain(version);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	net.nodes[0].write(track, 0, &[b"one"]);
	net.nodes[0].finish(track, Some(0));
	net.run();
	assert_eq!(net.nodes[2].poll(reader), Got::Group { key: 0, frame: 0 });
	if version < 5 {
		// Only a subscription that ends says so, and its last groups may come after that.
		net.wait(1_000_000_000);
		net.wait(1_000_000_000);
	}
	assert_eq!(net.nodes[2].poll(reader), Got::Finished);
	close(net);
}

/// Someone who comes late and wants all of it gets that by a fetch, and then goes on with what is live.
fn late(version: u64) {
	let mut net = chain(version);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	for key in [0, 10, 20] {
		net.nodes[0].write(track, key, &[b"one", b"two"]);
	}
	net.run();
	let reader = net.nodes[2].subscribe_from("room", "video", Since::Oldest, End::None);
	net.run();
	let (mut had, mut lost) = (Vec::new(), Vec::new());
	loop {
		match net.nodes[2].poll(reader) {
			Got::Group { key, .. } => {
				assert_eq!(
					net.nodes[2].frames(reader, key),
					(vec![b"one".to_vec(), b"two".to_vec()], true)
				);
				had.push(key);
			}
			Got::Dropped { start, end, permanent } => lost.push((start, end, permanent)),
			Got::Pending => break,
			got => panic!("{got:?} after {had:?}"),
		}
		net.run();
	}
	had.sort();
	if version < 5 {
		// They can't fetch.
		assert_eq!((had, lost), (vec![20], vec![(0, 20, false)]));
	} else {
		// There are keys between, which older versions can't say are empty.
		lost.retain(|it| !it.2);
		assert_eq!(had, [0, 10, 20]);
		assert_eq!(lost.is_empty(), version >= 7, "{lost:?}");
	}
	close(net);
}

/// A session that is cut gives all of its things back, on both sides.
fn cut(version: u64) {
	let mut net = Net::new(3);
	let up = net.link(0, 1, version, false);
	let down = net.link(2, 1, version, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	net.nodes[0].write(track, 0, &[b"one"]);
	net.run();
	assert_eq!(net.nodes[2].poll(reader), Got::Group { key: 0, frame: 0 });
	net.cut(down);
	assert_eq!(net.nodes[0].requests(track), 0);
	net.cut(up);
	close(net);
}

/// A frame that is more than a stream takes at once.
fn big(version: u64) {
	let mut net = chain(version);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	let frame = vec![7; 200_000];
	net.nodes[0].write(track, 0, &[&frame, b"two"]);
	net.nodes[0].finish(track, Some(0));
	net.run();
	assert_eq!(net.nodes[2].poll(reader), Got::Group { key: 0, frame: 0 });
	assert_eq!(net.nodes[2].frames(reader, 0).0, [frame, b"two".to_vec()]);
	close(net);
}

/// Someone who changed their mind before the session was asked leaves nothing behind.
fn unasked(version: u64) {
	let mut net = chain(version);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let number = net.nodes[2].change_mind("room", "video");
	net.run();
	assert!(net.nodes[2].is_idle(number));
	assert_eq!(net.nodes[0].requests(track), 0);
	// The next one gets all of it.
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	net.nodes[0].write(track, 0, &[b"one"]);
	net.run();
	assert_eq!(net.nodes[2].poll(reader), Got::Group { key: 0, frame: 0 });
	close(net);
}

/// Everybody who asks for a track that isn't there is told so.
fn missing(version: u64) {
	let mut net = Net::new(4);
	net.link(0, 1, version, false);
	net.link(2, 1, version, false);
	net.link(3, 1, version, false);
	net.nodes[0].publish("room", "cam", "video");
	net.run();
	let readers = [2, 3].map(|at| (at, net.nodes[at].subscribe("room", "none")));
	net.run();
	let asked = net.nodes[0].asked();
	let [(number, Request::Make)] = asked[..] else {
		panic!("{asked:?}")
	};
	net.nodes[0].with(number, |track, origin, now| track.refuse(origin, now));
	net.run();
	net.nodes[0].refuse_all();
	net.run();
	for (at, reader) in readers {
		assert_eq!(net.nodes[at].poll(reader), Got::Failed);
		net.nodes[at].unsubscribe(reader);
	}
	net.run();
	close(net);
}

/// The streams of a peer may come before that says who it is.
fn reordered(version: u64) {
	let mut net = Net::new(3);
	net.is_reordered = true;
	net.link(0, 1, version, false);
	net.link(2, 1, version, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.run();
	let reader = net.nodes[2].subscribe("room", "video");
	net.run();
	net.nodes[0].write(track, 0, &[b"one"]);
	net.run();
	assert_eq!(net.nodes[2].poll(reader), Got::Group { key: 0, frame: 0 });
	close(net);
}

macro_rules! versions {
	($($(#[$when:meta])? $name:ident = $version:expr),*) => {$(
		$(#[$when])?
		mod $name {
			#[allow(unused_imports)]
			use super::{KIXEL, moqt};

			#[test]
			#[cfg_attr(miri, ignore = "others reach its code")]
			fn groups() {
				super::groups($version);
			}
			#[test]
			#[cfg_attr(miri, ignore = "others reach its code")]
			fn shared() {
				super::shared($version);
			}
			#[test]
			fn end() {
				super::end($version);
			}
			#[test]
			fn late() {
				super::late($version);
			}
			#[test]
			#[cfg_attr(miri, ignore = "others reach its code")]
			fn cut() {
				super::cut($version);
			}
			#[test]
			#[cfg_attr(miri, ignore = "others reach its code")]
			fn unasked() {
				super::unasked($version);
			}
			#[test]
			fn missing() {
				super::missing($version);
			}
			#[test]
			#[cfg_attr(miri, ignore = "others reach its code")]
			fn reordered() {
				super::reordered($version);
			}
			#[test]
			#[cfg_attr(miri, ignore = "as slow as its frame is long")]
			fn big() {
				super::big($version);
			}
		}
	)*};
}

// Miri is slow, so it has one that can't fetch and one of each kind that can. Nearly all other tests have moq-lite-07, and those of
// links are in `pairs.rs`. It skips each test that adds next to nothing to the code that the others reach.
versions!(
	#[cfg(not(miri))] lite_01 = 1,
	lite_02 = 2,
	#[cfg(not(miri))] lite_03 = 3,
	#[cfg(not(miri))] lite_04 = 4,
	#[cfg(not(miri))] lite_05 = 5,
	lite_06 = 6,
	#[cfg(not(miri))] lite_07 = 7,
	lite_08 = 8,
	#[cfg(not(miri))] kixel_00 = KIXEL,
	moqt_18 = moqt(18),
	#[cfg(not(miri))] moqt_20 = moqt(20),
	#[cfg(not(miri))] moqt_22 = moqt(22),
	#[cfg(not(miri))] moqt_23 = moqt(23)
);

/// Without tokens, a peer may do what the host says, and nothing before that.
#[test]
fn a_peer_without_tokens_gets_what_it_is_given() {
	for version in few((1..=6).rev()) {
		let mut net = Net::new(3);
		net.link(0, 1, version, false);
		net.nodes[0].publish("room/a", "cam", "video");
		net.nodes[0].publish("room/b", "cam", "video");
		net.nodes[1].admits = Some((Vec::new(), vec!["room/b".into()]));
		net.link(2, 1, version, false);
		let viewer = &mut net.nodes[2];
		assert_eq!(viewer.origin.latest_number("room/a", "video"), None);
		assert!(viewer.origin.latest_number("room/b", "video").is_some());
		// Nor may it publish.
		viewer.publish("other", "cam", "video");
		net.run();
		assert_eq!(net.nodes[1].origin.latest_number("other", "video"), None);
		close(net);

		let mut net = Net::new(2);
		net.nodes[1].admits = None;
		net.link(0, 1, version, false);
		net.nodes[0].publish("room", "cam", "video");
		net.run();
		assert_eq!(net.nodes[1].origin.latest_number("room", "video"), None);
		close(net);
	}
}

/// Everybody who asks what a track is, and nothing else, is told so when its publisher goes away without an answer.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn everybody_who_asks_what_a_track_is_gets_an_answer() {
	let mut net = Net::new(5);
	let up = net.link(0, 1, 7, false);
	let conns = [2, 3, 4].map(|at| (at, net.link(at, 1, 7, false)));
	net.nodes[0].publish("room", "cam", "video");
	net.run();
	net.deaf = [0, 2, 3, 4].into();
	for (_, conn) in conns {
		// TRACK, on the first stream of each that is free.
		net.inject(1, conn, 4, b"\x06\x11\x04room\x03cam\0\0\x05video");
	}
	net.run();
	let refusals = |net: &Net| {
		let is_refusal = |out: &Out| matches!(out, Out::Reset { stream: 5, .. });
		conns.map(|(at, _)| {
			net.unheard
				.iter()
				.filter(|(to, out)| *to == at && is_refusal(out))
				.count()
		})
	};
	assert_eq!(refusals(&net), [0; 3]);
	net.cut(up);
	// It may come back for a while.
	for _ in 0..60 {
		net.wait(1_000_000_000);
	}
	assert_eq!(refusals(&net), [1; 3]);
	close(net);
}

/// A session gets to its end though the tracks that it has something of are gone.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_session_ends_after_its_tracks() {
	for version in 1..=7 {
		let mut net = chain(version);
		net.nodes[0].publish("room", "cam", "video");
		net.run();
		let reader = net.nodes[2].subscribe("room", "video");
		net.run();
		assert!(net.nodes[2].lose_track(1, reader));
		close(net);
	}
	let mut net = Net::new(3);
	net.link(0, 1, 7, false);
	let conn = net.link(2, 1, 7, false);
	net.nodes[0].publish("room", "cam", "video");
	net.run();
	net.inject(1, conn, 4, b"\x06\x11\x04room\x03cam\0\0\x05video");
	assert!(net.nodes[1].end_before_act(conn));
	close(net);
}

/// What peers want while there is no way to it is held no longer than their subscriptions.
#[test]
fn what_waits_for_a_way_goes_with_whoever_wants_it() {
	let mut net = Net::new(3);
	let up = net.link(0, 1, 7, false);
	let down = net.link(2, 1, 7, false);
	let track = net.nodes[0].publish("room", "cam", "video");
	net.nodes[0].write(track, 0, &[b"one"]);
	net.nodes[0].write(track, 10, &[b"two"]);
	net.run();
	let live = net.nodes[2].subscribe("room", "video");
	net.run();
	let relayed = net.nodes[1].origin.number("room", "cam", "video").unwrap();
	net.cut(up);
	net.nodes[2].unsubscribe(live);
	net.run();
	assert!(net.nodes[1].is_idle(relayed));
	net.deaf = [2].into();
	let streams = (0..20).map(|at| 100 + at * 4);
	for (id, stream) in streams.clone().enumerate() {
		// SUBSCRIBE to all groups before 10, of which the relay has none.
		let mut bytes = b"\x02\x1a\0\x04room\x03cam\0\0\x05video\x01\x80\x01\0\x02\x0a\0\0".to_vec();
		bytes[2] = 20 + id as u8;
		net.inject(1, down, stream, &bytes);
	}
	net.run();
	assert!(!net.nodes[1].is_idle(relayed));
	assert_eq!(net.nodes[1].requests(relayed), 20);
	for stream in streams {
		net.inject_reset(1, down, stream);
	}
	net.run();
	assert!(net.nodes[1].is_idle(relayed));
	close(net);
}

/// What tokens allow may depend on the path that a client asks for.
#[test]
fn a_token_comes_with_the_path() {
	let mut net = Net::new(2);
	net.deaf = [0, 1].into();
	let conn = net.link(0, 1, 7, false);
	net.deaf.clear();
	net.inject(1, conn, 2, b"\x01\x0a\x02\x02\x05/room\x08\0");
	net.inject(1, conn, 0, b"\x07\x01\0");
	net.deaf = [0].into();
	net.run();
	assert_eq!(net.nodes[1].paths, [Some("/room".to_string())]);
}

/// A token that is presented before the peers agreed on a version isn't lost.
#[test]
fn a_token_waits_for_the_version() {
	let mut net = Net::new(2);
	net.dial(0, 1, &[7, 6], false, 1, Some(b"secret"));
	assert_eq!(net.nodes[1].tokens, [b"".to_vec(), b"secret".to_vec()]);
	close(net);
}

/// Whoever names no identity gets the publisher that the routes prefer, however the two are called.
#[test]
fn the_best_publisher_is_the_latest() {
	for (best, standby) in [("a", "b"), ("b", "a")] {
		let mut net = Net::new(3);
		net.dial(0, 1, &[7], false, 1, None);
		net.dial(2, 1, &[7], false, 1000, None);
		net.nodes[0].publish("room", best, "video");
		net.nodes[2].publish("room", standby, "video");
		net.run();
		let origin = &mut net.nodes[1].origin;
		assert_eq!(
			origin.latest_number("room", "video"),
			origin.number("room", best, "video")
		);
		close(net);
	}
}

/// Read back the edge's actual claims. Even a directly connected legacy publisher could be a relay.
#[test]
fn a_path_is_known_only_across_reporting_versions() {
	for &version in net::VERSIONS {
		let mut net = Net::new(4);
		let first = net.link(0, 1, version, false);
		let trunk = net.link(1, 2, 8, false);
		let edge = net.link(3, 2, KIXEL, false);
		net.paths.insert(edge, Vec::new());
		net.baseline(1, first, Some(7));
		net.baseline(2, trunk, Some(30));
		net.nodes[0].publish("room", "cam", "video");
		net.run();
		let reports = matches!(version, 8 | KIXEL);
		let expected = if reports { (Some(2), Some(37)) } else { (None, None) };
		assert_eq!(net.paths[&edge], [expected], "version {version}");
		if reports {
			for (ms, sum) in [(Some(0), Some(30)), (None, None), (Some(90), Some(120))] {
				net.paths.get_mut(&edge).unwrap().clear();
				net.baseline(1, first, ms);
				net.run();
				assert_eq!(net.paths[&edge], [(Some(2), sum)], "version {version}");
			}
		}
		close(net);
	}
}
