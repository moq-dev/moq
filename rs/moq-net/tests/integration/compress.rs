#![cfg(feature = "async")]

//! A compressed track crosses a relay to every kind of subscriber.
//!
//! Negotiated IETF and lite-07 hops keep DEFLATE slices as received. Peers that cannot
//! signal compression receive the plain frames the relay inflates once for all of them.

use crate::support;
use moq_net::frame::Frame;

use std::time::Duration;

use moq_net::{Timestamp, Version};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TIMEOUT: Duration = Duration::from_secs(10);

/// Negotiated IETF and lite-07 wires, plus versions that require plain fallback.
const VERSIONS: &[&str] = &[
	"moq-lite-07",
	"moq-lite-06",
	"moq-lite-03",
	"moq-transport-18",
	"moq-transport-22",
];

fn compressed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_compression(moq_net::track::Compression::Deflate)
}

fn produce_origin(hop: u64) -> moq_net::origin::Producer {
	let mut config = moq_net::origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = moq_net::origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

/// A repetitive payload, which DEFLATE shrinks, distinct per frame.
fn payload(frame: u64) -> Vec<u8> {
	format!("{{\"frame\":{frame},\"pad\":\"{}\"}}", "abc".repeat(200)).into_bytes()
}

struct Fixture {
	track: moq_net::track::Producer,
	subscriber: moq_net::track::Subscriber,
	_broadcast: moq_net::origin::Route,
	_hops: Vec<MockPair>,
	_origins: Vec<moq_net::origin::Producer>,
}

/// A track announced by the original publisher, before any relay carries it.
struct Published {
	publisher: moq_net::origin::Producer,
	broadcast: moq_net::origin::Route,
	track: moq_net::track::Producer,
}

/// Announce one track described by `info`.
fn publish(info: moq_net::track::Info) -> Published {
	let publisher = produce_origin(1);
	let broadcast = publisher
		.route("bcast", moq_net::origin::RouteOptions::hidden())
		.unwrap();
	let track = broadcast.broadcast().create_track("data", info).unwrap();
	broadcast.announce().unwrap();
	Published {
		publisher,
		broadcast,
		track,
	}
}

/// A compressed track crosses a relay between the requested protocols.
async fn connect(upstream: &str, downstream: &str) -> Fixture {
	relay(
		publish(compressed()),
		[upstream, downstream],
		moq_net::track::Subscription::default(),
	)
	.await
}

/// `published` crosses a relay over the `[upstream, downstream]` protocols to an application
/// asking for `subscription`.
async fn relay(published: Published, hops: [&str; 2], subscription: moq_net::track::Subscription) -> Fixture {
	let Published {
		publisher,
		broadcast,
		track,
	} = published;
	let [upstream, downstream] = hops;

	let relay = produce_origin(2);
	let mut options = MockConnectOptions::new(upstream.parse::<Version>().unwrap());
	options.server_publish = Some(publisher.consume());
	options.client_subscribe = Some(relay.clone());
	let upstream = connect_mock(options).await;

	let origin = produce_origin(3);
	let mut options = MockConnectOptions::new(downstream.parse::<Version>().unwrap());
	options.server_publish = Some(relay.consume());
	options.client_subscribe = Some(origin.clone());
	let downstream = connect_mock(options).await;

	let consumer = origin.consume();
	let remote = consumer
		.follow("bcast", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let subscriber = remote.track("data").unwrap().subscribe(subscription).await.unwrap();
	support::harness::subscribed(&track).await;

	Fixture {
		track,
		subscriber,
		_broadcast: broadcast,
		_hops: vec![upstream, downstream],
		_origins: vec![publisher, relay, origin],
	}
}

/// Hops that carry a start group and negotiate compression: lite-07 and moq-transport.
const RANGED: &[&str] = &[
	"moq-lite-07",
	"moq-transport-18",
	"moq-transport-22",
	"moq-transport-23",
];

/// A subscription starting at a group delivers it whole from its first frame across every
/// pair of hops, compressed or not, whether the group began before it subscribed or after.
#[kio::test]
async fn a_start_group_arrives_whole() {
	use moq_net::track::Subscription;
	let write = |group: &mut moq_net::group::Producer, frames: std::ops::Range<u64>| {
		for index in frames {
			group
				.write_frame(Frame::new(Timestamp::from_millis(5 + index).unwrap(), payload(index)))
				.unwrap();
		}
	};
	for &upstream in RANGED {
		for &downstream in RANGED {
			let hops = [upstream, downstream];
			let lite = hops.iter().all(|hop| *hop == "moq-lite-07");
			for compress in [true, false] {
				// Frames of the group written before the subscription, which a joining FETCH
				// or fill delivers: frame 0 at least, which opens the group.
				for head in [1, 3] {
					let case = format!("{upstream} -> {downstream}, compress {compress}, head {head}");
					kio::clock::timeout(TIMEOUT, async {
						let info = match compress {
							true => compressed(),
							false => moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
						};
						let published = publish(info);
						let mut group = published
							.track
							.append_group(Frame::new(Timestamp::from_millis(5).unwrap(), payload(0)))
							.unwrap();
						write(&mut group, 1..head);
						let mut fixture = relay(
							published,
							hops,
							Subscription::default().with_ranges([support::keys(5..)]),
						)
						.await;
						if lite {
							assert_eq!(
								fixture.track.subscription_changed().await.unwrap().unwrap().ranges[0].start,
								moq_net::track::Start::Time(5),
								"{case}: upstream asks for the start group"
							);
						}
						write(&mut group, head..5);
						group.finish().unwrap();
						let mut reading = fixture.subscriber.recv_group().await.unwrap().unwrap();
						assert_eq!(reading.start, 5, "{case}");
						for index in 0..5 {
							assert_eq!(
								reading.read_frame().await.unwrap().unwrap().payload,
								payload(index),
								"{case}"
							);
						}
						assert!(reading.read_frame().await.unwrap().is_none(), "{case}");
					})
					.await
					.unwrap_or_else(|_| panic!("{case}: the group never arrived whole"));
				}
			}
		}
	}
}

/// Whole and chunked frames on a compressed track read back as written on every version,
/// and only a peer that can signal it learns the track is compressed.
#[kio::test]
async fn relay_serves_every_version() {
	for &version in VERSIONS {
		kio::clock::timeout(TIMEOUT, async {
			let mut fixture = connect("moq-lite-07", version).await;
			assert_eq!(
				fixture.subscriber.info().compression == moq_net::track::Compression::Deflate,
				!matches!(version, "moq-lite-06" | "moq-lite-03"),
				"{version}: compression declared"
			);

			let mut group = fixture
				.track
				.append_group(Frame::new(Timestamp::from_millis(0).unwrap(), payload(0)))
				.unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(1).unwrap(), payload(1)))
				.unwrap();
			// A chunked frame is compressed whole once its last chunk lands.
			let chunked = payload(2);
			let mut frame = group
				.create_frame(moq_net::frame::Info {
					size: chunked.len() as u64,
					timestamp: Timestamp::from_millis(2).unwrap(),
				})
				.unwrap();
			for chunk in chunked.chunks(100) {
				frame.write(bytes::Bytes::copy_from_slice(chunk)).unwrap();
			}
			let mut group = frame.finish().unwrap();
			group
				.write_frame(Frame::new(Timestamp::from_millis(3).unwrap(), bytes::Bytes::new()))
				.unwrap();
			group.finish().unwrap();

			let mut group = fixture.subscriber.recv_group().await.unwrap().expect("group");
			for index in 0..3 {
				let frame = group.read_frame().await.unwrap().expect("frame");
				assert_eq!(&frame.payload[..], &payload(index)[..], "{version}: frame {index}");
			}
			assert!(group.read_frame().await.unwrap().unwrap().payload.is_empty());
			assert!(group.read_frame().await.unwrap().is_none(), "{version}: extra frame");
		})
		.await
		.unwrap_or_else(|_| panic!("{version}: timed out"));
	}
}

