#![cfg(feature = "async")]

//! What a layer signing or encrypting above MoQ relies on: a broadcast keeps its Identity on every
//! relay, and each group that arrives keeps where it starts, and its frames' order and payloads.
//! A relay may skip a group, never change one.

use std::collections::BTreeMap;
use std::time::Duration;

use moq_net::{Identity, frame::Frame, origin, track};

use crate::link_path::mesh;
use crate::mesh_withdraw::produce_origin;
use crate::route_change::timed;
use crate::route_failover::cut;

/// The payloads of each group, by where it starts.
type Groups = BTreeMap<u64, Vec<Vec<u8>>>;

/// Group `index` of the track: where it starts, and its payloads. Starts leave gaps, a group is
/// one frame or several, and a frame is empty, short, or takes many packets.
fn group(index: u64) -> (u64, Vec<Vec<u8>>) {
	let start = index * 40 + index % 3;
	let payload = |frame: u64| {
		let len = [0, 1, 300, 20_000][((index + frame) % 4) as usize];
		(0..len).map(|byte| (index * 31 + frame * 7 + byte) as u8).collect()
	};
	(start, (0..=index % 5).map(payload).collect())
}

/// Publish the groups `indexes` name, 20ms apart.
async fn publish(track: &track::Producer, indexes: std::ops::Range<u64>) {
	for index in indexes {
		let (start, payloads) = group(index);
		let time = |at: u64| moq_net::Timestamp::new(at, moq_net::Timescale::MILLI).unwrap();
		let mut frames = payloads.into_iter().zip(start..);
		let (first, at) = frames.next().unwrap();
		let mut group = track.append_group(Frame::new(time(at), first)).unwrap();
		for (payload, at) in frames {
			group.write_frame(Frame::new(time(at), payload)).unwrap();
		}
		group.finish().unwrap();
		kio::clock::sleep(Duration::from_millis(20)).await;
	}
}

/// Read the track at `relay` until it goes quiet, checking the broadcast is still `identity`.
fn read(relay: &origin::Producer, identity: &Identity) -> kio::clock::sim::JoinHandle<Groups> {
	let (relay, identity) = (relay.consume(), identity.clone());
	kio::clock::sim::spawn(async move {
		let route = crate::support::announced(&relay, "live").await;
		assert_eq!(route.identity(), &identity);
		let broadcast = relay.request("live", identity).await.unwrap();
		let from = track::Subscription::from(track::Range::from(track::Start::Oldest));
		let mut track = broadcast.track("video").unwrap().subscribe(from).await.unwrap();
		let mut groups = Groups::new();
		while let Ok(group) = kio::clock::timeout(Duration::from_secs(5), track.recv_group()).await {
			let mut group = group.unwrap().expect("the track ended");
			let mut payloads = Vec::new();
			while let Some(frame) = group.read_frame().await.unwrap() {
				payloads.push(frame.payload.to_vec());
			}
			assert!(groups.insert(group.start, payloads).is_none(), "a group came twice");
		}
		groups
	})
}

/// `P` publishes through `A`, `B` and `C` in turn, over links and connections, and `B` moves onto a
/// way of its own to `P` halfway. A reader on each relay from the start, and one that joins behind
/// the cache, get every group as `P` made it.
#[kio::test]
async fn every_relay_serves_the_same_groups() {
	const GROUPS: u64 = 60;
	for hops in [[true, true, true], [true, false, true], [false, true, false]] {
		let [p, a, b, c] = [1, 2, 3, 4].map(produce_origin);
		let latency = Duration::from_millis(5);
		let _to_a = mesh(hops[0], [&p, &a], [1, 1], latency).await;
		let between = mesh(hops[1], [&a, &b], [1, 1], latency).await;
		let _to_c = mesh(hops[2], [&b, &c], [1, 1], latency).await;
		let _direct = mesh(true, [&p, &b], [50, 50], latency).await;

		let identity: Identity = "sealed".parse().unwrap();
		let options = origin::RouteOptions::default().with_identity(identity.clone(), 0);
		let broadcast = p.route("live", options).unwrap();
		let info = timed().with_max_age(Some(Duration::from_secs(60)));
		let track = broadcast.broadcast().create_track("video", info).unwrap();
		publish(&track, 0..1).await;

		let mut readers: Vec<_> = [&a, &b, &c].map(|relay| read(relay, &identity)).into();
		publish(&track, 1..GROUPS / 2).await;
		cut(&between);
		publish(&track, GROUPS / 2..GROUPS).await;
		readers.extend([&a, &b, &c].map(|relay| read(relay, &identity)));

		let made: Groups = (0..GROUPS).map(group).collect();
		for (reader, name) in readers.into_iter().zip(["A", "B", "C", "A late", "B late", "C late"]) {
			let got = reader.await.unwrap();
			for (start, payloads) in &got {
				assert!(
					made.get(start) == Some(payloads),
					"{hops:?} {name}: group {start} differs"
				);
			}
			assert_eq!(got.len(), made.len(), "{hops:?} {name}: groups went missing");
		}
	}
}
