use super::*;
use crate::{
	coding::{Encode as _, Encoder},
	lite::test_transport::ScriptedSession,
	model::ProduceTest,
	util::{TaskSet, Tasks},
};
use futures::FutureExt;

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

fn subscribe_ok(version: Version, largest: Option<ietf::Location>) -> Vec<u8> {
	message_bytes(
		ietf::SubscribeOk::ID,
		&ietf::SubscribeOk {
			track_alias: 7,
			largest,
			properties: Default::default(),
		},
		version,
	)
}

fn fetch_ok(version: Version) -> Vec<u8> {
	message_bytes(
		ietf::FetchOk::id(version),
		&ietf::FetchOk {
			end_of_track: false,
			end_location: ietf::Location { group: 4, object: 2 },
			largest: None,
			properties: Default::default(),
		},
		version,
	)
}

fn fetch_error(version: Version) -> Vec<u8> {
	message_bytes(
		ietf::RequestError::ID,
		&ietf::RequestError {
			error_code: request::NOT_SUPPORTED,
			reason_phrase: "refused".into(),
			retry_interval: 0,
		},
		version,
	)
}

/// A subscription carries the session credential on its SUBSCRIBE, and once the credential
/// changes, REQUEST_UPDATE carries the new one: a previous-release acceptor renews only
/// the request a token arrives on.
#[kio::test]
async fn a_subscription_renews_with_the_session_credential() {
	let token = |value: &[u8]| crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: value.to_vec(),
	};
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let subscribe_ok = message_bytes(
			ietf::SubscribeOk::ID,
			&ietf::SubscribeOk {
				track_alias: 7,
				largest: None,
				properties: Default::default(),
			},
			version,
		);
		let session = crate::lite::test_transport::ScriptedSession::new(subscribe_ok);
		let (tasks, _task_set) = crate::util::TaskSet::new();
		let credential = crate::auth::Link::ietf();
		credential.carry(Some(token(b"first")), false);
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
		)
		.with_auth(credential.clone());
		let producer = crate::broadcast::Info::default().produce();
		let mut dynamic = producer.requests();
		let track = producer.consume().track("video").unwrap();
		let _first = track.subscribe(None);
		let request = dynamic.requested_track().await.expect("no track requested");
		let _serving = kio::clock::sim::spawn(async move {
			let _producer = producer;
			subscriber
				.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
				.await;
		});
		settle().await;

		credential.carry(Some(token(b"second")), false);
		settle().await;

		let messages = decode_messages(&session.log, version);
		let types: Vec<u64> = messages.iter().map(|(id, _)| *id).collect();
		assert_eq!(types, [ietf::Subscribe::ID, ietf::SubscribeUpdate::ID], "{version}");
		let carried = |token: Option<RequestToken>| token.map(|token| token.0.value);
		let subscribe =
			ietf::Subscribe::decode_msg(&mut Decoder::new(&messages[0].1, version.into()), version).unwrap();
		assert_eq!(
			carried(subscribe.authorization_token),
			Some(b"first".to_vec()),
			"{version}"
		);
		let update =
			ietf::SubscribeUpdate::decode_msg(&mut Decoder::new(&messages[1].1, version.into()), version).unwrap();
		assert_eq!(
			carried(update.authorization_token),
			Some(b"second".to_vec()),
			"{version}"
		);
		assert_eq!(
			(update.subscriber_priority, update.filter.is_some()),
			(None, false),
			"{version}"
		);
	}
}

fn decode_messages(log: &crate::lite::test_transport::Log, version: Version) -> Vec<(u64, bytes::Bytes)> {
	use crate::coding::Decode;

	let writes = log.writes.lock().unwrap().clone();
	let mut buf = Decoder::new(&writes, version.into());
	let mut messages = Vec::new();
	while !buf.is_empty() {
		let Ok(type_id) = buf.varint() else {
			break;
		};
		let Ok(body) = ietf::Body::decode(&mut buf, version) else {
			break;
		};
		messages.push((type_id, body.0));
	}
	messages
}

struct JoinRun {
	subscriber: Subscriber,
	session: ScriptedSession,
	_hold: (
		crate::broadcast::Producer,
		track::Consumer,
		kio::Pending<track::Subscribing>,
	),
	_tasks: (Tasks, TaskSet),
	serving: kio::clock::sim::JoinHandle<()>,
}

impl JoinRun {
	async fn start(version: Version, start: Option<u64>, ok: Vec<u8>, fetch: Vec<u8>) -> Self {
		Self::start_with_control(version, start, [ok, fetch], Control::new(false)).await
	}

	async fn start_with_control(version: Version, start: Option<u64>, scripts: [Vec<u8>; 2], control: Control) -> Self {
		Self::subscribe(version, start, ScriptedSession::per_stream(Vec::from(scripts)), control).await
	}

	async fn subscribe(version: Version, start: Option<u64>, session: ScriptedSession, control: Control) -> Self {
		let subscription = start.map(|start| track::Subscription::default().with_start(start));
		Self::subscribe_to(version, subscription, session, control).await
	}

	/// Serve the SUBSCRIBE a reader of `subscription` asks for, or demand alone for `None`.
	async fn subscribe_to(
		version: Version,
		subscription: Option<track::Subscription>,
		session: ScriptedSession,
		control: Control,
	) -> Self {
		let (tasks, _task_set) = crate::util::TaskSet::new();
		let subscriber = Subscriber::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			control,
			crate::NodeId::TEST_PEER,
			peer::PeerSetup::declared(peer::Peer::default()),
			crate::Hop::new(1).unwrap(),
			None,
			version,
			tasks.clone(),
			Default::default(),
		);

		let producer = crate::broadcast::Info::default().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let track = consumer.track("video").unwrap();
		let subscription = track.subscribe(subscription);
		let request = dynamic.requested_track().await.expect("no track requested");

		let mut serving_subscriber = subscriber.clone();
		let serving = kio::clock::sim::spawn(async move {
			serving_subscriber
				.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
				.await;
		});

		settle().await;

		Self {
			subscriber,
			session,
			_hold: (producer, track, subscription),
			_tasks: (tasks, _task_set),
			serving,
		}
	}

	fn fill_outstanding(&self) -> bool {
		let state = self.subscriber.state.lock();
		let track = state
			.subscribes
			.values()
			.next()
			.expect("the subscription is registered");
		track.fill.read().outstanding()
	}

	fn fill_headless(&self, key: u64) -> bool {
		let state = self.subscriber.state.lock();
		let track = state
			.subscribes
			.values()
			.next()
			.expect("the subscription is registered");
		track.fill.read().headless(key)
	}
}

impl Drop for JoinRun {
	fn drop(&mut self) {
		self.serving.abort();
	}
}

fn pending_join(session: Transport, version: Version) -> (Subscriber, track::Producer, TaskSet) {
	let (tasks, task_set) = TaskSet::new();
	let subscriber = Subscriber::new(
		crate::clock::sim(),
		session,
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	);
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::timed(),
	);
	subscriber.state.lock().subscribes.insert(
		RequestId(99),
		TrackState::new(
			track.clone(),
			Path::from_static("broadcast"),
			kio::Producer::new(Fill::Requested),
		),
	);
	(subscriber, track, task_set)
}

