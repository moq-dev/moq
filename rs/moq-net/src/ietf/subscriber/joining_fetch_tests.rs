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

/// A draft-18 FETCH_OK ending at Object 0 of a group short of the last one asked for covers
/// that group whole (section 10.13): a reader gets it, and hears of the groups past it as a
/// gap rather than waiting on them forever.
#[kio::test]
async fn a_draft18_answer_ending_at_a_whole_group_covers_it() {
	const LIVE: u64 = 3;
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
			track::Info::default().with_timescale(None).with_max_age(None),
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
			None,
		));
		settle().await;
		let (_, recv) = session.clone().open_bi(Default::default()).await.unwrap();
		let mut stream = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
		subscriber.clone().recv_fill(&mut stream).await.unwrap();
		serving.await.expect("run_group_fetch");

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
