//! The `moq-net` that ships, as publisher and as subscriber, with a relay of `moq_host` between them. It knows neither moq-lite-08 nor
//! kixel-00 as they are now, so it is a second opinion on moq-transport, and on what goes between that and moq-lite.

// Miri would run all of `moq-net` too, which takes it hours.
#![cfg(not(miri))]

mod far;
mod net;

use far::{Relay, origin, soon};
use moq_net::{
	Session, Timescale, Timestamp, broadcast,
	datagram::{self, Datagram},
	frame::Frame,
	origin::{self as routes, RouteOptions},
	track::{self, Compression, Info, Range, Start, Subscription},
};
use net::moqt;

const DRAFTS: [u64; 4] = [moqt(18), moqt(20), moqt(22), moqt(23)];

/// The versions of the publisher and of the subscriber.
fn pairs() -> Vec<(u64, u64)> {
	let mut pairs = Vec::new();
	for one in DRAFTS {
		pairs.extend(DRAFTS.map(|other| (one, other)));
		pairs.extend([(one, 7), (7, one), (6, one), (one, 6)]);
	}
	pairs
}

fn ts(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

/// Writes a group of two frames, 5 ms apart, which spans the 100 ms from its key on.
fn write(track: &track::Producer, key: u64) {
	let mut group = track.append_group(Frame::new(ts(key), format!("{key}a"))).unwrap();
	group.write_frame(Frame::new(ts(key + 5), format!("{key}b"))).unwrap();
	group.finish_at(key + 100).unwrap();
}

struct Chain {
	_publisher: routes::Producer,
	route: Option<routes::Route>,
	datagrams: Option<datagram::Producer>,
	relay: Relay,
	_sessions: [Session; 2],
	remote: broadcast::Consumer,
	track: Option<track::Producer>,
}

impl Chain {
	async fn new((up, down): (u64, u64), info: Info, keys: &[u64]) -> Self {
		let (publisher, subscriber) = (origin(), origin());
		let route = publisher.route("cam", RouteOptions::hidden()).unwrap();
		let track = route.broadcast().create_track("video", info).unwrap();
		keys.iter().for_each(|key| write(&track, *key));
		let datagrams = route.broadcast().create_datagrams("voice", voice());
		route.announce().unwrap();
		let relay = Relay::new();
		let near = relay.dial(up, Some(&publisher), None).await;
		let far = relay.dial(down, None, Some(&subscriber)).await;
		let mut follow = subscriber.consume().follow("cam", None).unwrap();
		let remote = soon("the broadcast", follow.available()).await.unwrap().unwrap();
		Self { _publisher: publisher, route: Some(route), datagrams, relay, _sessions: [near, far], remote, track: Some(track) }
	}

	async fn subscribe(&self, start: Start) -> track::Subscriber {
		self.range(Range::from(start)).await
	}

	async fn range(&self, range: Range) -> track::Subscriber {
		let track = self.remote.track("video").unwrap();
		let wanted = Subscription::default().with_ranges([range]);
		soon("the track", track.subscribe(wanted)).await.unwrap()
	}

	fn close(self) {
		assert!(self.relay.are_open(), "a session was closed");
		self.relay.close();
	}
}

fn timed() -> Info {
	Info::default().with_timescale(Timescale::MILLI).with_max_age(None)
}

fn voice() -> datagram::Info {
	datagram::Info::default().with_timescale(Timescale::MILLI)
}

/// All that is in the next group.
async fn read(sub: &mut track::Subscriber) -> Option<Vec<String>> {
	let mut group = soon("a group", sub.recv_group()).await.expect("no error")?;
	let mut frames = Vec::new();
	while let Some(frame) = soon("a frame", group.read_frame()).await.unwrap() {
		frames.push(String::from_utf8(frame.payload.to_vec()).unwrap());
	}
	Some(frames)
}

fn whole(key: u64) -> Vec<String> {
	vec![format!("{key}a"), format!("{key}b")]
}

#[kio::test]
async fn a_live_track_goes_through() {
	for pair in pairs() {
		let mut chain = Chain::new(pair, timed(), &[0]).await;
		let mut sub = chain.subscribe(Start::LATEST).await;
		assert_eq!(read(&mut sub).await, Some(whole(0)), "{pair:?}");
		for key in [100, 200, 300] {
			write(chain.track.as_ref().unwrap(), key);
			assert_eq!(read(&mut sub).await, Some(whole(key)), "{pair:?}");
		}
		let end = chain.track.take().unwrap().finish().unwrap();
		assert_eq!(read(&mut sub).await, None, "{pair:?}");
		drop(end);
		chain.close();
	}
}

/// A frame is passed on as it comes, not once its group is whole.
#[kio::test]
async fn a_group_goes_through_frame_by_frame() {
	for pair in pairs() {
		let chain = Chain::new(pair, timed(), &[]).await;
		// A publisher of moq-lite-07 says nothing of a track without groups, so a subscriber of moq-transport waits for the first.
		let mut group = chain.track.as_ref().unwrap().append_group(Frame::new(ts(0), "0")).unwrap();
		let mut sub = chain.subscribe(Start::LATEST).await;
		let mut got = soon("a group", sub.recv_group()).await.unwrap().unwrap();
		for index in 0..5u64 {
			let frame = soon("a frame", got.read_frame()).await.unwrap().unwrap();
			assert_eq!(frame.payload, index.to_string(), "{pair:?}");
			if pair.0 != 6 && pair.1 != 6 {
				assert_eq!(frame.timestamp, ts(index * 10), "{pair:?}");
			}
			if index < 4 {
				group.write_frame(Frame::new(ts(index * 10 + 10), (index + 1).to_string())).unwrap();
			}
		}
		group.finish_at(100).unwrap();
		assert!(soon("the end", got.read_frame()).await.unwrap().is_none(), "{pair:?}");
		chain.close();
	}
}

#[kio::test]
async fn a_subscriber_looks_back() {
	for pair in pairs() {
		let chain = Chain::new(pair, timed(), &[0, 100, 200, 300]).await;
		let mut sub = chain.subscribe(Start::Oldest).await;
		let mut had = Vec::new();
		for _ in 0..4 {
			had.extend(read(&mut sub).await);
		}
		had.sort();
		assert_eq!(had, [0, 100, 200, 300].map(whole), "{pair:?}");
		write(chain.track.as_ref().unwrap(), 400);
		assert_eq!(read(&mut sub).await, Some(whole(400)), "{pair:?}");
		chain.close();
	}
}

/// Only a peer that knows of it gets it as it is, and each gets the same frames in the end.
#[kio::test]
async fn a_compressed_track_goes_through() {
	for pair in pairs() {
		let chain = Chain::new(pair, timed().with_compression(Compression::Deflate), &[]).await;
		let large = "all alike ".repeat(2000);
		let mut group = chain.track.as_ref().unwrap().append_group(Frame::new(ts(0), large.clone())).unwrap();
		group.write_frame(Frame::new(ts(5), large.clone())).unwrap();
		group.finish_at(100).unwrap();
		let mut sub = chain.subscribe(Start::LATEST).await;
		assert_eq!(read(&mut sub).await, Some(vec![large.clone(), large]), "{pair:?}");
		chain.close();
	}
}

#[kio::test]
async fn a_track_that_is_not_there_is_refused() {
	for pair in pairs() {
		let chain = Chain::new(pair, timed(), &[0]).await;
		let track = chain.remote.track("audio").unwrap();
		let refused = async {
			match track.subscribe(Subscription::default()).await {
				Err(_) => true,
				// Older versions say so only by the end of it.
				Ok(mut sub) => sub.recv_group().await.is_err(),
			}
		};
		assert!(soon("a refusal", refused).await, "{pair:?}");
		chain.close();
	}
}

#[kio::test]
async fn a_bounded_range_ends() {
	for pair in pairs() {
		let chain = Chain::new(pair, timed(), &[0, 100, 200, 300]).await;
		let mut range = Range::from(Start::Time(100));
		range.end = Some(299);
		let mut sub = chain.range(range).await;
		let mut had = Vec::new();
		while let Some(group) = read(&mut sub).await {
			had.push(group);
		}
		had.sort();
		// Those of moq-lite-06 count their groups, and have no times to go by.
		let is_counted = pair.0 == 6 || pair.1 == 6;
		if pair.1 == 7 && had.first() == Some(&whole(0)) {
			// A subscriber of moq-lite-07 asks which group has that time. Nobody can ask a peer of moq-transport for that, so it
			// gets those before, too.
			had.remove(0);
		}
		assert!(had == [100, 200].map(whole) || is_counted, "{pair:?}: {had:?}");
		chain.close();
	}
}

/// A group that its publisher gives up is never a whole one.
#[kio::test]
async fn a_cut_group_is_not_whole() {
	for pair in pairs() {
		let chain = Chain::new(pair, timed(), &[]).await;
		let mut group = chain.track.as_ref().unwrap().append_group(Frame::new(ts(0), "0")).unwrap();
		let mut sub = chain.subscribe(Start::LATEST).await;
		let mut got = soon("a group", sub.recv_group()).await.unwrap().unwrap();
		assert_eq!(soon("a frame", got.read_frame()).await.unwrap().unwrap().payload, "0", "{pair:?}");
		group.write_frame(Frame::new(ts(5), "1")).unwrap();
		drop(group);
		let is_whole = loop {
			match soon("a frame or the end", got.read_frame()).await {
				Ok(Some(_)) => {}
				Ok(None) => break true,
				Err(_) => break false,
			}
		};
		assert!(!is_whole, "{pair:?}");
		chain.close();
	}
}

#[kio::test]
async fn a_broadcast_ends() {
	for pair in pairs() {
		let mut chain = Chain::new(pair, timed(), &[0]).await;
		let mut sub = chain.subscribe(Start::LATEST).await;
		assert_eq!(read(&mut sub).await, Some(whole(0)), "{pair:?}");
		drop((chain.track.take().unwrap().finish().unwrap(), chain.datagrams.take(), chain.route.take()));
		assert_eq!(read(&mut sub).await, None, "{pair:?}");
		soon("the end of the broadcast", chain.remote.closed()).await;
		chain.close();
	}
}

#[kio::test]
async fn datagrams_go_through() {
	for pair in pairs() {
		// Moq-lite-06 has none.
		if pair.0 == 6 || pair.1 == 6 {
			continue;
		}
		let mut chain = Chain::new(pair, timed(), &[0]).await;
		let mut consumer = chain.remote.datagrams("voice").unwrap();
		let mut track = chain.datagrams.take().unwrap();
		// Nobody says when the publisher has a reader but it itself.
		let wanted = async {
			let _ = kio::clock::timeout(std::time::Duration::from_secs(1), consumer.info()).await;
		};
		wanted.await;
		for (at, payload) in [&b"one"[..], &[7; 900]].into_iter().enumerate() {
			let datagram = Datagram::new(ts(at as u64 * 20), payload.to_vec());
			track.write(datagram.clone()).unwrap();
			let got = soon("a datagram", consumer.recv()).await.unwrap().unwrap();
			assert_eq!((got.payload, got.timestamp), (datagram.payload, datagram.timestamp), "{pair:?}");
		}
		track.finish();
		chain.close();
	}
}
