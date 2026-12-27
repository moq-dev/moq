use super::*;
use crate::coding::{Decode, Encode, Encoder};
use crate::frame::Frame;
use crate::{Timescale, Timestamp};
#[test]
fn timed_end_waits_for_the_group_fin_id() {
	let mut group = group::Info { start: 10 }.produce();
	group
		.write_frame(Frame::new(Timestamp::from_millis(10).unwrap(), b"x".as_slice()))
		.unwrap();
	let reader = group.consume();
	assert_eq!(timed_end(&reader, 1), None);
	group.finish_at(30).unwrap();
	assert_eq!(timed_end(&reader, 1), Some(21));
}

#[test]
fn sealed_compression_refuses_incompatible_egress() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut sealed = Vec::new();
		let mut encoder = Encoder::new(&mut sealed, version.into());
		encoder.varint(super::super::flate::COMPRESSION).unwrap();
		encoder.varint(1).unwrap();
		let info = track::Info {
			compression: crate::track::Compression::Deflate,
			properties: Some(Arc::new(crate::model::object::TrackProperties {
				version,
				values: vec![crate::model::object::Property {
					id: 0x0b,
					value: crate::model::object::Value::Bytes(sealed.into()),
				}],
			})),
			..Default::default()
		};
		let outgoing = track_properties(&info, true, version, true).unwrap();
		assert!(outgoing.compress);
		let mut bytes = Vec::new();
		outgoing
			.encode(&mut Encoder::new(&mut bytes, version.into()), version)
			.unwrap();
		let decoded =
			ietf::Properties::decode(&mut crate::coding::Decoder::new(&bytes, version.into()), version).unwrap();
		assert!(decoded.compress);
		assert_eq!(decoded.unknown, outgoing.unknown);
		let mut contradiction = info.clone();
		contradiction.compression = crate::track::Compression::None;
		assert!(
			contradiction
				.properties
				.as_ref()
				.unwrap()
				.refused(&contradiction)
				.is_some()
		);
		for wanted in [false, true] {
			assert!(matches!(
				track_properties(&info, wanted, version, false),
				Err(Error::Stream(StreamError::NotSupported))
			));
		}
		let plain = track::Info::default().with_compression(crate::track::Compression::Deflate);
		assert!(!track_properties(&plain, true, version, false).unwrap().compress);
	}
}

/// The actual JS SETUP offer selects the plain egress of a compressed Rust track.
#[kio::test]
#[ignore = "requires Bun; run by just test interop"]
async fn ietf_compression_fallback_interop() {
	use crate::coding::Decode;
	use crate::lite::test_transport::{Log, SinkSession};
	for (version, draft) in [(Version::Draft18, 18), (Version::Draft22, 22)] {
		let input = serde_json::json!({"draft": draft});
		let bytes: Vec<u8> = serde_json::from_slice(&crate::test_interop::bun("ietf-compression", input)).unwrap();
		let (parameters, consumed) = ietf::Parameters::decode_slice(&bytes, version).unwrap();
		assert_eq!(consumed, bytes.len());
		let negotiated = super::super::flate::from_setup(&parameters).unwrap();
		assert!(!negotiated, "JS offered an unsupported codec");
		let track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"data",
			track::Info::timed().with_compression(crate::track::Compression::Deflate),
		);
		let subscriber = track.subscribe(None);
		let frames = [vec![b'a'; 1024], vec![b'b'; 1024], Vec::new()];
		let mut group = track.append_next().unwrap();
		for payload in &frames {
			group
				.write_frame(Frame::new(group.key_time(), payload.clone()))
				.unwrap();
		}
		group.finish().unwrap();
		track.finish_shared().unwrap();
		let response = ietf::SubscribeOk {
			track_alias: 0,
			largest: None,
			properties: track_properties(track.info(), true, version, negotiated).unwrap(),
		}
		.encode_bytes(version)
		.unwrap();
		let log = Log::default();
		let mut serve = TrackServe::new(
			crate::driver::Transport::new(SinkSession::new(log.clone())),
			subscriber,
			RequestId(0),
			version,
			ServeRange::default(),
		)
		.compression(negotiated);
		kio::wait(|waiter| serve.poll(waiter)).await.unwrap();
		let written = log.writes.lock().unwrap().clone();
		let input = serde_json::json!({"draft": draft, "response": response.to_vec(), "group": written});
		let received: Vec<Vec<u8>> =
			serde_json::from_slice(&crate::test_interop::bun("ietf-compression", input)).unwrap();
		assert_eq!(received, frames, "draft{draft}: plain JS fallback");
	}
}

