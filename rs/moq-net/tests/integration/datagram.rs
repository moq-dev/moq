#![cfg(feature = "async")]

//! Datagram tracks end to end over the mock transport: what a publisher's datagram track
//! delivers to a remote consumer on each version, and what the consumer's priority and
//! demand do to the publisher.
//!
//! The mock delivers datagrams in order and loses none, so every wait is on an observable
//! event. A remote consumer takes datagrams once its request reached the publisher, which
//! sees it as a priority, and the answer came back, which the consumer sees as its info, so
//! each test waits for both before writing. A datagram and the track's end take different
//! paths, so each test reads its datagrams before ending the track.

use crate::support;
use crate::support::EveryRange;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::{Error, StreamError, Timescale, Timestamp, Version, broadcast, datagram, origin};
use support::datagram_priority;
use support::harness::{MockPair, peer_with_latency};

const TIMEOUT: Duration = Duration::from_secs(10);

const TRACK: &str = "audio";

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

fn millis(ms: u64) -> Timestamp {
	Timestamp::from_millis(ms).unwrap()
}

fn timed() -> datagram::Info {
	datagram::Info::default().with_timescale(Timescale::MILLI)
}

/// A broadcast published at the first of a chain of origins, one session per hop, each hop
/// on its own version.
struct Chain {
	nodes: Vec<origin::Producer>,
	pairs: Vec<MockPair>,
	publication: origin::Route,
}

impl Chain {
	async fn new(hops: &[&str]) -> Self {
		Self::with_latency(hops, Duration::ZERO).await
	}

	/// A chain whose every link delays stream data by `latency` each way.
	async fn with_latency(hops: &[&str], latency: Duration) -> Self {
		let nodes: Vec<_> = (1..=hops.len() as u64 + 1).map(produce_origin).collect();
		let mut pairs = Vec::new();
		for (pair, version) in nodes.windows(2).zip(hops) {
			let version = version.parse::<Version>().unwrap();
			pairs.push(peer_with_latency(version, &pair[0], &pair[1], latency).await);
		}
		let publication = nodes[0].route("room", moq_net::origin::RouteOptions::hidden()).unwrap();
		publication.announce().unwrap();
		Self {
			nodes,
			pairs,
			publication,
		}
	}

	/// The broadcast as the last node sees it, once announced there: versions before
	/// lite-05 can't ask a peer about a path it has not announced.
	async fn remote(&self) -> broadcast::Consumer {
		let consumer = self.nodes.last().unwrap().consume();
		kio::clock::timeout(TIMEOUT, support::announced(&consumer, "room"))
			.await
			.expect("announce timeout");
		kio::clock::timeout(TIMEOUT, consumer.request("room", None))
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
	}

	/// A remote consumer of `producer`'s track that takes its datagrams.
	///
	/// The consumer takes `priority` first, so the publisher seeing it can't be anything
	/// but this consumer's request.
	async fn consume(&self, producer: &datagram::Producer, priority: i8) -> datagram::Consumer {
		let mut consumer = self.remote().await.datagrams(producer.name()).unwrap();
		consumer.set_priority(priority);
		kio::clock::timeout(TIMEOUT, datagram_priority(producer, Some(priority)))
			.await
			.expect("the request never reached the publisher");
		kio::clock::timeout(TIMEOUT, consumer.info())
			.await
			.expect("info timeout")
			.expect("the publisher answered");
		consumer
	}
}

async fn recv(consumer: &mut datagram::Consumer) -> Result<Option<moq_net::datagram::Datagram>, Error> {
	kio::clock::timeout(TIMEOUT, consumer.recv())
		.await
		.expect("recv timeout")
}

/// A datagram track reaches a remote consumer with each datagram's timestamp and
/// payload, from when the consumer joined, and the publisher's finish ends it cleanly.
#[kio::test]
async fn a_datagram_track_crosses_a_session() {
	for timescale in [Some(Timescale::MILLI), None] {
		let chain = Chain::new(&["moq-lite-07"]).await;
		let info = datagram::Info::default().with_timescale(timescale).with_priority(3);
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, info).unwrap();
		// A scale-less datagram's timestamp is its bare key.
		let timestamp = |ms, key| timescale.map_or(moq_net::Timestamp::unscaled(key), |_| millis(ms));
		// Nobody reads it yet, so nobody ever will.
		producer
			.write(moq_net::datagram::Datagram::new(timestamp(1, 0), &b"early"[..]))
			.unwrap();

		let mut consumer = chain.consume(&producer, 0).await;
		assert_eq!(consumer.info().await.unwrap(), info, "{timescale:?}");
		producer
			.write(moq_net::datagram::Datagram::new(timestamp(2, 1), &b"live"[..]))
			.unwrap();
		let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
		assert_eq!(datagram.timestamp, timestamp(2, 1), "{timescale:?}");
		assert_eq!(&datagram.payload[..], b"live", "{timescale:?}");

		producer.finish();
		assert!(recv(&mut consumer).await.unwrap().is_none(), "{timescale:?}");
	}
}

/// A publisher dropping its datagram track unfinished ends the remote consumer with an error
/// rather than a clean end.
#[kio::test]
async fn a_dropped_datagram_track_ends_its_remote_consumer() {
	let chain = Chain::new(&["moq-lite-07"]).await;
	let producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let mut consumer = chain.consume(&producer, 0).await;
	drop(producer);
	let end = recv(&mut consumer).await;
	assert!(matches!(end, Err(Error::Stream(StreamError::Internal))), "{end:?}");
}

/// A consumer's priority, raised or lowered, is what the publisher sees, including a change
/// made after the request reached the publisher but before its answer came back.
#[kio::test]
async fn a_consumer_priority_reaches_the_publisher() {
	let chain = Chain::with_latency(&["moq-lite-07"], Duration::from_millis(10)).await;
	let producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let mut consumer = chain.remote().await.datagrams(TRACK).unwrap();
	kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
		.await
		.expect("the request never reached the publisher");
	for priority in [5, -3] {
		consumer.set_priority(priority);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(priority)))
			.await
			.unwrap_or_else(|_| panic!("priority {priority} never arrived"));
	}
}

