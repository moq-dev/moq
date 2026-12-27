use super::*;
use crate::frame::Frame;
use crate::lite::test_transport::{Close, ScriptedSession, Sent, SinkSend, SinkSession};
use crate::model::ProduceTest;
use crate::{broadcast, coding::Encode};
use futures_util::FutureExt;

/// A peer that declares no origin in its SETUP is split-horizoned by the identity
/// the caller assigned it, on the data plane and not just the announce filter.
/// Otherwise it can subscribe its way back to content that already flowed through
/// it, which is the loop the announce filter exists to prevent.
#[kio::test]
async fn serving_origin_falls_back_to_the_assigned_identity() {
	let assigned = crate::Hop::new(777).unwrap();
	let upstream = crate::Hop::new(778).unwrap();
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();

	let mut echoed_hops = Hops::new();
	echoed_hops.push(crate::Hop::UNKNOWN).unwrap();
	let _echoed = origin
		.forward(
			"echoed",
			crate::origin::RouteInfo::new()
				.with_hops(echoed_hops)
				.with_via(assigned),
		)
		.unwrap();

	let mut local_hops = Hops::new();
	local_hops.push(upstream).unwrap();
	let _local = origin
		.forward("local", crate::origin::RouteInfo::new().with_hops(local_hops))
		.unwrap();

	// A SETUP that declares no origin of its own, so only the assigned one applies.
	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);

	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(SinkSession::new(Default::default())),
		origin: origin.consume(),
		version: Version::Lite06,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::new(assigned.id()).unwrap(),
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
		subscriptions: Default::default(),
		ranges: Default::default(),
		estimate: kio::Producer::default().passive(),
	});

	let serving = kio::wait(|waiter| publisher.shared.poll_serving_origin(waiter)).await;
	use futures_util::FutureExt;
	assert!(
		serving.request("echoed/x", None).now_or_never().unwrap().is_err(),
		"served the peer its own route"
	);
	assert!(
		serving.request("local/x", None).now_or_never().is_none(),
		"withheld an independent route"
	);
}

/// Lite01/02 send the initial active set as ANNOUNCE_INIT. It must apply the
/// same per-peer route selection as the live loop: a broadcast whose only
/// route flows through the excluded hop (here the peer's assigned identity,
/// `Client::with_peer_node`) is filtered from the initial set too.
#[kio::test]
async fn announce_init_applies_route_selection() {
	let assigned = crate::Hop::new(777).unwrap();
	let clean_publisher = crate::Hop::new(778).unwrap();
	let self_origin = crate::Hop::new(1).unwrap();
	let origin = crate::origin::Config::from(self_origin).produce();

	let mut tainted_hops = Hops::new();
	tainted_hops.push(crate::Hop::UNKNOWN).unwrap();
	let _tainted = origin
		.announce(
			"echoed",
			crate::origin::RouteInfo::new()
				.with_hops(tainted_hops)
				.with_via(assigned),
		)
		.unwrap();

	let mut clean_hops = Hops::new();
	clean_hops.push(clean_publisher).unwrap();
	let _clean = origin
		.announce("local", crate::origin::RouteInfo::new().with_hops(clean_hops))
		.unwrap();

	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite01)
		.await
		.unwrap();

	let consumer = origin.consume().excluding(assigned);
	let mut announced = origin::Feed::alone(&consumer);
	let mut run = std::pin::pin!(Publisher::run_announce(
		&mut stream,
		&consumer,
		&mut announced,
		self_origin,
		Version::Lite01,
		None,
	));
	assert!(futures_util::poll!(run.as_mut()).is_pending());

	let writes = log.writes.lock().unwrap();
	assert!(
		writes.windows(b"local".len()).any(|w| w == b"local"),
		"clean broadcast in ANNOUNCE_INIT"
	);
	assert!(
		!writes.windows(b"echoed".len()).any(|w| w == b"echoed"),
		"echoed broadcast filtered from ANNOUNCE_INIT"
	);
}

/// An initial set past ANNOUNCE_INIT's one-segment cap fails the announce loudly,
/// rather than sending a message the peer refuses or silently dropping broadcasts.
#[kio::test]
async fn announce_init_past_the_cap_fails() {
	let self_origin = crate::Hop::new(1).unwrap();
	let origin = crate::origin::Config::from(self_origin).produce();
	let max = <lite::AnnounceInit as lite::Message>::MAX_SIZE;
	// Each suffix costs its length plus a varint prefix, so these overflow the cap.
	let name = "x".repeat(500);
	let _broadcasts: Vec<_> = (0..max / 500 + 1)
		.map(|i| {
			origin
				.announce(format!("{name}{i}"), crate::origin::RouteInfo::new())
				.unwrap()
		})
		.collect();

	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_bi(gate.consume());
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite02)
		.await
		.unwrap();
	let consumer = origin.consume();
	let mut announced = origin::Feed::alone(&consumer);
	let err = Publisher::run_announce(
		&mut stream,
		&consumer,
		&mut announced,
		self_origin,
		Version::Lite02,
		None,
	)
	.await
	.expect_err("an initial set past the cap");
	assert!(matches!(err, Error::Encode(crate::EncodeError::TooLarge)), "{err:?}");
}

/// A broadcast sent in ANNOUNCE_INIT is live like any other, so its end reaches
/// the peer instead of being treated as never advertised.
#[kio::test]
async fn announce_init_broadcast_ends() {
	let self_origin = crate::Hop::new(1).unwrap();
	let origin = crate::origin::Config::from(self_origin).produce();
	let cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();

	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite01)
		.await
		.unwrap();
	let consumer = origin.consume();
	let mut announced = origin::Feed::alone(&consumer);
	let mut run = std::pin::pin!(Publisher::run_announce(
		&mut stream,
		&consumer,
		&mut announced,
		self_origin,
		Version::Lite01,
		None,
	));
	assert!(futures_util::poll!(run.as_mut()).is_pending());
	drop(cam);
	kio::clock::timeout(std::time::Duration::from_secs(10), async {
		while log.writes.lock().unwrap().windows(3).filter(|w| *w == b"cam").count() < 2 {
			assert!(futures_util::poll!(run.as_mut()).is_pending());
			kio::clock::sim::yield_now().await;
		}
	})
	.await
	.expect("the initial broadcast's end was never sent");
}

/// A close that lands before the initial burst still sends it, then ends every
/// broadcast, so the peer never sees a FIN in place of ANNOUNCE_INIT.
#[kio::test]
async fn withdraw_before_init_sends_the_initial_burst() {
	let self_origin = crate::Hop::new(1).unwrap();
	let origin = crate::origin::Config::from(self_origin).produce();
	let _cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();

	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();
	let mut stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Lite01)
		.await
		.unwrap();
	let consumer = origin.consume();
	let mut announced = origin::Feed::alone(&consumer);

	let mut run = AnnounceRun::new(crate::Path::default(), self_origin, Version::Lite01);
	run.withdraw(&mut stream, &consumer, &mut announced).unwrap();
	let _ = kio::wait(|waiter| {
		Poll::Ready(run.poll(&mut stream, &consumer, &mut announced, waiter, || {
			Error::ProtocolViolation
		}))
	})
	.await;

	let writes = log.writes.lock().unwrap();
	assert_eq!(
		writes.windows(b"cam".len()).filter(|w| *w == b"cam").count(),
		2,
		"ANNOUNCE_INIT carries the broadcast, then its end follows"
	);
}

/// Decode the PROBE messages the publisher wrote. The publisher only replies on
/// a stream the subscriber opened, so there is no leading ControlType here.
fn decode_probes(bytes: &[u8], version: Version) -> Vec<lite::Probe> {
	use crate::coding::Decode as _;
	let mut slice = bytes;
	let mut out = Vec::new();
	while bytes::Buf::remaining(&slice) > 0 {
		out.push(crate::coding::decode_buf(&mut slice, version, |r, v| lite::Probe::decode(r, v)).unwrap());
	}
	out
}

/// A peer opening control streams at once gets a budget of them accepted per poll,
/// leaving the rest for later so the session's other tasks run in between.
#[kio::test]
async fn a_flood_of_control_streams_yields() {
	use crate::transport::poll::Session as _;

	let (local, peer) = crate::transport::memory::pair(Default::default());
	let (_, goaway) = crate::goaway::Handle::new(true);
	let mut publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(local.clone()),
		origin: Hop::random().produce().consume(),
		version: Version::Lite07,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
		subscriptions: Default::default(),
		ranges: Default::default(),
		estimate: kio::Producer::default().passive(),
	});
	// Held open and empty, so each accepted stream waits on its type.
	let mut opened = Vec::new();
	for _ in 0..1024 {
		opened.push(peer.open_bi(Default::default()).await.unwrap());
	}

	assert!(publisher.poll(&kio::Waiter::noop()).is_pending());
	assert!(
		local.poll_accept_bi(&kio::Waiter::noop()).is_ready(),
		"one poll accepted every stream"
	);
}

/// Build the poll-based PROBE server around a stream opened by the test peer,
/// following `estimate` as it would the supervisor's.
fn probe_server(
	session: Transport,
	stream: Stream<Transport, Version>,
	version: Version,
	estimate: &kio::Producer<crate::session::Estimate>,
) -> ProbeServe {
	let origin = Hop::random().produce();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		runtime: crate::clock::sim(),
		session,
		origin: origin.consume(),
		version,
		peer_setup: crate::lite::PeerSetup::new(false, crate::transport::Address::Setup),
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
		subscriptions: Default::default(),
		ranges: Default::default(),
		estimate: estimate.passive(),
	});
	ProbeServe::new(publisher.shared.clone(), publisher.runtime.clone(), stream)
}

async fn probe_control(transport: Transport) -> Control {
	let version = Version::Lite07;
	let stream = Stream::open(&transport, version)
		.await
		.unwrap()
		.with_log(transport.control_log());
	let estimate = kio::Producer::default();
	let probe = probe_server(transport, stream, version, &estimate);
	Control {
		shared: probe.shared.clone(),
		runtime: crate::clock::sim(),
		state: ControlState::Probe(probe),
	}
}

#[kio::test]
async fn probe_cancel_propagates_without_warning() {
	let session = ScriptedSession::new(Vec::new());
	session.close(Close::ResetStream(StreamError::Cancel.to_code()));
	let transport = Transport::new(session);
	let mut serving = probe_control(transport.clone()).await;
	let mut control = probe_control(transport).await;
	let warnings = crate::test_tracing::capture(tracing::Level::WARN, || {
		let waiter = kio::Waiter::noop();
		let Poll::Ready(Err(err)) = serving.poll_serve(&waiter) else {
			panic!("reset did not propagate")
		};
		assert_eq!(err.stream(), Some(&StreamError::Cancel));
		assert!(kio::Task::poll(&mut control, &waiter).is_ready());
	});
	assert!(warnings.is_empty(), "{warnings:?}");
}

#[kio::test]
async fn probe_fault_warns_only_on_a_live_session() {
	let transport = Transport::new(lite::test_transport::DeadStreamSession::bis(0).unmapped());
	let mut live = probe_control(transport.clone()).await;
	let mut closing = probe_control(transport.clone()).await;
	let warnings = |control: &mut Control| {
		crate::test_tracing::capture(tracing::Level::WARN, || {
			assert!(kio::Task::poll(control, &kio::Waiter::noop()).is_ready());
		})
	};
	assert_eq!(warnings(&mut live).len(), 1);
	crate::transport::poll::Session::close(&transport, SessionError::Cancel.to_code(), "");
	assert!(warnings(&mut closing).is_empty());
}

/// A session serves the last PROBE stream its peer opened: another ends the one before, whose
/// buffered targets and end leave its successor's target alone, in any order.
#[kio::test]
async fn a_new_probe_stream_replaces_the_one_before() {
	use crate::bandwidth::Rate;
	let version = Version::Lite06;
	let session = ScriptedSession::new(Vec::new());
	let transport = crate::driver::Transport::new(session.clone());
	let stream = Stream::open(&transport, version).await.unwrap();
	let estimate = kio::Producer::default();
	let mut old = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
	let shared = old.shared.clone();
	let target = shared.peer_target.consume();
	shared.set_peer_target(old.id, Rate::from_bps(1_000_000));
	assert_eq!(*target.read(), Rate::from_bps(1_000_000));

	let stream = Stream::open(&transport, version).await.unwrap();
	let new = ProbeServe::new(old.shared.clone(), crate::clock::sim(), stream);
	shared.set_peer_target(new.id, Rate::from_bps(2_000_000));
	shared.set_peer_target(old.id, Rate::from_bps(3_000_000));
	assert_eq!(*target.read(), Rate::from_bps(2_000_000));

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Err(err)) = old.poll(&waiter) else {
		panic!("the replaced stream is still served");
	};
	assert_eq!(err.stream(), Some(&StreamError::Cancel));
	assert_eq!(*target.read(), Rate::from_bps(2_000_000));

	// The one stream left lapses its own target as it ends.
	shared.set_peer_target(new.id, Rate::ZERO);
	assert_eq!(*target.read(), Rate::ZERO);
}

#[kio::test]
async fn malformed_complete_goaway_closes_the_session() {
	use kio::Task;
	for version in [Version::Lite04, Version::Lite05, Version::Lite06, Version::Lite07] {
		// A complete two-byte body with an empty URI and one unread byte.
		let session = ScriptedSession::new(vec![2, 0, 0]);
		let log = session.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let estimate = kio::Producer::default();
		let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
		let stream = probe.stream.expect("probe stream");
		let mut control = Control {
			shared: probe.shared,
			runtime: crate::clock::sim(),
			state: ControlState::Goaway { stream },
		};
		assert!(control.poll(&kio::Waiter::noop()).is_ready());
		assert_eq!(
			log.closes().first().map(|(code, _)| *code),
			Some(SessionError::ProtocolViolation.to_code()),
			"{version}"
		);
	}
}