/// Negotiated IETF ingress stays compressed across a relay to IETF or lite-07 egress.
#[kio::test]
async fn ietf_ingress_stays_compressed_across_protocols() {
	for upstream in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		for downstream in ["moq-lite-07", "moq-transport-22", "moq-transport-23"] {
			kio::clock::timeout(TIMEOUT, async {
				let mut fixture = connect(upstream, downstream).await;
				assert!(
					fixture.subscriber.info().compression == moq_net::track::Compression::Deflate,
					"{upstream} -> {downstream}"
				);
				let mut group = fixture
					.track
					.append_group(Frame::new(Timestamp::from_millis(5).unwrap(), payload(0)))
					.unwrap();
				for index in 1..3 {
					group
						.write_frame(Frame::new(Timestamp::from_millis(5 + index).unwrap(), payload(index)))
						.unwrap();
				}
				group.finish_at(8).unwrap();
				let mut received = fixture.subscriber.recv_group().await.unwrap().unwrap();
				for index in 0..3 {
					assert_eq!(
						received.read_frame().await.unwrap().unwrap().payload.as_ref(),
						payload(index)
					);
				}
				assert!(received.read_frame().await.unwrap().is_none());
				assert_eq!(received.end(), Some(8));
			})
			.await
			.unwrap_or_else(|_| panic!("{upstream} -> {downstream}: timed out"));
		}
	}
}

