#![cfg(feature = "async")]

//! A publisher roams: its session goes silent without a close, it links again under the same
//! identity, sends the rest of its track and finishes it. A reader sees the track end once the
//! new session finished it, not once the dead one times out.

use crate::WithMax as _;
use crate::route_change::{link, produce_origin, settle, timed};

use std::time::Duration;

use kio::clock::Instant;
use moq_net::{Timescale, Timestamp, Version, frame::Frame, group, origin, track};

/// How long a group stays open, and until the next one opens.
const GROUP: Duration = Duration::from_millis(20);
/// The latency of a session that delivers nothing more, without a close.
const DEAD: Duration = Duration::from_secs(3600);
/// Between the publisher withdrawing its broadcast and finishing its track, so the relay goes
/// back to the dead route in between.
const LATE: Duration = Duration::from_millis(5);

/// What becomes of the publisher's first session to the relay.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Old {
	/// It serves to the end.
	Stays,
	/// It goes silent, and another replaces it.
	Dies,
	/// As [`Self::Dies`], having lost a group before one it delivered.
	Loses,
	/// As [`Self::Dies`], having lost the rest of a group before one it delivered.
	Cuts,
}

/// When the publisher finishes the group it still has open as it withdraws the broadcast.
#[derive(Clone, Copy, Debug)]
enum Last {
	/// Right before the track.
	Before,
	/// After the track, by [`LATE`].
	After,
}

fn open(track: &track::Producer, key: u64) -> group::Producer {
	let at = Timestamp::new(key, Timescale::MILLI).unwrap();
	track.append_group(Frame::new(at, b"a".to_vec())).unwrap()
}

/// End `group`, naming where only if it `ends`: a bare close leaves a relay unsure whether the
/// group is whole or was cut by a route change.
fn close(mut group: group::Producer, ends: bool) {
	let key = group.start;
	let at = Timestamp::new(key + 10, Timescale::MILLI).unwrap();
	group.write_frame(Frame::new(at, b"b".to_vec())).unwrap();
	match ends {
		true => group.finish_at(key + 20).unwrap(),
		false => group.finish().unwrap(),
	};
}

/// Publish through a relay, roaming partway if the old session goes, then withdraw the broadcast
/// and finish the track [`LATE`] after. Returns the frames the viewer read of each group, and how long
/// after the track and its last group finished the viewer saw it end.
async fn finish(old_session: Old, ends: bool, last: Last) -> (Vec<(u64, usize)>, Option<Duration>) {
	let version: Version = "moq-lite-07".parse().unwrap();
	let publisher = produce_origin(1);
	let relay = produce_origin(2);
	let viewer = produce_origin(3);
	let broadcast = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
	let track = broadcast.broadcast().create_track("audio", timed()).unwrap();
	broadcast.announce().unwrap();
	let old = link(version, &publisher, &relay).await;
	let _down = link(version, &relay, &viewer).await;
	let remote = (viewer.consume().follow("live", None).unwrap())
		.available()
		.await
		.unwrap()
		.unwrap();
	// Outlasts the redial, so nothing the old session lost is too old to ask the new one for.
	let prefs = track::Subscription::default().with_max(Duration::from_secs(60));
	let mut sub = remote.track("audio").unwrap().subscribe(prefs).await.unwrap();

	let read = kio::Producer::<(Vec<(u64, usize)>, Option<Instant>)>::default();
	let seen = read.consume();
	kio::clock::sim::spawn(async move {
		while let Some(mut group) = sub.recv_group().await.unwrap() {
			let key = group.start;
			let read = read.clone();
			kio::clock::sim::spawn(async move {
				let mut frames = 0;
				while group.read_frame().await.unwrap().is_some() {
					frames += 1;
				}
				read.write().ok().unwrap().0.push((key, frames));
			});
		}
		read.write().ok().unwrap().1 = Some(kio::clock::now());
	});

	let mut new = None;
	for index in 0..10 {
		// Settled around the loss, so only the group at index 2 loses anything.
		if index == 2 && old_session == Old::Loses {
			settle().await;
			old.server_transport.set_latency(DEAD);
		}
		if index == 3 && matches!(old_session, Old::Loses | Old::Cuts) {
			settle().await;
			old.server_transport.set_latency(Duration::ZERO);
		}
		if old_session != Old::Stays && index == 4 {
			settle().await;
			old.client_transport.set_latency(DEAD);
			old.server_transport.set_latency(DEAD);
		}
		if old_session != Old::Stays && index == 6 {
			new = Some(link(version, &publisher, &relay).await);
			settle().await;
		}
		let group = open(&track, index * 20);
		if index == 2 && old_session == Old::Cuts {
			settle().await;
			old.server_transport.set_latency(DEAD);
		}
		kio::clock::sleep(GROUP).await;
		close(group, ends);
	}
	let group = open(&track, 200);
	kio::clock::sleep(GROUP).await;
	broadcast.withdraw();
	kio::clock::sleep(LATE).await;
	let _finished = match last {
		Last::Before => {
			close(group, ends);
			track.finish().unwrap()
		}
		Last::After => {
			let finished = track.finish().unwrap();
			kio::clock::sleep(LATE).await;
			assert_eq!(seen.read().1, None, "ended with a group still open");
			close(group, ends);
			finished
		}
	};
	let at = kio::clock::now();
	kio::clock::sleep(Duration::from_secs(5)).await;
	drop(new);
	let (mut groups, ended) = seen.read().clone();
	groups.sort_unstable();
	(groups, ended.map(|ended| ended.saturating_duration_since(at)))
}