/// A streamed (`create_frame`) timed object whose ordinal is below `slice.skip` but whose
/// moq-timestamp Object ID is inside the slice must still stream its payload chunks, and a
/// slice whose `until` is already satisfied must close immediately without awaiting another frame.
#[kio::test]
async fn timed_group_serve_streams_chunked_frame_past_skip_and_closes_at_until() {
	use crate::lite::test_transport::{Log, SinkSession};
	let track = track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed().with_timescale(Timescale::MILLI),
	);
	let group = track.append_empty(Timestamp::from_millis(1000).unwrap()).unwrap();
	let consumer = group.consume();
	// Frame 0 (ordinal 0) has timestamp 1033ms -> wire Object ID 33.
	let mut frame = group
		.create_frame(crate::frame::Info {
			size: 5,
			timestamp: Timestamp::from_millis(1033).unwrap(),
		})
		.unwrap();
	frame.write(bytes::Bytes::from_static(b"he")).unwrap();

	let log = Log::default();
	let session = crate::driver::Transport::new(SinkSession::new(log.clone()));
	let priority = kio::Producer::new(0i8).consume();
	let msg = ietf::GroupHeader {
		track_alias: 1,
		group_id: 1000,
		sub_group_id: 0,
		publisher_priority: 128,
		flags: Default::default(),
	};
	// `skip = 10` exceeds ordinal 0, but oid 33 >= 10 is in range; `until = Some(34)` is met
	// right after oid 33, even though `group` is still open.
	let mut serve = GroupServe::new(
		session,
		msg,
		Rank::solo(priority),
		consumer,
		Version::Draft23,
		GroupSlice {
			skip: 10,
			until: Some(34),
		},
	);
	let task = kio::clock::sim::spawn(async move {
		kio::wait(|waiter| serve.poll_serve(waiter)).await.unwrap();
	});
	kio::clock::sleep(Duration::from_millis(1)).await;
	frame.write(bytes::Bytes::from_static(b"llo")).unwrap();
	let _group = frame.finish().unwrap();
	// Group stays open (no second frame, no finish); GroupServe must still complete cleanly.
	kio::clock::timeout(Duration::from_secs(1), task)
		.await
		.expect("GroupServe waited past slice.until")
		.unwrap();
	let written = log.writes.lock().unwrap().clone();
	let mut r = crate::coding::Decoder::new(&written, Version::Draft23.into());
	let header = ietf::GroupHeader::decode(&mut r, Version::Draft23).unwrap();
	assert_eq!(header.group_id, 1000);
	// The stream starts at frame 0, whatever its ID.
	assert!(header.flags.first_object);
	assert_eq!(r.varint().unwrap(), 33); // Object ID 33
	assert_eq!(r.varint().unwrap(), 0); // empty properties
	let len = r.varint().unwrap() as usize;
	assert_eq!(len, 5);
	assert_eq!(r.slice(len).unwrap(), b"hello");
	assert!(r.is_empty());
}

/// A timed copy without frame 0 knows only a lower bound on its last timestamp Object ID,
/// so a FETCH past it in that group is refused as unsupported rather than INVALID_RANGE on
/// that bound; a whole copy knows it exactly.
#[test]
fn a_headless_timed_copy_estimates_its_last_id() {
	for headless in [false, true] {
		let track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed().with_timescale(Timescale::MILLI),
		);
		let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
		if headless {
			group.start_at(1).unwrap();
		}
		for ms in [5, 10, 10] {
			group
				.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), b"x".as_slice()))
				.unwrap();
		}
		let consumer = group.consume();
		assert_eq!(consumer.last_object_edge().unwrap().estimated, headless);
	}
}