/// The parent keeps its child FETCH cancellation moving while its own FIN awaits ACK.
async fn revoked_child_fetch(accepted: bool) {
	for version in [Version::Draft22, Version::Draft23] {
		let session = ScriptedSession::per_stream(vec![
			subscribe_ok(version, None),
			if accepted { fetch_ok(version) } else { Vec::new() },
		])
		.with_unacked_fin();
		let log = session.log.clone();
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
		let auth = subscriber.auth.clone();
		let broadcast = crate::broadcast::Info::default().produce();
		let mut dynamic = broadcast.requests();
		let consumer = broadcast.consume();
		let track = consumer.track("video").unwrap();
		let mut subscribing = Box::pin(track.subscribe(None));
		let request = dynamic.requested_track().await.unwrap();
		let mut serving = Box::pin(subscriber.run_subscribe(Path::from_static("broadcast"), dynamic, None, request));
		assert!(futures::poll!(serving.as_mut()).is_pending());
		let received = (&mut subscribing).now_or_never().expect("SUBSCRIBE_OK").unwrap();
		let mut fetch = Box::pin(track.fetch_group(4, None));
		assert!(futures::poll!(fetch.as_mut()).is_pending());
		assert!(futures::poll!(serving.as_mut()).is_pending());
		let requests = decode_messages(&log, version)
			.iter()
			.filter(|(id, _)| *id == ietf::Fetch::ID)
			.count();
		assert!(requests > 0, "cache-miss FETCH was sent");
		// A group is accepted only once its first object arrives, so FETCH_OK alone
		// leaves the fetch waiting on the stream.
		assert!(futures::poll!(fetch.as_mut()).is_pending());
		auth.handle().authorize(&crate::auth::Grant::default());
		assert!(
			futures::poll!(serving.as_mut()).is_pending(),
			"FIN stays unacknowledged"
		);
		assert!(matches!(
			futures::poll!(fetch.as_mut()),
			Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)))
		));
		let stops = log.stops().len();
		// One stop belongs to SUBSCRIBE, another to the cache-miss FETCH.
		assert!(stops >= 2, "{version}: only {stops} streams cancelled before ACK");
		drop(received);
	}
}

#[kio::test]
async fn revocation_cancels_a_group_fetch_before_the_subscribe_fin_is_acked() {
	revoked_child_fetch(false).await;
}

#[kio::test]
async fn revocation_cancels_an_answered_fetch_before_the_subscribe_fin_is_acked() {
	revoked_child_fetch(true).await;
}

/// A SUBSCRIBE_OK reusing a live alias for the same track refuses its subscription at
/// once, even while the peer never acknowledges the cancellation's FIN.
#[kio::test]
async fn an_unbound_alias_refuses_before_the_fin_is_acked() {
	let version = Version::Draft22;
	let session = ScriptedSession::per_stream(vec![subscribe_ok(version, None)]).with_unacked_fin();
	let log = session.log.clone();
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
	// Another subscription to the same track already holds alias 7.
	subscriber.state.lock().subscribes.insert(
		RequestId(99),
		TrackState::new(
			track::Producer::new(
				std::sync::Arc::new(crate::broadcast::Info::default()),
				"video",
				track::Info::timed(),
			),
			Path::from_static("broadcast"),
			kio::Producer::new(Fill::Done),
		),
	);
	subscriber.register_alias(RequestId(99), 7).unwrap();
	let state = subscriber.state.clone();

	let broadcast = crate::broadcast::Info::default().produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let track = consumer.track("video").unwrap();
	let mut subscribing = Box::pin(track.subscribe(None));
	let request = dynamic.requested_track().await.unwrap();
	let mut serving = Box::pin(subscriber.run_subscribe(Path::from_static("broadcast"), dynamic, None, request));
	for _ in 0..50 {
		let _ = futures::poll!(serving.as_mut());
		settle().await;
	}
	assert!(
		futures::poll!(serving.as_mut()).is_pending(),
		"the cancellation waits on the peer's acknowledgement"
	);
	let keys: Vec<_> = state.lock().subscribes.keys().copied().collect();
	assert_eq!(keys, vec![RequestId(99)], "the refused subscription is removed at once");
	if let Ok(mut received) = (&mut subscribing).now_or_never().expect("the reader is answered") {
		assert!(received.recv_group().now_or_never().expect("ended").is_err());
	}
	assert!(!log.stops().is_empty(), "the request is cancelled");
	assert!(session.log.closes().is_empty(), "the session stays up");
}

/// From draft 18 the joining FETCH's request stays open after FETCH_OK. Its failure while
/// the head is still being written settles the fill, so a mid-group tail is not parked
/// on a head that may never finish.
#[kio::test]
async fn a_request_failing_mid_head_settles_the_fill() {
	let version = Version::Draft18;
	let session = ScriptedSession::per_stream_reset(vec![fetch_ok(version)]);
	let (subscriber, track, _tasks) = pending_join(crate::driver::Transport::new(session.clone()), version);
	let fill = subscriber.state.lock().subscribes[&RequestId(99)].fill.clone();
	// A fetch stream is writing the head.
	if let Ok(mut state) = fill.write() {
		*state = Fill::Active;
	}
	let mut joining = subscriber.start_joining_fetch(RequestId(99), &track).unwrap();
	assert!(
		kio::wait(|waiter| joining.poll(waiter)).await.is_err(),
		"{version}: the reset request fails"
	);
	assert!(matches!(*fill.read(), Fill::Done), "{version}: the head is released");
}

#[kio::test]
async fn invalid_joining_open_is_refused() {
	let version = Version::Draft18;
	for retired in [false, true] {
		let session = ScriptedSession::new(Vec::new()).without_credit();
		let log = session.log.clone();
		let (mut subscriber, track, _tasks) = pending_join(crate::driver::Transport::new(session.clone()), version);
		let route = kio::Producer::new(());
		subscriber.validity = crate::model::broadcast::RequestValidity::token(Some(route.consume()));
		let mut joining = subscriber.start_joining_fetch(RequestId(99), &track).unwrap();
		assert!(joining.poll(&kio::Waiter::noop()).is_pending());
		if retired {
			drop(route);
		} else {
			// Grant loss is enforced by the owning subscription's existing gate.
			let _ = track.clone().abort(Error::Stream(crate::StreamError::Unauthorized));
		}
		assert!(
			joining.poll(&kio::Waiter::noop()).is_ready(),
			"{version}: invalid joining open stayed alive"
		);
		assert_eq!(subscriber.control.next_request_id(), RequestId(1));
		assert_eq!(log.bi_opens(), 0);
	}
}

#[kio::test]
async fn a_joining_fetch_waits_for_stream_credit() {
	let version = Version::Draft18;
	let session = ScriptedSession::new(Vec::new()).without_credit();
	let (subscriber, track, _tasks) = pending_join(crate::driver::Transport::new(session.clone()), version);
	let mut joining = subscriber.start_joining_fetch(RequestId(99), &track).unwrap();
	assert!(
		joining.poll(&kio::Waiter::noop()).is_pending(),
		"{version}: a subscription owns its joining FETCH"
	);
	assert_eq!(session.log.bi_opens(), 0);
	session.grant_credit();
	assert!(joining.poll(&kio::Waiter::noop()).is_pending());
	assert_eq!(session.log.bi_opens(), 1, "{version}: credit releases the FETCH");
}

/// A committed joining FETCH the peer's send window holds back part-way is reset once
/// its subscription lets go, rather than waiting for credit to finish the header.
#[kio::test]
async fn a_joining_fetch_stalled_on_credit_resets_when_cancelled() {
	let version = Version::Draft18;
	let session = ScriptedSession::new(Vec::new()).with_send_window(1);
	let log = session.log.clone();
	let (subscriber, track, mut tasks) = pending_join(crate::driver::Transport::new(session.clone()), version);
	let mut joining = subscriber.start_joining_fetch(RequestId(99), &track).unwrap();
	assert!(joining.poll(&kio::Waiter::noop()).is_pending());
	assert_eq!(log.writes.lock().unwrap().len(), 1, "{version}: stalled mid-message");

	// The session's tasks now own the request.
	drop(joining);
	let _ = tasks.poll(&kio::Waiter::noop());
	assert_eq!(log.resets(), vec![crate::ietf::error::CANCELLED], "{version}");
	assert!(
		!log.trail()
			.iter()
			.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish)),
		"{version}: finished a truncated request"
	);
}

/// Abandoning a blocked open leaves the next sequential ID available to unrelated work.
#[kio::test]
async fn cancelling_a_joining_fetch_open_spends_no_id() {
	let version = Version::Draft18;
	let gate = kio::Producer::new(false);
	let session = ScriptedSession::gated_open(Vec::new(), gate.consume());
	let log = session.log.clone();
	let (subscriber, track, mut tasks) = pending_join(crate::driver::Transport::new(session.clone()), version);
	let mut joining = subscriber.start_joining_fetch(RequestId(99), &track).unwrap();
	assert!(joining.poll(&kio::Waiter::noop()).is_pending());
	drop(joining);
	*gate.write().ok().expect("gate is open") = true;
	let _ = tasks.poll(&kio::Waiter::noop());
	assert_eq!(subscriber.control.next_request_id(), RequestId(1));
	assert_eq!(log.bi_opens(), 0, "{version}: the abandoned open is gone");
}

