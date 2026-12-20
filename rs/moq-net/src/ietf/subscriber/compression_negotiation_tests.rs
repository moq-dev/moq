use super::*;
use crate::Timestamp;
use crate::coding::{Encode, Encoder};
use crate::model::ProduceTest;
#[test]
fn a_compression_declaration_requires_mutual_negotiation() {
	let properties = ietf::Properties {
		compress: true,
		..Default::default()
	};
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		assert!(matches!(
			refused(&properties, version, false),
			Some(ietf::properties::Refused::Extension)
		));
		assert!(refused(&properties, version, true).is_none(), "{version}");
	}
	let info = accepted_info(&properties, Version::Draft22);
	assert_eq!(info.compression, crate::track::Compression::Deflate);
	assert!(info.properties.unwrap().values.is_empty());
}

/// An inline `END_OF_TRACK` on a timed track carries a sparse wire Object ID
/// (`34` after objects `0` and `33`), which the subscriber translates to the model's frame
/// ordinal (`2`) rather than storing `34` as a frame count cap.
#[kio::test]
async fn inline_end_of_track_translates_sparse_wire_object_id_to_frame_count() {
	let version = Version::Draft23;
	let mut bytes = Vec::new();
	{
		let mut w = Encoder::new(&mut bytes, version.into());
		ietf::GroupHeader {
			track_alias: 7,
			group_id: 1000,
			sub_group_id: 0,
			publisher_priority: 128,
			flags: ietf::GroupFlags {
				first_object: true,
				has_extensions: false,
				..Default::default()
			},
		}
		.encode(&mut w, version)
		.unwrap();
		// Object 0 (delta 0)
		w.varint(0u64).unwrap();
		w.varint(1u64).unwrap();
		w.slice(b"a");
		// Object 33 (delta 32)
		w.varint(32u64).unwrap();
		w.varint(1u64).unwrap();
		w.slice(b"b");
		// END_OF_TRACK at wire Object ID 34 (delta 0, len 0, status 0x04)
		w.varint(0u64).unwrap();
		w.varint(0u64).unwrap();
		w.varint(super::END_OF_TRACK).unwrap();
	}

	let session = crate::lite::test_transport::ScriptedSession::per_stream_eof(vec![bytes]);
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let tasks = crate::util::TaskSet::new();
	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks.0.clone(),
		Default::default(),
	);
	let info = track::Info::timed().with_timescale(Timescale::MILLI);
	let track = track::Producer::new(std::sync::Arc::new(crate::broadcast::Info::default()), "video", info);
	let mut sub = track.subscribe(None);
	let fill = kio::Producer::new(Fill::Done);
	{
		let mut state = subscriber.state.lock();
		state.subscribes.insert(
			RequestId(1),
			TrackState {
				alias: Some(7),
				timing: Some(Timescale::MILLI),
				..TrackState::new(track.clone(), Path::from_static("room"), fill)
			},
		);
		insert_track_alias(&state.aliases, 7, RequestId(1)).unwrap();
	}

	let (_, raw) = crate::driver::Transport::new(session)
		.open_bi(Default::default())
		.await
		.unwrap();
	let mut stream = Reader::new(raw, version);
	subscriber.clone().recv_group(&mut stream).await.unwrap();

	let mut group = sub.recv_group().await.unwrap().unwrap();
	assert_eq!(group.start, 1000);
	let f0 = group.read_frame().await.unwrap().unwrap();
	let f1 = group.read_frame().await.unwrap().unwrap();
	assert_eq!(f0.timestamp, Timestamp::from_millis(1000).unwrap());
	assert_eq!(f1.timestamp, Timestamp::from_millis(1033).unwrap());
	assert!(group.read_frame().await.unwrap().is_none());
	// The model's declared end must be frame ordinal 2, not wire Object ID 34.
	assert_eq!(
		kio::wait(|waiter| sub.poll_finished(waiter)).await.unwrap(),
		track::Position { group: 1000, frame: 2 }
	);
}
