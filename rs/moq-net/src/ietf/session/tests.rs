use super::*;
use crate::model::ProduceTest;

/// The peer's IMPLEMENTATION option is read alongside what it declared, and one that
/// is not UTF-8 refuses the SETUP.
#[test]
fn peer_setup_reads_the_implementation() {
	let version = Version::Draft22;
	let encode = |value: Option<&[u8]>| {
		let mut params = ietf::Parameters::default();
		if let Some(value) = value {
			params.set_bytes(ietf::ParameterBytes::Implementation, value.to_vec());
		}
		params.encode_bytes(version).unwrap()
	};
	let options = decode_peer_setup(&encode(Some(b"moq-net-rs/1")), version, true).unwrap();
	assert_eq!(options.implementation.as_deref(), Some("moq-net-rs/1"));
	let options = decode_peer_setup(&encode(None), version, true).unwrap();
	assert_eq!(options.implementation, None);
	assert!(decode_peer_setup(&encode(Some(&[0xff])), version, true).is_err());
}

#[kio::test]
async fn announce_interest_waits_for_credit() {
	for version in [Version::Draft18] {
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let _interest = origin.consume().routes();
		let scripted = crate::lite::test_transport::ScriptedSession::new(Vec::new()).without_credit();
		let log = scripted.log.clone();
		let session = crate::driver::Transport::new(scripted.clone());
		let (driver, _goaway, _) = start(Config {
			runtime: crate::clock::sim(),
			stats: Default::default(),
			session,
			limits: Default::default(),
			client: true,
			publish: None,
			subscribe: Some(origin),
			peer_node: crate::NodeId::TEST_PEER,
			cost: None,
			version,
			path: None,
			authority: None,
			token: None,
			peer_setup_stream: None,
			peer_declared: Some(peer::Peer {
				solicit: Some(true),
				..Default::default()
			}),
			auth: crate::auth::Link::new(false),
			early_unis: Vec::new(),
			implementation: None,
			peer_implementation: Default::default(),
			extensions: Default::default(),
		})
		.unwrap();
		let mut driver = std::pin::pin!(driver);
		assert!(futures_util::poll!(driver.as_mut()).is_pending(), "{version}");
		kio::clock::sleep(std::time::Duration::from_secs(20)).await;
		assert!(
			futures_util::poll!(driver.as_mut()).is_pending(),
			"{version}: waiting for credit ended the session"
		);
		let opened = log.bi_opens();
		assert!(log.closes().is_empty());

		scripted.grant_credit();
		let _ = futures_util::poll!(driver.as_mut());
		assert!(log.bi_opens() > opened, "{version}: interest opens once credit returns");
	}
}

#[test]
fn object_overflow_is_session_fatal_but_a_stream_error_is_not() {
	let mut reader = Reader::new(
		crate::transport::boxed::RecvStream::new(crate::lite::test_transport::PendingRecv),
		Version::Draft22,
	);
	let err = stop_on_error(&mut reader, Err(SessionError::ProtocolViolation.into())).unwrap_err();
	assert_eq!(SessionError::from(&err), SessionError::ProtocolViolation);
	assert!(stop_on_error(&mut reader, Err(Error::Stream(StreamError::NotSupported))).is_ok());
	// A malformed property overflows too, but costs only its stream.
	assert!(stop_on_error(&mut reader, Err(Error::Decode(DecodeError::BoundsExceeded))).is_ok());
}

fn occurrences(log: &crate::lite::test_transport::Log, needle: &[u8]) -> usize {
	let writes = log.writes.lock().unwrap();
	writes.windows(needle.len()).filter(|window| *window == needle).count()
}

/// The peer's REQUEST_OK followed by a NAMESPACE in the base form: no cluster
/// parameters, so no HOP_PATH. Built with the crate's own writer so the framing
/// can't drift from the encoder under test.
async fn namespace_without_hop_path(version: Version) -> Vec<u8> {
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
			suffix: crate::Path::from_static("cam"),
			params: None,
		})
		.await
		.unwrap();

	let writes = log.writes.lock().unwrap();
	writes.clone()
}

/// A session that negotiated the MoQ Cluster extension requires HOP_PATH on every
/// NAMESPACE, and the draft answers a missing one by closing the session.
///
/// Driven through `start` rather than `run_subscribe_namespace` directly: the
/// stream surfaces the error either way, so only this loop's handling of it decides
/// between a close and a warning, and a test below the loop would pass regardless.
#[kio::test]
async fn a_namespace_without_a_hop_path_closes_the_session() {
	const VERSION: Version = Version::Draft18;

	// A driver that swallows the violation parks forever instead of failing, so
	// bound it: paused time makes the deadline fire the moment nothing else can run.

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	// A client asks only about what is watched.
	let _watch = origin.consume().routes();
	let session = crate::lite::test_transport::ScriptedSession::new(namespace_without_hop_path(VERSION).await);
	let log = session.log.clone();

	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: None,
		subscribe: Some(origin),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: VERSION,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		// A peer that declared its Hop ID negotiated the extension, which is what
		// makes the cluster parameters mandatory in both directions.
		peer_declared: Some(peer::Peer {
			cluster: cluster::Peer {
				hop: Some(crate::Hop::new(2).unwrap()),
				cost: None,
			},
			..Default::default()
		}),
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.expect("start the session");

	let err = kio::clock::timeout(std::time::Duration::from_secs(10), driver)
		.await
		.expect("the session ended rather than carrying on")
		.expect_err("a malformed NAMESPACE fails the session");

	assert!(is_protocol_violation(&err), "not treated as the peer's fault: {err}");
	// A session close carries a session code, so the peer is told PROTOCOL_VIOLATION
	// rather than the local table's value for whichever decode error we hit.
	let (code, reason) = log.closes().first().cloned().expect("the session was closed");
	assert_eq!(code, SessionError::ProtocolViolation.to_code());
	assert_eq!(reason, err.to_string());
}

/// A subscriber watching everything issues one SUBSCRIBE_NAMESPACE per PERMITTED
/// PREFIX, and asks for those prefixes rather than the root it mounts replies under.
/// Driven through `start` so the per-prefix fan-out is exercised, not just one stream
/// in isolation: a loop that opened a single stream would still satisfy a test that
/// called `run_subscribe_namespace` itself.
#[kio::test]
async fn every_permitted_prefix_gets_its_own_subscribe_namespace() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let scope: crate::Prefixes = ["cam", "mic"]
		.into_iter()
		.map(|prefix| crate::Prefix::try_from(prefix).unwrap())
		.collect();
	let scoped = origin
		.scope("rootns", &scope)
		.expect("scope the origin to two prefixes");
	let _watch = scoped.consume().routes();

	let gate = kio::Producer::new(true);
	let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();

	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: None,
		subscribe: Some(scoped),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: Version::Draft18,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		// The requests wait on the peer's SETUP (MoQ Hidden).
		peer_declared: Some(peer::Peer::default()),
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.expect("start the session");
	let _driver = kio::clock::sim::spawn(driver);

	// Both requests are written before either peer response, which never comes.
	for _ in 0..100 {
		if occurrences(&log, b"cam") > 0 && occurrences(&log, b"mic") > 0 {
			break;
		}
		kio::clock::sleep(std::time::Duration::from_millis(5)).await;
	}

	assert_eq!(occurrences(&log, b"cam"), 1, "one SUBSCRIBE_NAMESPACE for cam");
	assert_eq!(occurrences(&log, b"mic"), 1, "one SUBSCRIBE_NAMESPACE for mic");
	assert_eq!(occurrences(&log, b"rootns"), 0, "asked the peer for our local root");
}

/// The bytes of one SUBSCRIBE_NAMESPACE, as the session writes them.
async fn subscribe_namespace(version: Version, namespace: &str, request_id: RequestId) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	let msg = ietf::SubscribeNamespace {
		authorization_token: None,
		request_id,
		namespace: crate::Path::new(namespace).unwrap(),
		hidden: false,
	};
	writer.varint(ietf::SubscribeNamespace::ID).await.unwrap();
	writer.encode(&msg).await.unwrap();
	log.writes.lock().unwrap().clone()
}

/// Watch everything under `prefix`.
fn watch(origin: &crate::origin::Producer, prefix: &str) -> crate::origin::Routes {
	origin
		.consume()
		.scope(prefix, &crate::Prefixes::all())
		.unwrap()
		.routes()
}