/// Every draft-18 live join is Largest Object on the SUBSCRIBE and a relative
/// joining FETCH at offset 0 that names the subscribe's request id.
#[kio::test]
async fn a_live_join_is_spelled_as_largest_object_plus_relative_fetch() {
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let version = Version::Draft18;
	let run = JoinRun::start(version, None, subscribe_ok(version, largest), fetch_ok(version)).await;

	let messages = decode_messages(&run.session.log, version);
	let subscribe = messages
		.iter()
		.find(|(id, _)| *id == ietf::Subscribe::ID)
		.expect("SUBSCRIBE");
	let body = &subscribe.1;
	let msg = crate::coding::decode_from(&mut &body[..], version, ietf::Subscribe::decode_msg).unwrap();
	assert_eq!(msg.filter, Filter::NextObject, "{version}");
	assert!(msg.fill.is_none(), "{version}");

	let fetch = messages.iter().find(|(id, _)| *id == ietf::Fetch::ID).expect("FETCH");
	let body = &fetch.1;
	let msg = crate::coding::decode_from(&mut &body[..], version, ietf::Fetch::decode_msg).unwrap();
	assert_eq!(
		msg.fetch_type,
		FetchType::RelativeJoining {
			subscriber_request_id: RequestId(1),
			group_offset: 0,
		},
		"{version}"
	);
}

/// A known start stays absolute even below or past Largest, so it needs no live head fetch.
#[kio::test]
async fn an_absolute_start_never_becomes_a_largest_group_join() {
	let largest = Some(ietf::Location { group: 9, object: 0 });
	let version = Version::Draft18;
	for start in [7, 9, 11] {
		let run = JoinRun::start(version, Some(start), subscribe_ok(version, largest), fetch_ok(version)).await;

		let messages = decode_messages(&run.session.log, version);
		let subscribe = messages
			.iter()
			.find(|(id, _)| *id == ietf::Subscribe::ID)
			.expect("SUBSCRIBE");
		let body = &subscribe.1;
		let msg = crate::coding::decode_from(&mut &body[..], version, ietf::Subscribe::decode_msg).unwrap();
		assert_eq!(
			msg.filter,
			Filter::Absolute {
				start: ietf::Location {
					group: start,
					object: 0,
				},
				end: None,
			},
			"{version} from {start}"
		);
		assert!(msg.fill.is_none(), "{version} from {start}");
		assert!(
			!messages.iter().any(|(id, _)| *id == ietf::Fetch::ID),
			"{version} from {start}: an absolute stream includes its head"
		);
	}
}

/// A start of group 0 joins live with no filter on every draft and sends no joining
/// FETCH: the whole latest group arrives on the subscription, and the copy's fills fetch
/// the groups below it once a reader misses them.
#[kio::test]
async fn a_zero_start_joins_unfiltered_without_a_joining_fetch() {
	let largest = Some(ietf::Location { group: 9, object: 0 });
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let run = JoinRun::start(version, Some(0), subscribe_ok(version, largest), fetch_ok(version)).await;

		let messages = decode_messages(&run.session.log, version);
		let subscribe = messages
			.iter()
			.find(|(id, _)| *id == ietf::Subscribe::ID)
			.expect("SUBSCRIBE");
		let msg = crate::coding::decode_from(&mut &subscribe.1[..], version, ietf::Subscribe::decode_msg).unwrap();
		assert_eq!(msg.filter, Filter::Unfiltered, "{version}");
		assert!(msg.fill.is_none(), "{version}");
		assert!(
			!messages.iter().any(|(id, _)| *id == ietf::Fetch::ID),
			"{version}: no head to join"
		);
		assert!(!run.fill_outstanding(), "{version}");
	}
}

/// A reader from the oldest group joins as one from time 0 does: a filterless SUBSCRIBE,
/// then once the copy is current one range FETCH for the groups below Largest, so a
/// publisher that answers it delivers the backlog it holds rather than only the live group.
#[kio::test]
async fn an_oldest_reader_fetches_the_groups_below_largest() {
	let version = Version::Draft22;
	let largest = Some(ietf::Location { group: 9, object: 0 });
	for start in [track::Start::Time(0), track::Start::Oldest] {
		let subscription = track::Subscription::default().with_ranges([track::Range::from(start)]);
		let session = ScriptedSession::per_stream(vec![
			subscribe_ok(version, largest),
			super::stitch_tests::tail_stream(10, 0, &[b"live"]),
			fetch_ok(version),
		]);
		let run = JoinRun::subscribe_to(
			version,
			Some(subscription.clone()),
			session.clone(),
			Control::new(false),
		)
		.await;
		let mut reader = run._hold.1.subscribe(subscription).await.unwrap();

		// A group past Largest makes the copy current, which is when its readers judge
		// what they miss below it.
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let mut live = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
		let mut ingesting = run.subscriber.clone();
		let ingest = ingesting.recv_group(&mut live);
		futures::select_biased! {
			_ = reader.recv_group().fuse() => {},
			_ = ingest.fuse() => {},
			_ = settle().fuse() => {},
		}
		settle().await;

		let messages = decode_messages(&run.session.log, version);
		let subscribe = messages
			.iter()
			.find(|(id, _)| *id == ietf::Subscribe::ID)
			.expect("SUBSCRIBE");
		let msg = crate::coding::decode_from(&mut &subscribe.1[..], version, ietf::Subscribe::decode_msg).unwrap();
		assert_eq!(msg.filter, Filter::Unfiltered, "{start:?}");
		let fetch = messages
			.iter()
			.find(|(id, _)| *id == ietf::Fetch::ID)
			.unwrap_or_else(|| panic!("{start:?}: no FETCH for the backlog"));
		let msg = crate::coding::decode_from(&mut &fetch.1[..], version, ietf::Fetch::decode_msg).unwrap();
		let FetchType::Filtered { filter, .. } = msg.fetch_type else {
			panic!("{start:?}: a standalone FETCH, got {:?}", msg.fetch_type);
		};
		assert_eq!(
			filter,
			Filter::Absolute {
				start: ietf::Location { group: 0, object: 0 },
				end: Some(ietf::EndLocation { group: 8, object: None }),
			},
			"{start:?}: every group below Largest"
		);
	}
}

/// A group-0 start fetches only the groups below Largest, so when the publisher is
/// already partway through the Largest group, that group's mid-group stream is a cut
/// message. It is marked headless, so the stream is dropped and readers skip the group
/// (`a_headless_tail_after_its_fill_was_replaced_is_dropped`), rather than reading its
/// tail as a whole group. Largest's object is inclusive, so a Largest at object 0 marks
/// the group too.
#[kio::test]
async fn a_zero_start_drops_the_largest_groups_cut_tail() {
	for (object, headless) in [(2, Some(4)), (0, Some(4))] {
		let largest = Some(ietf::Location { group: 4, object });
		for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			let run = JoinRun::start(version, Some(0), subscribe_ok(version, largest), fetch_ok(version)).await;
			let state = run.subscriber.state.lock();
			let held = state
				.subscribes
				.values()
				.next()
				.expect("the subscription is registered");
			assert_eq!(held.headless_through, headless, "{version}: Largest object {object}");
		}
	}
}