#[kio::test]
async fn unknown_control_types_reset_only_their_stream() {
	use kio::Task;
	// An unassigned type everywhere, then types a version predates or dropped: PROBE before
	// lite-03, GOAWAY before lite-04, FETCH outside lite-05/06, TRACK before lite-05, AUTH,
	// TRACKS, and DATAGRAMS before lite-07.
	let cases = [
		(Version::Lite03, 0),
		(Version::Lite04, 0),
		(Version::Lite07, 0),
		(Version::Lite07, lite::ControlType::Probe as u8),
		(Version::Lite06, 10),
		(Version::Lite07, 10),
		(Version::Lite03, lite::ControlType::Fetch as u8),
		(Version::Lite04, lite::ControlType::Fetch as u8),
		(Version::Lite07, lite::ControlType::Fetch as u8),
		(Version::Lite02, lite::ControlType::Probe as u8),
		(Version::Lite03, lite::ControlType::Goaway as u8),
		(Version::Lite04, lite::ControlType::Track as u8),
		(Version::Lite06, lite::ControlType::Auth as u8),
		(Version::Lite06, lite::ControlType::Tracks as u8),
		(Version::Lite06, lite::ControlType::Datagrams as u8),
	];
	for (version, kind) in cases {
		let session = ScriptedSession::new(vec![kind]);
		let log = session.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let estimate = kio::Producer::default();
		let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
		let stream = probe.stream.expect("probe stream");
		let mut control = Control {
			shared: probe.shared,
			runtime: crate::clock::sim(),
			state: ControlState::Start { stream },
		};
		assert!(control.poll(&kio::Waiter::noop()).is_ready());
		assert!(log.closes().is_empty(), "{version} type {kind}: session closed");
		assert_eq!(
			log.resets(),
			vec![crate::StreamError::NotSupported.to_code()],
			"{version} type {kind}: stream not refused"
		);
		assert_eq!(
			log.stops(),
			vec![crate::StreamError::NotSupported.to_code()],
			"{version} type {kind}: peer's half not refused"
		);
	}
}

/// A PROBE stream served against a transport reporting `stats`.
struct Probing {
	estimate: kio::Producer<crate::session::Estimate>,
	log: crate::lite::test_transport::Log,
	server: ProbeServe,
	version: Version,
	_gate: kio::Producer<bool>,
}

impl Probing {
	async fn new(stats: crate::lite::test_transport::SinkStats, version: Version) -> Self {
		let gate = kio::Producer::new(true);
		let session = SinkSession::gated_bi(gate.consume()).with_stats(stats);
		let log = session.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		// The supervisor's construction-time snapshot.
		let estimate = kio::Producer::new(crate::session::Estimate::read(&session));
		let server = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
		Self {
			estimate,
			log,
			server,
			version,
			_gate: gate,
		}
	}

	/// Publish a new estimate, as the supervisor does when a sample moves.
	fn set(&self, send_rate: Option<u64>, rtt: Option<Duration>) {
		let Ok(mut estimate) = self.estimate.write() else {
			panic!("the estimate outlives the stream");
		};
		*estimate = crate::session::Estimate {
			send_rate: send_rate.map(crate::bandwidth::Rate::from_bps),
			rtt,
		};
	}

	/// Run until everything parks at `after` from now, returning every report so far.
	async fn reports(&mut self, after: Duration) -> Vec<lite::Probe> {
		let server = &mut self.server;
		let run = kio::wait(|waiter| server.poll_probe(waiter));
		assert!(kio::clock::timeout(after, run).await.is_err(), "the stream never ends");
		decode_probes(&self.log.writes.lock().unwrap(), self.version)
	}
}

/// Each PROBE field reports on its own, 0 meaning unknown: a transport measuring only one
/// still reports it (else a qmux viewer gets no RTT and stays on its fallback jitter
/// buffer), one measuring neither claims no zeroes, and lite-03, which has no RTT field,
/// sends no RTT-only report that would fire again on every RTT movement.
#[kio::test]
async fn reports_each_measured_field() {
	use crate::lite::test_transport::SinkStats;
	let rtt = Duration::from_millis(40);
	let rate = 1_000_000;
	let cases = [
		(
			Version::Lite05,
			SinkStats::default().with_rtt(rtt),
			Some((None, Some(40))),
		),
		(
			Version::Lite05,
			SinkStats::default().with_send_rate(rate),
			Some((Some(rate), None)),
		),
		(Version::Lite05, SinkStats::default(), None),
		(Version::Lite03, SinkStats::default().with_rtt(rtt), None),
		(
			Version::Lite03,
			SinkStats::default().with_send_rate(rate).with_rtt(rtt),
			Some((Some(rate), None)),
		),
	];
	for (version, stats, want) in cases {
		let probes = Probing::new(stats, version)
			.await
			.reports(Duration::from_millis(150))
			.await;
		let got: Vec<_> = probes.iter().map(|probe| (probe.bitrate, probe.rtt)).collect();
		assert_eq!(got, Vec::from_iter(want), "{version}");
	}
}

/// A bitrate that becomes unknown is worth one report: the peer is still
/// holding the last value we sent. But only one, however long the stream runs.
#[kio::test]
async fn a_bitrate_going_unknown_is_retracted_once() {
	let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
	let mut probing = Probing::new(stats, Version::Lite05).await;
	assert_eq!(probing.reports(Duration::from_millis(150)).await.len(), 1);

	// The transport stops measuring. Everything after this is unknown.
	probing.set(None, None);

	// Well past PROBE_MAX_AGE, so a stale-report timer would have fired repeatedly.
	let probes = probing.reports(Duration::from_secs(33)).await;
	assert_eq!(
		probes.len(),
		2,
		"the measurement then one retraction, not a repeating 'unknown': {probes:?}"
	);
	assert_eq!(probes[0].bitrate, Some(1_000_000));
	assert_eq!(probes[1].bitrate, None);
}

/// An estimate that never moves is refreshed once per PROBE_MAX_AGE, and costs
/// nothing in between.
#[kio::test]
async fn an_unchanged_estimate_refreshes_at_max_age() {
	let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
	let mut probing = Probing::new(stats, Version::Lite05).await;
	assert_eq!(probing.reports(Duration::from_millis(9_900)).await.len(), 1);
	assert_eq!(probing.reports(Duration::from_millis(200)).await.len(), 2);
	assert_eq!(probing.reports(Duration::from_millis(9_800)).await.len(), 2);
	assert_eq!(probing.reports(Duration::from_millis(200)).await.len(), 3);
}

/// A move past PROBE_MAX_DELTA is reported as soon as the estimate changes.
#[kio::test]
async fn a_large_move_reports_at_once() {
	let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
	let mut probing = Probing::new(stats, Version::Lite05).await;
	assert_eq!(probing.reports(Duration::from_secs(1)).await.len(), 1);

	probing.set(Some(2_000_000), None);
	let probes = probing.reports(Duration::from_millis(1)).await;
	assert_eq!(probes.len(), 2);
	assert_eq!(probes[1].bitrate, Some(2_000_000));
}

/// A smaller move waits for the threshold to decay to it, even though the
/// estimate does not change again.
#[kio::test]
async fn a_small_move_waits_for_the_threshold() {
	let stats = crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000);
	let mut probing = Probing::new(stats, Version::Lite05).await;
	assert_eq!(probing.reports(Duration::from_secs(1)).await.len(), 1);

	// 10% clears the threshold once it decays to 0.1: 10s - 0.4 * 9.9s = 6.04s
	// after the first report.
	probing.set(Some(1_100_000), None);
	assert_eq!(probing.reports(Duration::from_millis(4_990)).await.len(), 1);
	let probes = probing.reports(Duration::from_millis(100)).await;
	assert_eq!(probes.len(), 2);
	assert_eq!(probes[1].bitrate, Some(1_100_000));
}

/// Where a request waits when its requester leaves.
#[derive(Clone, Copy, Debug)]
enum Wait {
	/// On a route that would serve the broadcast on demand, but never does.
	Broadcast,
	/// On a broadcast whose track is requested but never answered.
	Track,
}

/// Drive `serve` until it ends, or everything parks: whether it ended.
async fn drive<R: Request>(serve: &mut RequestServe<R>) -> bool {
	kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| serve.poll(waiter)))
		.await
		.is_ok()
}

/// Serve an `R` request whose broadcast or track never resolves, then have the
/// requester close its send side.
async fn leave_request<R: Request>(version: Version, request: &impl Encode<Version>, wait: Wait, close: Close) {
	let case = format!("{} over {version:?}, waiting on the {wait:?}, {close:?}", R::KIND);
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	// Held, never answered.
	let mut claim = None;
	let mut held = None;
	match wait {
		Wait::Broadcast => claim = Some(origin.forward("room", crate::origin::RouteInfo::new()).unwrap()),
		Wait::Track => {
			let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let dynamic = broadcast.broadcast().requests();
			broadcast.announce().unwrap();
			held = Some((broadcast, dynamic));
		}
	}

	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
		origin: origin.consume(),
		version,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
		subscriptions: Default::default(),
		ranges: Default::default(),
		estimate: kio::Producer::default().passive(),
	});

	let mut script = Vec::new();
	request
		.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
	let session = ScriptedSession::new(script);
	let (send, recv) = kio::wait(|waiter| {
		<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
	})
	.await
	.unwrap();
	let stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
		reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	};
	let mut serve = RequestServe::<R>::new(publisher.shared.clone(), stream);
	assert!(!drive(&mut serve).await, "{case}: nothing to answer with");

	// The lookup reached the track, which stays wanted while the requester waits.
	let track = held.as_mut().map(|(_, dynamic)| {
		let track = dynamic
			.requested_track()
			.now_or_never()
			.expect("track requested")
			.unwrap();
		assert!(track.demand().wanted(), "{case}: nobody wants the track");
		track
	});

	// The lookup reached the claim, whose request stays wanted while the requester waits.
	let request = claim.as_ref().map(|claim| {
		let request = claim
			.requested()
			.now_or_never()
			.expect("broadcast requested")
			.expect("claim open");
		assert!(
			request.poll_unwanted(&kio::Waiter::noop()).is_pending(),
			"{case}: nobody wants the broadcast"
		);
		request
	});

	session.close(close);
	assert!(drive(&mut serve).await, "{case}: still serving");
	drop(serve);
	if let Some(request) = request {
		let unwanted = kio::clock::timeout(Duration::from_millis(1), request.unwanted());
		assert!(unwanted.await.is_ok(), "{case}: the broadcast is still wanted");
	}
	if let Some(track) = track {
		let mut demand = track.demand();
		let unused = kio::clock::timeout(
			Duration::from_millis(1),
			kio::wait(|waiter| crate::util::poll_unwanted(&mut demand, waiter)),
		);
		assert!(unused.await.is_ok(), "{case}: the track is still wanted");
	}

	// A subscription cut short is still a whole one, so it ends with our FIN. Any
	// other reply would read as whole if it ended short, so it resets.
	let graceful = R::GRACEFUL && matches!(close, Close::Fin);
	assert_eq!(
		session.log.resets().is_empty(),
		graceful,
		"{case}: {:?}",
		session.log.resets()
	);
}

/// A requester that closes its send direction, by FIN or reset, has terminated the
/// transaction (moq-lite: closing the send direction ends the stream), however the
/// answer is waiting. The lookup ends then, rather than pinning an upstream request
/// nobody will read.
#[kio::test]
async fn a_request_ends_when_the_requester_leaves() {
	let broadcast = crate::Path::from_static("room");
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for wait in [Wait::Broadcast, Wait::Track] {
			for close in [Close::Fin, Close::Reset] {
				let track = lite::Track {
					identity: None,
					node: None,
					broadcast: broadcast.clone(),
					track: "video".into(),
				};
				leave_request::<TrackInfoServe>(version, &track, wait, close).await;

				let subscribe = lite::Subscribe {
					order: crate::track::Order::Descending,
					identity: None,
					node: None,
					id: 0,
					broadcast: broadcast.clone(),
					track: "video".into(),
					priority: 0,
					max_delay: Some(Duration::ZERO),
					ranges: vec![lite::Range::span(None, 0, None, None)],
					meta: false,
					continues: None,
				};
				// On lite-07, a clean subscriber FIN on SUBSCRIBE means "no further updates;
				// deliver what was requested", so only Reset cancels a waiting SUBSCRIBE.
				if !(version.keeps_subscribe_open() && matches!(close, Close::Fin)) {
					leave_request::<SubscribeServe>(version, &subscribe, wait, close).await;
				}

				if version.has_fetch() {
					let fetch = lite::Fetch {
						broadcast: broadcast.clone(),
						track: "video".into(),
						priority: 0,
						group: 0,
						start_frame: 0,
						end_frame: None,
					};
					leave_request::<FetchServe>(version, &fetch, wait, close).await;
				}
			}
		}
	}
}

/// A broadcast that overflows `Path::MAX_BYTES` under a deep root is refused on its own
/// stream, never by closing the session.
#[kio::test]
async fn a_broadcast_too_long_under_the_root_is_refused_per_request() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let root = "r".repeat(crate::Path::MAX_BYTES - 2);
		let scoped = origin.consume().scope(root.as_str(), &crate::Prefixes::all()).unwrap();

		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			link: None,
			probe: lite::ProbeLevel::None,
			estimate: kio::Producer::default().passive(),
			runtime: crate::clock::sim(),
			session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
			origin: scoped,
			version,
			peer_setup,
			goaway,
			peer_node: crate::NodeId::TEST_PEER,
			subscriptions: Default::default(),
			ranges: Default::default(),
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
		});

		let mut script = Vec::new();
		lite::Subscribe {
			order: crate::track::Order::Descending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(None, 0, None, None)],
			meta: false,
			continues: None,
		}
		.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
		let session = ScriptedSession::new(script);
		let (send, recv) = kio::wait(|waiter| {
			<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
		})
		.await
		.unwrap();
		let stream = Stream::<Transport, Version> {
			writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
			reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
		};
		let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
		let served = kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| serve.poll(waiter)))
			.await
			.expect("the request was left waiting");
		assert!(served.is_ok(), "{version:?}: the session closed: {served:?}");
		assert!(
			!session.log.resets().is_empty(),
			"{version:?}: the request was not refused"
		);
	}
}