/// Dropping the last remote consumer ends the subscription upstream.
#[kio::test]
async fn the_last_consumer_leaving_ends_the_subscription() {
	let chain = Chain::new(&["moq-lite-07"]).await;
	let producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let consumer = chain.consume(&producer, 0).await;
	drop(consumer);
	kio::clock::timeout(TIMEOUT, datagram_priority(&producer, None))
		.await
		.expect("the publisher still serves it");
}

/// A relay carries datagrams, priority, and the end across both of its lite-07 hops.
#[kio::test]
async fn a_relay_carries_a_datagram_track() {
	let chain = Chain::new(&["moq-lite-07", "moq-lite-07"]).await;
	let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let mut consumer = chain.consume(&producer, 2).await;

	producer
		.write(moq_net::datagram::Datagram::new(millis(5), &b"relayed"[..]))
		.unwrap();
	let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
	assert_eq!(datagram.timestamp, millis(5));
	assert_eq!(&datagram.payload[..], b"relayed");

	consumer.set_priority(4);
	kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(4)))
		.await
		.expect("the priority never crossed the relay");

	producer.finish();
	assert!(recv(&mut consumer).await.unwrap().is_none());
}

/// A relay losing the route a datagram reader is on moves the reader to the identity's next one,
/// on versions carrying datagrams either way, and asks each replica only while it serves.
#[kio::test]
async fn a_relay_moves_a_datagram_reader_to_the_next_route() {
	for down in ["moq-lite-07", "moq-lite-06", "moq-lite-05"] {
		let relay = produce_origin(10);
		let reader = produce_origin(11);
		let identity = moq_net::Identity::random();
		let mut replicas = Vec::new();
		for hop in 1..=3 {
			let origin = produce_origin(hop);
			let route = origin
				.route(
					"room",
					origin::RouteOptions::hidden().with_identity(identity.clone(), 0),
				)
				.unwrap();
			let track = route.broadcast().create_datagrams(TRACK, timed()).unwrap();
			route.announce().unwrap();
			let version = "moq-lite-07".parse::<Version>().unwrap();
			let link = crate::route_change::priced_link(version, &origin, &relay, Some(hop * 1_000)).await;
			replicas.push((origin, route, track, link));
		}
		let _downstream = peer_with_latency(down.parse::<Version>().unwrap(), &relay, &reader, Duration::ZERO).await;
		let consumer = reader.consume();
		kio::clock::timeout(TIMEOUT, support::announced(&consumer, "room"))
			.await
			.expect("announce timeout");
		let remote = kio::clock::timeout(TIMEOUT, consumer.request("room", None))
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves");
		let mut datagrams = remote.datagrams(TRACK).unwrap();
		datagrams.set_priority(6);

		for (index, (_origin, _route, mut track, link)) in replicas.into_iter().enumerate() {
			kio::clock::timeout(TIMEOUT, datagram_priority(&track, Some(6)))
				.await
				.unwrap_or_else(|_| panic!("{down}: replica {index} was never asked"));
			kio::clock::timeout(TIMEOUT, datagrams.info())
				.await
				.expect("info timeout")
				.unwrap_or_else(|err| panic!("{down}: replica {index}: {err:?}"));
			// The relay takes the answer, and the reader's hop is already open, before this flows.
			kio::clock::sleep(Duration::from_millis(50)).await;
			let key = index as u64 + 1;
			track
				.write(moq_net::datagram::Datagram::new(millis(key), &b"replica"[..]))
				.unwrap();
			let datagram = recv(&mut datagrams)
				.await
				.unwrap_or_else(|err| panic!("{down}: replica {index}: {err:?}"))
				.expect("a datagram");
			assert_eq!(datagram.timestamp.value(), key, "{down}");
			drop(link);
		}
	}
}

/// A stream track and a datagram track of the same name are separate tracks: each carries
/// only its own data and ends on its own.
#[kio::test]
async fn a_stream_track_and_a_datagram_track_share_a_name_independently() {
	let chain = Chain::new(&["moq-lite-07"]).await;
	let mut track = chain
		.publication
		.broadcast()
		.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
		.unwrap();
	let mut datagrams = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let remote = chain.remote().await;
	let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
		.await
		.expect("subscribe timeout")
		.expect("subscribe");
	support::harness::subscribed(&track).await;
	let mut consumer = chain.consume(&datagrams, 0).await;

	datagrams
		.write(moq_net::datagram::Datagram::new(millis(1), &b"datagram"[..]))
		.unwrap();
	track.write_frame(Frame::new(millis(2), &b"frame"[..])).unwrap();
	let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
	assert_eq!(datagram.timestamp, millis(1));
	assert_eq!(&datagram.payload[..], b"datagram");
	datagrams.finish();
	assert!(recv(&mut consumer).await.unwrap().is_none());

	// The datagram track's end leaves the stream track live, with only its own groups.
	let mut group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.expect("a group");
	// A one-frame group starts at its frame, in the track's milliseconds.
	assert_eq!(group.start, 2);
	assert_eq!(
		&group.read_frame().await.unwrap().expect("a frame").payload[..],
		b"frame"
	);
	track.write_frame(Frame::new(millis(3), &b"after"[..])).unwrap();
	let group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.expect("a group");
	assert_eq!(group.start, 3);
}

/// On lite-07 a name that has only a datagram track has no stream track to subscribe to.
#[kio::test]
async fn a_lite07_stream_subscription_never_takes_datagrams() {
	let chain = Chain::new(&["moq-lite-07"]).await;
	let _datagrams = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let remote = chain.remote().await;
	let result = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
		.await
		.expect("subscribe timeout");
	let Err(err) = result else {
		panic!("subscribed to a stream track that does not exist");
	};
	assert!(matches!(err, Error::Stream(StreamError::NotFound)), "{err:?}");
}

