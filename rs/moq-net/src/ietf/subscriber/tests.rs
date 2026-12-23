use crate::model::ProduceTest;
use futures::poll;

use super::*;

/// A publisher that sends no MAX_CACHE_DURATION sets no publisher limit, never the zero an
/// authored track defaults to; one that sends it keeps that value.
#[test]
fn a_received_track_keeps_its_max_cache_duration() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let absent = accepted_info(&ietf::Properties::default(), version);
		assert_eq!(absent.max_age, None, "{version}");
		let present = accepted_info(
			&ietf::Properties {
				max_cache_duration: Some(std::time::Duration::from_secs(7)),
				..Default::default()
			},
			version,
		);
		assert_eq!(present.max_age, Some(std::time::Duration::from_secs(7)), "{version}");
	}
}

/// What keeps a SUBSCRIBE_NAMESPACE open until the peer ends it, while the first lives.
fn live() -> (kio::Producer<()>, kio::Consumer<()>) {
	let live = kio::Producer::new(());
	let consumer = live.consume();
	(live, consumer)
}

#[kio::test]
async fn internal_alias_resolution_ends_with_its_session() {
	let aliases = TrackAliases::default();
	let consumer = aliases.consume();
	drop(aliases);
	assert!(matches!(
		resolve_track_alias(&crate::clock::sim(), consumer, 7).await,
		Err(Error::Stream(crate::StreamError::Cancel))
	));
}

async fn check_publish_fin(responses: Vec<u8>, clean: bool) {
	use crate::lite::test_transport::ScriptedSession;
	use crate::transport::poll::Session as _;
	let session = ScriptedSession::eof(responses);
	let (_, recv) = session.open_bi(Default::default()).await.unwrap();
	let mut reader = Reader::new(crate::transport::boxed::RecvStream::new(recv), Version::Draft18);
	let mut messages = crate::ietf::request_stream::Messages::new(crate::driver::Transport::new(session.clone()));
	let mut done = ReadPublishDone::default();
	let result =
		kio::wait(|waiter| done.poll(waiter, &mut reader, Version::Draft18, &mut 0, &mut messages, |_| {})).await;
	if clean {
		assert_eq!(result.unwrap().stream_count, 0);
	} else {
		assert!(matches!(result, Err(Error::ProtocolViolation)));
	}
}

fn fin_responses(clean: bool) -> Vec<u8> {
	use crate::coding::Encode;
	let mut responses = Vec::new();
	if clean {
		crate::coding::Encoder::new(&mut responses, Version::Draft18.into())
			.varint(ietf::PublishDone::ID)
			.unwrap();
		ietf::PublishDone {
			status_code: ietf::PublishDoneStatus::TrackEnded.code(),
			stream_count: 0,
			reason_phrase: "done".into(),
		}
		.encode(
			&mut crate::coding::Encoder::new(&mut responses, Version::Draft18.into()),
			Version::Draft18,
		)
		.unwrap();
	}
	responses
}

#[kio::test]
async fn bare_fin_requires_publish_done() {
	for clean in [false, true] {
		check_publish_fin(fin_responses(clean), clean).await;
	}
}

#[kio::test]
#[ignore = "requires Bun; run by just test bare-fin in interop CI"]
async fn bare_fin_interop() {
	for clean in [false, true] {
		let responses = crate::test_interop::fin("moqt-18", false, clean, fin_responses(clean));
		check_publish_fin(responses, clean).await;
	}
}

#[kio::test]
async fn track_alias_waits_for_control_message() {
	let runtime = crate::clock::sim();
	let aliases = TrackAliases::default();
	let pending = resolve_track_alias(&runtime, aliases.consume(), 7);
	let mut pending = std::pin::pin!(pending);

	assert!(poll!(&mut pending).is_pending());

	insert_track_alias(&aliases, 7, RequestId(11)).unwrap();

	assert_eq!(pending.await.unwrap(), RequestId(11));
}

/// SUBSCRIBE_OK has not accepted the track, so the map holds no producer.
/// Abort still has to reject the parked origin request with the session error.
#[kio::test]
async fn session_death_rejects_a_subscribe_still_setting_up() {
	let broadcast = crate::broadcast::Info::new().produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let mut waiting = std::pin::pin!(consumer.track("video").unwrap().subscribe(None));
	assert!(poll!(&mut waiting).is_pending());

	let mut requested = std::pin::pin!(dynamic.requested_track());
	let std::task::Poll::Ready(Ok(request)) = poll!(&mut requested) else {
		panic!("the subscribe did not request a track");
	};

	let mut state = State::default();
	state.subscribes.insert(
		RequestId(1),
		TrackState {
			pending: Some(request),
			..TrackState::pending(
				"video".to_string(),
				crate::Path::from_static("bcast"),
				kio::Producer::new(Fill::Done),
			)
		},
	);
	state.abort(&Error::Session(crate::SessionError::App(7)));

	assert!(
		matches!(
			poll!(&mut waiting),
			std::task::Poll::Ready(Err(Error::Session(crate::SessionError::App(7))))
		),
		"setup was not rejected with the session error"
	);
}

#[kio::test]
async fn unknown_track_alias_times_out() {
	let aliases = TrackAliases::default();
	assert!(matches!(
		resolve_track_alias(&crate::clock::sim(), aliases.consume(), 7).await,
		Err(Error::Stream(crate::StreamError::NotFound))
	));
}

async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

fn occurrences(log: &crate::lite::test_transport::Log, needle: &[u8]) -> usize {
	let writes = log.writes.lock().unwrap();
	writes.windows(needle.len()).filter(|window| *window == needle).count()
}

/// A rooted subscriber asks the peer for its permitted SCOPE. The root names where
/// replies mount on our side, which is meaningless to a peer outside our namespace,
/// so sending it asks for a prefix that matches nothing there.
#[kio::test]
async fn a_rooted_subscriber_asks_for_its_scope_not_its_root() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let scope = crate::Prefixes::from(crate::Prefix::try_from("cam").unwrap());
	let scoped = origin.scope("rootns", &scope).expect("scope the origin");

	let gate = kio::Producer::new(true);
	let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();
	let (tasks, _task_set) = crate::util::TaskSet::new();
	// The request waits on the peer's SETUP to learn whether it may opt in to
	// hidden namespaces.
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		scoped,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		crate::Hop::new(1).unwrap(),
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);

	let mut namespaces = (subscriber.origin.allowed().iter())
		.map(|prefix| crate::Path::new(prefix.as_str()).unwrap())
		.collect::<Vec<_>>();
	assert_eq!(
		namespaces,
		vec![crate::Path::from_static("cam")],
		"one SUBSCRIBE_NAMESPACE per permitted prefix, relative to the root",
	);
	let prefix = namespaces.pop().unwrap();

	let (_live, live) = live();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Draft18)
		.await
		.unwrap();
	let mut run =
		std::pin::pin!(subscriber.run_subscribe_namespace(stream, prefix, crate::model::Snapshot::landed(), live));
	// Parks awaiting the peer's response; the request is already on the wire.
	assert!(futures::poll!(run.as_mut()).is_pending());

	assert_eq!(occurrences(&log, b"cam"), 1, "asked the peer for our scope");
	assert_eq!(occurrences(&log, b"rootns"), 0, "asked the peer for our local root");
}

/// A SUBSCRIBE_NAMESPACE the peer's send window holds back part-way still ends as soon as
/// `live` closes, resetting the stream: a FIN would hand the peer a truncated request,
/// and there is no answer to wait for.
#[kio::test]
async fn a_namespace_request_stalled_on_credit_ends_when_cancelled() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_send_window(1);
		let log = session.log.clone();
		let (tasks, _task_set) = crate::util::TaskSet::new();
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

		let (cancel, live) = live();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut run = std::pin::pin!(subscriber.run_subscribe_namespace(
			stream,
			Path::from_static("room"),
			crate::model::Snapshot::landed(),
			live
		));
		assert!(futures::poll!(run.as_mut()).is_pending());
		assert_eq!(log.writes.lock().unwrap().len(), 1, "{version}: stalled mid-message");

		drop(cancel);
		let Poll::Ready(res) = futures::poll!(run.as_mut()) else {
			panic!("{version}: the cancelled request stayed alive");
		};
		assert!(matches!(res, Ok(namespaces::Ended::Local)), "{version}: {res:?}");
		assert_eq!(log.resets(), vec![crate::ietf::error::CANCELLED], "{version}");
		assert_eq!(log.stops(), vec![crate::ietf::error::CANCELLED], "{version}");
		assert!(
			!log.trail()
				.iter()
				.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish)),
			"{version}: finished a truncated request"
		);
	}
}

/// A SUBSCRIBE_NAMESPACE whose credential renewal the peer's send window holds back
/// part-way ends by resetting its send side, never with a FIN that would cut the
/// REQUEST_UPDATE short.
#[kio::test]
async fn a_namespace_renewal_stalled_on_credit_resets_on_close() {
	let token = |value: &[u8]| crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: value.to_vec(),
	};
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let response = namespace_response(version, "a").await;
		let run_once = async |window: Option<usize>| {
			let mut session = crate::lite::test_transport::ScriptedSession::new(response.clone());
			if let Some(window) = window {
				session = session.with_send_window(window);
			}
			let log = session.log.clone();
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
			let (cancel, live) = live();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let mut run = std::pin::pin!(subscriber.run_subscribe_namespace(
				stream,
				Path::from_static("room"),
				crate::model::Snapshot::landed(),
				live
			));
			assert!(futures::poll!(run.as_mut()).is_pending());
			let sent = log.writes.lock().unwrap().len();
			credential.carry(Some(token(b"second")), false);
			assert!(futures::poll!(run.as_mut()).is_pending());
			drop(cancel);
			let _ = futures::poll!(run.as_mut());
			(sent, log)
		};
		// Measure the request, then let only one byte of the renewal through.
		let (sent, _) = run_once(None).await;
		let (_, log) = run_once(Some(sent + 1)).await;
		assert_eq!(
			log.writes.lock().unwrap().len(),
			sent + 1,
			"{version}: stalled mid-renewal"
		);
		assert!(
			!log.trail()
				.iter()
				.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish)),
			"{version}: finished a truncated renewal"
		);
		assert_eq!(log.resets(), vec![crate::ietf::error::CANCELLED], "{version}");
	}
}

/// The peer's REQUEST_OK followed by one NAMESPACE, framed exactly as
/// `run_subscribe_namespace` reads it -- built with the crate's own writer so the
/// framing can't drift from the encoder under test.
async fn namespace_response(version: Version, suffix: &str) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);

	writer.varint(ietf::RequestOk::ID).await.unwrap();
	writer
		.encode(&ietf::RequestOk {
			largest: None,
			active: None,
		})
		.await
		.unwrap();
	writer.varint(ietf::Namespace::ID).await.unwrap();
	writer
		.encode(&ietf::Namespace {
			suffix: crate::Path::new(suffix).unwrap(),
			params: None,
		})
		.await
		.unwrap();

	let writes = log.writes.lock().unwrap();
	writes.clone()
}

/// A NAMESPACE suffix is relative to the prefix we subscribed, and mounts under
/// our root exactly once.
///
/// Driven through the real response stream rather than by recomputing the join
/// here: a test that did its own `prefix.join(suffix)` would still pass if the
/// NAMESPACE arm went back to joining the root.
#[kio::test]
async fn a_rooted_subscriber_mounts_a_reply_under_its_root_once() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let scope = crate::Prefixes::from(crate::Prefix::try_from("cam").unwrap());
	let scoped = origin.scope("rootns", &scope).expect("scope the origin");

	let session = crate::lite::test_transport::ScriptedSession::new(namespace_response(VERSION, "x.hang").await);
	let (tasks, _task_set) = crate::util::TaskSet::new();
	// Draft-18 can negotiate the cluster extension, so the subscriber waits for
	// the peer's SETUP before resolving advertisements; settle it as extension-off.
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		scoped,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let prefix = (subscriber.origin.allowed().iter())
		.map(|prefix| crate::Path::new(prefix.as_str()).unwrap())
		.collect::<Vec<_>>()
		.pop()
		.expect("one prefix");
	let (_live, live) = live();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	// Parks on the read after the scripted NAMESPACE is consumed.
	let mut run =
		std::pin::pin!(subscriber.run_subscribe_namespace(stream, prefix, crate::model::Snapshot::landed(), live));
	for _ in 0..100 {
		// The result is deliberately ignored: a regressed mount lands out of scope
		// and errors here, which the assertions below name far better than a poll
		// would.
		let _ = futures::poll!(run.as_mut());
		if routed_now(&consumer, "rootns/cam/x.hang").is_some() {
			break;
		}
		settle().await;
	}

	assert!(
		routed_now(&consumer, "rootns/cam/x.hang").is_some(),
		"the reply mounts under the root once",
	);
	assert!(
		routed_now(&consumer, "rootns/rootns/cam/x.hang").is_none(),
		"the root was applied twice",
	);
}

/// A namespace the peer holds on a SUBSCRIBE_NAMESPACE stream takes an announce slot
/// whatever we make of it, so reflected ones the origin never sees still exhaust the
/// session's budget, and a NAMESPACE_DONE gives the slot back.
#[kio::test]
async fn a_reflected_namespace_holds_an_announce_slot() {
	const VERSION: Version = Version::Draft18;
	let us = crate::Hop::new(5).unwrap();

	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(crate::lite::test_transport::SinkSend::new(log.clone()), VERSION);
	writer.varint(ietf::RequestOk::ID).await.unwrap();
	writer
		.encode(&ietf::RequestOk {
			largest: None,
			active: None,
		})
		.await
		.unwrap();
	let namespace = |suffix| ietf::Namespace {
		suffix: crate::Path::new(suffix).unwrap(),
		params: Some(ietf::AdvertParams {
			cluster: Some(cluster::Advert {
				hops: hop_path(&[7, 5, 9]),
				cost: 0,
			}),
		}),
	};
	writer.varint(ietf::Namespace::ID).await.unwrap();
	writer.encode(&namespace("a")).await.unwrap();
	writer.varint(ietf::NamespaceDone::ID).await.unwrap();
	writer
		.encode(&ietf::NamespaceDone {
			suffix: crate::Path::from_static("a"),
		})
		.await
		.unwrap();
	for suffix in ["b", "c"] {
		writer.varint(ietf::Namespace::ID).await.unwrap();
		writer.encode(&namespace(suffix)).await.unwrap();
	}
	let script = log.writes.lock().unwrap().clone();

	let origin = crate::origin::Config::from(us).produce();
	let session = crate::lite::test_transport::ScriptedSession::new(script);
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer {
		cluster: cluster::Peer {
			hop: Some(crate::Hop::new(9).unwrap()),
			cost: None,
		},
		..Default::default()
	});
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		us,
		None,
		VERSION,
		tasks,
		Default::default(),
	);
	subscriber.announces = crate::session::Slots::new(1);

	let prefix = (subscriber.origin.allowed().iter())
		.map(|prefix| crate::Path::new(prefix.as_str()).unwrap())
		.collect::<Vec<_>>()
		.pop()
		.expect("one prefix");
	let (_live, live) = live();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let mut run =
		std::pin::pin!(subscriber.run_subscribe_namespace(stream, prefix, crate::model::Snapshot::landed(), live));
	let mut result = None;
	for _ in 0..100 {
		if let std::task::Poll::Ready(done) = futures::poll!(run.as_mut()) {
			result = Some(done);
			break;
		}
		settle().await;
	}
	assert!(
		matches!(result, Some(Err(Error::TooManyRequests))),
		"the second namespace held at once fit a budget of one: {result:?}",
	);
}

/// The peer's REQUEST_OK carrying `active`, then a NAMESPACE per suffix, or a
/// NAMESPACE_DONE for one prefixed with `-`.
async fn counted_response(version: Version, active: Option<u64>, entries: &[&str]) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	writer.varint(ietf::RequestOk::ID).await.unwrap();
	writer.encode(&ietf::RequestOk { largest: None, active }).await.unwrap();
	for entry in entries {
		match entry.strip_prefix('-') {
			Some(suffix) => {
				writer.varint(ietf::NamespaceDone::ID).await.unwrap();
				writer
					.encode(&ietf::NamespaceDone {
						suffix: crate::Path::new(suffix).unwrap(),
					})
					.await
					.unwrap();
			}
			None => {
				writer.varint(ietf::Namespace::ID).await.unwrap();
				writer
					.encode(&ietf::Namespace {
						suffix: crate::Path::new(entry).unwrap(),
						params: None,
					})
					.await
					.unwrap();
			}
		}
	}
	let writes = log.writes.lock().unwrap();
	writes.clone()
}

/// A root SUBSCRIBE_NAMESPACE on a fresh origin whose peer replays `session`, holding
/// the origin's snapshot as the session does.
fn counted_subscriber(
	version: Version,
	active_count: bool,
	session: crate::lite::test_transport::ScriptedSession,
) -> (Subscriber, crate::origin::Consumer, crate::model::Snapshot) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let snapshot = origin.snapshot("");
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer {
		active_count,
		..Default::default()
	});
	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	);
	(subscriber, consumer, snapshot)
}

/// With MoQ Active Count, the origin syncs once the counted NAMESPACEs are in.
#[kio::test]
async fn counted_namespaces_catch_up() {
	const VERSION: Version = Version::Draft18;
	for (entries, synced) in [(&["a"][..], false), (&["a", "b"][..], true)] {
		let session =
			crate::lite::test_transport::ScriptedSession::new(counted_response(VERSION, Some(2), entries).await);
		let (mut subscriber, consumer, snapshot) = counted_subscriber(VERSION, true, session.clone());
		let mut cursor = consumer.routes();
		let (_live, live) = live();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
			.await
			.unwrap();
		let mut run =
			std::pin::pin!(subscriber.run_subscribe_namespace(stream, crate::Path::from_static(""), snapshot, live));
		for _ in 0..10 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			settle().await;
		}
		for entry in entries {
			cursor.assert_next_active(*entry);
		}
		assert_eq!(cursor.is_synced(), synced, "{entries:?}");
	}
}

/// A NAMESPACE no broadcast may be named by costs the peer that namespace, not the stream
/// or the namespaces around it.
#[kio::test]
async fn an_unpublishable_namespace_is_ignored_alone() {
	const VERSION: Version = Version::Draft18;
	let entries = ["a", "x\ny", "-x\ny", "*", "b"];
	let session = crate::lite::test_transport::ScriptedSession::new(counted_response(VERSION, None, &entries).await);
	let (mut subscriber, consumer, snapshot) = counted_subscriber(VERSION, false, session.clone());
	let mut cursor = consumer.routes();
	let (_live, live) = live();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let mut run =
		std::pin::pin!(subscriber.run_subscribe_namespace(stream, crate::Path::from_static(""), snapshot, live));
	for _ in 0..10 {
		assert!(futures::poll!(run.as_mut()).is_pending(), "the stream ended");
		settle().await;
	}
	cursor.assert_next_active("a");
	cursor.assert_next_active("b");
}

/// Without MoQ Active Count, REQUEST_OK is the best boundary there is.
#[kio::test]
async fn an_uncounted_answer_catches_up_on_the_ok() {
	const VERSION: Version = Version::Draft18;
	let session = crate::lite::test_transport::ScriptedSession::new(counted_response(VERSION, None, &[]).await);
	let (mut subscriber, consumer, snapshot) = counted_subscriber(VERSION, false, session.clone());
	let cursor = consumer.routes();
	assert!(!cursor.is_synced());
	let (_live, live) = live();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let mut run =
		std::pin::pin!(subscriber.run_subscribe_namespace(stream, crate::Path::from_static(""), snapshot, live));
	for _ in 0..10 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		settle().await;
	}
	assert!(cursor.is_synced());
}

#[test]
fn retiring_old_track_does_not_retire_reused_alias() {
	let aliases = TrackAliases::default();
	insert_track_alias(&aliases, 7, RequestId(11)).unwrap();
	retire_track_alias(&aliases, 7, RequestId(13), &Path::default(), "track");

	assert_eq!(aliases.read().map.get(&7), Some(&Alias::Active(RequestId(11))));
}

/// A cancelled subscription leaves its alias behind, so the groups the publisher is
/// still sending are discarded at once instead of stalling out the timeout and being
/// reported as unknown.
#[kio::test]
async fn retired_alias_drops_late_groups_immediately() {
	let aliases = TrackAliases::default();
	insert_track_alias(&aliases, 7, RequestId(11)).unwrap();
	retire_track_alias(&aliases, 7, RequestId(11), &Path::default(), "track");

	let runtime = crate::clock::sim();
	let resolve = resolve_track_alias(&runtime, aliases.consume(), 7);
	let mut resolve = std::pin::pin!(resolve);

	assert!(
		matches!(
			poll!(&mut resolve),
			std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
		),
		"a retired alias must resolve without waiting on the timeout",
	);
}

/// A group arriving for a retired alias is the expected tail of our own cancellation, so
/// the code it maps to has to say so. moq-lite's cancel encodes to 0, which on this wire
/// is an internal failure, and reporting one to a publisher for a routine unsubscribe is
/// what distorts its error handling.
///
/// Covers the error this path produces and the code it maps to, not the dispatch loop
/// that sends it. `session::a_group_for_a_retired_alias_is_stopped_with_cancelled`
/// drives that loop over a real receive stream.
#[kio::test]
async fn a_retired_alias_maps_to_the_cancelled_code() {
	let aliases = TrackAliases::default();
	insert_track_alias(&aliases, 7, RequestId(11)).unwrap();
	retire_track_alias(&aliases, 7, RequestId(11), &Path::default(), "track");

	let err = resolve_track_alias(&crate::clock::sim(), aliases.consume(), 7)
		.await
		.expect_err("a retired alias resolves to a cancellation");

	assert_eq!(
		crate::ietf::error::to_stream_code(&crate::StreamError::from(&err)),
		crate::ietf::error::CANCELLED,
		"the code the dispatch loop maps this error onto",
	);
}

/// The publisher may point a retired alias at a new track, so a later SUBSCRIBE_OK
/// reclaims it rather than colliding with the tombstone.
#[test]
fn subscribe_ok_reclaims_a_retired_alias() {
	let aliases = TrackAliases::default();
	insert_track_alias(&aliases, 7, RequestId(11)).unwrap();
	retire_track_alias(&aliases, 7, RequestId(11), &Path::default(), "track");

	insert_track_alias(&aliases, 7, RequestId(13)).unwrap();

	assert_eq!(aliases.read().map.get(&7), Some(&Alias::Active(RequestId(13))));
	assert!(
		aliases.read().retired.is_empty(),
		"reclaiming an alias must drop its tombstone",
	);
}