/// A Largest at object 0 already sent that object, so the Largest group's stream starting
/// at object 1 without FIRST_OBJECT is a cut tail: it is refused and readers get the next
/// group instead.
#[kio::test]
async fn a_zero_start_drops_a_tail_cut_after_object_0() {
	let version = Version::Draft22;
	let largest = Some(ietf::Location { group: 4, object: 0 });
	let session = ScriptedSession::per_stream(vec![
		subscribe_ok(version, largest),
		super::stitch_tests::tail_stream(4, 1, &[b"tail-1"]),
		super::stitch_tests::tail_stream(5, 0, &[b"next-0"]),
	]);
	let run = JoinRun::subscribe(version, Some(0), session.clone(), Control::new(false)).await;
	let track = {
		let state = run.subscriber.state.lock();
		let held = state
			.subscribes
			.values()
			.next()
			.expect("the subscription is registered");
		held.producer.clone().expect("SUBSCRIBE_OK bound the track")
	};
	let mut consumer = track.subscribe(None);

	let mut streams = Vec::new();
	for _ in 0..2 {
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		streams.push(Reader::new(crate::transport::boxed::RecvStream::new(recv), version));
	}
	let [tail, next] = &mut streams[..] else { unreachable!() };
	// Accepted, the tail's stream would park unended, so it must be refused at once.
	let refused = run.subscriber.clone().recv_group(tail).now_or_never();
	assert!(
		matches!(refused, Some(Err(Error::Stream(crate::StreamError::NotSupported)))),
		"{refused:?}"
	);

	// The next group's stream never ends, so read it while it is still ingesting.
	let mut ingesting = run.subscriber.clone();
	let ingest = ingesting.recv_group(next);
	let group = futures::select_biased! {
		group = consumer.recv_group().fuse() => group.expect("track aborted").expect("track finished"),
		res = ingest.fuse() => panic!("the next group's stream ended: {res:?}"),
	};
	assert_eq!(group.start, 5, "the cut group was skipped");
}

/// A publisher that serves no FETCH refuses the joining FETCH. That costs the head of
/// the Largest group and nothing more, as a failed draft-22 fill does: the fill settles,
/// so a stream starting mid-group no longer waits on it, and the subscription keeps
/// delivering whole groups.
#[kio::test]
async fn a_refused_fetch_joins_at_the_next_whole_group() {
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let version = Version::Draft18;
	let mut run = JoinRun::start(version, None, subscribe_ok(version, largest), fetch_error(version)).await;
	let mut received = (&mut run._hold.2)
		.now_or_never()
		.expect("SUBSCRIBE_OK accepted the track")
		.unwrap();
	assert!(
		received.finished().now_or_never().is_none(),
		"{version}: the track is still live"
	);
	assert!(!run.fill_outstanding(), "{version}: no head is coming");
	assert!(run.fill_headless(4), "{version}: the Largest Group's tail is dropped");
	assert!(run.session.log.closes().is_empty(), "{version}: the session stays up");
}

