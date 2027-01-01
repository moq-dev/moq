//! Datagram tracks, over sessions that have a subscription for them and over those that have them beside the groups.

mod net;

use moq_host::{Caught, Got, Out, Request, Wrote};
use net::{KIXEL, Net, UNROUTABLE, few, moqt};

/// The versions with datagrams.
const VERSIONS: [u64; 9] = [5, 6, 7, 8, KIXEL, moqt(18), moqt(20), moqt(22), moqt(23)];

/// Those of which one source can take over from another.
const INNER: [u64; 3] = [7, 8, KIXEL];

/// What the way from the publisher to the relay speaks, and that from there to the subscribers.
fn ways() -> impl Iterator<Item = (u64, u64)> {
	few(VERSIONS
		.into_iter()
		.rev()
		.flat_map(|up| VERSIONS.into_iter().rev().map(move |down| (up, down))))
}

/// A publisher that has a broadcast and none of its tracks yet, a relay, and two subscribers.
fn hub((up, down): (u64, u64)) -> Net {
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

/// A node with only datagrams of a name says so to whoever wants its groups.
fn refuse_groups(net: &mut Net) {
	for (number, request) in net.nodes[0].asked() {
		if request == Request::Make {
			net.nodes[0].with(number, |track, origin, now| track.refuse(origin, now));
		}
	}
	net.run();
}

/// Lets both hops wait for what may yet come after an end. moq-lite-05 has one publisher that names the last and one that names what
/// comes after it, so each node waits for one more. One of moq-transport that says it opened no streams may not have counted them, so
/// each node waits for these for 5 seconds.
fn outlast(net: &mut Net) {
	for _ in 0..12 {
		net.wait(1_000_000_000);
	}
}

fn send(net: &mut Net, number: u32, ts: u64, bytes: &[u8]) {
	assert_eq!(net.nodes[0].send_datagram(number, ts, bytes), Wrote::Kept);
	net.run();
}

/// Every datagram gets to each reader once, with its time, and so does the end.
#[test]
fn datagrams_get_to_every_reader() {
	for way in ways() {
		let mut net = hub(way);
		let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
		let readers = [2, 3].map(|at| (at, net.nodes[at].listen("room", "voice", 3)));
		net.run();
		refuse_groups(&mut net);
		assert_eq!(net.nodes[0].casts[&number].demand(), Some(3), "{way:?}");
		let sent: [(u64, &[u8]); 3] = [(1, b"one"), (2, b""), (10, &[7; 1100])];
		for (ts, bytes) in sent {
			send(&mut net, number, ts, bytes);
			for (at, reader) in readers {
				let caught = net.nodes[at].catch(reader);
				assert_eq!(caught, (vec![(ts, bytes.to_vec())], Caught::Pending), "{way:?} at {at}");
			}
		}
		// The way back: the most that anyone wants it.
		let (at, reader) = readers[0];
		net.nodes[at].with_cast(reader.0, |cast, _, _| cast.retune(reader.1, 9, None));
		net.run();
		assert_eq!(net.nodes[0].casts[&number].demand(), Some(9), "{way:?}");
		net.nodes[0].with_cast(number, |cast, _, _| cast.finish());
		net.run();
		outlast(&mut net);
		for (at, reader) in readers {
			assert_eq!(
				net.nodes[at].catch(reader),
				(vec![], Caught::Finished),
				"{way:?} at {at}"
			);
			net.nodes[at].unlisten(reader);
		}
		net.run();
		assert_eq!(net.nodes[0].casts[&number].demand(), None, "{way:?}");
		close(net);
	}
}

/// moq-lite-07 says how fast the times go, and older versions only number them.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_datagram_track_says_what_it_is() {
	let mut net = hub((7, 7));
	net.nodes[0].create_cast("room", "cam", "voice", 48_000);
	let reader = net.nodes[2].listen("room", "voice", 0);
	assert_eq!(net.nodes[2].casts[&reader.0].info(), None);
	net.run();
	let info = net.nodes[2].casts[&reader.0].info().expect("an answer");
	assert_eq!((info.priority, info.timescale), (0, 48_000));
	close(net);
}