/// Start a client feeding `subscribe` against a peer that answers nothing and declared
/// `solicit` (MoQ Solicit).
async fn client(
	version: Version,
	subscribe: crate::origin::Producer,
	solicit: Option<bool>,
) -> (
	crate::lite::test_transport::Log,
	kio::clock::sim::JoinHandle<Result<(), Error>>,
) {
	let gate = kio::Producer::new(true);
	let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
	client_on(version, session, subscribe, solicit).await
}

/// [`client`] over `session`.
async fn client_on(
	version: Version,
	session: crate::lite::test_transport::SinkSession,
	subscribe: crate::origin::Producer,
	solicit: Option<bool>,
) -> (
	crate::lite::test_transport::Log,
	kio::clock::sim::JoinHandle<Result<(), Error>>,
) {
	let log = session.log.clone();
	let session = crate::driver::Transport::new(session);

	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session,
		limits: Default::default(),
		client: true,
		publish: None,
		subscribe: Some(subscribe),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		peer_declared: Some(peer::Peer {
			solicit,
			..Default::default()
		}),
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.expect("start the session");
	(log, kio::clock::sim::spawn(driver))
}

/// Let the driver run until `needle` reaches the wire, or give up after a while.
async fn sent(log: &crate::lite::test_transport::Log, needle: &[u8]) -> bool {
	for _ in 0..ANNOUNCE_TURNS {
		if occurrences(log, needle) > 0 {
			return true;
		}
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	}
	false
}

/// A client asks nothing until something is watched, then only about what is.
#[kio::test]
async fn a_client_asks_only_about_what_is_watched() {
	for version in [Version::Draft18] {
		let subscribe = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let (log, _driver) = client(version, subscribe.clone(), Some(true)).await;
		let first = subscribe_namespace(version, "cam", RequestId(0)).await;
		assert!(
			!sent(&log, &first).await,
			"{version:?} asked before anything was watched"
		);

		let _cam = watch(&subscribe, "cam");
		assert!(sent(&log, &first).await, "{version:?} did not ask about the watch");
		let second = subscribe_namespace(version, "", RequestId(2)).await;
		assert!(
			!sent(&log, &second).await,
			"{version:?} asked about more than the watch"
		);
	}
}

/// Each request has a stream of its own, so even with SOLICIT the broader one waits for
/// the peer to close the narrower one's, which ends with a FIN on draft-18 and a
/// reset on draft-22: a peer that never closes it never sees the two overlap.
#[kio::test]
async fn a_broader_watch_waits_for_the_narrower_to_leave_the_wire() {
	for solicit in [None, Some(false), Some(true)] {
		for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
			let subscribe = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let _front = watch(&subscribe, "cam/front");
			let (log, _driver) = client(version, subscribe.clone(), solicit).await;
			assert!(sent(&log, b"front").await, "{version:?}");
			let opened = log.bi_opens();

			let _cam = watch(&subscribe, "cam");
			for _ in 0..ANNOUNCE_TURNS {
				kio::clock::sleep(std::time::Duration::from_millis(1)).await;
			}
			assert_eq!(log.bi_opens(), opened, "{version:?} overlapped the narrower request");
			let ended = log.trail().into_iter().any(|(_, sent)| match sent {
				crate::lite::test_transport::Sent::Finish => super::super::request_stream::fin_cancels(version),
				crate::lite::test_transport::Sent::Reset(_) | crate::lite::test_transport::Sent::ResetAt { .. } => {
					!super::super::request_stream::fin_cancels(version)
				}
				crate::lite::test_transport::Sent::Write(_) => false,
			});
			assert!(ended, "{version:?} did not end the narrower request: {:?}", log.trail());
		}
	}
}

/// A request ended while it waits on the peer for stream credit holds nothing: the
/// broader request that replaced it goes out alone once the credit arrives.
#[kio::test]
async fn a_request_ended_before_it_opened_does_not_block_the_broader_one() {
	for version in [Version::Draft22, Version::Draft23] {
		let subscribe = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let gate = kio::Producer::new(true);
		let credit = kio::Producer::new(true);
		let session =
			crate::lite::test_transport::SinkSession::gated_bi(gate.consume()).with_open_bi_gate(credit.consume());
		let (log, _driver) = client_on(version, session, subscribe.clone(), None).await;
		*credit.write().ok().unwrap() = false;
		let opened = log.bi_opens();

		let _front = watch(&subscribe, "cam/front");
		for _ in 0..ANNOUNCE_TURNS {
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		}
		let _cam = watch(&subscribe, "cam");
		for _ in 0..ANNOUNCE_TURNS {
			kio::clock::sleep(std::time::Duration::from_millis(1)).await;
		}
		*credit.write().ok().unwrap() = true;
		assert!(sent(&log, b"cam").await, "{version:?} never asked the broader prefix");
		assert_eq!(log.bi_opens(), opened + 1, "{version:?} opened the replaced request");
		assert!(!sent(&log, b"front").await, "{version:?} sent the replaced request");
	}
}

/// How many scheduling turns an advertisement gets before the count is taken. Time is
/// paused in these tests, so each turn costs nothing and only runs the driver until it
/// parks again; a busy machine cannot turn a slow announce into a passing silence.
const ANNOUNCE_TURNS: usize = 100;

/// Run a publish-only session against a peer that declared `peer_declared`, returning
/// how many times the namespace reached the wire.
///
/// The scripted peer answers nothing, so an advertisement parks after writing. That is
/// enough: the question is only whether the bytes went out unasked.
async fn announce_occurrences(peer_declared: Option<peer::Peer>) -> usize {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _cam = origin.announce("solo-cam", crate::origin::RouteInfo::new()).unwrap();

	// An open gate: an unsolicited PUBLISH_NAMESPACE can reach the wire.
	let gate = kio::Producer::new(true);
	let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();

	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: Some(origin.consume()),
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: Version::Draft18,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		peer_declared,
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.expect("start the session");
	let _driver = kio::clock::sim::spawn(driver);

	// Drive until the announce lands, rather than betting on one fixed window.
	for _ in 0..ANNOUNCE_TURNS {
		if occurrences(&log, b"solo-cam") > 0 {
			break;
		}
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	}

	occurrences(&log, b"solo-cam")
}

/// The peer's SETUP decides whether an advertisement may go out unasked, so nothing
/// can be sent before it arrives.
#[kio::test]
async fn no_announce_before_the_peer_setup() {
	assert_eq!(
		announce_occurrences(None).await,
		0,
		"advertised before knowing what the peer wants"
	);
}

/// A peer that requires solicitation hears nothing until it asks, which is the
/// behavior the IETF draft describes for a relay.
#[kio::test]
async fn a_peer_requiring_solicitation_is_not_told_unasked() {
	let declared = peer::Peer {
		solicit: Some(true),
		..Default::default()
	};

	assert_eq!(
		announce_occurrences(Some(declared)).await,
		0,
		"PUBLISH_NAMESPACE despite the peer asking to be told on request"
	);
}

/// A peer that declared nothing is told without being asked. Every relay that never
/// sends SUBSCRIBE_NAMESPACE depends on this, and the session is what wires the
/// unsolicited loop up at all.
#[kio::test]
async fn a_peer_declaring_nothing_is_told_unasked() {
	assert_eq!(
		announce_occurrences(Some(peer::Peer::default())).await,
		1,
		"no unsolicited PUBLISH_NAMESPACE"
	);
}

/// A publishing draft-18 session. Everything it needs to keep running is held here.
struct AuthSession {
	handle: crate::auth::Link,
	log: crate::lite::test_transport::Log,
	_origin: crate::origin::Producer,
	_cam: crate::AnnounceProducer,
	_gate: kio::Producer<bool>,
	_goaway: crate::goaway::Handle,
	_driver: kio::clock::sim::JoinHandle<Result<(), Error>>,
}