/// Subscribing to a track again forgets its tombstone, so a publisher that reuses the
/// alias (draft-22 section 3.1.3) can have its first group beat the SUBSCRIBE_OK: the
/// group waits for the binding instead of being dropped. Another track's tombstone
/// still drops its stragglers at once.
#[kio::test]
async fn resubscribing_lets_a_reused_alias_beat_its_subscribe_ok() {
	let catalog = Path::new("demo").unwrap();
	let aliases = TrackAliases::default();
	insert_track_alias(&aliases, 0, RequestId(11)).unwrap();
	retire_track_alias(&aliases, 0, RequestId(11), &catalog, "catalog.json");
	insert_track_alias(&aliases, 1, RequestId(13)).unwrap();
	retire_track_alias(&aliases, 1, RequestId(13), &catalog, "video");

	forget_retired_track(&aliases, &catalog, "catalog.json");

	let runtime = crate::clock::sim();
	let early = resolve_track_alias(&runtime, aliases.consume(), 0);
	let mut early = std::pin::pin!(early);
	assert!(poll!(&mut early).is_pending(), "the early group waits for SUBSCRIBE_OK");

	insert_track_alias(&aliases, 0, RequestId(15)).unwrap();
	assert!(matches!(poll!(&mut early), std::task::Poll::Ready(Ok(RequestId(15)))));

	let straggler = resolve_track_alias(&runtime, aliases.consume(), 1);
	let mut straggler = std::pin::pin!(straggler);
	assert!(matches!(
		poll!(&mut straggler),
		std::task::Poll::Ready(Err(Error::Stream(crate::StreamError::Cancel)))
	));
	assert_eq!(aliases.read().retired.len(), 1);
}

/// An alias still serving a live subscription is not a tombstone, so a publisher
/// pointing it at a second track is the duplicate the draft makes fatal.
#[test]
fn active_alias_rejects_a_second_track() {
	let aliases = TrackAliases::default();
	insert_track_alias(&aliases, 7, RequestId(11)).unwrap();

	assert!(matches!(
		insert_track_alias(&aliases, 7, RequestId(13)),
		Err(Error::Duplicate)
	));
}

/// Build a subscriber with `subscribes` pre-populated, so alias binding can be
/// exercised without driving a whole SUBSCRIBE exchange.
fn subscriber_with_tracks(tracks: &[(RequestId, &str, &str)]) -> Subscriber {
	let (tasks, task_set) = crate::util::TaskSet::new();
	// The tests drive binding directly, so nothing spawns; leaking keeps the handle alive
	// without a spawner.
	std::mem::forget(task_set);

	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(crate::lite::test_transport::SinkSession::new(Default::default())),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);

	{
		let mut state = subscriber.state.lock();
		for (request_id, broadcast, name) in tracks {
			state.subscribes.insert(
				*request_id,
				TrackState::new(
					track::Producer::new(
						std::sync::Arc::new(crate::broadcast::Info::default()),
						*name,
						crate::track::Info::timed(),
					),
					Path::new(broadcast).unwrap(),
					kio::Producer::new(Fill::Done),
				),
			);
		}
	}

	subscriber
}

/// Draft-22 section 3.1.3 lets a publisher give several subscriptions to one track the
/// same alias. Our filters are all LargestObject, so we cannot re-apply them to tell the
/// groups apart, but that is one subscription's problem. Killing the session over a
/// legal choice would take every other broadcast down with it.
#[kio::test]
async fn a_shared_alias_for_one_track_costs_only_that_subscription() {
	let subscriber = subscriber_with_tracks(&[(RequestId(11), "cam", "video"), (RequestId(13), "cam", "video")]);

	subscriber.register_alias(RequestId(11), 7).unwrap();

	assert!(
		matches!(
			subscriber.register_alias(RequestId(13), 7),
			Err(Error::Stream(crate::StreamError::NotSupported))
		),
		"a shared alias must not be reported as the fatal collision",
	);
}

/// An OBJECT_DATAGRAM is dropped, since a subscription is a stream track's and a stream
/// track takes no datagrams, but a malformed one is still the peer's violation.
#[kio::test]
async fn an_object_datagram_is_dropped() {
	use crate::coding::Encode as _;
	use futures::FutureExt as _;

	let subscriber = subscriber_with_tracks(&[(RequestId(11), "cam", "audio")]);
	subscriber.register_alias(RequestId(11), 7).unwrap();
	let mut consumer = {
		let mut state = subscriber.state.lock();
		let track = state.subscribes.get_mut(&RequestId(11)).unwrap();
		track.timing = Some(Timescale::MILLI);
		track.producer.as_ref().unwrap().subscribe(None)
	};

	let mut properties = Vec::new();
	ietf::encode_object_time(
		&mut crate::coding::Encoder::new(&mut properties, Version::Draft18.into()),
		crate::Timestamp::new(96_000, Timescale::MILLI).unwrap(),
		Timescale::MILLI,
	)
	.unwrap();
	let datagram = ietf::ObjectDatagram {
		track_alias: 7,
		group_id: 4,
		object_id: None,
		publisher_priority: None,
		end_of_group: true,
		properties: Some(properties),
		body: ietf::DatagramBody::Payload(bytes::Bytes::from_static(b"d")),
	}
	.encode_bytes(Version::Draft18)
	.unwrap();
	subscriber.recv_datagram(datagram).unwrap();
	assert!(consumer.recv_group().now_or_never().is_none(), "no group arrives");

	// A status datagram cannot end the group.
	let malformed = bytes::Bytes::from_static(&[0x22, 0x07, 0x04, 0x00]);
	assert!(is_protocol_violation(&subscriber.recv_datagram(malformed).unwrap_err()));
}

/// A datagram subscription keeps object 0 and drops everything else. An undefined
/// status still closes the session, including on this subscription.
#[kio::test]
async fn a_datagram_subscription_keeps_object_zero() {
	use crate::coding::Encode as _;

	let info = crate::datagram::Info::default().with_timescale(Timescale::MILLI);
	let producer = info.produce("audio");
	let mut consumer = producer.consume();
	let subscriber = subscriber_with_tracks(&[(RequestId(11), "cam", "audio")]);
	subscriber.register_alias(RequestId(11), 7).unwrap();
	{
		let mut state = subscriber.state.lock();
		let track = state.subscribes.get_mut(&RequestId(11)).unwrap();
		// Only the datagram model half is present in this receive fixture.
		track.producer = None;
		track.datagram = Some(producer);
		track.timing = Some(Timescale::MILLI);
	}

	let mut properties = Vec::new();
	ietf::encode_object_time(
		&mut crate::coding::Encoder::new(&mut properties, Version::Draft18.into()),
		crate::Timestamp::from_millis(9).unwrap(),
		Timescale::MILLI,
	)
	.unwrap();
	let encode = |object_id, body| {
		ietf::ObjectDatagram {
			track_alias: 7,
			group_id: 4,
			object_id,
			publisher_priority: None,
			end_of_group: !matches!(body, ietf::DatagramBody::Status(_)),
			properties: Some(properties.clone()),
			body,
		}
		.encode_bytes(Version::Draft18)
		.unwrap()
	};

	let unreadable = ietf::ObjectDatagram {
		track_alias: 7,
		group_id: 3,
		object_id: None,
		publisher_priority: None,
		end_of_group: false,
		properties: Some(vec![0x10]),
		body: ietf::DatagramBody::Payload(bytes::Bytes::from_static(b"bad")),
	}
	.encode_bytes(Version::Draft18)
	.unwrap();
	subscriber.recv_datagram(unreadable).unwrap();
	assert!(consumer.poll_recv(&kio::Waiter::noop()).is_pending());

	subscriber
		.recv_datagram(encode(
			None,
			ietf::DatagramBody::Payload(bytes::Bytes::from_static(b"d")),
		))
		.unwrap();
	match consumer.poll_recv(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(datagram))) => {
			assert_eq!(datagram.timestamp.value(), 4);
			assert_eq!(datagram.payload.as_ref(), b"d");
		}
		other => panic!("object 0 was not delivered: {other:?}"),
	}

	subscriber
		.recv_datagram(encode(
			Some(3),
			ietf::DatagramBody::Payload(bytes::Bytes::from_static(b"x")),
		))
		.unwrap();
	assert!(
		matches!(consumer.poll_recv(&kio::Waiter::noop()), Poll::Pending),
		"a nonzero object id must be dropped"
	);

	// Status 0 is defined, so it is not a payload and not a violation.
	subscriber
		.recv_datagram(encode(None, ietf::DatagramBody::Status(0)))
		.unwrap();
	assert!(matches!(consumer.poll_recv(&kio::Waiter::noop()), Poll::Pending));

	// Status 1 is undefined on every subscription kind.
	let undefined = ietf::ObjectDatagram {
		track_alias: 7,
		group_id: 4,
		object_id: None,
		publisher_priority: None,
		end_of_group: false,
		properties: None,
		body: ietf::DatagramBody::Status(1),
	}
	.encode_bytes(Version::Draft18)
	.unwrap();
	assert!(matches!(
		subscriber.recv_datagram(undefined),
		Err(Error::Session(SessionError::ProtocolViolation))
	));
}

/// One alias naming two different tracks is the collision section 11.1 makes fatal.
#[kio::test]
async fn an_alias_reused_for_another_track_is_fatal() {
	let subscriber = subscriber_with_tracks(&[(RequestId(11), "cam", "video"), (RequestId(13), "cam", "audio")]);

	subscriber.register_alias(RequestId(11), 7).unwrap();

	assert!(matches!(
		subscriber.register_alias(RequestId(13), 7),
		Err(Error::Duplicate)
	));
}

/// Same track name under a different broadcast is a different full track name, so it is
/// a collision too.
#[kio::test]
async fn an_alias_reused_across_broadcasts_is_fatal() {
	let subscriber = subscriber_with_tracks(&[(RequestId(11), "cam", "video"), (RequestId(13), "screen", "video")]);

	subscriber.register_alias(RequestId(11), 7).unwrap();

	assert!(matches!(
		subscriber.register_alias(RequestId(13), 7),
		Err(Error::Duplicate)
	));
}

/// A FIN only says we will send nothing further; it is not a cancellation (draft-22
/// section 6.4.2.2). A publisher holding an Established subscription keeps serving it
/// until STOP_SENDING arrives on the direction it writes (section 6.4.2.3),
/// so a subscriber that only finishes leaves it feeding an alias forever. That is what
/// turns a routine unsubscribe into an endless "unknown track alias" stream.
#[kio::test]
async fn cancelling_a_subscription_stops_the_publisher() {
	for version in [Version::Draft22, Version::Draft23] {
		let log = cancel_a_subscription(version).await;
		// CANCELLED, not the moq-lite cancel code: 0 on this wire is INTERNAL_ERROR, so a
		// routine unsubscribe would read to the publisher as a fault on our side.
		assert_eq!(
			log.stops(),
			vec![crate::ietf::error::CANCELLED],
			"{version:?}: cancelling must STOP_SENDING the publisher's direction, not just FIN ours",
		);
		assert_ne!(
			crate::ietf::error::CANCELLED,
			crate::SessionError::Cancel.to_code(),
			"the two error spaces disagree; that is why this code is mapped separately",
		);
	}
}

/// A rejection and the last consumer leaving can both be ready when the task is next
/// polled. The publisher destroyed the request when it sent the error, so treating that
/// as abandonment would cancel a request that no longer exists and name a dead id back at
/// a peer entitled to object. The answer wins.
#[kio::test]
async fn a_ready_rejection_beats_local_abandonment() {
	const VERSION: Version = Version::Draft18;

	// A peer that rejects the subscribe outright.
	let rejection = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::RequestError::ID).await.unwrap();
		writer
			.encode(&ietf::RequestError {
				// DOES_NOT_EXIST.
				error_code: 0x10,
				reason_phrase: "not found".into(),
				retry_interval: 0,
			})
			.await
			.unwrap();

		log.writes.lock().unwrap().clone()
	};

	// The publisher finishes the stream behind its refusal.
	let session = crate::lite::test_transport::ScriptedSession::eof(rejection);
	let log = session.log.clone();

	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::declared(peer::Peer::default()),
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let subscription = track.subscribe(None);

	let request = dynamic.requested_track().await.expect("no track requested");

	// Drop the demand before the task runs, so the rejection and the unused wake are both
	// ready the first time the setup race is polled.
	drop(subscription);
	drop(track);
	drop(consumer);

	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});

	kio::clock::timeout(std::time::Duration::from_secs(1), serving)
		.await
		.expect("run_subscribe did not finish")
		.unwrap();

	assert!(
		log.stops().is_empty(),
		"a rejected request is already gone; there is nothing to cancel",
	);
}

/// A subscriber whose session presented a token still unanswered, over a peer that
/// accepts streams and says nothing.
fn waiting_on_auth(
	version: Version,
) -> (
	Subscriber,
	crate::lite::test_transport::Log,
	crate::auth::Link,
	Vec<crate::auth::Credential>,
	crate::util::TaskSet,
) {
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let log = session.log.clone();
	let auth = crate::auth::Link::new(true);
	let setup = auth.present(bytes::Bytes::new(), true).unwrap();
	auth.grant(setup.id(), crate::auth::Grant::default());
	let unanswered = auth.present(bytes::Bytes::from_static(b"new"), false).unwrap();
	let (tasks, task_set) = crate::util::TaskSet::new();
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
	)
	.with_auth(auth.clone());
	(subscriber, log, auth, vec![setup, unanswered], task_set)
}

/// A subscribe whose readers leave while it waits on a token ends, rather than holding
/// its task and track until a token that may never be answered.
#[kio::test]
async fn an_abandoned_subscribe_stops_waiting_for_auth() {
	const VERSION: Version = Version::Draft18;
	let (mut subscriber, log, _auth, _tokens, _task_set) = waiting_on_auth(VERSION);

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let subscription = track.subscribe(None);
	let request = dynamic.requested_track().await.expect("no track requested");

	let mut serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});
	assert!(
		kio::clock::timeout(std::time::Duration::from_secs(1), &mut serving)
			.await
			.is_err(),
		"finished while the track was wanted"
	);

	drop(subscription);
	drop(track);
	drop(consumer);
	kio::clock::timeout(std::time::Duration::from_secs(1), serving)
		.await
		.expect("an abandoned subscribe kept waiting on its token")
		.unwrap();
	assert!(
		!control_message_types(&log, VERSION).contains(&ietf::Subscribe::ID),
		"an abandoned subscribe reached the wire",
	);
}

/// A subscribe under an announced route that is withdrawn while it waits on a token
/// ends, judged against the union as it stands, so routing can recover.
#[kio::test]
async fn a_withdrawn_route_ends_a_subscribe_waiting_for_auth() {
	const VERSION: Version = Version::Draft18;
	let (mut subscriber, log, _auth, _tokens, _task_set) = waiting_on_auth(VERSION);

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let subscription = track.subscribe(None);
	let request = dynamic.requested_track().await.expect("no track requested");

	let route = kio::Producer::<()>::default();
	let live = route.consume();
	let mut serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, Some(live), request)
			.await;
	});
	assert!(
		kio::clock::timeout(std::time::Duration::from_secs(1), &mut serving)
			.await
			.is_err(),
		"finished while the route stood"
	);

	drop(route);
	kio::clock::timeout(std::time::Duration::from_secs(1), serving)
		.await
		.expect("a withdrawn route kept the subscribe waiting on its token")
		.unwrap();
	assert!(
		!control_message_types(&log, VERSION).contains(&ietf::Subscribe::ID),
		"a subscribe outside the union reached the wire",
	);
	drop(subscription);
}

/// A publisher can be serving before its SUBSCRIBE_OK arrives, since data streams are
/// independent of the request stream. If the last consumer leaves in that window, the
/// subscriber still owes it a cancellation: walking away silently is what leaves it
/// serving a track nobody reads.
#[kio::test]
async fn abandoning_before_subscribe_ok_still_cancels() {
	const VERSION: Version = Version::Draft18;

	// A peer that accepts the stream and then says nothing at all.
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let log = session.log.clone();

	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::declared(peer::Peer::default()),
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let subscription = track.subscribe(None);

	let request = dynamic.requested_track().await.expect("no track requested");

	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});

	// Let the SUBSCRIBE go out. No SUBSCRIBE_OK is coming, so the subscription never
	// reaches Established on our side.
	settle().await;

	drop(subscription);
	drop(track);
	drop(consumer);

	kio::clock::timeout(std::time::Duration::from_secs(1), serving)
		.await
		.expect("run_subscribe parked waiting for a response that never came")
		.unwrap();

	assert_eq!(
		log.stops(),
		vec![crate::ietf::error::CANCELLED],
		"a subscribe abandoned before SUBSCRIBE_OK must still be cancelled",
	);
}

/// A subscriber whose grant from the peer covers everything until `auth.ended(0, ..)`
/// revokes it, with the token handle to hold meanwhile.
fn revocable_auth() -> (crate::auth::Link, crate::auth::Credential) {
	let auth = crate::auth::Link::new(true);
	let cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	auth.grant(0, crate::auth::Grant::all());
	(auth, cred)
}

/// A grant revoked while the SUBSCRIBE waits for its answer refuses the request and
/// cancels the subscribe at once, not once the peer answers or acknowledges the cancel.
#[kio::test]
async fn a_revocation_never_waits_behind_subscribe_ok() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		// A peer that accepts the stream and then says nothing at all, not even
		// acknowledging the cancellation's FIN.
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_unacked_fin();
		let log = session.log.clone();
		let (tasks, _task_set) = crate::util::TaskSet::new();
		let (auth, _cred) = revocable_auth();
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
		.with_auth(auth.clone());

		let producer = crate::broadcast::Info::default().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let track = consumer.track("video").unwrap();
		let subscription = track.subscribe(None);
		let request = dynamic.requested_track().await.expect("no track requested");

		let serving = kio::clock::sim::spawn(async move {
			subscriber
				.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
				.await;
		});
		// Let the SUBSCRIBE go out. No SUBSCRIBE_OK is coming.
		settle().await;
		assert!(occurrences(&log, &[ietf::Subscribe::ID as u8]) > 0, "{version}");

		auth.ended(0, Error::Session(SessionError::Unauthorized));
		let result = kio::clock::timeout(Duration::from_secs(1), subscription)
			.await
			.unwrap_or_else(|_| panic!("{version}: the revocation waited behind SUBSCRIBE_OK"));
		assert!(
			matches!(result, Err(Error::Stream(crate::StreamError::Unauthorized))),
			"{version}: the request outlived its grant: {:?}",
			result.err()
		);
		// Only the wire cleanup still waits on the peer's acknowledgement.
		settle().await;
		drop(serving);
		// A subscribe revoked before SUBSCRIBE_OK must still be cancelled, by stopping the
		// publisher's direction.
		assert_eq!(log.stops(), vec![crate::ietf::error::CANCELLED], "{version}");
		assert!(log.closes().is_empty(), "{version}: the session stays up");
	}
}