/// TRACK_INFO goes out ahead of every group stream, the most urgent included: a subscriber
/// that sent its SUBSCRIBE alongside holds the groups that beat it unread.
#[kio::test]
async fn track_info_outranks_the_track_groups() {
	let version = Version::Lite07;
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	let _track = broadcast
		.broadcast()
		.create_track("video", crate::track::Info::timed())
		.unwrap();
	broadcast.announce().unwrap();
	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		estimate: kio::Producer::default().passive(),
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
		origin: origin.consume(),
		version,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		subscriptions: Default::default(),
		ranges: Default::default(),
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
	});

	let mut script = Vec::new();
	lite::Track {
		identity: None,
		node: None,
		broadcast: crate::Path::from_static("room"),
		track: "video".into(),
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
	.unwrap();
	let session = ScriptedSession::new(script);
	let (send, recv) = kio::wait(|waiter| {
		<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
	})
	.await
	.unwrap();
	let stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
		reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	};
	let mut serve = RequestServe::<TrackInfoServe>::new(publisher.shared.clone(), stream);
	assert!(!drive(&mut serve).await, "the TRACK stream is held");

	let top = i64::from(PriorityHandle::send_order_of(0));
	assert_eq!(session.log.priorities(), [crate::coding::TRACK_INFO_SEND_ORDER]);
	assert!(crate::coding::TRACK_INFO_SEND_ORDER > top);
}

/// A lite-05/06 publisher serving `origin`, with the log of the datagrams it sends.
fn legacy_publisher(version: Version, origin: &crate::origin::Producer) -> (Publisher, Arc<Mutex<Vec<bytes::Bytes>>>) {
	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let sink = SinkSession::new(crate::lite::test_transport::Log::default()).with_datagrams(1200);
	let log = sink.log.datagrams.clone();
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		estimate: kio::Producer::default().passive(),
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(sink),
		origin: origin.consume(),
		version,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		subscriptions: Default::default(),
		ranges: Default::default(),
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
	});
	(publisher, log)
}

/// Serve `msg` as the first message of a request stream on `publisher`.
async fn legacy_request<R: Request>(
	publisher: &Publisher,
	version: Version,
	msg: &impl Encode<Version>,
) -> RequestServe<R> {
	let mut script = Vec::new();
	msg.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
	scripted_request(publisher, version, script).await
}

/// Serve `script` as what the requester sends on a request stream on `publisher`.
async fn scripted_request<R: Request>(publisher: &Publisher, version: Version, script: Vec<u8>) -> RequestServe<R> {
	let session = ScriptedSession::new(script);
	let (send, recv) = kio::wait(|waiter| {
		<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
	})
	.await
	.unwrap();
	let stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
		reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	};
	RequestServe::new(publisher.shared.clone(), stream)
}

/// Ranges an update retires before the track answers stay counted until it does, as the track
/// is asked for them until then.
#[kio::test]
async fn retired_ranges_count_until_the_track_answers() {
	let version = Version::Lite07;
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	let mut requests = broadcast.broadcast().requests();
	broadcast.announce().unwrap();
	let (mut publisher, _) = legacy_publisher(version, &origin);
	Arc::get_mut(&mut publisher.shared).unwrap().ranges = crate::session::Slots::new(4);

	let mut subscribe = legacy_subscribe(0);
	subscribe.max_delay = None;
	subscribe.ranges = vec![lite::Range::span(None, 0, None, None); 4];
	let update = lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: None,
		ranges: lite::RangeEdit::Edit {
			remove: vec![1, 2],
			add: Vec::new(),
			retune: Vec::new(),
		},
	};
	let mut script = subscribe.encode_bytes(version).unwrap().to_vec();
	script.extend_from_slice(&update.encode_bytes(version).unwrap());
	let mut serve = scripted_request::<SubscribeServe>(&publisher, version, script).await;
	assert!(!drive(&mut serve).await);
	assert_eq!(publisher.shared.ranges.available(), 1);

	let request = requests.requested_track().now_or_never().expect("requested").unwrap();
	let _track = request.accept(None);
	assert!(!drive(&mut serve).await);
	assert_eq!(publisher.shared.ranges.available(), 3);
	drop(serve);
	assert_eq!(publisher.shared.ranges.available(), 4);
}

fn legacy_track() -> lite::Track<'static> {
	lite::Track {
		identity: None,
		node: None,
		broadcast: crate::Path::from_static("room"),
		track: "events".into(),
	}
}

fn legacy_subscribe(priority: i8) -> lite::Subscribe<'static> {
	lite::Subscribe {
		order: crate::track::Order::Descending,
		identity: None,
		node: None,
		id: 0,
		broadcast: crate::Path::from_static("room"),
		track: "events".into(),
		priority,
		max_delay: Some(Duration::ZERO),
		ranges: vec![lite::Range::span(None, 0, None, None)],
		meta: false,
		continues: None,
	}
}

/// Lite-05/06: a requester reads TRACK_INFO as the name being accepted, and its SUBSCRIBE,
/// on a stream of its own, can arrive after a datagram written meanwhile. That SUBSCRIBE
/// still sends it, whether the datagram track answered the TRACK or rides beside a stream
/// track of the same name.
#[kio::test]
async fn a_subscribe_sends_the_datagrams_written_since_its_track_info() {
	for version in [Version::Lite05, Version::Lite06] {
		for stream in [false, true] {
			let case = format!("{version:?}, stream track {stream}");
			let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
			let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
			let mut datagrams = broadcast
				.broadcast()
				.create_datagrams("events", datagram::Info::default())
				.unwrap();
			let _track = stream.then(|| {
				broadcast
					.broadcast()
					.create_track("events", crate::track::Info::timed())
					.unwrap()
			});
			broadcast.announce().unwrap();
			let (publisher, log) = legacy_publisher(version, &origin);

			let mut track_info = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
			assert!(!drive(&mut track_info).await, "{case}: the TRACK stream is held");

			datagrams
				.write(crate::datagram::Datagram::new(
					crate::Timestamp::unscaled(0),
					b"between".as_slice(),
				))
				.unwrap();

			let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(-5)).await;
			assert!(!drive(&mut subscribe).await, "{case}: the subscription is live");
			assert_eq!(log.lock().unwrap().len(), 1, "{case}");
			// Beside a stream track, only the SUBSCRIBE asks for the datagrams.
			if stream {
				assert_eq!(
					datagrams.priority(),
					Some(-5),
					"{case}: the SUBSCRIBE's priority stands"
				);
			}
		}
	}
}

/// Lite-05/06: a SUBSCRIBE sent alongside its TRACK can arrive first and wait on a
/// relayed stream track's info. Once the TRACK is answered and a datagram written, the
/// waiting SUBSCRIBE still sends that datagram.
#[kio::test]
async fn a_waiting_subscribe_sends_the_datagrams_written_since_its_track_info() {
	for version in [Version::Lite05, Version::Lite06] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let _relayed = crate::model::broadcast::SourceGuard::new(broadcast.broadcast().clone(), false);
		let mut datagrams = broadcast
			.broadcast()
			.create_datagrams("events", datagram::Info::default())
			.unwrap();
		let reserved = broadcast.broadcast().reserve_track("events").unwrap();
		broadcast.announce().unwrap();
		let (publisher, log) = legacy_publisher(version, &origin);

		let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(0)).await;
		assert!(!drive(&mut subscribe).await, "{version:?}: waits on the track's info");
		let mut track_info = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
		assert!(!drive(&mut track_info).await, "{version:?}: waits on the track's info");

		let _track = reserved.accept(crate::track::Info::timed());
		assert!(!drive(&mut track_info).await, "{version:?}: the TRACK stream is held");
		datagrams
			.write(crate::datagram::Datagram::new(
				crate::Timestamp::unscaled(0),
				b"between".as_slice(),
			))
			.unwrap();
		assert!(!drive(&mut subscribe).await, "{version:?}: the subscription is live");
		assert_eq!(log.lock().unwrap().len(), 1, "{version:?}");
	}
}

/// Lite-05/06: with two TRACKs of one name open, a SUBSCRIBE reads from the older answer,
/// so a datagram written between the two still reaches the SUBSCRIBE of the first.
#[kio::test]
async fn a_subscribe_reads_from_the_oldest_hold() {
	for version in [Version::Lite05, Version::Lite06] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let mut datagrams = broadcast
			.broadcast()
			.create_datagrams("events", datagram::Info::default())
			.unwrap();
		broadcast.announce().unwrap();
		let (publisher, log) = legacy_publisher(version, &origin);

		let mut older = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
		assert!(!drive(&mut older).await, "{version:?}: the older TRACK stream is held");
		datagrams
			.write(crate::datagram::Datagram::new(
				crate::Timestamp::unscaled(0),
				b"between".as_slice(),
			))
			.unwrap();
		let mut newer = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
		assert!(!drive(&mut newer).await, "{version:?}: the newer TRACK stream is held");

		let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(0)).await;
		assert!(!drive(&mut subscribe).await, "{version:?}: the subscription is live");
		assert_eq!(log.lock().unwrap().len(), 1, "{version:?}");
	}
}

/// Lite-05/06: a hold reads the datagram track that answered its TRACK. Once that track
/// is replaced, a SUBSCRIBE reads the replacement, even while the older TRACK stays open.
#[kio::test]
async fn a_subscribe_reads_the_current_datagram_track_past_an_older_hold() {
	for version in [Version::Lite05, Version::Lite06] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let mut first = broadcast
			.broadcast()
			.create_datagrams("events", datagram::Info::default())
			.unwrap();
		broadcast.announce().unwrap();
		let (publisher, log) = legacy_publisher(version, &origin);

		let mut older = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
		assert!(!drive(&mut older).await, "{version:?}: the older TRACK stream is held");
		first
			.write(crate::datagram::Datagram::new(
				crate::Timestamp::unscaled(0),
				b"first".as_slice(),
			))
			.unwrap();
		first.finish();

		let mut current = broadcast
			.broadcast()
			.create_datagrams("events", datagram::Info::default())
			.unwrap();
		let mut track_info = legacy_request::<TrackInfoServe>(&publisher, version, &legacy_track()).await;
		assert!(!drive(&mut track_info).await, "{version:?}: the TRACK stream is held");
		current
			.write(crate::datagram::Datagram::new(
				crate::Timestamp::unscaled(0),
				b"current".as_slice(),
			))
			.unwrap();

		let mut subscribe = legacy_request::<SubscribeServe>(&publisher, version, &legacy_subscribe(0)).await;
		assert!(!drive(&mut subscribe).await, "{version:?}: the subscription is live");
		let sent = log.lock().unwrap().clone();
		assert_eq!(sent.len(), 1, "{version:?}");
		assert!(sent[0].ends_with(b"current"), "{version:?}: {sent:?}");
	}
}

/// An answered TRACK stream holds its track until the requester closes its side, by
/// FIN or reset, and the hold owes nothing a draining close would wait for. A requester
/// that leaves while the reply is still blocked on flow control lets the track go too.
#[kio::test]
async fn an_answered_track_stream_holds_the_track_until_the_requester_closes() {
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		for close in [Close::Fin, Close::Reset] {
			for blocked in [false, true] {
				let case = format!("{version:?}, {close:?}, blocked {blocked}");
				let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
				let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
				let track = broadcast
					.broadcast()
					.create_track("video", crate::track::Info::timed())
					.unwrap();
				broadcast.announce().unwrap();

				let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
				peer_setup.set(crate::lite::Setup::default()).unwrap();
				let (_, goaway) = crate::goaway::Handle::new(true);
				let publisher = Publisher::new(PublisherConfig {
					link: None,
					probe: lite::ProbeLevel::None,
					estimate: kio::Producer::default().passive(),
					runtime: crate::clock::sim(),
					session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
					origin: origin.consume(),
					version,
					peer_setup,
					goaway,
					peer_node: crate::NodeId::TEST_PEER,
					subscriptions: Default::default(),
					ranges: Default::default(),
					auth: crate::auth::Link::new(false),
					peer_grant: Default::default(),
					client: false,
				});

				let mut script = Vec::new();
				lite::Track {
					identity: None,
					node: None,
					broadcast: crate::Path::from_static("room"),
					track: "video".into(),
				}
				.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
				.unwrap();
				let session = ScriptedSession::new(script);
				let (_, recv) = kio::wait(|waiter| {
					<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(
						&session,
						waiter,
						Default::default(),
					)
				})
				.await
				.unwrap();
				// A closed gate is a reply blocked on flow control, never reopened.
				let gate = kio::Producer::new(!blocked);
				let stream = Stream::<Transport, Version> {
					writer: Writer::new(
						crate::transport::boxed::SendStream::new(SinkSend::gated(session.log.clone(), gate.consume())),
						version,
					),
					reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
				};
				let mut serve = RequestServe::<TrackInfoServe>::new(publisher.shared.clone(), stream);

				assert!(!drive(&mut serve).await, "{case}: ended before the requester closed");
				assert!(
					matches!(serve.state, RequestState::Hold { .. })
						&& matches!(serve.reply, Reply::Closing { .. }) != blocked,
					"{case}: TRACK_INFO was not answered as expected"
				);
				assert!(track.demand().wanted(), "{case}: the track was let go");
				assert_eq!(
					publisher.shared.owed.load(Ordering::Relaxed),
					usize::from(blocked),
					"{case}: only an undelivered reply owes"
				);

				session.close(close);
				assert!(drive(&mut serve).await, "{case}: still holding");
				let mut demand = track.demand();
				kio::clock::timeout(
					Duration::from_millis(1),
					kio::wait(|waiter| crate::util::poll_unwanted(&mut demand, waiter)),
				)
				.await
				.unwrap_or_else(|_| panic!("{case}: the track is still wanted"));
				// The incomplete reply is cancelled; a delivered one is not.
				assert_eq!(
					session.log.resets().is_empty(),
					!blocked,
					"{case}: {:?}",
					session.log.resets()
				);
			}
		}
	}
}