/// One that is longer than any session sends isn't taken, and hurts nothing else.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_datagram_that_is_too_long_is_not_sent() {
	let mut net = hub((7, 7));
	let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
	let reader = net.nodes[2].listen("room", "voice", 0);
	net.run();
	assert_eq!(net.nodes[0].send_datagram(number, 1, &[0; 1201]), Wrote::Cut);
	send(&mut net, number, 2, b"two");
	assert_eq!(
		net.nodes[2].catch(reader),
		(vec![(2, b"two".to_vec())], Caught::Pending)
	);
	close(net);
}

/// A publisher that makes it once someone asks is asked once, and whoever comes when it refuses is told so.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_datagram_track_is_made_when_someone_asks_for_it() {
	for way in ways() {
		for is_made in few([true, false]) {
			let mut net = hub(way);
			let readers = [2, 3].map(|at| (at, net.nodes[at].listen("room", "voice", 0)));
			net.run();
			refuse_groups(&mut net);
			let asked = std::mem::take(&mut net.nodes[0].cast_requests);
			let [(number, Request::Make)] = asked[..] else {
				panic!("{way:?}: {asked:?}")
			};
			net.nodes[0].with_cast(number, |cast, origin, _| {
				if is_made {
					assert!(cast.accept(origin, 0, 0));
				} else {
					cast.refuse();
				}
			});
			net.run();
			if is_made {
				send(&mut net, number, 1, b"one");
			}
			for (at, reader) in readers {
				let expected = if is_made {
					(vec![(1, b"one".to_vec())], Caught::Pending)
				} else {
					(vec![], Caught::Failed)
				};
				assert_eq!(net.nodes[at].catch(reader), expected, "{way:?} at {at}");
				net.nodes[at].unlisten(reader);
			}
			net.run();
			close(net);
		}
	}
}

/// The request ends with the last who waits, and with the broadcast.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_request_for_datagrams_ends() {
	for is_over in few([false, true]) {
		let mut net = Net::new(2);
		net.link(1, 0, 7, false);
		let route = net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.run();
		let reader = net.nodes[1].listen("room", "voice", 0);
		net.run();
		let number = net.nodes[0].cast_requests[0].0;
		if is_over {
			net.nodes[0].origin.end(route);
			net.run();
			assert_eq!(net.nodes[1].catch(reader), (vec![], Caught::Failed));
		}
		net.nodes[1].unlisten(reader);
		net.run();
		assert_eq!(
			net.nodes[0].cast_requests,
			[(number, Request::Make), (number, Request::Unmade)]
		);
		assert!(net.nodes[0].casts[&number].is_idle());
		close(net);
	}
}

/// The groups and the datagrams of a name come over one subscription where the version has both on that, and it lasts for as long
/// as anyone wants either.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn one_subscription_brings_groups_and_datagrams() {
	for version in few([5, 6]) {
		for is_groups_first in few([true, false]) {
			let mut net = hub((version, 7));
			let track = net.nodes[0].create("room", "cam", "mix", false);
			let number = net.nodes[0].create_cast("room", "cam", "mix", 0);
			assert_eq!(track, number);
			let what = format!("version {version}, groups first: {is_groups_first}");
			let groups = net.nodes[2].subscribe("room", "mix");
			let datagrams = net.nodes[3].listen("room", "mix", 5);
			net.run();
			assert_eq!(net.nodes[0].requests(track), 1, "{what}");
			net.nodes[0].write(track, 0, &[b"group"]);
			send(&mut net, number, 7, b"datagram");
			assert_eq!(net.nodes[2].poll(groups), Got::Group { key: 0, frame: 0 }, "{what}");
			assert_eq!(
				net.nodes[3].catch(datagrams),
				(vec![(7, b"datagram".to_vec())], Caught::Pending),
				"{what}"
			);
			if is_groups_first {
				net.nodes[2].unsubscribe(groups);
				net.run();
				send(&mut net, number, 8, b"more");
				assert_eq!(net.nodes[3].catch(datagrams).0, [(8, b"more".to_vec())], "{what}");
			} else {
				net.nodes[3].unlisten(datagrams);
				net.run();
				net.nodes[0].write(track, 1, &[b"more"]);
				net.run();
				net.nodes[2].frames(groups, 0);
				assert_eq!(net.nodes[2].poll(groups), Got::Group { key: 1, frame: 0 }, "{what}");
			}
			assert_eq!(net.nodes[0].requests(track), 1, "{what}");
			if is_groups_first {
				net.nodes[3].unlisten(datagrams);
			} else {
				net.nodes[2].unsubscribe(groups);
			}
			net.run();
			assert_eq!(net.nodes[0].requests(track), 0, "{what}");
			assert_eq!(net.nodes[0].casts[&number].demand(), None, "{what}");
			close(net);
		}
	}
}