/// Lite-05/06 and moq-transport carry a datagram track as a SUBSCRIBE of its name, keeping only the group
/// datagrams. Both ends run this crate, so this covers asking an old publisher for a
/// datagram track and serving an old subscriber's SUBSCRIBE from one.
#[kio::test]
async fn legacy_versions_map_a_datagram_track_onto_a_subscription() {
	for version in [
		"moq-lite-05",
		"moq-lite-06",
		"moq-transport-18",
		"moq-transport-20",
		"moq-transport-22",
	] {
		let chain = Chain::new(&[version]).await;
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
		producer
			.write(moq_net::datagram::Datagram::new(millis(1), &b"early"[..]))
			.unwrap();
		// A priority other than the default, which the TRACK lookup ahead of the SUBSCRIBE
		// holds while it is answered.
		let mut consumer = chain.consume(&producer, 3).await;
		// Lite-05/06 drop their timestamps on receipt, as they do a frame's.
		let lite = version.starts_with("moq-lite");
		assert_eq!(
			consumer.info().await.unwrap().timescale,
			(!lite).then_some(Timescale::MILLI),
			"{version}"
		);

		producer
			.write(moq_net::datagram::Datagram::new(millis(9), &b"mapped"[..]))
			.unwrap();
		let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
		// moq-transport carries the timestamp as the Group ID, in the track's units. Lite-05/06
		// drop theirs on receipt, so the sequence, the sender's key, stands in.
		let expected = match lite {
			true => Timestamp::unscaled(millis(9).value()),
			false => millis(9),
		};
		assert_eq!(datagram.timestamp, expected, "{version}");
		assert_eq!(&datagram.payload[..], b"mapped", "{version}");

		consumer.set_priority(6);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(6)))
			.await
			.unwrap_or_else(|_| panic!("{version}: the priority never arrived"));

		producer.finish();
		assert!(recv(&mut consumer).await.unwrap().is_none(), "{version}");
	}
}

/// Lite-05/06 carry a name's stream track and datagram track on one subscription, so a name
/// with both delivers each to its own reader, directly and through a relay whose hops are
/// both old. The datagrams ride the subscription, at its priority.
#[kio::test]
async fn legacy_versions_carry_both_kinds_of_a_name() {
	for hops in [&["moq-lite-05"][..], &["moq-lite-06"], &["moq-lite-06", "moq-lite-06"]] {
		let chain = Chain::new(hops).await;
		let mut track = chain
			.publication
			.broadcast()
			.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		// Another scale than the stream track's, whose TRACK_INFO declares the one both
		// kinds are stamped in on the wire.
		let info = datagram::Info::default().with_timescale(Timescale::MICRO);
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, info).unwrap();
		let remote = chain.remote().await;
		let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
			.await
			.expect("subscribe timeout")
			.unwrap_or_else(|err| panic!("{hops:?}: {err:?}"));
		// The publisher sends the datagrams on the stream subscription.
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
			.await
			.unwrap_or_else(|_| panic!("{hops:?}: the subscription never carried the datagrams"));
		let mut consumer = remote.datagrams(TRACK).unwrap();
		kio::clock::timeout(TIMEOUT, consumer.info())
			.await
			.expect("info timeout")
			.unwrap_or_else(|err| panic!("{hops:?}: {err:?}"));

		producer
			.write(moq_net::datagram::Datagram::new(millis(1), &b"datagram"[..]))
			.unwrap();
		let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
		assert_eq!(&datagram.payload[..], b"datagram", "{hops:?}");
		// Lite-05/06 drop their timestamps on receipt: a datagram's time is its sequence, the
		// sender's key in its own (microsecond) units.
		assert_eq!(
			datagram.timestamp,
			Timestamp::unscaled(millis(1).convert(Timescale::MICRO).unwrap().value()),
			"{hops:?}"
		);

		track.write_frame(Frame::new(millis(2), &b"frame"[..])).unwrap();
		let mut group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
			.await
			.expect("group timeout")
			.unwrap()
			.expect("a group");
		assert_eq!(
			&group.read_frame().await.unwrap().expect("a frame").payload[..],
			b"frame",
			"{hops:?}"
		);

		let subscription = subscriber.subscription().prioritized(6);
		subscriber.update(subscription).unwrap();
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(6)))
			.await
			.unwrap_or_else(|_| panic!("{hops:?}: the priority never arrived"));
	}
}

/// A lite-06 source can't say which kind a track is, so a name with both reaches moq-transport
/// as one subscription whose datagrams keep the key they arrived under, beside the stream
/// track's groups.
#[kio::test]
async fn a_lite_06_mixed_name_keeps_both_kinds_over_moq_transport() {
	let chain = Chain::new(&["moq-lite-06", "moq-transport-23"]).await;
	let mut track = chain
		.publication
		.broadcast()
		.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
		.unwrap();
	let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let remote = chain.remote().await;
	let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
		.await
		.expect("subscribe timeout")
		.unwrap();
	kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
		.await
		.expect("the subscription never carried the datagrams");
	let mut consumer = remote.datagrams(TRACK).unwrap();
	kio::clock::timeout(TIMEOUT, consumer.info())
		.await
		.expect("info timeout")
		.unwrap();

	producer
		.write(moq_net::datagram::Datagram::new(millis(9), &b"datagram"[..]))
		.unwrap();
	let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
	assert_eq!(&datagram.payload[..], b"datagram");
	// The lite-06 hop dropped the wire timestamp, so the key stands in.
	assert_eq!(datagram.timestamp, Timestamp::unscaled(millis(9).value()));

	track.write_frame(Frame::new(millis(2), &b"frame"[..])).unwrap();
	let mut group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
		.await
		.expect("group timeout")
		.unwrap()
		.expect("a group");
	assert_eq!(
		&group.read_frame().await.unwrap().expect("a frame").payload[..],
		b"frame"
	);
}