/// An unanswered unnamed request cannot prove which identity the peer resolved.
/// Retiring its source cancels it even while the caller keeps its demand.
#[kio::test]
async fn a_retirement_before_subscribe_ok_refuses_the_subscription() {
	const VERSION: Version = Version::Draft18;

	// A peer that accepts the stream and then says nothing at all.
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let log = session.log.clone();

	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::declared(peer::Peer::default()),
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let route = kio::Producer::new(());
	subscriber.validity = crate::model::broadcast::RequestValidity::token(Some(route.consume()));

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let subscription = track.subscribe(None);

	let request = dynamic.requested_track().await.expect("no track requested");

	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});

	// Let the SUBSCRIBE go out, then retract the broadcast before any response.
	settle().await;
	drop(route);
	serving.await.unwrap();
	assert!(matches!(
		subscription.await,
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
	assert_eq!(log.stops(), vec![crate::ietf::error::CANCELLED]);
}

#[derive(Clone, Copy, Debug)]
enum SetupWait {
	SubscribeOpen,
	/// The request's first message, stalled part-way on send credit.
	SubscribeWrite,
	StatusOpen,
	StatusWrite,
	StatusResponse,
	FetchOpen,
	FetchWrite,
	FetchResponse,
}

#[derive(Clone, Copy, Debug)]
enum Invalidated {
	Retired,
	Revoked,
	Narrowed,
	Expired,
}

/// Drive each setup wait without an open stream or an answer. Refusal must be local even
/// when the peer never acknowledges the cancellation's FIN.
async fn invalid_setup(stage: SetupWait, version: Version, cause: Invalidated) {
	let opening = matches!(
		stage,
		SetupWait::SubscribeOpen | SetupWait::StatusOpen | SetupWait::FetchOpen
	);
	let writing = matches!(
		stage,
		SetupWait::SubscribeWrite | SetupWait::StatusWrite | SetupWait::FetchWrite
	);
	let open = kio::Producer::new(false);
	let session = if opening {
		crate::lite::test_transport::ScriptedSession::gated_open(Vec::new(), open.consume())
	} else if writing {
		crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_send_window(1)
	} else {
		crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_unacked_fin()
	};
	let log = session.log.clone();
	let (tasks, _task_set) = TaskSet::new();
	let (auth, _cred) = revocable_auth();
	let control = Control::new(false);
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
		control.clone(),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::declared(peer::Peer::default()),
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	)
	.with_auth(auth.clone());
	let route = kio::Producer::new(());
	subscriber.validity = crate::model::broadcast::RequestValidity::token(Some(route.consume()));
	let mut gate = crate::auth::Gate::new(
		auth.clone(),
		Path::from_static("broadcast"),
		crate::auth::Direction::Subscribe,
	);
	let waiter = kio::Waiter::noop();
	assert!(gate.poll_ready(&waiter).is_ready());
	assert!(gate.poll_denied(&waiter).is_pending());

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let mut subscription = Box::pin(track.subscribe(None));
	let request = dynamic.requested_track().await.expect("track request");
	let mut group = None;
	let mut accepted = None;
	let work: std::pin::Pin<Box<dyn std::future::Future<Output = ()>>> = match stage {
		SetupWait::SubscribeOpen | SetupWait::SubscribeWrite => Box::pin(async {
			assert!(
				subscriber
					.subscribe_once(
						&Path::from_static("broadcast"),
						"video",
						Target::Request(request),
						&mut TaskSet::owned(),
						&mut gate
					)
					.await
					.is_none()
			);
		}),
		SetupWait::StatusOpen | SetupWait::StatusWrite | SetupWait::StatusResponse => Box::pin(async {
			assert!(
				subscriber
					.track_status(
						&Path::from_static("broadcast"),
						"video",
						request,
						&mut TaskSet::owned(),
						&mut gate
					)
					.await
					.is_none()
			);
		}),
		_ => {
			let track = request.accept(track::Info::default().with_timescale(None));
			let dynamic = track.requests();
			let mut pending = Box::pin(track.consume().fetch_group(0, None));
			assert!(futures::poll!(pending.as_mut()).is_pending());
			let request = dynamic
				.requested_fill()
				.await
				.expect("group request")
				.expect("a live track");
			group = Some(pending);
			accepted = Some(track);
			Box::pin(
				subscriber
					.clone()
					.run_group_fetch(Path::from_static("broadcast"), "video".into(), request, None),
			)
		}
	};
	let mut work = work;
	assert!(futures::poll!(work.as_mut()).is_pending(), "{stage:?}/{version}");
	if opening {
		assert!(log.writes.lock().unwrap().is_empty());
	}
	if writing {
		assert_eq!(
			log.writes.lock().unwrap().len(),
			1,
			"{stage:?}/{version}: stalled mid-message"
		);
	}
	let expected = match cause {
		Invalidated::Retired => {
			drop(route);
			Error::Stream(crate::StreamError::Unroutable)
		}
		Invalidated::Revoked => {
			auth.ended(0, Error::Stream(crate::StreamError::Unauthorized));
			Error::Stream(crate::StreamError::Unauthorized)
		}
		Invalidated::Narrowed => {
			auth.handle().authorize(&crate::auth::Grant::default());
			Error::Stream(crate::StreamError::Unauthorized)
		}
		// The session's AUTH handler reports expiry by ending the peer's grant.
		Invalidated::Expired => {
			auth.ended(0, Error::Timeout);
			Error::Stream(crate::StreamError::Unauthorized)
		}
	};
	if let Some(track) = accepted.as_ref()
		&& !matches!(cause, Invalidated::Retired)
	{
		// The owning subscribe/linger loop observes this same gate and aborts
		// the copy before polling its standalone fetch jobs.
		let _ = track.clone().abort(expected.clone());
	}
	let done = futures::poll!(work.as_mut()).is_ready();
	let result = match group.as_mut() {
		Some(group) => futures::poll!(group.as_mut()).map(|res| res.map(|_| ())),
		None => futures::poll!(subscription.as_mut()).map(|res| res.map(|_| ())),
	};
	assert!(
		matches!(
			(&result, &expected),
			(
				Poll::Ready(Err(Error::Stream(crate::StreamError::Unroutable))),
				Error::Stream(crate::StreamError::Unroutable)
			) | (
				Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized))),
				Error::Stream(crate::StreamError::Unauthorized)
			)
		),
		"{stage:?}/{version}/{cause:?}: {result:?}"
	);
	if opening {
		assert!(done, "{stage:?}/{version}/{cause:?}: cancelled wait stayed alive");
		assert!(log.writes.lock().unwrap().is_empty());
	} else if writing {
		assert!(done, "{stage:?}/{version}/{cause:?}: cancelled write stayed alive");
		// A FIN would hand the peer a truncated message.
		assert_eq!(
			log.resets(),
			vec![crate::ietf::error::CANCELLED],
			"{stage:?}/{version}/{cause:?}"
		);
		assert!(
			!log.trail()
				.iter()
				.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish)),
			"{stage:?}/{version}/{cause:?}: finished a truncated request"
		);
		assert_eq!(
			log.stops(),
			vec![crate::ietf::error::CANCELLED],
			"{stage:?}/{version}/{cause:?}"
		);
	} else {
		assert_eq!(
			log.stops(),
			vec![crate::ietf::error::CANCELLED],
			"{stage:?}/{version}/{cause:?}"
		);
	}
	drop(work);
	if opening {
		assert_eq!(control.next_request_id(), RequestId(1), "cancelled open spends no ID");
	}
	assert!(log.closes().is_empty(), "the session stays up");
}

macro_rules! setup_wait_test {
		($name:ident, $stage:ident, [$($version:ident),+]) => {
			#[kio::test]
			async fn $name() {
				for version in [$(Version::$version),+] {
					for cause in [Invalidated::Retired, Invalidated::Revoked, Invalidated::Narrowed, Invalidated::Expired] {
						invalid_setup(SetupWait::$stage, version, cause).await;
					}
				}
			}
		};
	}

setup_wait_test!(invalid_subscribe_open_is_refused, SubscribeOpen, [Draft22, Draft23]);
setup_wait_test!(
	invalid_subscribe_write_is_refused,
	SubscribeWrite,
	[Draft18, Draft22, Draft23]
);
setup_wait_test!(invalid_status_open_is_refused, StatusOpen, [Draft22, Draft23]);
setup_wait_test!(
	invalid_status_write_is_refused,
	StatusWrite,
	[Draft18, Draft22, Draft23]
);
setup_wait_test!(invalid_status_response_is_refused, StatusResponse, [Draft22, Draft23]);
setup_wait_test!(invalid_fetch_open_is_refused, FetchOpen, [Draft22, Draft23]);
setup_wait_test!(invalid_fetch_write_is_refused, FetchWrite, [Draft18, Draft22, Draft23]);
setup_wait_test!(invalid_fetch_response_is_refused, FetchResponse, [Draft22, Draft23]);

/// The control messages that actually reached the wire, by type id.
///
/// Decoding the framing rather than scanning for a byte: a type id is one varint among
/// many, and a substring match would happily find one inside a length or a payload.
fn control_message_types(log: &crate::lite::test_transport::Log, version: Version) -> Vec<u64> {
	let writes = log.writes.lock().unwrap().clone();
	let mut buf = Decoder::new(&writes, version.into());
	let mut types = Vec::new();

	while !buf.is_empty() {
		let Ok(type_id) = buf.varint() else {
			break;
		};
		let Ok(size) = ietf::message::decode_length(&mut buf, version) else {
			break;
		};
		if buf.slice(size).is_err() {
			break;
		}
		types.push(type_id);
	}

	types
}

/// Establish a subscription on `version`, then drop its last consumer, and hand back
/// what the session recorded on the way out.
async fn cancel_a_subscription(version: Version) -> crate::lite::test_transport::Log {
	cancel_a_subscription_inner(version, false).await
}

/// Writing the UNSUBSCRIBE is not the same as delivering it. A stream that has only been
/// finished is still retransmitting, so the writer's Drop reset would discard the message
/// before the peer read it. Closing consumes the writer, which is what removes that
/// fallback, so a reset here means the cancellation never landed.
#[kio::test]
async fn cancelling_does_not_reset_away_the_unsubscribe() {
	for version in [Version::Draft22, Version::Draft23] {
		let log = cancel_a_subscription(version).await;
		assert!(
			log.resets().is_empty(),
			"{version:?}: the send side must be closed, not reset out from under the cancellation",
		);
	}
}

/// Run a draft-22 subscription to Established over a peer whose request stream takes only
/// `window` bytes. Returns the session, the running task, the track, and its first reader.
async fn update_under_window(
	window: Option<usize>,
) -> (
	crate::lite::test_transport::ScriptedSession,
	kio::clock::sim::JoinHandle<()>,
	crate::track::Consumer,
	kio::Pending<track::Subscribing>,
) {
	let version = Version::Draft22;
	let subscribe_ok = message(
		ietf::SubscribeOk::ID,
		&ietf::SubscribeOk {
			track_alias: 7,
			largest: None,
			properties: Default::default(),
		},
		version,
	);
	let mut session = crate::lite::test_transport::ScriptedSession::new(subscribe_ok);
	if let Some(window) = window {
		session = session.with_send_window(window);
	}
	let (tasks, task_set) = crate::util::TaskSet::new();
	std::mem::forget(task_set);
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
	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let track = producer.consume().track("video").unwrap();
	let first = track.subscribe(None);
	let request = dynamic.requested_track().await.expect("no track requested");
	let serving = kio::clock::sim::spawn(async move {
		let _producer = producer;
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});
	settle().await;
	(session, serving, track, first)
}

/// A REQUEST_UPDATE the peer's send window holds back part-way is still buffered when
/// PUBLISH_DONE ends the subscription, so the stream resets rather than FIN a truncated
/// update.
#[kio::test]
async fn a_stalled_update_resets_when_the_publisher_ends() {
	// The SUBSCRIBE alone, measured over an open window.
	let subscribe = {
		let (session, serving, _track, _first) = update_under_window(None).await;
		serving.abort();
		session.log.writes.lock().unwrap().len()
	};

	let (session, serving, track, _first) = update_under_window(Some(subscribe + 1)).await;
	let _raised = track
		.subscribe(track::Subscription::default().prioritized(5))
		.await
		.unwrap();
	settle().await;
	assert_eq!(
		session.log.writes.lock().unwrap().len(),
		subscribe + 1,
		"the update stalled mid-message"
	);

	session.push(&message(
		ietf::PublishDone::ID,
		&ietf::PublishDone {
			status_code: 0x2,
			stream_count: 0,
			reason_phrase: "done".into(),
		},
		Version::Draft22,
	));
	// The script push wakes nothing, so a subscription change re-polls the loop.
	let _again = track
		.subscribe(track::Subscription::default().prioritized(7))
		.await
		.unwrap();
	// Past the grace PUBLISH_DONE waits out for its data streams; the copy then lingers.
	kio::clock::sleep(crate::ledger::GRACE * 2).await;
	assert_eq!(session.log.resets(), vec![crate::ietf::error::CANCELLED]);
	assert!(
		!session
			.log
			.trail()
			.iter()
			.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Finish)),
		"finished a truncated update"
	);
	serving.abort();
}

/// When `conflict` is set, an alias-7 binding for the same full track name is seeded
/// first, so the subscription under test loses the race to bind it.
async fn cancel_a_subscription_inner(version: Version, conflict: bool) -> crate::lite::test_transport::Log {
	// A peer that accepts the subscription, binding alias 7, then says nothing more.
	let subscribe_ok = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			version,
		);
		writer.varint(ietf::SubscribeOk::ID).await.unwrap();
		writer
			.encode(&ietf::SubscribeOk {
				track_alias: 7,
				largest: None,
				properties: Default::default(),
			})
			.await
			.unwrap();

		log.writes.lock().unwrap().clone()
	};

	let session = crate::lite::test_transport::ScriptedSession::new(subscribe_ok);
	let log = session.log.clone();

	let (tasks, _task_set) = crate::util::TaskSet::new();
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

	if conflict {
		let holder = RequestId(999);
		let mut state = subscriber.state.lock();
		state.subscribes.insert(
			holder,
			TrackState {
				alias: Some(7),
				..TrackState::new(
					track::Producer::new(
						std::sync::Arc::new(crate::broadcast::Info::default()),
						"video",
						crate::track::Info::timed(),
					),
					Path::from_static("broadcast"),
					kio::Producer::new(Fill::Done),
				)
			},
		);
		insert_track_alias(&state.aliases, 7, holder).unwrap();
	}

	// A consumer asking for a track is what dispatches a request to the session.
	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let subscription = track.subscribe(None);

	let request = dynamic.requested_track().await.expect("no track requested");

	// A handle on the same state the spawned task mutates, so the test can prove the
	// subscription reached Established rather than assume it.
	let probe = subscriber.clone();

	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});

	// Let the SUBSCRIBE go out and the SUBSCRIBE_OK come back, so the subscription is
	// Established when we walk away from it.
	settle().await;

	// Without this the test would still pass if SUBSCRIBE_OK never landed, and it would
	// then be asserting against a subscription that was never established.
	assert!(
		matches!(probe.state.lock().aliases.read().map.get(&7), Some(Alias::Active(_))),
		"{version:?}: alias 7 must be bound before we cancel",
	);

	// The last consumer leaves: nothing wants this track any more. The upstream
	// subscription is cancelled at once, and the copy lingers for a returning reader.
	drop(subscription);
	drop(track);
	drop(consumer);

	kio::clock::timeout(crate::track::IDLE_LINGER * 2, serving)
		.await
		.expect("run_subscribe did not finish")
		.unwrap();

	log
}

/// Establish a draft-22 subscription against a SUBSCRIBE_OK carrying `largest`, and
/// report whether a fill is still outstanding once it is accepted.
async fn fill_after_subscribe_ok(largest: Option<ietf::Location>, priority: Option<u8>) -> bool {
	let version = Version::Draft22;

	let subscribe_ok = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			version,
		);
		writer.varint(ietf::SubscribeOk::ID).await.unwrap();
		writer
			.encode(&ietf::SubscribeOk {
				track_alias: 7,
				largest,
				properties: ietf::Properties {
					priority,
					..Default::default()
				},
			})
			.await
			.unwrap();

		log.writes.lock().unwrap().clone()
	};

	let session = crate::lite::test_transport::ScriptedSession::new(subscribe_ok);
	let (tasks, _task_set) = crate::util::TaskSet::new();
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

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let _subscription = track.subscribe(None);
	let request = dynamic.requested_track().await.expect("no track requested");

	let probe = subscriber.clone();
	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});

	settle().await;

	let outstanding = {
		let state = probe.state.lock();
		let track = state
			.subscribes
			.values()
			.next()
			.expect("the subscription is registered");
		assert_eq!(
			track.producer.as_ref().unwrap().publisher_priority(),
			// An omitted priority is the drafts' 128, one step below the unset 127.
			priority.map_or(-1, super::super::priority::from_wire),
			"SUBSCRIBE_OK priority must be committed before alias registration"
		);
		// The answer's largest is known before any group arrives.
		assert_eq!(
			track.producer.as_ref().unwrap().largest(),
			largest.map(|largest| track::Position {
				group: largest.group,
				frame: 0,
			}),
			"only the group carries over, since Object IDs are not frame ordinals"
		);
		let fill = track.fill.read();
		fill.outstanding()
	};

	serving.abort();
	outstanding
}

/// A control message as the peer writes it: type id, then the length-prefixed body.
fn message<'m, M: Message<'m>>(id: u64, msg: &M, version: Version) -> Vec<u8> {
	use crate::coding::Encode as _;
	let mut buf = Vec::new();
	crate::coding::Encoder::new(&mut buf, version.into())
		.varint(id)
		.unwrap();
	msg.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
		.unwrap();
	buf
}

/// Serve the front's request on its wake, before the requesting call can return.
/// A peer that refuses TRACK_STATUS must still receive SUBSCRIBE for a catalog reader.
#[kio::test]
async fn a_catalog_subscription_never_requests_track_status() {
	use std::sync::{Arc, Mutex};
	use std::task::{Context, Wake, Waker};

	struct Peer {
		version: Version,
		dynamic: Mutex<Option<broadcast::Requests>>,
		park: Mutex<kio::Park>,
		log: Mutex<Option<crate::lite::test_transport::Log>>,
	}
	impl Wake for Peer {
		fn wake(self: Arc<Self>) {
			self.wake_by_ref();
		}
		fn wake_by_ref(self: &Arc<Self>) {
			let (dynamic, request) = {
				let mut dynamic = self.dynamic.lock().unwrap();
				let Some(serving) = dynamic.as_mut() else { return };
				let mut park = self.park.lock().unwrap();
				let waker = Waker::from(self.clone());
				let Poll::Ready(Ok(request)) = park.poll(&Context::from_waker(&waker), |waiter| {
					serving.poll_requested_track(waiter)
				}) else {
					return;
				};
				(dynamic.take().unwrap(), request)
			};
			let version = self.version;
			// The subscriber chooses its wire request from this snapshot. Answer a
			// TRACK_STATUS with the undefined code used by the refusing peer.
			let answer = if request.subscription().is_none() {
				message(
					ietf::RequestError::ID,
					&ietf::RequestError {
						error_code: u32::MAX.into(),
						reason_phrase: "TRACK_STATUS is refused".into(),
						retry_interval: 0,
					},
					version,
				)
			} else {
				message(
					ietf::SubscribeOk::ID,
					&ietf::SubscribeOk {
						track_alias: 7,
						largest: None,
						properties: Default::default(),
					},
					version,
				)
			};
			let session = crate::lite::test_transport::ScriptedSession::new(answer);
			*self.log.lock().unwrap() = Some(session.log.clone());
			let mut serving = Box::pin(async move {
				let (tasks, _task_set) = crate::util::TaskSet::new();
				let mut subscriber = Subscriber::new(
					crate::clock::sim(),
					crate::driver::Transport::new(session.clone()),
					crate::origin::Config::new(std::num::NonZeroU64::new(2).unwrap()).produce(),
					Control::new(false),
					crate::NodeId::TEST_PEER,
					peer::PeerSetup::declared(peer::Peer::default()),
					crate::Hop::new(2).unwrap(),
					None,
					version,
					tasks,
					Default::default(),
				);
				subscriber
					.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
					.await;
			});
			// Run the request classification before the front can add demand after
			// its query. The simulator takes over only once the wire work parks.
			if std::future::Future::poll(serving.as_mut(), &mut Context::from_waker(Waker::noop())).is_pending() {
				drop(kio::clock::sim::spawn(serving));
			}
		}
	}

	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let source = origin.route("broadcast", Default::default()).unwrap();
		let resolved = origin.consume().request("broadcast", None).await.unwrap();
		let peer = Arc::new(Peer {
			version,
			dynamic: Mutex::new(Some(source.broadcast().requests())),
			park: Default::default(),
			log: Default::default(),
		});
		peer.wake_by_ref();
		let result = resolved.track("catalog").unwrap().subscribe(None).await;
		let log = peer.log.lock().unwrap();
		assert_eq!(
			control_message_types(log.as_ref().expect("the front asked its source"), version),
			[ietf::Subscribe::ID],
			"{version}: a subscribing reader sent TRACK_STATUS"
		);
		assert!(result.is_ok(), "{version}: the catalog reader was refused");
	}
}

/// What a fetch-only read of group `group` learns of its track when the peer answers its
/// TRACK_STATUS with `status` and its FETCH with `fetch_ok`, or a timeout while it waits.
async fn learned_info(
	version: Version,
	group: u64,
	status: Vec<u8>,
	fetch_ok: Vec<u8>,
) -> Result<Result<crate::track::Info, Error>, kio::clock::Elapsed> {
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![status, fetch_ok]);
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
	);

	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	let mut fetch = Box::pin(track.fetch_group(group, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	let request = dynamic.requested_track().await.expect("no track requested");
	let mut running = subscriber;
	let _serving = kio::clock::sim::spawn(async move {
		running
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await
	});
	kio::clock::timeout(Duration::from_secs(1), track.info()).await
}

/// A TRACK_STATUS_OK describing a track we cannot process refuses it for good: no FETCH_OK
/// that leaves the property out gets to accept it instead.
#[kio::test]
async fn a_track_status_ok_we_cannot_process_stays_refused() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		// Compressed, while the peer never negotiated the extension.
		let status_ok = message(
			ietf::TrackStatusOk::ID,
			&ietf::TrackStatusOk {
				largest: None,
				properties: ietf::Properties {
					compress: true,
					..Default::default()
				},
			},
			version,
		);
		// A fetch sent alongside, whose answer leaves the property out.
		let fetch_ok = message(
			ietf::FetchOk::ID,
			&ietf::FetchOk {
				end_of_track: false,
				end_location: ietf::Location { group: 0, object: 0 },
				largest: None,
				properties: Default::default(),
			},
			version,
		);
		let info = learned_info(version, 0, status_ok, fetch_ok).await;
		assert!(
			matches!(info, Ok(Err(Error::Stream(crate::StreamError::NotSupported)))),
			"{version}: the track was not refused: {info:?}"
		);
	}
}

/// Only the peer's refusal falls back to a FETCH_OK: a reply that is no answer to
/// TRACK_STATUS fails the read with it, whatever the fetch says.
#[kio::test]
async fn an_unreadable_track_status_reply_is_not_answered_by_fetch_ok() {
	let version = Version::Draft22;
	let fetch_ok = message(
		ietf::FetchOk::ID,
		&ietf::FetchOk {
			end_of_track: false,
			end_location: ietf::Location { group: 0, object: 0 },
			largest: None,
			properties: Default::default(),
		},
		version,
	);
	// A FETCH_OK on the TRACK_STATUS stream answers nothing it asked.
	let info = learned_info(version, 0, fetch_ok.clone(), fetch_ok.clone()).await;
	assert!(
		matches!(info, Ok(Err(Error::UnexpectedMessage))),
		"the reply was not refused: {info:?}"
	);

	// Nor does a REQUEST_ERROR with bytes past its fields.
	let refusal = message(
		ietf::RequestError::ID,
		&ietf::RequestError {
			error_code: 3,
			reason_phrase: "TRACK_STATUS is not supported".into(),
			retry_interval: 0,
		},
		version,
	);
	let mut decoder = Decoder::new(&refusal[1..], version.into());
	let size = super::super::message::decode_length(&mut decoder, version).unwrap();
	let mut trailing = vec![refusal[0]];
	match version.varint_length() {
		true => crate::coding::Encoder::new(&mut trailing, version.into())
			.varint(size as u64 + 1)
			.unwrap(),
		false => trailing.extend_from_slice(&u16::try_from(size + 1).unwrap().to_be_bytes()),
	}
	trailing.extend_from_slice(&refusal[refusal.len() - size..]);
	trailing.push(0);
	let info = learned_info(version, 0, trailing, fetch_ok).await;
	assert!(
		matches!(info, Ok(Err(Error::Decode(_)))),
		"the reply was not refused: {info:?}"
	);
}

/// A FETCH_OK whose end lies outside what the FETCH asked for describes no track: the
/// session closes on it instead of accepting the track from it.
#[kio::test]
async fn a_fetch_ok_outside_its_request_describes_no_track() {
	let version = Version::Draft23;
	let refused = message(
		ietf::RequestError::ID,
		&ietf::RequestError {
			error_code: 3,
			reason_phrase: "TRACK_STATUS is not supported".into(),
			retry_interval: 0,
		},
		version,
	);
	// Asked for group 4; the answer claims to end in group 9.
	let fetch_ok = message(
		ietf::FetchOk::id(version),
		&ietf::FetchOk {
			end_of_track: false,
			end_location: ietf::Location { group: 9, object: 0 },
			largest: Some(ietf::Location { group: 9, object: 0 }),
			properties: Default::default(),
		},
		version,
	);
	let info = learned_info(version, 4, refused, fetch_ok).await;
	assert!(matches!(info, Ok(Err(_))), "the track was accepted: {info:?}");
}