/// Whoever subscribes over a version with both kinds on one subscription gets both, wherever they come from.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_legacy_subscription_has_both_kinds() {
	for up in few(VERSIONS) {
		for version in few([6, 5]) {
			let mut net = hub((up, version));
			let track = net.nodes[0].create("room", "cam", "mix", false);
			let number = net.nodes[0].create_cast("room", "cam", "mix", 0);
			let groups = net.nodes[2].subscribe("room", "mix");
			let datagrams = net.nodes[2].listen("room", "mix", 5);
			net.run();
			for round in 0..3 {
				net.nodes[0].write(track, round * 10, &[b"group"]);
				send(&mut net, number, round, b"datagram");
				let got = std::iter::repeat_with(|| net.nodes[2].poll(groups))
					.find(|got| !matches!(got, Got::Dropped { .. }));
				assert_eq!(
					got,
					Some(Got::Group {
						key: round * 10,
						frame: 0
					}),
					"{up} {version}"
				);
				net.nodes[2].frames(groups, round * 10);
				assert_eq!(
					net.nodes[2].catch(datagrams).0,
					[(round, b"datagram".to_vec())],
					"{up} {version}"
				);
			}
			close(net);
		}
	}
}

/// Whoever reads slowly loses the oldest, and nothing here or in between keeps more than it ever does.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_slow_reader_loses_the_oldest() {
	for way in ways() {
		let mut net = hub(way);
		let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
		let reader = net.nodes[2].listen("room", "voice", 0);
		net.run();
		refuse_groups(&mut net);
		const COUNT: u64 = 1000;
		for ts in 0..COUNT {
			assert_eq!(net.nodes[0].send_datagram(number, ts, &[ts as u8; 1000]), Wrote::Kept);
			if ts % 50 == 0 {
				net.run();
			}
		}
		net.run();
		let (first, lost) = net.nodes[2].catch(reader);
		assert_eq!((first.len(), lost), (0, Caught::Lost { count: COUNT - 256 }), "{way:?}");
		let (rest, last) = net.nodes[2].catch(reader);
		assert_eq!(last, Caught::Pending);
		let times: Vec<_> = rest.iter().map(|it| it.0).collect();
		assert_eq!(times, (COUNT - 256..COUNT).collect::<Vec<_>>(), "{way:?}");
		close(net);
	}
}

/// A peer whose transport takes nothing for a while loses what is older than all that is kept, and not one more.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_full_session_loses_the_oldest() {
	let mut net = Net::new(2);
	net.link(1, 0, 7, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
	net.run();
	let reader = net.nodes[1].listen("room", "voice", 0);
	net.run();
	for ts in 0..600 {
		assert_eq!(net.nodes[0].send_datagram(number, ts, b"datagram"), Wrote::Kept);
	}
	net.run();
	let (caught, last) = net.nodes[1].catch(reader);
	assert_eq!(last, Caught::Pending);
	assert_eq!(caught.last(), Some(&(599, b"datagram".to_vec())));
	assert_eq!(caught.len(), 256);
	close(net);
}

