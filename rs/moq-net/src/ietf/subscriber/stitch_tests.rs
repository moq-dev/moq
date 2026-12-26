use super::*;
use crate::{coding::Encode as _, lite::test_transport::ScriptedSession, model::ProduceTest};
const KEY: u64 = 4;
/// A group fetch's objects after the FETCH_HEADER: the first one names the group and
/// `start`, and every later one is the next object.
fn group_fetch_objects(version: Version, payloads: &[&[u8]]) -> Vec<u8> {
	let mut buf = Vec::new();
	for (index, payload) in payloads.iter().enumerate() {
		let first = index == 0;
		ietf::FetchObject::Object {
			subgroup: ietf::FetchSubgroup::Zero,
			group: first.then_some(KEY),
			object: first.then_some(0),
			priority: first.then_some(0),
			properties: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
		.unwrap();
		crate::coding::Encoder::new(&mut buf, version.into())
			.varint(payload.len() as u64)
			.unwrap();
		buf.extend_from_slice(payload);
	}
	buf.to_vec()
}

/// A subscriber reading one scripted group fetch stream, already past its header.
struct GroupFetchRun {
	subscriber: Subscriber,
	stream: Reader<crate::transport::boxed::RecvStream, Version>,
	track: track::Producer,

	_tasks: (Tasks, TaskSet),
}

impl GroupFetchRun {
	async fn new(version: Version, objects: Vec<u8>) -> Self {
		let session = ScriptedSession::per_stream_eof(vec![objects]);
		let tasks = TaskSet::new();
		let subscriber = Subscriber::new(SubscriberConfig {
			peer_setup: peer::PeerSetup::default(),
			..SubscriberConfig::test(
				crate::driver::Transport::new(session.clone()),
				crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
				version,
				tasks.0.clone(),
			)
		});
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let track = track::Producer::new(
			std::sync::Arc::new(crate::broadcast::Info::default()),
			"video",
			track::Info::default().with_timescale(None).with_max_age(None),
		);

		Self {
			subscriber,
			stream: Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
			track,
			_tasks: tasks,
		}
	}

	/// Queue the cache miss through the same request state as a wire FETCH, answered
	/// through group `KEY`'s object `end` when set. The fetch resolves once the stream
	/// writes the group.
	async fn slot(
		&self,
		timescale: Option<Timescale>,
		end: Option<u64>,
	) -> (
		kio::Producer<GroupFetch>,
		std::pin::Pin<Box<kio::Pending<track::Fetching>>>,
	) {
		let dynamic = self.track.requests();
		let mut fetch = Box::pin(self.track.consume().fetch_group(KEY, None));
		assert!(futures_util::poll!(fetch.as_mut()).is_pending());
		let fill = dynamic
			.requested_fill()
			.await
			.expect("group request")
			.expect("a live track");
		let slot = kio::Producer::new(GroupFetch::Ready(RangeFetch {
			fill: std::sync::Arc::new(fill),
			timing: timescale,
			first: KEY,
			last: KEY,
			start: 0,
			end,
			require_group_end: false,
		}));
		(slot, fetch)
	}
}

/// FETCH_OK's End Location inside the group bounds the stream: one that runs past it
/// fails the group instead of caching it. On every draft it is the range covered, not a
/// promise of every object before it: a stream that FINs short is whole, since timestamp
/// Object IDs skip ticks (draft-18 section 10.13, draft-22 section 9.11).
#[kio::test]
async fn a_group_fetch_stays_within_its_end_location() {
	const END: u64 = 3;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (count, complete) in [(2, true), (3, true), (4, false)] {
			let payloads: Vec<&[u8]> = [b"a", b"b", b"c", b"d"][..count].iter().map(|p| &p[..]).collect();
			let mut run = GroupFetchRun::new(version, group_fetch_objects(version, &payloads)).await;

			let (slot, fetch) = run.slot(None, Some(END)).await;
			let res = run.subscriber.recv_group_fetch(&mut run.stream, slot).await;
			assert_eq!(res.is_ok(), complete, "{version} {count} objects: {res:?}");
			assert!(futures_util::FutureExt::now_or_never(run.track.closed()).is_none());

			let mut read = 0;
			let end = match fetch.await {
				Ok(mut consumer) => loop {
					match consumer.read_frame().await {
						Ok(Some(_)) => read += 1,
						Ok(None) => break Ok(read),
						Err(err) => break Err(err),
					}
				},
				Err(err) => Err(err),
			};
			match complete {
				true => assert_eq!(end.expect("a complete group"), count as u64, "{version}"),
				false => assert!(end.is_err(), "{version} {count} objects: the group must fail, not end"),
			}
		}
	}
}

/// A stream that FINs before the group its End Location bounds, with no objects or after
/// an earlier group, refuses the bounded group for now on every draft, since objects past
/// the bound may still be written.
#[kio::test]
async fn a_range_fetch_refuses_an_unreached_bounded_group() {
	let last = KEY + 2;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for objects in [Vec::new(), group_fetch_objects(version, &[b"a"])] {
			let empty = objects.is_empty();
			let mut run = GroupFetchRun::new(version, objects).await;
			let dynamic = run.track.requests();
			let consumer = run.track.consume();
			run.track.start_at(last + 1).unwrap();
			run.track.create_empty((last + 1).into()).unwrap().finish().unwrap();
			// From group 0, which a time start names whatever is held, so the history below
			// the feed is asked as a miss rather than looked up.
			let mut reading = consumer
				.subscribe(Some(
					track::Subscription::default()
						.with_range(0..last + 1)
						.ordered(crate::track::Order::Ascending)
						.with_max(None),
				))
				.await
				.unwrap();
			assert!(futures_util::FutureExt::now_or_never(reading.recv_group()).is_none());
			let fill = dynamic.requested_fill().await.unwrap().expect("a live track");
			let bounded = consumer.fetch_group(last, None);
			let slot = kio::Producer::new(GroupFetch::Ready(RangeFetch {
				fill: std::sync::Arc::new(fill),
				timing: None,
				first: 0,
				last,
				start: 0,
				end: Some(2),
				require_group_end: false,
			}));
			let res = run.subscriber.recv_group_fetch(&mut run.stream, slot).await;
			assert!(res.is_ok(), "{version} empty={empty}: {res:?}");
			let bounded = kio::clock::timeout(Duration::from_secs(1), bounded)
				.await
				.expect("refused");
			assert!(
				matches!(bounded, Err(Error::Stream(crate::StreamError::NotFound))),
				"{version} empty={empty}: {:?}",
				bounded.err()
			);
		}
	}
}