/// A pre-06 SUBSCRIBE that beats its track resolving starts at the newest group known once
/// it resolves: one cached, or one the answer reported but has yet to deliver. An answer
/// with nothing known serves every later group. Named starts, lite-01, lite-06, and joins
/// whose newest group was known on arrival keep their floors.
#[kio::test]
async fn a_pending_subscribe_joins_the_newest_group_once_resolved() {
	use crate::lite::test_transport::{Log, Sent};

	enum Answer {
		/// Groups 0 and 3 written before the SUBSCRIBE arrives, 7 after.
		Resolved,
		/// Groups 0 and 3 written and group 9 reported before the SUBSCRIBE arrives, 7 and 9 after.
		Warm,
		/// The answer holds groups 0, 3, and 7.
		Cached,
		/// The answer holds group 3 and reports group 9 as its largest.
		Reported,
		/// The answer holds nothing; groups 0, 3, and 7 follow it.
		Empty,
	}

	fn write(track: &mut track::Producer, keys: &[u64]) {
		for &key in keys {
			let mut group = track.create_empty(group::Info { start: key }).unwrap();
			group
				.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
				.unwrap();
			group.finish().unwrap();
		}
	}

	for version in [
		Version::Lite01,
		Version::Lite03,
		Version::Lite04,
		Version::Lite05,
		Version::Lite06,
	] {
		for answer in [
			Answer::Resolved,
			Answer::Warm,
			Answer::Cached,
			Answer::Reported,
			Answer::Empty,
		] {
			for start in [None, Some(0)] {
				let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
				let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
				let mut dynamic = broadcast.broadcast().requests();
				broadcast.announce().unwrap();
				let copy = broadcast.broadcast().consume().track("video").unwrap();
				let held = copy.info().into_inner();
				assert!(held.poll_ok(&kio::Waiter::noop()).is_pending());
				let request = dynamic.requested_track().await.unwrap();
				let mut staged = Some(request.stage(track::Info::timed()));
				staged.as_ref().unwrap().received();
				let mut track = None;
				if let Answer::Resolved | Answer::Warm = answer {
					let mut resolved = staged.take().unwrap().commit();
					write(&mut resolved, &[0, 3]);
					if let Answer::Warm = answer {
						resolved.report_largest(track::Position::group(9), false);
					}
					track = Some(resolved);
				}

				let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
				let _ = peer_setup.set(crate::lite::Setup::default());
				let (_, goaway) = crate::goaway::Handle::new(true);
				let log = Log::default();
				let publisher = Publisher::new(PublisherConfig {
					link: None,
					probe: lite::ProbeLevel::None,
					runtime: crate::clock::sim(),
					session: crate::driver::Transport::new(SinkSession::new(log.clone())),
					origin: origin.consume(),
					version,
					peer_setup,
					goaway,
					peer_node: crate::NodeId::TEST_PEER,
					auth: crate::auth::Link::new(false),
					peer_grant: Default::default(),
					client: false,
					subscriptions: Default::default(),
					ranges: Default::default(),
					estimate: kio::Producer::default().passive(),
				});
				let msg = lite::Subscribe {
					order: crate::track::Order::Ascending,
					identity: None,
					node: None,
					id: 0,
					broadcast: crate::Path::from_static("room"),
					track: "video".into(),
					priority: 0,
					// Lite01/02 carry no max age.
					max_delay: (version != Version::Lite01).then_some(Duration::from_secs(60)),
					ranges: vec![lite::Range::span(start, 0, None, None)],
					meta: false,
					continues: None,
				};
				let mut serve =
					SubscribeServe::start(&publisher.shared, msg, "video", broadcast.broadcast().consume()).unwrap();
				let mut writer = Writer::new(
					crate::transport::boxed::SendStream::new(SinkSend::new(Log::default())),
					version,
				);
				// Serve for a moment: a live subscription never ends on its own.
				let mut drive = async || {
					let outcome = kio::clock::timeout(
						Duration::from_millis(1),
						kio::wait(|waiter| {
							loop {
								match ready!(serve.poll(&publisher.shared, &mut writer, waiter))? {
									ControlFlow::Continue(()) => {}
									ControlFlow::Break(()) => return Poll::Ready(Ok::<_, Error>(())),
								}
							}
						}),
					)
					.await;
					assert!(outcome.is_err(), "the live subscription ended");
				};
				drive().await;

				let mut track = match answer {
					Answer::Resolved | Answer::Warm => track.take().unwrap(),
					Answer::Cached => {
						let mut staged = staged.take().unwrap();
						write(&mut staged, &[0, 3, 7]);
						staged.commit()
					}
					Answer::Reported => {
						let mut staged = staged.take().unwrap();
						write(&mut staged, &[3]);
						staged.report_largest(track::Position::group(9), false);
						staged.commit()
					}
					Answer::Empty => staged.take().unwrap().commit(),
				};
				drive().await;
				match answer {
					Answer::Resolved => write(&mut track, &[7]),
					Answer::Reported | Answer::Warm => write(&mut track, &[7, 9]),
					Answer::Empty => write(&mut track, &[0, 3, 7]),
					Answer::Cached => {}
				}
				drive().await;

				let mut streams = std::collections::BTreeMap::<_, Vec<u8>>::new();
				for (id, sent) in log.trail() {
					if let Sent::Write(bytes) = sent {
						streams.entry(id).or_default().extend(bytes);
					}
				}
				let mut keys = streams
					.values()
					.map(|bytes| {
						crate::coding::decode_buf(&mut bytes.as_slice(), version, |r, v| {
							assert_eq!(lite::DataType::decode(r, v)?, lite::DataType::Group);
							Ok(lite::Group::decode(r, v)?.key)
						})
						.unwrap()
					})
					.collect::<Vec<_>>();
				keys.sort();
				let all: &[u64] = match answer {
					Answer::Reported => &[3, 7, 9],
					Answer::Warm => &[0, 3, 7, 9],
					_ => &[0, 3, 7],
				};
				let expected: &[u64] = if start.is_some() || version.resolves_start() {
					all
				} else {
					match answer {
						Answer::Resolved => &[3, 7],
						Answer::Warm => &[9],
						Answer::Cached => &[7],
						Answer::Reported => &[9],
						Answer::Empty => &[0, 3, 7],
					}
				};
				assert_eq!(keys, expected, "{version}, start={start:?}");
				track.abort(Error::Stream(StreamError::Cancel)).unwrap();
			}
		}
	}
}

/// SUBSCRIBE_UPDATE is not a close: an update arriving while the subscription
/// resolves keeps it waiting, and the latest applies once it starts. Its wanted group
/// is state each update restates: past the largest it joins, and once that group
/// exists the same value asks for nothing more.
#[kio::test]
async fn a_subscribe_update_is_not_a_close() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();

	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let version = Version::Lite07;
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
		origin: origin.consume(),
		version,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
		subscriptions: Default::default(),
		ranges: Default::default(),
		estimate: kio::Producer::default().passive(),
	});

	let mut script = Vec::new();
	lite::Subscribe {
		order: crate::track::Order::Descending,
		identity: None,
		node: None,
		id: 0,
		broadcast: crate::Path::from_static("room"),
		track: "video".into(),
		priority: 1,
		max_delay: Some(Duration::ZERO),
		// A relay asks from its cached group, so the SUBSCRIBE is not a live-edge join.
		ranges: vec![lite::Range::span(Some(1), 0, None, None).with_policy(lite::Policy {
			priority: 1,
			order: crate::track::Order::Descending,
		})],
		meta: false,
		continues: None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
	.unwrap();
	let session = ScriptedSession::new(script);
	let (send, recv) = kio::wait(|waiter| {
		<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
	})
	.await
	.unwrap();
	let stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
		reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	};
	let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
	assert!(!drive(&mut serve).await);

	// The ranges stay where the SUBSCRIBE placed them, so each update only retunes its one.
	let update = |wanted_group, priority| lite::SubscribeUpdate {
		wanted_group,
		order: crate::track::Order::Descending,
		priority,
		max_delay: Some(Duration::ZERO),
		ranges: lite::RangeEdit::Edit {
			remove: Vec::new(),
			add: Vec::new(),
			retune: vec![(
				0,
				lite::Retune {
					policy: lite::Policy {
						priority,
						order: crate::track::Order::Descending,
					},
					max: None,
				},
			)],
		},
	};
	session.push(&update(Some(2), 3).encode_bytes(version).unwrap());
	session.push(&update(Some(2), 7).encode_bytes(version).unwrap());
	assert!(!drive(&mut serve).await, "an update ended the subscription");

	// Resolve the track with a group over the ratio: the run starts at the latest
	// priority, and its restated wanted group joins.
	let request = dynamic
		.requested_track()
		.now_or_never()
		.expect("track requested")
		.unwrap();
	let track =
		request.accept(crate::track::Info::timed().with_refresh(crate::track::Refresh::default().with_ratio(1)));
	let mut group = track.create_empty(group::Info { start: 1 }).unwrap();
	for frame in [&b"key"[..], b"abc", b"d"] {
		group.write_frame(Frame::new(group.key_time(), frame)).unwrap();
	}
	group.finish().unwrap();
	assert!(!drive(&mut serve).await, "the subscription ended");
	let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
		panic!("the subscription is not running");
	};
	assert_eq!(run.steer_tx.read().priority, 7, "the update was lost");
	assert_eq!(track.demand().wanted_start(), Some(2), "the refresh request was lost");

	// The asked-for group arrives, over the ratio too. A restated wanted group is now
	// stale, so it is not another join.
	let mut group = track.create_empty(group::Info { start: 2 }).unwrap();
	for frame in [&b"key"[..], b"abc", b"d"] {
		group.write_frame(Frame::new(group.key_time(), frame)).unwrap();
	}
	group.finish().unwrap();
	session.push(&update(Some(2), 5).encode_bytes(version).unwrap());
	assert!(!drive(&mut serve).await, "the subscription ended");
	let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
		panic!("the subscription is not running");
	};
	assert_eq!(run.steer_tx.read().priority, 5, "the update was lost");
	assert_eq!(track.demand().wanted_start(), Some(2), "a stale wanted group joined");
}

/// A lite-07 SUBSCRIBE to `room/video`, served until it runs.
struct Running {
	serve: RequestServe<SubscribeServe>,
	session: ScriptedSession,
	track: track::Producer,
	_broadcast: crate::origin::Route,
	_origin: crate::origin::Producer,
}

/// The SUBSCRIBE [`running`] sends, which an update restates to change nothing.
fn running_update() -> lite::SubscribeUpdate {
	lite::SubscribeUpdate {
		wanted_group: None,
		order: crate::track::Order::Descending,
		priority: 0,
		max_delay: Some(Duration::from_secs(3600)),
		ranges: lite::RangeEdit::Edit {
			remove: Vec::new(),
			add: Vec::new(),
			retune: Vec::new(),
		},
	}
}

/// An update that gives the running subscription's one range `priority`.
fn retuned(priority: i8) -> lite::SubscribeUpdate {
	lite::SubscribeUpdate {
		ranges: lite::RangeEdit::Edit {
			remove: Vec::new(),
			add: Vec::new(),
			retune: vec![(
				0,
				lite::Retune {
					policy: lite::Policy {
						priority,
						order: crate::track::Order::Descending,
					},
					max: None,
				},
			)],
		},
		..running_update()
	}
}

async fn running() -> Running {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();

	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let version = Version::Lite07;
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		estimate: kio::Producer::default().passive(),
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(ScriptedSession::new(Vec::new())),
		origin: origin.consume(),
		version,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		subscriptions: Default::default(),
		ranges: Default::default(),
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
	});

	let mut script = Vec::new();
	lite::Subscribe {
		order: crate::track::Order::Descending,
		identity: None,
		node: None,
		id: 0,
		broadcast: crate::Path::from_static("room"),
		track: "video".into(),
		priority: 0,
		max_delay: Some(Duration::from_secs(3600)),
		ranges: vec![lite::Range::span(None, 0, None, None)],
		meta: false,
		continues: None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
	.unwrap();
	let session = ScriptedSession::new(script);
	let (send, recv) = kio::wait(|waiter| {
		<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
	})
	.await
	.unwrap();
	let stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
		reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	};
	let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
	assert!(!drive(&mut serve).await);
	let track = dynamic
		.requested_track()
		.now_or_never()
		.expect("track requested")
		.unwrap()
		.accept(crate::track::Info::timed());
	assert!(!drive(&mut serve).await, "the subscription ended");
	assert!(
		matches!(serve.state, RequestState::Serve(SubscribeServe::Run(_))),
		"the subscription is not running"
	);
	Running {
		serve,
		session,
		track,
		_broadcast: broadcast,
		_origin: origin,
	}
}

/// The steer of a running subscription.
fn steer(serve: &RequestServe<SubscribeServe>) -> &kio::Producer<Steer> {
	let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
		panic!("the subscription is not running");
	};
	&run.steer_tx
}

/// A subscription that always has another group ready yields within its budget, so a
/// sibling (the transport's driver, say) runs between its polls. Without it, one poll
/// served every group the producer kept appending and starved the rest of the runtime
/// (a go publisher's 2.5 ms audio groups timed its session out).
#[kio::test]
async fn a_busy_subscription_yields_to_its_siblings() {
	/// `RequestServe`'s passes per poll; each serves at most one group.
	const BUDGET: u64 = 32;
	const GROUPS: u64 = 2_000;
	const BATCH: u64 = 1_000;

	type Task = Box<dyn FnMut(&kio::Waiter) -> Poll<()>>;

	let Running {
		mut serve,
		session,
		track,
		_broadcast,
		_origin,
	} = running().await;
	let RequestState::Serve(SubscribeServe::Run(run)) = &serve.state else {
		unreachable!()
	};
	let outcomes = run.ctx.outcomes.clone();

	let mut tasks: kio::Tasks<Task> = kio::Tasks::new();

	// The producer appends a batch of ready groups on each of its turns.
	// Keep the track open after the producer task finishes its last batch.
	let producer = track.clone();
	let mut appended = 0;
	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		for _ in 0..BATCH.min(GROUPS - appended) {
			let mut group = producer.create_empty(group::Info { start: appended }).unwrap();
			group
				.write_frame(Frame::new(
					crate::Timestamp::from_millis(appended).unwrap(),
					b"x".as_slice(),
				))
				.unwrap();
			group.finish().unwrap();
			appended += 1;
		}
		if appended == GROUPS {
			return Poll::Ready(());
		}
		waiter.waker().wake_by_ref();
		Poll::Pending
	}));

	// Stands in for the transport's driver: it only needs a turn.
	let turns = Arc::new(AtomicU64::new(0));
	let counted = turns.clone();
	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		counted.fetch_add(1, Ordering::Relaxed);
		waiter.waker().wake_by_ref();
		Poll::Pending
	}));

	tasks.push(Box::new(move |waiter: &kio::Waiter| {
		serve.poll(waiter).map(|res| res.expect("serve"))
	}));

	let mut polls = 0;
	kio::wait(|owner| {
		if outcomes.opened.load(Ordering::Relaxed) >= GROUPS {
			return Poll::Ready(());
		}
		let before = outcomes.opened.load(Ordering::Relaxed);
		assert!(tasks.poll(owner).is_pending(), "the serve never ends");
		polls += 1;
		let served = outcomes.opened.load(Ordering::Relaxed) - before;
		assert!(served <= BUDGET, "one poll served {served} groups");
		assert_eq!(turns.load(Ordering::Relaxed), polls, "the sibling missed a turn");
		assert!(polls <= 2 * GROUPS, "the serve stalled");
		Poll::Pending
	})
	.await;
	assert!(
		session.log.resets().is_empty(),
		"a group was reset: {:?}",
		session.log.resets()
	);
}

