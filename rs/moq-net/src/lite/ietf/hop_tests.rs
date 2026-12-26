use super::*;
use crate::Timescale;
use crate::frame::Frame;
use crate::{Timestamp, frame, model::ProduceTest, track};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(5);
/// Every hop [`test_hop`] crosses, over moq-lite 07 or a Kixel link: who offers the extension.
const HOPS: [(bool, [bool; 2]); 6] = [
	(false, [true, true]),
	(false, [true, false]),
	(false, [false, true]),
	(true, [true, true]),
	(true, [true, false]),
	(true, [false, true]),
];
/// Prior Object ID Gap.
const GAP: u64 = 0x3e;

fn ts(millis: u64) -> Timestamp {
	Timestamp::new(millis, Timescale::MILLI).unwrap()
}

fn property(id: u64, value: u64) -> Property {
	Property {
		id,
		value: Value::Int(value),
	}
}

/// The block a draft-22 publisher's `values` arrive as.
fn block(values: &[Property]) -> Option<crate::model::object::Block> {
	crate::ietf::object::block(values, crate::ietf::Version::Draft22).unwrap()
}

/// A draft-22 publisher's track with `values`.
fn draft22(values: Vec<Property>) -> Option<Arc<crate::model::object::TrackProperties>> {
	Some(Arc::new(crate::model::object::TrackProperties {
		version: crate::ietf::Version::Draft22,
		values,
	}))
}

/// Write a frame carrying relay `fields`, as moq-transport ingress does, returning the
/// group's writer.
fn write(
	group: group::Producer,
	millis: u64,
	fields: Option<crate::model::object::Fields>,
	payload: &[u8],
) -> group::Producer {
	let mut frame = group
		.create_object(frame::Header {
			info: frame::Info {
				size: payload.len() as u64,
				timestamp: ts(millis),
			},
			fields: fields.map(Arc::new),
			inflated: None,
		})
		.unwrap();
	frame.write(Bytes::copy_from_slice(payload)).unwrap();
	frame.finish().unwrap()
}

/// A frame's Object ID and properties, when it keeps any.
fn fields(frame: &frame::Object) -> Option<(u64, Properties)> {
	frame
		.fields
		.as_ref()
		.map(|fields| (fields.id, fields.properties.clone()))
}

async fn next(group: &mut group::Consumer) -> Option<frame::Object> {
	kio::clock::timeout(TIMEOUT, kio::wait(|waiter| group.poll_read_object(waiter)))
		.await
		.expect("no frame")
		.unwrap()
}

async fn subscribe(origin: &crate::origin::Producer) -> (track::Consumer, track::Subscriber) {
	let broadcast = kio::clock::timeout(TIMEOUT, origin.consume().request("room", None))
		.await
		.expect("no broadcast")
		.unwrap();
	let track = broadcast.track("video").unwrap();
	let subscriber = kio::clock::timeout(TIMEOUT, track.subscribe(None))
		.await
		.expect("no subscription")
		.unwrap();
	(track, subscriber)
}

async fn recv(subscriber: &mut track::Subscriber) -> group::Consumer {
	kio::clock::timeout(TIMEOUT, subscriber.recv_group())
		.await
		.expect("no group")
		.unwrap()
		.expect("track finished")
}