/// A relayed timed copy ends one past its last relayed Object ID, which
/// its timestamps alone may not derive: here a suffix whose upstream IDs 34 and 35 tie a frame
/// before it at 33 ms.
#[test]
fn a_relayed_timestamp_id_copy_ends_past_its_last_relayed_id() {
	let mut info = track::Info::timed().with_timescale(Timescale::MILLI);
	info.properties = Some(Arc::new(crate::model::object::TrackProperties {
		version: Version::Draft23,
		values: Vec::new(),
	}));
	let track = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	group
		.set_wire(group::Wire {
			sparse: false,
			first_object: false,
			first_id: 34,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		})
		.unwrap();
	for id in [34, 35] {
		let mut frame = group
			.create_object(crate::frame::Header {
				info: crate::frame::Info {
					size: 1,
					timestamp: Timestamp::from_millis(33).unwrap(),
				},
				fields: Some(Arc::new(crate::model::object::Fields {
					id,
					properties: Default::default(),
				})),
				inflated: None,
			})
			.unwrap();
		frame.write(bytes::Bytes::from_static(b"x")).unwrap();
		group = frame.finish().unwrap();
	}
	// The END_OF_GROUP that took Object ID 36 is no data object, so the end stays at it.
	group
		.handle()
		.set_end_object(crate::model::object::Fields {
			id: 36,
			properties: Default::default(),
		})
		.unwrap();
	let group = group.finish().unwrap();
	let consumer = group.consume();
	assert_eq!(timed_end(&consumer, 2), Some(36));
	// Mid-group, its relayed IDs say nothing about where the end falls.
	assert_eq!(timed_end(&consumer, 1), None);
}

/// A timestamp-ID copy relayed from a stream that started past the group's first object
/// serves only FETCHes from its first object on: the objects before it are unproven.
#[test]
fn a_timestamp_id_suffix_misses_only_what_precedes_it() {
	let mut info = track::Info::timed().with_timescale(Timescale::MILLI);
	info.properties = Some(Arc::new(crate::model::object::TrackProperties {
		version: Version::Draft23,
		values: Vec::new(),
	}));
	for first_object in [true, false] {
		let track = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info.clone());
		let group = track.create_empty(group::Info { start: 0 }).unwrap();
		group
			.set_wire(group::Wire {
				sparse: false,
				first_object,
				first_id: 33,
				extensions: true,
				has_end: true,
				hole: None,
				last: None,
			})
			.unwrap();
		let consumer = group.consume();
		assert_eq!(misses_head(&consumer, 0), !first_object, "first_object={first_object}");
		assert!(!misses_head(&consumer, 33), "first_object={first_object}");
	}
}