fn auth_session() -> AuthSession {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let cam = origin.announce("solo-cam", crate::origin::RouteInfo::new()).unwrap();

	let gate = kio::Producer::new(true);
	let session = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();

	let handle = crate::auth::Link::ietf();
	let (driver, goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: Some(origin.consume()),
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: Version::Draft18,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		peer_declared: Some(peer::Peer::default()),
		auth: handle.clone(),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.expect("start the session");
	AuthSession {
		handle,
		log,
		_origin: origin,
		_cam: cam,
		_gate: gate,
		_goaway: goaway,
		_driver: kio::clock::sim::spawn(driver),
	}
}

/// moq-transport has no AUTH stream, so a token resolves promptly rather than hanging,
/// kept with an unknown grant for the requests that name it, and the session keeps
/// working.
#[kio::test]
async fn a_token_is_kept_for_requests() {
	let session = auth_session();
	let (handle, log) = (&session.handle, &session.log);

	let auth = handle.handle().add("token").unwrap();
	kio::clock::timeout(std::time::Duration::from_secs(1), auth.answered())
		.await
		.expect("resolved promptly")
		.expect("kept for requests");
	assert_eq!(auth.grant().peek(), None, "no grant without AUTH");
	assert_eq!(handle.handle().grant().peek(), None, "no grant without AUTH");

	for _ in 0..ANNOUNCE_TURNS {
		if occurrences(log, b"solo-cam") > 0 {
			break;
		}
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	}
	assert_eq!(occurrences(log, b"solo-cam"), 1, "the session stopped advertising");
}

/// Whether the draft-18 SETUP that `start` writes offers MoQ Solicit.
async fn our_setup(extensions: crate::setup::Extensions) -> bool {
	const VERSION: Version = Version::Draft18;

	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let log = session.log.clone();
	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: None,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: VERSION,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		peer_declared: Some(peer::Peer::default()),
		auth: crate::auth::Link::ietf(),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions,
	})
	.expect("start the session");

	// The driver parks once SETUP is out.
	kio::clock::timeout(std::time::Duration::from_secs(10), driver)
		.await
		.expect_err("the session ended instead of parking after SETUP");

	let writes = log.writes.lock().unwrap().clone();
	let (setup, _) = setup::Setup::decode_slice(&writes, crate::Version::ietf(VERSION)).expect("our SETUP");
	let (params, _) = ietf::Parameters::decode_slice(&setup.parameters, VERSION).expect("its options");
	solicit::from_setup(&params, VERSION).unwrap() == Some(true)
}

/// MoQ Solicit reaches our SETUP only while this side offers it.
#[kio::test]
async fn a_declined_extension_stays_out_of_setup() {
	let all = crate::setup::Extensions::default();
	let mut no_solicit = all;
	no_solicit.solicit = false;
	assert!(our_setup(all).await);
	assert!(!our_setup(no_solicit).await);
}

/// The declared Hop ID must be the caller's own origin, whichever half carries it.
///
/// A subscribe-only session (an ingest that publishes nothing) still routes, so
/// declaring the placeholder's random id would compare incoming paths against an
/// identity no other session out of this process shares, and a route returning
/// here would never be recognized as a loop.
#[test]
fn the_hop_id_comes_from_whichever_origin_the_caller_set() {
	let ours = crate::Hop::new(42).unwrap();

	let publish = crate::origin::Config::from(ours).produce();
	assert_eq!(self_origin(Some(&publish.consume()), None), ours, "the publish half");

	let subscribe = crate::origin::Config::from(ours).produce();
	assert_eq!(self_origin(None, Some(&subscribe)), ours, "the subscribe half alone");

	// Neither half: nothing to route, so any id will do as long as it is ours.
	let publish = crate::origin::Config::from(ours).produce();
	assert_eq!(self_origin(Some(&publish.consume()), Some(&subscribe)), ours);
}

/// Drive `start` against a peer whose incoming streams die before their first
/// byte, and assert the session shrugs them off: the driver keeps running and
/// nothing closes the transport.
///
/// The dead stream is not exotic. RESET_STREAM is how a peer drops a group, and
/// QUIC does not order the reset behind the data, so it can beat the first byte
/// even when the peer wrote one. Erroring an accept loop on it tears down the
/// whole session over a single stream the peer had already given up on.
async fn a_dead_incoming_stream_is_not_fatal(session: crate::lite::test_transport::DeadStreamSession) {
	const VERSION: Version = Version::Draft18;

	// A driver that survives parks forever, so bound it: paused time makes the
	// deadline fire the moment nothing else can run.

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let log = session.log.clone();

	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: None,
		subscribe: Some(origin),
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: VERSION,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		// Pre-settled, so nothing waits on a SETUP the dead stream will never
		// carry and the dispatch loop actually runs.
		peer_declared: Some(peer::Peer::default()),
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.expect("start the session");

	kio::clock::timeout(std::time::Duration::from_secs(10), driver)
		.await
		.expect_err("the session ended over one dead stream");

	assert_eq!(log.closes(), vec![], "nothing may close the transport");
}

/// A client advertises its AUTHORITY and connection credential in the SETUP it writes on
/// its uni stream.
#[kio::test]
async fn setup_carries_the_authority_and_token() {
	const AUTHORITY: &[u8] = b"relay.example.com:4443";
	const TOKEN: &[u8] = b"connection-credential";

	// The driver parks forever once SETUP is out, so bound it: paused time makes the
	// deadline fire the moment nothing else can run.

	let version = Version::Draft18;
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let log = session.log.clone();

	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: None,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version,
		path: None,
		authority: Some(String::from_utf8(AUTHORITY.to_vec()).unwrap()),
		token: Some(crate::setup::Token {
			kind: crate::setup::Token::OUT_OF_BAND,
			value: TOKEN.to_vec(),
		}),
		peer_setup_stream: None,
		peer_declared: Some(peer::Peer::default()),
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.expect("start the session");

	kio::clock::timeout(std::time::Duration::from_secs(10), driver)
		.await
		.expect_err("the session ended instead of parking after SETUP");

	assert_eq!(
		occurrences(&log, AUTHORITY),
		1,
		"{version:?}: SETUP must carry the authority once"
	);
	assert_eq!(
		occurrences(&log, TOKEN),
		1,
		"{version:?}: SETUP must carry the token once"
	);
}

#[kio::test]
async fn a_uni_stream_dead_before_its_type_does_not_end_the_session() {
	a_dead_incoming_stream_is_not_fatal(crate::lite::test_transport::DeadStreamSession::unis(1)).await;
}

#[kio::test]
async fn a_bidi_stream_dead_before_its_header_does_not_end_the_session() {
	a_dead_incoming_stream_is_not_fatal(crate::lite::test_transport::DeadStreamSession::bis(1)).await;
}

/// moxygen resets a subgroup stream it opened but never wrote with its own CANCELLED
/// (0x1). Over raw QUIC our transport reads that code through the WebTransport space
/// and cannot map it, which used to end the session.
#[kio::test]
async fn a_uni_stream_reset_with_an_unmapped_code_does_not_end_the_session() {
	a_dead_incoming_stream_is_not_fatal(crate::lite::test_transport::DeadStreamSession::unis(1).unmapped()).await;
}

#[kio::test]
async fn a_bidi_stream_reset_with_an_unmapped_code_does_not_end_the_session() {
	a_dead_incoming_stream_is_not_fatal(crate::lite::test_transport::DeadStreamSession::bis(1).unmapped()).await;
}

/// The bytes a publisher writes at the head of a group's unidirectional stream. Built
/// with the crate's own encoder so the framing can't drift from the decoder the
/// dispatch loop runs.
async fn subgroup_header(version: Version, track_alias: u64, sub_group_id: u64) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);

	writer
		.encode(&ietf::GroupHeader {
			track_alias,
			group_id: 0,
			sub_group_id,
			publisher_priority: 128,
			flags: ietf::GroupFlags {
				has_subgroup: sub_group_id != 0,
				..Default::default()
			},
		})
		.await
		.unwrap();

	let writes = log.writes.lock().unwrap();
	writes.clone()
}

/// Run the uni dispatch loop over one incoming stream. Returns what reached the wire,
/// and the loop's result if that stream ended it.
async fn dispatch_uni(
	version: Version,
	payload: Vec<u8>,
	retired_alias: Option<u64>,
) -> (crate::lite::test_transport::Log, Option<Result<(), Error>>, Held) {
	// The peer opens one uni stream and then goes quiet, so
	// the loop is still running when the assertion is taken.
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![payload]);
	drive_unis(version, session, None, retired_alias).await
}

/// What [`drive_unis`] hands back to hold while asserting: the loop, and the SETUP stream
/// a session would keep as its GOAWAY channel.
type Held = (Unis, Option<Reader<RecvStream, crate::Version>>);