/// Whoever reads goes on with another source once the one that brought it is gone, and gets nothing twice. A broadcast that came
/// over an older version is another one on each session, so only moq-lite-07 has two ways to one.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn datagrams_go_on_over_another_way() {
	let mut net = Net::new(4);
	let first = net.dial(0, 1, &[7], false, 1, None);
	net.dial(0, 2, &[7], false, 9, None);
	net.link(3, 1, 7, true);
	net.link(3, 2, 7, true);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
	let reader = net.nodes[3].listen("room", "voice", 0);
	net.run();
	let mut caught = Vec::new();
	for ts in 0..10 {
		if ts == 5 {
			net.cut(first);
			net.run();
		}
		send(&mut net, number, ts, b"datagram");
		caught.extend(net.nodes[3].catch(reader).0.into_iter().map(|it| it.0));
	}
	assert_eq!(caught, (0..10).collect::<Vec<_>>());
	close(net);
}

/// The same if a peer says of the datagrams that it has no way, and has yet to say so of the broadcast.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn datagrams_that_are_unroutable_go_on_over_another_way() {
	for inner in few(INNER) {
		let mut net = Net::new(4);
		net.dial(0, 1, &[inner], false, 1, None);
		net.dial(0, 2, &[inner], false, 9, None);
		let near = net.link(3, 1, inner, true);
		net.tapped.insert(near, Vec::new());
		net.link(3, 2, inner, true);
		net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		net.run();
		let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
		let reader = net.nodes[3].listen("room", "voice", 0);
		net.run();
		send(&mut net, number, 0, b"datagram");
		// The peer answers its latest request.
		let asked = net.tapped[&near].iter().rev().find_map(|it| match it {
			(1, Out::Open { stream }) if stream & 2 == 0 => Some(*stream),
			_ => None,
		});
		let (stream, code) = (asked.expect("a request") ^ 1, UNROUTABLE);
		net.nodes[3].take(near, Out::Reset { stream, code });
		net.run();
		assert!(
			net.nodes[1].casts.values().all(|cast| cast.is_idle()),
			"it asks the same again"
		);
		send(&mut net, number, 1, b"datagram");
		let (caught, last) = net.nodes[3].catch(reader);
		assert_eq!(caught.into_iter().map(|it| it.0).collect::<Vec<_>>(), [0, 1]);
		assert_eq!(last, Caught::Pending);
		close(net);
	}
}

/// A subscription that is over before the datagrams beside its groups are heard of has nobody bring these.
#[test]
fn a_refused_subscription_wants_no_datagrams() {
	let mut net = Net::new(3);
	net.link(0, 1, 7, false);
	let raw = net.link(2, 1, 6, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.nodes[0].create("room", "cam", "video", false);
	net.nodes[0].create_cast("room", "cam", "video", 0);
	net.run();
	net.nodes[1].subscribe("room", "video");
	net.run();
	net.deaf = [2].into();
	net.nodes[1].refuse_before_cast(raw, 100, b"\x02\x12\0\x04room\x05video\x80\0\0\0\0\0");
	net.run();
	assert!(
		net.unheard
			.iter()
			.any(|it| matches!(it, (2, Out::Reset { stream: 101, .. }))),
		"{:?}",
		net.unheard
	);
	assert!(net.nodes[1].casts.values().all(|cast| cast.is_idle()));
	close(net);
}

/// The end of a broadcast may be heard before that of its datagrams, which still come up to then.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn datagrams_end_after_their_broadcast() {
	for way in ways() {
		let mut net = Net::new(3);
		net.link(0, 1, way.0, false);
		net.link(2, 1, way.1, false);
		let route = net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
		let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
		net.run();
		let reader = net.nodes[2].listen("room", "voice", 0);
		net.run();
		refuse_groups(&mut net);
		net.run();
		send(&mut net, number, 0, b"datagram");
		net.nodes[0].origin.end(route);
		net.run();
		send(&mut net, number, 1, b"datagram");
		net.nodes[0].with_cast(number, |cast, _, _| cast.finish());
		net.run();
		outlast(&mut net);
		let (caught, last) = net.nodes[2].catch(reader);
		assert_eq!(caught.into_iter().map(|it| it.0).collect::<Vec<_>>(), [0, 1], "{way:?}");
		assert_eq!(last, Caught::Finished, "{way:?}");
		close(net);
	}
}