/// A standalone `END_OF_TRACK` on a timed track uses the moq-timestamp Object ID (see
/// [`timed_end`]), not the frame ordinal, on every draft.
#[kio::test]
async fn standalone_end_of_track_uses_the_timestamp_object_id() {
	use crate::lite::test_transport::{Log, SinkSession};
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let track = track::Producer::new(
			Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::timed().with_timescale(Timescale::MILLI),
		);
		let subscriber = track.subscribe(None);
		let mut group = track.append_empty(Timestamp::from_millis(1000).unwrap()).unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"a".as_slice()))
			.unwrap();
		group
			.write_frame(Frame::new(Timestamp::from_millis(1033).unwrap(), b"b".as_slice()))
			.unwrap();
		group.finish().unwrap();

		let log = Log::default();
		let serve = TrackServe::new(
			crate::driver::Transport::new(SinkSession::new(log)),
			subscriber,
			RequestId(1),
			version,
			ServeRange::default(),
		);
		let wire = serve.wire_end(track::Position { group: 1000, frame: 2 });
		assert_eq!(wire, Some(track::Position { group: 1000, frame: 34 }), "{version}");
		// An upper bound declared above the finished group's actual frame count clamps past
		// its last delivered Object ID rather than falling back to the raw ordinal.
		assert_eq!(
			serve.wire_end(track::Position { group: 1000, frame: 5 }),
			Some(track::Position { group: 1000, frame: 34 }),
			"{version}"
		);
	}

	// A bounded subscription stopping at Object 0 of the final group (which holds Objects 0
	// and 33) must not emit a standalone END_OF_TRACK past its object cap.
	let mut track = track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed().with_timescale(Timescale::MILLI),
	);
	let mut group = track.append_empty(Timestamp::from_millis(1000).unwrap()).unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1000).unwrap(), b"a".as_slice()))
		.unwrap();
	group
		.write_frame(Frame::new(Timestamp::from_millis(1033).unwrap(), b"b".as_slice()))
		.unwrap();
	group.finish().unwrap();
	track.finish_at(track::Position { group: 1000, frame: 2 }).unwrap();

	for (cap, expect_end) in [
		(Some(0), None),
		(Some(33), Some(track::Position { group: 1000, frame: 34 })),
	] {
		let log = Log::default();
		let mut serve = TrackServe::new(
			crate::driver::Transport::new(SinkSession::new(log)),
			track.subscribe(None),
			RequestId(2),
			Version::Draft23,
			ServeRange {
				start: None,
				end: Some(ietf::EndLocation {
					group: 1000,
					object: cap,
				}),
			},
		);
		serve.phase = ServePhase::Draining(Ok(Some(track::Position { group: 1000, frame: 2 })));
		assert_eq!(serve.end(), expect_end, "cap={cap:?}");
	}
}

/// A relayed timed group's own Object IDs, gaps and all, reach every draft unchanged, and
/// the live edge an upstream reported is in the same IDs whatever draft asks for it.
#[kio::test]
async fn a_relayed_timed_group_keeps_its_object_ids_on_every_draft() {
	use crate::lite::test_transport::{Log, SinkSession};

	for source in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let info = track::Info {
			timescale: Some(Timescale::MILLI),
			properties: Some(Arc::new(crate::model::object::TrackProperties {
				version: source,
				values: Vec::new(),
			})),
			..track::Info::timed()
		};
		let track = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info);
		track.report_object(1000, 33);
		let mut group = track.append_empty(Timestamp::from_millis(1000).unwrap()).unwrap();
		group
			.set_wire(group::Wire {
				sparse: false,
				first_object: true,
				first_id: 0,
				extensions: true,
				has_end: true,
				hole: None,
				last: None,
			})
			.unwrap();
		for (oid, ms, payload) in [(0u64, 1000u64, b"a".as_slice()), (33u64, 1033u64, b"b".as_slice())] {
			group.mark_gap(oid, None).unwrap();
			let mut f = group
				.create_object(crate::frame::Header {
					info: crate::frame::Info {
						size: payload.len() as u64,
						timestamp: Timestamp::from_millis(ms).unwrap(),
					},
					fields: Some(Arc::new(crate::model::object::Fields {
						id: oid,
						properties: Default::default(),
					})),
					inflated: None,
				})
				.unwrap();
			f.write(bytes::Bytes::copy_from_slice(payload)).unwrap();
			group = f.finish().unwrap();
		}
		let consumer = group.consume();
		group.finish().unwrap();
		assert_eq!(
			live_edge(&track.consume()).largest,
			Some(Location {
				group: 1000,
				object: 33
			}),
			"{source}"
		);
		assert!(consumer.wire().is_some_and(|wire| wire.fetchable()), "{source}");

		for egress in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			let label = format!("{source} -> {egress}");
			let log = Log::default();
			let mut serve = GroupServe::new(
				crate::driver::Transport::new(SinkSession::new(log.clone())),
				ietf::GroupHeader {
					track_alias: 1,
					group_id: 1000,
					sub_group_id: 0,
					publisher_priority: 128,
					flags: Default::default(),
				},
				Rank::solo(kio::Producer::new(0i8).consume()),
				consumer.clone(),
				egress,
				GroupSlice::default(),
			);
			kio::wait(|waiter| serve.poll_serve(waiter)).await.unwrap();
			let written = log.writes.lock().unwrap().clone();
			let mut r = crate::coding::Decoder::new(&written, egress.into());
			let header = ietf::GroupHeader::decode(&mut r, egress).unwrap();
			assert_eq!(header.group_id, 1000, "{label}");
			assert_eq!(r.varint().unwrap(), 0, "{label}: Object ID 0");
			assert_eq!(r.varint().unwrap(), 0, "{label}");
			assert_eq!(r.varint().unwrap(), 1, "{label}");
			assert_eq!(r.slice(1).unwrap(), b"a", "{label}");
			assert_eq!(r.varint().unwrap(), 32, "{label}: delta 32 -> Object ID 33");
			assert_eq!(r.varint().unwrap(), 0, "{label}");
			assert_eq!(r.varint().unwrap(), 1, "{label}");
			assert_eq!(r.slice(1).unwrap(), b"b", "{label}");
			assert!(r.is_empty(), "{label}");
		}
	}
}