/// Run the uni dispatch loop until it stops a stream or ends. `accepted` is a SETUP
/// already read by [`accept_setup`], with the streams that raced ahead of it. Dropping
/// what it hands back drops the streams, which stop whatever they had not finished reading.
async fn drive_unis(
	version: Version,
	session: crate::lite::test_transport::ScriptedSession,
	accepted: Option<PeerSetup>,
	retired_alias: Option<u64>,
) -> (crate::lite::test_transport::Log, Option<Result<(), Error>>, Held) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let log = session.log.clone();

	let (tasks, _task_set) = TaskSet::new();
	let peer_setup = peer::PeerSetup::default();
	let subscriber = Subscriber::new(SubscriberConfig {
		control: Control::new(true),
		peer_setup: peer_setup.clone(),
		..SubscriberConfig::test(crate::driver::Transport::new(session.clone()), origin, version, tasks)
	});
	if let Some(alias) = retired_alias {
		subscriber.retire_alias(alias);
	}

	// Held so the trigger side stays alive for as long as the loop runs.
	let (_goaway, goaway) = crate::goaway::Handle::new(false);
	// Without `accepted`, the peer's SETUP has not arrived yet, which is the state a
	// group stream racing ahead of it lands in.
	let read = accepted.is_some();
	let (setup, early) = match accepted {
		Some(accepted) => (Some(accepted.stream), accepted.early),
		None => (None, Vec::new()),
	};
	let mut unis = Unis::new(
		crate::driver::Transport::new(session.clone()),
		subscriber,
		UniSetup {
			peer: Some(peer_setup),
			read,
			early,
			client: true,
			version,
			goaway,
		},
	);

	for _ in 0..100 {
		if let std::task::Poll::Ready(result) = unis.poll(&kio::Waiter::noop()) {
			return (log, Some(result), (unis, setup));
		}
		if !log.stops().is_empty() {
			break;
		}
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	}

	(log, None, (unis, setup))
}

/// A session close reads against moq-transport's registry on every path, so a peer closing
/// with a code only moq-lite assigns (0x30, NOT_SUPPORTED there) is an unknown code here.
#[kio::test]
async fn a_session_closed_with_a_moq_lite_code_reads_unknown() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22] {
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
		crate::transport::poll::Session::close(&session, 0x30, "closed by the peer");
		let (_, result, _unis) = drive_unis(version, session, None, None).await;
		let Some(Err(err)) = result else {
			panic!("{version:?}: the closed session did not end the accept loop: {result:?}");
		};
		assert_eq!(
			err.session(),
			Some(&SessionError::Unknown(0x30)),
			"{version:?}: {err:?}"
		);
	}
}

/// A peer opening uni streams at once gets a budget of them accepted per poll, leaving
/// the rest for later so the session's other tasks run in between.
#[kio::test]
async fn a_flood_of_uni_streams_yields() {
	const VERSION: Version = Version::Draft18;
	let (local, peer) = crate::transport::memory::pair(Default::default());
	let (tasks, _task_set) = TaskSet::new();
	let peer_setup = peer::PeerSetup::default();
	let subscriber = Subscriber::new(SubscriberConfig {
		control: Control::new(true),
		peer_setup: peer_setup.clone(),
		..SubscriberConfig::test(
			crate::driver::Transport::new(local.clone()),
			crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce(),
			VERSION,
			tasks,
		)
	});
	let (_goaway, goaway) = crate::goaway::Handle::new(false);
	let mut unis = Unis::new(
		crate::driver::Transport::new(local.clone()),
		subscriber,
		UniSetup {
			peer: Some(peer_setup),
			read: false,
			early: Vec::new(),
			client: true,
			version: VERSION,
			goaway,
		},
	);
	// Held open and empty, so each accepted stream waits on its type.
	let mut opened = Vec::new();
	for _ in 0..1024 {
		opened.push(peer.open_uni(Default::default()).await.unwrap());
	}

	assert!(unis.poll(&kio::Waiter::noop()).is_pending());
	assert!(
		local.poll_accept_uni(&kio::Waiter::noop()).is_ready(),
		"one poll accepted every stream"
	);
}

/// A peer opening request streams at once gets a budget of them accepted per poll,
/// leaving the rest for later so the session's other tasks run in between.
#[kio::test]
async fn a_flood_of_request_streams_yields() {
	const VERSION: Version = Version::Draft18;
	let (local, peer) = crate::transport::memory::pair(Default::default());
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let (tasks, _task_set) = TaskSet::new();
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());
	let transport = crate::driver::Transport::new(local.clone());
	let publisher = Publisher::new(PublisherConfig {
		control: Control::new(true),
		peer_setup: peer_setup.clone(),
		..PublisherConfig::test(transport.clone(), origin.consume(), VERSION)
	});
	let subscriber = Subscriber::new(SubscriberConfig {
		control: Control::new(true),
		peer_setup: peer_setup.clone(),
		..SubscriberConfig::test(transport.clone(), origin, VERSION, tasks)
	});
	let mut dispatch = Dispatch::new(transport, publisher, subscriber, VERSION);
	// Held open and empty, so each accepted stream waits on its header.
	let mut opened = Vec::new();
	for _ in 0..1024 {
		opened.push(peer.open_bi(Default::default()).await.unwrap());
	}

	assert!(dispatch.poll(&kio::Waiter::noop()).is_pending());
	assert!(
		local.poll_accept_bi(&kio::Waiter::noop()).is_ready(),
		"one poll accepted every stream"
	);
}

/// A late group must reach the dispatch loop and stop with CANCELLED.
#[kio::test]
async fn a_group_for_a_retired_alias_is_stopped_with_cancelled() {
	let (log, result, _unis) =
		dispatch_uni(Version::Draft18, subgroup_header(Version::Draft18, 7, 0).await, Some(7)).await;

	assert_eq!(
		log.stops(),
		vec![crate::ietf::error::CANCELLED],
		"the group stream must be stopped with the cancelled code",
	);
	assert!(result.is_none(), "one dropped group ended the session: {result:?}");
	assert_eq!(log.closes(), vec![], "one dropped group may not close the session");
}

/// A stream whose type has not arrived must not hold up the streams accepted after it.
///
/// QUIC opens every lower-numbered stream when a higher one arrives, so the next stream
/// accepted can be one whose bytes the peer has not sent yet, held back by connection
/// flow control that the later streams' unread data is using up. Waiting on its type
/// before reading them deadlocks the connection.
#[kio::test]
async fn a_silent_stream_does_not_hold_up_the_next() {
	let header = subgroup_header(Version::Draft18, 7, 0).await;
	let session =
		crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![Vec::new(), header]);
	let (log, result, _unis) = drive_unis(Version::Draft18, session, None, Some(7)).await;

	assert_eq!(
		log.stops(),
		vec![crate::ietf::error::CANCELLED],
		"the stream behind the silent one was never read",
	);
	assert!(result.is_none(), "the silent stream ended the session: {result:?}");
}

/// A stalled bidi header must not block a SUBSCRIBE on the next stream.
#[kio::test]
async fn a_silent_bidi_does_not_hold_up_the_next() {
	const VERSION: Version = Version::Draft18;
	let mut subscribe = Vec::new();
	let mut encoder = crate::coding::Encoder::new(&mut subscribe, VERSION.into());
	encoder.varint(ietf::Subscribe::ID).unwrap();
	ietf::Subscribe {
		new_group: None,
		request_id: RequestId(1),
		track_namespace: crate::Path::from_static("room"),
		track_name: "video".into(),
		subscriber_priority: 128,
		group_order: ietf::GroupOrder::Descending,
		filter: ietf::Filter::NextObject,
		fill: None,
		properties_wanted: true,
		forward: true,
		rendezvous: false,
		range_filters: false,
		authorization_token: None,
	}
	.encode(&mut encoder, VERSION)
	.unwrap();

	// Stall before the type, then after it while the body has not arrived.
	for stalled in [Vec::new(), vec![ietf::Subscribe::ID as u8]] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::default()).unwrap();
		let mut track = broadcast.broadcast().create_track("video", None).unwrap();
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new())
			.with_incoming_bidis(vec![stalled, subscribe.clone()]);
		let driver = bidi_driver(session, Some(origin.consume()));
		let subscribed = Box::pin(async { while track.subscription_changed().await.unwrap().is_none() {} });
		let result = kio::clock::timeout(
			std::time::Duration::from_secs(10),
			futures_util::future::select(driver, subscribed),
		)
		.await
		.expect("SUBSCRIBE behind the stalled header was never dispatched");
		assert!(
			matches!(result, futures_util::future::Either::Right(_)),
			"session ended before SUBSCRIBE"
		);
	}
}