/// A requester streaming SUBSCRIBE_UPDATEs gets at most a budget of them applied per
/// poll, so its siblings run between them, yet every update still applies in order.
#[kio::test]
async fn a_flood_of_updates_yields_to_its_siblings() {
	/// `RequestServe`'s passes per poll; each applies at most one update.
	const BUDGET: usize = 32;
	const UPDATES: usize = 10_000;

	let Running {
		mut serve,
		session,
		_broadcast,
		_origin,
		track: _track,
	} = running().await;
	// Each differs from the one before, so none is skipped as a repeat, and only the
	// last carries `i8::MAX`, so seeing it means every update has applied.
	let priority = |i: usize| if i == UPDATES - 1 { i8::MAX } else { (i % 100) as i8 + 1 };
	let mut bytes = Vec::new();
	for i in 0..UPDATES {
		retuned(priority(i))
			.encode(
				&mut crate::coding::Encoder::new(&mut bytes, Version::Lite07.into()),
				Version::Lite07,
			)
			.unwrap();
	}
	session.push(&bytes);

	let mut polls = 0;
	kio::wait(|waiter| {
		assert!(serve.poll(waiter).is_pending(), "the subscription ended");
		polls += 1;
		if steer(&serve).read().priority == priority(UPDATES - 1) {
			return Poll::Ready(());
		}
		assert!(polls <= UPDATES, "the updates stalled");
		Poll::Pending
	})
	.await;
	assert!(polls * BUDGET >= UPDATES, "{UPDATES} updates applied in {polls} polls");
}

/// An update that restates the subscription wakes none of its groups.
#[kio::test]
async fn a_repeated_update_wakes_no_group() {
	#[derive(Default)]
	struct Count(std::sync::atomic::AtomicUsize);
	impl std::task::Wake for Count {
		fn wake(self: Arc<Self>) {
			self.0.fetch_add(1, Ordering::Relaxed);
		}
	}

	let Running {
		mut serve,
		session,
		_broadcast,
		_origin,
		track: _track,
	} = running().await;
	let steered = steer(&serve).consume();
	let wakes = Arc::new(Count::default());
	let waiter = kio::Waiter::new(std::task::Waker::from(wakes.clone()));
	assert!(steered.poll(&waiter, |_| Poll::<()>::Pending).is_pending());

	for _ in 0..100 {
		session.push(&running_update().encode_bytes(Version::Lite07).unwrap());
	}
	assert!(!drive(&mut serve).await, "the subscription ended");
	assert_eq!(wakes.0.load(Ordering::Relaxed), 0, "a repeated update woke the groups");

	session.push(&retuned(1).encode_bytes(Version::Lite07).unwrap());
	assert!(!drive(&mut serve).await, "the subscription ended");
	assert_eq!(
		wakes.0.load(Ordering::Relaxed),
		1,
		"a new priority did not reach the groups"
	);
}

/// When a lite-07 subscriber's FIN lands relative to its bounded SUBSCRIBE.
#[derive(Clone, Copy, Debug)]
enum Fin {
	/// In the SUBSCRIBE's own packet.
	WithSubscribe,
	/// While the track resolves.
	Resolving,
	/// Once the subscription runs.
	Running,
}

#[derive(Clone, Copy)]
enum Tail {
	GroupOnly,
	HeldSkip,
	ForgottenSkip,
}

/// What the publisher sends for a bounded SUBSCRIBE starting at group 3: the
/// subscribe stream's bytes, then each group stream's, by stream.
async fn bounded_subscribe(fin: Fin, tail: Tail) -> Vec<(usize, Sent)> {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();

	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let version = Version::Lite07;
	let groups = ScriptedSession::new(Vec::new()).with_groups();
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		estimate: kio::Producer::default().passive(),
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(groups.clone()),
		origin: origin.consume(),
		version,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		subscriptions: Default::default(),
		ranges: Default::default(),
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
	});

	let position = |group| Some(lite::Anchor::Absolute(track::Position { group, frame: 0 }));
	let mut script = Vec::new();
	lite::Subscribe {
		order: crate::track::Order::Ascending,
		identity: None,
		node: None,
		id: 0,
		broadcast: crate::Path::from_static("room"),
		track: "video".into(),
		priority: 0,
		max_delay: None,
		ranges: vec![lite::Range {
			start: position(3),
			end: position(match tail {
				Tail::GroupOnly => 4,
				Tail::HeldSkip | Tail::ForgottenSkip => 6,
			}),
			priority: 0,
			order: crate::track::Order::Ascending,
		}],
		meta: false,
		continues: None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
	.unwrap();
	let session = ScriptedSession::new(script);
	if let Fin::WithSubscribe = fin {
		session.close(Close::Fin);
	}
	let (send, recv) = kio::wait(|waiter| {
		<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
	})
	.await
	.unwrap();
	let stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
		reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	};
	let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
	assert!(!drive(&mut serve).await, "{fin:?}: ended before its track resolved");
	if let Fin::Resolving = fin {
		session.close(Close::Fin);
		assert!(!drive(&mut serve).await, "{fin:?}: ended before its track resolved");
	}
	let track = dynamic
		.requested_track()
		.now_or_never()
		.expect("track requested")
		.unwrap()
		.accept(crate::track::Info::timed());
	let keys: &[u64] = match tail {
		Tail::GroupOnly => &[0, 3, 5],
		Tail::HeldSkip | Tail::ForgottenSkip => {
			track.received();
			&[0, 3]
		}
	};
	for &key in keys {
		let mut group = track.create_empty(group::Info { start: key }).unwrap();
		group
			.write_frame(Frame::new(group.key_time(), b"x".as_slice()))
			.unwrap();
		group.finish().unwrap();
	}
	if !matches!(tail, Tail::GroupOnly) {
		let requests = track.requests();
		assert!(!drive(&mut serve).await);
		// The skip lands between poll_track's drop probe and group read. That read
		// adopts it before the publisher gets to drain queued reports.
		track.skip_groups(4..6);
		track.create_empty(group::Info { start: 6 }).unwrap().finish().unwrap();
		track.set_fed(track::Fed::none());
		let RequestState::Serve(SubscribeServe::Run(run)) = &mut serve.state else {
			panic!("subscription should still be running");
		};
		let waiter = kio::Waiter::noop();
		assert!(run.track.poll_recv_group(&waiter).is_pending());
		assert!(requests.poll_requested_fill(&waiter).is_pending());
		if matches!(tail, Tail::ForgottenSkip) {
			track.forget_drops(4..6);
			assert!(!drive(&mut serve).await, "{:?}", session.log.trail());
			let Poll::Ready(Ok(Some(fill))) = requests.poll_requested_fill(&waiter) else {
				panic!("the missing skip must be filled");
			};
			assert_eq!(fill.start().group..fill.end(), 4..6);
			fill.skip_groups(4..6);
		}
	}
	if let Fin::Running = fin {
		assert!(!drive(&mut serve).await, "{fin:?}: ended before its FIN");
		session.close(Close::Fin);
	}
	assert!(drive(&mut serve).await, "{fin:?}: still serving");

	let mut sent = session.log.trail();
	sent.extend(groups.log.trail().into_iter().map(|(id, sent)| (id + 1, sent)));
	sent
}

#[kio::test]
async fn a_skip_forgotten_before_reporting_finishes_on_the_wire() {
	let held = bounded_subscribe(Fin::WithSubscribe, Tail::HeldSkip).await;
	let filled = bounded_subscribe(Fin::WithSubscribe, Tail::ForgottenSkip).await;
	assert!(filled.contains(&(0, Sent::Finish)));
	assert_eq!(filled, held);
}

/// A lite-07 bounded SUBSCRIBE answers alike whenever its FIN lands: the one engine serving
/// every SUBSCRIBE sends the same START, group, and end, whether the FIN shares the
/// SUBSCRIBE's packet or follows it while the track resolves or once it runs.
#[kio::test]
async fn a_subscriber_fin_answers_alike_whenever_it_lands() {
	let with = bounded_subscribe(Fin::WithSubscribe, Tail::GroupOnly).await;
	assert!(
		with.iter().any(|(id, sent)| *id > 0 && matches!(sent, Sent::Write(_))),
		"no group went out: {with:?}"
	);
	for fin in [Fin::Resolving, Fin::Running] {
		assert_eq!(bounded_subscribe(fin, Tail::GroupOnly).await, with, "{fin:?}");
	}
}

#[kio::test]
async fn report_consumes_probe_targets_until_fin() {
	for version in [
		Version::Lite03,
		Version::Lite04,
		Version::Lite05,
		Version::Lite06,
		Version::Lite07,
	] {
		let target = lite::Probe {
			bitrate: Some(4_000_000),
			rtt: Some(20),
		};
		let session = ScriptedSession::new(target.encode_bytes(version).unwrap().to_vec())
			.with_stats(crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000));
		let log = session.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let estimate = kio::Producer::default();
		let mut serve = probe_server(
			crate::driver::Transport::new(session.clone()),
			stream,
			version,
			&estimate,
		);
		assert!(
			serve.poll_probe(&kio::Waiter::noop()).is_pending(),
			"{version}: target ended Report"
		);
		assert!(log.resets().is_empty(), "{version}: valid target was reset");
		assert_eq!(
			decode_probes(&log.writes.lock().unwrap(), version)[0].bitrate,
			Some(1_000_000),
			"{version}: Report used the target as its estimate"
		);
		session.close(Close::Fin);
		assert!(
			matches!(serve.poll_probe(&kio::Waiter::noop()), Poll::Ready(Ok(()))),
			"{version}: buffered target hid FIN"
		);
	}
}

#[kio::test]
async fn draining_probe_targets_yields() {
	const TARGETS: usize = 100;
	let version = Version::Lite07;
	let target = lite::Probe {
		bitrate: Some(4_000_000),
		rtt: Some(20),
	};
	let script = target.encode_bytes(version).unwrap().repeat(TARGETS);
	let session = ScriptedSession::new(script)
		.with_stats(crate::lite::test_transport::SinkStats::default().with_send_rate(1_000_000));
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	session.close(Close::Fin);
	let estimate = kio::Producer::default();
	let mut serve = probe_server(
		crate::driver::Transport::new(session.clone()),
		stream,
		version,
		&estimate,
	);
	// Without a budget the first poll drains every target and reaches the FIN.
	assert!(
		serve.poll_probe(&kio::Waiter::noop()).is_pending(),
		"one poll drained every buffered target"
	);
	assert!(
		(0..TARGETS).any(|_| serve.poll_probe(&kio::Waiter::noop()).is_ready()),
		"the FIN was never reached"
	);
}

#[kio::test]
async fn malformed_subscribe_update_closes_after_request_setup() {
	use kio::Task;
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let origin = crate::origin::Config::default().produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let _dynamic = broadcast.broadcast().requests();
		broadcast.announce().unwrap();
		let request = lite::Subscribe {
			order: crate::track::Order::Descending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(None, 0, None, None)],
			meta: false,
			continues: None,
		};
		let session = ScriptedSession::new(request.encode_bytes(version).unwrap().to_vec());
		let log = session.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let estimate = kio::Producer::default();
		let probe = probe_server(
			crate::driver::Transport::new(session.clone()),
			stream,
			version,
			&estimate,
		);
		probe.shared.peer_setup.set(lite::Setup::default()).unwrap();
		let mut shared = probe.shared;
		Arc::get_mut(&mut shared).expect("one owner").origin = Arc::new(origin.consume());
		let mut control = Control {
			shared: shared.clone(),
			runtime: crate::clock::sim(),
			state: ControlState::Subscribe(Box::new(SendCell::new(RequestServe::new(
				shared,
				probe.stream.unwrap(),
			)))),
		};
		assert!(
			control.poll(&kio::Waiter::noop()).is_pending(),
			"{version}: request did not wait for its track"
		);
		session.push(&[0]);
		assert!(
			control.poll(&kio::Waiter::noop()).is_ready(),
			"{version}: malformed update did not end control"
		);
		assert!(
			log.closes()
				.iter()
				.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
			"{version}: late decode error was swallowed"
		);
	}
}

/// A second listing of a broadcast on one session replaces the first, so a peer cannot
/// multiply the listed set's memory and fanout by listing it again.
#[kio::test]
async fn a_newer_listing_of_a_broadcast_replaces_the_older() {
	use kio::Task;
	let version = Version::Lite07;
	let origin = crate::origin::Config::default().produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	broadcast.announce().unwrap();
	let request = lite::Tracks {
		broadcast: crate::Path::from_static("room"),
		identity: None,
		node: None,
	};
	let request = request.encode_bytes(version).unwrap().to_vec();
	let session = ScriptedSession::per_stream(vec![request.clone(), request]);
	let log = session.log.clone();
	let older = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let newer = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let estimate = kio::Producer::default();
	let probe = probe_server(
		crate::driver::Transport::new(session.clone()),
		older,
		version,
		&estimate,
	);
	probe.shared.peer_setup.set(lite::Setup::default()).unwrap();
	let mut shared = probe.shared;
	Arc::get_mut(&mut shared).expect("one owner").origin = Arc::new(origin.consume());
	let control = |stream| Control {
		shared: shared.clone(),
		runtime: crate::clock::sim(),
		state: ControlState::Tracks(Box::new(RequestServe::new(shared.clone(), stream))),
	};

	// Whether the control is still serving after the runtime settles.
	async fn serving(control: &mut Control) -> bool {
		kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| control.poll(waiter)))
			.await
			.is_err()
	}

	let mut older = control(probe.stream.unwrap());
	assert!(serving(&mut older).await, "the listing ended early");
	let mut newer = control(newer);
	assert!(serving(&mut newer).await, "the newer listing ended early");
	assert!(!serving(&mut older).await, "the older listing outlived its replacement");
	assert_eq!(log.resets(), vec![crate::StreamError::Cancel.to_code()]);
	assert!(log.closes().is_empty(), "a repeated listing closed the session");
	assert!(serving(&mut newer).await, "the newer listing ended");
}