/// A timed group from moq-lite or a local publisher takes the same moq-timestamp Object IDs
/// and TIMESTAMP_TIE on every draft: two frames tied at the start take IDs 0 and 1 (tie 1),
/// and the next at 33 ms takes ID 33.
#[kio::test]
async fn a_local_timed_group_takes_timestamp_ids_on_every_draft() {
	use crate::lite::test_transport::{Log, SinkSession};

	let track = track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed().with_timescale(Timescale::MILLI),
	);
	let mut group = track.append_empty(Timestamp::from_millis(1000).unwrap()).unwrap();
	for ms in [1000, 1000, 1033] {
		group
			.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), b"x".as_slice()))
			.unwrap();
	}
	let consumer = group.consume();
	group.finish().unwrap();

	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let log = Log::default();
		let mut serve = GroupServe::new(
			crate::driver::Transport::new(SinkSession::new(log.clone())),
			ietf::GroupHeader {
				track_alias: 1,
				group_id: 1000,
				sub_group_id: 0,
				publisher_priority: 128,
				flags: Default::default(),
			},
			Rank::solo(kio::Producer::new(0i8).consume()),
			consumer.clone(),
			version,
			GroupSlice::default(),
		);
		kio::wait(|waiter| serve.poll_serve(waiter)).await.unwrap();
		let written = log.writes.lock().unwrap().clone();
		let mut r = crate::coding::Decoder::new(&written, version.into());
		let header = ietf::GroupHeader::decode(&mut r, version).unwrap();
		assert!(header.flags.has_extensions, "{version}");
		let mut objects = Vec::new();
		let mut prior: Option<u64> = None;
		while !r.is_empty() {
			let delta = r.varint().unwrap();
			let id = prior.map_or(delta, |prior| prior + delta + 1);
			let properties = r.bytes().unwrap().to_vec();
			let size = r.varint().unwrap() as usize;
			r.slice(size).unwrap();
			objects.push((id, properties));
			prior = Some(id);
		}
		let ids: Vec<u64> = objects.iter().map(|(id, _)| *id).collect();
		assert_eq!(ids, [0, 1, 33], "{version}");
		assert!(objects[0].1.is_empty() && objects[2].1.is_empty(), "{version}");
		assert!(!objects[1].1.is_empty(), "{version}: TIMESTAMP_TIE 1");
	}
}

