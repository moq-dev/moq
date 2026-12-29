//! What moq-lite-05 and -06 put on the wire, byte by byte, and what a relay in Rattle makes of it.

mod relay;

use std::time::Duration;

use bytes::Bytes;
use moq_net::{
	Timescale, Timestamp, broadcast,
	frame::Frame,
	origin::{self, RouteOptions},
	track::{Info, Range, Start, Subscription},
	transport::{
		memory,
		poll::{RecvStream as _, SendStream as _, Session as _},
	},
};
use relay::{Relay, dial, origin, raw, soon};

type Recv = <memory::Session as moq_net::transport::poll::Session>::RecvStream;

fn varint(value: u64) -> Vec<u8> {
	match value {
		0..=0x3f => vec![value as u8],
		0x40..=0x3fff => (value as u16 | 0x4000).to_be_bytes().to_vec(),
		0x4000..=0x3fff_ffff => (value as u32 | 0x8000_0000).to_be_bytes().to_vec(),
		_ => (value | 0xc000_0000_0000_0000).to_be_bytes().to_vec(),
	}
}

fn sized(body: impl AsRef<[u8]>) -> Vec<u8> {
	let body = body.as_ref();
	[varint(body.len() as u64), body.to_vec()].concat()
}

/// A GROUP stream. Each frame has how much later it is than the one before.
fn group(version: u64, id: u8, key: u64, frames: &[(i64, &str)]) -> Vec<u8> {
	let mut header = [vec![id], varint(key)].concat();
	if version == 6 {
		// It starts at the first frame.
		header.push(0);
	}
	let mut bytes = [vec![0], sized(header)].concat();
	for (delta, payload) in frames {
		bytes.extend(varint(((delta << 1) ^ (delta >> 63)) as u64));
		bytes.extend(sized(payload));
	}
	bytes
}

/// All of a stream, or as much as comes in a while.
async fn drain(recv: &mut Recv) -> Vec<u8> {
	let mut bytes = Vec::new();
	while let Ok(Ok(Some(chunk))) = kio::clock::timeout(Duration::from_millis(200), recv.read_chunk(1 << 16)).await {
		bytes.extend(chunk);
	}
	bytes
}