/// Query-only and fetch-only demand fail with the peer's TRACK_STATUS refusal,
/// including NOT_SUPPORTED and undefined codes, without opening a subscription.
/// A fetch still goes out, as its FETCH_OK would tell the track, and is refused too.
#[kio::test]
async fn a_refused_track_status_never_subscribes() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for code in [3, u64::from(u32::MAX)] {
			for fetching in [false, true] {
				let refused = message(
					ietf::RequestError::ID,
					&ietf::RequestError {
						error_code: code,
						reason_phrase: "TRACK_STATUS is refused".into(),
						retry_interval: 0,
					},
					version,
				);
				// The FETCH is refused alike.
				let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![refused.clone(), refused]);
				let log = session.log.clone();
				let (tasks, _task_set) = crate::util::TaskSet::new();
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

				let producer = crate::broadcast::Info::default().produce();
				let mut dynamic = producer.requests();
				let consumer = producer.consume();
				let track = consumer.track("video").unwrap();
				let mut pending = Box::pin(async {
					if fetching {
						track.fetch_group(0, None).await.map(|_| ())
					} else {
						track.info().await.map(|_| ())
					}
				});
				assert!(futures::poll!(pending.as_mut()).is_pending());
				let request = dynamic.requested_track().await.expect("no track requested");
				// Ends once the refused status and the fetch sent alongside are done with.
				subscriber
					.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
					.await;
				match pending.await.expect_err("TRACK_STATUS was refused") {
					Error::Stream(crate::StreamError::NotSupported) => assert_eq!(code, 3),
					Error::Remote(value) => assert_eq!(u64::from(value), code),
					err => panic!("{version}, fetching: {fetching}: wrong refusal: {err:?}"),
				}
				let sent: &[u64] = match fetching {
					true => &[ietf::TrackStatus::ID, ietf::Fetch::ID],
					false => &[ietf::TrackStatus::ID],
				};
				assert_eq!(control_message_types(&log, version), sent, "{version}");
			}
		}
	}
}

/// A copy that already knows its track, here from TRACK_STATUS_OK, opts out of the
/// properties when a subscriber returns only if the track is untimed: a publisher stamps
/// objects only for a subscriber that took the TIMESCALE.
#[kio::test]
async fn a_resumed_subscribe_opts_out_only_when_untimed() {
	let declared = Timescale::new(90_000).unwrap();
	for (version, timed) in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23]
		.into_iter()
		.flat_map(|version| [(version, true), (version, false)])
	{
		// Draft 18's SUBSCRIBE cannot opt out.
		let wanted = timed || !ietf::Filter::is_draft20(version);
		let declares = |yes: bool| ietf::Properties {
			timescale: yes.then_some(declared),
			..Default::default()
		};
		let status_ok = message(
			ietf::TrackStatusOk::ID,
			&ietf::TrackStatusOk {
				largest: Some(ietf::Location { group: 3, object: 42 }),
				properties: declares(timed),
			},
			version,
		);
		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![
			status_ok,
			// Empty when opted out, which an untimed track's would be anyway.
			message(
				ietf::SubscribeOk::ID,
				&ietf::SubscribeOk {
					track_alias: 7,
					largest: None,
					properties: declares(timed),
				},
				version,
			),
		]);
		let log = session.log.clone();
		let (tasks, _task_set) = crate::util::TaskSet::new();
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

		let producer = crate::broadcast::Info::default().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let track = consumer.track("video").unwrap();
		// Demand with nobody subscribing learns the track from TRACK_STATUS.
		let mut query = std::pin::pin!(track.info());
		assert!(futures::poll!(query.as_mut()).is_pending());
		let request = dynamic.requested_track().await.expect("no track requested");

		let probe = subscriber.clone();
		let serving = kio::clock::sim::spawn(async move {
			subscriber
				.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
				.await;
		});
		settle().await;
		assert_eq!(
			track.reported_object(),
			Some((3, 42)),
			"{version}: status Largest survives on a fetch-only copy"
		);
		let _subscription = track.subscribe(None);
		settle().await;

		let writes = log.writes.lock().unwrap().clone();
		let mut buf = Decoder::new(&writes, version.into());
		let mut subscribes = Vec::new();
		while !buf.is_empty() {
			let type_id = buf.varint().unwrap();
			let size = ietf::message::decode_length(&mut buf, version).unwrap();
			let mut body = Decoder::new(buf.slice(size).unwrap(), version.into());
			if type_id == ietf::Subscribe::ID {
				subscribes.push(ietf::Subscribe::decode_msg(&mut body, version).unwrap());
			}
		}
		assert_eq!(
			subscribes.len(),
			1,
			"{version} timed={timed}: the returning subscriber subscribes"
		);
		assert_eq!(
			subscribes[0].properties_wanted, wanted,
			"{version} timed={timed}: only the TIMESCALE opts the objects into timestamps"
		);

		let timescale = probe
			.state
			.lock()
			.subscribes
			.values()
			.next()
			.expect("the subscription is registered")
			.timing;
		assert_eq!(
			timescale,
			timed.then_some(declared),
			"{version} timed={timed}: the copy reads objects in the units it learned"
		);
		serving.abort();
	}
}

/// A lingering copy's fetches keep going while a returning subscriber's SUBSCRIBE awaits
/// its answer: a reader leaving cancels its FETCH then, not once the answer arrives.
#[kio::test]
async fn a_resubscribe_keeps_driving_the_lingering_fetches() {
	let version = Version::Draft22;
	let status_ok = message(
		ietf::TrackStatusOk::ID,
		&ietf::TrackStatusOk {
			largest: Some(ietf::Location { group: 3, object: 42 }),
			properties: Default::default(),
		},
		version,
	);
	// Neither the FETCH nor the SUBSCRIBE is ever answered.
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![status_ok]);
	let log = session.log.clone();
	let (tasks, _task_set) = crate::util::TaskSet::new();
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
	let producer = crate::broadcast::Info::default().produce();
	let mut dynamic = producer.requests();
	let consumer = producer.consume();
	let track = consumer.track("video").unwrap();
	// Demand with nobody subscribing learns the track from TRACK_STATUS, then lingers.
	let mut query = std::pin::pin!(track.info());
	assert!(futures::poll!(query.as_mut()).is_pending());
	let request = dynamic.requested_track().await.expect("no track requested");
	let serving = kio::clock::sim::spawn(async move {
		subscriber
			.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
			.await;
	});
	settle().await;

	let mut fetch = Box::pin(track.fetch_group(2, None));
	assert!(futures::poll!(fetch.as_mut()).is_pending());
	settle().await;
	let _subscription = track.subscribe(None);
	settle().await;
	let requests = |id| {
		let writes = log.writes.lock().unwrap().clone();
		let mut buf = Decoder::new(&writes, version.into());
		let mut count = 0;
		while !buf.is_empty() {
			let type_id = buf.varint().unwrap();
			let size = ietf::message::decode_length(&mut buf, version).unwrap();
			buf.slice(size).unwrap();
			count += usize::from(type_id == id);
		}
		count
	};
	assert_eq!(requests(ietf::Fetch::ID), 1, "the miss FETCHed while lingering");
	assert_eq!(requests(ietf::Subscribe::ID), 1, "the returning subscriber subscribed");

	let stops = log.stops().len();
	drop(fetch);
	settle().await;
	assert!(
		log.stops().len() > stops,
		"the abandoned FETCH is cancelled while SUBSCRIBE awaits its answer"
	);
	serving.abort();
}

/// A lingering copy serves a history read spanning several groups with one range FETCH, as
/// it does one group, without resuming its subscription.
#[kio::test]
async fn a_lingering_copy_fetches_a_multi_group_history_read() {
	let version = Version::Draft22;
	let status_ok = message(
		ietf::TrackStatusOk::ID,
		&ietf::TrackStatusOk {
			largest: Some(ietf::Location { group: 3, object: 42 }),
			properties: Default::default(),
		},
		version,
	);
	for end in [0, 2] {
		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![status_ok.clone()]);
		let log = session.log.clone();
		let (tasks, _task_set) = crate::util::TaskSet::new();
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
		let producer = crate::broadcast::Info::default().produce();
		let mut dynamic = producer.requests();
		let consumer = producer.consume();
		let track = consumer.track("video").unwrap();
		let mut query = std::pin::pin!(track.info());
		assert!(futures::poll!(query.as_mut()).is_pending());
		let request = dynamic.requested_track().await.expect("no track requested");
		let serving = kio::clock::sim::spawn(async move {
			subscriber
				.run_subscribe(Path::from_static("broadcast"), dynamic, None, request)
				.await;
		});
		settle().await;

		let reader = track.clone();
		let reading = kio::clock::sim::spawn(async move {
			let subscription = reader.subscribe(track::Subscription {
				history: true,
				placed: [(0, 0)].into(),
				ranges: vec![track::Range {
					start: track::Start::Time(0),
					end: Some(end),
					..Default::default()
				}],
				..Default::default()
			});
			let mut ordered = subscription.await.expect("the history read opens").ordered();
			let _ = kio::wait(|waiter| ordered.poll_next_group(waiter)).await;
		});
		settle().await;
		let writes = log.writes.lock().unwrap().clone();
		let mut buf = Decoder::new(&writes, version.into());
		let mut sent = Vec::new();
		while !buf.is_empty() {
			let type_id = buf.varint().unwrap();
			let size = ietf::message::decode_length(&mut buf, version).unwrap();
			let body = buf.slice(size).unwrap();
			if type_id == ietf::Fetch::ID {
				let mut body = Decoder::new(body, version.into());
				sent.push(ietf::Fetch::decode_msg(&mut body, version).unwrap().fetch_type);
			}
			assert_ne!(
				type_id,
				ietf::Subscribe::ID,
				"a history read through group {end} subscribed"
			);
		}
		let [FetchType::Filtered { filter, .. }] = sent.as_slice() else {
			panic!("a history read through group {end} sent {sent:?}");
		};
		assert_eq!(
			*filter,
			Filter::Absolute {
				start: ietf::Location { group: 0, object: 0 },
				end: Some(ietf::EndLocation {
					group: end,
					object: None
				}),
			},
			"a history read through group {end} asks its range in one FETCH"
		);
		reading.abort();
		serving.abort();
	}
}

/// The publisher opens no fetch stream for an empty range, so a fill against a track
/// with no content is owed nothing. Leaving it outstanding would withhold every later
/// group behind a head that is never coming.
#[kio::test]
async fn an_empty_track_settles_the_fill() {
	assert!(
		!fill_after_subscribe_ok(None, Some(37)).await,
		"no LARGEST_OBJECT means no content, so no fill is owed"
	);
}

/// A track with content does owe one, so the fill stays outstanding until its fetch
/// stream arrives.
#[kio::test]
async fn a_track_with_content_still_awaits_its_fill() {
	assert!(
		fill_after_subscribe_ok(Some(ietf::Location { group: 3, object: 4 }), Some(37)).await,
		"a fetch stream is still owed"
	);
}

#[kio::test]
async fn an_older_peer_without_priority_property_uses_wire_default() {
	assert!(!fill_after_subscribe_ok(None, None).await);
}

/// Tombstones are bounded: a session churning through subscriptions must not
/// accumulate one entry per alias it ever used.
#[test]
fn retired_aliases_are_capped() {
	let aliases = TrackAliases::default();

	for i in 0..(RETIRED_ALIAS_CAPACITY as u64 + 10) {
		insert_track_alias(&aliases, i, RequestId(i)).unwrap();
		retire_track_alias(&aliases, i, RequestId(i), &Path::default(), "track");
	}

	let table = aliases.read();
	assert_eq!(table.retired.len(), RETIRED_ALIAS_CAPACITY);
	assert_eq!(table.map.len(), RETIRED_ALIAS_CAPACITY);
	assert!(!table.map.contains_key(&0), "the oldest tombstone is forgotten first");
}

/// A namespace past the session's cap closes the session with TOO_MANY_REQUESTS, a
/// repeat of a held namespace costs nothing, and a retraction frees its slot.
#[kio::test]
async fn namespaces_past_the_cap_close_the_session() {
	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let log = session.log.clone();
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);
	subscriber.announces = crate::session::Slots::new(1);

	let advert = |subscriber: &Subscriber| subscriber.route(None, &cluster::Peer::default()).expect("route");
	let a = crate::Path::from_static("a");
	let b = crate::Path::from_static("b");
	let (first, repeat, over, last) = (
		advert(&subscriber),
		advert(&subscriber),
		advert(&subscriber),
		advert(&subscriber),
	);
	let first = subscriber
		.start_announce(a.clone(), first, Admit::Session(None))
		.unwrap();
	let repeat = subscriber
		.start_announce(a.clone(), repeat, Admit::Session(None))
		.unwrap();
	assert!(matches!(
		subscriber.start_announce(b.clone(), over, Admit::Session(None)),
		Err(Error::TooManyRequests)
	));
	assert_eq!(
		log.closes(),
		vec![(
			crate::SessionError::TooManyRequests.to_code(),
			"too many announcements".to_string()
		)]
	);

	subscriber.stop_announce(a.clone(), first, false, true).unwrap();
	subscriber.stop_announce(a, repeat, false, true).unwrap();
	subscriber.start_announce(b, last, Admit::Session(None)).unwrap();
}

/// A namespace above several prefixes of the origin's scope takes a slot at each, gives them all
/// back as it ends, and takes none when they run past the cap.
#[kio::test]
async fn a_namespace_takes_a_slot_at_each_place() {
	let mut subscriber = subscriber_with_tracks(&[]);
	let prefixes = (["r/a", "r/b", "r/c"].into_iter())
		.map(|prefix| crate::Prefix::try_from(prefix).unwrap())
		.collect();
	subscriber.origin = subscriber.origin.scope("", &prefixes).unwrap();
	subscriber.announces = crate::session::Slots::new(3);
	let advert = |subscriber: &Subscriber| subscriber.route(None, &cluster::Peer::default()).unwrap();
	let path = crate::Path::from_static("r");

	let first = advert(&subscriber);
	let id = (subscriber.start_announce(path.clone(), first, Admit::Session(None))).unwrap();
	assert_eq!(subscriber.announces.available(), 0);
	subscriber.stop_announce(path.clone(), id, false, true).unwrap();
	assert_eq!(subscriber.announces.available(), 3);

	subscriber.announces = crate::session::Slots::new(2);
	let over = advert(&subscriber);
	assert!(matches!(
		subscriber.start_announce(path, over, Admit::Session(None)),
		Err(Error::TooManyRequests)
	));
	assert_eq!(subscriber.announces.available(), 2);
}

/// A limit moving from one namespace to another gives back the places of the first before the
/// other takes its own, whether the other was held back or arrives before anything saw the change.
#[kio::test]
async fn a_moved_limit_gives_back_slots_before_taking_them() {
	let mut subscriber = subscriber_with_tracks(&[]);
	let prefixes = (["a/1", "a/2", "b/1", "b/2"].into_iter())
		.map(|prefix| crate::Prefix::try_from(prefix).unwrap())
		.collect();
	subscriber.origin = subscriber.origin.scope("", &prefixes).unwrap();
	subscriber.announces = crate::session::Slots::new(3);
	let auth = subscriber.auth.clone();
	let authorize = |prefix: &str| {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefix::try_from(prefix).unwrap().into();
		auth.handle().authorize(&grant);
	};
	let advert = |subscriber: &Subscriber| subscriber.route(None, &cluster::Peer::default()).unwrap();
	let attached = |subscriber: &Subscriber| {
		let state = subscriber.state.lock();
		let mut attached: Vec<_> = (state.broadcasts.iter())
			.filter(|(_, entry)| entry.dynamic.is_some())
			.map(|(path, _)| path.to_string())
			.collect();
		attached.sort();
		attached
	};

	authorize("a");
	let a = advert(&subscriber);
	(subscriber.start_announce(crate::Path::from_static("a"), a, Admit::Session(None))).unwrap();
	assert_eq!(subscriber.announces.available(), 1);

	// `b` arrives under the new limit, before the task following it runs.
	authorize("b");
	let b = advert(&subscriber);
	(subscriber.start_announce(crate::Path::from_static("b"), b, Admit::Session(None))).unwrap();
	assert_eq!(attached(&subscriber), ["b"]);
	assert_eq!(subscriber.announces.available(), 0);

	let mut epoch = 0;
	for prefix in ["a", "b", "a"] {
		authorize(prefix);
		assert!(subscriber.poll_limit(&mut epoch, &kio::Waiter::noop()).is_pending());
		assert_eq!(attached(&subscriber), [prefix]);
		assert_eq!(subscriber.announces.available(), 0);
	}
}

/// Changing liveness touches only the active route, and withdrawing a newer advert
/// restores the older one at the current liveness.
#[kio::test]
async fn a_restored_advert_takes_the_routes_current_liveness() {
	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);
	let advert = |subscriber: &Subscriber| subscriber.route(None, &cluster::Peer::default()).expect("route");
	let a = crate::Path::from_static("a");
	subscriber
		.start_announce(a.clone(), advert(&subscriber), Admit::Session(None))
		.unwrap();
	let original = subscriber.state.lock().broadcasts[&a].adverts.clone();
	subscriber.drain_route(&a, true);
	assert_eq!(subscriber.state.lock().broadcasts[&a].adverts, original);
	for draining in [true, false] {
		let mut newer = advert(&subscriber);
		newer.route.cost = crate::origin::Cost::new(10);
		let newer = subscriber
			.start_announce(a.clone(), newer, Admit::Session(None))
			.unwrap();
		subscriber.drain_route(&a, draining);
		subscriber.stop_announce(a.clone(), newer, false, false).unwrap();

		let state = subscriber.state.lock();
		assert_eq!(state.broadcasts[&a].route.cost, original[0].1.cost);
		assert_eq!(state.broadcasts[&a].route.draining, draining);
	}
}

/// A namespace advertised while the peer was stale, which is heard again before the
/// route's run next looks, is undrained by that pass though the run saw no change.
#[kio::test]
async fn an_advert_attached_mid_flip_follows_the_signal() {
	use crate::transport::Liveness;

	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);
	let liveness = kio::Producer::new(Liveness::Live);
	subscriber.draining = crate::goaway::Draining::new(Default::default(), Some(liveness.consume()));
	let set = |now: Liveness| *liveness.write().ok().expect("a consumer") = now;

	let advert = |subscriber: &Subscriber| subscriber.route(None, &cluster::Peer::default()).expect("route");
	let a = crate::Path::from_static("a");
	let (older, newer) = (advert(&subscriber), advert(&subscriber));
	subscriber
		.start_announce(a.clone(), older, Admit::Session(None))
		.unwrap();
	let generation = subscriber.state.lock().broadcasts[&a].generation;
	let mut run = RunRoute::new(subscriber.clone(), a.clone(), generation);
	let _ = run.poll_requested(&kio::Waiter::noop());

	set(Liveness::Stale);
	subscriber
		.start_announce(a.clone(), newer, Admit::Session(None))
		.unwrap();
	assert!(subscriber.state.lock().broadcasts[&a].route.draining);
	set(Liveness::Live);
	let _ = run.poll_requested(&kio::Waiter::noop());

	assert!(
		!subscriber.state.lock().broadcasts[&a].route.draining,
		"the advert kept the drain it sampled"
	);
}

/// moq-transport carries no hop ids, so a peer's broadcasts are marked
/// anonymous (hop 0). An identity assigned via `Client::with_peer_node` is
/// stored as `via` for split-horizon and never written into the chain.
#[kio::test]
async fn assigned_peer_hop_attributes_announces() {
	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let assigned = crate::Hop::new(777).unwrap();

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::new(assigned.id()).unwrap(),
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);

	let advert = subscriber.route(None, &cluster::Peer::default()).expect("route");
	subscriber
		.start_announce(crate::Path::from_static("room/host"), advert, Admit::Session(None))
		.unwrap();

	let mut announced = consumer.routes();
	let route = announced.expect_next_active("room/host").await;
	let hops: Vec<_> = route.hops.iter().copied().collect();
	assert_eq!(hops, vec![crate::Hop::UNKNOWN]);
	assert!(route.is_anonymous());

	let mut hidden = consumer.excluding(assigned).routes();
	hidden.assert_next_wait();
}

/// Both directions of a sync target point at one relay, which has no way to tell
/// our two connections apart on a wire with no hop ids and so offers our own
/// broadcast back to us. That reflection must not look like a rival publisher
/// claiming the path: taking it over would leave only a route we refuse to
/// advertise back to the peer, and the publish direction would withdraw the
/// announce it just made.
#[kio::test]
async fn reflected_announce_does_not_evict_the_source_we_publish() {
	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let peer = crate::Hop::new(777).unwrap();
	let self_origin = crate::Hop::new(1).unwrap();

	let origin = crate::origin::Config::from(self_origin).produce();
	let consumer = origin.consume();
	let mut announced = consumer.routes();

	// The publish direction: an origin handle scoped to the peer, which is what
	// `Client::with_peer_node` hands the publisher. Holding its announce stream
	// is what records that the peer has been offered these paths.
	let mut publishing = consumer.clone().excluding(peer).routes();

	// What we are publishing to the peer: a real upstream route.
	let upstream = crate::Hops::try_from(vec![crate::Hop::new(7).unwrap()]).unwrap();
	let _source = origin
		.forward("room/host", crate::origin::RouteInfo::new().with_hops(upstream.clone()))
		.unwrap();
	announced.expect_next_active("room/host").await;
	let _advertised = publishing.expect_next_active("room/host").await;

	// The peer reflects it back over the subscribe direction, which carries no
	// hop chain of its own.
	let (tasks, _task_set) = crate::util::TaskSet::new();
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::new(peer.id()).unwrap(),
		peer::PeerSetup::default(),
		self_origin,
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);
	let advert = subscriber.route(None, &cluster::Peer::default()).expect("route");
	subscriber
		.start_announce(crate::Path::from_static("room/host"), advert, Admit::Session(None))
		.unwrap();

	// No announce churn: the upstream route stays the best one, on both cursors.
	announced.assert_next_wait();
	publishing.assert_next_wait();
	let route = routed_now(&consumer, "room/host").expect("still routed");
	assert_eq!(route.hops, upstream);
}