/// A local suffix starts on a tie. Only frame 0 reveals that the requested object
/// at ID 6 is the second frame at 5 ms.
#[kio::test]
async fn a_timed_suffix_fetches_the_head_on_every_draft() {
	use crate::lite::test_transport::{Log, SinkSession};

	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let info = track::Info::timed().with_timescale(Timescale::MILLI);
		let track = track::Producer::new(Arc::new(crate::broadcast::Info::default()), "video", info.clone());
		let requests = track.requests();
		let mut subscriber = track.subscribe(None);
		let mut tail = track.create_empty(group::Info { start: 0 }).unwrap();
		tail.start_at(1).unwrap();
		let time = Timestamp::from_millis(5).unwrap();
		tail.write_frame(Frame::new(time, b"b".as_slice())).unwrap();
		tail.finish().unwrap();

		let log = Log::default();
		let group = subscriber.recv_group().await.unwrap().unwrap();
		assert_eq!(group.first_frame(), 1);
		let mut track_serve = TrackServe::new(
			crate::driver::Transport::new(SinkSession::new(log.clone())),
			subscriber,
			RequestId(1),
			version,
			ServeRange::default(),
		);
		let mut serve = track_serve.serve_group(
			group,
			GroupSlice {
				skip: 6,
				until: Some(7),
			},
		);
		let waiter = kio::Waiter::noop();
		assert!(serve.poll_serve(&waiter).is_pending(), "{version}");
		let fill = requests.requested_fill_group().await.unwrap();
		assert_eq!((fill.key(), fill.frame_start()), (0, 0));
		let mut whole = fill.accept(info).unwrap().unwrap();
		for payload in [b"a", b"b"] {
			whole.write_frame(Frame::new(time, payload.as_slice())).unwrap();
		}
		whole.finish().unwrap();
		kio::wait(|waiter| serve.poll_serve(waiter)).await.unwrap();

		let written = log.writes.lock().unwrap();
		let mut r = crate::coding::Decoder::new(&written, version.into());
		let header = ietf::GroupHeader::decode(&mut r, version).unwrap();
		assert!(header.flags.has_extensions);
		assert_eq!(r.varint().unwrap(), 6, "{version}");
		assert!(!r.bytes().unwrap().is_empty(), "{version}: TIMESTAMP_TIE");
		assert_eq!(r.bytes().unwrap(), b"b");
		assert!(r.is_empty());
	}
}

/// Pool pressure sheds the frames an open timed stream already read, after which the copy
/// only estimates its last moq-timestamp Object ID from its latest timestamp. With a tied
/// trailing frame that estimate is the last data ID itself, so END_OF_GROUP takes the stream's
/// own next ID instead, never repeating one.
#[kio::test]
async fn a_shed_timed_group_ends_past_its_last_tied_id() {
	use crate::lite::test_transport::{Log, SinkSession};

	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let mut info = crate::broadcast::Info::new();
		// Bounded, so a shrink reaches the track, and roomy until it does.
		info.pool = crate::cache::Pool::new(crate::cache::Config::default().with_capacity(64 << 20));
		let pool = info.pool.clone();
		let broadcast = info.produce();
		let track = broadcast
			.create_track("video", track::Info::timed().with_timescale(Timescale::MILLI))
			.unwrap();
		// A flight could bring back what the cache sheds, so it sheds what every reader took.
		let _requests = track.requests().partial_groups();
		let mut group = track.append_empty(Timestamp::from_millis(1000).unwrap()).unwrap();
		// Frame 0 alone fills the warm head the cache keeps, so the frames after it shed.
		let head = bytes::Bytes::from(vec![0u8; 3 << 19]);
		for (ms, payload) in [(1000, head), (1033, "x".into()), (1033, "x".into())] {
			group
				.write_frame(Frame::new(Timestamp::from_millis(ms).unwrap(), payload))
				.unwrap();
		}

		let log = Log::default();
		let mut serve = GroupServe::new(
			crate::driver::Transport::new(SinkSession::new(log.clone())),
			ietf::GroupHeader {
				track_alias: 1,
				group_id: 1000,
				sub_group_id: 0,
				publisher_priority: 128,
				flags: Default::default(),
			},
			Rank::solo(kio::Producer::new(0i8).consume()),
			group.consume(),
			version,
			GroupSlice::default(),
		);
		let waiter = kio::Waiter::noop();
		assert!(
			serve.poll_serve(&waiter).is_pending(),
			"{version}: the group is still open"
		);
		pool.resize(0);
		let consumer = group.consume();
		assert!(
			consumer.last_object_edge().unwrap().estimated,
			"{version}: the copy shed what the stream read"
		);
		group.finish_at(1033).unwrap();
		kio::wait(|waiter| serve.poll_serve(waiter)).await.unwrap();

		let written = log.writes.lock().unwrap().clone();
		let mut r = crate::coding::Decoder::new(&written, version.into());
		ietf::GroupHeader::decode(&mut r, version).unwrap();
		let mut objects = Vec::new();
		let mut prior: Option<u64> = None;
		while !r.is_empty() {
			let delta = r.varint().unwrap();
			let id = prior.map_or(delta, |prior| prior + delta + 1);
			r.bytes().unwrap();
			let status = match r.varint().unwrap() as usize {
				0 => r.varint().unwrap(),
				size => {
					r.slice(size).unwrap();
					0
				}
			};
			objects.push((id, status));
			prior = Some(id);
		}
		assert_eq!(
			objects,
			[(0, 0), (33, 0), (34, 0), (35, 0), (36, END_OF_GROUP)],
			"{version}"
		);
	}
}