/// A relayed group crosses the hop frame by frame while it is still open, with its
/// Object IDs, properties, and END_OF_GROUP position, and its track's properties.
/// A side that does not offer the extension gets the plain frames alone. The track info
/// moq-transport egress restates as Track Properties crosses either way.
#[kio::test]
async fn relayed_state_crosses_while_the_group_is_open() {
	for (link, offer) in HOPS {
		let negotiated = offer == [true, true];
		let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
		let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
		let mut info = track::Info::timed().with_timescale(Timescale::MILLI);
		info.max_age = Some(Duration::from_secs(7));
		info.priority = 9;
		info.refresh = crate::track::Refresh::default().with_ratio(0);
		let track_properties = draft22(vec![property(0x40, 3)]);
		info.properties = track_properties.clone();
		let track = broadcast.broadcast().received_track("video", info).unwrap();

		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.set_wire(group::Wire {
				sparse: false,
				first_object: true,
				first_id: 6,
				extensions: true,
				has_end: true,
				hole: None,
				last: None,
			})
			.unwrap();
		let first = crate::model::object::Fields {
			id: 6,
			properties: Properties {
				block: block(&[property(0x20, 1), property(GAP, 6)]),
			},
		};
		group.mark_gap(6, Some(6)).unwrap();
		group = write(group, 0, Some(first.clone()), b"a");

		let (downstream, _sessions) = test_hop(&upstream, "room", link, offer).await;
		let (copy, mut subscriber) = subscribe(&downstream).await;
		let mut received = recv(&mut subscriber).await;

		// The upstream group is still open.
		let frame = next(&mut received).await.unwrap();
		assert_eq!(&frame.payload.contiguous(0)[..], b"a");
		assert_eq!(frame.timestamp, ts(0));
		match negotiated {
			true => {
				assert_eq!(
					fields(&frame),
					Some((first.id, first.properties.clone())),
					"link={link} {offer:?}"
				);
				let wire = received.wire().expect("relay state");
				assert!(wire.first_object && wire.extensions && wire.has_end);
				assert_eq!(wire.first_id, 6);
			}
			false => {
				assert!(frame.fields.is_none(), "link={link} {offer:?}");
				assert!(received.wire().is_none(), "link={link} {offer:?}");
			}
		}

		// Object 9 marks the two it skipped, then the group ends at Object 10.
		let second = crate::model::object::Fields {
			id: 9,
			properties: Properties {
				block: block(&[property(GAP, 2)]),
			},
		};
		group.mark_gap(9, Some(2)).unwrap();
		group = write(group, 1, Some(second.clone()), b"b");
		group.mark_gap(10, None).unwrap();
		group
			.set_end_object(crate::model::object::Fields {
				id: 10,
				properties: Properties::default(),
			})
			.unwrap();
		group.finish().unwrap();

		let frame = next(&mut received).await.unwrap();
		assert_eq!(&frame.payload.contiguous(0)[..], b"b");
		assert!(next(&mut received).await.is_none());
		let info = kio::clock::timeout(TIMEOUT, copy.info()).await.unwrap().unwrap();
		assert_eq!(
			(info.max_age, info.timescale, info.priority, info.refresh),
			(
				Some(Duration::from_secs(7)),
				Some(Timescale::MILLI),
				9,
				crate::track::Refresh::default().with_ratio(0)
			),
			"link={link} {offer:?}"
		);
		match negotiated {
			true => {
				assert_eq!(fields(&frame), Some((second.id, second.properties.clone())));
				assert_eq!(received.end_object().map(|end| end.id), Some(10));
				assert!(received.wire().unwrap().fetchable(), "every jump was marked");
				assert_eq!(info.properties, track_properties);
			}
			false => {
				assert!(frame.fields.is_none());
				assert!(received.end_object().is_none());
				assert!(info.properties.is_none());
			}
		}
	}
}

/// Subscribe across a negotiated hop to a timed track a draft-22 publisher published
/// with `values`.
async fn subscribe_across(values: Vec<Property>) -> Result<(), crate::Error> {
	let mut info = track::Info::timed().with_timescale(Timescale::MILLI);
	info.properties = draft22(values);
	subscribe_across_info(info).await
}

/// Subscribe across a negotiated hop to a track with `info`.
async fn subscribe_across_info(info: track::Info) -> Result<(), crate::Error> {
	let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
	let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
	let _track = broadcast.broadcast().received_track("video", info).unwrap();

	let (downstream, _sessions) = test_hop(&upstream, "room", false, [true, true]).await;
	let broadcast = kio::clock::timeout(TIMEOUT, downstream.consume().request("room", None))
		.await
		.expect("no broadcast")
		.unwrap();
	kio::clock::timeout(TIMEOUT, broadcast.track("video").unwrap().subscribe(None))
		.await
		.expect("no answer")
		.map(drop)
}