/// A version without datagrams refuses them, and the reader is told so.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn older_versions_have_no_datagrams() {
	for version in few(1..5) {
		let mut net = hub((version, 7));
		net.nodes[0].create_cast("room", "cam", "voice", 0);
		let reader = net.nodes[2].listen("room", "voice", 0);
		net.run();
		assert_eq!(
			net.nodes[2].catch(reader),
			(vec![], Caught::Failed),
			"version {version}"
		);
		close(net);
	}
}

/// Neither the end of the groups nor that of the datagrams is that of the other, unless one subscription brought both.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn both_kinds_end_by_themselves() {
	for way in ways() {
		for is_groups_first in few([true, false]) {
			let mut net = hub(way);
			let track = net.nodes[0].create("room", "cam", "mix", false);
			let number = net.nodes[0].create_cast("room", "cam", "mix", 0);
			let groups = net.nodes[2].subscribe("room", "mix");
			let datagrams = net.nodes[3].listen("room", "mix", 0);
			net.run();
			net.nodes[0].write(track, 0, &[b"group"]);
			send(&mut net, number, 7, b"datagram");
			for is_groups in [is_groups_first, !is_groups_first] {
				if is_groups {
					net.nodes[0].finish(track, Some(0));
				} else {
					net.nodes[0].with_cast(number, |cast, _, _| cast.finish());
				}
				net.run();
			}
			// The end of moq-lite-05 is above the datagrams too, and whether there are groups up to that is asked again on every way.
			for _ in 0..4 {
				net.wait(1_000_000_000);
			}
			let what = format!("{way:?}, groups first: {is_groups_first}");
			assert_eq!(net.nodes[2].poll(groups), Got::Group { key: 0, frame: 0 }, "{what}");
			net.nodes[2].frames(groups, 0);
			let mut got = Got::Pending;
			for _ in 0..20 {
				got = net.nodes[2].poll(groups);
				match got {
					Got::Pending => net.wait(1_000_000_000),
					Got::Dropped { .. } | Got::Again => {}
					_ => break,
				}
			}
			assert_eq!(got, Got::Finished, "{what}");
			assert_eq!(
				net.nodes[3].catch(datagrams),
				(vec![(7, b"datagram".to_vec())], Caught::Finished),
				"{what}"
			);
			close(net);
		}
	}
}

/// A publisher that gives up doesn't end the track, and whoever reads hears that.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_publisher_that_gives_up_is_no_end() {
	for way in ways() {
		let mut net = hub(way);
		let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
		let reader = net.nodes[2].listen("room", "voice", 0);
		net.run();
		refuse_groups(&mut net);
		send(&mut net, number, 1, b"one");
		assert_eq!(
			net.nodes[2].catch(reader),
			(vec![(1, b"one".to_vec())], Caught::Pending),
			"{way:?}"
		);
		net.nodes[0].with_cast(number, |cast, _, _| cast.quit());
		net.run();
		net.nodes[0].refuse_all();
		net.run();
		outlast(&mut net);
		assert_eq!(net.nodes[2].catch(reader), (vec![], Caught::Failed), "{way:?}");
		close(net);
	}
}