/// Child tasks must report malformed and unknown requests to the session driver.
#[kio::test]
async fn invalid_bidi_requests_still_end_the_session() {
	for id in [ietf::Subscribe::ID, 0x3f] {
		let mut header = Vec::new();
		let mut encoder = crate::coding::Encoder::new(&mut header, Version::Draft18.into());
		encoder.varint(id).unwrap();
		encoder.slice(&[0, 0]); // Complete, empty body: malformed for SUBSCRIBE.
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![header]);
		let err = kio::clock::timeout(std::time::Duration::from_secs(10), bidi_driver(session, None))
			.await
			.expect("invalid request did not end the session")
			.expect_err("invalid request was accepted");
		if id == ietf::Subscribe::ID {
			assert!(matches!(err, Error::Decode(_)), "{err:?}");
		} else {
			assert!(matches!(err, Error::UnexpectedStream), "{err:?}");
		}
	}
}

/// Start a draft-22 session with SETUP already settled, so bidi requests run immediately.
fn bidi_driver(session: crate::lite::test_transport::ScriptedSession, publish: Option<origin::Consumer>) -> Driver {
	start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: Version::Draft18,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		peer_declared: Some(peer::Peer::default()),
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.unwrap()
	.0
}

/// A non-zero subgroup is refused on its own stream, never by closing the session.
#[kio::test]
async fn a_non_zero_subgroup_is_stopped_without_closing_the_session() {
	let (log, result, _unis) =
		dispatch_uni(Version::Draft18, subgroup_header(Version::Draft18, 7, 1).await, None).await;

	assert_eq!(log.stops(), vec![crate::ietf::error::INTERNAL_ERROR]);
	assert!(result.is_none(), "one refused subgroup ended the session: {result:?}");
	assert_eq!(log.closes(), vec![], "one refused subgroup may not close the session");
}

/// A stream type encoded for `version`, followed by a few bytes of body.
fn uni_stream(version: Version, kind: u64) -> Vec<u8> {
	let mut buf = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut buf, version.into());
	w.varint(kind).unwrap();
	w.slice(&[0; 4]);
	buf
}

/// Padding is read and dropped: no STOP_SENDING, and the session stays up.
#[kio::test]
async fn a_padding_stream_is_discarded() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let (log, result, _unis) = dispatch_uni(version, uni_stream(version, PADDING), None).await;

		assert!(
			log.stops().is_empty(),
			"{version:?}: padding was stopped: {:?}",
			log.stops()
		);
		assert!(result.is_none(), "{version:?}: padding ended the session: {result:?}");
		assert_eq!(log.closes(), vec![], "{version:?}");
	}
}

/// A server waiting on the client's SETUP holds the padding and group streams that beat
/// it, then classifies them once the session starts. The drafts say to buffer early
/// data; rejecting it reached the wire as INTERNAL_ERROR.
#[kio::test]
async fn uni_streams_before_setup_are_held_until_it_lands() {
	const VERSION: Version = Version::Draft18;

	let mut setup = Vec::new();
	setup::Setup {
		parameters: ietf::Parameters::default().encode_bytes(VERSION).unwrap(),
	}
	.encode(
		&mut crate::coding::Encoder::new(&mut setup, VERSION.into()),
		crate::Version::ietf(VERSION),
	)
	.unwrap();

	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![
		uni_stream(VERSION, PADDING),
		subgroup_header(VERSION, 7, 0).await,
		setup,
	]);
	let accepted = accept_setup(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.expect("accept the SETUP");
	assert_eq!(accepted.early.len(), 2, "both early streams are held");
	assert!(session.log.stops().is_empty(), "stopped {:?}", session.log.stops());

	// The group answers a retired subscription, so the classifier reaching it shows
	// as CANCELLED; the padding is read to its end and stops nothing.
	let (log, result, _unis) = drive_unis(VERSION, session, Some(accepted), Some(7)).await;
	assert_eq!(log.stops(), vec![crate::ietf::error::CANCELLED]);
	assert!(result.is_none(), "an early stream ended the session: {result:?}");
	assert_eq!(log.closes(), vec![]);
}

/// A silent uni stream must not prevent a later SETUP stream from being accepted.
#[kio::test]
async fn accept_setup_does_not_wait_on_an_early_stream_header() {
	const VERSION: Version = Version::Draft18;
	let setup = setup_stream(VERSION, ietf::Parameters::default(), &[]);
	let session =
		crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![Vec::new(), setup]);
	let accepted = accept_setup(&crate::driver::Transport::new(session), VERSION)
		.await
		.expect("accept the SETUP behind a silent stream");
	assert_eq!(accepted.early.len(), 1);
}

/// A stream already parked on its type can become SETUP without another accept.
#[kio::test]
async fn setup_header_wakes_its_own_early_stream() {
	use crate::transport::poll::SendStream as _;

	const VERSION: Version = Version::Draft18;
	let (local, peer) = crate::transport::memory::pair(Default::default());
	let transport = Transport::new(local);
	let _silent = peer.open_uni(Default::default()).await.unwrap();
	let mut control = peer.open_uni(Default::default()).await.unwrap();
	let mut accept = std::pin::pin!(accept_setup(&transport, VERSION));
	assert!(futures_util::poll!(accept.as_mut()).is_pending());

	let setup = setup_stream(VERSION, ietf::Parameters::default(), &[]);
	let sent = kio::wait(|waiter| control.poll_write(waiter, &setup)).await.unwrap();
	assert_eq!(sent, setup.len());
	let accepted = accept.await.unwrap();
	assert_eq!(accepted.early.len(), 1);
}

/// An unknown or invalid stream type MUST close the session, so it stops nothing on its own:
/// the session close takes the stream with it.
#[kio::test]
async fn an_unknown_uni_type_closes_the_session() {
	for (version, kind) in [
		(Version::Draft18, 0),
		// SUBGROUP_HEADER types with the reserved SUBGROUP_ID_MODE (0b11).
		(Version::Draft18, 0x56),
	] {
		let (log, result, _unis) = dispatch_uni(version, uni_stream(version, kind), None).await;

		let Some(Err(err)) = result else {
			panic!("{version:?}: type {kind:#x} did not end the session: {result:?}");
		};
		assert_eq!(SessionError::from(&err), SessionError::ProtocolViolation, "{version:?}");
		assert!(log.stops().is_empty(), "{version:?}: stopped {:?}", log.stops());
	}
}

/// The bidi dispatcher closes the session for an unknown full-width message type.
#[kio::test]
async fn an_unknown_bidi_type_closes_the_session() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for kind in [0u64, 1 << 53] {
			let mut payload = Vec::new();
			let mut w = crate::coding::Encoder::new(&mut payload, version.into());
			w.varint(kind).unwrap();
			w.slice(&ietf::message::length_bytes(0, version));
			let session =
				crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![payload]);
			let log = session.log.clone();
			let (driver, _goaway, _) = start(Config {
				runtime: crate::clock::sim(),
				stats: Default::default(),
				session: crate::driver::Transport::new(session.clone()),
				limits: Default::default(),
				client: false,
				publish: None,
				subscribe: None,
				peer_node: crate::NodeId::TEST_PEER,
				cost: None,
				version,
				path: None,
				authority: None,
				token: None,
				peer_setup_stream: None,
				peer_declared: Some(peer::Peer::default()),
				auth: crate::auth::Link::new(false),
				early_unis: Vec::new(),
				implementation: None,
				peer_implementation: Default::default(),
				extensions: Default::default(),
			})
			.unwrap();

			let err = kio::clock::timeout(std::time::Duration::from_secs(10), driver)
				.await
				.expect("unknown bidi type must end the session")
				.expect_err("unknown bidi type must fail the session");
			assert_eq!(
				SessionError::from(&err),
				SessionError::ProtocolViolation,
				"{version:?}: {kind:#x}"
			);
			assert_eq!(
				log.closes(),
				vec![(SessionError::ProtocolViolation.to_code(), err.to_string())]
			);
		}
	}
}