#[kio::test]
async fn a_roamed_publishers_finish_does_not_wait_for_its_dead_session() {
	let whole: Vec<_> = (0..=10).map(|index| (index * 20, 2)).collect();
	for ends in [true, false] {
		for last in [Last::Before, Last::After] {
			for old in [Old::Stays, Old::Dies, Old::Loses, Old::Cuts] {
				let (groups, ended) = finish(old, ends, last).await;
				let case = format!("old={old:?} ends={ends} last={last:?}");
				assert_eq!(groups, whole, "{case}");
				assert_eq!(ended, Some(Duration::ZERO), "{case}");
			}
		}
	}
}

/// A subscriber on the server the publisher roamed at reads one group at a time: it finishes the
/// group the dead session cut, from the new one, before it asks for the next.
#[kio::test]
async fn a_cut_group_read_to_its_end_first_does_not_hold_the_track() {
	let version: Version = "moq-lite-07".parse().unwrap();
	for all in [true, false] {
		let publisher = produce_origin(1);
		let server = produce_origin(2);
		let broadcast = publisher.route("live", origin::RouteOptions::hidden()).unwrap();
		let track = broadcast.broadcast().create_track("audio", timed()).unwrap();
		broadcast.announce().unwrap();
		let old = link(version, &publisher, &server).await;
		let live = server
			.consume()
			.follow("live", None)
			.unwrap()
			.available()
			.await
			.unwrap()
			.unwrap();
		let mut prefs = track::Subscription::default().with_max(Duration::from_secs(60));
		if all {
			prefs = prefs.with_ranges([track::Range::ALL]);
		}
		let mut sub = live.track("audio").unwrap().subscribe(prefs).await.unwrap();

		close(open(&track, 0), true);
		settle().await;
		let cut = open(&track, 20);
		settle().await;
		old.server_transport.set_latency(DEAD);
		close(cut, true);
		settle().await;
		old.server_transport.set_latency(Duration::ZERO);
		close(open(&track, 40), true);
		settle().await;
		let mut groups = Vec::new();
		for _ in 0..3 {
			groups.push(sub.recv_group().await.unwrap().unwrap());
		}
		groups.sort_by_key(|group| group.start);
		old.client_transport.set_latency(DEAD);
		old.server_transport.set_latency(DEAD);
		let _new = link(version, &publisher, &server).await;
		settle().await;
		close(open(&track, 60), true);
		let _finished = track.finish().unwrap();
		settle().await;

		let read = kio::clock::timeout(Duration::from_secs(5), async {
			let mut frames = Vec::new();
			for mut group in groups {
				while group.read_frame().await.unwrap().is_some() {
					frames.push(group.start);
				}
			}
			while let Some(mut group) = sub.recv_group().await.unwrap() {
				while group.read_frame().await.unwrap().is_some() {
					frames.push(group.start);
				}
			}
			frames
		});
		assert_eq!(read.await.ok(), Some(vec![0, 0, 20, 20, 40, 40, 60, 60]), "all={all}");
	}
}
