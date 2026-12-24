#![cfg(feature = "async")]

//! A publisher that reconnects, ends its track and leaves, while the session it left stays
//! silent: the reader learns the end from the new session, never from the old one timing out.
//! Mirrors the JS `reconnect.test.ts`.

use crate::support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use moq_net::{Error, StreamError, Timestamp, Version, frame::Frame, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TRIP: Duration = Duration::from_millis(20);
/// Well past any wait for data in flight.
const SETTLED: Duration = Duration::from_secs(60);

fn produce_origin(hop: u64) -> origin::Producer {
	let (producer, driver) = origin::Producer::new(origin::Config::new(std::num::NonZeroU64::new(hop).unwrap()));
	support::harness::spawn(driver);
	producer
}

/// A session carrying `caller`'s broadcasts to `server`.
async fn dial(caller: &origin::Producer, server: &origin::Producer) -> MockPair {
	let version: Version = "moq-lite-07".parse().unwrap();
	let mut options = MockConnectOptions::new(version);
	options.client_publish = Some(caller.consume());
	options.server_subscribe = Some(server.clone());
	options.latency = TRIP;
	connect_mock(options).await
}

/// Deliver nothing more either way without closing, as when the caller's address changes.
fn silence(session: &MockPair) {
	session.client_transport.set_latency(Duration::from_secs(36000));
	session.server_transport.set_latency(Duration::from_secs(36000));
}

fn frame(n: u64) -> Frame {
	Frame::new(Timestamp::from_millis(n * 20).unwrap(), n.to_string().into_bytes())
}

/// What a reader got: each frame, each group's end, and the track's.
type Log = Arc<Mutex<Vec<String>>>;

async fn read(mut sub: track::Subscriber, log: Log) {
	let push = |line: String| log.lock().unwrap().push(line);
	loop {
		match sub.recv_group().await {
			Ok(Some(mut group)) => loop {
				match group.read_frame().await {
					Ok(Some(frame)) => push(String::from_utf8(frame.payload.to_vec()).unwrap()),
					Ok(None) => break push("fin".into()),
					Err(_) => break push("cut".into()),
				}
			},
			Ok(None) => return push("end".into()),
			Err(_) => return push("error".into()),
		}
	}
}

#[derive(Clone, Copy, Debug)]
struct Case {
	/// Reconnect partway, leaving the first session silent.
	redial: bool,
	/// Finish the last group, rather than drop its writer short.
	whole: bool,
	/// Close the broadcast this many trips after finishing the track.
	close: Option<u32>,
}

/// Read a track its publisher finishes as `case` says, checking it before the silent session dies.
async fn hang_up(case: Case) {
	let caller = produce_origin(1);
	let server = produce_origin(2);
	let route = caller.route("call", origin::RouteOptions::default()).unwrap();
	let info = track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None);
	let audio = route.broadcast().create_track("audio", info).unwrap();
	let first = dial(&caller, &server).await;
	route.announce().unwrap();
	kio::clock::sleep(TRIP * 5).await;

	let mut call = server.consume().follow("call", None).unwrap();
	let call = call.available().await.unwrap().unwrap();
	let sub = call.track("audio").unwrap().subscribe(None).await.unwrap();
	let log = Log::default();
	let _reading = kio::clock::sim::spawn(read(sub, log.clone()));

	let mut group = audio.append_group(frame(0)).unwrap();
	kio::clock::sleep(TRIP * 5).await;
	let mut _second = None;
	if case.redial {
		silence(&first);
		_second = Some(dial(&caller, &server).await);
		kio::clock::sleep(TRIP * 10).await;
	}
	group.write_frame(frame(1)).unwrap();
	group.finish().unwrap();
	let mut group = audio.append_group(frame(2)).unwrap();
	group.write_frame(frame(3)).unwrap();
	kio::clock::sleep(TRIP * 5).await;

	if case.whole {
		group.finish().unwrap();
	} else {
		drop(group);
	}
	// Dropped, as a publisher that leaves does, so its route answers nothing more for the track.
	drop(audio.finish().unwrap());
	if let Some(trips) = case.close {
		kio::clock::sleep(TRIP * trips).await;
		route.broadcast().close();
	}
	kio::clock::sleep(SETTLED).await;

	let last = if case.whole { "fin" } else { "cut" };
	let want = ["0", "1", "fin", "2", "3", last, "end"];
	assert_eq!(*log.lock().unwrap(), want, "{case:?}");

	first.client.abort(Error::Stream(StreamError::Cancel));
	first.server.abort(Error::Stream(StreamError::Cancel));
	kio::clock::sleep(SETTLED).await;
	assert_eq!(*log.lock().unwrap(), want, "{case:?}, once the first session died");
}

async fn hang_up_every_way(redial: bool) {
	for whole in [true, false] {
		for close in [None, Some(0), Some(1), Some(5)] {
			hang_up(Case { redial, whole, close }).await;
		}
	}
}

#[kio::test]
async fn a_finished_track_ends_while_an_old_session_is_silent() {
	hang_up_every_way(true).await;
}

/// Its only session refuses the rest of a group reset short, and no other will ever hold more.
#[kio::test]
async fn a_finished_track_ends_with_no_other_session() {
	hang_up_every_way(false).await;
}

/// A newer session announces, then goes silent before it answers for the track.
#[kio::test]
async fn a_finished_track_ends_past_a_newer_session_gone_silent() {
	for trips in 0..=3 {
		let caller = produce_origin(1);
		let server = produce_origin(2);
		let route = caller.route("call", origin::RouteOptions::default()).unwrap();
		let info = track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(None);
		let audio = route.broadcast().create_track("audio", info).unwrap();
		let _first = dial(&caller, &server).await;
		route.announce().unwrap();
		kio::clock::sleep(TRIP * 5).await;

		let mut call = server.consume().follow("call", None).unwrap();
		let call = call.available().await.unwrap().unwrap();
		let sub = call.track("audio").unwrap().subscribe(None).await.unwrap();
		let log = Log::default();
		let _reading = kio::clock::sim::spawn(read(sub, log.clone()));
		let mut group = audio.append_group(frame(0)).unwrap();
		kio::clock::sleep(TRIP * 5).await;

		let second = dial(&caller, &server).await;
		kio::clock::sleep(TRIP * trips).await;
		silence(&second);
		group.write_frame(frame(1)).unwrap();
		group.finish().unwrap();
		drop(audio.finish().unwrap());
		route.broadcast().close();
		kio::clock::sleep(SETTLED).await;
		assert_eq!(
			*log.lock().unwrap(),
			["0", "1", "fin", "end"],
			"silent after {trips} trips"
		);
	}
}