/// Two sessions assigned the same identity announce the same anonymous chain.
/// Under another identity the fresh session is another source, so consumers restart
/// once, and retracting the stale session leaves the fresh route standing quietly.
#[kio::test]
async fn reconnecting_peer_restarts_the_route() {
	let peer = crate::Hop::new(777).unwrap();
	let self_origin = crate::Hop::new(1).unwrap();

	let origin = crate::origin::Config::from(self_origin).produce();
	let consumer = origin.consume();
	let mut announced = consumer.routes();

	let connect = || {
		let (tasks, task_set) = crate::util::TaskSet::new();
		std::mem::forget(task_set);
		let mut subscriber = Subscriber::new(
			crate::clock::sim(),
			crate::driver::Transport::new(crate::lite::test_transport::SinkSession::new(Default::default())),
			origin.clone(),
			Control::new(false),
			crate::NodeId::new(peer.id()).unwrap(),
			peer::PeerSetup::default(),
			self_origin,
			None,
			Version::Draft18,
			tasks,
			Default::default(),
		);
		let advert = subscriber.route(None, &cluster::Peer::default()).expect("route");
		subscriber
			.start_announce(crate::Path::from_static("room/host"), advert, Admit::Session(None))
			.unwrap();
		subscriber
	};

	let first = connect();
	kio::clock::sim::yield_now().await;
	announced.expect_next_active("room/host").await;

	// The peer reconnects before the old session is retired: an identical route
	// from the fresh session wins at once, as another source.
	let _second = connect();
	kio::clock::sim::yield_now().await;
	announced.expect_next_restarted("room/host").await;
	announced.assert_next_wait();

	// Neither route is offered back to the peer they both came from.
	consumer.clone().excluding(peer).routes().assert_next_wait();

	// The stale session finally retracting leaves the fresh route standing.
	drop(first);
	kio::clock::sim::yield_now().await;
	announced.assert_next_wait();
	assert!(routed_now(&consumer, "room/host").is_some());
}

fn cluster_subscriber(self_origin: crate::Hop) -> (Subscriber, crate::origin::Producer) {
	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let origin = crate::origin::Config::from(self_origin).produce();
	let (tasks, task_set) = crate::util::TaskSet::new();
	// The set only drains announce-serving tasks; the tests here drive the model
	// directly, so leaking it keeps the handles alive without a spawner.
	std::mem::forget(task_set);

	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.clone(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		self_origin,
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);
	(subscriber, origin)
}

/// The current best route covering `path`, if any (synchronous peek).
fn routed_now(consumer: &crate::origin::Consumer, path: &str) -> Option<crate::origin::RouteInfo> {
	use futures::FutureExt;
	match consumer.path_routes(path).ok()?.next().now_or_never()?? {
		crate::origin::RouteEvent {
			kind: crate::origin::RouteKind::End | crate::origin::RouteKind::Offline,
			..
		} => None,
		crate::origin::RouteEvent {
			kind: crate::origin::RouteKind::Start | crate::origin::RouteKind::Update | crate::origin::RouteKind::Restart,
			announce,
		} => Some(announce.route),
	}
}

fn hop_path(ids: &[u64]) -> cluster::HopPath {
	let hops = ids.iter().map(|&id| crate::Hop::new(id).unwrap()).collect::<Vec<_>>();
	cluster::HopPath::new(crate::Hops::try_from(hops).unwrap())
}

/// A negotiated advertisement carries the whole path and its accumulated cost, and
/// the receiving relay charges its own link on top (saturating, so an absurd
/// upstream value ranks last rather than wrapping to best).
#[kio::test]
async fn cluster_advert_becomes_a_route_with_the_link_charged() {
	let (subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();

	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: Some(3),
	};
	let advert = cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 4,
	};

	let advertised = subscriber.route(Some(&advert), &peer).expect("route");
	assert_eq!(
		advertised.route.cost.value(),
		7,
		"the link's price is added to the advertised cost"
	);
	assert_eq!(advertised.route.hops, hop_path(&[7, 9]).hops().clone());

	let mut subscriber = subscriber;
	subscriber
		.start_announce(crate::Path::from_static("room/host"), advertised, Admit::Session(None))
		.unwrap();

	let route = routed_now(&consumer, "room/host").expect("routed");
	let hops: Vec<_> = route.hops.iter().map(|h| h.id()).collect();
	assert_eq!(hops, vec![7, 9]);
	assert_eq!(route.cost.value(), 7);
}

/// An advertisement whose path already contains our own Hop ID looped back:
/// forwarding it would extend the loop and subscribing through it would route us
/// back to ourselves. Hop ID 0 identifies nothing, so it is never a loop.
#[kio::test]
async fn cluster_advert_loop_is_discarded() {
	let (subscriber, _origin) = cluster_subscriber(crate::Hop::new(5).unwrap());
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: None,
	};

	let looped = cluster::Advert {
		hops: hop_path(&[7, 5, 9]),
		cost: 0,
	};
	assert!(subscriber.route(Some(&looped), &peer).is_none());

	let clean = cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 0,
	};
	assert!(subscriber.route(Some(&clean), &peer).is_some());
}

/// An unpriced link costs 1, so an unpriced mesh accumulates a cost equal to the
/// hop count and degenerates to shortest-path routing.
#[kio::test]
async fn unpriced_link_costs_one() {
	let (subscriber, _origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: None,
	};
	let advert = cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 2,
	};
	assert_eq!(subscriber.route(Some(&advert), &peer).unwrap().route.cost.value(), 3);

	// Zero is meaningful and distinct from absent: a free link adds nothing.
	let free = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: Some(0),
	};
	assert_eq!(subscriber.route(Some(&advert), &free).unwrap().route.cost.value(), 2);
}

/// A namespace stream that ends with advertisements still live detaches them, so
/// the broadcast closes rather than staying announced over a dead stream. True
/// even of a clean FIN, since closing the stream retracts nothing: the protocol
/// has NAMESPACE_DONE for that. moq-lite already behaves this way (its route map
/// is a local whose guards drop), which `lite::subscriber` pins separately.
///
/// Driven through the real exit path rather than by calling `stop_announce`: a test
/// that picked the detach itself would still pass if the stream stopped using it.
#[kio::test]
async fn a_lost_namespace_stream_closes_the_broadcast() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();

	// The peer answers, advertises one namespace, then the stream ends without ever
	// retracting it.
	let session = crate::lite::test_transport::ScriptedSession::eof(namespace_response(VERSION, "x.hang").await);
	let (tasks, task_set) = crate::util::TaskSet::new();
	std::mem::forget(task_set);
	// Draft-18 can negotiate the extension, so the read loop waits for the peer's
	// SETUP before parsing a NAMESPACE; settle it as extension-off.
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let (_live, live) = live();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	subscriber
		.run_subscribe_namespace(
			stream,
			crate::Path::from_static(""),
			crate::model::Snapshot::landed(),
			live,
		)
		.await
		.expect("a clean FIN is not an error");
	settle().await;

	assert!(
		routed_now(&consumer, "x.hang").is_none(),
		"an ended stream must retract the route, not leave a stale one",
	);
}

/// NAMESPACE has no REQUEST_UPDATE, so a peer reprices one by re-sending it on the
/// SUBSCRIBE_NAMESPACE stream. The repeat is neither a duplicate nor a violation: it
/// replaces the advertisement in place, and the route is never retracted for it.
#[kio::test]
async fn a_re_sent_namespace_reprices_in_place() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();

	let script = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::RequestOk::ID).await.unwrap();
		writer
			.encode(&ietf::RequestOk {
				largest: None,
				active: None,
			})
			.await
			.unwrap();
		for cost in [4, 0] {
			writer.varint(ietf::Namespace::ID).await.unwrap();
			writer
				.encode(&ietf::Namespace {
					suffix: crate::Path::from_static("x.hang"),
					params: Some(ietf::AdvertParams {
						cluster: Some(cluster::Advert {
							hops: hop_path(&[7, 9]),
							cost,
						}),
					}),
				})
				.await
				.unwrap();
		}
		log.writes.lock().unwrap().clone()
	};

	let session = crate::lite::test_transport::ScriptedSession::new(script);
	let (tasks, task_set) = crate::util::TaskSet::new();
	std::mem::forget(task_set);
	// A negotiated peer over a free link, so the route cost is what it advertised.
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer {
		cluster: cluster::Peer {
			hop: Some(crate::Hop::new(9).unwrap()),
			cost: Some(0),
		},
		..Default::default()
	});
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let (_live, live) = live();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let mut run = std::pin::pin!(subscriber.run_subscribe_namespace(
		stream,
		crate::Path::from_static(""),
		crate::model::Snapshot::landed(),
		live
	));
	for _ in 0..100 {
		assert!(
			futures::poll!(run.as_mut()).is_pending(),
			"the stream stays open through a repeat"
		);
		if routed_now(&consumer, "x.hang").is_some_and(|route| route.cost.value() == 0) {
			break;
		}
		settle().await;
	}

	let route = routed_now(&consumer, "x.hang").expect("still routed");
	assert_eq!(route.cost.value(), 0, "the repeat repriced the route");
}

/// The peer explicitly retracting a namespace ends the broadcast immediately: it
/// said the namespace is gone, so a later create at the path is new content.
#[kio::test]
async fn an_explicit_namespace_done_closes_the_broadcast() {
	let (mut subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();

	let path = crate::Path::from_static("room/host");
	let advert = subscriber.route(None, &cluster::Peer::default()).expect("route");
	let id = subscriber
		.start_announce(path.clone(), advert, Admit::Session(None))
		.unwrap();
	settle().await;

	subscriber.stop_announce(path, id, false, true).unwrap();
	assert!(
		routed_now(&consumer, "room/host").is_none(),
		"an explicit NAMESPACE_DONE must retract the route",
	);
}

#[kio::test]
async fn publish_namespace_requester_fin_keeps_the_route() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for reset in [false, true] {
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let consumer = origin.consume();
			let session = if reset {
				crate::lite::test_transport::ScriptedSession::per_stream_reset(vec![vec![]])
			} else {
				crate::lite::test_transport::ScriptedSession::per_stream_eof(vec![vec![]])
			};
			let (tasks, _task_set) = crate::util::TaskSet::new();
			let mut subscriber = Subscriber::new(
				crate::clock::sim(),
				crate::driver::Transport::new(session.clone()),
				origin,
				Control::new(false),
				crate::NodeId::TEST_PEER,
				peer::PeerSetup::default(),
				crate::Hop::new(1).unwrap(),
				None,
				version,
				tasks,
				Default::default(),
			);
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let msg = ietf::PublishNamespace {
				request_id: RequestId(0),
				track_namespace: crate::Path::from_static("room/host"),
				params: Default::default(),
				authorization_token: None,
			};
			let mut run =
				std::pin::pin!(subscriber.run_publish_namespace_stream(stream, msg, cluster::Peer::default(),));
			assert_eq!(
				futures::poll!(run.as_mut()).is_ready(),
				reset || super::super::request_stream::fin_cancels(version),
				"{version}"
			);
			if !reset && !super::super::request_stream::fin_cancels(version) {
				assert!(routed_now(&consumer, "room/host").is_some(), "{version}");
			}
		}
	}
}

/// A PUBLISH_NAMESPACE stream that dies mid-advertisement detaches it, closing the
/// broadcast: the advertisement was never withdrawn, but the stream carrying it is
/// gone, and a route into a dead stream must not stay announced.
///
/// Driven through the real exit path rather than by calling `stop_announce`: a test
/// that picked the detach itself would still pass if the stream stopped using it.
#[kio::test]
async fn a_broken_publish_namespace_stream_closes_the_broadcast() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();

	// The peer sends something that does not belong on this stream, ending it with an
	// error while the advertisement is still live.
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		VERSION,
	);
	writer.varint(ietf::NamespaceDone::ID).await.unwrap();
	let script = log.writes.lock().unwrap().clone();

	let session = crate::lite::test_transport::ScriptedSession::eof(script);
	let (tasks, task_set) = crate::util::TaskSet::new();
	std::mem::forget(task_set);
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		crate::Hop::new(1).unwrap(),
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let path = crate::Path::from_static("room/host");
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let msg = ietf::PublishNamespace {
		request_id: RequestId(0),
		track_namespace: path.clone(),
		params: Default::default(),
		authorization_token: None,
	};
	subscriber
		.run_publish_namespace_stream(stream, msg, cluster::Peer::default())
		.await
		.expect_err("an unexpected message ends the stream");
	settle().await;

	assert!(
		routed_now(&consumer, "room/host").is_none(),
		"a broken stream must close the broadcast, not leave a stale route",
	);
}

/// Several advertisements share one refcounted source, so the detach that empties it
/// is the one that counts: the broadcast survives the first stop and closes on the
/// last.
///
/// That is the model's own rule for several sources at one path (the front's source
/// selection),
/// which is what these advertisements would be had they arrived on two sessions. The
/// refcount is a detail of sharing one `SourceGuard` per session; it must not change
/// what the origin sees.
#[kio::test]
async fn the_last_owner_out_decides_the_detach() {
	let (mut subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();
	let path = crate::Path::from_static("room/host");
	let peer = cluster::Peer::default();

	let mut ids = Vec::new();
	for _ in 0..2 {
		let advert = subscriber.route(None, &peer).expect("route");
		ids.push(
			subscriber
				.start_announce(path.clone(), advert, Admit::Session(None))
				.unwrap(),
		);
	}
	settle().await;

	// One advertisement's stream dies: the other still holds the source.
	subscriber.stop_announce(path.clone(), ids[0], false, true).unwrap();
	settle().await;
	assert!(
		routed_now(&consumer, "room/host").is_some(),
		"the broadcast must survive while an owner remains",
	);

	// The last owner retracts: the broadcast closes with it.
	subscriber.stop_announce(path, ids[1], false, true).unwrap();
	settle().await;
	assert!(
		routed_now(&consumer, "room/host").is_none(),
		"the last owner out must close the broadcast",
	);
}

/// A source minted under a namespace goes once nothing holds it, so the session keeps
/// nothing for a path its fronts let go of, and goes at once as the namespace is
/// retracted, held or not.
#[kio::test]
async fn a_minted_source_closes_unheld_or_retracted() {
	let (subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let run = |route: &kio::Producer<()>| {
		let source = crate::model::broadcast::SourceGuard::new(
			origin.create_source(crate::Path::from_static("pool/p"), Default::default()),
			false,
		);
		let (holder, dynamic) = (source.consume(), source.requests());
		let (this, route) = (subscriber.clone(), route.consume());
		let task = kio::clock::sim::spawn(async move {
			this.run_broadcast(crate::Path::from_static("pool/p"), source, dynamic, Some(route))
				.await
		});
		(holder, task)
	};

	let route = kio::Producer::<()>::default();
	let (holder, task) = run(&route);
	settle().await;
	assert!(!task.is_finished(), "retired a source in use");
	drop(holder);
	settle().await;
	assert!(task.is_finished(), "kept a source nothing holds");

	let (holder, task) = run(&route);
	settle().await;
	drop(route);
	settle().await;
	assert!(task.is_finished(), "kept a source past its namespace");
	assert!(holder.is_closed());
}

/// An advertisement with no path of its own (a peer that did not negotiate the
/// extension) still pays for the link it arrived over. Forwarding it as free would
/// advertise a paid upstream as the cheapest route in the mesh.
#[kio::test]
async fn a_pathless_advert_still_pays_for_its_link() {
	let (unpriced, _origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let peer = cluster::Peer::default();

	// Nothing priced this direction, so it ranks by hop count.
	assert_eq!(
		unpriced.route(None, &peer).unwrap().route.cost.value(),
		cluster::DEFAULT_COST
	);

	// A peer that declared its egress price is charged it, extension or not.
	let priced_peer = cluster::Peer {
		hop: None,
		cost: Some(4),
	};
	assert_eq!(unpriced.route(None, &priced_peer).unwrap().route.cost.value(), 4);

	// Local policy still wins over what the peer declared.
	let (mut priced, _origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	priced.cost = Some(6);
	assert_eq!(priced.route(None, &priced_peer).unwrap().route.cost.value(), 6);
}

/// An update replaces the advertisement in place: the route moves, the refcount does
/// not, and the source is not torn down.
#[kio::test]
async fn cluster_update_replaces_in_place() {
	let (mut subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();
	let path = crate::Path::from_static("room/host");

	let first = Advertised {
		route: crate::origin::RouteInfo::new()
			.with_hops(hop_path(&[7, 9]).hops().clone())
			.with_cost(4),
	};
	let id = subscriber
		.start_announce(path.clone(), first, Admit::Session(None))
		.unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());

	// A new chain and cost: the route updates in place.
	let rerouted = Advertised {
		route: crate::origin::RouteInfo::new()
			.with_hops(hop_path(&[7, 11]).hops().clone())
			.with_cost(2),
	};
	subscriber.update_announce(path.clone(), id, rerouted).unwrap();

	let route = routed_now(&consumer, "room/host").expect("routed");
	let hops: Vec<_> = route.hops.iter().map(|h| h.id()).collect();
	assert_eq!(hops, vec![7, 11]);
	assert_eq!(route.cost.value(), 2);

	// One advertisement, so one unannounce detaches it. If the update had bumped the
	// refcount, this would leave the route stranded.
	subscriber.stop_announce(path, id, false, true).unwrap();
	assert!(routed_now(&consumer, "room/host").is_none());
}

/// Regression: a publisher that declares no identity of its own contributes
/// `Hop::UNKNOWN` as the first hop, which identifies nothing. A repeat NAMESPACE
/// is still the same advertisement being repriced (the expected update, and how a
/// relay signals that it started carrying the namespace), so the source and every
/// live subscription on it must survive. Reading the repeat as a new publisher
/// detached the source milliseconds after SUBSCRIBE went out.
#[kio::test]
async fn anonymous_publisher_survives_a_repricing_update() {
	let (mut subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();
	let path = crate::Path::from_static("room/host");
	// A free link, so the route cost is exactly what the peer advertised.
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: Some(0),
	};
	let hops =
		cluster::HopPath::new(crate::Hops::try_from(vec![crate::Hop::UNKNOWN, crate::Hop::new(9).unwrap()]).unwrap());

	let advertised = subscriber
		.route(
			Some(&cluster::Advert {
				hops: hops.clone(),
				cost: 2,
			}),
			&peer,
		)
		.expect("route");
	let id = subscriber
		.start_announce(path.clone(), advertised, Admit::Session(None))
		.unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());

	// The peer re-advertises the same path cheaper: it started carrying it.
	let repriced = subscriber
		.route(Some(&cluster::Advert { hops, cost: 1 }), &peer)
		.expect("route");
	subscriber.update_announce(path.clone(), id, repriced).unwrap();

	let route = routed_now(&consumer, "room/host").expect("still routed");
	assert_eq!(
		route.cost,
		crate::origin::Cost::new(1),
		"the repriced static cost arrives"
	);

	// One advertisement, so one unannounce detaches it.
	subscriber.stop_announce(path, id, false, true).unwrap();
	assert!(routed_now(&consumer, "room/host").is_none());
}

/// Two *separate* advertisements for one namespace refcount a single route:
/// it takes both retractions to retract it.
#[kio::test]
async fn separate_adverts_refcount_the_route() {
	let (mut subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();
	let path = crate::Path::from_static("room/host");
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: None,
	};
	let hops =
		cluster::HopPath::new(crate::Hops::try_from(vec![crate::Hop::UNKNOWN, crate::Hop::new(9).unwrap()]).unwrap());
	let advert = cluster::Advert { hops, cost: 0 };

	let first = subscriber.route(Some(&advert), &peer).expect("route");
	let first = subscriber
		.start_announce(path.clone(), first, Admit::Session(None))
		.unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());

	let second = subscriber.route(Some(&advert), &peer).expect("route");
	let second = subscriber
		.start_announce(path.clone(), second, Admit::Session(None))
		.unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());

	// Two advertisements, so it takes two unannounces to retract.
	subscriber.stop_announce(path.clone(), first, false, true).unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());
	subscriber.stop_announce(path, second, false, true).unwrap();
	assert!(routed_now(&consumer, "room/host").is_none());
}

/// Regression: without the MoQ Cluster extension an advertisement carries no path,
/// so there is no publisher identity to compare. PUBLISH_NAMESPACE and NAMESPACE for
/// one namespace are then two messages about a single source, and treating the
/// second as a different publisher would tear down what the first attached, right
/// as a subscriber is resolving a track through it.
#[kio::test]
async fn pathless_adverts_never_replace_the_source() {
	let (mut subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();
	let path = crate::Path::from_static("room/host");
	let peer = cluster::Peer::default();

	// What a PUBLISH_NAMESPACE with no cluster parameters resolves to.
	let first = subscriber.route(None, &peer).expect("route");
	let first = subscriber
		.start_announce(path.clone(), first, Admit::Session(None))
		.unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());

	// The NAMESPACE for the same namespace arrives second.
	let second = subscriber.route(None, &peer).expect("route");
	let second = subscriber
		.start_announce(path.clone(), second, Admit::Session(None))
		.unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());

	// Two advertisements, so it takes two unannounces to retract.
	subscriber.stop_announce(path.clone(), first, false, true).unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());
	subscriber.stop_announce(path, second, false, true).unwrap();
	assert!(routed_now(&consumer, "room/host").is_none());
}

/// An update replaces the advertisement it repeats. When the replacement loops back
/// through us it is a retraction, so the route we were holding must go: keeping it
/// would leave subscriptions on a path the peer no longer offers.
#[kio::test]
async fn reflected_replacement_retracts_the_route() {
	let self_origin = crate::Hop::new(5).unwrap();
	let (mut subscriber, origin) = cluster_subscriber(self_origin);
	let consumer = origin.consume();
	let path = crate::Path::from_static("room/host");
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: None,
	};

	let clean = cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 0,
	};
	let advert = subscriber.route(Some(&clean), &peer).expect("route");
	let id = subscriber
		.start_announce(path.clone(), advert, Admit::Session(None))
		.unwrap();
	assert!(routed_now(&consumer, "room/host").is_some());

	// The peer re-advertises the namespace over a path that now flows through us.
	let looped = cluster::Advert {
		hops: hop_path(&[7, 5, 9]),
		cost: 0,
	};
	assert!(
		subscriber.route(Some(&looped), &peer).is_none(),
		"a path containing our own Hop ID is a loop"
	);

	// That supersedes the advertisement it repeats, so the old route is retired.
	subscriber.stop_announce(path, id, false, true).unwrap();
	assert!(
		routed_now(&consumer, "room/host").is_none(),
		"the superseded route must not stay attached"
	);
}