#[kio::test]
async fn an_invalid_group_order_closes_the_session() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (value, nested) in [
			(0u8, false),
			(3, false),
			(255, false),
			(0, true),
			(3, true),
			(255, true),
		] {
			// FILL_PARAMETERS starts in draft-22.
			if nested && version == Version::Draft18 {
				continue;
			}
			let mut body = vec![0, 1, 1, b'a', 1, b'b', 1];
			if nested && version == Version::Draft23 {
				// Draft-23 drops FILL_PARAMETERS' length: the count follows the key.
				body.extend([0x23, 1, 0x22, value]);
			} else if nested {
				body.extend([0x23, 3, 1, 0x22, value]);
			} else {
				body.extend([0x22, value]);
			}
			let mut payload = Vec::new();
			let mut w = crate::coding::Encoder::new(&mut payload, version.into());
			w.varint(ietf::Subscribe::ID).unwrap();
			w.slice(&ietf::message::length_bytes(body.len(), version));
			w.slice(&body);
			let session =
				crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![payload]);
			let log = session.log.clone();
			let (driver, _goaway, _) = start(Config {
				runtime: crate::clock::sim(),
				stats: Default::default(),
				session: crate::driver::Transport::new(session.clone()),
				client: false,
				publish: None,
				subscribe: None,
				peer_node: crate::NodeId::TEST_PEER,
				cost: None,
				version,
				path: None,
				authority: None,
				token: None,
				peer_setup_stream: None,
				peer_declared: Some(peer::Peer::default()),
				auth: crate::auth::Link::new(false),
				early_unis: Vec::new(),
				implementation: None,
				peer_implementation: Default::default(),
				extensions: Default::default(),
				limits: Default::default(),
			})
			.unwrap();
			let err = kio::clock::timeout(std::time::Duration::from_secs(10), driver)
				.await
				.expect("invalid GROUP_ORDER must close the session")
				.expect_err("invalid GROUP_ORDER must fail");
			assert_eq!(SessionError::from(&err), SessionError::ProtocolViolation);
			assert_eq!(
				log.closes(),
				vec![(SessionError::ProtocolViolation.to_code(), err.to_string())]
			);
		}
	}
}

/// A SUBSCRIBE for `room/video` whose parameters are one AUTHORIZATION TOKEN holding
/// `token`, framed as a control message.
fn subscribe_with_token(version: Version, token: &[u8]) -> Vec<u8> {
	let mut body = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut body, version.into());
	// The request ID, namespace and name; every parameter but the token defaults.
	w.slice(&[0, 1, 4, b'r', b'o', b'o', b'm', 5, b'v', b'i', b'd', b'e', b'o']);
	let mut w = crate::coding::Encoder::new(&mut body, version.into());
	w.varint(1).unwrap();
	w.varint(u64::from(ietf::ParameterBytes::AuthorizationToken)).unwrap();
	w.bytes(token).unwrap();

	let mut payload = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut payload, version.into());
	w.varint(ietf::Subscribe::ID).unwrap();
	w.slice(&ietf::message::length_bytes(body.len(), version));
	w.slice(&body);
	payload
}

/// A request's AUTHORIZATION TOKEN decodes by the SETUP option's rules, so one this
/// endpoint cannot use closes the session with the draft's code.
#[kio::test]
async fn a_request_token_that_cannot_be_used_closes_the_session() {
	for version in [Version::Draft22, Version::Draft23] {
		for (token, expected, why) in [
			(
				&[0x01, 0x07, 0x00][..],
				crate::ietf::error::session::AUTH_TOKEN_CACHE_OVERFLOW,
				"REGISTER",
			),
			(
				&[0x00, 0x07][..],
				crate::ietf::error::session::UNKNOWN_AUTH_TOKEN_ALIAS,
				"DELETE",
			),
			(
				&[0x02, 0x07][..],
				crate::ietf::error::session::UNKNOWN_AUTH_TOKEN_ALIAS,
				"USE_ALIAS",
			),
			(
				&[0x03][..],
				crate::ietf::error::session::KEY_VALUE_FORMATTING,
				"USE_VALUE without a type",
			),
			(
				&[0x04, 0x00][..],
				crate::ietf::error::session::KEY_VALUE_FORMATTING,
				"an unknown alias type",
			),
		] {
			let payload = subscribe_with_token(version, token);
			let session =
				crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_bidis(vec![payload]);
			let log = session.log.clone();
			let session = crate::driver::Transport::new(session.clone());
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let (driver, _goaway, _) = start(Config {
				runtime: crate::clock::sim(),
				stats: Default::default(),
				session,
				limits: Default::default(),
				client: false,
				publish: Some(origin.consume()),
				subscribe: None,
				peer_node: crate::NodeId::TEST_PEER,
				cost: None,
				version,
				path: None,
				authority: None,
				token: None,
				peer_setup_stream: None,
				peer_declared: Some(peer::Peer::default()),
				auth: crate::auth::Link::new(false),
				early_unis: Vec::new(),
				implementation: None,
				peer_implementation: Default::default(),
				extensions: Default::default(),
			})
			.unwrap();

			let err = kio::clock::timeout(std::time::Duration::from_secs(10), driver)
				.await
				.unwrap_or_else(|_| panic!("{version:?} {why}: the session stayed up"))
				.expect_err("the token must fail the session");
			assert_eq!(SessionError::from(&err), expected, "{version:?} {why}");
			assert_eq!(
				log.closes(),
				vec![(expected.to_code(), err.to_string())],
				"{version:?} {why}"
			);
		}
	}
}

/// A framed message: its type, a `u16` length, then `body`.
fn frame(version: Version, id: u64, body: &[u8]) -> Vec<u8> {
	let mut buf = Vec::new();
	let mut w = crate::coding::Encoder::new(&mut buf, version.into());
	w.varint(id).unwrap();
	w.slice(&ietf::message::length_bytes(body.len(), version));
	w.slice(body);
	buf
}

/// The peer's SETUP stream: a SETUP with `params`, then `after`.
fn setup_stream(version: Version, params: ietf::Parameters, after: &[u8]) -> Vec<u8> {
	let mut buf = Vec::new();
	setup::Setup {
		parameters: params.encode_bytes(version).unwrap(),
	}
	.encode(
		&mut crate::coding::Encoder::new(&mut buf, version.into()),
		crate::Version::ietf(version),
	)
	.unwrap();
	buf.extend_from_slice(after);
	buf
}

/// On draft-18 the control stream GOAWAY includes a Request ID.
fn goaway(version: Version, uri: &str, request_id: Option<u64>) -> Vec<u8> {
	let msg = ietf::GoAway {
		new_session_uri: uri.into(),
		timeout: 0,
		request_id: request_id.map(RequestId),
	};
	let mut body = Vec::new();
	msg.encode_msg(&mut crate::coding::Encoder::new(&mut body, version.into()), version)
		.unwrap();
	frame(version, ietf::GoAway::ID, &body)
}

/// The session code a client closes with after reading `stream` as the server's SETUP
/// stream, or `None` while the session stays up.
async fn client_reads_setup_stream(version: Version, stream: Vec<u8>, fin: bool) -> Option<SessionError> {
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![stream]);
	if fin {
		session.close(crate::lite::test_transport::Close::Fin);
	}
	let (_, result, _unis) = drive_unis(version, session, None, None).await;
	result.map(|result| SessionError::from(&result.expect_err("the loop ended without an error")))
}

/// What a server may not send in its SETUP closes the session with the draft's code.
#[kio::test]
async fn a_server_setup_with_path_or_authority_closes_the_session() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (param, expected) in [
			(ietf::ParameterBytes::Path, crate::ietf::error::session::INVALID_PATH),
			(
				ietf::ParameterBytes::Authority,
				crate::ietf::error::session::INVALID_AUTHORITY,
			),
		] {
			let mut params = ietf::Parameters::default();
			params.set_bytes(param, b"a".to_vec());
			let closed = client_reads_setup_stream(version, setup_stream(version, params, &[]), false).await;
			assert_eq!(closed, Some(expected), "{version:?}");
		}
	}
}

