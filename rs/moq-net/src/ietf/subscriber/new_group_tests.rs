use super::*;
use crate::frame::Frame;
use crate::{model::ProduceTest, transport::memory};

async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

const VERSION: Version = Version::Draft22;

type PeerStream = Stream<Transport, Version>;

struct Relay {
	track: track::Consumer,
	probe: Subscriber,
	peer: memory::Session,
	serving: kio::clock::sim::JoinHandle<()>,
	/// Landed groups stay open, as a live publisher's would.
	landed: Vec<group::Producer>,
	_broadcast: crate::broadcast::Producer,
	_tasks: TaskSet,
}

/// Serve one track upstream, for a first subscriber still waiting on its answer.
async fn relay() -> (Relay, kio::Pending<track::Subscribing>) {
	relay_on(VERSION).await
}

async fn relay_on(version: Version) -> (Relay, kio::Pending<track::Subscribing>) {
	let (session, peer) = memory::pair(memory::Config::default());
	let (tasks, task_set) = TaskSet::new();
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
	let first = track.subscribe(None);
	let request = dynamic.requested_track().await.expect("no track requested");
	let probe = subscriber.clone();
	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});
	let relay = Relay {
		track,
		probe,
		peer,
		serving,
		landed: Vec::new(),
		_broadcast: broadcast,
		_tasks: task_set,
	};
	(relay, first)
}

async fn read(stream: &mut PeerStream) -> (u64, ietf::Body) {
	let read = async {
		let id = stream.reader.varint().await.unwrap();
		(id, stream.reader.decode::<ietf::Body>().await.unwrap())
	};
	kio::clock::timeout(Duration::from_secs(1), read)
		.await
		.expect("the relay sent nothing")
}

impl Relay {
	/// Accept the SUBSCRIBE the relay sends upstream, returning its NEW_GROUP_REQUEST.
	async fn accept(&mut self) -> (PeerStream, Option<u64>) {
		let mut stream = Stream::accept(&mut crate::driver::Transport::new(self.peer.clone()), VERSION)
			.await
			.unwrap();
		let (id, body) = read(&mut stream).await;
		assert_eq!(id, ietf::Subscribe::ID);
		let msg = ietf::Subscribe::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();
		(stream, msg.new_group)
	}

	/// Group `key` lands in the copy: a first frame, and a delta when `delta`.
	fn land(&mut self, key: u64, delta: bool) {
		let state = self.probe.state.lock();
		let copy = state.subscribes.values().next().unwrap().producer.clone().unwrap();
		drop(state);
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), b"key".as_slice()))
			.unwrap();
		if delta {
			group
				.write_frame(Frame::new(crate::Timestamp::unscaled(group.start), b"delta".as_slice()))
				.unwrap();
		}
		self.landed.push(group);
	}

	/// A downstream subscriber joins the copy.
	async fn join(&self) -> track::Subscriber {
		let subscriber = self.track.subscribe(None).await.unwrap();
		settle().await;
		subscriber
	}
}

/// Accept the subscription at Largest Group `largest`, with or without DYNAMIC_GROUPS.
async fn accept(stream: &mut PeerStream, dynamic_groups: bool, largest: u64) {
	stream.writer.varint(ietf::SubscribeOk::ID).await.unwrap();
	stream
		.writer
		.encode(&ietf::SubscribeOk {
			track_alias: 7,
			largest: Some(ietf::Location {
				group: largest,
				object: 0,
			}),
			properties: ietf::Properties {
				dynamic_groups,
				..Default::default()
			},
		})
		.await
		.unwrap();
	settle().await;
}

/// The NEW_GROUP_REQUEST of the next REQUEST_UPDATE, which carries nothing else.
async fn update(stream: &mut PeerStream) -> Option<u64> {
	let (id, body) = read(stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID);
	let msg = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();
	assert_eq!((msg.subscriber_priority, msg.forward), (None, None));
	msg.new_group
}

async fn answer(stream: &mut PeerStream) {
	stream.writer.varint(ietf::RequestOk::ID).await.unwrap();
	stream
		.writer
		.encode(&ietf::RequestOk {
			largest: None,
			active: None,
		})
		.await
		.unwrap();
	settle().await;
}