async fn publish_namespace_updates(updates: &[cluster::Advert]) -> Vec<u8> {
	const VERSION: Version = Version::Draft18;
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		VERSION,
	);

	for (i, advert) in updates.iter().enumerate() {
		writer.varint(ietf::PublishNamespaceUpdate::ID).await.unwrap();
		writer
			.encode(&ietf::PublishNamespaceUpdate {
				// Each update consumes a request id of the peer's parity.
				request_id: RequestId(3 + 2 * i as u64),
				hops: Some(advert.hops.clone()),
				cost: Some(advert.cost),
				authorization_token: None,
			})
			.await
			.unwrap();
	}

	let writes = log.writes.lock().unwrap();
	writes.clone()
}

/// Build a subscriber whose peer replays `script` on one PUBLISH_NAMESPACE stream,
/// with the advertisement already attached. The origin's driver is returned so a
/// test can tear the origin down underneath a live advertisement.
async fn update_harness(
	self_origin: crate::Hop,
	peer: &cluster::Peer,
	attached: &cluster::Advert,
	script: Vec<u8>,
) -> (
	Subscriber,
	crate::origin::Consumer,
	Stream<Transport, Version>,
	crate::origin::Driver,
	crate::lite::test_transport::Log,
) {
	const VERSION: Version = Version::Draft18;
	let session = crate::lite::test_transport::ScriptedSession::new(script);
	let log = session.log.clone();
	let (origin, driver) = crate::origin::Producer::new(crate::origin::Config::from(self_origin));
	let consumer = origin.consume();
	let (tasks, task_set) = crate::util::TaskSet::new();
	// The tests drive the loop directly, so nothing spawns; leaking keeps the
	// handles alive without a spawner.
	std::mem::forget(task_set);

	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(true),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		self_origin,
		None,
		VERSION,
		tasks,
		Default::default(),
	);

	let path = crate::Path::from_static("room/host");
	let advert = subscriber.route(Some(attached), peer).expect("route");
	let id = subscriber.start_announce(path, advert, Admit::Session(None)).unwrap();
	assert_eq!(id, 0, "the harness advertisement is the first");
	assert!(routed_now(&consumer, "room/host").is_some(), "attached to start with");

	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	(subscriber, consumer, stream, driver, log)
}

/// Build a subscriber whose peer replays `updates` on one PUBLISH_NAMESPACE stream,
/// with the advertisement already attached.
async fn reflected_harness(
	self_origin: crate::Hop,
	peer: &cluster::Peer,
	attached: &cluster::Advert,
	updates: &[cluster::Advert],
) -> (
	Subscriber,
	crate::origin::Consumer,
	Stream<Transport, Version>,
	crate::lite::test_transport::Log,
) {
	let script = publish_namespace_updates(updates).await;
	let (subscriber, consumer, stream, driver, log) = update_harness(self_origin, peer, attached, script).await;
	// Dropping the driver tears the origin down, so leak it: these tests only
	// need the synchronous half.
	std::mem::forget(driver);
	(subscriber, consumer, stream, log)
}

/// How many times `type_id` was written to the peer, as a one-byte message type.
fn replies(log: &crate::lite::test_transport::Log, type_id: u64) -> usize {
	let writes = log.writes.lock().unwrap();
	// A REQUEST_OK is the type, a two-byte length of 1, and an empty parameter
	// block; a REQUEST_ERROR's body is longer. Counting the type at the start of
	// each framed message keeps a body byte from being mistaken for a type.
	let mut count = 0;
	let mut at = 0;
	while at + 3 <= writes.len() {
		if writes[at] as u64 == type_id {
			count += 1;
		}
		let len = u16::from_be_bytes([writes[at + 1], writes[at + 2]]) as usize;
		at += 3 + len;
	}
	count
}

fn peer_9() -> cluster::Peer {
	cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: None,
	}
}

/// A clean path, and one that runs back through us (Hop ID 5).
fn clean_and_looped() -> (cluster::Advert, cluster::Advert) {
	(
		cluster::Advert {
			hops: hop_path(&[7, 9]),
			cost: 0,
		},
		cluster::Advert {
			hops: hop_path(&[7, 5, 9]),
			cost: 0,
		},
	)
}

/// A reflected update detaches the route but MUST NOT end the stream. Updates ride
/// the stream that already carries the advertisement, so closing it strands the
/// namespace even when the peer's path goes clean again. It is also not ours to
/// close: a peer MAY legitimately send a path carrying our Hop ID when a redundant
/// sibling shares it, which the draft answers with "discard", not PROTOCOL_VIOLATION.
#[kio::test]
async fn a_reflected_update_detaches_but_keeps_the_stream() {
	let self_origin = crate::Hop::new(5).unwrap();
	let peer = peer_9();
	let (clean, looped) = clean_and_looped();

	let (mut subscriber, consumer, mut stream, log) = reflected_harness(self_origin, &peer, &clean, &[looped]).await;

	let path = crate::Path::from_static("room/host");
	let mut attached = Some(0);
	{
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_updates(
			&mut stream,
			&path,
			Held {
				cluster: Some(clean.clone()),
			},
			peer,
			&mut attached,
			Admission {
				grant: None,
				slot: None,
			},
		));

		for _ in 0..100 {
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"the stream must stay open after a reflected update"
			);
			if routed_now(&consumer, "room/host").is_none() {
				break;
			}
			settle().await;
		}
	}

	assert!(
		routed_now(&consumer, "room/host").is_none(),
		"an unusable path must not stay attached"
	);
	assert!(attached.is_none(), "the caller must not release it a second time");
	assert_eq!(
		replies(&log, ietf::RequestOk::ID),
		1,
		"the update was applied, so it is acknowledged"
	);
}

/// Having kept the stream, a later usable path re-attaches on it. This is the whole
/// reason the stream stays open.
#[kio::test]
async fn a_clean_update_after_a_reflection_reattaches() {
	let self_origin = crate::Hop::new(5).unwrap();
	let peer = peer_9();
	let (clean, looped) = clean_and_looped();

	let (mut subscriber, consumer, mut stream, _log) =
		reflected_harness(self_origin, &peer, &clean, &[looped, clean.clone()]).await;

	let path = crate::Path::from_static("room/host");
	let mut attached = Some(0);
	{
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_updates(
			&mut stream,
			&path,
			Held {
				cluster: Some(clean.clone()),
			},
			peer,
			&mut attached,
			Admission {
				grant: None,
				slot: None,
			},
		));

		// Both updates apply, then the loop parks on the exhausted script. The
		// intermediate detach is not observable (one poll can drain both messages),
		// so the end state is what this asserts; the detach itself is covered by
		// `a_reflected_update_detaches_but_keeps_the_stream`.
		for _ in 0..20 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			settle().await;
		}
	}

	assert!(attached.is_some(), "the clean path must re-attach");
	assert!(
		routed_now(&consumer, "room/host").is_some(),
		"the namespace is routable again",
	);
}

/// A token-authorized announce re-attaching after a reflection reuses the slot its grant
/// still holds: with a cap of one, taking a second would close the session.
#[kio::test]
async fn a_token_announce_reattaches_on_its_own_slot() {
	let self_origin = crate::Hop::new(5).unwrap();
	let peer = peer_9();
	let (clean, looped) = clean_and_looped();
	let script = publish_namespace_updates(&[looped, clean.clone()]).await;
	let session = crate::lite::test_transport::ScriptedSession::new(script);
	let log = session.log.clone();
	let (origin, driver) = crate::origin::Producer::new(crate::origin::Config::from(self_origin));
	std::mem::forget(driver);
	let consumer = origin.consume();
	let (tasks, task_set) = crate::util::TaskSet::new();
	std::mem::forget(task_set);
	let mut subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(true),
		crate::NodeId::TEST_PEER,
		peer::PeerSetup::default(),
		self_origin,
		None,
		Version::Draft18,
		tasks,
		Default::default(),
	);
	subscriber.announces = crate::session::Slots::new(1);

	// Admitted by its own token, which holds the one slot for the request's life.
	let path = crate::Path::from_static("room/host");
	let hold: crate::auth::Hold = std::sync::Arc::new(subscriber.announces.acquire().unwrap());
	let auth = crate::auth::Link::new(true);
	let mut requests = auth.handle().requests();
	let token = crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: vec![0x00, 0xff],
	};
	let verdict = auth.verify_request(token, Some(hold.clone()));
	let _issued = requests.next().await.unwrap().accept(crate::auth::Grant::all());
	let answered = verdict.grant().await;
	let grant = crate::auth::RequestGrant::new(
		&subscriber.runtime,
		verdict,
		answered,
		path.clone(),
		crate::auth::RequestKind::PublishNamespace,
		Some(hold.clone()),
	)
	.unwrap();
	let advert = subscriber.route(Some(&clean), &peer).expect("route");
	subscriber
		.start_announce(path.clone(), advert, Admit::Token(Some(hold)))
		.unwrap();

	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Draft18)
		.await
		.unwrap();
	let mut attached = Some(0);
	{
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_updates(
			&mut stream,
			&path,
			Held {
				cluster: Some(clean.clone()),
			},
			peer,
			&mut attached,
			Admission {
				grant: Some(grant.clone()),
				slot: grant.hold(),
			},
		));
		for _ in 0..20 {
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"the re-attach must not end the announce"
			);
			settle().await;
		}
	}

	assert!(attached.is_some(), "the clean path must re-attach");
	assert!(
		routed_now(&consumer, "room/host").is_some(),
		"the namespace is routable again"
	);
	assert!(log.closes().is_empty(), "the session stays up: {:?}", log.closes());
}

/// The expected update: a relay that started carrying the namespace reprices it to
/// 0. REQUEST_UPDATE keeps an omitted parameter, so the 0 arrives explicit and alone,
/// lands on the path already held, and is answered REQUEST_OK.
#[kio::test]
async fn an_explicit_zero_reprices_the_held_path() {
	const VERSION: Version = Version::Draft18;
	let self_origin = crate::Hop::new(5).unwrap();
	// A free link, so the route cost is exactly what the peer advertised.
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: Some(0),
	};
	let held = cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 4,
	};

	let script = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::PublishNamespaceUpdate::ID).await.unwrap();
		writer
			.encode(&ietf::PublishNamespaceUpdate {
				request_id: RequestId(3),
				hops: None,
				cost: Some(0),
				authorization_token: None,
			})
			.await
			.unwrap();
		let writes = log.writes.lock().unwrap();
		writes.clone()
	};

	let (mut subscriber, consumer, mut stream, driver, log) = update_harness(self_origin, &peer, &held, script).await;
	std::mem::forget(driver);
	assert_eq!(routed_now(&consumer, "room/host").expect("routed").cost.value(), 4);

	let path = crate::Path::from_static("room/host");
	let mut attached = Some(0);
	{
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_updates(
			&mut stream,
			&path,
			Held {
				cluster: Some(held.clone()),
			},
			peer,
			&mut attached,
			Admission {
				grant: None,
				slot: None,
			},
		));
		for _ in 0..20 {
			assert!(futures::poll!(run.as_mut()).is_pending(), "the stream stays open");
			settle().await;
		}
	}

	let route = routed_now(&consumer, "room/host").expect("still routed");
	assert_eq!(route.cost.value(), 0, "the explicit 0 replaced the held cost");
	let hops: Vec<_> = route.hops.iter().map(|h| h.id()).collect();
	assert_eq!(hops, vec![7, 9], "the omitted path kept its value");
	assert!(attached.is_some(), "a repricing is not a retraction");
	assert_eq!(replies(&log, ietf::RequestOk::ID), 1);
	assert_eq!(replies(&log, ietf::RequestError::ID), 0);
}

/// An update that cannot be applied is refused with REQUEST_ERROR and the stream
/// closed, which withdraws the advertisement (moq-transport Section 9.5.1). The
/// caller releases the route, so the loop must return cleanly rather than fault the
/// session.
#[kio::test]
async fn a_failed_update_withdraws_the_advertisement() {
	let self_origin = crate::Hop::new(5).unwrap();
	let peer = peer_9();
	let (clean, _) = clean_and_looped();
	let cheaper = cluster::Advert {
		cost: 0,
		..clean.clone()
	};

	let script = publish_namespace_updates(&[cheaper]).await;
	let (mut subscriber, _consumer, mut stream, driver, log) = update_harness(self_origin, &peer, &clean, script).await;

	// Tear the origin down underneath the advertisement: the route can no longer be
	// repriced, which is the one way an in-place update fails.
	drop(driver);

	let path = crate::Path::from_static("room/host");
	let mut attached = Some(0);
	let mut result = None;
	{
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_updates(
			&mut stream,
			&path,
			Held {
				cluster: Some(clean.clone()),
			},
			peer,
			&mut attached,
			Admission {
				grant: None,
				slot: None,
			},
		));
		for _ in 0..20 {
			if let std::task::Poll::Ready(res) = futures::poll!(run.as_mut()) {
				result = Some(res);
				break;
			}
			settle().await;
		}
	}

	assert!(
		matches!(result, Some(Ok(Withdraw::Reject(..)))),
		"a refused update ends the stream cleanly, got {result:?}"
	);
	assert!(attached.is_some(), "the caller releases the route it attached");
	assert_eq!(
		replies(&log, ietf::RequestError::ID),
		0,
		"the caller answers once the route is released"
	);
	assert_eq!(replies(&log, ietf::RequestOk::ID), 0);
}

/// An update whose first Hop ID differs names a different publisher. It still
/// replaces the advertisement in place and the stream stays open: the origin, not the
/// session, keeps the two publishers' content apart.
#[kio::test]
async fn an_update_that_changes_the_publisher_applies_in_place() {
	let self_origin = crate::Hop::new(5).unwrap();
	let peer = peer_9();
	let (clean, _) = clean_and_looped();
	let other_publisher = cluster::Advert {
		hops: hop_path(&[8, 9]),
		cost: 0,
	};

	let script = publish_namespace_updates(&[other_publisher]).await;
	let (mut subscriber, consumer, mut stream, driver, log) = update_harness(self_origin, &peer, &clean, script).await;
	std::mem::forget(driver);

	let path = crate::Path::from_static("room/host");
	let mut attached = Some(0);
	{
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_updates(
			&mut stream,
			&path,
			Held {
				cluster: Some(clean.clone()),
			},
			peer,
			&mut attached,
			Admission {
				grant: None,
				slot: None,
			},
		));
		for _ in 0..20 {
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"a publisher change must not close the stream"
			);
			settle().await;
		}
	}

	assert!(attached.is_some(), "the advertisement stays attached");
	assert_eq!(replies(&log, ietf::RequestOk::ID), 1, "REQUEST_OK went out");
	assert_eq!(replies(&log, ietf::RequestError::ID), 0);
	let route = routed_now(&consumer, "room/host").expect("still routed");
	let hops: Vec<_> = route.hops.iter().map(|h| h.id()).collect();
	assert_eq!(hops, vec![8, 9], "the held path was replaced");
}

/// A second PUBLISH_NAMESPACE on the stream that already carries one is not an
/// update any more: it is the base draft's duplicate request, a protocol violation.
#[kio::test]
async fn a_repeated_publish_namespace_is_a_duplicate() {
	const VERSION: Version = Version::Draft18;
	let self_origin = crate::Hop::new(5).unwrap();
	let peer = peer_9();
	let (clean, _) = clean_and_looped();

	let script = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::PublishNamespace::ID).await.unwrap();
		writer
			.encode(&ietf::PublishNamespace {
				request_id: RequestId(1),
				track_namespace: crate::Path::from_static("room/host"),
				params: ietf::AdvertParams {
					cluster: Some(cluster::Advert {
						cost: 0,
						..clean.clone()
					}),
				},
				authorization_token: None,
			})
			.await
			.unwrap();
		let writes = log.writes.lock().unwrap();
		writes.clone()
	};

	let (mut subscriber, _consumer, mut stream, driver, _log) =
		update_harness(self_origin, &peer, &clean, script).await;
	std::mem::forget(driver);

	let path = crate::Path::from_static("room/host");
	let mut attached = Some(0);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_updates(
		&mut stream,
		&path,
		Held {
			cluster: Some(clean.clone()),
		},
		peer,
		&mut attached,
		Admission {
			grant: None,
			slot: None,
		},
	));
	let mut result = None;
	for _ in 0..20 {
		if let std::task::Poll::Ready(res) = futures::poll!(run.as_mut()) {
			result = Some(res);
			break;
		}
		settle().await;
	}

	let err = result.expect("the loop ends").expect_err("a repeat is refused");
	assert!(is_protocol_violation(&err), "a duplicate request is fatal, got {err}");
}

/// The SUBSCRIBE_NAMESPACE stream owns every advertisement it carried. When it ends
/// without a NAMESPACE_DONE for each, those refcounts must still be released, or the
/// source stays attached for the rest of the session (the stream can die while the
/// session keeps running).
#[kio::test]
async fn namespace_stream_close_releases_live_paths() {
	let (mut subscriber, origin) = cluster_subscriber(crate::Hop::new(1).unwrap());
	let consumer = origin.consume();
	let peer = cluster::Peer::default();

	let mut live = std::collections::HashMap::new();
	for path in ["room/a", "room/b"] {
		let path = crate::Path::new(path).unwrap();
		let advert = subscriber.route(None, &peer).expect("route");
		let id = subscriber
			.start_announce(path.clone(), advert, Admit::Session(None))
			.unwrap();
		live.insert(path, id);
	}
	assert!(routed_now(&consumer, "room/a").is_some());
	assert!(routed_now(&consumer, "room/b").is_some());

	// What the stream's exit path does with whatever it still holds.
	for (path, id) in live {
		subscriber.stop_announce(path, id, false, true).unwrap();
	}

	assert!(routed_now(&consumer, "room/a").is_none(), "room/a leaked a refcount");
	assert!(routed_now(&consumer, "room/b").is_none(), "room/b leaked a refcount");
}

/// PUBLISH offers one track, but a source attaches per namespace and serves every
/// track under it. Rather than invent a namespace-level source from a track-level
/// offer, decline the request with NOT_SUPPORTED and leave the session running.
#[kio::test]
async fn publish_is_rejected_without_announcing() {
	for version in [Version::Draft18] {
		// An open gate, so the rejection actually reaches the wire.
		let gate = kio::Producer::new(true);
		let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let consumer = origin.consume();
		let (tasks, task_set) = crate::util::TaskSet::new();
		std::mem::forget(task_set);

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
			tasks,
			Default::default(),
		);

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let msg = ietf::Publish {
			authorization_token: None,
			request_id: RequestId(1),
			track_namespace: crate::Path::from_static("room/host"),
			track_name: "video".into(),
			track_alias: 7,
			largest_location: None,
			forward: true,
			properties: ietf::Properties::default(),
			subscriber_priority: None,
			group_order: None,
			filter: None,
		};

		// Errors are surfaced to the peer on the stream, not raised as a session error.
		let mut decline = subscriber.decline_publish(stream, msg);
		kio::wait(|waiter| decline.poll(waiter)).await.unwrap();
		kio::clock::sleep(Duration::from_millis(1)).await;

		assert!(
			routed_now(&consumer, "room/host").is_none(),
			"a rejected PUBLISH must not announce a broadcast"
		);
		// Encode the reply we expect rather than matching the reason alone, so an error
		// code regressing to something outside the draft's table cannot slip through.
		// NOT_SUPPORTED is 0x3 in every registry, which is what makes it comparable here.
		let expected = {
			const NOT_SUPPORTED: u64 = 0x3;

			let log = crate::lite::test_transport::Log::default();
			let mut writer = crate::coding::Writer::new(
				crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
				version,
			);

			writer.varint(ietf::RequestError::ID).await.unwrap();
			writer
				.encode(&ietf::RequestError {
					error_code: NOT_SUPPORTED,
					reason_phrase: "PUBLISH is not supported".into(),
					retry_interval: 0,
				})
				.await
				.unwrap();

			log.writes.lock().unwrap().clone()
		};

		assert_eq!(
			occurrences(&session.log, &expected),
			1,
			"{version} must decline the PUBLISH as NOT_SUPPORTED"
		);
	}
}

/// A subscriber whose session grant covers only `other`, with an app auth acceptor
/// wired in, so a PUBLISH_NAMESPACE for `room/alice` falls to its request token. The
/// subscribe stream's reader is scripted with `first_script` (a REQUEST_UPDATE, for the
/// renewal test). Returns the presented credential to keep it alive.
fn auth_announce_harness(
	version: Version,
	first_script: Vec<u8>,
) -> (
	Subscriber,
	crate::auth::Requests,
	crate::auth::Credential,
	origin::Consumer,
	crate::lite::test_transport::ScriptedSession,
) {
	auth_announce_harness_on(
		version,
		crate::lite::test_transport::ScriptedSession::per_stream(vec![first_script]),
	)
}

/// [`auth_announce_harness`] over a given session, such as one that finishes the stream
/// after its script.
fn auth_announce_harness_on<S: crate::transport::poll::Boxable + Clone>(
	version: Version,
	session: S,
) -> (
	Subscriber,
	crate::auth::Requests,
	crate::auth::Credential,
	origin::Consumer,
	S,
) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let (tasks, task_set) = crate::util::TaskSet::new();
	std::mem::forget(task_set);
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());

	let auth = crate::auth::Link::new(true);
	let requests = auth.handle().requests();
	let cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	auth.grant(0, {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefix::try_from("other").unwrap().into();
		grant.expires = None;
		grant
	});
	// We let the peer announce only "other".
	auth.handle().authorize(&{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefix::try_from("other").unwrap().into();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	});
	assert!(
		!auth.within_limit(crate::auth::Direction::Subscribe, "room/alice"),
		"the limit must not cover the announced path"
	);

	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		// The announcing peer is the server here, so its update IDs are odd.
		Control::new(true),
		crate::NodeId::TEST_PEER,
		peer_setup,
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	)
	.with_auth(auth);

	(subscriber, requests, cred, consumer, session)
}

