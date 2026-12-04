//! Grouped tracks and datagrams on moq-lite and MoQ Transport.

mod support;

use std::time::Duration;

use moq_e2ee::credential::{Config, Key};
use moq_e2ee::datagram::Datagram;
use moq_e2ee::group::Frame;
use moq_e2ee::{Credential, Profile};
use moq_net::{Timestamp, Version};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

/// A millisecond track: the frames written here carry timestamps.
fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

const TEST_TIMEOUT: Duration = Duration::from_secs(10);

fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(support::harness::run(driver));
	producer
}

/// A millisecond datagram track.
fn timed_datagrams() -> moq_net::datagram::Info {
	moq_net::datagram::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// A protected broadcast and its subscriber's view across one session.
struct Fixture {
	producer: moq_e2ee::broadcast::Producer,
	consumer: moq_e2ee::broadcast::Consumer,
	_broadcast: moq_net::origin::Route,
	_pair: MockPair,
}

async fn connect_protected(version: Version, label: &str) -> Fixture {
	let cred = Credential::new(Config::new(
		Profile::E2ee01,
		format!("transport-{version}-{label}"),
		Key {
			kid: 7,
			secret: *b"moq-e2ee-01 test secret!!!!!!!!!",
		},
	))
	.unwrap();
	let generation = cred.produce("meeting.hang", None).unwrap();
	let path = cred.path("meeting.hang").unwrap();

	let publisher = produce_origin();
	let consumer_origin = produce_origin();

	// The route announces under the generation's instance, so a wire carrying identities hands
	// it to subscribers.
	let options = moq_net::origin::RouteOptions::hidden().with_identity(generation.instance().clone(), 0);
	let broadcast = publisher.route(&path, options).unwrap();
	let producer = moq_e2ee::broadcast::Producer::new(broadcast.broadcast().clone(), generation.clone());
	broadcast.announce().unwrap();

	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(publisher);
	options.client_subscribe = Some(consumer_origin.clone());
	let pair = connect_mock(options).await;

	// The subscriber knows the opaque path and binds the identity of the route it resolved.
	let consumer = consumer_origin.consume();
	let remote = consumer
		.follow(&path, None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let announced = remote
		.info()
		.identity
		.clone()
		.expect("a resolved route has an identity");
	let instance = if version.to_string().starts_with("moq-lite-07") {
		assert_eq!(&announced, generation.instance(), "lite-07 carries the instance");
		announced
	} else {
		// A wire without identities leaves the subscriber a session-minted one, which names no
		// publisher: the application hands the instance over on its own channel instead.
		assert!(announced.is_minted());
		assert!(matches!(
			cred.consume("meeting.hang", announced),
			Err(moq_e2ee::Error::Identity)
		));
		generation.instance().clone()
	};
	let consumer = moq_e2ee::broadcast::Consumer::new(remote, cred.consume("meeting.hang", instance).unwrap());
	Fixture {
		producer,
		consumer,
		_broadcast: broadcast,
		_pair: pair,
	}
}

async fn grouped_roundtrip(version: &str, payload: &'static [u8]) {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let fixture = connect_protected(version.parse().unwrap(), "video").await;
		let producer = fixture
			.producer
			.create_track("video", timed())
			.unwrap()
			.expect("a free name");
		let mut consumer = fixture
			.consumer
			.track("video")
			.unwrap()
			.subscribe(
				moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
					moq_net::track::Start::Live {
						min: Some(Duration::from_secs(60)),
						max: Some(Duration::from_secs(60)),
					},
				)]),
			)
			.await
			.unwrap();
		let group = producer
			.append_group(Frame::new(Timestamp::from_millis(1).unwrap(), payload))
			.unwrap();
		group.finish().unwrap();
		let mut group = consumer.recv_group().await.unwrap().unwrap();
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(&frame.payload[..], payload);
	})
	.await
	.expect("timed out");
}

#[tokio::test]
async fn grouped_over_lite() {
	grouped_roundtrip("moq-lite-07-wip", b"lite-frame").await;
}

#[tokio::test]
async fn grouped_over_ietf() {
	grouped_roundtrip("moq-transport-22", b"ietf-frame").await;
}

async fn datagram_roundtrip(version: &str, payload: &[u8]) {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let fixture = connect_protected(version.parse().unwrap(), "audio").await;
		let mut producer = fixture
			.producer
			.create_datagrams("audio", timed_datagrams())
			.unwrap()
			.expect("a free name");
		let mut consumer = fixture.consumer.datagrams("audio").unwrap();
		// A remote subscriber is live once its request reaches the publisher, which sees its priority.
		consumer.set_priority(1);
		let mut priority = producer.priority();
		while priority != Some(1) {
			priority = kio::wait(|waiter| producer.poll_priority_changed(waiter)).await;
		}

		let sent = Timestamp::from_millis(9).unwrap();
		producer.write(Datagram::new(sent, payload.to_vec())).unwrap();
		let datagram = consumer.recv().await.unwrap().expect("a datagram");
		assert_eq!(&datagram.payload[..], payload);
		// Lite-05 drops the wire timestamp, so the sequence, the sender's key, stands in.
		match version {
			"moq-lite-05" => assert_eq!(datagram.timestamp, Timestamp::unscaled(sent.value())),
			_ => assert_eq!(datagram.timestamp, sent),
		}
		assert_eq!(consumer.rejected(), 0);
	})
	.await
	.expect("timed out");
}

#[tokio::test]
async fn datagrams_over_lite_05() {
	datagram_roundtrip("moq-lite-05", b"opus").await;
}

/// The largest plaintext still fits lite-07's datagram body at its widest header.
#[tokio::test]
async fn max_datagram_over_lite_07() {
	datagram_roundtrip("moq-lite-07-wip", &[7; moq_e2ee::MAX_DATAGRAM_PLAINTEXT]).await;
}

#[tokio::test]
async fn datagrams_over_ietf() {
	datagram_roundtrip("moq-transport-22", b"opus").await;
}
