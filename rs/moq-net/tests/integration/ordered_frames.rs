#![cfg(feature = "async")]

//! A latest-value reader reads frames across groups with `track::Ordered::read_frame`: a group
//! that ends early on the way to it is passed over the same on every wire and through a relay.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::{Timescale, Timestamp, Version, group, origin, track};

use crate::support::harness::{peer, spawn};

const TIMEOUT: Duration = Duration::from_secs(10);

fn origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (origin, driver) = origin::Producer::new(config);
	spawn(driver);
	origin
}

/// Append a group at `ms` holding `payloads`, left open.
fn append(source: &track::Producer, ms: u64, payloads: &[&'static str]) -> group::Producer {
	let at = Timestamp::from_millis(ms).unwrap();
	let mut group = source.append_group(Frame::new(at, payloads[0])).unwrap();
	for &payload in &payloads[1..] {
		group.write_frame(Frame::new(at, payload)).unwrap();
	}
	group
}

/// The next frame, as its group, its index, and its payload.
async fn next(reader: &mut track::Ordered) -> Option<(u64, u64, String)> {
	let read = reader.read_frame().await.expect("only the track's end ends the read")?;
	let payload = String::from_utf8(read.frame.payload.to_vec()).unwrap();
	Some((read.group, read.index, payload))
}

fn some(group: u64, index: u64, payload: &str) -> Option<(u64, u64, String)> {
	Some((group, index, payload.to_string()))
}

#[kio::test]
async fn a_latest_value_reader_passes_groups_that_end_early() {
	for hops in [
		&["moq-lite-05"][..],
		&["moq-lite-06"],
		&["moq-lite-07"],
		&["moq-transport-18"],
		&["moq-transport-23"],
		&["moq-lite-07", "moq-lite-07"],
		&["moq-lite-06", "moq-lite-07"],
		&["moq-transport-18", "moq-lite-07"],
		&["moq-lite-07", "moq-transport-23"],
	] {
		for aborted in [false, true] {
			let case = format!("{hops:?}, aborted {aborted}");
			kio::clock::timeout(TIMEOUT, async {
				let origins: Vec<_> = (1..).take(hops.len() + 1).map(origin).collect();
				let mut sessions = Vec::new();
				for (pair, version) in origins.windows(2).zip(hops) {
					let version: Version = version.parse().unwrap();
					sessions.push(peer(version, &pair[0], &pair[1]).await);
				}
				let route = origins[0].route("live", origin::RouteOptions::hidden()).unwrap();
				let info = track::Info::default().with_timescale(Timescale::MILLI);
				let source = route.broadcast().create_track("token", info).unwrap();
				route.announce().unwrap();

				let viewer = origins.last().unwrap().consume();
				let live = viewer.follow("live", None).unwrap().available().await;
				let track = live.unwrap().unwrap().track("token").unwrap();
				let mut reader = track.subscribe(None).await.unwrap().ordered();

				let open = append(&source, 10, &["a", "b"]);
				assert_eq!(next(&mut reader).await, some(10, 0, "a"), "{case}");
				assert_eq!(next(&mut reader).await, some(10, 1, "b"), "{case}");

				// Drained but unended, so the read waits on this group until it is given up.
				let waiting = kio::clock::timeout(Duration::from_millis(100), next(&mut reader)).await;
				assert!(waiting.is_err(), "{case}: {waiting:?}");
				let mut held = Some(open);
				if aborted {
					held.take().unwrap().abort();
				}
				let newer = append(&source, 20, &["c", "d"]);
				assert_eq!(next(&mut reader).await, some(20, 0, "c"), "{case}");
				assert_eq!(next(&mut reader).await, some(20, 1, "d"), "{case}");

				newer.finish_at(21).unwrap();
				drop(held);
				let _finished = source.finish().unwrap();
				assert_eq!(next(&mut reader).await, None, "{case}");
			})
			.await
			.unwrap_or_else(|_| panic!("{case} timed out"));
		}
	}
}