/// Nothing more reached the publisher.
async fn quiet(stream: &mut PeerStream) {
	settle().await;
	assert!(
		futures::poll!(std::pin::pin!(stream.reader.varint_maybe())).is_pending(),
		"the relay sent another message"
	);
}

/// A copy with nothing cached has no group to judge a join by, so its SUBSCRIBE asks for
/// none.
#[kio::test]
async fn a_first_subscribe_asks_for_no_group() {
	let (mut relay, _first) = relay().await;
	let (_stream, sent) = relay.accept().await;
	assert_eq!(sent, None);
	relay.serving.abort();
}

/// A join over the ratio goes upstream in a REQUEST_UPDATE for the group past the
/// newest. Joins until that group lands ask for the same one and go no further.
#[kio::test]
async fn a_join_over_the_ratio_requests_a_group() {
	let (mut relay, _first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, true, 5).await;
	relay.land(5, true);

	let _a = relay.join().await;
	assert_eq!(update(&mut stream).await, Some(6));
	answer(&mut stream).await;
	let _b = relay.join().await;
	quiet(&mut stream).await;

	relay.land(6, true);
	let _c = relay.join().await;
	assert_eq!(update(&mut stream).await, Some(7));
	answer(&mut stream).await;
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// A join under the ratio reads the current group and asks for nothing.
#[kio::test]
async fn a_join_under_the_ratio_asks_nothing() {
	let (mut relay, _first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, true, 5).await;
	relay.land(5, false);

	let _a = relay.join().await;
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// One REQUEST_UPDATE is in flight at a time; a join meanwhile goes up once it is answered.
#[kio::test]
async fn a_join_behind_an_unanswered_update_waits() {
	let (mut relay, _first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, true, 5).await;
	relay.land(5, true);

	let _a = relay.join().await;
	assert_eq!(update(&mut stream).await, Some(6));
	relay.land(6, true);
	let _b = relay.join().await;
	quiet(&mut stream).await;

	answer(&mut stream).await;
	assert_eq!(update(&mut stream).await, Some(7));
	answer(&mut stream).await;
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// A refused update ends the subscription, so nothing more goes up while PUBLISH_DONE
/// is on its way, even for a join that waited behind it.
#[kio::test]
async fn a_refused_update_sends_no_more() {
	let (mut relay, _first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, true, 5).await;
	relay.land(5, true);

	let _a = relay.join().await;
	assert_eq!(update(&mut stream).await, Some(6));
	relay.land(6, true);
	let _b = relay.join().await;
	stream.writer.varint(ietf::RequestError::ID).await.unwrap();
	stream
		.writer
		.encode(&ietf::RequestError {
			error_code: 0,
			reason_phrase: "refused".into(),
			retry_interval: 0,
		})
		.await
		.unwrap();
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// A group the publisher already has is on its way, so a join asking for it goes no
/// further.
#[kio::test]
async fn a_group_upstream_has_is_not_requested() {
	let (mut relay, _first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, true, 7).await;
	relay.land(5, true);

	let _a = relay.join().await;
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// A publisher that did not advertise DYNAMIC_GROUPS refreshes on no join, so it never
/// hears a REQUEST_UPDATE carrying one.
#[kio::test]
async fn a_publisher_without_dynamic_groups_hears_no_updates() {
	let (mut relay, _first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, false, 5).await;
	relay.land(5, true);

	let _a = relay.join().await;
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// A group still wanted when the copy goes idle rides the SUBSCRIBE that resumes it, and
/// is outstanding from there.
#[kio::test]
async fn a_resumed_copy_carries_its_request() {
	let (mut relay, first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, true, 5).await;
	relay.land(5, true);
	let a = relay.join().await;
	assert_eq!(update(&mut stream).await, Some(6));
	answer(&mut stream).await;

	// The last subscriber leaves, which cancels the upstream subscription.
	drop((first, a));
	settle().await;

	let _b = relay.track.subscribe(None);
	let (mut stream, sent) = relay.accept().await;
	assert_eq!(sent, Some(6));
	accept(&mut stream, true, 5).await;
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// A resumed copy refused upstream keeps the refusal's Retry Interval, so a relay refuses
/// the readers waiting on it with that interval rather than deriving one.
#[kio::test]
async fn a_refused_resume_keeps_the_retry_interval() {
	let (mut relay, first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, true, 5).await;
	drop(first);
	settle().await;

	let resumed = relay.track.subscribe(None);
	let (mut stream, _) = relay.accept().await;
	stream.writer.varint(ietf::RequestError::ID).await.unwrap();
	stream
		.writer
		.encode(&ietf::RequestError {
			error_code: 0x10,
			reason_phrase: "gone for now".into(),
			retry_interval: 5000,
		})
		.await
		.unwrap();
	settle().await;
	assert_eq!(
		resumed.refusal().and_then(|refusal| refusal.retry()),
		Some(Duration::from_millis(5000))
	);
	relay.serving.abort();
}

/// A live join answered with no Largest began at group 0, so a reader that then asks from
/// the oldest group, as a moq-transport SUBSCRIBE on an empty copy does once it finds no
/// group, sends no REQUEST_UPDATE. A publisher without REQUEST_UPDATE support would end
/// the subscription over it.
#[kio::test]
async fn a_from_oldest_reader_on_an_empty_join_sends_no_update() {
	let (mut relay, mut first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	stream.writer.varint(ietf::SubscribeOk::ID).await.unwrap();
	stream
		.writer
		.encode(&ietf::SubscribeOk {
			track_alias: 7,
			largest: None,
			properties: Default::default(),
		})
		.await
		.unwrap();
	settle().await;

	first
		.update(track::Subscription::default().with_start(Some(0)))
		.unwrap();
	quiet(&mut stream).await;
	relay.serving.abort();
}

/// An identified fill keeps ownership until its head is handed off. A fill with no
/// header can instead be superseded, since a reset may have discarded that header.
#[kio::test]
async fn only_an_identified_fill_holds_back_a_widening() {
	let (mut relay, mut first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, false, 5).await;
	let fill = relay
		.probe
		.state
		.lock()
		.subscribes
		.values()
		.next()
		.unwrap()
		.fill
		.clone();
	*fill.write().ok().unwrap() = Fill::Active;

	first.update(track::Subscription::default().with_range(6..)).unwrap();
	let (id, body) = read(&mut stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID);
	let msg = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();
	assert!(msg.filter.is_some(), "the narrowing went up");
	assert!(msg.fill.is_none());
	answer(&mut stream).await;

	first.update(track::Subscription::default()).unwrap();
	quiet(&mut stream).await;

	// No stream claimed the head after all. This request can be retired without
	// waiting for a failure signal that could never identify the request.
	*fill.write().ok().unwrap() = Fill::Serving(None);
	let (id, body) = read(&mut stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID);
	let msg = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();
	assert!(msg.fill.is_some(), "the widening superseded the unidentified fill");
	assert!(matches!(*fill.read(), Fill::Done), "the old request was retired");
	relay.serving.abort();
}

/// Widening to an open start must retain the objects already being streamed. Next
/// Object would snapshot a later edge and cut that stream before its tail arrives.
#[kio::test]
async fn widening_to_an_open_start_does_not_rejoin_at_the_next_object() {
	for end in [None, Some(7)] {
		let (mut relay, mut first) = relay().await;
		let (mut stream, _) = relay.accept().await;
		accept(&mut stream, false, 5).await;

		first.update(track::Subscription::default().with_range(6..)).unwrap();
		let _ = read(&mut stream).await;
		answer(&mut stream).await;

		// A live join, ending before group `end` when one is given.
		let wanted = track::Subscription::default().with_ranges([track::Range {
			start: track::Start::LATEST,
			end: end.map(|end| end - 1),
			..Default::default()
		}]);
		first.update(wanted).unwrap();
		let (id, body) = read(&mut stream).await;
		assert_eq!(id, ietf::SubscribeUpdate::ID);
		let msg = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();
		let expected = match end {
			None => ietf::Filter::Unfiltered,
			Some(end) => ietf::Filter::Absolute {
				start: ietf::Location { group: 0, object: 0 },
				end: Some(ietf::EndLocation {
					group: end - 1,
					object: None,
				}),
			},
		};
		assert_eq!(msg.filter, Some(expected));
		assert_eq!(msg.fill.unwrap().filter, Some(ietf::Filter::Relative(1)));
		relay.serving.abort();
	}
}

/// Delayed headers, including one already waiting for REQUEST_OK, belong to the
/// request they answer and cannot consume a later widening's fill.
#[kio::test]
async fn superseded_fill_headers_cannot_claim_the_new_request() {
	use crate::{coding::Encode, lite::test_transport::ScriptedSession};

	let header = |request_id| async move {
		let mut bytes = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut bytes, VERSION.into());
		encoder.varint(ietf::FetchHeader::TYPE).unwrap();
		ietf::FetchHeader { request_id }.encode(&mut encoder, VERSION).unwrap();
		let session = ScriptedSession::per_stream_eof(vec![bytes]);
		let (_, reader) = session.open_bi(Default::default()).await.unwrap();
		Reader::new(crate::transport::boxed::RecvStream::new(reader), VERSION)
	};

	let (mut relay, mut first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, false, 5).await;
	let subscription = *relay.probe.state.lock().subscribes.keys().next().unwrap();
	first.update(track::Subscription::default().with_range(6..)).unwrap();
	let _ = read(&mut stream).await;
	answer(&mut stream).await;
	first.update(track::Subscription::default().with_range(4..)).unwrap();
	let (id, body) = read(&mut stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID);
	let old = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();

	// The initial SUBSCRIBE's delayed header cannot consume this update's slot.
	let mut initial = header(subscription).await;
	assert!(matches!(
		relay.probe.clone().recv_fill(&mut initial).await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));

	// This update's header overtakes its REQUEST_OK and parks on the old slot.
	let mut early = header(old.request_id).await;
	let mut receiving = relay.probe.clone();
	let mut early = std::pin::pin!(receiving.recv_fill(&mut early));
	assert!(futures::poll!(early.as_mut()).is_pending());
	stream
		.writer
		.encode_message(&ietf::RequestOk {
			largest: Some(ietf::Location { group: 5, object: 0 }),
			active: None,
		})
		.await
		.unwrap();
	settle().await;

	first.update(track::Subscription::default()).unwrap();
	let (id, body) = read(&mut stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID);
	let newest = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();
	assert!(newest.fill.is_some());
	assert!(matches!(
		early.await,
		Err(Error::Stream(crate::StreamError::NotSupported))
	));

	// The same old header arriving after retirement has no mapping left, either.
	let mut late = header(old.request_id).await;
	assert!(matches!(
		relay.probe.clone().recv_fill(&mut late).await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	let fill = relay.probe.state.lock().subscribes[&subscription].fill.clone();
	assert!(matches!(*fill.read(), Fill::Requested));
	stream
		.writer
		.encode_message(&ietf::RequestOk {
			largest: Some(ietf::Location { group: 5, object: 0 }),
			active: None,
		})
		.await
		.unwrap();
	settle().await;
	let mut current = header(newest.request_id).await;
	relay.probe.clone().recv_fill(&mut current).await.unwrap();
	assert!(
		matches!(*fill.read(), Fill::Failed { key: 5 }),
		"only the current header claimed the slot, and it carried no head"
	);
	relay.serving.abort();
}

/// A widening update replaces a fill that failed to head its group, while that group's
/// mid-group tail can still be in flight. The tail stays headless both to a stream
/// already opening on the old fill and to one opening after either replacement.
#[kio::test]
async fn a_replaced_failed_fill_keeps_its_group_headless() {
	use crate::{coding::Encode, lite::test_transport::ScriptedSession};

	let header = |request_id| async move {
		let mut bytes = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut bytes, VERSION.into());
		encoder.varint(ietf::FetchHeader::TYPE).unwrap();
		ietf::FetchHeader { request_id }.encode(&mut encoder, VERSION).unwrap();
		let session = ScriptedSession::per_stream_eof(vec![bytes]);
		let (_, reader) = session.open_bi(Default::default()).await.unwrap();
		Reader::new(crate::transport::boxed::RecvStream::new(reader), VERSION)
	};

	let (mut relay, mut first) = relay().await;
	let (mut stream, _) = relay.accept().await;
	accept(&mut stream, false, 5).await;
	let subscription = *relay.probe.state.lock().subscribes.keys().next().unwrap();
	first.update(track::Subscription::default().with_range(6..)).unwrap();
	let _ = read(&mut stream).await;
	answer(&mut stream).await;

	// Each widening's fill answers with no objects, so it owes its Largest Group's head
	// for good, and the next widening replaces it.
	let mut failed = Vec::new();
	for (range, largest) in [(Some(4), 5), (Some(2), 6), (None, 6)] {
		let wanted = track::Subscription::default();
		first
			.update(match range {
				Some(start) => wanted.with_range(start..),
				None => wanted,
			})
			.unwrap();
		let (id, body) = read(&mut stream).await;
		assert_eq!(id, ietf::SubscribeUpdate::ID);
		let widening = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(VERSION), VERSION).unwrap();
		assert!(widening.fill.is_some());
		if range.is_none() {
			break;
		}
		stream
			.writer
			.encode_message(&ietf::RequestOk {
				largest: Some(ietf::Location {
					group: largest,
					object: 0,
				}),
				active: None,
			})
			.await
			.unwrap();
		settle().await;
		let mut empty = header(widening.request_id).await;
		relay.probe.clone().recv_fill(&mut empty).await.unwrap();
		let fill = relay.probe.state.lock().subscribes[&subscription].fill.clone();
		assert!(matches!(*fill.read(), Fill::Failed { key } if key == largest));
		failed.push((largest, fill));
	}

	for (key, fill) in &failed {
		assert!(
			fill.read().headless(*key),
			"a stream already opening on the old fill still finds group {key} headless"
		);
	}
	assert_eq!(
		relay.probe.state.lock().subscribes[&subscription].headless_through,
		Some(6),
		"a stream opening after either replacement does too: group 5 is below the watermark"
	);
	relay.serving.abort();
}

const DRAFTS: [Version; 4] = [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23];

/// The next SUBSCRIBE, or `None` once nothing but FETCHes went up. Every other stream is kept
/// in `held`, open and unanswered.
async fn next_subscribe(
	relay: &Relay,
	version: Version,
	held: &mut Vec<PeerStream>,
) -> Option<(PeerStream, ietf::Filter)> {
	loop {
		let mut peer = crate::driver::Transport::new(relay.peer.clone());
		let accept = Stream::accept(&mut peer, version);
		let mut stream = kio::clock::timeout(Duration::from_secs(1), accept).await.ok()?.unwrap();
		let (id, body) = read(&mut stream).await;
		if id == ietf::Subscribe::ID {
			let msg = ietf::Subscribe::decode_msg(&mut body.decoder(version), version).unwrap();
			return Some((stream, msg.filter));
		}
		assert_eq!(id, ietf::Fetch::ID, "{version}");
		held.push(stream);
	}
}

/// Refuse the REQUEST_UPDATE the relay sends, as a publisher that cannot change a range does:
/// with a REQUEST_ERROR when `answered`, then the PUBLISH_DONE that ends the subscription.
async fn refuse_update(stream: &mut PeerStream, version: Version, answered: bool) {
	let (id, body) = read(stream).await;
	assert_eq!(id, ietf::SubscribeUpdate::ID, "{version}");
	let msg = ietf::SubscribeUpdate::decode_msg(&mut body.decoder(version), version).unwrap();
	assert!(msg.filter.is_some(), "{version}: the update changes the range");
	if answered {
		stream.writer.varint(ietf::RequestError::ID).await.unwrap();
		let refusal = ietf::RequestError {
			error_code: request::NOT_SUPPORTED,
			reason_phrase: "refused".into(),
			retry_interval: 0,
		};
		stream.writer.encode(&refusal).await.unwrap();
	}
	stream.writer.varint(ietf::PublishDone::ID).await.unwrap();
	let done = ietf::PublishDone {
		status_code: ietf::PublishDoneStatus::UpdateFailed.code(),
		stream_count: 0,
		reason_phrase: "update failed".into(),
	};
	stream.writer.encode(&done).await.unwrap();
}

/// The groups `reader` gets, up to `last`.
async fn receive_through(reader: &mut track::Subscriber, last: u64) {
	loop {
		let group = kio::clock::timeout(Duration::from_secs(1), reader.recv_group())
			.await
			.expect("the reader stalled")
			.expect("the copy failed")
			.expect("the track ended");
		if group.start == last {
			return;
		}
	}
}

/// A publisher that refuses a wider range ends the subscription, not the track: the readers
/// already on the copy keep it, and one SUBSCRIBE asks for all they want.
#[kio::test]
async fn a_refused_widening_subscribes_again() {
	for version in DRAFTS {
		for answered in [true, false] {
			let mut held = Vec::new();
			let (mut relay, first) = relay_on(version).await;
			let (mut stream, _) = next_subscribe(&relay, version, &mut held).await.unwrap();
			accept(&mut stream, false, 5).await;
			let mut live = first.await.unwrap();
			relay.land(6, false);
			receive_through(&mut live, 6).await;

			let all = track::Subscription::default().with_ranges([track::Range::ALL]);
			let mut oldest = relay.track.subscribe(all).await.unwrap();
			refuse_update(&mut stream, version, answered).await;

			let (mut again, filter) = next_subscribe(&relay, version, &mut held).await.expect("no SUBSCRIBE");
			assert_eq!(filter, ietf::Filter::Unfiltered, "{version}");
			accept(&mut again, false, 6).await;
			relay.land(7, false);
			receive_through(&mut live, 7).await;
			receive_through(&mut oldest, 7).await;

			// The new subscription covers whatever a reader widens to.
			live.update(track::Subscription::default().with_range(3..)).unwrap();
			quiet(&mut again).await;
			assert!(next_subscribe(&relay, version, &mut held).await.is_none(), "{version}");
			relay.serving.abort();
		}
	}
}

/// Once a publisher refused a range update, a wider range takes one new SUBSCRIBE and never
/// another update, and a narrower one takes nothing.
#[kio::test]
async fn a_peer_refusing_range_updates_is_sent_no_more() {
	let start = |group| ietf::Filter::Absolute {
		start: ietf::Location { group, object: 0 },
		end: None,
	};
	for version in DRAFTS {
		let mut held = Vec::new();
		let (relay, first) = relay_on(version).await;
		let (mut stream, _) = next_subscribe(&relay, version, &mut held).await.unwrap();
		accept(&mut stream, false, 5).await;
		let mut reader = first.await.unwrap();

		reader.update(track::Subscription::default().with_range(4..)).unwrap();
		refuse_update(&mut stream, version, true).await;
		let (mut stream, filter) = next_subscribe(&relay, version, &mut held).await.expect("no SUBSCRIBE");
		assert_eq!(filter, start(4), "{version}");
		accept(&mut stream, false, 5).await;

		reader.update(track::Subscription::default().with_range(5..)).unwrap();
		quiet(&mut stream).await;

		reader.update(track::Subscription::default().with_range(3..)).unwrap();
		let (mut again, filter) = next_subscribe(&relay, version, &mut held).await.expect("no SUBSCRIBE");
		assert_eq!(filter, start(3), "{version}");
		assert!(
			!matches!(stream.reader.varint_maybe().await, Ok(Some(_))),
			"{version}: the replaced subscription is cancelled, not updated"
		);
		accept(&mut again, false, 5).await;

		quiet(&mut again).await;
		assert!(next_subscribe(&relay, version, &mut held).await.is_none(), "{version}");
		relay.serving.abort();
	}
}

/// A live join beside older history is asked for whole of a peer that refuses range updates:
/// joining live first would take a second SUBSCRIBE as soon as the first is answered.
#[kio::test]
async fn a_peer_refusing_range_updates_is_asked_for_history_at_once() {
	for version in DRAFTS {
		let mut held = Vec::new();
		let (relay, mut first) = relay_on(version).await;
		relay.probe.state.lock().refuses_ranges = true;
		let live = track::Range {
			start: track::Start::LATEST,
			..Default::default()
		};
		let history = track::Range::from(track::Start::Time(1));
		first
			.update(track::Subscription::default().with_ranges([live, history]))
			.unwrap();
		let (mut stream, filter) = next_subscribe(&relay, version, &mut held).await.unwrap();
		assert_eq!(filter, ietf::Filter::Unfiltered, "{version}");
		accept(&mut stream, false, 5).await;
		quiet(&mut stream).await;
		assert!(next_subscribe(&relay, version, &mut held).await.is_none(), "{version}");
		relay.serving.abort();
	}
}