#[kio::test]
async fn a_producer_decode_error_stays_on_its_request() {
	use kio::Task;
	for version in [Version::Lite05, Version::Lite06, Version::Lite07] {
		let origin = crate::origin::Config::default().produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let mut dynamic = broadcast.broadcast().requests();
		broadcast.announce().unwrap();
		let request = lite::Subscribe {
			order: crate::track::Order::Descending,
			identity: None,
			node: None,
			id: 0,
			broadcast: crate::Path::from_static("room"),
			track: "video".into(),
			priority: 0,
			max_delay: Some(Duration::ZERO),
			ranges: vec![lite::Range::span(None, 0, None, None)],
			meta: false,
			continues: None,
		};
		let session = ScriptedSession::new(request.encode_bytes(version).unwrap().to_vec());
		let log = session.log.clone();
		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let estimate = kio::Producer::default();
		let probe = probe_server(
			crate::driver::Transport::new(session.clone()),
			stream,
			version,
			&estimate,
		);
		probe.shared.peer_setup.set(lite::Setup::default()).unwrap();
		let mut shared = probe.shared;
		Arc::get_mut(&mut shared).expect("one owner").origin = Arc::new(origin.consume());
		let mut control = Control {
			shared: shared.clone(),
			runtime: crate::clock::sim(),
			state: ControlState::Subscribe(Box::new(SendCell::new(RequestServe::new(
				shared,
				probe.stream.unwrap(),
			)))),
		};
		let pending = kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| control.poll(waiter))).await;
		assert!(pending.is_err(), "{version}: request did not wait for its track");
		// The local producer fails with the same error type a malformed peer message
		// would; it is still not the peer's fault.
		let track = dynamic
			.requested_track()
			.now_or_never()
			.expect("track requested")
			.unwrap();
		track.reject(Error::Decode(crate::DecodeError::InvalidValue));
		let ended = kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| control.poll(waiter))).await;
		assert!(ended.is_ok(), "{version}: the request did not end");
		assert!(
			log.closes().is_empty(),
			"{version}: a producer error closed the session"
		);
		assert!(!log.resets().is_empty(), "{version}: the request was not refused");
	}
}

/// The lite-07 Group Stream a subscriber gets for one finished group of a track `info`
/// describes, on a session that negotiated the `ietf` extension or not.
async fn served_group(info: crate::track::Info, ietf: bool) -> Vec<u8> {
	use kio::Task;
	let version = Version::Lite07;
	let origin = crate::origin::Config::default().produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	broadcast.announce().unwrap();
	let track = broadcast.broadcast().received_track("video", info).unwrap();
	let mut group = track.create_empty(group::Info { start: 0 }).unwrap();
	for (millis, payload) in [(0, &b"key"[..]), (33, b"delta")] {
		group
			.write_frame(Frame::new(crate::Timestamp::from_millis(millis).unwrap(), payload))
			.unwrap();
	}
	group.finish().unwrap();

	let request = lite::Subscribe {
		order: crate::track::Order::Ascending,
		identity: None,
		node: None,
		id: 0,
		broadcast: crate::Path::from_static("room"),
		track: "video".into(),
		priority: 0,
		max_delay: Some(Duration::ZERO),
		ranges: vec![lite::Range::span(Some(0), 0, None, None)],
		meta: false,
		continues: None,
	};
	let session = ScriptedSession::new(request.encode_bytes(version).unwrap().to_vec());
	let log = session.log.clone();
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let estimate = kio::Producer::default();
	let probe = probe_server(
		crate::driver::Transport::new(session.clone()),
		stream,
		version,
		&estimate,
	);
	let mut shared = probe.shared;
	{
		let shared = Arc::get_mut(&mut shared).expect("one owner");
		shared.origin = Arc::new(origin.consume());
		shared.peer_setup = lite::PeerSetup::new(false, crate::transport::Address::Setup).offer_ietf(ietf);
		shared
			.peer_setup
			.set(lite::Setup {
				ietf,
				..Default::default()
			})
			.unwrap();
	}
	let mut control = Control {
		shared: shared.clone(),
		runtime: crate::clock::sim(),
		state: ControlState::Subscribe(Box::new(SendCell::new(RequestServe::new(
			shared,
			probe.stream.unwrap(),
		)))),
	};
	let serving = kio::clock::timeout(Duration::from_millis(10), kio::wait(|waiter| control.poll(waiter))).await;
	assert!(serving.is_err(), "the subscription ended");

	// Stream 0 is the request's own; the group's opened after it.
	let mut bytes = Vec::new();
	for (stream, sent) in log.trail() {
		if let (1, crate::lite::test_transport::Sent::Write(chunk)) = (stream, sent) {
			bytes.extend(chunk);
		}
	}
	assert!(!bytes.is_empty(), "no group stream");
	bytes
}

/// The `ietf` extension costs a moq-lite track nothing: its Group Stream is the same bytes
/// on a session that negotiated it, while a moq-transport track's carries its records.
#[kio::test]
async fn a_moq_lite_group_is_the_same_bytes_with_the_ietf_extension() {
	let plain = crate::track::Info::timed();
	assert_eq!(
		served_group(plain.clone(), true).await,
		served_group(plain, false).await
	);

	let mut relayed = crate::track::Info::timed();
	relayed.properties = Some(Arc::new(crate::model::object::TrackProperties {
		version: crate::ietf::Version::Draft22,
		values: Vec::new(),
	}));
	let without = served_group(relayed.clone(), false).await;
	let with = served_group(relayed, true).await;
	// A Group State, then an empty record before each of the two frames.
	assert_eq!(with.len(), without.len() + 1 + 2 * 2);
}

#[kio::test]
async fn goaway_roles_limits_and_transport_termination() {
	use kio::Task;
	for version in [Version::Lite04, Version::Lite05, Version::Lite06, Version::Lite07] {
		for uri in ["https://other.example/".to_owned(), "a".repeat(8193)] {
			let msg = lite::Goaway {
				uri: std::borrow::Cow::Owned(uri),
			};
			let session = ScriptedSession::new(msg.encode_bytes(version).unwrap().to_vec());
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let estimate = kio::Producer::default();
			let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
			let mut control = Control {
				shared: probe.shared,
				runtime: crate::clock::sim(),
				state: ControlState::Goaway {
					stream: probe.stream.unwrap(),
				},
			};
			assert!(control.poll(&kio::Waiter::noop()).is_ready());
			assert!(
				log.closes()
					.iter()
					.any(|(code, _)| *code == SessionError::ProtocolViolation.to_code()),
				"{version}"
			);
		}
		for end in [Close::Fin, Close::Reset] {
			let session = ScriptedSession::new(Vec::new());
			session.close(end);
			let log = session.log.clone();
			let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
				.await
				.unwrap();
			let estimate = kio::Producer::default();
			let probe = probe_server(crate::driver::Transport::new(session), stream, version, &estimate);
			let mut control = Control {
				shared: probe.shared,
				runtime: crate::clock::sim(),
				state: ControlState::Goaway {
					stream: probe.stream.unwrap(),
				},
			};
			assert!(control.poll(&kio::Waiter::noop()).is_ready());
			assert!(log.closes().is_empty(), "{version}: {end:?} became a violation");
		}
	}
}

/// A publisher on a session with send groups.
fn grouped_publisher(origin: origin::Consumer) -> (Publisher, crate::lite::test_transport::Log) {
	let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
	peer_setup.set(crate::lite::Setup::default()).unwrap();
	let (_, goaway) = crate::goaway::Handle::new(true);
	let session = ScriptedSession::new(Vec::new()).with_groups();
	let log = session.log.clone();
	let publisher = Publisher::new(PublisherConfig {
		link: None,
		probe: lite::ProbeLevel::None,
		runtime: crate::clock::sim(),
		session: crate::driver::Transport::new(session),
		origin,
		version: Version::Lite07,
		peer_setup,
		goaway,
		peer_node: crate::NodeId::TEST_PEER,
		auth: crate::auth::Link::new(false),
		peer_grant: Default::default(),
		client: false,
		subscriptions: Default::default(),
		ranges: Default::default(),
		estimate: kio::Producer::default().passive(),
	});
	(publisher, log)
}

/// Subscribe to `track` on broadcast "a" at the subscriber `priority`, resolving the track
/// with `info`, until the subscription runs.
async fn subscribe_at(
	publisher: &Publisher,
	dynamic: &mut broadcast::Requests,
	id: u64,
	track: &'static str,
	priority: i8,
	info: track::Info,
) -> (RequestServe<SubscribeServe>, track::Producer) {
	let version = Version::Lite07;
	let msg = lite::Subscribe {
		order: crate::track::Order::Descending,
		identity: None,
		node: None,
		id,
		broadcast: crate::Path::from_static("a"),
		track: track.into(),
		priority,
		max_delay: Some(Duration::ZERO),
		ranges: vec![lite::Range::span(None, 0, None, None).with_policy(lite::Policy {
			priority,
			order: crate::track::Order::Descending,
		})],
		meta: false,
		continues: None,
	};
	let mut script = Vec::new();
	msg.encode(&mut crate::coding::Encoder::new(&mut script, version.into()), version)
		.unwrap();
	let session = ScriptedSession::new(script);
	let (send, recv) = kio::wait(|waiter| {
		<ScriptedSession as crate::transport::poll::Session>::poll_open_bi(&session, waiter, Default::default())
	})
	.await
	.unwrap();
	let stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(send), version),
		reader: crate::coding::Reader::new(crate::transport::boxed::RecvStream::new(recv), version),
	};
	let mut serve = RequestServe::<SubscribeServe>::new(publisher.shared.clone(), stream);
	assert!(!drive(&mut serve).await);
	let track = dynamic
		.requested_track()
		.now_or_never()
		.expect("track requested")
		.unwrap()
		.accept(info);
	assert!(!drive(&mut serve).await, "the subscription ended");
	assert!(
		matches!(serve.state, RequestState::Serve(SubscribeServe::Run(_))),
		"the subscription is not running"
	);
	(serve, track)
}

/// A subscription's send group ranks by the peer's subscriber priority first, and the
/// publisher's track priority breaks a tie between two at one subscriber priority.
#[kio::test]
async fn send_group_ranks_by_the_subscriber_then_the_publisher() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("a", crate::origin::RouteOptions::hidden()).unwrap();
	let mut dynamic = broadcast.broadcast().requests();
	broadcast.announce().unwrap();
	let (publisher, log) = grouped_publisher(origin.consume());

	let video = track::Info::timed().with_priority(60);
	let audio = track::Info::timed().with_priority(80);
	let _video = subscribe_at(&publisher, &mut dynamic, 0, "video", 0, video).await;
	let _audio = subscribe_at(&publisher, &mut dynamic, 1, "audio", 0, audio).await;
	let _urgent = subscribe_at(&publisher, &mut dynamic, 2, "chat", 1, track::Info::timed()).await;

	let groups = log.groups();
	assert_eq!(groups.len(), 3);
	assert!(groups[1].1 > groups[0].1, "the publisher's priority breaks the tie");
	assert!(groups[2].1 > groups[1].1, "the subscriber's priority dominates");
}

/// A newer epoch the router holds unavailable blocks the tier of a superseded one filed
/// beneath it, though the origin was never served the newer epoch, only the older: a
/// request pinning the identity and naming no node is refused, as one naming a node is,
/// rather than resolve the superseded epoch from the origin.
#[kio::test]
async fn a_blocked_tier_refuses_a_request_naming_no_node() {
	use crate::route::relay;
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let identity = crate::Identity::random();
	let name = |relay| crate::route::NodeName::new(crate::NodeId::new(relay).unwrap());
	let mut hops = Hops::new();
	hops.push(crate::Hop::new(10).unwrap()).unwrap();
	// Epoch 1 of `src`, filed a level beneath its prefix.
	let older = crate::origin::RouteInfo::new()
		.with_identity(identity.clone(), 1)
		.with_hops(hops)
		.with_node(Some(name(10)))
		.with_lane(crate::model::origin::Lane {
			above: 1,
			..Default::default()
		});
	let _older = origin.forward("src/a", older).unwrap();
	// A routing neighbour's snapshot gives the router node 20's epoch 2 of `src` already
	// unavailable, so no way to it ever serves the origin.
	let port = relay::Port {
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		role: relay::Role::Routing(name(7)),
	};
	let routing = origin.route_node().connect(crate::route::session_tag(), port).unwrap();
	routing.recv(relay::Msg::Edited).unwrap();
	let offer = relay::Offer {
		path: [
			relay::Hop {
				node: name(20),
				session: 0,
			},
			relay::Hop {
				node: name(7),
				session: 4,
			},
		]
		.into(),
		draining: false,
		priority: i8::MAX,
		cost: 1,
		marked: false,
	};
	let route = relay::Msg::Route {
		origin: name(20),
		offer: Some(offer),
	};
	routing.recv(route).unwrap();
	let newer = relay::Claim {
		item: crate::route::node::Attr { epoch: 2, above: 0 },
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: true,
		chain: Vec::new(),
		marked: false,
	};
	let claims = relay::Msg::Claims {
		origin: name(20),
		changes: vec![(
			(crate::Path::from_static("src"), identity.clone()),
			relay::Change::Live(newer),
		)],
		floor: 1,
	};
	routing.recv(claims).unwrap();
	routing.flush();
	let node = origin.route_node();
	assert!(
		node.blocks(&(crate::Path::from_static("src/a"), identity.clone())),
		"the newer epoch blocks the tier"
	);

	let session = ScriptedSession::new(Vec::new());
	let transport = crate::driver::Transport::new(session.clone());
	let stream = Stream::open(&transport, Version::Lite07).await.unwrap();
	let estimate = kio::Producer::default();
	let probe = probe_server(transport, stream, Version::Lite07, &estimate);
	let filtered = probe.shared.poll_node_filter(
		origin.consume(),
		&crate::Path::from_static("src/a/b"),
		Some(&identity),
		None,
		&kio::Waiter::noop(),
	);
	assert!(
		matches!(filtered, Poll::Ready(None)),
		"a blocked tier must refuse a request naming no node"
	);
}