/// moq-lite-05 and -06 ask what a track is on one stream and subscribe on another. Whatever comes between the answer and the
/// subscription gets there too, though that is for groups that are long gone.
#[test]
fn nothing_is_lost_before_the_subscription() {
	const ONE_GROUP: [&[u8]; 2] = [
		b"\x02\x11\0\x04room\x05voice\x80\0\0\0\x01",
		b"\x02\x12\0\x04room\x05voice\x80\0\0\x01\0\0",
	];
	const ALL: [&[u8]; 2] = [
		b"\x02\x11\0\x04room\x05voice\x80\0\0\0\0",
		b"\x02\x12\0\x04room\x05voice\x80\0\0\0\0\0",
	];
	for (at, version) in few([5, 6].into_iter().enumerate()) {
		for subscribe in few([ONE_GROUP[at], ALL[at]]) {
			for has_groups in few([false, true]) {
				let mut net = Net::new(2);
				let conn = net.link(0, 1, version, false);
				net.nodes[1].origin.publish("room", "cam").expect("a broadcast");
				net.run();
				net.deaf = [0].into();
				let number = net.nodes[1].create_cast("room", "cam", "voice", 0);
				if has_groups {
					net.nodes[1].create("room", "cam", "voice", false);
				}
				net.inject(1, conn, 4, b"\x06\x0b\x04room\x05voice");
				net.run();
				if !has_groups {
					net.nodes[1].refuse_all();
					net.run();
				}
				assert_eq!(net.nodes[1].send_datagram(number, 1, b"one"), Wrote::Kept);
				net.run();
				net.inject(1, conn, 8, subscribe);
				net.run();
				if !has_groups {
					net.nodes[1].refuse_all();
					net.run();
				}
				assert_eq!(net.nodes[1].send_datagram(number, 2, b"two"), Wrote::Kept);
				net.run();
				let count = net
					.unheard
					.iter()
					.filter(|(_, out)| matches!(out, Out::Datagram { .. }))
					.count();
				assert_eq!(count, 2, "version {version}, {subscribe:?}, groups: {has_groups}");
				close(net);
			}
		}
	}
}

/// A peer that wants the datagrams of its own broadcast is told that there is no way to them, and everyone else still gets them.
#[test]
#[cfg_attr(miri, ignore = "others reach its code")]
fn a_peer_is_never_brought_its_own_datagrams() {
	let mut net = hub((7, 7));
	let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
	let reader = net.nodes[2].listen("room", "voice", 0);
	net.run();
	net.deaf = [0].into();
	let ask = b"\x09\x13\0\x04room\x03cam\0\0\x05voice\x80";
	net.inject(1, 0, 100, ask);
	net.run();
	let is_refused = net
		.unheard
		.iter()
		.any(|it| matches!(it, (0, Out::Reset { stream: 101, .. })));
	assert!(is_refused, "{:?}", net.unheard);
	send(&mut net, number, 1, b"one");
	assert_eq!(net.nodes[2].catch(reader).0.len(), 1);
	close(net);
}

/// Two datagram tracks of one session, whose datagrams are still in line when the second of them ends. It has its own before that,
/// and the first one's stay as they were.
#[test]
fn datagrams_of_others_hold_none_back_before_the_end() {
	let mut net = Net::new(2);
	net.link(1, 0, 7, false);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	let numbers = ["first", "second"].map(|track| net.nodes[0].create_cast("room", "cam", track, 0));
	let readers = ["first", "second"].map(|track| net.nodes[1].listen("room", track, 0));
	net.run();
	net.nodes[1].is_late = true;
	for number in numbers {
		for (ts, bytes) in [(1, b"one"), (2, b"two")] {
			assert_eq!(net.nodes[0].send_datagram(number, ts, bytes), Wrote::Kept);
		}
	}
	net.nodes[0].with_cast(numbers[1], |cast, _, _| cast.finish());
	net.run();
	let all = vec![(1, b"one".to_vec()), (2, b"two".to_vec())];
	assert_eq!(net.nodes[1].catch(readers[0]), (all.clone(), Caught::Pending));
	assert_eq!(net.nodes[1].catch(readers[1]), (all, Caught::Finished));
	close(net);
}