/// A local source keeps a name's stream track and datagram track apart, so moq-transport,
/// which has one key space per name, carries only the stream track of a name that has one.
#[kio::test]
async fn moq_transport_carries_only_the_stream_track_of_a_mixed_name() {
	for hops in [&["moq-transport-18"][..], &["moq-transport-22", "moq-transport-23"]] {
		let chain = Chain::new(hops).await;
		let mut track = chain
			.publication
			.broadcast()
			.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
		let remote = chain.remote().await;
		let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
			.await
			.expect("subscribe timeout")
			.unwrap_or_else(|err| panic!("{hops:?}: {err:?}"));
		let mut consumer = remote.datagrams(TRACK).unwrap();

		producer
			.write(moq_net::datagram::Datagram::new(millis(1), &b"datagram"[..]))
			.unwrap();
		track.write_frame(Frame::new(millis(2), &b"frame"[..])).unwrap();
		let mut group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
			.await
			.expect("group timeout")
			.unwrap()
			.expect("a group");
		assert_eq!(
			&group.read_frame().await.unwrap().expect("a frame").payload[..],
			b"frame",
			"{hops:?}"
		);
		assert!(
			kio::clock::timeout(std::time::Duration::from_millis(500), consumer.recv())
				.await
				.is_err(),
			"{hops:?}: a datagram shared the stream track's keys"
		);
	}
}

/// On lite-05/06 the datagrams a stream track's subscription carries end as it does: a
/// stream track dropped unfinished ends its datagram reader with an error, not a finish.
#[kio::test]
async fn lite06_shared_datagrams_end_with_their_subscription() {
	let chain = Chain::new(&["moq-lite-06"]).await;
	let track = chain
		.publication
		.broadcast()
		.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
		.unwrap();
	let producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let remote = chain.remote().await;
	let _subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
		.await
		.expect("subscribe timeout")
		.expect("subscribe");
	kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
		.await
		.expect("the subscription never carried the datagrams");
	let mut consumer = remote.datagrams(TRACK).unwrap();
	kio::clock::timeout(TIMEOUT, consumer.info())
		.await
		.expect("info timeout")
		.expect("info");

	drop(track);
	let end = recv(&mut consumer).await;
	assert!(matches!(end, Err(Error::Stream(StreamError::Internal))), "{end:?}");
}

/// On lite-05/06 a stream track finished past the bounded range read of it still ends the
/// datagrams that subscription carried cleanly, though its reader keeps the copy.
#[kio::test]
async fn shared_datagrams_end_with_a_track_read_short_of_its_end() {
	for version in ["moq-lite-05", "moq-lite-06"] {
		for (end, groups) in [(500, 0), (1500, 1)] {
			let case = format!("{version} through {end}");
			let chain = Chain::new(&[version]).await;
			let info = moq_net::track::Info::default()
				.with_timescale(Timescale::MILLI)
				.with_max_age(None);
			let mut track = chain.publication.broadcast().create_track(TRACK, info).unwrap();
			for ms in [1000, 2000] {
				track.write_frame(Frame::new(millis(ms), &b"frame"[..])).unwrap();
			}
			let producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
			let remote = chain.remote().await;
			let bounded = moq_net::track::Subscription::default().with_ranges([support::keys(0..end)]);
			let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(bounded))
				.await
				.expect("subscribe timeout")
				.unwrap_or_else(|err| panic!("{case}: {err:?}"))
				.ordered();
			kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
				.await
				.unwrap_or_else(|_| panic!("{case}: the subscription never carried the datagrams"));
			let mut consumer = remote.datagrams(TRACK).unwrap();
			kio::clock::timeout(TIMEOUT, consumer.info())
				.await
				.expect("info timeout")
				.unwrap_or_else(|err| panic!("{case}: {err:?}"));

			let _track = track.finish().unwrap();
			let read = async {
				let mut got = 0;
				while subscriber.next_group().await.unwrap().is_some() {
					got += 1;
				}
				got
			};
			assert_eq!(kio::clock::timeout(TIMEOUT, read).await.expect(&case), groups, "{case}");
			assert!(recv(&mut consumer).await.unwrap().is_none(), "{case}");
		}
	}
}

/// A lite-05/06 subscriber reads a name as a stream track, as one predating datagram tracks
/// does, so the datagram fallback ends with SUBSCRIBE_END ahead of its FIN: a FIN alone
/// is a protocol violation there.
#[kio::test]
async fn lite05_and_lite06_finish_a_datagram_track_as_a_stream_subscriber_expects() {
	for version in ["moq-lite-05", "moq-lite-06"] {
		let chain = Chain::new(&[version]).await;
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
		let remote = chain.remote().await;
		let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
			.await
			.expect("subscribe timeout")
			.unwrap_or_else(|err| panic!("{version}: {err:?}"));
		// Only the SUBSCRIBE carries an update, so the publisher seeing it serves the
		// subscription from the datagram track.
		let subscription = subscriber.subscription().prioritized(5);
		subscriber.update(subscription).unwrap();
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(5)))
			.await
			.unwrap_or_else(|_| panic!("{version}: the subscription never reached the publisher"));
		producer
			.write(moq_net::datagram::Datagram::new(millis(1), &b"datagram"[..]))
			.unwrap();
		producer.finish();
		let end = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
			.await
			.expect("end timeout");
		match end {
			Ok(None) => {}
			Ok(Some(group)) => panic!("{version}: a group {}", group.start),
			Err(err) => panic!("{version}: {err:?}"),
		}
	}
}

/// Lite-05/06 serve a name from a datagram handler's answer without waiting for the stream
/// handler, which may leave a name it doesn't serve unanswered.
#[kio::test]
async fn lite05_and_lite06_answer_a_datagram_request_beside_a_silent_stream_handler() {
	for version in ["moq-lite-05", "moq-lite-06"] {
		let chain = Chain::new(&[version]).await;
		// Never polled: a stream lookup of the name waits on it for good.
		let requests = chain.publication.broadcast().requests();
		let mut handler = requests.datagrams();
		let mut consumer = chain.remote().await.datagrams(TRACK).unwrap();
		let request = kio::clock::timeout(TIMEOUT, handler.requested())
			.await
			.unwrap_or_else(|_| panic!("{version}: the request never reached the handler"))
			.unwrap();
		assert_eq!(request.name(), TRACK, "{version}");
		let mut producer = request.accept(timed());
		kio::clock::timeout(TIMEOUT, consumer.info())
			.await
			.unwrap_or_else(|_| panic!("{version}: the answer never arrived"))
			.unwrap();
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
			.await
			.unwrap_or_else(|_| panic!("{version}: the subscription never reached the publisher"));

		producer
			.write(moq_net::datagram::Datagram::new(millis(1), &b"requested"[..]))
			.unwrap();
		let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
		assert_eq!(&datagram.payload[..], b"requested", "{version}");
		// The wire timestamp is dropped on receipt, so the sequence, the sender's key, stands in.
		assert_eq!(datagram.timestamp, Timestamp::unscaled(millis(1).value()), "{version}");
	}
}