/// A finished compressed track remains fetchable without subscribing to its live feed.
#[kio::test]
async fn ietf_fetch_keeps_the_stored_form() {
	for version in ["moq-transport-18", "moq-transport-22", "moq-transport-23"] {
		kio::clock::timeout(TIMEOUT, async {
			let publisher = produce_origin(1);
			let broadcast = publisher
				.route("bcast", moq_net::origin::RouteOptions::hidden())
				.unwrap();
			let track = broadcast.broadcast().create_track("data", compressed()).unwrap();
			let mut group = track
				.append_group(Frame::new(Timestamp::from_millis(5).unwrap(), payload(0)))
				.unwrap();
			for index in 1..3 {
				group
					.write_frame(Frame::new(Timestamp::from_millis(5 + index).unwrap(), payload(index)))
					.unwrap();
			}
			group.finish_at(8).unwrap();
			let _track = track.finish().unwrap();
			broadcast.announce().unwrap();
			let origin = produce_origin(2);
			let mut options = MockConnectOptions::new(version.parse().unwrap());
			options.server_publish = Some(publisher.consume());
			options.client_subscribe = Some(origin.clone());
			let _pair = connect_mock(options).await;
			let remote = origin
				.consume()
				.follow("bcast", None)
				.unwrap()
				.available()
				.await
				.unwrap()
				.unwrap();
			let consumer = remote.track("data").unwrap();
			assert_eq!(
				consumer.info().await.unwrap().compression,
				moq_net::track::Compression::Deflate,
				"{version}"
			);
			let mut fetched = consumer.fetch_group(5, moq_net::group::Fetch::default()).await.unwrap();
			for index in 0..3 {
				assert_eq!(
					fetched.read_frame().await.unwrap().unwrap().payload.as_ref(),
					payload(index)
				);
			}
			assert!(fetched.read_frame().await.unwrap().is_none());
			assert_eq!(fetched.end(), Some(8));
		})
		.await
		.unwrap_or_else(|_| panic!("{version}: timed out"));
	}
}

/// The largest frame a group copy holds, 32 MiB.
const FRAME_CAP: usize = 32 * 1024 * 1024;

/// `len` bytes of xorshift noise, which DEFLATE cannot shrink.
fn noise(len: usize) -> Vec<u8> {
	let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
	let mut out = Vec::with_capacity(len + 8);
	while out.len() < len {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		out.extend_from_slice(&state.to_le_bytes());
	}
	out.truncate(len);
	out
}

/// A frame at the plain cap that DEFLATE cannot shrink encodes to a slice past the cap, which
/// every hop still takes: a relay forwards it as stored, or inflates it for a peer that cannot
/// signal compression.
#[kio::test]
#[cfg_attr(miri, ignore = "moves 32 MiB frames through a relay")]
async fn an_incompressible_frame_at_the_cap_crosses_a_relay() {
	let frame = bytes::Bytes::from(noise(FRAME_CAP));
	for downstream in ["moq-lite-07", "moq-lite-06", "moq-transport-22"] {
		kio::clock::timeout(TIMEOUT, async {
			let mut fixture = connect("moq-lite-07", downstream).await;
			// Alone in its group: a frame written after it would shed it from the full tail
			// before any hop sent it.
			let group = fixture
				.track
				.append_group(Frame::new(Timestamp::from_millis(0).unwrap(), frame.clone()))
				.unwrap();
			group.finish().unwrap();

			let mut received = fixture.subscriber.recv_group().await.unwrap().expect("group");
			let read = received.read_frame().await.unwrap().expect("frame");
			assert!(read.payload == frame, "{downstream}: the capped frame differs");
			assert!(
				received.read_frame().await.unwrap().is_none(),
				"{downstream}: extra frame"
			);
		})
		.await
		.unwrap_or_else(|_| panic!("{downstream}: timed out"));
	}
}