/// A grant to publish everything, lapsing in `secs` (or never), on the subscriber's clock:
/// what an announcing peer's token must carry.
fn publish_grant_expiring(secs: Option<u64>) -> crate::auth::Grant {
	{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::all();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = secs.map(|s| {
			kio::clock::wall()
				.checked_add(std::time::Duration::from_secs(s))
				.unwrap()
		});
		grant
	}
}
/// An out-of-band request token, the only kind a session verifies.
/// A request token whose Token Type takes two varint bytes.
fn announce_token() -> crate::ietf::token::RequestToken {
	crate::ietf::token::RequestToken(crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: vec![0x00, 0xff],
	})
}

fn token_publish_namespace() -> ietf::PublishNamespace {
	ietf::PublishNamespace {
		request_id: RequestId(1),
		track_namespace: crate::Path::from_static("room/alice"),
		params: Default::default(),
		authorization_token: Some(announce_token()),
	}
}

/// One REQUEST_UPDATE on the announce stream carrying a fresh token, framed as the peer
/// sends it.
async fn publish_namespace_update_with_token(version: Version) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	let msg = ietf::PublishNamespaceUpdate {
		request_id: RequestId(3),
		hops: None,
		cost: None,
		authorization_token: Some(crate::ietf::token::RequestToken(crate::setup::Token {
			kind: 0,
			value: 3_u64.to_be_bytes().to_vec(),
		})),
	};
	writer.varint(ietf::PublishNamespaceUpdate::ID).await.unwrap();
	writer.encode(&msg).await.unwrap();
	log.writes.lock().unwrap().clone()
}

/// One REQUEST_UPDATE on the announce stream carrying both a fresh token and new cluster
/// parameters (HOP_PATH/ROUTE_COST), framed as the peer sends it.
async fn publish_namespace_update_with_token_and_cluster(version: Version) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	let msg = ietf::PublishNamespaceUpdate {
		request_id: RequestId(3),
		hops: Some(hop_path(&[7, 9])),
		cost: Some(0),
		authorization_token: Some(crate::ietf::token::RequestToken(crate::setup::Token {
			kind: 0,
			value: 3_u64.to_be_bytes().to_vec(),
		})),
	};
	writer.varint(ietf::PublishNamespaceUpdate::ID).await.unwrap();
	writer.encode(&msg).await.unwrap();
	log.writes.lock().unwrap().clone()
}

/// A request token on a PUBLISH_NAMESPACE the session grant does not cover authorizes
/// the announce: the subscriber verifies it through the acceptor and attaches the route.
#[kio::test]
async fn a_publish_namespace_token_authorizes_an_uncovered_announce() {
	const VERSION: Version = Version::Draft18;
	let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness(VERSION, Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async {
		let mut held = Vec::new();
		loop {
			let request = requests.next().await.expect("a request");
			held.push(request.accept(crate::auth::Grant::all()));
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	let mut announced = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if routed_now(&consumer, "room/alice").is_some() {
			announced = true;
			break;
		}
		settle().await;
	}
	assert!(announced, "a valid request token must authorize the announce");
}

/// An announce's grant ending while its first answer waits on a peer that stopped
/// reading retracts the route at once, not once the answer drains: the peer is told
/// only afterwards.
#[kio::test]
async fn a_revoked_token_retracts_an_announce_whose_ok_is_blocked() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let gate = kio::Producer::new(false);
		let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
		let (mut subscriber, mut requests, _cred, consumer, session) =
			auth_announce_harness_on(version, session.clone());
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));

		let accepted = async { requests.next().await.expect("a request") };
		let request = match futures::future::select(std::pin::pin!(accepted), run.as_mut()).await {
			futures::future::Either::Left((request, _)) => request,
			futures::future::Either::Right((res, _)) => panic!("{version}: ended unverified: {res:?}"),
		};
		let enforced = request.accept(crate::auth::Grant::all());
		for _ in 0..50 {
			assert!(futures::poll!(run.as_mut()).is_pending(), "{version}: ended early");
			settle().await;
		}
		assert!(routed_now(&consumer, "room/alice").is_some(), "{version}: never routed");
		assert!(
			session.log.writes.lock().unwrap().is_empty(),
			"{version}: the OK was not held"
		);

		enforced.revoke(crate::SessionError::Unauthorized, "revoked");
		for _ in 0..10 {
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"{version}: told a peer that cannot read"
			);
			settle().await;
		}
		assert!(
			routed_now(&consumer, "room/alice").is_none(),
			"{version}: routed until the peer could be told"
		);

		{
			let Ok(mut open) = gate.write() else {
				panic!("request stream gate closed");
			};
			*open = true;
		}
		let _ = kio::clock::timeout(std::time::Duration::from_secs(1), run.as_mut())
			.await
			.unwrap_or_else(|_| panic!("{version}: outlived its grant"));

		let bytes: Vec<u8> = session
			.log
			.trail()
			.into_iter()
			.filter_map(|(_, sent)| match sent {
				crate::lite::test_transport::Sent::Write(buf) => Some(buf),
				_ => None,
			})
			.flatten()
			.collect();
		let mut sent = Vec::new();
		let mut rest = bytes.as_slice();
		while !rest.is_empty() {
			sent.push(crate::coding::decode_varint(&mut rest, version).unwrap());
			let (len, width) = ietf::message::peek_length(rest, version);
			rest = &rest[width + len..];
		}
		let expected = vec![ietf::RequestOk::ID];
		assert_eq!(sent, expected, "{version}");
		assert!(session.log.closes().is_empty(), "{version}: the session stays up");
	}
}

/// A refused request token is answered UNAUTHORIZED and the announce is not attached; the
/// session is untouched.
#[kio::test]
async fn a_refused_publish_namespace_token_is_not_announced() {
	const VERSION: Version = Version::Draft18;
	let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness(VERSION, Vec::new());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async {
		let request = requests.next().await.expect("a request");
		request.reject(crate::SessionError::Unauthorized, "no");
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	let mut ended = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		if futures::poll!(run.as_mut()).is_ready() {
			ended = true;
			break;
		}
		settle().await;
	}
	assert!(ended, "a refused announce ends its own stream");
	assert!(
		routed_now(&consumer, "room/alice").is_none(),
		"a refused token must not attach the route"
	);
}

/// What the peer's AUTH_OK grants us never authorizes what the peer asks of us: with a
/// covering peer grant and no limit, the application still verifies the announce's token,
/// and its refusal refuses the announce.
#[kio::test]
async fn a_covering_peer_grant_never_skips_the_verifier() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(true);
	let _cred = auth.present(bytes::Bytes::from_static(b"cred"), true).unwrap();
	auth.grant(0, crate::auth::Grant::all());
	let (mut subscriber, mut requests, consumer, session) = announce_harness_with(VERSION, auth);
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let consulted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
	let acceptor = {
		let consulted = consulted.clone();
		async move {
			let request = requests.next().await.expect("a request");
			consulted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			request.reject(crate::SessionError::Unauthorized, "no");
			std::future::pending::<()>().await
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));
	let mut ended = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		if futures::poll!(run.as_mut()).is_ready() {
			ended = true;
			break;
		}
		settle().await;
	}
	assert_eq!(
		consulted.load(std::sync::atomic::Ordering::Relaxed),
		1,
		"the verifier ran"
	);
	assert!(ended, "the refused announce ends");
	assert!(routed_now(&consumer, "room/alice").is_none(), "and is never attached");
}

/// Every token is verified, even on an announce the limit already covers, so a verified
/// one stands outside the limit: narrowing the limit away from it leaves it attached, as the
/// publisher, which counts it token-backed, expects. Admitted on the limit instead, the
/// narrowing would withhold a route the publisher still believes its token backs.
#[kio::test]
async fn a_covering_limit_still_verifies_the_token() {
	const VERSION: Version = Version::Draft18;
	let limit = |subtree: &str| {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefix::try_from(subtree).unwrap().into();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	};
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&limit("room"));
	let (mut subscriber, mut requests, consumer, session) = announce_harness_with(VERSION, auth.clone());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let consulted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
	let acceptor = {
		let consulted = consulted.clone();
		async move {
			let request = requests.next().await.expect("a request");
			consulted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			let _held = request.accept(crate::auth::Grant::all());
			std::future::pending::<()>().await
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));
	let mut routed = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if routed_now(&consumer, "room/alice").is_some() {
			routed = true;
			break;
		}
		settle().await;
	}
	assert!(routed, "the verified token admits the announce");
	assert_eq!(
		consulted.load(std::sync::atomic::Ordering::Relaxed),
		1,
		"the verifier ran though the limit covers the announce"
	);

	auth.handle().authorize(&limit("other"));
	for _ in 0..50 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended");
		settle().await;
	}
	assert!(
		routed_now(&consumer, "room/alice").is_some(),
		"narrowing the limit withheld the token-verified announce"
	);
}

/// A token-authorized announce stands outside the limit while it lasts: a narrower limit
/// leaves it attached, and only its own end retracts it.
#[kio::test]
async fn a_token_authorized_announce_is_exempt_from_the_limit() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&crate::auth::Grant::default());
	let (mut subscriber, mut requests, consumer, session) = announce_harness_with(VERSION, auth.clone());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let acceptor = async move {
		let request = requests.next().await.expect("a request");
		let _held = request.accept(crate::auth::Grant::all());
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));
	let mut routed = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if routed_now(&consumer, "room/alice").is_some() {
			routed = true;
			break;
		}
		settle().await;
	}
	assert!(routed, "the token admits the announce outside the limit");

	auth.handle().authorize(&{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefix::try_from("other").unwrap().into();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	});
	for _ in 0..50 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended");
		settle().await;
	}
	assert!(
		routed_now(&consumer, "room/alice").is_some(),
		"a narrower limit leaves the token-authorized announce attached"
	);
}

/// A token-authorized announce authorizes the tracks subscribed under it, outside the
/// limit, and only while its token lasts.
#[kio::test]
async fn a_token_authorized_announce_admits_its_subscriptions() {
	const VERSION: Version = Version::Draft18;
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&crate::auth::Grant::default());
	// The announce's peer says nothing; the subscription's accepts it.
	let subscribe_ok = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::SubscribeOk::ID).await.unwrap();
		let ok = ietf::SubscribeOk {
			track_alias: 7,
			largest: None,
			properties: Default::default(),
		};
		writer.encode(&ok).await.unwrap();
		log.writes.lock().unwrap().clone()
	};
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new(), subscribe_ok]);
	let (mut subscriber, mut requests, consumer, session) = announce_harness_on(VERSION, auth, session);
	// Serve the route, which the harness leaves undriven.
	let (tasks, mut task_set) = crate::util::TaskSet::new();
	subscriber.tasks = tasks;
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	let mut next = std::pin::pin!(requests.next());
	let mut issued = None;
	for _ in 0..500 {
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if let Poll::Ready(request) = futures::poll!(next.as_mut()) {
			issued = Some(request.expect("a request").accept(crate::auth::Grant::all()));
			break;
		}
		settle().await;
	}
	let issued = issued.expect("the announce never presented its token");

	let mut following = consumer.follow("room/alice", None).unwrap();
	let mut routing = std::pin::pin!(following.available());
	let mut broadcast = None;
	for _ in 0..500 {
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		let _ = task_set.poll(&kio::Waiter::noop());
		if let Poll::Ready(routed) = futures::poll!(routing.as_mut()) {
			broadcast = routed.expect("the announce routes the broadcast");
			break;
		}
		settle().await;
	}
	let broadcast = broadcast.expect("the broadcast never routed");

	let track = broadcast.track("video").unwrap();
	let mut subscribing = std::pin::pin!(track.subscribe(None));
	let mut subscribed = None;
	for _ in 0..500 {
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		let _ = task_set.poll(&kio::Waiter::noop());
		if let Poll::Ready(res) = futures::poll!(subscribing.as_mut()) {
			subscribed = Some(res.expect("the token authorizes the subscription"));
			break;
		}
		settle().await;
	}
	let mut subscribed = subscribed.expect("the subscription never started");

	issued.revoke(crate::SessionError::Unauthorized, "revoked");
	let mut ended = None;
	let mut retracted = false;
	for _ in 0..500 {
		if !retracted {
			retracted = futures::poll!(run.as_mut()).is_ready();
		}
		let _ = task_set.poll(&kio::Waiter::noop());
		if let Poll::Ready(res) = subscribed.poll_recv_group(&kio::Waiter::noop()) {
			ended = Some(res.err());
			break;
		}
		settle().await;
	}
	assert!(
		matches!(ended, Some(Some(Error::Stream(crate::StreamError::Unauthorized)))),
		"the subscription must end with its token: {ended:?}"
	);
}

/// A REQUEST_UPDATE the acceptor renews keeps a token-authorized announce alive past the
/// old grant's expiry: the subscriber re-verifies the token off the announce stream and
/// re-arms the deadline.
#[kio::test]
async fn a_publish_namespace_renewal_extends_past_the_old_expiry() {
	for version in [Version::Draft18] {
		let (mut subscriber, mut requests, _cred, consumer, session) =
			auth_announce_harness(version, publish_namespace_update_with_token(version).await);
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();

		let answered = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
		let acceptor = {
			let answered = answered.clone();
			async move {
				let mut held = Vec::new();
				// The first grant lapses in 60s; the renewal never expires.
				let first = requests.next().await.expect("a request");
				held.push(first.accept(publish_grant_expiring(Some(60))));
				answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				let renewal = requests.next().await.expect("a renewal");
				held.push(renewal.accept(publish_grant_expiring(None)));
				answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				std::future::pending::<()>().await
			}
		};
		let mut acceptor = std::pin::pin!(acceptor);
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));

		for _ in 0..500 {
			let _ = futures::poll!(acceptor.as_mut());
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"the announce ended during setup"
			);
			if answered.load(std::sync::atomic::Ordering::Relaxed) >= 2 {
				break;
			}
			settle().await;
		}
		assert_eq!(
			answered.load(std::sync::atomic::Ordering::Relaxed),
			2,
			"acceptor never answered both tokens"
		);
		// Let the loop apply the renewal it read.
		for _ in 0..20 {
			let _ = futures::poll!(acceptor.as_mut());
			assert!(futures::poll!(run.as_mut()).is_pending());
			settle().await;
		}

		// Past the original 60s expiry: the renewal re-armed the deadline, so the announce
		// stays attached.
		kio::clock::sim::advance(std::time::Duration::from_secs(120)).await;
		for _ in 0..50 {
			let _ = futures::poll!(acceptor.as_mut());
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"renewal did not extend the announce"
			);
			settle().await;
		}
		assert!(
			routed_now(&consumer, "room/alice").is_some(),
			"the renewed announce must still be attached"
		);
	}
}

/// A lapsed grant retracts its announce at once, and its withdrawal, a reset, waits on
/// nothing from a peer that never acknowledges a closed stream.
#[kio::test]
async fn a_lapsed_announce_grant_retracts_without_waiting_on_the_peer() {
	const VERSION: Version = Version::Draft18;
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new()]).with_unacked_fin();
	let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness_on(VERSION, session.clone());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async move {
		let request = requests.next().await.expect("a request");
		let _held = request.accept(publish_grant_expiring(Some(60)));
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	let mut routed = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if routed_now(&consumer, "room/alice").is_some() {
			routed = true;
			break;
		}
		settle().await;
	}
	assert!(routed, "the token must authorize the announce");

	kio::clock::sim::advance(std::time::Duration::from_secs(120)).await;
	let res = kio::clock::timeout(std::time::Duration::from_secs(1), run.as_mut())
		.await
		.expect("a lapse waits on nothing from the peer");
	assert!(matches!(res, Err(Error::Expired)), "{res:?}");
	assert!(
		routed_now(&consumer, "room/alice").is_none(),
		"a lapsed grant must retract the route"
	);
	assert_eq!(session.log.resets(), vec![crate::ietf::error::EXPIRED_AUTH_TOKEN]);
}

/// How an announce's token grant ends after its OK.
#[derive(Clone, Copy, Debug)]
enum TokenEnd {
	/// The grant's deadline passes.
	Lapsed,
	/// The acceptor revokes it as expired.
	RevokedExpired,
	/// The acceptor revokes it.
	Revoked,
}

/// A token announce whose token expires after its OK is cancelled, with RESET_STREAM and
/// STOP_SENDING carrying EXPIRED_AUTH_TOKEN, so the publisher knows to announce again with
/// a fresh token (moq-transport sections 6.4.2.3 and 9.14). A revoked token still finishes
/// the stream.
#[kio::test]
async fn a_lapsed_announce_token_cancels_its_request_as_expired() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for end in [TokenEnd::Lapsed, TokenEnd::RevokedExpired, TokenEnd::Revoked] {
			let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness(version, Vec::new());
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
				stream,
				token_publish_namespace(),
				cluster::Peer::default(),
			));
			let accepted = async { requests.next().await.expect("a request") };
			let request = match futures::future::select(std::pin::pin!(accepted), run.as_mut()).await {
				futures::future::Either::Left((request, _)) => request,
				futures::future::Either::Right((res, _)) => panic!("{version} {end:?}: ended unverified: {res:?}"),
			};
			let enforced = request.accept(publish_grant_expiring(Some(60)));
			for _ in 0..50 {
				assert!(
					futures::poll!(run.as_mut()).is_pending(),
					"{version} {end:?}: ended early"
				);
				settle().await;
			}
			assert!(
				routed_now(&consumer, "room/alice").is_some(),
				"{version} {end:?}: never routed"
			);
			assert!(
				!session.log.writes.lock().unwrap().is_empty(),
				"{version} {end:?}: no OK"
			);

			match end {
				TokenEnd::Lapsed => kio::clock::sleep(std::time::Duration::from_secs(61)).await,
				TokenEnd::RevokedExpired => enforced.revoke(crate::SessionError::Expired, "expired"),
				TokenEnd::Revoked => enforced.revoke(crate::SessionError::Unauthorized, "revoked"),
			}
			let _ = kio::clock::timeout(std::time::Duration::from_secs(1), run.as_mut())
				.await
				.unwrap_or_else(|_| panic!("{version} {end:?}: outlived its grant"));

			assert!(
				routed_now(&consumer, "room/alice").is_none(),
				"{version} {end:?}: still routed"
			);
			let (resets, stops) = (session.log.resets(), session.log.stops());
			match end {
				TokenEnd::Lapsed | TokenEnd::RevokedExpired => {
					assert_eq!(resets, vec![0x7], "{version} {end:?}");
					assert_eq!(stops, vec![0x7], "{version} {end:?}");
				}
				// Finished rather than reset; the publisher's side, left unread, is cancelled.
				TokenEnd::Revoked => {
					assert!(resets.is_empty(), "{version} {end:?}: {resets:?}");
					assert_eq!(stops, vec![crate::ietf::error::CANCELLED], "{version} {end:?}");
				}
			}
		}
	}
}

/// An update repeating its token withdraws a token-authorized announce, retracting the route
/// at once even while the withdrawal waits on a peer that never acknowledges it.
#[kio::test]
async fn a_repeated_token_update_retracts_before_the_peer_reads() {
	const VERSION: Version = Version::Draft18;
	const TOKEN: &[u8] = &[0x03, 0x00, 0xAA];
	// REQUEST_UPDATE 3 carrying the same AUTHORIZATION TOKEN twice: a count, then two
	// delta-encoded token parameters.
	let mut body = vec![3, 2, 0x03, TOKEN.len() as u8];
	body.extend(TOKEN);
	body.extend([0, TOKEN.len() as u8]);
	body.extend(TOKEN);
	let mut script = vec![ietf::PublishNamespaceUpdate::ID as u8, 0, body.len() as u8];
	script.extend(body);

	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![script]).with_unacked_fin();
	let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness_on(VERSION, session.clone());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async move {
		let request = requests.next().await.expect("a request");
		let _held = request.accept(publish_grant_expiring(None));
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	for _ in 0..200 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(run.as_mut()).is_pending(),
			"the withdrawal waits on the peer's acknowledgement"
		);
		settle().await;
	}
	assert!(
		routed_now(&consumer, "room/alice").is_none(),
		"a repeated token must retract the route without waiting on the peer"
	);
	assert!(session.log.closes().is_empty(), "the session stays up");
}

/// Per draft-18 section 10.9.1, a refused PUBLISH_NAMESPACE
/// renewal ends only that announce at once, by closing its stream, not by waiting for
/// the old 60s grant to lapse. The session stays up.
#[kio::test]
async fn a_refused_publish_namespace_renewal_ends_the_announce() {
	for version in [Version::Draft18] {
		let (mut subscriber, mut requests, _cred, _consumer, session) =
			auth_announce_harness(version, publish_namespace_update_with_token(version).await);
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();

		let answered = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
		let acceptor = {
			let answered = answered.clone();
			async move {
				// The first grant lasts 60s; the renewal is refused.
				let first = requests.next().await.expect("a request");
				let _issued = first.accept(publish_grant_expiring(Some(60)));
				answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				let renewal = requests.next().await.expect("a renewal");
				renewal.reject(crate::SessionError::Unauthorized, "no");
				answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				std::future::pending::<()>().await
			}
		};
		let mut acceptor = std::pin::pin!(acceptor);
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));

		// No time is advanced: the refusal must end the announce on its own, not by letting the
		// 60s grant lapse.
		let mut result = None;
		for _ in 0..500 {
			let _ = futures::poll!(acceptor.as_mut());
			if let std::task::Poll::Ready(res) = futures::poll!(run.as_mut()) {
				result = Some(res);
				break;
			}
			settle().await;
		}
		assert_eq!(
			answered.load(std::sync::atomic::Ordering::Relaxed),
			2,
			"acceptor never answered both tokens"
		);
		assert!(
			matches!(result, Some(Ok(()))),
			"a refused renewal ends the announce cleanly by closing the stream, got {result:?}"
		);
		assert!(
			session.log.closes().is_empty(),
			"the session must stay up: {:?}",
			session.log.closes()
		);
	}
}

/// Poll `run` until it ends, failing if it never does.
async fn run_to_end<F: std::future::Future>(mut run: std::pin::Pin<&mut F>) -> F::Output {
	for _ in 0..100 {
		if let Poll::Ready(res) = futures::poll!(run.as_mut()) {
			return res;
		}
		settle().await;
	}
	panic!("the announce never ended");
}

/// A PUBLISH_NAMESPACE for `path`, presenting no token.
fn tokenless_announce(path: &'static str) -> ietf::PublishNamespace {
	ietf::PublishNamespace {
		request_id: RequestId(1),
		track_namespace: crate::Path::from_static(path),
		params: Default::default(),
		authorization_token: None,
	}
}