/// Each session counts its subscriptions from 0, so what one says of the way that its datagrams take is nothing that the next one says,
/// whatever its number. Otherwise a relay that they don't come through any more is refused them.
#[test]
fn a_way_is_of_its_own_session() {
	let mut net = Net::new(3);
	let first = net.dial(0, 1, &[7], false, 1, None);
	net.nodes[0].origin.publish("room", "cam").expect("a broadcast");
	net.link(2, 1, KIXEL, true);
	net.dial(0, 2, &[8], false, 9, None);
	net.run();
	let number = net.nodes[0].create_cast("room", "cam", "voice", 0);
	let readers = [1, 2].map(|at| (at, net.nodes[at].listen("room", "voice", 0)));
	net.run();
	let mut caught = [Vec::new(), Vec::new()];
	for ts in 0..4 {
		if ts == 2 {
			// The second relay had them from the first one, which now has them from that.
			net.cut(first);
		}
		send(&mut net, number, ts, b"datagram");
		for ((at, reader), caught) in readers.into_iter().zip(&mut caught) {
			caught.extend(net.nodes[at].catch(reader).0.into_iter().map(|it| it.0));
		}
	}
	assert_eq!(caught, [[0, 1, 2, 3]; 2]);
	close(net);
}

/// Calling `Cast::vet()` repeatedly before draining wakes each reader at most once.
#[test]
fn cast_vet_deduplicates_woken_readers() {
	let mut origin = moq_host::Origin::new(1, 1).expect("a node");
	origin.publish("room", "cam").expect("a broadcast");
	let number = origin.number("room", "cam", "voice").expect("a track");
	let mut cast = moq_host::Cast::new(&mut origin, number).expect("a cast");
	assert!(cast.publish(&mut origin, 0, 0));
	let reader = cast.subscribe(&mut origin, 0, None).expect("a reader");
	// Drain any initial wakes.
	while cast.woken().is_some() {}
	for _ in 0..8 {
		cast.vet();
	}
	let woken: Vec<_> = std::iter::from_fn(|| cast.woken()).collect();
	assert_eq!(woken, [moq_host::Wake::Reader(reader)]);
	assert!(cast.close(&mut origin));
}

/// Consuming a moq-lite-05/06 `Hold` stream on a new `SUBSCRIBE` stream must remove the old `Hold` stream from
/// `session.views` so closing or resetting the `TRACK` stream afterward does not disturb the active view.
#[test]
fn hold_stream_cleanup_does_not_disturb_subscribed_cast() {
	let mut net = Net::new(2);
	let conn = net.link(0, 1, 6, false);
	net.nodes[1].origin.publish("room", "cam").expect("a broadcast");
	net.run();
	net.deaf = [0].into();
	let number = net.nodes[1].create_cast("room", "cam", "voice", 0);
	net.nodes[1].create("room", "cam", "voice", false);
	// Stream 4: TRACK ("room", "voice") creates a Hold in `session.views`.
	net.inject(1, conn, 4, b"\x06\x0b\x04room\x05voice");
	net.run();
	assert_eq!(net.nodes[1].send_datagram(number, 1, b"one"), Wrote::Kept);
	net.run();
	// Stream 8: SUBSCRIBE consumes the Hold from stream 4.
	net.inject(1, conn, 8, b"\x02\x12\0\x04room\x05voice\x80\0\0\0\0\0");
	net.run();
	// Resetting the old TRACK stream 4 must NOT remove the live view on stream 8.
	net.inject_reset(1, conn, 4);
	net.run();
	assert_eq!(net.nodes[1].send_datagram(number, 2, b"two"), Wrote::Kept);
	net.run();
	let count = net
		.unheard
		.iter()
		.filter(|(_, out)| matches!(out, Out::Datagram { .. }))
		.count();
	assert_eq!(count, 2, "resetting consumed Hold stream must not kill the subscribed datagram view");
	close(net);
}