/// The origin's own claims carry only the best identity at each prefix, so the router
/// knows nothing of a second local identity there: a request pinning that one and naming
/// no node finds no blocked tier, and the origin's lookup serves it.
#[kio::test]
async fn a_request_naming_no_node_pins_a_local_identity_the_router_never_heard() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let local = |identity: &crate::Identity, hops: &[u64]| {
		let mut chain = Hops::new();
		for hop in hops {
			chain.push(crate::Hop::new(*hop).unwrap()).unwrap();
		}
		crate::origin::RouteInfo::new()
			.with_identity(identity.clone(), 0)
			.with_hops(chain)
	};
	let (best, other) = (crate::Identity::random(), crate::Identity::random());
	let _best = origin.forward("src", local(&best, &[10])).unwrap();
	let _other = origin.forward("src", local(&other, &[10, 11])).unwrap();
	let node = origin.route_node();
	let claim = (crate::Path::from_static("src"), other.clone());
	assert!(!node.blocks(&claim), "the router knows no claim of it");

	let session = ScriptedSession::new(Vec::new());
	let transport = crate::driver::Transport::new(session.clone());
	let stream = Stream::open(&transport, Version::Lite07).await.unwrap();
	let estimate = kio::Producer::default();
	let probe = probe_server(transport, stream, Version::Lite07, &estimate);
	let filtered = probe.shared.poll_node_filter(
		origin.consume(),
		&crate::Path::from_static("src/b"),
		Some(&other),
		None,
		&kio::Waiter::noop(),
	);
	assert!(
		matches!(filtered, Poll::Ready(Some(_))),
		"a local identity the router never heard resolves through the origin"
	);
}

/// The router's closest admitted claimant may lead only back
/// through the peer asking while another claimant serves: a request naming no node from
/// that peer finds no blocked tier, and the origin's lookup, which excludes routes through
/// the peer, takes the other claimant.
#[kio::test]
async fn a_request_naming_no_node_takes_another_claimant_than_one_behind_its_peer() {
	use crate::route::relay;
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let identity = crate::Identity::random();
	let room = (crate::Path::from_static("src"), identity.clone());
	let name = |relay| crate::route::NodeName::new(crate::NodeId::new(relay).unwrap());
	let routing = |peer: u64| relay::Port {
		cost: 1,
		priority: 0,
		upstream: false,
		local: false,
		view_local: false,
		role: relay::Role::Routing(name(peer)),
	};
	// `claimant` claims `room` through the neighbour `peer`, at `cost`.
	let claims = |stream: &crate::route::node::Stream, claimant: u64, peer: u64, cost: u64| {
		stream.recv(relay::Msg::Edited).unwrap();
		let offer = relay::Offer {
			path: [
				relay::Hop {
					node: name(claimant),
					session: 0,
				},
				relay::Hop {
					node: name(peer),
					session: 4,
				},
			]
			.into(),
			draining: false,
			priority: i8::MAX,
			cost,
			marked: false,
		};
		let route = relay::Msg::Route {
			origin: name(claimant),
			offer: Some(offer),
		};
		stream.recv(route).unwrap();
		let claim = relay::Claim {
			item: crate::route::node::Attr { epoch: 0, above: 0 },
			cost: 0,
			priority: i8::MAX,
			draining: false,
			unavailable: false,
			chain: Vec::new(),
			marked: false,
		};
		let changes = vec![(room.clone(), relay::Change::Live(claim))];
		let msg = relay::Msg::Claims {
			origin: name(claimant),
			changes,
			floor: 1,
		};
		stream.recv(msg).unwrap();
		stream.flush();
	};

	let session = ScriptedSession::new(Vec::new());
	let transport = crate::driver::Transport::new(session.clone());
	let stream = Stream::open(&transport, Version::Lite07).await.unwrap();
	let estimate = kio::Producer::default();
	let probe = probe_server(transport, stream, Version::Lite07, &estimate);
	let node = origin.route_node();
	// The cheaper claimant is reached only through the peer asking.
	let asker = node.connect(probe.shared.peer_setup.tag(), routing(7)).unwrap();
	claims(&asker, 9, 7, 1);
	let tag = probe.shared.peer_setup.tag();
	assert!(node.blocks_for(tag, &room), "the only way leads back to the asker");
	let other = node.connect(crate::route::session_tag(), routing(8)).unwrap();
	claims(&other, 5, 8, 50);
	// The other claimant's route, as the session reaching it lands it in the origin.
	let mut hops = Hops::new();
	hops.push(crate::Hop::new(5).unwrap()).unwrap();
	let info = crate::origin::RouteInfo::new()
		.with_identity(identity.clone(), 0)
		.with_hops(hops)
		.with_node(Some(name(5)));
	let _other = origin.forward("src", info).unwrap();

	let waiter = kio::Waiter::noop();
	assert_eq!(node.poll_forward(tag, None, &room, &waiter), Poll::Ready(None));
	assert!(!node.blocks(&room), "the tier holds an available claim");
	let filtered = probe.shared.poll_node_filter(
		origin.consume(),
		&crate::Path::from_static("src/b"),
		Some(&identity),
		None,
		&waiter,
	);
	assert!(
		matches!(filtered, Poll::Ready(Some(_))),
		"a pick only back through the peer leaves the origin's lookup to answer"
	);
}

#[kio::test]
async fn subscribe_ids_are_shared_only_while_live() {
	use kio::Task;
	let version = Version::Lite07;
	let sub = lite::Subscribe {
		order: crate::track::Order::Descending,
		identity: None,
		node: None,
		id: 0,
		broadcast: crate::Path::from_static("room"),
		track: "video".into(),
		priority: 0,
		max_delay: None,
		ranges: vec![lite::Range::span(None, 0, None, None)],
		meta: false,
		continues: None,
	};
	let datagrams = lite::Datagrams {
		id: sub.id,
		broadcast: sub.broadcast.clone(),
		identity: None,
		node: None,
		track: "audio".into(),
		priority: 0,
	};
	let session = ScriptedSession::per_stream(vec![
		sub.encode_bytes(version).unwrap().to_vec(),
		sub.encode_bytes(version).unwrap().to_vec(),
		datagrams.encode_bytes(version).unwrap().to_vec(),
	]);
	let log = session.log.clone();
	let transport = crate::driver::Transport::new(session);
	let stream = Stream::open(&transport, version).await.unwrap();
	let estimate = kio::Producer::default();
	let probe = probe_server(transport.clone(), stream, version, &estimate);
	// Leave SETUP pending so both requests are still resolving their origin.
	let shared = probe.shared;
	let subscribe = |stream| Control {
		shared: shared.clone(),
		runtime: crate::clock::sim(),
		state: ControlState::Subscribe(Box::new(SendCell::new(RequestServe::new(shared.clone(), stream)))),
	};
	let mut first = subscribe(probe.stream.unwrap());
	assert!(first.poll(&kio::Waiter::noop()).is_pending());
	drop(first);
	let mut reused = subscribe(Stream::open(&transport, version).await.unwrap());
	assert!(reused.poll(&kio::Waiter::noop()).is_pending());
	assert!(log.closes().is_empty());
	let stream = Stream::open(&transport, version).await.unwrap();
	let mut collision = Control {
		shared: shared.clone(),
		runtime: crate::clock::sim(),
		state: ControlState::Datagrams(Box::new(RequestServe::new(shared, stream))),
	};
	assert!(collision.poll(&kio::Waiter::noop()).is_ready());
	assert_eq!(
		log.closes().first().map(|c| c.0),
		Some(SessionError::ProtocolViolation.to_code())
	);
}

/// Drive the dispatcher as well as the child task. A complete but empty message
/// body is invalid for every request below. After a request even one byte is too many.
#[kio::test]
async fn control_request_ends() {
	use kio::Task as _;
	use lite::ControlType::*;
	async fn dispatch(session: ScriptedSession, version: Version) -> Option<u32> {
		let log = session.log.clone();
		let transport = Transport::new(session);
		let stream = Stream::open(&transport, version).await.unwrap();
		let estimate = kio::Producer::default();
		let mut probe = probe_server(transport, stream, version, &estimate);
		Arc::get_mut(&mut probe.shared).unwrap().probe = lite::ProbeLevel::Report;
		probe.shared.peer_setup.set(lite::Setup::default()).unwrap();
		let mut control = Control {
			shared: probe.shared,
			runtime: crate::clock::sim(),
			state: ControlState::Start {
				stream: probe.stream.unwrap(),
			},
		};
		assert!(control.poll(&kio::Waiter::noop()).is_ready());
		log.closes().first().map(|c| c.0)
	}
	let v = Version::Lite07;
	let old = Version::Lite06;
	let announce = lite::AnnounceRequest {
		prefix: crate::Path::empty(),
		exclude_hop: Hop::UNKNOWN,
	}
	.encode_bytes(old)
	.unwrap();
	let auth = lite::Auth {
		token: Default::default(),
	}
	.encode_bytes(v)
	.unwrap();
	// A type has no invalid complete encoding. An incomplete varint cuts only this stream.
	for (script, close) in [
		(vec![], Close::Fin),
		(vec![], Close::ResetStream(StreamError::Cancel.to_code())),
		(vec![0x80], Close::Fin),
	] {
		let session = ScriptedSession::new(script);
		session.close(close);
		assert_eq!(dispatch(session, v).await, None);
	}
	for (version, kind, request) in [
		(v, Auth, &[][..]),
		(v, Probe, &[]),
		(v, Goaway, &[]),
		(v, Track, &[]),
		(v, Tracks, &[]),
		(v, Subscribe, &[]),
		(v, Datagrams, &[]),
		(old, Announce, &[]),
		(old, Announce, &announce),
		(v, Auth, &auth),
	] {
		if request.is_empty() {
			let mut script = kind.encode_bytes(version).unwrap().to_vec();
			script.extend_from_slice(&[2, 1]);
			assert_eq!(
				dispatch(ScriptedSession::eof(script), version).await,
				matches!(kind, Announce | Auth).then(|| SessionError::ProtocolViolation.to_code()),
				"truncated {kind:?}"
			);
		}
		for close in [
			Some(Close::Fin),
			Some(Close::ResetStream(StreamError::Internal.to_code())),
			None,
		] {
			let mut script = kind.encode_bytes(version).unwrap().to_vec();
			script.extend_from_slice(request);
			if close.is_none() {
				script.push(0);
			}
			let session = ScriptedSession::new(script);
			if let Some(close) = close {
				session.close(close);
			}
			assert_eq!(
				dispatch(session, version).await,
				(close.is_none() || (matches!(close, Some(Close::Fin)) && kind == Auth && request.is_empty()))
					.then(|| SessionError::ProtocolViolation.to_code()),
				"{kind:?} {close:?} {request:?}"
			);
		}
	}
}

/// A 0.22.3 subscriber omits Track Resync and rejects unknown events and duplicate SYNCED.
/// Check every response byte through loss, recovery and another live change.
#[kio::test]
async fn tracks_stay_compatible_with_0_22_3() {
	let version = Version::Lite07;
	let origin = origin::Config::default().produce();
	let (mut publisher, _) = grouped_publisher(origin.consume());
	let shared = Arc::get_mut(&mut publisher.shared).unwrap();
	shared.peer_setup = lite::PeerSetup::new(false, crate::transport::Address::Setup).offer_track_resync(true);
	let (legacy, _) = lite::Setup::decode_slice(&[1, 0], version).unwrap();
	shared.peer_setup.set(legacy).unwrap();
	let source = broadcast::Info::new().produce();
	let lister = source.requests().lister().unwrap();
	let mut serving = TracksServe {
		tracks: source.consume().tracks_as(shared.lister).unwrap(),
	};
	let log = crate::lite::test_transport::Log::default();
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log.clone())),
		version,
	);
	let mut drain = || {
		while let Poll::Ready(result) = serving.poll(shared, &mut writer, &kio::Waiter::noop()) {
			assert!(result.unwrap().is_continue());
		}
	};
	lister.synced();
	drain();
	lister.unsync();
	drain();
	lister.add("a", datagram::Info::default()).unwrap();
	lister.synced();
	drain();
	lister.remove(broadcast::Kind::Datagrams, "a").unwrap();
	drain();
	assert_eq!(
		*log.writes.lock().unwrap(),
		[
			4, 0, // SYNCED
			0, 6, 1, 1, b'a', 2, 0x80, 0, // TRACKS_ADD
			1, 3, 1, 1, b'a', // TRACKS_REMOVE
		]
	);
	assert!(log.resets().is_empty());
}

/// A lite-05/06 FETCH stream opened on a publisher serving `origin`: the stream type and
/// the request as a released subscriber writes them, read by [`Control`].
struct FetchWire {
	control: Control,
	session: ScriptedSession,
}

impl FetchWire {
	async fn open(version: Version, origin: &crate::origin::Producer, fetch: &lite::Fetch<'_>) -> Self {
		Self::raw_open(version, origin, fetch.encode_bytes(version).unwrap().to_vec()).await
	}

	async fn raw_open(version: Version, origin: &crate::origin::Producer, request: Vec<u8>) -> Self {
		Self::build(version, origin.consume(), request, ScriptedSession::new).await
	}