/// A token an update names on an announce the session admitted is refused and never
/// reaches the acceptor: an announce is admitted by the session or by a token, and that
/// never changes. The refusal withdraws the announce.
#[kio::test]
async fn a_token_on_a_session_announce_update_is_refused() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		let (mut subscriber, mut requests, _cred, consumer, session) =
			auth_announce_harness(version, publish_namespace_update_with_token(version).await);
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			tokenless_announce("other/alice"),
			cluster::Peer::default(),
		));
		run_to_end(run).await.unwrap();
		assert_eq!(
			replies(&session.log, ietf::RequestOk::ID),
			1,
			"{version}: never admitted"
		);
		assert_eq!(
			occurrences(&session.log, b"AUTHORIZATION TOKEN on an announce admitted without one"),
			1,
			"{version}: the update was not refused"
		);
		assert!(
			requests.poll_next(&kio::Waiter::noop()).is_pending(),
			"{version}: the token reached the acceptor"
		);
		assert!(routed_now(&consumer, "other/alice").is_none(), "{version}");
		assert!(session.log.closes().is_empty(), "{version}");
	}
}

/// A tokenless PUBLISH_NAMESPACE the limit does not cover is refused UNAUTHORIZED rather
/// than acknowledged and held, so the publisher learns it at once.
#[kio::test]
async fn a_tokenless_announce_outside_the_limit_is_refused() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		let (mut subscriber, _requests, _cred, consumer, session) = auth_announce_harness(version, Vec::new());
		let probe = subscriber.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			tokenless_announce("room/alice"),
			cluster::Peer::default(),
		));
		run_to_end(run).await.unwrap();
		assert_eq!(replies(&session.log, ietf::RequestOk::ID), 0, "{version}: acknowledged");
		assert_eq!(
			replies(&session.log, ietf::RequestError::ID),
			1,
			"{version}: not refused"
		);
		assert_eq!(occurrences(&session.log, b"unauthorized: room/alice"), 1, "{version}");
		assert!(routed_now(&consumer, "room/alice").is_none(), "{version}");
		assert!(probe.state.lock().broadcasts.is_empty(), "{version}: held");
		assert!(session.log.closes().is_empty(), "{version}");
	}
}

/// A session-authorized announce ends once the limit stops covering it, rather than being
/// held for a wider limit to bring back: the publisher re-announces.
#[kio::test]
async fn a_narrowed_limit_ends_a_session_announce() {
	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		let (mut subscriber, _requests, _cred, consumer, session) = auth_announce_harness(version, Vec::new());
		let auth = subscriber.auth.clone();
		let probe = subscriber.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			tokenless_announce("other/alice"),
			cluster::Peer::default(),
		));
		for _ in 0..20 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			settle().await;
		}
		assert!(routed_now(&consumer, "other/alice").is_some(), "{version}: admitted");

		auth.handle().authorize(&crate::auth::Grant::default());
		let res = run_to_end(run).await;
		assert!(
			matches!(res, Err(Error::Stream(crate::StreamError::Unauthorized))),
			"{version}: {res:?}"
		);
		assert!(
			routed_now(&consumer, "other/alice").is_none(),
			"{version}: still routed"
		);

		// Nothing was held for the limit to bring back.
		auth.handle().authorize(&{
			let mut grant = crate::auth::Grant::default();
			grant.publish = crate::Prefix::try_from("other").unwrap().into();
			grant.subscribe = crate::Prefixes::new();
			grant.expires = None;
			grant
		});
		settle().await;
		assert!(probe.state.lock().broadcasts.is_empty(), "{version}: held");
		assert!(routed_now(&consumer, "other/alice").is_none(), "{version}: came back");
		assert!(session.log.closes().is_empty(), "{version}");
	}
}

/// A REQUEST_UPDATE carrying both a fresh token and cluster parameters applies both: the
/// renewal re-arms the grant and the HOP_PATH/ROUTE_COST re-route the advertisement,
/// answered with the renewal's single response. Before the fix the token branch
/// short-circuited the loop and the cluster parameters on the same update were dropped.
#[kio::test]
async fn an_update_applies_both_a_renewal_and_cluster_params() {
	const VERSION: Version = Version::Draft18;
	let (mut subscriber, mut requests, _cred, consumer, session) =
		auth_announce_harness(VERSION, publish_namespace_update_with_token_and_cluster(VERSION).await);
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	// A negotiated peer over a free link, so the advertised cost is the route's warm cost.
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: Some(0),
	};
	// The announce arrives already routed at cost 4; the update re-routes it to cost 0.
	let mut initial = token_publish_namespace();
	initial.params.cluster = Some(cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 4,
	});

	let acceptor = {
		async move {
			let mut held = Vec::new();
			let first = requests.next().await.expect("a request");
			held.push(first.accept(publish_grant_expiring(Some(60))));
			let renewal = requests.next().await.expect("a renewal");
			held.push(renewal.accept(publish_grant_expiring(None)));
			std::future::pending::<()>().await
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(stream, initial, peer));

	let mut rerouted = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if routed_now(&consumer, "room/alice").is_some_and(|route| route.cost.value() == 0) {
			rerouted = true;
			break;
		}
		settle().await;
	}
	assert!(
		rerouted,
		"the update's cluster parameters must re-route the announce (cost 4 to 0), not be dropped by the renewal"
	);
}

/// One PUBLISH_NAMESPACE REQUEST_UPDATE carrying a fresh token, keyed to its own Request ID,
/// optionally changing the HOP_PATH and/or ROUTE_COST, framed as the peer sends it.
async fn publish_namespace_update_token_rid(
	version: Version,
	rid: u64,
	hops: Option<cluster::HopPath>,
	cost: Option<u64>,
) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	let msg = ietf::PublishNamespaceUpdate {
		request_id: RequestId(rid),
		hops,
		cost,
		authorization_token: Some(crate::ietf::token::RequestToken(crate::setup::Token {
			kind: 0,
			value: rid.to_be_bytes().to_vec(),
		})),
	};
	writer.varint(ietf::PublishNamespaceUpdate::ID).await.unwrap();
	writer.encode(&msg).await.unwrap();
	log.writes.lock().unwrap().clone()
}

/// Two announce renewals that arrive while a first renewal's verdict is still pending are
/// each verified, and each one's cluster delta is applied, not collapsed. The middle update
/// (0x05) changes only ROUTE_COST (4 to 1) and the last (0x07) only HOP_PATH, so the final
/// cost shows the middle delta survived; the single slot this replaced dropped 0x05,
/// leaving the cost at the initial 4 and never verifying its token.
#[kio::test]
async fn two_announce_renewals_buffered_behind_a_pending_verdict_each_apply_and_answer() {
	const VERSION: Version = Version::Draft18;

	let mut script = publish_namespace_update_token_rid(VERSION, 0x03, None, None).await;
	script.extend(publish_namespace_update_token_rid(VERSION, 0x05, None, Some(1)).await);
	script.extend(publish_namespace_update_token_rid(VERSION, 0x07, Some(hop_path(&[7, 11])), None).await);
	let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness(VERSION, script);
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	// A negotiated peer over a free link, so the advertised cost is the route's warm cost.
	let peer = cluster::Peer {
		hop: Some(crate::Hop::new(9).unwrap()),
		cost: Some(0),
	};
	// The announce arrives routed at cost 4; the buffered updates re-route it.
	let mut initial = token_publish_namespace();
	initial.params.cluster = Some(cluster::Advert {
		hops: hop_path(&[7, 9]),
		cost: 4,
	});

	// Hold the first renewal (0x03) so the next two (0x05, 0x07) are read and buffered while
	// its verdict is pending: the window the single slot used to collapse.
	let release = std::sync::Arc::new(Release::default());
	let answered = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
	let acceptor = {
		let answered = answered.clone();
		let release = release.clone();
		async move {
			let first = requests.next().await.expect("a request");
			let mut held = vec![first.accept(publish_grant_expiring(None))];
			answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			let a = requests.next().await.expect("a renewal");
			release.notified().await;
			held.push(a.accept(publish_grant_expiring(None)));
			answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			loop {
				let renewal = requests.next().await.expect("a renewal");
				held.push(renewal.accept(publish_grant_expiring(None)));
				answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			}
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(stream, initial, peer));

	for _ in 0..200 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		settle().await;
	}
	release.notify_one();
	let mut both = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if answered.load(std::sync::atomic::Ordering::Relaxed) >= 4
			&& routed_now(&consumer, "room/alice").is_some_and(|route| route.cost.value() == 1)
		{
			both = true;
			break;
		}
		settle().await;
	}
	assert!(
		both,
		"both buffered updates must each be verified (4 total) and each delta applied: the \
			 middle update's cost (1), not the single-slot survivor's initial 4"
	);
}

/// Exactly MAX_REQUEST_UPDATES outstanding (the one being verified plus the queue) is within
/// the limit, so a peer holding that many is not faulted: the announce keeps running and the
/// session stays up.
#[kio::test]
async fn announce_renewals_at_the_advertised_limit_keep_the_announce() {
	const VERSION: Version = Version::Draft18;

	let last = 0x41 + 2 * (request_update::MAX_REQUEST_UPDATES - 1);
	let mut script = Vec::new();
	for rid in (0x41..=last).step_by(2) {
		script.extend(publish_namespace_update_token_rid(VERSION, rid, None, None).await);
	}
	let (mut subscriber, mut requests, _cred, _consumer, session) = auth_announce_harness(VERSION, script);
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async move {
		let first = requests.next().await.expect("a request");
		let _held = first.accept(publish_grant_expiring(None));
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	for _ in 0..2000 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(run.as_mut()).is_pending(),
			"the announce must stay up at exactly the limit"
		);
		settle().await;
	}
	assert!(
		session.log.closes().is_empty(),
		"no session close at the limit: {:?}",
		session.log.closes()
	);
}

/// A flood past MAX_REQUEST_UPDATES ends the one announce by finishing the stream, never the
/// session.
#[kio::test]
async fn an_older_draft_announce_flood_past_the_guard_ends_the_announce() {
	const VERSION: Version = Version::Draft18;

	let last = 0x41 + 2 * (request_update::MAX_REQUEST_UPDATES);
	let mut script = Vec::new();
	for rid in (0x41..=last).step_by(2) {
		script.extend(publish_namespace_update_token_rid(VERSION, rid, None, None).await);
	}
	let (mut subscriber, mut requests, _cred, _consumer, session) = auth_announce_harness(VERSION, script);
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async move {
		let first = requests.next().await.expect("a request");
		let _held = first.accept(publish_grant_expiring(None));
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	let mut result = None;
	for _ in 0..4000 {
		let _ = futures::poll!(acceptor.as_mut());
		if let std::task::Poll::Ready(r) = futures::poll!(run.as_mut()) {
			result = Some(r);
			break;
		}
		settle().await;
	}
	assert!(
		matches!(result, Some(Ok(()))),
		"a flood past the guard ends the announce with Ok: {result:?}"
	);
	assert!(
		session.log.closes().is_empty(),
		"the guard ends the announce, not the session"
	);
}

/// A flood past the guard retracts the announce at once, even while the withdrawal waits on
/// a peer that never acknowledges the finished stream.
#[kio::test]
async fn a_flood_past_the_guard_retracts_before_the_peer_reads() {
	const VERSION: Version = Version::Draft18;

	let last = 0x41 + 2 * (request_update::MAX_REQUEST_UPDATES);
	let mut script = Vec::new();
	for rid in (0x41..=last).step_by(2) {
		script.extend(publish_namespace_update_token_rid(VERSION, rid, None, None).await);
	}
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![script]).with_unacked_fin();
	let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness_on(VERSION, session.clone());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let acceptor = async move {
		let first = requests.next().await.expect("a request");
		let _held = first.accept(publish_grant_expiring(None));
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));

	// The announce attaches, then the flood overflows the guard, possibly within one poll.
	for _ in 0..200 {
		let _ = futures::poll!(acceptor.as_mut());
		assert!(
			futures::poll!(run.as_mut()).is_pending(),
			"the withdrawal waits on the peer's acknowledgement"
		);
		settle().await;
	}
	assert!(
		routed_now(&consumer, "room/alice").is_none(),
		"a flood past the guard must retract the route without waiting on the peer"
	);
	assert!(
		session.log.closes().is_empty(),
		"the guard ends the announce, not the session"
	);
}

/// Like [`auth_announce_harness`] but the session never negotiated the MoQ Auth extension,
/// so its union is `None` forever, and the application set `limit`, if any.
fn auth_announce_harness_no_ext(
	version: Version,
	limit: Option<crate::auth::Grant>,
) -> (
	Subscriber,
	crate::auth::Requests,
	origin::Consumer,
	crate::lite::test_transport::ScriptedSession,
) {
	let auth = crate::auth::Link::new(false);
	if let Some(limit) = &limit {
		auth.handle().authorize(limit);
	}
	announce_harness_with(version, auth)
}

/// An announce harness over `auth`, set up by the caller, taking its requests.
fn announce_harness_with(
	version: Version,
	auth: crate::auth::Link,
) -> (
	Subscriber,
	crate::auth::Requests,
	origin::Consumer,
	crate::lite::test_transport::ScriptedSession,
) {
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new()]);
	announce_harness_on(version, auth, session)
}

/// An announce harness over `auth` and `session`, both set up by the caller.
fn announce_harness_on(
	version: Version,
	auth: crate::auth::Link,
	session: crate::lite::test_transport::ScriptedSession,
) -> (
	Subscriber,
	crate::auth::Requests,
	origin::Consumer,
	crate::lite::test_transport::ScriptedSession,
) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let (tasks, task_set) = crate::util::TaskSet::new();
	std::mem::forget(task_set);
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());

	let requests = auth.handle().requests();

	let subscriber = Subscriber::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		crate::Hop::new(1).unwrap(),
		None,
		version,
		tasks,
		Default::default(),
	)
	.with_auth(auth);

	(subscriber, requests, consumer, session)
}

/// On a session without the AUTH extension, a token-bearing PUBLISH_NAMESPACE the limit
/// does not cover is verified by the application. Admitted on a covering grant; refused
/// UNAUTHORIZED (not admitted) on refusal. This is the standard moq-transport peer shape.
#[kio::test]
async fn a_request_token_on_a_no_auth_session_is_verified() {
	const VERSION: Version = Version::Draft18;

	// Accepted: the acceptor is consulted (proving the token path, not the permissive
	// default, which the origin model would also route) and its grant admits the announce.
	{
		let (mut subscriber, mut requests, consumer, session) =
			auth_announce_harness_no_ext(VERSION, Some(crate::auth::Grant::default()));
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
			.await
			.unwrap();
		let consulted = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
		let acceptor = {
			let consulted = consulted.clone();
			async move {
				let mut held = Vec::new();
				loop {
					let request = requests.next().await.expect("a request reaches the acceptor");
					consulted.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
					held.push(request.accept(crate::auth::Grant::all()));
				}
			}
		};
		let mut acceptor = std::pin::pin!(acceptor);
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));
		let mut routed = false;
		for _ in 0..500 {
			let _ = futures::poll!(acceptor.as_mut());
			assert!(
				futures::poll!(run.as_mut()).is_pending(),
				"the announce ended during setup"
			);
			if routed_now(&consumer, "room/alice").is_some() {
				routed = true;
				break;
			}
			settle().await;
		}
		assert!(
			routed,
			"a token on a no-auth session must be verified and admitted, not ignored"
		);
		assert!(
			consulted.load(std::sync::atomic::Ordering::Relaxed) >= 1,
			"the token must reach the acceptor, not be admitted by the permissive default"
		);
	}

	// Refused: not admitted by the permissive default.
	{
		let (mut subscriber, mut requests, consumer, session) =
			auth_announce_harness_no_ext(VERSION, Some(crate::auth::Grant::default()));
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
			.await
			.unwrap();
		let acceptor = async move {
			let request = requests.next().await.expect("a request reaches the acceptor");
			request.reject(crate::SessionError::Unauthorized, "no");
			std::future::pending::<()>().await
		};
		let mut acceptor = std::pin::pin!(acceptor);
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));
		let mut ended = false;
		for _ in 0..500 {
			let _ = futures::poll!(acceptor.as_mut());
			if futures::poll!(run.as_mut()).is_ready() {
				ended = true;
				break;
			}
			settle().await;
		}
		assert!(ended, "a refused token ends the announce");
		assert!(
			routed_now(&consumer, "room/alice").is_none(),
			"a refused token must not be admitted by the permissive default"
		);
	}
}

/// A peer that ends the announce while a renewal is still being verified ends it here too:
/// with a grant that never expires and an acceptor that never answers the renewal, only
/// the stream closing can end the request, and it must.
#[kio::test]
async fn a_closed_announce_ends_while_a_renewal_is_pending() {
	const VERSION: Version = Version::Draft18;
	let session = crate::lite::test_transport::ScriptedSession::per_stream_eof(vec![
		publish_namespace_update_with_token(VERSION).await,
	]);
	let (mut subscriber, mut requests, _cred, consumer, session) = auth_announce_harness_on(VERSION, session.clone());
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let popped = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
	let acceptor = {
		let popped = popped.clone();
		async move {
			let first = requests.next().await.expect("a request");
			let _issued = first.accept(crate::auth::Grant::all());
			popped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			let _never_answered = requests.next().await.expect("a renewal");
			popped.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			std::future::pending::<()>().await
		}
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));
	let mut ended = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		if futures::poll!(run.as_mut()).is_ready() {
			ended = true;
			break;
		}
		settle().await;
	}
	assert!(
		popped.load(std::sync::atomic::Ordering::Relaxed) >= 1,
		"the announce was token-authorized"
	);
	assert!(
		ended,
		"closing the stream ends the announce despite the pending renewal"
	);
	assert!(
		routed_now(&consumer, "room/alice").is_none(),
		"the announce is withdrawn"
	);
}

/// An update queued behind a pending renewal spends its request ID on arrival, so the
/// announce ending before the queue drains leaves no ID the peer could reuse.
#[kio::test]
async fn a_queued_update_spends_its_request_id_when_the_announce_ends() {
	const VERSION: Version = Version::Draft18;
	let queued = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::PublishNamespaceUpdate::ID).await.unwrap();
		writer
			.encode(&ietf::PublishNamespaceUpdate {
				request_id: RequestId(5),
				hops: None,
				cost: None,
				authorization_token: None,
			})
			.await
			.unwrap();
		log.writes.lock().unwrap().clone()
	};
	let session = crate::lite::test_transport::ScriptedSession::per_stream_eof(vec![
		[publish_namespace_update_with_token(VERSION).await, queued].concat(),
	]);
	let (mut subscriber, mut requests, _cred, _consumer, session) = auth_announce_harness_on(VERSION, session.clone());
	let control = subscriber.control.clone();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let acceptor = async move {
		let first = requests.next().await.expect("a request");
		let _issued = first.accept(crate::auth::Grant::all());
		let _never_answered = requests.next().await.expect("a renewal");
		std::future::pending::<()>().await
	};
	let mut acceptor = std::pin::pin!(acceptor);
	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
		stream,
		token_publish_namespace(),
		cluster::Peer::default(),
	));
	let mut ended = false;
	for _ in 0..500 {
		let _ = futures::poll!(acceptor.as_mut());
		if futures::poll!(run.as_mut()).is_ready() {
			ended = true;
			break;
		}
		settle().await;
	}
	assert!(ended, "closing the stream ends the announce");
	assert_eq!(
		control.goaway().unwrap(),
		RequestId(7),
		"the queued update's request ID was left unspent"
	);
}

/// An announcing peer's token grant is checked on its `publish` patterns: a read-only grant
/// does not admit a PUBLISH_NAMESPACE, a write-only one does.
#[kio::test]
async fn an_announce_token_needs_a_publish_grant() {
	const VERSION: Version = Version::Draft18;
	let read_only = {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefixes::all();
		grant.expires = None;
		grant
	};
	let write_only = {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::all();
		grant.subscribe = crate::Prefixes::new();
		grant.expires = None;
		grant
	};
	for (grant, admitted) in [(read_only, false), (write_only, true)] {
		let (mut subscriber, mut requests, consumer, session) =
			auth_announce_harness_no_ext(VERSION, Some(crate::auth::Grant::default()));
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
			.await
			.unwrap();
		let acceptor = async move {
			let request = requests.next().await.expect("a request reaches the acceptor");
			let _issued = request.accept(grant);
			std::future::pending::<()>().await
		};
		let mut acceptor = std::pin::pin!(acceptor);
		let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(
			stream,
			token_publish_namespace(),
			cluster::Peer::default(),
		));
		let mut ended = false;
		for _ in 0..300 {
			let _ = futures::poll!(acceptor.as_mut());
			if futures::poll!(run.as_mut()).is_ready() {
				ended = true;
				break;
			}
			if admitted && routed_now(&consumer, "room/alice").is_some() {
				break;
			}
			settle().await;
		}
		assert_eq!(
			routed_now(&consumer, "room/alice").is_some(),
			admitted,
			"admitted={admitted}"
		);
		assert_eq!(ended, !admitted, "a grant that does not cover the announce refuses it");
	}
}

/// The additive constraint: a token-LESS PUBLISH_NAMESPACE on a no-auth session (None union)
/// is admitted by the origin model exactly as before; the token path is never entered.
#[kio::test]
async fn a_token_less_request_on_a_no_auth_session_is_unchanged() {
	const VERSION: Version = Version::Draft18;
	let (mut subscriber, _requests, consumer, session) = auth_announce_harness_no_ext(VERSION, None);
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();

	let mut msg = token_publish_namespace();
	msg.authorization_token = None;

	let mut run = std::pin::pin!(subscriber.run_publish_namespace_stream(stream, msg, cluster::Peer::default()));
	let mut routed = false;
	for _ in 0..500 {
		assert!(futures::poll!(run.as_mut()).is_pending(), "the announce ended early");
		if routed_now(&consumer, "room/alice").is_some() {
			routed = true;
			break;
		}
		settle().await;
	}
	assert!(
		routed,
		"a token-less announce is admitted by the origin model as before"
	);
}

/// Holds an acceptor until the test releases it.
#[derive(Clone, Default)]
struct Release(kio::Shared<bool>);

impl Release {
	fn notify_one(&self) {
		*self.0.lock() = true;
	}

	async fn notified(&self) {
		kio::wait(|waiter| {
			self.0
				.poll(waiter, |released| match **released {
					true => Poll::Ready(()),
					false => Poll::Pending,
				})
				.map(|_| ())
		})
		.await
	}
}