/// The server's AUTHORIZATION TOKEN is decoded even though a client has no use for it: a
/// malformed one closes the session, and a registration overflowing our cache of 0 is
/// read as the value it carries (draft-22 section 9.1.4).
#[kio::test]
async fn a_server_setup_token_decodes_by_the_setup_rules() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (token, expected) in [
			// An Alias Type of 4 does not exist.
			(&[0x04][..], Some(crate::ietf::error::session::KEY_VALUE_FORMATTING)),
			// REGISTER alias 7, type 0, empty value.
			(&[0x01, 0x07, 0x00][..], None),
		] {
			let mut params = ietf::Parameters::default();
			params.set_bytes(ietf::ParameterBytes::AuthorizationToken, token.to_vec());
			let closed = client_reads_setup_stream(version, setup_stream(version, params, &[]), false).await;
			assert_eq!(closed, expected, "{version:?} {token:?}");
		}
	}
}

/// The SETUP stream carries GOAWAYs and nothing else: anything more, or a GOAWAY that is
/// malformed, closes the session as a PROTOCOL_VIOLATION. GOAWAYs leave it up.
#[kio::test]
async fn the_setup_stream_carries_only_goaways() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let request_id = (version == Version::Draft18).then_some(0);
		let one = goaway(version, "", request_id);
		let two = [one.clone(), one.clone()].concat();
		let unknown = frame(version, 0x3f, &[]);
		let after_goaway = [one.clone(), unknown.clone()].concat();
		let mut oversized = Vec::new();
		let mut w = crate::coding::Encoder::new(&mut oversized, version.into());
		w.string(&"x".repeat(8193)).unwrap();
		w.varint(0u64).unwrap();
		let oversized = frame(version, ietf::GoAway::ID, &oversized);
		// The length covers the URI but not the timeout after it.
		let short = frame(version, ietf::GoAway::ID, &[0]);
		let mut truncated = one.clone();
		truncated.pop();

		for (after, expected, why) in [
			(&one, None, "one GOAWAY"),
			(&two, None, "two GOAWAYs"),
			(&unknown, Some(SessionError::ProtocolViolation), "an unknown message"),
			(
				&after_goaway,
				Some(SessionError::ProtocolViolation),
				"an unknown message after GOAWAY",
			),
			(&oversized, Some(SessionError::ProtocolViolation), "an 8193 byte URI"),
			(
				&short,
				Some(SessionError::ProtocolViolation),
				"a body short of its fields",
			),
			(
				&truncated,
				Some(SessionError::ProtocolViolation),
				"a body cut short by FIN",
			),
		] {
			let stream = setup_stream(version, ietf::Parameters::default(), after);
			let closed = client_reads_setup_stream(version, stream, why == "a body cut short by FIN").await;
			assert_eq!(closed, expected, "{version:?}: {why}");
		}
	}
}

#[kio::test]
async fn only_a_server_can_redirect_with_goaway() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (client, uri, reject) in [
			(false, "https://next.example", true),
			(false, "", false),
			(true, "https://next.example", false),
		] {
			let request_id = (version == Version::Draft18).then_some(u64::from(!client));
			let session = crate::lite::test_transport::ScriptedSession::new(Vec::new())
				.with_incoming_unis(vec![goaway(version, uri, request_id)]);
			let recv = session.accept_uni().await.unwrap();
			let (_handle, protocol) = crate::goaway::Handle::new(!client);
			let mut goaways = ReadGoaways::new(Reader::new(recv, version), version, client, protocol.clone());
			let result = goaways.poll(&kio::Waiter::noop());
			if reject {
				let Poll::Ready(err) = result else {
					panic!("{version:?}: accepted a client redirect")
				};
				assert_eq!(SessionError::from(&err), SessionError::ProtocolViolation);
				assert!(!protocol.going_away().is_set());
			} else {
				assert!(result.is_pending());
				assert!(protocol.going_away().is_set());
			}
		}
	}
}

#[kio::test]
async fn a_control_stream_fin_or_reset_is_a_protocol_violation() {
	use crate::lite::test_transport::{Close, DeadStreamSession, ScriptedSession};
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let session = ScriptedSession::new(Vec::new()).with_incoming_unis(vec![setup_stream(
			version,
			ietf::Parameters::default(),
			&[],
		)]);
		session.close(Close::Fin);
		let (_, result, _unis) = drive_unis(version, session, None, None).await;
		assert!(
			matches!(result, Some(Err(ref err)) if SessionError::from(err) == SessionError::ProtocolViolation),
			"{version:?}: {result:?}"
		);

		let session = DeadStreamSession::unis(1);
		let recv = session.accept_uni().await.unwrap();
		let (_handle, protocol) = crate::goaway::Handle::new(false);
		let mut goaways = ReadGoaways::new(
			Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
			version,
			true,
			protocol,
		);
		let err = control_stream_error(kio::wait(|waiter| goaways.poll(waiter)).await);
		assert_eq!(SessionError::from(&err), SessionError::ProtocolViolation, "{version:?}");
	}
}

/// A fatal error closes the session before its streams drop. A reset of our SETUP stream
/// reaching a strict peer first has it close over that, and it never sees our code.
#[kio::test]
async fn the_session_closes_before_its_streams_reset() {
	const VERSION: Version = Version::Draft22;
	let mut params = ietf::Parameters::default();
	params.set_bytes(ietf::ParameterBytes::Path, b"a".to_vec());
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_unis(vec![setup_stream(
		VERSION,
		params,
		&[],
	)]);
	let log = session.log.clone();
	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client: true,
		publish: None,
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version: VERSION,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		peer_declared: None,
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.unwrap();
	let _ = kio::clock::timeout(std::time::Duration::from_secs(10), driver).await;

	let closes = log.closes();
	assert_eq!(closes.len(), 1, "{closes:?}");
	assert_eq!(
		SessionError::from_code(closes[0].0),
		crate::ietf::error::session::INVALID_PATH
	);
	let before = log.before_close().unwrap();
	assert!(
		!before
			.trail
			.iter()
			.any(|(_, sent)| matches!(sent, crate::lite::test_transport::Sent::Reset(_))),
		"reset before the close: {before:?}"
	);
	assert!(before.stops.is_empty(), "STOP_SENDING before the close: {before:?}");
}

/// Draft-18 GOAWAY names the first peer ID past every one used, preserving the peer's
/// parity, and still admits one a reordered stream skipped below it.
#[kio::test]
async fn our_draft18_goaway_names_the_admitted_request_cutoff() {
	const VERSION: Version = Version::Draft18;
	for client in [false, true] {
		let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
		let log = session.log.clone();
		let control = Control::new(client);
		let first = u64::from(client);
		control.accept(RequestId(first)).unwrap();
		control.accept(RequestId(first + 4)).unwrap();
		let (handle, goaway_protocol) = crate::goaway::Handle::new(!client);
		let mut setup = SendSetup::new(
			crate::driver::Transport::new(session.clone()),
			VERSION,
			SetupParams {
				self_origin: Hop::new(1).unwrap(),
				cost: None,
				path: None,
				authority: None,
				token: None,
				implementation: None,
				extensions: Default::default(),
			},
			goaway_protocol,
			control.clone(),
			Default::default(),
		);
		handle.send(crate::goaway::Goaway::new()).unwrap();
		assert!(setup.poll(&kio::Waiter::noop()).is_pending());
		let sent = goaway(VERSION, "", Some(first + 6));
		assert_eq!(occurrences(&log, &sent), 1, "client={client}");
		control.accept(RequestId(first + 2)).unwrap();
		assert!(matches!(control.accept(RequestId(first + 6)), Err(Error::GoingAway)));
	}
}

