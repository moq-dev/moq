use super::*;
use crate::{coding::Encode as _, lite::test_transport::ScriptedSession, model::ProduceTest};
async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

fn message_bytes<'m, M: Message<'m>>(id: u64, msg: &M, version: Version) -> Vec<u8> {
	let mut buf = Vec::new();
	crate::coding::Encoder::new(&mut buf, version.into())
		.varint(id)
		.unwrap();
	msg.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf
}

const LIVE: u64 = 3;

async fn receive(
	version: Version,
	ok: Vec<u8>,
	objects: Vec<u8>,
) -> (track::Ordered, track::Producer, track::Requests) {
	let session = ScriptedSession::per_stream_eof(vec![ok, objects]);
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let subscriber = Subscriber::new(SubscriberConfig {
		peer_setup: peer::PeerSetup::default(),
		..SubscriberConfig::test(
			crate::driver::Transport::new(session.clone()),
			crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			version,
			tasks,
		)
	});
	let mut track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed().with_max_age(None),
	);
	let dynamic = track.requests();
	track.start_at(LIVE).unwrap();
	track.create_empty(LIVE.into()).unwrap().finish().unwrap();
	let mut reading = track
		.consume()
		.subscribe(Some(
			track::Subscription::default()
				.with_range(0..LIVE + 1)
				.ordered(track::Order::Ascending)
				.with_max(None),
		))
		.await
		.unwrap()
		.ordered();
	assert!(futures_util::FutureExt::now_or_never(reading.next_item()).is_none());
	let fill = dynamic.requested_fill().await.unwrap().expect("a live track");
	assert_eq!((fill.start().group, fill.end()), (0, LIVE));

	let serving = kio::clock::sim::spawn(subscriber.clone().run_group_fetch(
		Path::from_static("broadcast"),
		"video".into(),
		fill,
		Some(Timescale::MILLI),
	));
	settle().await;
	let (_, recv) = session.clone().open_bi(Default::default()).await.unwrap();
	let mut stream = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
	subscriber.clone().recv_fill(&mut stream).await.unwrap();
	serving.await.expect("run_group_fetch");

	assert!(session.log.closes().is_empty());
	(reading, track, dynamic)
}

/// A draft-18 FETCH_OK ending at Object 0 of a group short of the last one asked for covers
/// that group whole (section 10.13): a reader gets it, and hears of the groups past it as a
/// gap rather than waiting on them forever.
#[kio::test]
async fn a_draft18_answer_ending_at_a_whole_group_covers_it() {
	let version = Version::Draft18;
	for end in 0..LIVE {
		let ok = message_bytes(
			ietf::FetchOk::ID,
			&ietf::FetchOk {
				end_of_track: false,
				end_location: ietf::Location { group: end, object: 0 },
				largest: None,
				properties: Default::default(),
			},
			version,
		);
		let mut objects = Vec::new();
		let mut w = crate::coding::Encoder::new(&mut objects, version.into());
		w.varint(ietf::FetchHeader::TYPE).unwrap();
		ietf::FetchHeader {
			request_id: RequestId(1),
		}
		.encode(&mut w, version)
		.unwrap();
		for key in 0..=end {
			ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				// Later Group IDs are deltas past the prior one.
				group: Some(0),
				object: Some(0),
				priority: Some(0),
				properties: None,
			}
			.encode(&mut w, version)
			.unwrap();
			w.bytes(&[key as u8]).unwrap();
		}

		let (mut reading, _track, _requests) = receive(version, ok, objects).await;
		let mut seen = Vec::new();
		while seen.last() != Some(&(LIVE..LIVE + 1, true)) {
			let item = kio::clock::timeout(Duration::from_secs(60), reading.next_item()).await;
			seen.push(match item.expect("a verdict on every group").unwrap() {
				Some(track::Item::Group(group)) => (group.start..group.start + 1, true),
				Some(track::Item::Gap { range, .. }) => (range, false),
				other => panic!("unexpected item: {:?}", other.is_some()),
			});
		}
		let mut expected: Vec<_> = (0..=end).map(|key| (key..key + 1, true)).collect();
		if end + 1 < LIVE {
			expected.push((end + 1..LIVE, false));
		}
		expected.push((LIVE..LIVE + 1, true));
		assert_eq!(seen, expected, "end {end}");
	}
}

