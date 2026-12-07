use super::*;
use crate::{
	coding::Encoder,
	model::{
		ProduceTest,
		object::{Property, Value},
	},
	transport::memory,
};

/// The newest draft and an older one, both with a request stream per subscription.
const VERSIONS: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

/// Subscribe to one track through a relay on `version`, whose publisher answers with
/// `block` as SUBSCRIBE_OK's Track Properties, returning what the subscriber got.
async fn subscribe(version: Version, block: &[u8]) -> (Result<track::Subscriber, Error>, Subscriber) {
	let (session, peer) = memory::pair(memory::Config::default());
	let (tasks, _task_set) = TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::declared(peer::Peer::default()),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	);
	let broadcast = crate::broadcast::Info::default().produce();
	let mut dynamic = broadcast.requests();
	let track = broadcast.consume().track("video").unwrap();
	let subscribing = track.subscribe(None);
	let request = dynamic.requested_track().await.expect("no track requested");
	let probe = subscriber.clone();
	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});

	let mut stream = Stream::accept(&mut crate::driver::Transport::new(peer.clone()), version)
		.await
		.unwrap();
	assert_eq!(stream.reader.varint().await.unwrap(), ietf::Subscribe::ID);
	let _subscribe: ietf::Body = stream.reader.decode().await.unwrap();

	let mut body = Vec::new();
	ietf::SubscribeOk {
		track_alias: 7,
		largest: None,
		properties: Default::default(),
	}
	.encode_msg(&mut Encoder::new(&mut body, version.into()), version)
	.unwrap();
	// Track Properties are the final field.
	body.extend_from_slice(block);
	let mut frame = Vec::new();
	Encoder::new(&mut frame, version.into())
		.varint(ietf::SubscribeOk::ID)
		.unwrap();
	frame.extend(ietf::message::length_bytes(body.len(), version));
	frame.extend(body);
	stream.writer.write_all(&mut bytes::Bytes::from(frame)).await.unwrap();

	let subscribed = kio::clock::timeout(Duration::from_secs(1), subscribing)
		.await
		.expect("the subscription was never answered");
	kio::clock::sleep(Duration::from_millis(1)).await;
	serving.abort();
	(subscribed, probe)
}

/// A Track Properties block holding `pairs`, in ascending order.
fn block(version: Version, pairs: &[Property]) -> Vec<u8> {
	let mut block = Vec::new();
	let mut w = Encoder::new(&mut block, version.into());
	let mut prev = 0;
	for Property { id, value } in pairs {
		w.varint(id - prev).unwrap();
		prev = *id;
		match value {
			Value::Int(value) => w.varint(*value).unwrap(),
			Value::Bytes(value) => w.bytes(value).unwrap(),
		}
	}
	block
}

/// An even property the draft defines but moq-net does not implement
/// (OBJECT_DELIVERY_TIMEOUT) and an odd one from the application range reach the track
/// unchanged, for the relay's own answers downstream to forward.
#[kio::test]
async fn unknown_properties_reach_the_track() {
	for version in VERSIONS {
		let unknown = vec![
			Property {
				id: 0x02,
				value: Value::Int(5000),
			},
			Property {
				id: 0x3801,
				value: Value::Bytes(bytes::Bytes::from_static(b"opaque")),
			},
		];
		let (subscribed, _probe) = subscribe(version, &block(version, &unknown)).await;
		let subscriber = subscribed.unwrap_or_else(|err| panic!("{version}: {err}"));
		let properties = subscriber
			.info()
			.properties
			.clone()
			.expect("the properties were dropped");
		assert_eq!(properties.values, unknown, "{version}");
		assert!(properties.immutable().is_none(), "{version}");
	}
}

/// A Mandatory Track Property we do not understand, mutable or sealed, refuses the
/// track with UNSUPPORTED_EXTENSION instead of forwarding it.
#[kio::test]
async fn a_mandatory_property_refuses_the_track() {
	for version in VERSIONS {
		let mandatory = Property {
			id: 0x4000,
			value: Value::Int(1),
		};
		let sealed = Property {
			id: 0x0b,
			value: Value::Bytes(block(version, std::slice::from_ref(&mandatory)).into()),
		};
		for property in [mandatory, sealed] {
			let (subscribed, probe) = subscribe(version, &block(version, &[property])).await;
			assert!(
				matches!(subscribed, Err(Error::Stream(crate::StreamError::NotSupported))),
				"{version}: {:?}",
				subscribed.map(|subscriber| subscriber.info().clone())
			);
			assert!(
				probe.state.lock().subscribes.is_empty(),
				"{version}: the subscription was kept"
			);
		}
	}
}

/// A sealed DEFAULT_PUBLISHER_GROUP_ORDER is advisory: the relay accepts the track, serves
/// its own order, and keeps the sealed block to forward unchanged.
#[kio::test]
async fn a_sealed_group_order_the_relay_does_not_serve_is_accepted() {
	for version in VERSIONS {
		for order in [2, 1] {
			let sealed = Property {
				id: 0x0b,
				value: Value::Bytes(
					block(
						version,
						&[Property {
							id: 0x22,
							value: Value::Int(order),
						}],
					)
					.into(),
				),
			};
			let (subscribed, _probe) = subscribe(version, &block(version, std::slice::from_ref(&sealed))).await;
			let subscriber = subscribed.unwrap_or_else(|err| panic!("{version}: {order}: {err}"));
			let properties = subscriber
				.info()
				.properties
				.clone()
				.expect("the sealed block was dropped");
			assert_eq!(properties.values, [sealed], "{version}: {order}");
		}
	}
}

/// A TIMESCALE keeps the publisher's units, mutable or sealed: a sealed one travels
/// downstream unchanged, and a mutable one matches a copy that arrived over another route.
#[kio::test]
async fn a_timescale_keeps_its_units() {
	for version in VERSIONS {
		let timescale = Property {
			id: super::super::properties::TIMESCALE,
			value: Value::Int(1000),
		};
		let sealed = Property {
			id: 0x0b,
			value: Value::Bytes(block(version, std::slice::from_ref(&timescale)).into()),
		};
		for property in [timescale, sealed] {
			let (subscribed, _probe) = subscribe(version, &block(version, &[property])).await;
			let subscriber = subscribed.unwrap_or_else(|err| panic!("{version}: {err}"));
			assert_eq!(subscriber.info().timescale, Some(Timescale::MILLI), "{version}");
		}
	}
}