/// A datagram handler that registers while a lite-06 name's stream lookup is pending is
/// still asked for the name once the stream track is not found.
#[kio::test]
async fn lite06_asks_a_late_datagram_handler_once_the_stream_track_is_not_found() {
	let chain = Chain::new(&["moq-lite-06"]).await;
	let mut requests = chain.publication.broadcast().requests();
	let mut consumer = chain.remote().await.datagrams(TRACK).unwrap();
	let stream = kio::clock::timeout(TIMEOUT, requests.requested_track())
		.await
		.expect("the stream lookup never reached the publisher")
		.unwrap();
	let mut handler = requests.datagrams();
	stream.reject(Error::Stream(StreamError::NotFound));
	let request = kio::clock::timeout(TIMEOUT, handler.requested())
		.await
		.expect("the datagram handler was never asked")
		.unwrap();
	let mut producer = request.accept(timed());
	kio::clock::timeout(TIMEOUT, consumer.info())
		.await
		.expect("info timeout")
		.expect("the handler answered");
	kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
		.await
		.expect("the subscription never reached the publisher");
	producer
		.write(moq_net::datagram::Datagram::new(millis(2), &b"late"[..]))
		.unwrap();
	let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
	assert_eq!(&datagram.payload[..], b"late");
}

/// A relay serving an old subscriber asks its upstream session for a name's datagram track
/// once the stream track is not found there, as one asks a lite-07 upstream.
#[kio::test]
async fn an_old_subscriber_reaches_a_datagram_track_through_a_lite07_relay() {
	let chain = Chain::new(&["moq-lite-07", "moq-lite-06"]).await;
	let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let mut consumer = chain.consume(&producer, 2).await;
	producer
		.write(moq_net::datagram::Datagram::new(millis(4), &b"relayed"[..]))
		.unwrap();
	let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
	assert_eq!(&datagram.payload[..], b"relayed");
	assert_eq!(datagram.timestamp, Timestamp::unscaled(millis(4).value()));
}

/// A relay serving a moq-transport subscriber asks its lite-07 upstream for a name's datagram
/// track once the stream track is not found there, with nobody else reading it.
#[kio::test]
async fn an_ietf_subscriber_reaches_a_datagram_track_through_a_lite07_relay() {
	for downstream in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		let chain = Chain::new(&["moq-lite-07", downstream]).await;
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
		let mut consumer = chain.consume(&producer, 2).await;
		producer
			.write(moq_net::datagram::Datagram::new(millis(4), &b"relayed"[..]))
			.unwrap();
		let datagram = recv(&mut consumer).await.unwrap().expect("a datagram");
		assert_eq!(&datagram.payload[..], b"relayed", "{downstream}");
		assert_eq!(datagram.timestamp, millis(4), "{downstream}");

		drop(consumer);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, None))
			.await
			.unwrap_or_else(|_| panic!("{downstream}: the relay kept the upstream subscription"));
	}
}

/// A relayed stream refusal other than not-found reaches a moq-transport subscriber, though the
/// relay already reads a datagram track of the name it could answer with.
#[kio::test]
async fn a_relayed_stream_refusal_stands_beside_a_live_datagram_track() {
	let chain = Chain::new(&["moq-lite-07", "moq-transport-22"]).await;
	let mut requests = chain.publication.broadcast().requests();
	let producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let relay = chain.nodes[1].consume();
	kio::clock::timeout(TIMEOUT, support::announced(&relay, "room"))
		.await
		.expect("announce timeout");
	let relayed = kio::clock::timeout(TIMEOUT, relay.request("room", None))
		.await
		.expect("resolve timeout")
		.unwrap();
	let mut reader = relayed.datagrams(TRACK).unwrap();
	reader.set_priority(1);
	kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(1)))
		.await
		.expect("the relay's reader never reached the publisher");

	let remote = chain.remote().await;
	let subscribing = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None));
	let refusing = async {
		let stream = kio::clock::timeout(TIMEOUT, requests.requested_track())
			.await
			.expect("the stream lookup never reached the publisher")
			.unwrap();
		stream.reject(Error::Stream(StreamError::NotSupported));
	};
	let (subscribed, ()) = futures_util::future::join(subscribing, refusing).await;
	let subscribed = subscribed.expect("subscribe timeout");
	assert!(subscribed.is_err(), "the relay answered with its datagram reader");
}

/// A moq-transport subscriber leaving while the relay still waits on its datagram fallback's
/// answer releases the relay's upstream datagram request.
#[kio::test]
async fn a_withdrawn_subscribe_releases_its_pending_datagram_fallback() {
	let chain = Chain::new(&["moq-lite-07", "moq-transport-22"]).await;
	let mut requests = chain.publication.broadcast().requests();
	let mut handler = requests.datagrams();
	let remote = chain.remote().await;
	let track = remote.track(TRACK).unwrap();
	let subscribing = kio::clock::timeout(Duration::from_millis(500), track.subscribe(None));
	let answering = async {
		let stream = kio::clock::timeout(TIMEOUT, requests.requested_track())
			.await
			.expect("the stream lookup never reached the publisher")
			.unwrap();
		stream.reject(Error::Stream(StreamError::NotFound));
		kio::clock::timeout(TIMEOUT, handler.requested())
			.await
			.expect("the relay never asked for the datagram track")
			.unwrap()
	};
	let (subscribed, request) = futures_util::future::join(subscribing, answering).await;
	assert!(subscribed.is_err(), "the subscribe resolved before its answer");
	assert!(request.priority().is_some(), "the relay's fallback never asked");
	drop(track);
	// Left unanswered: only the subscriber leaving can release it.
	kio::clock::sleep(Duration::from_millis(100)).await;
	assert!(
		request.priority().is_none(),
		"the relay kept the abandoned datagram request"
	);
}