/// A reader missing the head of the group the subscription joined waits for the
/// subscription's own fill, which is bringing that head. A cache-miss FETCH racing it
/// could cache the group first, refusing the tail that ends it for live readers. Only a
/// fill that settled without the head leaves the miss to a FETCH.
#[kio::test]
async fn a_miss_waits_for_the_subscriptions_own_fill() {
	let version = Version::Draft22;
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let run = JoinRun::start(version, None, subscribe_ok(version, largest), fetch_ok(version)).await;
	let fetches = || {
		decode_messages(&run.session.log, version)
			.iter()
			.filter(|(id, _)| *id == ietf::Fetch::ID)
			.count()
	};
	assert!(run.fill_outstanding(), "the subscription asked for a fill");

	let mut fetch = Box::pin(run._hold.1.fetch_group(4, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	settle().await;
	assert_eq!(fetches(), 0, "the miss waits for the subscription's fill");

	// The fill fails, so the head is the miss's to fetch after all.
	let fill = run
		.subscriber
		.state
		.lock()
		.subscribes
		.values()
		.next()
		.unwrap()
		.fill
		.clone();
	*fill.write().ok().unwrap() = Fill::Done;
	settle().await;
	assert_eq!(fetches(), 1, "a settled fill leaves the miss to a FETCH");
}

/// The head landing ends the wait, and the cache answers the miss: no FETCH duplicates
/// the group the fill wrote.
#[kio::test]
async fn a_miss_is_answered_by_the_head_its_fill_lands() {
	let version = Version::Draft22;
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let run = JoinRun::start(version, None, subscribe_ok(version, largest), fetch_ok(version)).await;
	let fetches = || {
		decode_messages(&run.session.log, version)
			.iter()
			.filter(|(id, _)| *id == ietf::Fetch::ID)
			.count()
	};

	let mut fetch = Box::pin(run._hold.1.fetch_group(4, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	settle().await;
	assert_eq!(fetches(), 0, "the miss waits for the subscription's fill");

	// The fill writes the head, as `run_fill` does.
	let (mut track, fill) = {
		let state = run.subscriber.state.lock();
		let held = state.subscribes.values().next().unwrap();
		(held.producer.clone().unwrap(), held.fill.clone())
	};
	let mut head = None;
	assert!(open_fill_group(&mut track, &mut head, 4).unwrap());
	let (key, next, producer) = head.unwrap();
	*fill.write().ok().unwrap() = Fill::Ready {
		key,
		next,
		producer: producer.into_inner(),
	};
	settle().await;
	assert_eq!(fetches(), 0, "the cache answers the miss");
	let Poll::Ready(Ok(group)) = futures::poll!(fetch.as_mut()) else {
		panic!("the miss must resolve from the cache");
	};
	assert_eq!(group.start, 4);
}

/// Only the joined group waits for the subscription's fill. A head that never arrives
/// leaves its fill outstanding for as long as the subscription lasts, which must not hold
/// back older groups it brings nothing for.
#[kio::test]
async fn a_miss_for_older_history_skips_the_fill_wait() {
	let version = Version::Draft22;
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let run = JoinRun::start(version, None, subscribe_ok(version, largest), fetch_ok(version)).await;
	let fetches = || {
		decode_messages(&run.session.log, version)
			.iter()
			.filter(|(id, _)| *id == ietf::Fetch::ID)
			.count()
	};
	assert!(run.fill_outstanding(), "the subscription asked for a fill");

	let mut fetch = Box::pin(run._hold.1.fetch_group(3, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	settle().await;
	assert_eq!(fetches(), 1, "group 3 is fetched without waiting for group 4's head");
}

/// A widening replaces the subscription's fill with its own, so a miss follows the new
/// one: until its answer names the group it heads, every miss waits for it.
#[kio::test]
async fn a_miss_follows_the_fill_a_widening_requested() {
	let version = Version::Draft22;
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let run = JoinRun::start(version, None, subscribe_ok(version, largest), fetch_ok(version)).await;
	let fetches = || {
		decode_messages(&run.session.log, version)
			.iter()
			.filter(|(id, _)| *id == ietf::Fetch::ID)
			.count()
	};

	// As the update arm does: cancel the old fill and request a new one in its place.
	{
		let mut state = run.subscriber.state.lock();
		let held = state.subscribes.values_mut().next().unwrap();
		held.fill.write().ok().unwrap().cancel();
		held.fill = kio::Producer::new(Fill::Requested);
	}

	let mut fetch = Box::pin(run._hold.1.fetch_group(3, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	settle().await;
	assert_eq!(fetches(), 0, "the miss waits for the widening's fill");

	let fill = run
		.subscriber
		.state
		.lock()
		.subscribes
		.values()
		.next()
		.unwrap()
		.fill
		.clone();
	*fill.write().ok().unwrap() = Fill::Done;
	settle().await;
	assert_eq!(fetches(), 1, "a settled fill leaves the miss to a FETCH");
}

/// The grace PUBLISH_DONE waits out for reordered data streams keeps driving cache
/// misses: one parked on the joined head FETCHes as soon as the fill settles, rather
/// than once the grace ends.
#[kio::test]
async fn a_miss_fetches_during_the_publish_done_grace() {
	let version = Version::Draft22;
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let session = ScriptedSession::new(subscribe_ok(version, largest)).with_read_wakes();
	let run = JoinRun::subscribe(version, None, session, Control::new(false)).await;
	let fetches = || {
		decode_messages(&run.session.log, version)
			.iter()
			.filter(|(id, _)| *id == ietf::Fetch::ID)
			.count()
	};
	let mut fetch = Box::pin(run._hold.1.fetch_group(4, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	settle().await;
	assert_eq!(fetches(), 0, "the miss waits for the subscription's fill");

	run.session.push(&message_bytes(
		ietf::PublishDone::ID,
		&ietf::PublishDone {
			status_code: ietf::PublishDoneStatus::TrackEnded.code(),
			stream_count: 0,
			reason_phrase: "done".into(),
		},
		version,
	));
	settle().await;
	assert!(
		!run.subscriber.state.lock().subscribes.is_empty(),
		"the grace is still running"
	);

	let fill = run
		.subscriber
		.state
		.lock()
		.subscribes
		.values()
		.next()
		.unwrap()
		.fill
		.clone();
	*fill.write().ok().unwrap() = Fill::Done;
	settle().await;
	assert!(
		!run.subscriber.state.lock().subscribes.is_empty(),
		"the grace is still running"
	);
	assert_eq!(
		fetches(),
		1,
		"a settled fill leaves the miss to a FETCH during the grace"
	);

	kio::clock::sleep(crate::ledger::GRACE * 2).await;
	assert!(
		run.subscriber.state.lock().subscribes.is_empty(),
		"PUBLISH_DONE ended the subscription"
	);
}

/// A malformed answer to the joining FETCH is not a refusal: the peer broke the
/// protocol, so the session closes.
#[kio::test]
async fn a_malformed_fetch_answer_closes_the_session() {
	let largest = Some(ietf::Location { group: 4, object: 1 });
	let version = Version::Draft18;
	// A SUBSCRIBE_OK where FETCH_OK or a refusal belongs.
	let run = JoinRun::start(
		version,
		None,
		subscribe_ok(version, largest),
		subscribe_ok(version, largest),
	)
	.await;
	assert!(
		!run.session.log.closes().is_empty(),
		"{version}: an unexpected answer closes the session"
	);
}

/// A joining FETCH is not one of the subscription's counted streams, so a clean
/// PUBLISH_DONE can settle while its head is still being written. The head is then the
/// whole group, as it is when it lands first, rather than cut short as on a leave.
#[kio::test]
async fn a_head_landing_after_a_clean_end_finishes_its_group() {
	let largest = Some(ietf::Location { group: 4, object: 0 });
	let version = Version::Draft18;
	let mut ok = subscribe_ok(version, largest);
	ok.extend(message_bytes(
		ietf::PublishDone::ID,
		&ietf::PublishDone {
			status_code: ietf::PublishDoneStatus::TrackEnded.code(),
			stream_count: 0,
			reason_phrase: "done".into(),
		},
		version,
	));
	let mut run = JoinRun::start(version, None, ok, fetch_ok(version)).await;
	let fetch_id = *run
		.subscriber
		.state
		.lock()
		.fetches
		.keys()
		.next()
		.expect("joining FETCH");

	// The head's first object arrives, but not its end.
	let mut objects = Vec::new();
	let w = &mut Encoder::new(&mut objects, version.into());
	w.varint(ietf::FetchHeader::TYPE).unwrap();
	ietf::FetchHeader { request_id: fetch_id }.encode(w, version).unwrap();
	ietf::FetchObject::Object {
		subgroup: ietf::FetchSubgroup::Zero,
		group: Some(4),
		object: Some(0),
		priority: Some(0),
		properties: None,
	}
	.encode(w, version)
	.unwrap();
	w.bytes(b"x").unwrap();
	let data = ScriptedSession::new(objects);
	let (_, recv) = data.clone().open_bi(Default::default()).await.unwrap();
	let mut reader = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
	let mut receiving = run.subscriber.clone();
	let mut fill = Box::pin(receiving.recv_fill(&mut reader));
	assert!(futures::poll!(fill.as_mut()).is_pending());

	let mut subscriber = (&mut run._hold.2).await.expect("subscribed");
	let mut group = subscriber.recv_group().await.unwrap().unwrap();
	assert_eq!(group.start, 4, "{version}");
	assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"x");

	// The grace runs out with the head still being written, ending the subscription.
	// The finished copy lingers for fills while the reader holds it.
	while !run.subscriber.state.lock().subscribes.is_empty() {
		kio::clock::sleep(Duration::from_millis(1)).await;
	}
	assert!(!run.serving.is_finished(), "{version}: the finished copy lingers");

	data.close(crate::lite::test_transport::Close::Fin);
	assert!(
		matches!(futures::poll!(fill.as_mut()), Poll::Ready(Ok(()))),
		"{version}"
	);
	let end = group.read_frame().await;
	assert!(matches!(end, Ok(None)), "{version}: the head was cut short: {end:?}");
}

/// A head nothing claimed when the publisher ends the subscription is the whole group only
/// on TRACK_ENDED. SUBSCRIPTION_ENDED leaves the group open upstream, so finishing the head
/// would pass a prefix off as the whole group: it is cancelled instead.
#[kio::test]
async fn an_unclaimed_head_finishes_only_when_the_track_ends() {
	let largest = Some(ietf::Location { group: 4, object: 0 });
	let version = Version::Draft18;
	for (status_code, whole) in [(ietf::PublishDoneStatus::TrackEnded.code(), true), (0x3, false)] {
		let mut ok = subscribe_ok(version, largest);
		ok.extend(message_bytes(
			ietf::PublishDone::ID,
			&ietf::PublishDone {
				status_code,
				stream_count: 0,
				reason_phrase: "done".into(),
			},
			version,
		));
		let mut run = JoinRun::start(version, None, ok, fetch_ok(version)).await;
		let fetch_id = *run
			.subscriber
			.state
			.lock()
			.fetches
			.keys()
			.next()
			.expect("joining FETCH");

		let mut objects = Vec::new();
		let w = &mut Encoder::new(&mut objects, version.into());
		w.varint(ietf::FetchHeader::TYPE).unwrap();
		ietf::FetchHeader { request_id: fetch_id }.encode(w, version).unwrap();
		ietf::FetchObject::Object {
			subgroup: ietf::FetchSubgroup::Zero,
			group: Some(4),
			object: Some(0),
			priority: Some(0),
			properties: None,
		}
		.encode(w, version)
		.unwrap();
		w.bytes(b"x").unwrap();
		let data = ScriptedSession::new(objects);
		data.close(crate::lite::test_transport::Close::Fin);
		let (_, recv) = data.clone().open_bi(Default::default()).await.unwrap();
		let mut reader = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);

		// The whole head lands before the grace runs out, and no tail ever claims it.
		run.subscriber.clone().recv_fill(&mut reader).await.expect("fill");
		assert!(
			matches!(
				*run.subscriber
					.state
					.lock()
					.subscribes
					.values()
					.next()
					.unwrap()
					.fill
					.read(),
				Fill::Ready { .. }
			),
			"{version}/{status_code}: the head waits for its tail"
		);

		let mut subscriber = (&mut run._hold.2).await.expect("subscribed");
		let mut group = subscriber.recv_group().await.unwrap().unwrap();
		assert_eq!(group.start, 4, "{version}/{status_code}");
		assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"x");

		while !run.subscriber.state.lock().subscribes.is_empty() {
			settle().await;
		}
		let end = group.read_frame().await;
		match whole {
			true => assert!(matches!(end, Ok(None)), "{version}: the head was cut short: {end:?}"),
			false => assert!(end.is_err(), "{version}: the head read as the whole group: {end:?}"),
		}
	}
}

/// SUBSCRIPTION_ENDED ends only our subscription, not the track, so the copy is released
/// for a later reader to subscribe afresh rather than lingering as if the track ended. Its
/// reader sees an error, not a clean end: the fresh copy's groups continue past this one's,
/// so an end here would be one the track runs past.
#[kio::test]
async fn a_subscription_ended_copy_does_not_linger() {
	let version = Version::Draft18;
	let mut ok = subscribe_ok(version, None);
	ok.extend(message_bytes(
		ietf::PublishDone::ID,
		&ietf::PublishDone {
			status_code: 0x3,
			stream_count: 0,
			reason_phrase: "done".into(),
		},
		version,
	));
	let mut run = JoinRun::start(version, None, ok, Vec::new()).await;
	let mut subscriber = (&mut run._hold.2).await.expect("subscribed");
	while !run.subscriber.state.lock().subscribes.is_empty() {
		settle().await;
	}
	settle().await;
	assert!(run.serving.is_finished(), "{version}: the copy is released");
	let end = subscriber.recv_group().await.map(|group| group.is_some());
	assert!(end.is_err(), "{version}: the copy ended cleanly: {end:?}");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FetchStage {
	Credit,
	CreditRetired,
	CreditGranted,
	Unanswered,
	Retired,
	Accepted,
	Receiving,
	Complete,
	/// Complete, then the publisher resets the request stream.
	CompleteReset,
}

/// Last-reader cancellation covers a FETCH waiting for credit, a pending answer, an accepted
/// group waiting for its stream, and a stream stalled after its first complete frame, while a
/// complete group stays cached through a request reset.
#[kio::test]
async fn an_abandoned_group_fetch_is_cancelled() {
	use FetchStage::*;
	for stage in [
		Credit,
		CreditRetired,
		CreditGranted,
		Unanswered,
		Retired,
		Accepted,
		Receiving,
		Complete,
		CompleteReset,
	] {
		abandon_group_fetch(Version::Draft18, stage).await;
	}
}

async fn abandon_group_fetch(version: Version, stage: FetchStage) {
	const GROUP: u64 = 4;
	let complete = matches!(stage, FetchStage::Complete | FetchStage::CompleteReset);
	let waiting = matches!(
		stage,
		FetchStage::Credit | FetchStage::CreditRetired | FetchStage::CreditGranted
	);
	let session = ScriptedSession::new(Vec::new());
	let session = if waiting { session.without_credit() } else { session };
	let (tasks, _task_set) = TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	);
	let route = kio::Producer::new(());
	subscriber.validity = crate::model::broadcast::RequestValidity::token(Some(route.consume()));
	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::default().with_timescale(None),
	);
	let dynamic = track.requests();
	let consumer = track.consume();
	let mut fetch = Box::pin(consumer.fetch_group(GROUP, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	let request = dynamic
		.requested_fill()
		.await
		.expect("group request")
		.expect("a live track");
	let outcome = request.joined();
	let mut run = Box::pin(subscriber.clone().run_group_fetch(
		Path::from_static("broadcast"),
		"video".into(),
		request,
		None,
	));
	assert!(futures::poll!(run.as_mut()).is_pending());
	if waiting {
		assert_eq!(session.log.bi_opens(), 0, "{version}: waits before opening");
		if stage == FetchStage::CreditGranted {
			session.grant_credit();
			assert!(futures::poll!(run.as_mut()).is_pending());
			assert_eq!(session.log.bi_opens(), 1, "{version}: credit releases the FETCH");
		}
		if stage == FetchStage::CreditRetired {
			drop(route);
		} else {
			drop(fetch);
		}
		assert!(
			futures::poll!(run.as_mut()).is_ready(),
			"{version}: releases owned work"
		);
		assert!(matches!(
			outcome.read().refused(GROUP).cloned(),
			Some(Error::Stream(crate::StreamError::Cancel) | Error::Stream(crate::StreamError::Unroutable))
		));
		return;
	}
	let slot = subscriber.state.lock().group_fetches[&RequestId(1)].clone();

	if matches!(stage, FetchStage::Unanswered | FetchStage::Retired) {
		if stage == FetchStage::Retired {
			drop(route);
		} else {
			drop(fetch);
		}
		assert!(
			futures::poll!(run.as_mut()).is_ready(),
			"{version:?}: unanswered FETCH stays alive"
		);
		assert!(matches!(
			outcome.read().refused(GROUP).cloned(),
			Some(Error::Stream(crate::StreamError::Cancel) | Error::Stream(crate::StreamError::Unroutable))
		));
	} else {
		session.push(&message_bytes(
			ietf::FetchOk::ID,
			&ietf::FetchOk {
				end_of_track: false,
				end_location: ietf::Location {
					group: GROUP,
					object: 0,
				},
				largest: None,
				properties: Default::default(),
			},
			version,
		));
		assert!(futures::poll!(run.as_mut()).is_pending());
		// No group is accepted until its first object arrives.
		let observed = if stage == FetchStage::Accepted {
			drop(fetch);
			assert!(
				futures::poll!(run.as_mut()).is_ready(),
				"{version:?}: answered FETCH stays alive"
			);
			None
		} else {
			let mut objects = Vec::new();
			ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group: Some(GROUP),
				object: Some(0),
				priority: Some(0),
				properties: None,
			}
			.encode(&mut crate::coding::Encoder::new(&mut objects, version.into()), version)
			.unwrap();
			crate::coding::Encoder::new(&mut objects, version.into())
				.varint(1u64)
				.unwrap();
			objects.push(b'x');
			let data = ScriptedSession::new(objects);
			let (_, recv) = data.clone().open_bi(Default::default()).await.unwrap();
			let mut reader = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
			let mut receiving = subscriber.clone();
			let mut fill = Box::pin(receiving.recv_group_fetch(&mut reader, slot.clone()));
			assert!(futures::poll!(fill.as_mut()).is_pending());
			let mut group = fetch.await.expect("accepted group");
			let observed = {
				let state = slot.read();
				let GroupFetch::Receiving(Some(handle)) = &*state else {
					panic!("receiving slot")
				};
				handle.clone()
			};
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"x");
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"the reader still wants the group"
			);
			drop(group);
			if complete {
				data.close(crate::lite::test_transport::Close::Fin);
				assert!(matches!(futures::poll!(fill.as_mut()), Poll::Ready(Ok(()))));
				if stage == FetchStage::CompleteReset {
					session.close(crate::lite::test_transport::Close::Reset);
				}
				assert!(futures::poll!(run.as_mut()).is_ready());
				assert!(observed.is_finished());
				assert!(!observed.is_aborted());
				let mut cached = consumer.fetch_group(GROUP, None).await.expect("complete group cached");
				assert_eq!(cached.read_frame().await.unwrap().unwrap().payload.as_ref(), b"x");
				assert!(cached.read_frame().await.unwrap().is_none());
			} else {
				assert!(
					futures::poll!(run.as_mut()).is_ready(),
					"{version:?}: partial FETCH stays alive"
				);
				assert!(matches!(
					futures::poll!(fill.as_mut()),
					Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
				));
			}
			Some(observed)
		};
		if !complete && let Some(observed) = observed {
			assert!(
				matches!(
					observed.poll_closed(&kio::Waiter::noop()),
					Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
				),
				"partial group must abort"
			);
		}
	}

	// A complete fetch finishes its request rather than resetting it, and stops reading
	// the publisher's side as a cancel while that is still open.
	if complete {
		let stops: &[u32] = match stage {
			FetchStage::CompleteReset => &[],
			_ => &[crate::ietf::error::CANCELLED],
		};
		assert_eq!(session.log.stops(), stops, "{stage:?}");
		assert!(session.log.resets().is_empty());
		return;
	}
	assert_eq!(session.log.stops(), [crate::ietf::error::CANCELLED]);
	assert_eq!(session.log.resets(), [crate::ietf::error::CANCELLED]);
}

/// A refused TRACK_STATUS still learns the track from the FETCH_OK of a fetch sent for it,
/// as many relays answer FETCH but not TRACK_STATUS, and the fetch reads its group.
/// Both requests carry the session credential.
#[kio::test]
async fn a_refused_track_status_learns_the_track_from_fetch_ok() {
	const GROUP: u64 = 4;
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let draft20 = Filter::is_draft20(version);
		let refused = message_bytes(
			ietf::RequestError::ID,
			&ietf::RequestError {
				error_code: 3,
				reason_phrase: "TRACK_STATUS is not supported".into(),
				retry_interval: 0,
			},
			version,
		);
		// Draft-23 answers with REQUEST_OK, its Largest Object ending the group.
		let whole = ietf::Location {
			group: GROUP,
			object: if draft20 { 1 } else { 0 },
		};
		let ok = message_bytes(
			ietf::FetchOk::id(version),
			&ietf::FetchOk {
				end_of_track: false,
				// The whole group, as each draft names it.
				end_location: whole,
				largest: (version == Version::Draft23).then_some(whole),
				properties: ietf::Properties {
					priority: Some(5),
					..Default::default()
				},
			},
			version,
		);
		// The fetch stream answering the FETCH, the request after the TRACK_STATUS.
		const FETCH_ID: RequestId = RequestId(3);
		let mut objects = Vec::new();
		crate::coding::Encoder::new(&mut objects, version.into())
			.varint(ietf::FetchHeader::TYPE)
			.unwrap();
		ietf::FetchHeader { request_id: FETCH_ID }
			.encode(&mut crate::coding::Encoder::new(&mut objects, version.into()), version)
			.unwrap();
		for (index, payload) in [b"a", b"b"].iter().enumerate() {
			let first = index == 0;
			ietf::FetchObject::Object {
				subgroup: ietf::FetchSubgroup::Zero,
				group: first.then_some(GROUP),
				object: first.then_some(0),
				priority: first.then_some(0),
				properties: None,
			}
			.encode(&mut crate::coding::Encoder::new(&mut objects, version.into()), version)
			.unwrap();
			crate::coding::Encoder::new(&mut objects, version.into())
				.varint(1u64)
				.unwrap();
			objects.extend_from_slice(&payload[..]);
		}
		if version == Version::Draft23 {
			ietf::FetchObject::EndOfGroup { track: false }
				.encode(&mut crate::coding::Encoder::new(&mut objects, version.into()), version)
				.unwrap();
		}

		// Each request carries the session credential, the fill FETCH included.
		let credential = crate::auth::Link::ietf();
		credential.carry(
			Some(crate::setup::Token {
				kind: crate::setup::Token::OUT_OF_BAND,
				value: b"credential".to_vec(),
			}),
			false,
		);
		let session = ScriptedSession::per_stream_eof(vec![refused, ok, objects]);
		let (tasks, _task_set) = crate::util::TaskSet::new();
		let subscriber = Subscriber::new(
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
		)
		.with_auth(credential.clone());

		let producer = crate::broadcast::Info::default().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let track = consumer.track("video").unwrap();
		let mut fetch = std::pin::pin!(track.fetch_group(GROUP, None));
		assert!(futures::poll!(fetch.as_mut()).is_pending());
		let request = dynamic.requested_track().await.expect("no track requested");
		let mut running = subscriber.clone();
		let _serving = kio::clock::sim::spawn(async move {
			running
				.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
				.await
		});
		settle().await;

		let messages = decode_messages(&session.log, version);
		let types: Vec<u64> = messages.iter().map(|(id, _)| *id).collect();
		assert_eq!(types, [ietf::TrackStatus::ID, ietf::Fetch::ID], "{version}");
		let sent = ietf::Fetch::decode_msg(&mut Decoder::new(&messages[1].1, version.into()), version).unwrap();
		assert_eq!(sent.request_id, FETCH_ID, "{version}");
		let carried = |token: Option<RequestToken>| token.map(|token| token.0.value);
		assert_eq!(
			carried(sent.authorization_token),
			Some(b"credential".to_vec()),
			"{version}"
		);
		let status = ietf::TrackStatus::decode_msg(&mut Decoder::new(&messages[0].1, version.into()), version).unwrap();
		assert_eq!(
			carried(status.authorization_token),
			Some(b"credential".to_vec()),
			"{version}"
		);

		// The fetch stream, as the peer would open it.
		let (_, recv) = session.clone().open_bi(Default::default()).await.unwrap();
		let mut stream = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
		subscriber
			.clone()
			.recv_fill(&mut stream)
			.await
			.unwrap_or_else(|err| panic!("{version}: {err:?}"));

		let mut group = fetch.await.unwrap_or_else(|err| panic!("{version}: {err:?}"));
		let mut payloads = Vec::new();
		while let Some(frame) = group.read_frame().await.expect("complete") {
			payloads.push(frame.payload.to_vec());
		}
		assert_eq!(payloads, [b"a".to_vec(), b"b".to_vec()], "{version}");
		let info = track.info().await.expect("the track was accepted");
		assert_eq!(info.priority, super::super::priority::from_wire(5), "{version}");
	}
}

/// A publisher that resets the request after FETCH_OK owes no fetch stream, so the
/// group it accepted is aborted instead of left open for every reader to wait on.
/// Without that, `run_group_fetch` never returns.
#[kio::test]
async fn a_group_fetch_reset_after_fetch_ok_aborts_the_group() {
	const VERSION: Version = Version::Draft18;
	const GROUP: u64 = 4;

	let ok = message_bytes(
		ietf::FetchOk::ID,
		&ietf::FetchOk {
			end_of_track: false,
			end_location: ietf::Location {
				group: GROUP,
				object: 0,
			},
			largest: None,
			properties: Default::default(),
		},
		VERSION,
	);

	let session = ScriptedSession::per_stream_reset(vec![ok]);
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::default().with_timescale(None),
	);
	let dynamic = track.requests();
	let consumer = track.consume();
	let mut fetch = std::pin::pin!(consumer.fetch_group(GROUP, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	let request = dynamic
		.requested_fill()
		.await
		.expect("no group requested")
		.expect("a live track");

	subscriber
		.clone()
		.run_group_fetch(Path::from_static("broadcast"), "video".into(), request, None)
		.await;

	assert!(fetch.await.is_err(), "the accepted group was aborted");
}

/// From draft-22 an End Location outside the FETCH's range is malformed:
/// the session closes with PROTOCOL_VIOLATION rather than reading it as an empty answer.
#[kio::test]
async fn a_draft22_end_location_outside_the_range_closes_the_session() {
	const GROUP: u64 = 4;
	const START: u64 = 3;

	let version = Version::Draft22;
	for end_location in [
		ietf::Location {
			group: GROUP,
			object: START - 1,
		},
		ietf::Location {
			group: GROUP,
			object: 0,
		},
	] {
		for end_of_track in [false, true] {
			let ok = message_bytes(
				ietf::FetchOk::ID,
				&ietf::FetchOk {
					end_of_track,
					end_location,
					largest: None,
					properties: Default::default(),
				},
				version,
			);

			let session = ScriptedSession::per_stream_reset(vec![ok]);
			let (tasks, _task_set) = crate::util::TaskSet::new();
			let subscriber = Subscriber::new(
				crate::clock::sim(),
				crate::driver::Transport::new(session.clone()),
				crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
				Control::new(false),
				crate::NodeId::TEST_PEER,
				peer::PeerSetup::default(),
				crate::Hop::new(1).unwrap(),
				None,
				version,
				tasks,
				Default::default(),
			);

			let track = track::Producer::new(
				std::sync::Arc::new(crate::broadcast::Info::default()),
				"video",
				track::Info::default().with_timescale(None),
			);
			let dynamic = track.requests();
			let consumer = track.consume();
			let mut fetch = std::pin::pin!(consumer.fetch_group(
				GROUP,
				group::Fetch {
					frame_start: START,
					..Default::default()
				}
			));
			assert!(futures::poll!(fetch.as_mut()).is_pending());
			let request = dynamic
				.requested_fill()
				.await
				.expect("no group requested")
				.expect("a live track");

			subscriber
				.clone()
				.run_group_fetch(Path::from_static("broadcast"), "video".into(), request, None)
				.await;

			assert_eq!(consumer.final_key(), None, "{version}: rejected end changed the track");
			assert!(matches!(fetch.await, Err(Error::ProtocolViolation)));
			let violation = SessionError::from(&Error::ProtocolViolation).to_code();
			assert!(
				session.log.closes().iter().any(|(code, _)| *code == violation),
				"{:?}",
				session.log.closes()
			);
		}
	}
}

/// A cache miss for a group's tail asks upstream from the frame the reader wants and
/// numbers what arrives from there, so a publisher that evicted the prefix can answer.
#[kio::test]
async fn a_group_fetch_asks_from_the_wanted_frame() {
	for version in [Version::Draft18, Version::Draft22] {
		for ended in [false, true] {
			group_fetch_from_frame(version, false, ended).await;
		}
	}
}

/// Legacy moxygen/cache answers one group past the requested group remain readable.
#[kio::test]
async fn a_legacy_group_fetch_answer_still_covers_the_requested_group() {
	let version = Version::Draft18;
	for ended in [false, true] {
		group_fetch_from_frame(version, true, ended).await;
	}
}

async fn group_fetch_from_frame(version: Version, legacy: bool, ended: bool) {
	const GROUP: u64 = 4;
	const START: u64 = 2;
	const LAST: u64 = START + 1;
	let draft20 = Filter::is_draft20(version);

	// The whole group, as each draft answers it: draft 22 names the last object, and
	// older drafts name the whole group with Object 0.
	let end_location = match draft20 {
		true => ietf::Location {
			group: GROUP,
			object: LAST,
		},
		false => ietf::Location {
			group: GROUP + u64::from(legacy),
			object: 0,
		},
	};
	let ok = message_bytes(
		ietf::FetchOk::ID,
		&ietf::FetchOk {
			end_of_track: ended,
			end_location,
			largest: None,
			properties: Default::default(),
		},
		version,
	);

	// The fetch stream answering our first request id, from object START on.
	let mut objects = Vec::new();
	crate::coding::Encoder::new(&mut objects, version.into())
		.varint(ietf::FetchHeader::TYPE)
		.unwrap();
	ietf::FetchHeader {
		request_id: RequestId(1),
	}
	.encode(&mut crate::coding::Encoder::new(&mut objects, version.into()), version)
	.unwrap();
	for (index, payload) in [b"c", b"d"].iter().enumerate() {
		let first = index == 0;
		ietf::FetchObject::Object {
			subgroup: ietf::FetchSubgroup::Zero,
			group: first.then_some(GROUP),
			object: first.then_some(START),
			priority: first.then_some(0),
			properties: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut objects, version.into()), version)
		.unwrap();
		crate::coding::Encoder::new(&mut objects, version.into())
			.varint(1u64)
			.unwrap();
		objects.extend_from_slice(&payload[..]);
	}

	let session = ScriptedSession::per_stream_eof(vec![ok, objects.to_vec()]);
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	);

	let track = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		track::Info::default().with_timescale(None),
	);
	let dynamic = track.requests();
	let consumer = track.consume();
	let mut fetch = std::pin::pin!(consumer.fetch_group(
		GROUP,
		group::Fetch {
			frame_start: START,
			..Default::default()
		}
	));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	let request = dynamic
		.requested_fill()
		.await
		.expect("no group requested")
		.expect("a live track");

	let serving = kio::clock::sim::spawn(subscriber.clone().run_group_fetch(
		Path::from_static("broadcast"),
		"video".into(),
		request,
		None,
	));
	settle().await;

	// The fetch stream, as the peer would open it.
	let (_, recv) = session.clone().open_bi(Default::default()).await.unwrap();
	let mut stream = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
	subscriber
		.clone()
		.recv_fill(&mut stream)
		.await
		.unwrap_or_else(|err| panic!("{version}: {err:?}"));
	serving.await.expect("run_group_fetch");

	assert_eq!(consumer.final_key(), ended.then_some(GROUP + 1));
	let mut group = fetch.await.expect("fetched");
	assert_eq!(group.index(), START, "the group starts where the reader wanted");
	let mut payloads = Vec::new();
	while let Some(frame) = group.read_frame().await.expect("complete") {
		payloads.push(frame.payload.to_vec());
	}
	assert_eq!(payloads, [b"c".to_vec(), b"d".to_vec()]);

	let messages = decode_messages(&session.log, version);
	let fetch = messages.iter().find(|(id, _)| *id == ietf::Fetch::ID).expect("FETCH");
	let mut body = Decoder::new(&fetch.1, version.into());
	let msg = ietf::Fetch::decode_msg(&mut body, version).unwrap();
	let from = ietf::Location {
		group: GROUP,
		object: START,
	};
	match msg.fetch_type {
		// No End Object is the whole End Group.
		FetchType::Filtered { filter, .. } if draft20 => assert_eq!(
			filter,
			Filter::Absolute {
				start: from,
				end: Some(ietf::EndLocation {
					group: GROUP,
					object: None
				}),
			},
			"{version}: through the end of the group"
		),
		// An End Object of 0 is the whole End Group.
		FetchType::Standalone { start, end, .. } if !draft20 => {
			assert_eq!(start, from, "{version}");
			assert_eq!(
				end,
				ietf::Location {
					group: GROUP,
					object: 0
				},
				"{version}: through the end of the group"
			);
		}
		other => panic!("{version}: unexpected group fetch: {other:?}"),
	}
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
		let subscriber = Subscriber::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer::PeerSetup::default(),
			crate::Hop::new(1).unwrap(),
			None,
			version,
			tasks,
			Default::default(),
		);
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
		assert!(futures::FutureExt::now_or_never(reading.next_item()).is_none());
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

#[kio::test]
async fn a_forwarded_fetch_refusal_never_answers_the_credential() {
	use crate::transport::poll::Session as _;
	let version = Version::Draft22;
	for code in [0x1, 0x4, 0x5] {
		let set = crate::auth::Tokens::new(vec!["old".parse().unwrap()]);
		set.commit(&set.preview(&"moqt://relay.example.com/".parse().unwrap()));
		let auth = crate::auth::Link::attach(&set.handle(), false, true).unwrap();
		let replacement = "new".parse().unwrap();
		let watch = set.watch(&replacement);
		set.set(vec![replacement]);
		let session = ScriptedSession::eof(message_bytes(
			ietf::RequestError::ID,
			&ietf::RequestError {
				error_code: code,
				reason_phrase: "refused".into(),
				retry_interval: 0,
			},
			version,
		));
		let (_, recv) = session.open_bi(Default::default()).await.unwrap();
		let mut reader = Reader::new(crate::transport::boxed::RecvStream::new(recv), version);
		let (subscriber, _, _tasks) = pending_join(Transport::new(session), version);
		let subscriber = subscriber.with_auth(auth);
		let mut messages = super::super::request_stream::Messages::new(subscriber.session.clone());
		assert!(subscriber.credential().0.is_some());
		assert!(watch.peek().verdict.is_none());
		let response =
			kio::wait(|waiter| subscriber.poll_read_fetch_response(&mut reader, &mut messages, waiter)).await;
		let error = response.unwrap_err();
		if code == 0x5 {
			assert_eq!(SessionError::from(&error), SessionError::Expired);
		}
		assert!(watch.peek().verdict.is_none(), "forwarded code {code}");
	}
}

#[kio::test]
async fn a_namespace_renewal_refusal_answers_the_replacement() {
	let version = Version::Draft22;
	for (code, expected) in [(0x4, SessionError::MalformedAuthToken), (0x5, SessionError::Expired)] {
		let set = crate::auth::Tokens::new(vec!["old".parse().unwrap()]);
		set.commit(&set.preview(&"moqt://relay.example.com/".parse().unwrap()));
		let auth = crate::auth::Link::attach(&set.handle(), false, true).unwrap();
		set.set(vec!["first".parse().unwrap()]);
		let session = ScriptedSession::new(message_bytes(
			ietf::RequestOk::ID,
			&ietf::RequestOk {
				largest: None,
				active: None,
			},
			version,
		));
		let transport = Transport::new(session.clone());
		let stream = Stream::open(&transport, version).await.unwrap();
		let (subscriber, _, _tasks) = pending_join(transport, version);
		let mut subscriber = subscriber.with_auth(auth);
		subscriber.peer_setup.set(peer::Peer::default());
		let live = kio::Producer::new(());
		let mut run = std::pin::pin!(subscriber.run_subscribe_namespace(
			stream,
			Path::from_static("room"),
			crate::model::Snapshot::landed(),
			live.consume()
		));
		assert!(futures::poll!(run.as_mut()).is_pending());
		let replacement = "new".parse().unwrap();
		let watch = set.watch(&replacement);
		set.set(vec![replacement]);
		assert!(futures::poll!(run.as_mut()).is_pending());
		assert!(watch.peek().verdict.is_none());
		session.push(&message_bytes(
			ietf::RequestError::ID,
			&ietf::RequestError {
				error_code: code,
				reason_phrase: "refused".into(),
				retry_interval: 0,
			},
			version,
		));
		assert!(futures::poll!(run.as_mut()).is_pending());
		assert_eq!(watch.peek().verdict.unwrap().unwrap_err().session(), Some(&expected));
	}
}