/// Drive a session that reads `payloads` as bidi streams the peer opened, and return the
/// code it closed with, or `None` while it stays up.
///
/// Read off the transport, since a request task closes the session itself and the
/// scripted transport does not end the driver for it.
async fn serve_bidis(version: Version, client: bool, payloads: Vec<Vec<u8>>) -> Option<SessionError> {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_incoming_bidis(payloads);
	// The peer FINs each stream after its script, so a message it cuts short is malformed.
	session.close(crate::lite::test_transport::Close::Fin);
	let log = session.log.clone();
	let (driver, _goaway, _) = start(Config {
		runtime: crate::clock::sim(),
		stats: Default::default(),
		session: crate::driver::Transport::new(session.clone()),
		limits: Default::default(),
		client,
		publish: Some(origin.consume()),
		subscribe: None,
		peer_node: crate::NodeId::TEST_PEER,
		cost: None,
		version,
		path: None,
		authority: None,
		token: None,
		peer_setup_stream: None,
		peer_declared: Some(peer::Peer::default()),
		auth: crate::auth::Link::new(false),
		early_unis: Vec::new(),
		implementation: None,
		peer_implementation: Default::default(),
		extensions: Default::default(),
	})
	.unwrap();
	let _ = kio::clock::timeout(std::time::Duration::from_secs(10), driver).await;
	let closes = log.closes();
	// A request stream closes at the source and its task may close again; the transport
	// keeps the first, so only a disagreeing code would reach the peer.
	assert!(
		closes.iter().all(|(code, _)| *code == closes[0].0),
		"closed with different codes: {closes:?}"
	);
	closes.first().map(|(code, _)| SessionError::from_code(*code))
}

/// A request past our GOAWAY cutoff is refused with REQUEST_ERROR carrying GOING_AWAY,
/// inviting a retry on the next session.
#[kio::test]
async fn a_request_past_our_goaway_is_refused() {
	const VERSION: Version = Version::Draft18;
	let reason = b"going away";
	// A Retry Interval of 1000ms, as a draft-18 varint.
	let body = [&[0x6, 0x83, 0xe8, reason.len() as u8][..], reason].concat();
	let answer = frame(VERSION, ietf::RequestError::ID, &body);
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new());
	let log = session.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let mut refusal = refuse_going_away(stream, VERSION);
	kio::wait(|waiter| refusal.poll(waiter)).await.unwrap();
	assert_eq!(*log.writes.lock().unwrap(), answer);
}

/// A malformed request closes the session with the draft's code: a Request ID of the
/// wrong parity, a namespace or name outside its bounds, or a body that does not fill
/// its length.
#[kio::test]
async fn a_malformed_request_closes_the_session() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let subscribe = |body: &[u8]| frame(version, ietf::Subscribe::ID, body);
		// Request ID 1, the namespace "n", the name "x", and no parameters.
		let valid = [1, 1, 1, b'n', 1, b'x', 0];

		let mut oversized_name = vec![1, 1];
		let mut w = crate::coding::Encoder::new(&mut oversized_name, version.into());
		w.bytes(&[b'n'; 4096]).unwrap();
		w.bytes(b"x").unwrap();
		w.varint(0u64).unwrap();

		let mut oversized_prefix = vec![1, 1];
		let mut w = crate::coding::Encoder::new(&mut oversized_prefix, version.into());
		w.bytes(&[b'n'; 4097]).unwrap();
		w.varint(0u64).unwrap();

		let mut truncated = subscribe(&valid);
		truncated.pop();

		for (payload, expected, why) in [
			(
				frame(version, ietf::SubscribeNamespace::ID, &[0, 0, 0]),
				crate::ietf::error::session::INVALID_REQUEST_ID,
				"a Request ID with our parity",
			),
			(
				subscribe(&[1, 1, 0, 1, b'x', 0]),
				SessionError::ProtocolViolation,
				"an empty namespace field",
			),
			(
				subscribe(&oversized_name),
				SessionError::ProtocolViolation,
				"a 4097 byte full track name",
			),
			(
				frame(version, ietf::SubscribeTracks::ID, &oversized_prefix),
				SessionError::ProtocolViolation,
				"a 4097 byte SUBSCRIBE_TRACKS prefix",
			),
			(
				subscribe(&[&valid[..], &[0]].concat()),
				SessionError::ProtocolViolation,
				"a body longer than its fields",
			),
			(truncated, SessionError::ProtocolViolation, "a body cut short by FIN"),
		] {
			let closed = serve_bidis(version, true, vec![payload]).await;
			assert_eq!(closed, Some(expected), "{version:?}: {why}");
		}
	}
}

/// A SUBSCRIBE_NAMESPACE for every namespace, then `after` on the same stream.
fn subscribe_namespace_then(version: Version, request_id: u64, after: &[u8]) -> Vec<u8> {
	let mut body = Vec::new();
	ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(request_id),
		namespace: crate::Path::from_static(""),
		hidden: false,
	}
	.encode_msg(&mut crate::coding::Encoder::new(&mut body, version.into()), version)
	.unwrap();
	[frame(version, ietf::SubscribeNamespace::ID, &body), after.to_vec()].concat()
}

/// A request stream GOAWAY migrating that request alone leaves the session up, even on two
/// streams at once. An unknown message closes the session as a PROTOCOL_VIOLATION.
#[kio::test]
async fn a_request_stream_goaway_leaves_the_session_up() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let one = goaway(version, "", None);

		let distinct = vec![
			subscribe_namespace_then(version, 1, &one),
			subscribe_namespace_then(version, 3, &one),
		];
		assert!(
			serve_bidis(version, true, distinct).await.is_none(),
			"{version:?}: a GOAWAY on each of two streams"
		);

		let unknown = frame(version, 0x7e, &[]);
		let closed = serve_bidis(version, true, vec![subscribe_namespace_then(version, 1, &unknown)]).await;
		assert_eq!(closed, Some(SessionError::ProtocolViolation), "{version:?}");
	}
}

/// Each SUBSCRIBE_NAMESPACE holds one of a bounded number of places until its stream ends, and
/// those for one prefix share a cursor. One past the limit is refused inviting a retry, leaving
/// the rest alone.
#[kio::test]
async fn a_subscribe_namespace_past_the_cap_is_refused_alone() {
	for version in [Version::Draft18, Version::Draft23] {
		let (local, peer) = crate::transport::memory::pair(Default::default());
		let peer = crate::driver::Transport::new(peer);
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let _route = origin.announce("room", crate::origin::RouteInfo::new()).unwrap();
		let (tasks, _task_set) = TaskSet::new();
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let transport = crate::driver::Transport::new(local);
		let publisher = Publisher::new(PublisherConfig {
			control: Control::new(false),
			peer_setup: peer_setup.clone(),
			..PublisherConfig::test(transport.clone(), origin.consume(), version)
		});
		let subscriber = Subscriber::new(SubscriberConfig {
			control: Control::new(false),
			peer_setup: peer_setup.clone(),
			..SubscriberConfig::test(transport.clone(), origin.clone(), version, tasks)
		});
		let feeds = publisher.clone();
		let mut dispatch = Dispatch::new(transport, publisher, subscriber, version);
		let mut turn = || {
			for _ in 0..8 {
				assert!(dispatch.poll(&kio::Waiter::noop()).is_pending());
			}
		};

		let mut request_id = 0;
		let mut open = async |turn: &mut dyn FnMut()| {
			let mut stream = Stream::open(&peer, version).await.unwrap();
			stream
				.writer
				.buffer_raw(&subscribe_namespace_then(version, request_id, &[]));
			kio::wait(|waiter| stream.writer.poll_flush(waiter)).await.unwrap();
			request_id += 2;
			turn();
			kio::clock::sim::yield_now().await;
			stream
		};
		let mut held = Vec::new();
		for _ in 0..crate::session::MAX_DISCOVERY_STREAMS {
			held.push(open(&mut turn).await);
		}
		assert_eq!(feeds.feeds.len(), 1, "{version}");
		let answered =
			async |stream: &mut Stream<crate::driver::Transport, Version>| stream.reader.varint().await.unwrap();
		for stream in [0, held.len() - 1] {
			assert_eq!(answered(&mut held[stream]).await, ietf::RequestOk::ID, "{version}");
		}

		let mut over = open(&mut turn).await;
		assert_eq!(answered(&mut over).await, ietf::RequestError::ID, "{version}");
		// The length, two bytes until draft-23, then the code and a Retry Interval of 1000ms.
		let length = if version == Version::Draft18 { 2 } else { 1 };
		let refused = kio::wait(|waiter| over.reader.poll_read_exact(waiter, length + 3))
			.await
			.unwrap();
		let code = crate::ietf::error::request::EXCESSIVE_LOAD as u8;
		assert_eq!(refused[length..], [code, 0x83, 0xe8], "{version}");

		drop(held.pop());
		turn();
		let mut again = open(&mut turn).await;
		assert_eq!(answered(&mut again).await, ietf::RequestOk::ID, "{version}");
	}
}