/// A relay whose upstream carries both of a name's kinds on one subscription asks it once for a
/// name it does not have: that refusal covers the datagram track too.
#[kio::test]
async fn a_kindless_relay_asks_once_for_a_missing_name() {
	let chain = Chain::new(&["moq-transport-22", "moq-transport-22"]).await;
	let mut requests = chain.publication.broadcast().requests();
	let remote = chain.remote().await;
	let subscribing = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None));
	let refusing = async {
		let stream = kio::clock::timeout(TIMEOUT, requests.requested_track())
			.await
			.expect("the stream lookup never reached the publisher")
			.unwrap();
		stream.reject(Error::Stream(StreamError::NotFound));
	};
	let (subscribed, ()) = futures_util::future::join(subscribing, refusing).await;
	assert!(subscribed.expect("subscribe timeout").is_err());
	assert!(
		kio::clock::timeout(Duration::from_millis(500), requests.requested_track())
			.await
			.is_err(),
		"the relay asked its upstream again"
	);
}

/// A relay answers a moq-transport TRACK_STATUS for a datagram-only name from the datagram
/// track its lite-07 upstream serves, as it would a SUBSCRIBE.
#[kio::test]
async fn an_ietf_track_status_reaches_a_datagram_track_through_a_lite07_relay() {
	for downstream in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		let chain = Chain::new(&["moq-lite-07", downstream]).await;
		let _producer = chain
			.publication
			.broadcast()
			.create_datagrams(TRACK, timed().with_priority(3))
			.unwrap();
		let info = kio::clock::timeout(TIMEOUT, chain.remote().await.track(TRACK).unwrap().info())
			.await
			.expect("TRACK_STATUS timeout")
			.unwrap_or_else(|err| panic!("{downstream}: {err:?}"));
		assert_eq!(info.timescale, Some(Timescale::MILLI), "{downstream}");
	}
}

/// Over a session without datagrams, the relay's TRACK_STATUS for a datagram-only name keeps the
/// stream track's refusal, since a SUBSCRIBE could not be served from the datagram track either.
#[kio::test]
async fn an_ietf_track_status_refuses_a_datagram_track_without_datagrams() {
	for downstream in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		let chain = Chain::new(&["moq-lite-07", downstream]).await;
		chain.pairs[1].client_transport.disable_datagrams();
		chain.pairs[1].server_transport.disable_datagrams();
		let _producer = chain
			.publication
			.broadcast()
			.create_datagrams(TRACK, timed().with_priority(3))
			.unwrap();
		let err = kio::clock::timeout(TIMEOUT, chain.remote().await.track(TRACK).unwrap().info())
			.await
			.expect("TRACK_STATUS timeout")
			.unwrap_err();
		assert!(
			matches!(err, Error::Stream(StreamError::NotFound)),
			"{downstream}: {err:?}"
		);
	}
}

/// A relay's upstream datagram subscription outlives its last demanding reader while an old
/// subscriber's stream subscription still forwards the datagrams passively, parking rather
/// than spinning, and ends once that subscription goes too. Lite-07 upstream asks on a
/// Datagrams Stream, lite-06 upstream shares the stream track's subscription.
#[kio::test]
async fn a_relayed_datagram_track_parks_while_only_passive_readers_remain() {
	for upstream in ["moq-lite-07", "moq-lite-06"] {
		let chain = Chain::new(&[upstream, "moq-lite-06"]).await;
		let _track = chain
			.publication
			.broadcast()
			.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		let producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();

		// The relay's own reader is the only demand on its upstream datagram subscription.
		let relay = chain.nodes[1].consume();
		kio::clock::timeout(TIMEOUT, support::announced(&relay, "room"))
			.await
			.expect("announce timeout");
		let relayed = kio::clock::timeout(TIMEOUT, relay.request("room", None))
			.await
			.expect("resolve timeout")
			.unwrap();
		let mut reader = relayed.datagrams(TRACK).unwrap();
		reader.set_priority(1);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(1)))
			.await
			.unwrap_or_else(|_| panic!("{upstream}: the request never reached the publisher"));
		kio::clock::timeout(TIMEOUT, reader.info())
			.await
			.expect("info timeout")
			.unwrap();

		// The old subscriber's stream subscription joins the relay's datagram track passively.
		let subscriber = kio::clock::timeout(TIMEOUT, chain.remote().await.track(TRACK).unwrap().subscribe(None))
			.await
			.expect("subscribe timeout")
			.unwrap();

		drop(reader);
		kio::clock::sleep(Duration::from_millis(100)).await;
		assert!(
			producer.priority().is_some(),
			"{upstream}: a passive reader keeps the subscription"
		);

		drop(subscriber);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, None))
			.await
			.unwrap_or_else(|_| panic!("{upstream}: the subscription outlived its last reader"));
	}
}

/// An old hop answers a datagram lookup for every stream track it carries, so a relay serving
/// an old subscriber keeps a stream track's name a stream track, though that relayed answer
/// may arrive before the stream track's.
#[kio::test]
async fn an_old_subscriber_keeps_a_stream_track_across_mixed_hops() {
	for hops in [
		&["moq-lite-06", "moq-lite-07", "moq-lite-06"][..],
		&["moq-lite-06", "moq-lite-06"],
	] {
		let chain = Chain::new(hops).await;
		let mut track = chain
			.publication
			.broadcast()
			.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		let remote = chain.remote().await;
		let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
			.await
			.expect("subscribe timeout")
			.unwrap_or_else(|err| panic!("{hops:?}: {err:?}"));
		support::harness::subscribed(&track).await;
		track.write_frame(Frame::new(millis(1), &b"frame"[..])).unwrap();
		let mut group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
			.await
			.expect("group timeout")
			.unwrap()
			.expect("a group");
		assert_eq!(
			&group.read_frame().await.unwrap().expect("a frame").payload[..],
			b"frame",
			"{hops:?}"
		);
	}
}