/// FETCH_OK only promises coverage. A finite last Object ID leaves later timed IDs
/// possible, even if it is so large that a JS number would round the exclusive end.
#[kio::test]
async fn sparse_fetch_skips_only_explicit_whole_groups() {
	use ietf::FetchObject as Entry;
	for version in [Version::Draft20, Version::Draft22] {
		for (end, object, reason) in [
			(2, Entry::WHOLE_GROUP, Some(Entry::END_OF_NON_EXISTENT_RANGE)),
			(1, Entry::WHOLE_GROUP, Some(Entry::END_OF_NON_EXISTENT_RANGE)),
			(2, 5, Some(Entry::END_OF_NON_EXISTENT_RANGE)),
			(2, 1 << 53, Some(Entry::END_OF_NON_EXISTENT_RANGE)),
			(2, Entry::WHOLE_GROUP, Some(Entry::END_OF_UNKNOWN_RANGE)),
			(2, Entry::WHOLE_GROUP, None),
		] {
			let ok = message_bytes(
				ietf::FetchOk::ID,
				&ietf::FetchOk {
					end_of_track: false,
					end_location: ietf::Location { group: end, object },
					largest: None,
					properties: Default::default(),
				},
				version,
			);
			let mut objects = Vec::new();
			let mut w = crate::coding::Encoder::new(&mut objects, version.into());
			w.varint(ietf::FetchHeader::TYPE).unwrap();
			ietf::FetchHeader {
				request_id: RequestId(1),
			}
			.encode(&mut w, version)
			.unwrap();
			if let Some(reason) = reason {
				Entry::EndOfRange {
					reason,
					group: end,
					object,
				}
				.encode(&mut w, version)
				.unwrap();
			}
			let (reading, _track, _requests) = receive(version, ok, objects).await;
			let skipped = reason == Some(Entry::END_OF_NON_EXISTENT_RANGE);
			assert_eq!(reading.is_skipped(0..end), skipped);
			assert_eq!(
				reading.is_skipped(end..end + 1),
				skipped && object == Entry::WHOLE_GROUP
			);
			if end + 1 < LIVE {
				assert!(!reading.is_skipped(end + 1..LIVE));
			}
		}
	}
}

/// An empty timed group starts with GROUP_FIN at its end offset, not necessarily Object 0.
#[kio::test]
async fn sparse_fetch_takes_the_gap_on_a_nonzero_first_object() {
	let version = Version::Draft22;
	let key = LIVE - 1;
	let fin = object::group_fin(key, None, LIVE, version, Some(1)).unwrap();
	assert_eq!(fin.id, 1);
	let properties = object::write(&fin.properties, Some(version), version).unwrap();
	let ok = message_bytes(
		ietf::FetchOk::ID,
		&ietf::FetchOk {
			end_of_track: false,
			end_location: ietf::Location {
				group: key,
				object: fin.id,
			},
			largest: None,
			properties: Default::default(),
		},
		version,
	);
	let mut objects = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut objects, version.into());
	w.varint(ietf::FetchHeader::TYPE).unwrap();
	ietf::FetchHeader {
		request_id: RequestId(1),
	}
	.encode(&mut w, version)
	.unwrap();
	ietf::FetchObject::Object {
		subgroup: ietf::FetchSubgroup::Zero,
		group: Some(key),
		object: Some(fin.id),
		priority: Some(0),
		properties: Some(properties.clone()),
	}
	.encode(&mut w, version)
	.unwrap();
	w.bytes(&[]).unwrap();
	let (reading, _track, _requests) = receive(version, ok, objects).await;
	assert!(reading.is_skipped(key - 1..key));
	assert!(!reading.is_skipped(0..key));

	let mut track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed().with_max_age(None),
	);
	let mut fill = RunFill::new(version, Some(Timescale::MILLI), true, 0..LIVE);
	fill.take(
		FetchedObject {
			group: Some(key),
			object: Some(fin.id),
			datagram: false,
			subgroup_ok: true,
			properties: Some(properties),
		},
		&mut track,
	)
	.unwrap();
	assert!(track.skipped(0..LIVE).iter().eq(std::iter::once(&(key - 1..key))));
}

#[kio::test]
async fn sparse_fill_splits_the_final_marker_group() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for object in [5, ietf::FetchObject::WHOLE_GROUP] {
			let track = track::Producer::new(
				std::sync::Arc::new(crate::broadcast::Info::default()),
				"video",
				track::Info::timed().with_max_age(None),
			);
			let mut fill = RunFill::new(version, Some(Timescale::MILLI), true, 0..LIVE);
			fill.end_range(&track, true, LIVE - 1, object).unwrap();
			let end = if object == 5 { LIVE - 1 } else { LIVE };
			assert!(track.skipped(0..LIVE).iter().eq(std::iter::once(&(0..end))));
		}
	}
}