/// A track with a Mandatory Track Property, mutable or sealed, is refused across the hop
/// as moq-transport ingress refuses it: one we do not understand is neither processed
/// nor forwarded.
#[kio::test]
async fn mandatory_track_properties_are_refused() {
	let mut sealed = Vec::new();
	let e = &mut Encoder::new(&mut sealed, crate::ietf::Version::Draft22.into());
	e.varint(0x4000).unwrap();
	e.varint(1).unwrap();
	for values in [
		vec![property(0x4000, 1)],
		vec![Property {
			id: IMMUTABLE,
			value: Value::Bytes(sealed.into()),
		}],
	] {
		let res = subscribe_across(values.clone()).await;
		assert!(
			matches!(res, Err(crate::Error::Stream(crate::StreamError::NotSupported))),
			"{values:?}: {res:?}"
		);
	}
}

/// A sealed ID_TIMESCALE that contradicts TRACK_INFO is refused across the hop: the relay
/// times frames by TRACK_INFO, while egress would forward the sealed one.
#[kio::test]
async fn a_sealed_property_must_match_track_info() {
	for (timescale, ok) in [(1000, true), (900, false), (0, false)] {
		let mut sealed = Vec::new();
		let e = &mut Encoder::new(&mut sealed, crate::ietf::Version::Draft22.into());
		e.varint(0x40B70).unwrap();
		e.varint(timescale).unwrap();
		let res = subscribe_across(vec![Property {
			id: IMMUTABLE,
			value: Value::Bytes(sealed.into()),
		}])
		.await;
		match ok {
			true => assert!(res.is_ok(), "{timescale}: {res:?}"),
			false => assert!(
				matches!(res, Err(crate::Error::Stream(crate::StreamError::NotSupported))),
				"{timescale}: {res:?}"
			),
		}
	}
}

/// A sealed DYNAMIC_GROUPS must match the refresh TRACK_INFO carries across the hop,
/// which moq-transport egress restates as DYNAMIC_GROUPS.
#[kio::test]
async fn a_sealed_dynamic_groups_must_match_track_info() {
	for (refresh, value, ok) in [
		(Some(0), 1, true),
		(None, 0, true),
		(Some(0), 0, false),
		(None, 1, false),
	] {
		let mut sealed = Vec::new();
		let e = &mut Encoder::new(&mut sealed, crate::ietf::Version::Draft22.into());
		e.varint(0x30).unwrap();
		e.varint(value).unwrap();
		let mut info = track::Info::timed().with_timescale(Timescale::MILLI);
		info.refresh = crate::track::Refresh::default().with_ratio(refresh);
		info.properties = draft22(vec![Property {
			id: IMMUTABLE,
			value: Value::Bytes(sealed.into()),
		}]);
		let res = subscribe_across_info(info).await;
		match ok {
			true => assert!(res.is_ok(), "{refresh:?} {value}: {res:?}"),
			false => assert!(
				matches!(res, Err(crate::Error::Stream(crate::StreamError::NotSupported))),
				"{refresh:?} {value}: {res:?}"
			),
		}
	}
}

/// A relay forwards only as many Track Properties as leave room for the ones it
/// restates from TRACK_INFO, so one more is refused across the hop.
#[kio::test]
async fn forwarded_track_properties_leave_room_for_track_info() {
	let max = crate::ietf::properties::MAX_FORWARDED;
	for (count, ok) in [(max, true), (max + 1, false)] {
		let res = subscribe_across((0..count as u64).map(|i| property(0x40 + 2 * i, 1)).collect()).await;
		match ok {
			true => assert!(res.is_ok(), "{count}: {res:?}"),
			false => assert!(
				matches!(res, Err(crate::Error::Stream(crate::StreamError::NotSupported))),
				"{count}: {res:?}"
			),
		}
	}
}