/// A datagram track can't be asked for over a version or transport without datagrams.
#[kio::test]
async fn a_datagram_track_needs_datagrams() {
	for (version, transport) in [
		("moq-lite-03", true),
		("moq-lite-04", true),
		("moq-lite-07", false),
		("moq-transport-22", false),
	] {
		let chain = Chain::new(&[version]).await;
		if !transport {
			// The second node subscribes through the session it accepted.
			chain.pairs[0].server_transport.disable_datagrams();
		}
		let _producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
		let mut consumer = chain.remote().await.datagrams(TRACK).unwrap();
		let err = recv(&mut consumer).await.unwrap_err();
		assert!(
			matches!(err, Error::Stream(StreamError::NotSupported)),
			"{version}: {err:?}"
		);
	}
}

/// Keeping the broadcast handle across an idle subscription must not leave its datagram
/// readers attached to the old shared producer or accept stale stream metadata as an answer.
#[kio::test]
async fn ietf_datagram_readers_rejoin_a_lingering_broadcast() {
	let chain = Chain::new(&["moq-transport-18", "moq-transport-22", "moq-transport-23"]).await;
	let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
	let remote = chain.remote().await;
	for priority in [2, 3] {
		let mut consumer = remote.datagrams(TRACK).unwrap();
		consumer.set_priority(priority);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(priority)))
			.await
			.expect("the rejoined request never reached the publisher");
		kio::clock::timeout(TIMEOUT, consumer.info())
			.await
			.expect("metadata timeout")
			.unwrap();
		producer
			.write(moq_net::datagram::Datagram::new(millis(priority as u64), &b"live"[..]))
			.unwrap();
		assert_eq!(recv(&mut consumer).await.unwrap().unwrap().payload.as_ref(), b"live");
		consumer.set_priority(-3);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(-3)))
			.await
			.expect("the rejoined reader's lowered priority never arrived");
		drop(consumer);
		kio::clock::timeout(TIMEOUT, datagram_priority(&producer, None))
			.await
			.expect("the shared subscription stayed wanted");
	}
}

/// A publisher that answers a datagram request and writes at once sends the datagram right
/// behind its answer, so both reach the subscriber in one receive pass, with the track's end
/// too when it finishes at once. The subscriber decodes the answer before it routes the
/// datagram, and routes the datagram before it ends the track.
#[kio::test]
async fn a_datagram_sent_right_behind_its_answer_arrives() {
	for version in [
		"moq-lite-05",
		"moq-lite-06",
		"moq-lite-07",
		"moq-transport-18",
		"moq-transport-20",
		"moq-transport-22",
	] {
		for finish in [false, true] {
			let chain = Chain::new(&[version]).await;
			let requests = chain.publication.broadcast().requests();
			let mut handler = requests.datagrams();
			let mut consumer = chain.remote().await.datagrams(TRACK).unwrap();
			let request = kio::clock::timeout(TIMEOUT, handler.requested())
				.await
				.unwrap_or_else(|_| panic!("{version}: the request never reached the handler"))
				.unwrap();
			let mut producer = request.accept(timed());
			producer
				.write(moq_net::datagram::Datagram::new(millis(1), &b"first"[..]))
				.unwrap();
			if finish {
				producer.finish();
			}
			let datagram = recv(&mut consumer)
				.await
				.unwrap_or_else(|err| panic!("{version} finish={finish}: {err:?}"))
				.unwrap_or_else(|| panic!("{version} finish={finish}: the datagram was dropped"));
			// Lite-05/06 drop the wire timestamp on receipt, so the sequence, the sender's key, stands in.
			let expected = match matches!(version, "moq-lite-05" | "moq-lite-06") {
				true => Timestamp::unscaled(millis(1).value()),
				false => millis(1),
			};
			assert_eq!(datagram.timestamp, expected, "{version}");
			assert_eq!(&datagram.payload[..], b"first", "{version}");
			if finish {
				assert!(recv(&mut consumer).await.unwrap().is_none(), "{version}");
			}
			// The second node subscribes through the session it accepted.
			assert_eq!(
				chain.pairs[0].server.stats().datagrams_unrouted,
				version.parse::<Version>().unwrap().is_lite().then_some(0),
				"{version} finish={finish}"
			);
		}
	}
}

/// A publisher that writes a last datagram and finishes at once sends the datagram right
/// ahead of its track's end, so both reach the subscriber in one receive pass. The
/// subscriber routes the datagram before it ends the track.
#[kio::test]
async fn a_datagram_sent_right_before_its_end_arrives() {
	for version in ["moq-lite-05", "moq-lite-06", "moq-lite-07"] {
		let chain = Chain::new(&[version]).await;
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
		let mut consumer = chain.consume(&producer, 1).await;
		producer
			.write(moq_net::datagram::Datagram::new(millis(1), &b"last"[..]))
			.unwrap();
		producer.finish();
		let datagram = kio::clock::timeout(TIMEOUT, consumer.recv())
			.await
			.unwrap_or_else(|_| panic!("{version}: nothing arrived"))
			.unwrap_or_else(|err| panic!("{version}: {err:?}"))
			.unwrap_or_else(|| panic!("{version}: the datagram was dropped"));
		assert_eq!(&datagram.payload[..], b"last", "{version}");
		assert!(recv(&mut consumer).await.unwrap().is_none(), "{version}");
		assert_eq!(chain.pairs[0].server.stats().datagrams_unrouted, Some(0), "{version}");
	}
}

/// Lite-05/06: a stream track's subscription carries its name's datagrams, and a publisher
/// answering the track, writing a datagram and finishing at once sends all three in one
/// receive pass. The subscriber routes the datagram to the name's datagram track before the
/// stream track's end removes it.
#[kio::test]
async fn a_stream_tracks_datagram_sent_between_its_answer_and_end_arrives() {
	for version in ["moq-lite-05", "moq-lite-06"] {
		let chain = Chain::new(&[version]).await;
		let mut requests = chain.publication.broadcast().requests();
		let mut handler = requests.datagrams();
		let remote = chain.remote().await;
		let mut subscribing = kio::clock::sim::spawn(async move { remote.track(TRACK).unwrap().subscribe(None).await });
		let stream = kio::clock::timeout(TIMEOUT, requests.requested_track())
			.await
			.unwrap_or_else(|_| panic!("{version}: the stream lookup never reached the publisher"))
			.unwrap();
		let datagrams = kio::clock::timeout(TIMEOUT, handler.requested())
			.await
			.unwrap_or_else(|_| panic!("{version}: the datagram handler was never asked"))
			.unwrap();
		let track = stream.accept(moq_net::track::Info::default().with_timescale(Timescale::MILLI));
		let mut producer = datagrams.accept(timed());
		producer
			.write(moq_net::datagram::Datagram::new(millis(1), &b"only"[..]))
			.unwrap();
		producer.finish();
		let _track = track.finish().unwrap();
		let mut subscriber = (&mut subscribing)
			.await
			.expect("subscribe panicked")
			.unwrap_or_else(|err| panic!("{version}: {err:?}"));
		assert!(
			kio::clock::timeout(TIMEOUT, subscriber.recv_group())
				.await
				.expect("end timeout")
				.unwrap()
				.is_none(),
			"{version}"
		);
		assert_eq!(chain.pairs[0].server.stats().datagrams_unrouted, Some(0), "{version}");
	}
}