	/// Over the session `session` builds from what the requester sends.
	async fn build(
		version: Version,
		origin: crate::origin::Consumer,
		request: Vec<u8>,
		session: impl FnOnce(Vec<u8>) -> ScriptedSession,
	) -> Self {
		let mut script = vec![lite::ControlType::Fetch as u8];
		script.extend(request);
		let session = session(script);
		let transport = crate::driver::Transport::new(session.clone());
		let stream = Stream::open(&transport, version).await.unwrap();
		let peer_setup = crate::lite::PeerSetup::new(false, crate::transport::Address::Setup);
		peer_setup.set(crate::lite::Setup::default()).unwrap();
		let (_, goaway) = crate::goaway::Handle::new(true);
		let publisher = Publisher::new(PublisherConfig {
			link: None,
			probe: lite::ProbeLevel::None,
			runtime: crate::clock::sim(),
			session: transport,
			origin,
			version,
			peer_setup,
			goaway,
			peer_node: crate::NodeId::TEST_PEER,
			auth: crate::auth::Link::new(false),
			peer_grant: Default::default(),
			client: false,
			subscriptions: Default::default(),
			ranges: Default::default(),
			estimate: kio::Producer::default().passive(),
		});
		let control = Control {
			shared: publisher.shared.clone(),
			runtime: crate::clock::sim(),
			state: ControlState::Start { stream },
		};
		Self { control, session }
	}

	/// Serve until the stream ends or everything parks: whether it ended.
	async fn drive(&mut self) -> bool {
		use kio::Task;
		kio::clock::timeout(Duration::from_millis(1), kio::wait(|waiter| self.control.poll(waiter)))
			.await
			.is_ok()
	}

	/// The reply's bytes and whether a FIN followed them.
	fn reply(&self) -> (Vec<u8>, bool) {
		let mut bytes = Vec::new();
		let mut fin = false;
		for (stream, sent) in self.session.log.trail() {
			assert_eq!(stream, 0, "a FETCH answers on its own stream");
			match sent {
				Sent::Write(chunk) => bytes.extend(chunk),
				Sent::Finish => fin = true,
				_ => {}
			}
		}
		(bytes, fin)
	}

	/// The reply's frames as `(timestamp delta, payload)`, once it ended with a FIN.
	fn frames(&self) -> Vec<(i64, Vec<u8>)> {
		assert!(self.session.log.resets().is_empty(), "{:?}", self.session.log.resets());
		let (bytes, fin) = self.reply();
		assert!(fin, "no FIN");
		let mut r = crate::coding::Decoder::new(&bytes, Version::Lite06.into());
		let mut frames = Vec::new();
		while !r.is_empty() {
			let zigzag = r.varint().unwrap();
			let delta = ((zigzag >> 1) as i64) ^ -((zigzag & 1) as i64);
			let size = r.varint().unwrap() as usize;
			frames.push((delta, r.slice(size).unwrap().to_vec()));
		}
		frames
	}

	fn resets(&self) -> Vec<u32> {
		self.session.log.resets()
	}
}

fn fetch_request(group: u64, start_frame: u64, end_frame: Option<u64>) -> lite::Fetch<'static> {
	lite::Fetch {
		broadcast: crate::Path::from_static("room"),
		track: "video".into(),
		priority: 0,
		group,
		start_frame,
		end_frame,
	}
}

/// A broadcast with a finished `video` group 0 of `frames` frames, each named by its index,
/// 10ms apart.
fn fetch_origin(frames: u64) -> (crate::origin::Producer, crate::origin::Route, track::Producer) {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
	let track = broadcast
		.broadcast()
		.create_track("video", track::Info::timed())
		.unwrap();
	broadcast.announce().unwrap();
	let mut group = track.append_empty(crate::Timestamp::ZERO).unwrap();
	for frame in 0..frames {
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(frame * 10).unwrap(),
				frame.to_string().into_bytes(),
			))
			.unwrap();
	}
	group.finish().unwrap();
	(origin, broadcast, track)
}

fn payloads(frames: &[(i64, Vec<u8>)]) -> Vec<String> {
	frames
		.iter()
		.map(|(_, payload)| String::from_utf8(payload.clone()).unwrap())
		.collect()
}

/// A released lite-05/06 subscriber fetches a cached group whole: its frames, their
/// times counted from 0, and a bare FIN (no GROUP_END).
#[kio::test]
async fn a_legacy_fetch_serves_a_cached_group() {
	for version in [Version::Lite05, Version::Lite06] {
		let (origin, _broadcast, _track) = fetch_origin(3);
		let mut wire = FetchWire::open(version, &origin, &fetch_request(0, 0, None)).await;
		assert!(wire.drive().await, "{version}: the fetch never finished");
		let frames = wire.frames();
		assert_eq!(payloads(&frames), ["0", "1", "2"], "{version}");
		assert_eq!(
			frames.iter().map(|(delta, _)| *delta).collect::<Vec<_>>(),
			[0, 10, 10],
			"{version}"
		);
	}
}

/// Lite-06 frame bounds serve exactly `start_frame..=end_frame`, the first frame's time
/// counted from 0 as the subscriber's reader expects.
#[kio::test]
async fn a_lite06_fetch_serves_a_frame_slice() {
	let (origin, _broadcast, _track) = fetch_origin(5);
	for (start, end, want) in [
		(1, Some(2), &["1", "2"][..]),
		(3, None, &["3", "4"][..]),
		(4, Some(4), &["4"][..]),
		(2, Some(9), &["2", "3", "4"][..]),
	] {
		let mut wire = FetchWire::open(Version::Lite06, &origin, &fetch_request(0, start, end)).await;
		assert!(wire.drive().await, "{start}..={end:?}: never finished");
		let frames = wire.frames();
		assert_eq!(payloads(&frames), want, "{start}..={end:?}");
		assert_eq!(frames[0].0, start as i64 * 10, "{start}..={end:?}");
	}
}

/// A group the cache lacks is filled from upstream from its first frame, which the reply
/// then slices to the requested frames.
#[kio::test]
async fn a_legacy_fetch_serves_an_upstream_fill() {
	for (version, start, end, want) in [
		(Version::Lite05, 0, None, &["0", "1", "2", "3"][..]),
		(Version::Lite06, 0, None, &["0", "1", "2", "3"][..]),
		(Version::Lite06, 2, Some(2), &["2"][..]),
		(Version::Lite06, 1, None, &["1", "2", "3"][..]),
	] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let request = broadcast.broadcast().reserve_track("video").unwrap();
		let dynamic = request.requests();
		broadcast.announce().unwrap();

		let mut wire = FetchWire::open(version, &origin, &fetch_request(4, start, end)).await;
		assert!(!wire.drive().await, "{version}: answered before the fill");
		let fill = kio::wait(|waiter| dynamic.poll_requested_fill(waiter))
			.await
			.unwrap()
			.expect("a fill");
		assert_eq!(fill.frame_start(4), 0, "{version}: a cold relay keeps the prefix");
		// The handler writes the whole group, past any cap the reply serves.
		let mut fetched = fill.accept(4, track::Info::timed()).unwrap().expect("a fresh group");
		for frame in 0..4u64 {
			fetched
				.write_frame(Frame::new(
					crate::Timestamp::from_millis(4 + frame).unwrap(),
					frame.to_string().into_bytes(),
				))
				.unwrap();
		}
		fetched.finish().unwrap();
		assert!(wire.drive().await, "{version} {start}..={end:?}: never finished");
		assert_eq!(payloads(&wire.frames()), want, "{version} {start}..={end:?}");
	}
}

/// A lite-06 FETCH whose end precedes its start is malformed: it never reaches the cache.
#[kio::test]
async fn an_inverted_legacy_fetch_is_refused() {
	let (origin, _broadcast, _track) = fetch_origin(3);
	// Encoded by hand, since the encoder would refuse to write it: start 2, end 1 (its wire
	// value is the end plus one).
	let mut request = fetch_request(0, 0, None)
		.encode_bytes(Version::Lite06)
		.unwrap()
		.to_vec();
	let len = request.len();
	request[len - 2] = 2;
	request[len - 1] = 2;
	let mut wire = FetchWire::raw_open(Version::Lite06, &origin, request).await;
	assert!(wire.drive().await, "still serving");
	assert_eq!(wire.reply(), (Vec::new(), false), "nothing served");
	assert!(wire.resets().is_empty());
	assert_eq!(
		wire.session.log.closes(),
		[(3, "invalid subscribe location".to_string())],
		"a malformed request is a protocol violation"
	);
}

/// A group that can never exist, or that the track's max age already dropped, resets the
/// stream with why rather than finishing with nothing.
#[kio::test]
async fn a_legacy_fetch_of_a_missing_group_resets() {
	let (origin, _broadcast, track) = fetch_origin(1);
	track.finish_shared().unwrap();
	let mut wire = FetchWire::open(Version::Lite06, &origin, &fetch_request(7, 0, None)).await;
	assert!(wire.drive().await, "still waiting");
	assert_eq!(wire.resets(), vec![crate::StreamError::NotFound.to_code()]);
	assert_eq!(wire.reply().0, Vec::<u8>::new());
}

/// A FETCH whose group the publisher's max age gives up on partway resets as too old: a FIN
/// would tell the requester the prefix it got is the whole group. One sent whole whose bytes
/// the requester has yet to acknowledge resets too, so stale bytes stop holding the
/// connection, as does one parked on the requester's flow control. Once it has them all,
/// only the FIN is left, which holds nothing and stays.
#[kio::test]
async fn an_expired_fetch_resets_rather_than_finishing() {
	for (whole, window, acked) in [
		(false, None, false),
		(true, None, false),
		(true, None, true),
		(true, Some(4), false),
	] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let broadcast = origin.route("room", crate::origin::RouteOptions::hidden()).unwrap();
		let track = broadcast
			.broadcast()
			.create_track("video", track::Info::timed().with_max_age(Duration::from_millis(500)))
			.unwrap();
		broadcast.announce().unwrap();
		let mut open = track.append_next().unwrap();
		open.write_frame(Frame::new(open.key_time(), vec![b'a'; 64])).unwrap();
		if whole {
			open.finish().unwrap();
		}

		let request = fetch_request(0, 0, None)
			.encode_bytes(Version::Lite06)
			.unwrap()
			.to_vec();
		let mut wire = FetchWire::build(Version::Lite06, origin.consume(), request, |script| {
			match (whole, window) {
				(_, Some(window)) => ScriptedSession::new(script).with_send_window(window),
				(true, None) => ScriptedSession::new(script).with_unacked_fin(),
				(false, None) => ScriptedSession::new(script),
			}
		})
		.await;
		if !acked {
			wire.session.log.ack(0);
		}
		let case = format!("whole={whole} window={window:?} acked={acked}");
		assert!(!wire.drive().await, "{case}: the response is held");
		assert!(wire.resets().is_empty(), "{case}");

		// The track runs a full second past the group's successor.
		for ms in [1000, 2000] {
			let mut group = track.append_next().unwrap();
			group
				.write_frame(Frame::new(crate::Timestamp::from_millis(ms).unwrap(), b"x".to_vec()))
				.unwrap();
			group.finish().unwrap();
		}
		if acked {
			assert!(!wire.drive().await, "{case}: only the FIN is outstanding");
			drop(wire.control);
			assert!(wire.session.log.resets().is_empty(), "{case}");
			continue;
		}
		assert!(wire.drive().await, "{case}: the max age ends the response");
		assert_eq!(wire.resets(), vec![crate::StreamError::Old.to_code()], "{case}");
	}
}

/// A FETCH served from cache never stalls, so it bills what was delivered each time its
/// loop yields rather than only at its end, when it would bill a whole transfer at once.
#[kio::test]
async fn a_fetch_that_never_stalls_bills_as_it_yields() {
	const FRAMES: u64 = 1024;
	let registry = crate::stats::Registry::new(crate::stats::Config::new());
	let billed = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.filter(|(_, role, _)| *role == crate::stats::Role::Publisher)
			.map(|(_, _, traffic)| traffic.frames)
			.sum::<u64>()
	};
	let (origin, _broadcast, _track) = fetch_origin(FRAMES);
	let viewer = registry
		.tier(crate::stats::Tier::default())
		.session(crate::stats::SessionInfo::new(crate::Path::from_static("viewer")));
	let request = fetch_request(0, 0, None)
		.encode_bytes(Version::Lite06)
		.unwrap()
		.to_vec();
	let mut wire = FetchWire::build(
		Version::Lite06,
		origin.consume().with_stats(viewer),
		request,
		ScriptedSession::new,
	)
	.await;

	// The most frames billed while the fetch was parked, before its end.
	let mut parked = 0;
	let served = kio::clock::timeout(
		Duration::from_millis(1),
		kio::wait(|waiter| {
			use kio::Task;
			let step = wire.control.poll(waiter);
			if step.is_pending() {
				parked = parked.max(billed());
			}
			step
		}),
	)
	.await;
	assert!(served.is_ok(), "the fetch never finished");
	assert_eq!(wire.frames().len() as u64, FRAMES);
	assert_eq!(billed(), FRAMES, "the whole group, once served");
	assert!(parked > 0, "nothing billed before the end");
}

/// The accepted stream starts at control priority, ahead of every group stream, so a
/// history FETCH would starve live media: its reply moves to a send group at the request's
/// priority, or into the session's queue on a transport without groups.
#[kio::test]
async fn a_fetch_reply_ranks_with_the_group_streams() {
	let (origin, _broadcast, _track) = fetch_origin(1);
	let request = lite::Fetch {
		priority: 3,
		..fetch_request(0, 0, None)
	}
	.encode_bytes(Version::Lite06)
	.unwrap()
	.to_vec();

	let mut wire = FetchWire::build(Version::Lite06, origin.consume(), request.clone(), |script| {
		ScriptedSession::new(script).with_groups()
	})
	.await;
	assert!(wire.drive().await);
	assert_eq!(payloads(&wire.frames()), ["0"]);
	let log = &wire.session.log;
	let (group, priority) = *log.groups().last().expect("a send group");
	assert_eq!(priority, crate::priority::group(3, 0));
	assert!(log.joins().contains(&(0, group)), "{:?}", log.joins());
	assert_eq!(
		log.orders().last(),
		Some(&(0, crate::priority::in_group(0, 0, Order::Descending)))
	);

	let mut wire = FetchWire::build(Version::Lite06, origin.consume(), request, ScriptedSession::new).await;
	assert!(wire.drive().await);
	assert_eq!(payloads(&wire.frames()), ["0"]);
	assert_eq!(
		wire.session.log.priorities().last(),
		Some(&i64::from(PriorityHandle::send_order_of(0))),
		"ranked by the queue, not at control priority"
	);
}