/// Groups from a moq-lite publisher cross a negotiated hop as plain as they left: no
/// relay state appears on the way, nor a moq-transport draft.
#[kio::test]
async fn plain_media_crosses_unchanged() {
	for link in [false, true] {
		let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
		let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", track::Info::timed().with_timescale(Timescale::MILLI))
			.unwrap();
		let (downstream, sessions) = test_hop(&upstream, "room", link, [true, true]).await;
		let (copy, mut subscriber) = subscribe(&downstream).await;
		let info = kio::clock::timeout(TIMEOUT, copy.info()).await.unwrap().unwrap();
		assert!(info.properties.is_none());

		let mut group = track.append_group(Frame::new(ts(5), b"key".to_vec())).unwrap();
		let mut received = recv(&mut subscriber).await;
		let frame = next(&mut received).await.unwrap();
		assert_eq!(
			(frame.timestamp, &frame.payload.contiguous(0)[..]),
			(ts(5), &b"key"[..])
		);
		assert!(frame.fields.is_none() && received.wire().is_none());
		group.write_frame(Frame::new(ts(6), b"delta".to_vec())).unwrap();
		group.finish().unwrap();
		let frame = next(&mut received).await.unwrap();
		assert_eq!(
			(frame.timestamp, &frame.payload.contiguous(0)[..]),
			(ts(6), &b"delta"[..])
		);
		assert!(frame.fields.is_none());
		assert!(next(&mut received).await.is_none());
		assert!(received.end_object().is_none());
		drop(sessions);
	}
}

/// A group of a moq-lite publisher's track fetched across a negotiated hop is as plain
/// as one subscribed: the FETCH response carries no Group State or records either.
#[kio::test]
async fn plain_media_fetches_unchanged() {
	for link in [false, true] {
		let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
		let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", track::Info::timed().with_timescale(Timescale::MILLI))
			.unwrap();
		let mut first = track.append_group(Frame::new(ts(5), b"key".to_vec())).unwrap();
		first.write_frame(Frame::new(ts(6), b"delta".to_vec())).unwrap();
		first.finish().unwrap();
		let (downstream, sessions) = test_hop(&upstream, "room", link, [true, true]).await;
		let broadcast = downstream.consume().request("room", None).await.unwrap();
		let copy = broadcast.track("video").unwrap();
		let mut fetched = kio::clock::timeout(TIMEOUT, copy.fetch_group(5, None))
			.await
			.unwrap()
			.unwrap();
		for (millis, payload) in [(5, &b"key"[..]), (6, b"delta")] {
			let frame = next(&mut fetched).await.unwrap();
			assert_eq!(
				(frame.timestamp, &frame.payload.contiguous(0)[..]),
				(ts(millis), payload)
			);
			assert!(frame.fields.is_none());
		}
		assert!(next(&mut fetched).await.is_none());
		assert!(fetched.wire().is_none());
		drop(sessions);
	}
}