/// A lite-05/06 end covers the keys of the datagrams its subscription carried and drops everything
/// above the stream's own end, so a stream track ending below a datagram's key never waits out the
/// tail grace for a group that cannot come, with or without a datagram reader, or after the
/// datagram track finished.
#[kio::test]
async fn a_legacy_end_covers_the_datagrams_it_carried() {
	for version in ["moq-lite-05", "moq-lite-06"] {
		for finished_first in [false, true] {
			let chain = Chain::new(&[version]).await;
			let mut track = chain
				.publication
				.broadcast()
				.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
				.unwrap();
			let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
			let remote = chain.remote().await;
			let mut subscriber = kio::clock::timeout(TIMEOUT, remote.track(TRACK).unwrap().subscribe(None))
				.await
				.expect("subscribe timeout")
				.unwrap_or_else(|err| panic!("{version}: {err:?}"));
			kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(0)))
				.await
				.unwrap_or_else(|_| panic!("{version}: the subscription never carried the datagrams"));
			track.write_frame(Frame::new(millis(1), &b"frame"[..])).unwrap();
			let mut group = kio::clock::timeout(TIMEOUT, subscriber.recv_group())
				.await
				.expect("group timeout")
				.unwrap()
				.expect("a group");
			group.read_frame().await.unwrap().expect("a frame");

			// A datagram key far above the stream's groups, which the end must cover.
			producer
				.write(moq_net::datagram::Datagram::new(millis(500), &b"late"[..]))
				.unwrap();
			// Let the datagram cross before the end does.
			kio::clock::sleep(Duration::from_millis(50)).await;
			if finished_first {
				producer.finish();
			}
			let started = kio::clock::now();
			let _track = track.finish().unwrap();
			assert!(
				kio::clock::timeout(TIMEOUT, subscriber.recv_group())
					.await
					.expect("end timeout")
					.unwrap()
					.is_none(),
				"{version}"
			);
			assert!(
				kio::clock::now() - started < Duration::from_millis(500),
				"{version}, datagram track finished first: {finished_first}: the end waited {:?} for the datagram's key",
				kio::clock::now() - started
			);
		}
	}
}

/// Ending a track must preserve its queued datagrams across the receiver's budget.
#[kio::test]
async fn an_ietf_datagram_burst_sent_with_its_end_arrives() {
	for version in [
		"moq-transport-18",
		"moq-transport-20",
		"moq-transport-22",
		"moq-transport-23",
	] {
		let chain = Chain::new(&[version]).await;
		let mut producer = chain.publication.broadcast().create_datagrams(TRACK, timed()).unwrap();
		let mut consumer = chain.consume(&producer, 5).await;
		for i in 0..64 {
			producer
				.write(moq_net::datagram::Datagram::new(
					millis(i),
					bytes::Bytes::from(vec![i as u8]),
				))
				.unwrap();
		}
		producer.finish();
		for i in 0..64 {
			let datagram = recv(&mut consumer).await.unwrap().expect("queued datagram");
			assert_eq!(datagram.timestamp, millis(i), "{version}");
		}
		assert!(recv(&mut consumer).await.unwrap().is_none(), "{version}");
	}
}

/// Direct and discovered sources can subscribe to the same legacy name independently.
#[kio::test]
async fn direct_and_announced_sources_each_receive_datagrams() {
	for version in ["moq-lite-05", "moq-lite-06"] {
		let chain = Chain::new(&[version]).await;
		let broadcast = chain.publication.broadcast();
		let _track = broadcast
			.create_track(TRACK, moq_net::track::Info::default().with_timescale(Timescale::MILLI))
			.unwrap();
		let mut producer = broadcast.create_datagrams(TRACK, timed()).unwrap();
		let announced = chain.remote().await;
		let direct = chain.pairs[0].server.consume_broadcast("room").unwrap();
		let mut readers = Vec::new();
		for (priority, source) in [(0, announced), (1, direct)] {
			let stream = source
				.track(TRACK)
				.unwrap()
				.subscribe(moq_net::track::Subscription::default().prioritized(priority))
				.await
				.unwrap();
			let datagrams = source.datagrams(TRACK).unwrap();
			datagrams.info().await.unwrap();
			kio::clock::timeout(TIMEOUT, datagram_priority(&producer, Some(priority)))
				.await
				.unwrap();
			readers.push((source, stream, datagrams));
		}
		producer
			.write(datagram::Datagram::new(millis(1), &b"both"[..]))
			.unwrap();
		for (_, _, reader) in &mut readers {
			assert_eq!(&recv(reader).await.unwrap().unwrap().payload[..], b"both", "{version}");
		}
	}
}

over_a_link!(
	a_consumer_priority_reaches_the_publisher,
	a_datagram_sent_right_before_its_end_arrives,
	a_datagram_sent_right_behind_its_answer_arrives,
	a_datagram_track_crosses_a_session,
	a_dropped_datagram_track_ends_its_remote_consumer,
	a_relay_carries_a_datagram_track,
	a_relayed_datagram_track_parks_while_only_passive_readers_remain,
	an_ietf_subscriber_reaches_a_datagram_track_through_a_lite07_relay,
	the_last_consumer_leaving_ends_the_subscription,
);