type Groups = Vec<(u64, Vec<(i64, &'static str)>)>;

const SETUP: [u8; 3] = [1, 1, 0];
const CAM: &[u8] = b"\x03cam";
const VIDEO: &[u8] = b"\x05video";

/// Serves one track, whose groups all go out once it is subscribed to.
///
/// With `is_late`, the track ends before its last group comes.
async fn publish(session: memory::Session, version: u64, groups: Groups, is_late: bool) {
	let mut open = Vec::new();
	let mut setup = session.open_uni(Default::default()).await.unwrap();
	setup.write_chunk(Bytes::from_static(&SETUP)).await.unwrap();
	setup.finish().unwrap();
	while let Ok((mut send, mut recv)) = session.accept_bi().await {
		let request = drain(&mut recv).await;
		let answer = match request[0] {
			// ANNOUNCE_REQUEST: who it is, and its one broadcast.
			1 if version == 5 => [sized([9, 1]), sized([&[1], CAM, &[0]].concat())].concat(),
			1 => [sized([9, 1]), vec![0], sized([CAM, &[0, 2, 0]].concat())].concat(),
			// SUBSCRIBE: from the first group on.
			2 => [vec![0, 1], varint(groups[0].0)].concat(),
			// TRACK: in milliseconds.
			6 if version == 5 => sized([&[0x80, 0, 10], &varint(1000)[..]].concat()),
			6 => sized([&[0x80, 10], &varint(1000)[..]].concat()),
			other => panic!("{other}"),
		};
		if send.write_chunk(answer.into()).await.is_err() {
			return;
		}
		if request[0] == 6 {
			send.finish().unwrap();
		}
		if request[0] == 2 {
			let mut next = groups[0].0;
			for (key, frames) in &groups {
				if next < *key {
					// SUBSCRIBE_DROP, for those between.
					let dropped = [varint(next), varint(key - 1), vec![0]].concat();
					send.write_chunk([vec![2], sized(dropped)].concat().into()).await.unwrap();
				}
				next = key + 1;
				if is_late && Some(*key) == groups.last().map(|(key, _)| *key) {
					send.write_chunk([vec![1], sized(varint(key + 1))].concat().into()).await.unwrap();
					send.finish().unwrap();
					kio::clock::sleep(Duration::from_millis(500)).await;
				}
				// Whoever asked may have all it wants.
				let Ok(mut stream) = session.open_uni(Default::default()).await else { return };
				stream.write_chunk(group(version, request[2], *key, frames).into()).await.unwrap();
				stream.finish().unwrap();
				kio::clock::sleep(Duration::from_millis(10)).await;
			}
		}
		open.push((send, recv));
	}
}

fn keys(start: u64, end: Option<u64>) -> Subscription {
	let mut range = Range::from(Start::Time(start));
	range.end = end.map(|end| end - 1);
	Subscription::default().with_ranges([range])
}

async fn follow(subscriber: &origin::Producer) -> broadcast::Consumer {
	let mut follow = subscriber.consume().follow("cam", None).unwrap();
	soon("the broadcast", follow.available()).await.unwrap().unwrap()
}

/// What a subscriber on moq-lite-07 gets of these groups.
async fn received(version: u64, groups: &[(u64, Vec<(i64, &'static str)>)], is_late: bool) -> Vec<(u64, Vec<(Timestamp, String)>)> {
	let relay = Relay::new(1);
	let (session, id) = raw(&relay, version);
	drop(kio::clock::sim::spawn(publish(session, version, groups.to_vec(), is_late)));
	let subscriber = origin();
	let _far = dial(&relay, 7, None, Some(&subscriber)).await;
	let track = follow(&subscriber).await.track("video").unwrap();
	assert_eq!(soon("the info", track.info()).await.unwrap().timescale, None);
	let mut sub = soon("the track", track.subscribe(keys(groups[0].0, None))).await.unwrap();
	let mut got = Vec::new();
	for _ in groups {
		let mut group = soon("a group", sub.recv_group()).await.unwrap().unwrap();
		let mut frames = Vec::new();
		while let Some(frame) = soon("a frame", group.read_frame()).await.unwrap() {
			frames.push((frame.timestamp, String::from_utf8(frame.payload.to_vec()).unwrap()));
		}
		got.push((group.start, frames));
	}
	assert!(relay.is_open(id));
	relay.close();
	got
}

/// Its groups are numbered, whatever the clock on their frames says. As in the test of this name in `moq-net`.
#[kio::test]
#[cfg_attr(miri, ignore = "too much of `moq-net` for Miri")]
async fn lite_05_06_groups_keep_their_wire_sequence() {
	const WALL_CLOCK: i64 = 218_136_418_141;
	for version in [5, 6] {
		let groups = [0, 16, 31].into_iter().enumerate();
		let groups: Vec<_> = groups.map(|(key, at)| (key as u64, vec![(WALL_CLOCK + at, "x"), (0, "x")])).collect();
		let mut got = received(version, &groups, false).await;
		got.sort_by_key(|(key, _)| *key);
		let expected: Vec<_> =
			(0..3).map(|key| (key, vec![(Timestamp::unscaled(key), "x".to_string()); 2])).collect();
		assert_eq!(got, expected, "moq-lite-{version:02}");
	}
}

/// Its times may be when each frame was sent, so not even one that goes back does any harm. As in the test of this name in
/// `moq-net`.
#[kio::test]
async fn a_lite06_copy_ignores_received_timestamps() {
	for version in [5, 6] {
		let got = received(version, &[(5, vec![(500, "a"), (-400, "b"), (1 << 40, "c")])], false).await;
		let frames = ["a", "b", "c"].map(|it| (Timestamp::unscaled(5), it.to_string()));
		assert_eq!(got, [(5, frames.to_vec())], "moq-lite-{version:02}");
	}
}

/// Streams come in any order, so the last groups may come after the word that there are no more.
#[kio::test]
#[cfg_attr(miri, ignore = "too much of `moq-net` for Miri")]
async fn a_last_group_may_be_late() {
	for version in [5, 6] {
		let got = received(version, &[(0, vec![(0, "a")]), (1, vec![(0, "b")])], true).await;
		let expected = [(0, "a"), (1, "b")].map(|(key, it)| (key, vec![(Timestamp::unscaled(key), it.to_string())]));
		assert_eq!(got, expected, "moq-lite-{version:02}");
	}
}

/// A group that comes over none of the ranges that wait for it is given up once the last of them did.
#[kio::test]
#[cfg_attr(miri, ignore = "too much of `moq-net` for Miri")]
async fn ranges_give_up_together() {
	for version in [5, 6] {
		let relay = Relay::new(1);
		let (session, _) = raw(&relay, version);
		let groups = vec![(0, vec![(0, "a")]), (2, vec![(0, "c")])];
		drop(kio::clock::sim::spawn(publish(session, version, groups, false)));
		let subscriber = origin();
		let _far = dial(&relay, 7, None, Some(&subscriber)).await;
		let track = follow(&subscriber).await.track("video").unwrap();
		let live = |max, priority| {
			Range::from(Start::Live { min: None, max: Some(Duration::from_secs(max)) }).with_priority(priority)
		};
		let both = Subscription::default().with_ranges([live(100, 2), live(200, 1)]);
		// It takes them in order, and so waits for the one between for as long as that may come.
		let mut sub = soon("the track", track.subscribe(both)).await.unwrap().ordered();
		for expected in [0, 2] {
			let group = soon("a group", kio::wait(|waiter| sub.poll_next_group(waiter))).await.unwrap().unwrap();
			assert_eq!(group.start, expected, "moq-lite-{version:02}");
		}
		relay.close();
	}
}

/// moq-lite-07 has no empty groups, so one of an older publisher is left out, and does no harm.
#[kio::test]
#[cfg_attr(miri, ignore = "too much of `moq-net` for Miri")]
async fn an_empty_group_does_no_harm() {
	for version in [5, 6] {
		let relay = Relay::new(1);
		let (session, _) = raw(&relay, version);
		let groups = vec![(0, vec![(0, "a")]), (1, vec![]), (2, vec![(0, "c")])];
		drop(kio::clock::sim::spawn(publish(session, version, groups, false)));
		let subscriber = origin();
		let _far = dial(&relay, 7, None, Some(&subscriber)).await;
		let track = follow(&subscriber).await.track("video").unwrap();
		let mut sub = soon("the track", track.subscribe(keys(0, None))).await.unwrap();
		let mut got = Vec::new();
		while got.last() != Some(&2) {
			let mut group = soon("a group", sub.recv_group()).await.unwrap().unwrap();
			if let Ok(Some(_)) = soon("a frame", group.read_frame()).await {
				got.push(group.start);
			}
		}
		assert_eq!(got, [0, 2], "moq-lite-{version:02}");
		relay.close();
	}
}

/// What a peer asks before its SETUP is there waits for that.
#[kio::test]
#[cfg_attr(miri, ignore = "too much of `moq-net` for Miri")]
async fn a_request_may_overtake_the_setup() {
	for version in [5, 6, 7] {
		let publisher = origin();
		let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
		let _track = route.broadcast().create_track("video", Info::default()).unwrap();
		route.announce().unwrap();
		let relay = Relay::new(1);
		let _near = dial(&relay, 7, Some(&publisher), None).await;
		kio::clock::sleep(Duration::from_millis(100)).await;

		let (session, id) = raw(&relay, version);
		let (mut auth, _verdict) = session.open_bi(Default::default()).await.unwrap();
		if version == 7 {
			auth.write_chunk(Bytes::from_static(&[7, 1, 0])).await.unwrap();
		}
		let (mut send, mut recv) = session.open_bi(Default::default()).await.unwrap();
		// Since moq-lite-07 a request can name the broadcast's identity, and a node.
		let target = if version == 7 { [CAM, &[0, 0, 0]].concat() } else { CAM.to_vec() };
		send.write_chunk([vec![6], sized([&target, VIDEO].concat())].concat().into()).await.unwrap();
		send.finish().unwrap();
		assert!(drain(&mut recv).await.is_empty(), "moq-lite-{version:02}");
		let mut setup = session.open_uni(Default::default()).await.unwrap();
		setup.write_chunk(Bytes::from_static(&SETUP)).await.unwrap();
		setup.finish().unwrap();
		if version == 7 {
			// Nor does it say yet what the relay may send, which the relay asked it.
			assert!(drain(&mut recv).await.is_empty(), "moq-lite-{version:02}");
			let (mut verdict, _token) = session.accept_bi().await.unwrap();
			// AUTH_OK, for everything, and forever.
			verdict.write_chunk(Bytes::from_static(&[0, 5, 1, 0, 1, 0, 0])).await.unwrap();
		}
		assert!(!drain(&mut recv).await.is_empty(), "moq-lite-{version:02}");
		assert!(relay.is_open(id));
		relay.close();
	}
}

/// These versions need a timescale and times, so a track without gets milliseconds that are all zero, and one with keeps its own.
#[kio::test]
#[cfg_attr(miri, ignore = "too much of `moq-net` for Miri")]
async fn times_go_out() {
	for version in [5, 6] {
		for is_timed in [false, true] {
			let publisher = origin();
			let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
			let scale = Timescale::new(500).unwrap();
			let info = Info::default().with_timescale(is_timed.then_some(scale)).with_max_age(None);
			let track = route.broadcast().create_track("video", info).unwrap();
			route.announce().unwrap();
			let ts = |value| if is_timed { Timestamp::new(value, scale).unwrap() } else { Timestamp::unscaled(100) };
			let mut written = track.append_group(Frame::new(ts(100), "one")).unwrap();
			written.write_frame(Frame::new(ts(105), "two")).unwrap();
			written.finish_at(if is_timed { 106 } else { 101 }).unwrap();

			let relay = Relay::new(1);
			let _near = dial(&relay, 7, Some(&publisher), None).await;
			let (session, id) = raw(&relay, version);
			let mut setup = session.open_uni(Default::default()).await.unwrap();
			setup.write_chunk(Bytes::from_static(&SETUP)).await.unwrap();
			setup.finish().unwrap();
			kio::clock::sleep(Duration::from_millis(100)).await;

			let (mut send, mut recv) = session.open_bi(Default::default()).await.unwrap();
			send.write_chunk([vec![6], sized([CAM, VIDEO].concat())].concat().into()).await.unwrap();
			send.finish().unwrap();
			let info = drain(&mut recv).await;
			assert!(info.ends_with(&varint(if is_timed { 500 } else { 1000 })), "{info:?}");

			let (mut send, _recv) = session.open_bi(Default::default()).await.unwrap();
			let tail: &[u8] = if version == 5 { &[0x80, 0, 10, 0, 0] } else { &[0x80, 10, 0, 0, 0, 0] };
			send.write_chunk([vec![2], sized([&[1], CAM, VIDEO, tail].concat())].concat().into()).await.unwrap();
			let expected = if is_timed { [(100, "one"), (5, "two")] } else { [(0, "one"), (0, "two")] };
			let expected = group(version, 1, 100, &expected);
			let got = soon("the group", async {
				loop {
					// The relay's own Setup comes on one too.
					let bytes = drain(&mut session.accept_uni().await.unwrap()).await;
					if bytes.first() == Some(&0) {
						return bytes;
					}
				}
			})
			.await;
			assert_eq!(got, expected, "moq-lite-{version:02}");
			assert!(relay.is_open(id));
			relay.close();
		}
	}
}

/// A subscription past a track's end says nothing of the groups below, so they are still asked for (#14711).
#[kio::test]
#[cfg_attr(miri, ignore = "too much of `moq-net` for Miri")]
async fn a_copy_fed_only_past_the_end_still_asks_for_what_is_below() {
	for version in [5, 6, 7] {
		for hops in [1, 2] {
			let what = format!("moq-lite-{version:02} over {hops}");
			let publisher = origin();
			let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
			let info = Info::default().with_timescale(Timescale::MILLI).with_max_age(None);
			let track = route.broadcast().create_track("video", info).unwrap();
			route.announce().unwrap();
			let write = |at| {
				let frame = Frame::new(Timestamp::from_millis(at).unwrap(), "x");
				track.append_group(frame).unwrap().finish_at(at + 1).unwrap()
			};
			let relays: Vec<_> = (1..=hops).map(Relay::new).collect();
			if hops == 2 {
				relay::link(&relays[0], &relays[1], version);
			}
			let _near = dial(&relays[0], version, Some(&publisher), None).await;

			let mut kept = vec![write(0)];
			let past = origin();
			let _past = dial(relays.last().unwrap(), version, None, Some(&past)).await;
			let remote = follow(&past).await.track("video").unwrap();
			let past = kio::clock::sim::spawn(async move {
				let Ok(mut sub) = remote.subscribe(keys(700, Some(701))).await else { return };
				while let Ok(Some(_)) = sub.recv_group().await {}
			});
			kio::clock::sleep(Duration::from_millis(500)).await;
			kept.extend([write(175), write(200)]);
			let _ended = track.finish().unwrap();
			kio::clock::sleep(Duration::from_millis(500)).await;

			let below = origin();
			let _below = dial(relays.last().unwrap(), version, None, Some(&below)).await;
			let remote = follow(&below).await.track("video").unwrap();
			let mut sub = soon(&what, remote.subscribe(keys(175, Some(176)))).await.unwrap();
			let mut group = soon(&what, sub.recv_group()).await.unwrap().unwrap_or_else(|| panic!("{what}: no group"));
			assert_eq!(group.start, 175, "{what}");
			assert_eq!(soon(&what, group.read_frame()).await.unwrap().unwrap().payload, "x", "{what}");
			drop(past);
			for relay in &relays {
				relay.close();
			}
		}
	}
}