/// Every hop carries IETF times, and provenance survives a hop that negotiated the
/// extension. A peer declining it, like a listing, sees a native moq-lite track.
/// SUBSCRIBE and FETCH must agree with TRACK_INFO.
#[kio::test]
async fn ietf_timestamps_keep_their_provenance_across_a_hop() {
	for (link, offer) in HOPS {
		let negotiated = offer == [true, true];
		let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
		let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
		let info = track::Info {
			properties: draft22(Vec::new()),
			..track::Info::timed()
		};
		let track = broadcast.broadcast().received_track("video", info).unwrap();
		let head = track.append_group(Frame::new(ts(100), b"frame".to_vec())).unwrap();
		head.finish().unwrap();
		let (downstream, sessions) = test_hop(&upstream, "room", link, offer).await;
		let broadcast = downstream.consume().request("room", None).await.unwrap();
		// A listing carries no provenance, so it lists the track as native lite.
		let mut tracks = broadcast.tracks().unwrap();
		let listed = loop {
			match kio::clock::timeout(TIMEOUT, tracks.next()).await.unwrap().unwrap() {
				Some(crate::broadcast::TracksEvent::Added {
					name,
					info: crate::broadcast::Listed::Track(info),
				}) if &*name == "video" => break info,
				Some(_) => continue,
				None => panic!("listing ended before the track"),
			}
		};
		assert_eq!(
			(listed.timescale, listed.ietf()),
			(Some(Timescale::MILLI), None),
			"link={link} {offer:?}"
		);
		let copy = broadcast.track("video").unwrap();
		let info = kio::clock::timeout(TIMEOUT, copy.info()).await.unwrap().unwrap();
		assert_eq!(info.timescale, Some(Timescale::MILLI), "link={link} {offer:?}");
		assert_eq!(
			info.ietf(),
			negotiated.then_some(crate::ietf::Version::Draft22),
			"link={link} {offer:?}"
		);
		// Before any subscription, this must fetch the head over the hop, rather
		// than reading an already subscribed copy's cache.
		let mut fetched = kio::clock::timeout(TIMEOUT, copy.fetch_group(100, None))
			.await
			.unwrap()
			.unwrap();
		assert_eq!(next(&mut fetched).await.unwrap().timestamp, ts(100));
		assert!(next(&mut fetched).await.is_none());
		let mut subscriber =
			kio::clock::timeout(TIMEOUT, copy.subscribe(track::Subscription::default().with_start(101)))
				.await
				.unwrap()
				.unwrap();
		let group = track.append_group(Frame::new(ts(150), b"frame".to_vec())).unwrap();
		group.finish().unwrap();
		let mut received = recv(&mut subscriber).await;
		assert_eq!(received.start, 150);
		let frame = next(&mut received).await.unwrap();
		assert_eq!(frame.timestamp, ts(150), "link={link} {offer:?}");
		assert_eq!(&frame.payload.contiguous(0)[..], b"frame");
		assert!(next(&mut received).await.is_none());
		// Provenance exempts nothing from the rewind check.
		let mut rewound = track.append_group(Frame::new(ts(200), b"frame".to_vec())).unwrap();
		assert!(matches!(
			rewound.write_frame(Frame::new(ts(50), b"frame".to_vec())),
			Err(crate::Error::Stream(crate::StreamError::TimestampMismatch))
		));
		drop(sessions);
	}
}

/// A compressed track crosses a negotiated hop as stored: each frame's Inflated Size
/// follows its Object Record.
#[kio::test]
async fn compressed_media_crosses_a_negotiated_hop() {
	for link in [false, true] {
		let upstream = crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce();
		let broadcast = upstream.route("room", crate::origin::RouteOptions::default()).unwrap();
		let info = track::Info::timed()
			.with_timescale(Timescale::MILLI)
			.with_compression(crate::track::Compression::Deflate);
		let track = broadcast.broadcast().create_track("video", info).unwrap();
		let (downstream, sessions) = test_hop(&upstream, "room", link, [true, true]).await;
		let (_copy, mut subscriber) = subscribe(&downstream).await;
		assert_eq!(subscriber.info().compression, crate::track::Compression::Deflate);

		let payload = |n: u8| vec![n; 300];
		let mut group = track.append_group(Frame::new(ts(5), payload(1))).unwrap();
		group.write_frame(Frame::new(ts(6), payload(2))).unwrap();
		group.finish().unwrap();
		let mut received = recv(&mut subscriber).await;
		for (millis, n) in [(5, 1), (6, 2)] {
			let frame = next(&mut received).await.unwrap();
			assert_eq!(
				(frame.timestamp, &frame.payload.contiguous(0)[..]),
				(ts(millis), &payload(n)[..])
			);
			assert!(frame.fields.is_none());
		}
		assert!(next(&mut received).await.is_none());
		drop(sessions);
	}
}