/// - Empty finished timed group G with `finish_at(G, 3)` places `END_OF_TRACK` at (G+1, 0).
/// - Ordinary `finish()` checks `range.end.object` on final group G before emitting `END_OF_TRACK`.
#[kio::test]
async fn timed_end_of_track_regressions() {
	use crate::lite::test_transport::{Log, SinkSession};

	// 5. Empty finished timed group G with finish_at(G, 3) resolves END_OF_TRACK to (G+1, 0).
	let mut empty_track = track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed().with_timescale(Timescale::MILLI),
	);
	let empty_group = empty_track.append_empty(Timestamp::from_millis(3000).unwrap()).unwrap();
	empty_group.finish().unwrap();
	empty_track
		.finish_at(track::Position { group: 3000, frame: 3 })
		.unwrap();
	let mut empty_serve = TrackServe::new(
		crate::driver::Transport::new(SinkSession::new(Log::default())),
		empty_track.subscribe(None),
		RequestId(3),
		Version::Draft23,
		ServeRange::default(),
	);
	empty_serve.phase = ServePhase::Draining(Ok(Some(track::Position { group: 3000, frame: 3 })));
	assert_eq!(empty_serve.end(), Some(track::Position { group: 3001, frame: 0 }));

	// 6. Ordinary finish() checks range.end.object on final group G before emitting END_OF_TRACK.
	let mut cap_track = track::Producer::new(
		Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed().with_timescale(Timescale::MILLI),
	);
	let mut cap_group = cap_track.append_empty(Timestamp::from_millis(4000).unwrap()).unwrap();
	cap_group
		.write_frame(Frame::new(Timestamp::from_millis(4000).unwrap(), b"a".as_slice()))
		.unwrap();
	cap_group
		.write_frame(Frame::new(Timestamp::from_millis(4033).unwrap(), b"b".as_slice()))
		.unwrap();
	cap_group.finish().unwrap();
	let finish_pos = track::Position { group: 4001, frame: 0 };
	cap_track.finish_at(finish_pos).unwrap();
	for (cap, expect_end) in [(Some(0), None), (Some(33), Some(finish_pos)), (None, Some(finish_pos))] {
		let mut cap_serve = TrackServe::new(
			crate::driver::Transport::new(SinkSession::new(Log::default())),
			cap_track.subscribe(None),
			RequestId(4),
			Version::Draft23,
			ServeRange {
				start: None,
				end: Some(ietf::EndLocation {
					group: 4000,
					object: cap,
				}),
			},
		);
		cap_serve.phase = ServePhase::Draining(Ok(Some(finish_pos)));
		assert_eq!(cap_serve.end(), expect_end, "ordinary finish cap={cap:?}");
	}
}
