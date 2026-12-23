use super::*;
use crate::coding::Decode;
use crate::frame::Frame;
use crate::ietf::GroupOrder;
use crate::lite::test_transport::SinkSession;
use crate::model::ProduceTest;
use futures::FutureExt;

async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

fn occurrences(log: &crate::lite::test_transport::Log, needle: &[u8]) -> usize {
	let writes = log.writes.lock().unwrap();
	writes.windows(needle.len()).filter(|window| *window == needle).count()
}

/// NAMESPACE and NAMESPACE_DONE suffixes on a SUBSCRIBE_NAMESPACE stream, in order.
fn namespace_events(bytes: &[u8], version: Version) -> Vec<(u64, String)> {
	let mut dec = crate::coding::Decoder::new(bytes, version.into());
	let mut out = Vec::new();
	while !dec.is_empty() {
		let id = dec.varint().expect("message type");
		match id {
			ietf::RequestOk::ID => {
				ietf::RequestOk::decode(&mut dec, version).expect("request ok");
			}
			ietf::Namespace::ID => {
				let msg = ietf::Namespace::decode(&mut dec, version).expect("namespace");
				out.push((id, msg.suffix.as_str().to_owned()));
			}
			ietf::NamespaceDone::ID => {
				let msg = ietf::NamespaceDone::decode(&mut dec, version).expect("namespace done");
				out.push((id, msg.suffix.as_str().to_owned()));
			}
			other => panic!("unexpected message {other:#x}"),
		}
	}
	out
}

/// A SETUP slot already filled with what the peer declared. The announce loops block
/// on it, so a test that leaves it empty is a test that never advertises.
fn declared(solicit: Option<bool>) -> peer::PeerSetup {
	let slot = peer::PeerSetup::default();
	slot.set(peer::Peer {
		solicit,
		..Default::default()
	});
	slot
}

/// An absent subscriber Max Age serves every cached group the publisher's max age still
/// leaves fresh.
#[test]
fn serving_subscription_keeps_retained_backlog() {
	let producer = track::Producer::new(
		std::sync::Arc::new(crate::broadcast::Info::default()),
		"video",
		crate::track::Info::timed(),
	);
	for millis in [0, 1000] {
		let mut group = producer.append_next().unwrap();
		group
			.write_frame(Frame::new(
				crate::Timestamp::from_millis(millis).unwrap(),
				b"frame".as_slice(),
			))
			.unwrap();
		group.finish().unwrap();
	}

	let subscription = serving_subscription(128);
	assert_eq!(
		subscription.ranges,
		[track::Range::ALL.with_priority(-1)],
		"no Max Age leaves the publisher's max age alone"
	);
	let mut subscriber = producer.subscribe(subscription);
	for key in [1, 0] {
		let group = subscriber
			.recv_group()
			.now_or_never()
			.expect("retained group should be ready")
			.unwrap()
			.expect("track should remain open");
		assert_eq!(group.start, key);
	}
}

/// A peer that requires solicitation, which is what hands the advertisements to the
/// SUBSCRIBE_NAMESPACE stream.
fn requires_solicitation() -> peer::PeerSetup {
	declared(Some(true))
}

/// A publisher for a peer assigned `assigned`, over an origin holding two
/// broadcasts: `from/peer`, whose only route flows through `assigned`, and
/// `from/us`, which does not. The producers are returned so the routes outlive
/// the assertions.
async fn echo_harness(assigned: crate::Hop) -> (Publisher, origin::Consumer, Vec<crate::model::AnnounceProducer>) {
	let other = crate::Hop::new(778).unwrap();
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();

	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::new(assigned.id()).unwrap(),
		peer::PeerSetup::default(),
		Version::Draft18,
	);

	let mut echoed_hops = crate::Hops::new();
	echoed_hops.push(crate::Hop::UNKNOWN).unwrap();
	let echoed = origin
		.announce(
			"from/peer",
			crate::origin::RouteInfo::new()
				.with_hops(echoed_hops)
				.with_via(assigned),
		)
		.unwrap();

	let mut local_hops = crate::Hops::new();
	local_hops.push(other).unwrap();
	let local = origin
		.announce("from/us", crate::origin::RouteInfo::new().with_hops(local_hops))
		.unwrap();

	(publisher, consumer, vec![echoed, local])
}

/// A broadcast whose every route flows through the peer's assigned identity
/// (`Client::with_peer_node`) is never advertised to that peer; it would only
/// echo the peer's own content back at it. A broadcast with an independent
/// route still is.
#[kio::test]
async fn assigned_peer_hop_filters_echoed_announces() {
	let assigned = crate::Hop::new(777).unwrap();
	let (publisher, consumer, _routes) = echo_harness(assigned).await;

	let peer = cluster::Peer::default();

	// The cursor is what filters: an excluded consumer never sees the echoed route.
	let mut announced = consumer.excluding(assigned).routes();
	let local = announced.assert_next_active("from/us");
	announced.assert_next_wait();

	assert_eq!(publisher.select(&local, &peer), Advert::Some(Default::default()));
}

/// An anonymous chain received from an identified peer keeps the 0 on the wire
/// and is never advertised back to that session: split-horizon matches `via`
/// as well as the chain.
#[kio::test]
async fn anonymous_chain_is_forwarded_with_zero_and_not_echoed() {
	let assigned = crate::Hop::new(777).unwrap();
	let r1 = crate::Hop::new(9).unwrap();
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(crate::lite::test_transport::SinkSession::new(Default::default())),
		origin.consume(),
		Control::new(false),
		crate::NodeId::new(assigned.id()).unwrap(),
		peer::PeerSetup::default(),
		Version::Draft18,
	);
	let mut hops = crate::Hops::new();
	hops.push(crate::Hop::UNKNOWN).unwrap();
	hops.push(r1).unwrap();
	let _echoed = origin
		.announce(
			"from/peer",
			crate::origin::RouteInfo::new().with_hops(hops.clone()).with_via(r1),
		)
		.unwrap();

	let peer = cluster::Peer {
		hop: Some(r1),
		cost: None,
	};
	let mut announced = consumer.excluding(publisher.exclude(&peer)).routes();
	announced.assert_next_wait();

	let forwarded = cluster::Advert::forward(&hops, 0, crate::Hop::new(1).unwrap()).unwrap();
	let ids: Vec<_> = forwarded.hops.hops().iter().map(|h| h.id()).collect();
	assert_eq!(ids, vec![0, 9, 1]);
}

/// Declaring the reserved 0 turns the extension on while naming nobody, so the
/// identity we assigned stands in, exactly as for a peer that never negotiated.
/// Asserted on the resolution itself rather than through an advertisement: a
/// negotiated peer always sends its own HOP_PATH, so a route attributed to the
/// assigned identity is a state this peer class cannot reach; see
/// [`a_declared_zero_chain_is_not_advertised_back`] for what it gets instead.
#[kio::test]
async fn withheld_peer_hop_falls_back_to_assigned() {
	let assigned = crate::Hop::new(777).unwrap();
	let declared = crate::Hop::new(9).unwrap();
	let (publisher, _consumer, _routes) = echo_harness(assigned).await;

	let withheld = cluster::Peer {
		hop: Some(crate::Hop::UNKNOWN),
		cost: None,
	};
	assert!(withheld.negotiated(), "the extension is on");
	assert_eq!(publisher.exclude(&withheld), assigned, "0 names nobody, so we do");

	let absent = cluster::Peer::default();
	assert_eq!(publisher.exclude(&absent), assigned, "so does declaring nothing");

	let named = cluster::Peer {
		hop: Some(declared),
		cost: None,
	};
	assert_eq!(publisher.exclude(&named), declared, "a declared identity wins");
}

/// A peer that negotiated the extension MUST send a HOP_PATH on every advertisement,
/// and one that declared 0 names itself 0 there. An arriving chain is not rewritten,
/// so the route carries 0; the assigned identity stays on `via` and split-horizon
/// matches it, so the peer is not advertised its own route back.
#[kio::test]
async fn a_declared_zero_chain_is_not_advertised_back() {
	let assigned = crate::Hop::new(777).unwrap();
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let consumer = origin.consume();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(crate::lite::test_transport::SinkSession::new(Default::default())),
		origin.consume(),
		Control::new(false),
		crate::NodeId::new(assigned.id()).unwrap(),
		peer::PeerSetup::default(),
		Version::Draft18,
	);

	// The chain as ingress stores it: the peer named itself 0, and `via` is the
	// identity we assigned that session.
	let mut hops = crate::Hops::new();
	hops.push(crate::Hop::UNKNOWN).unwrap();
	let _echoed = origin
		.announce(
			"from/peer",
			crate::origin::RouteInfo::new().with_hops(hops).with_via(assigned),
		)
		.unwrap();

	let peer = cluster::Peer {
		hop: Some(crate::Hop::UNKNOWN),
		cost: None,
	};
	let mut announced = consumer.excluding(publisher.exclude(&peer)).routes();
	announced.assert_next_wait();
}

#[kio::test]
async fn revoking_a_counted_namespace_during_ok_flush_resets_the_request() {
	check_counted_revocation(0).await;
}

#[kio::test]
async fn revoking_a_counted_namespace_after_ok_resets_before_resuming() {
	check_counted_revocation(1).await;
}

async fn check_counted_revocation(allowed_writes: usize) {
	use crate::lite::test_transport::{Log, PendingRecv, SinkSend};
	use crate::transport::boxed::{RecvStream, SendStream};

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _cam = origin.announce("private-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;
	let writes = kio::Producer::new(allowed_writes);
	let log = Log::default();
	let send = SinkSend::stepped(log.clone(), writes.consume());
	let stream = Stream {
		writer: crate::coding::Writer::new(SendStream::new(send), Version::Draft18),
		reader: crate::coding::Reader::new(RecvStream::new(PendingRecv), Version::Draft18),
	};
	let setup = peer::PeerSetup::default();
	setup.set(peer::Peer {
		active_count: true,
		..Default::default()
	});
	let auth = crate::auth::Link::new(false);
	let handle = auth.handle();
	handle.authorize(&crate::auth::Grant::all());
	let transport = crate::driver::Transport::new(SinkSession::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		transport,
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		setup,
		Version::Draft18,
	)
	.with_auth(auth.clone());
	let msg = ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(1),
		namespace: crate::Path::empty(),
		hidden: false,
	};
	let mut run = std::pin::pin!(publisher.run_subscribe_namespace_stream(stream, msg));
	assert!(futures::poll!(run.as_mut()).is_pending());
	assert_eq!(log.writes.lock().unwrap().is_empty(), allowed_writes == 0);
	handle.authorize(&crate::auth::Grant::default());
	*writes.write().ok().unwrap() = 3;
	assert!(futures::poll!(run.as_mut()).is_ready());
	assert_eq!(log.resets().len(), 1);
	let bytes = log.writes.lock().unwrap();
	let mut dec = crate::coding::Decoder::new(&bytes, Version::Draft18.into());
	assert_eq!(dec.varint().unwrap(), ietf::RequestOk::ID);
	assert_eq!(
		ietf::RequestOk::decode(&mut dec, Version::Draft18).unwrap().active,
		Some(1)
	);
	assert!(dec.is_empty(), "the revoked name must not follow the OK");
}

/// MoQ Active Count: the OK counts exactly the NAMESPACE messages that follow it,
/// so a route this peer is never told about is not counted either. Counting one would
/// leave the peer waiting on a message that never comes.
#[kio::test]
async fn the_ok_counts_only_what_is_advertised() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();

	let session = SinkSession::gated_bi(kio::Producer::new(true).consume());
	let log = session.log.clone();
	let setup = peer::PeerSetup::default();
	setup.set(peer::Peer {
		cluster: cluster::Peer {
			hop: Some(crate::Hop::new(9).unwrap()),
			cost: None,
		},
		solicit: Some(true),
		active_count: true,
		..Default::default()
	});
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		setup,
		Version::Draft18,
	);

	let mut clean = crate::Hops::new();
	clean.push(crate::Hop::new(778).unwrap()).unwrap();
	let _clean = origin
		.announce("cam-clean", crate::origin::RouteInfo::new().with_hops(clean))
		.unwrap();
	// A chain with no room left for our own hop cannot be forwarded.
	let mut full = crate::Hops::new();
	while full.push(crate::Hop::new(100 + full.len() as u64).unwrap()).is_ok() {}
	let _full = origin
		.announce("cam-full", crate::origin::RouteInfo::new().with_hops(full))
		.unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Draft18)
		.await
		.unwrap();
	let msg = ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(1),
		namespace: crate::Path::from_static(""),
		hidden: false,
	};
	let mut run = std::pin::pin!(publisher.run_subscribe_namespace_stream(stream, msg));
	assert!(futures::poll!(run.as_mut()).is_pending());

	assert_eq!(occurrences(&log, b"cam-clean"), 1);
	assert_eq!(occurrences(&log, b"cam-full"), 0);

	let expected = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(expected.clone())),
		Version::Draft18,
	);
	writer.varint(ietf::RequestOk::ID).await.unwrap();
	writer
		.encode(&ietf::RequestOk {
			largest: None,
			active: Some(1),
		})
		.await
		.unwrap();
	let expected = expected.writes.lock().unwrap().clone();
	assert!(
		log.writes.lock().unwrap().starts_with(&expected),
		"the OK counts one NAMESPACE"
	);
}

/// A same-path source can splice into (or detach from) an existing broadcast
/// without an origin-level (un)announce, silently flipping `advertisable`.
/// Namespace forwarding must follow: advertise when a clean route appears,
/// withdraw when the last one detaches.
#[kio::test]
async fn namespace_follows_route_eligibility_changes() {
	let assigned = crate::Hop::new(777).unwrap();
	let clean_publisher = crate::Hop::new(778).unwrap();
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();

	let gate = kio::Producer::new(true);
	let session = SinkSession::gated_bi(gate.consume());
	let log = session.log.clone();
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::new(assigned.id()).unwrap(),
		requires_solicitation(),
		Version::Draft18,
	);
	let withdrawal = publisher.withdrawal.clone();

	// The prefix starts with only a route from the assigned peer: hop 0 on the
	// chain, identity on `via`.
	let mut tainted_hops = crate::Hops::new();
	tainted_hops.push(crate::Hop::UNKNOWN).unwrap();
	let _tainted = origin
		.announce(
			"route-flip-cam",
			crate::origin::RouteInfo::new()
				.with_hops(tainted_hops)
				.with_via(assigned),
		)
		.unwrap();
	settle().await;

	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), Version::Draft18)
		.await
		.unwrap();
	let msg = ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(1),
		namespace: crate::Path::from_static(""),
		hidden: false,
	};
	let mut run = std::pin::pin!(publisher.run_subscribe_namespace_stream(stream, msg));

	// Initial set: the tainted-only broadcast is filtered, nothing but the OK
	// response on the wire.
	assert!(futures::poll!(run.as_mut()).is_pending());
	assert_eq!(occurrences(&log, b"route-flip-cam"), 0);

	// A clean route joins the same prefix: the excluded cursor now has a best
	// visible route, so the namespace must be advertised.
	let mut clean_hops = crate::Hops::new();
	clean_hops.push(clean_publisher).unwrap();
	let clean = origin
		.announce("route-flip-cam", crate::origin::RouteInfo::new().with_hops(clean_hops))
		.unwrap();
	settle().await;
	assert!(futures::poll!(run.as_mut()).is_pending());
	assert_eq!(
		occurrences(&log, b"route-flip-cam"),
		1,
		"NAMESPACE after a clean route joins"
	);

	// The clean route retracts, leaving only the tainted one: withdrawn.
	drop(clean);
	settle().await;
	// Control the race explicitly: the session starts its graceful withdrawal while
	// the route's End is still queued on the announce cursor. End must win the wire
	// order so the peer reports a clean end rather than Offline.
	withdrawal.begin();
	assert!(matches!(futures::poll!(run.as_mut()), std::task::Poll::Ready(Ok(()))));
	assert_eq!(
		occurrences(&log, b"route-flip-cam"),
		2,
		"NAMESPACE_DONE after the last clean route detaches"
	);
	assert_eq!(
		namespace_events(&log.writes.lock().unwrap(), Version::Draft18),
		vec![
			(ietf::Namespace::ID, "route-flip-cam".to_owned()),
			(ietf::NamespaceDone::ID, "route-flip-cam".to_owned()),
		],
		"the clean End precedes session withdrawal",
	);
}

/// The peer's OK to a PUBLISH_NAMESPACE, framed exactly as the announce path
/// reads it -- built with the crate's own writer so the framing can't drift
/// from the encoder under test.
/// A REQUEST_ERROR declining an advertisement, with the retry interval the peer asked
/// for in milliseconds. Zero means it does not want the namespace offered again.
async fn publish_namespace_error(version: Version, retry_interval: u64) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);

	writer.varint(ietf::RequestError::ID).await.unwrap();
	writer
		.encode(&ietf::RequestError {
			// UNINTERESTED.
			error_code: 0x20,
			reason_phrase: "no".into(),
			retry_interval,
		})
		.await
		.unwrap();

	log.writes.lock().unwrap().clone()
}

/// A peer that refuses an advertisement with a retry interval of 0 is asking not to be
/// offered it again, and a relay says the same when another session only still holds the
/// name. So the offer comes back, but slowly: after 5 s and not before, on a wait that
/// doubles, and once a minute at most from then on. That keeps a permanent refusal
/// (unauthorized, uninterested) from becoming a request every few seconds for the life of
/// the session.
#[kio::test]
async fn a_refusal_that_forbids_retrying_comes_back_on_a_slow_backoff() {
	let refusal = publish_namespace_error(Version::Draft18, 0).await;
	// The waits sum to 255 s, and each offer may come up to a sweep late.
	let offers = reoffers(vec![refusal; 16], None, |_| {}, Duration::from_secs(300)).await;
	assert_waits(&offers, &[5, 10, 20, 40, 60, 60, 60]);
}

/// An acceptance starts the wait over: a peer that took the namespace and refuses it
/// again later is asked again after 5 s, not after the wait it had built up before.
#[kio::test]
async fn an_acceptance_resets_the_refusal_wait() {
	let refusal = publish_namespace_error(Version::Draft18, 0).await;
	let ok = publish_namespace_ok(Version::Draft18).await;
	// Refused twice, so the next refusal would wait 20 s. Taken, then ended by the peer
	// (the stream finishes after each answer), which brings the offer back at once.
	let scripts = vec![
		refusal.clone(),
		refusal.clone(),
		ok,
		refusal.clone(),
		refusal.clone(),
		refusal,
	];
	let offers = reoffers(scripts, None, |_| {}, Duration::from_secs(60)).await;
	assert!(offers.len() >= 5, "offers at {offers:?}");
	let gaps: Vec<_> = offers.windows(2).map(|pair| pair[1] - pair[0]).collect();
	assert!(
		gaps[2] < Duration::from_secs(6),
		"the ended advertisement came back at {offers:?}"
	);
	assert!(
		gaps[3] >= REOFFER_BASE && gaps[3] < REOFFER_BASE + SWEEP_SLACK,
		"the wait after an acceptance did not start over: offers at {offers:?}"
	);
}

/// A grant that narrows and widens again while a refusal's wait runs leaves the
/// namespace pending: the narrow found nothing to send and stopped coming back to it, so
/// the widen has to arm the retry again for the offer to return once the wait is over.
#[kio::test]
async fn a_grant_restored_inside_a_refusal_wait_still_comes_back() {
	let refusal = publish_namespace_error(Version::Draft18, 0).await;
	let auth = crate::auth::Link::new(false);
	let handle = auth.handle();
	let offers = reoffers(
		vec![refusal; 4],
		Some(auth.clone()),
		|elapsed| match elapsed.as_millis() {
			1_000 => handle.authorize(&crate::auth::Grant::default()),
			2_000 => handle.authorize(&crate::auth::Grant::all()),
			_ => {}
		},
		Duration::from_secs(15),
	)
	.await;
	assert_waits(&offers, &[5]);
}

/// How late an offer may come past its wait: the sweep wakes for the wait itself, so only
/// a step of [`reoffers`]' clock.
const SWEEP_SLACK: Duration = Duration::from_millis(200);

/// Assert the offers at `offers` came back after each of `waits` seconds, never sooner
/// and no later than [`SWEEP_SLACK`] after.
#[track_caller]
fn assert_waits(offers: &[Duration], waits: &[u64]) {
	assert!(offers.len() > waits.len(), "offers at {offers:?}");
	for (pair, wait) in offers.windows(2).zip(waits) {
		let (gap, wait) = (pair[1] - pair[0], Duration::from_secs(*wait));
		assert!(
			gap >= wait && gap < wait + SWEEP_SLACK,
			"expected a {wait:?} wait: offers at {offers:?}"
		);
	}
}

/// Run the announce loop for one broadcast against a peer that answers each
/// PUBLISH_NAMESPACE with the next of `scripts` and then finishes the stream. The sim
/// clock steps 100 ms at a time over `span`, calling `step` with the time elapsed first.
/// Returns when each offer went out, from the start.
async fn reoffers(
	scripts: Vec<Vec<u8>>,
	auth: Option<crate::auth::Link>,
	mut step: impl FnMut(Duration),
	span: Duration,
) -> Vec<Duration> {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _cam = origin.announce("lonely-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;
	let session = crate::lite::test_transport::ScriptedSession::per_stream_eof(scripts);
	let log = session.log.clone();
	let mut publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		Version::Draft18,
	);
	if let Some(auth) = auth {
		publisher = publisher.with_auth(auth);
	}
	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	let start = kio::clock::Instant::now();
	let mut offers = Vec::new();
	let mut elapsed = Duration::ZERO;
	while elapsed < span {
		step(elapsed);
		for _ in 0..3 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			kio::clock::sim::yield_now().await;
		}
		while occurrences(&log, b"lonely-cam") > offers.len() {
			offers.push(kio::clock::Instant::now().duration_since(start));
		}
		kio::clock::sim::advance(Duration::from_millis(100)).await;
		elapsed += Duration::from_millis(100);
	}
	offers
}

/// The largest retry interval a peer can encode is past the clock's range: it waits
/// forever rather than panicking the publisher.
#[kio::test]
async fn a_refusal_past_the_clock_s_range_is_not_retried() {
	refused_once(crate::coding::varint::MAX_QUIC).await;
}

/// Refuse the only advertisement with `retry_interval`, one past the clock's range, and
/// assert it is never re-offered.
async fn refused_once(retry_interval: u64) {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _cam = origin.announce("lonely-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	// Every stream is answered with the same refusal, so a retry would show up as a
	// second occurrence on the wire.
	let refusal = publish_namespace_error(VERSION, retry_interval).await;
	let session =
		crate::lite::test_transport::ScriptedSession::per_stream(vec![refusal.clone(), refusal.clone(), refusal]);
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"lonely-cam") > 0 {
			break;
		}
		settle().await;
	}
	assert_eq!(occurrences(&log, b"lonely-cam"), 1, "the advertisement never went out");

	// Well past every retry the loop would otherwise take.
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		tick().await;
	}

	assert_eq!(
		occurrences(&log, b"lonely-cam"),
		1,
		"re-offered a namespace the peer asked not to be offered again"
	);
}

async fn publish_namespace_ok(version: Version) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);

	// The response names no request id: it rides the request's stream.
	writer.varint(ietf::RequestOk::ID).await.unwrap();
	writer
		.encode(&ietf::RequestOk {
			largest: None,
			active: None,
		})
		.await
		.unwrap();

	let writes = log.writes.lock().unwrap();
	writes.clone()
}

/// A peer that declared nothing is told without being asked. Relays that never send
/// SUBSCRIBE_NAMESPACE hear nothing otherwise, and every third-party one behaves
/// that way: a publisher is expected to announce itself.
#[kio::test]
async fn a_peer_that_declared_nothing_is_told_unsolicited() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _local = origin.announce("local-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	// The only stream is the PUBLISH_NAMESPACE request we open ourselves.
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![publish_namespace_ok(VERSION).await]);
	let log = session.log.clone();

	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"local-cam") >= 1 {
			break;
		}
		settle().await;
	}

	assert_eq!(
		occurrences(&log, b"local-cam"),
		1,
		"PUBLISH_NAMESPACE without a SUBSCRIBE_NAMESPACE"
	);
	assert_eq!(log.bi_opens(), 1, "one request stream");
}

/// A PUBLISH_NAMESPACE is withdrawn by cancelling its request: reset
/// plus STOP_SENDING. A FIN there is a protocol violation some peers close on.
#[kio::test]
async fn publish_namespace_withdraws_by_reset() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let local = origin.announce("local-cam", crate::origin::RouteInfo::new()).unwrap();
		settle().await;

		let session =
			crate::lite::test_transport::ScriptedSession::per_stream(vec![publish_namespace_ok(version).await]);
		let log = session.log.clone();
		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		);

		let mut run = std::pin::pin!(publisher.run_publish_namespaces());
		for _ in 0..100 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			if occurrences(&log, b"local-cam") >= 1 {
				break;
			}
			settle().await;
		}
		assert_eq!(occurrences(&log, b"local-cam"), 1, "{version}: PUBLISH_NAMESPACE");
		let advertised = log.writes.lock().unwrap().len();

		drop(local);
		for _ in 0..100 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			if !log.resets().is_empty() {
				break;
			}
			settle().await;
		}

		let cancelled = crate::ietf::error::CANCELLED;
		assert_eq!(log.resets(), vec![cancelled], "{version}: reset");
		assert_eq!(log.stops(), vec![cancelled], "{version}: STOP_SENDING");
		// No PUBLISH_NAMESPACE_DONE: a receiver reads its type as a protocol violation.
		assert_eq!(
			log.writes.lock().unwrap().len(),
			advertised,
			"{version}: wrote a message"
		);
		assert!(
			!log.trail()
				.iter()
				.any(|(_, sent)| *sent == crate::lite::test_transport::Sent::Finish),
			"{version}: FIN"
		);
		assert!(log.closes().is_empty(), "{version}: the session closed");
	}
}

/// Drive both announce loops at once against a peer that declared `solicit`,
/// returning how many times the namespace hit the wire and how many bidi streams
/// were opened. One stream means the entry rode the subscription inline; two means
/// it went out as its own PUBLISH_NAMESPACE request.
async fn advertise_both_ways(solicit: Option<bool>) -> (usize, usize) {
	let log = advertise_with_hidden(Discovery {
		solicit,
		..Discovery::default()
	})
	.await;
	(occurrences(&log, b"cam"), log.bi_opens())
}

/// [`advertise_both_ways`] with a hidden `.stats/node` beside `cam`, and the peer's
/// SUBSCRIBE_NAMESPACE for `prefix` opting in to hidden namespaces or not.
struct Discovery<'a> {
	version: Version,
	declared: bool,
	solicit: Option<bool>,
	prefix: &'a str,
	hidden: bool,
	scoped: bool,
}

impl Default for Discovery<'_> {
	fn default() -> Self {
		Self {
			version: Version::Draft18,
			declared: true,
			solicit: Some(true),
			prefix: "",
			hidden: false,
			scoped: false,
		}
	}
}

async fn advertise_with_hidden(case: Discovery<'_>) -> crate::lite::test_transport::Log {
	let Discovery {
		version,
		declared: hidden_declared,
		solicit,
		prefix,
		hidden,
		scoped,
	} = case;
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();
	let _stats = origin.announce(".stats/node", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	// Stream 1 is the peer's SUBSCRIBE_NAMESPACE; stream 2, if opened at all, is our
	// PUBLISH_NAMESPACE request.
	let session =
		crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new(), publish_namespace_ok(version).await]);
	let log = session.log.clone();

	let setup = peer::PeerSetup::default();
	setup.set(peer::Peer {
		solicit,
		hidden: hidden_declared,
		..Default::default()
	});
	let consume = match scoped {
		true => origin
			.consume()
			.scope("", &crate::Prefix::try_from(".stats").unwrap().into())
			.unwrap(),
		false => origin.consume(),
	};
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		consume,
		Control::new(false),
		crate::NodeId::TEST_PEER,
		setup,
		version,
	);

	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
		.await
		.unwrap();
	let msg = ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(1),
		namespace: crate::Path::new(prefix).unwrap(),
		hidden,
	};
	let mut solicited = std::pin::pin!(publisher.clone().run_subscribe_namespace_stream(stream, msg));
	let mut unsolicited = std::pin::pin!(publisher.run_publish_namespaces());

	// Poll well past the first advertisement, so a second one from the other loop
	// would show up rather than being missed by an early break. The unsolicited loop
	// finishes immediately when the peer requires solicitation, and a completed
	// future must not be polled again.
	let mut quiet = false;
	for _ in 0..100 {
		assert!(futures::poll!(solicited.as_mut()).is_pending());
		if !quiet {
			quiet = futures::poll!(unsolicited.as_mut()).is_ready();
		}
		settle().await;
	}

	log
}

/// A hidden namespace reaches only a subscription that opted in or named its dot
/// segment. The subscription also repeats every visible
/// namespace the unsolicited loop already sent. A NAMESPACE is discovery, not
/// a second route.
#[kio::test]
async fn hidden_namespaces_need_an_opt_in() {
	for (solicit, prefix, hidden, cam, stats) in [
		(Some(false), "", false, 2, 0),
		(Some(false), "", true, 2, 1),
		(Some(false), ".stats", false, 1, 1),
		(Some(true), "", false, 1, 0),
		(Some(true), "", true, 1, 1),
		(Some(true), ".stats", false, 0, 1),
	] {
		let log = advertise_with_hidden(Discovery {
			solicit,
			prefix,
			hidden,
			..Discovery::default()
		})
		.await;
		let case = format!("solicit {solicit:?}, prefix {prefix:?}, hidden {hidden}");
		assert_eq!(occurrences(&log, b"cam"), cam, "{case}");
		// An inline entry names its suffix, so count the leaf.
		assert_eq!(occurrences(&log, b"node"), stats, "{case}");
	}
}

#[kio::test]
async fn hidden_discovery_obeys_peer_setup_and_requested_prefix() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for declared in [false, true] {
			for solicit in [Some(false), Some(true)] {
				for scoped in [false, true] {
					for (prefix, hidden) in [("", false), ("", true), (".stats", false)] {
						let log = advertise_with_hidden(Discovery {
							version,
							declared,
							solicit,
							prefix,
							hidden,
							scoped,
						})
						.await;
						// Visible on the subscription: not filtered, opted in, or the prefix
						// names the dot segment. The unsolicited loop sends a dot namespace
						// only when the peer did not declare MoQ Hidden.
						let on_stream = !declared || hidden || prefix == ".stats";
						let unsolicited = solicit != Some(true) && !declared;
						let expected = usize::from(on_stream) + usize::from(unsolicited);
						assert_eq!(
							occurrences(&log, b"node"),
							expected,
							"{version:?}: declared={declared}, solicit={solicit:?}, scoped={scoped}, prefix={prefix}, hidden={hidden}"
						);
					}
				}
			}
		}
	}
}

/// A peer that did not ask to be solicited hears each namespace twice: an
/// unsolicited PUBLISH_NAMESPACE and a NAMESPACE on the SUBSCRIBE_NAMESPACE stream.
/// Those are two discoveries of one namespace, not two routes. A peer that asked to
/// be solicited hears it only on the stream.
#[kio::test]
async fn a_non_solicit_peer_hears_a_namespace_both_ways() {
	let (times, streams) = advertise_both_ways(Some(false)).await;
	assert_eq!(times, 2, "PUBLISH_NAMESPACE and NAMESPACE");
	assert_eq!(streams, 2, "the subscription plus one PUBLISH_NAMESPACE request");

	let (once, streams) = advertise_both_ways(Some(true)).await;
	assert_eq!(once, 1, "a peer that asked to be told on request is told once");
	assert_eq!(streams, 1, "inline on the SUBSCRIBE_NAMESPACE stream it asked on");
}

/// A peer that did not send SOLICIT still gets NAMESPACE on its SUBSCRIBE_NAMESPACE
/// stream: one for a match that already exists, one announced
/// after, then NAMESPACE_DONE when that announcement ends.
#[kio::test]
async fn a_non_solicit_subscribe_namespace_carries_namespace() {
	for version in [Version::Draft18] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let early = origin.announce("early-cam", crate::origin::RouteInfo::new()).unwrap();
		settle().await;

		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new()]);
		let log = session.log.clone();

		let peer_setup = peer::PeerSetup::default();
		peer_setup.set(peer::Peer::default());

		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			peer_setup,
			version,
		);

		let stream = Stream::open(&crate::driver::Transport::new(session.clone()), version)
			.await
			.unwrap();
		let msg = ietf::SubscribeNamespace {
			authorization_token: None,
			request_id: RequestId(1),
			namespace: crate::Path::from_static(""),
			hidden: false,
		};
		let mut run = std::pin::pin!(publisher.run_subscribe_namespace_stream(stream, msg));

		for _ in 0..100 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			if occurrences(&log, b"early-cam") >= 1 {
				break;
			}
			settle().await;
		}
		let bytes = log.writes.lock().unwrap().clone();
		assert_eq!(
			namespace_events(&bytes, version),
			vec![(ietf::Namespace::ID, "early-cam".to_owned())],
			"{version:?}: existing match",
		);

		let _late = origin.announce("late-cam", crate::origin::RouteInfo::new()).unwrap();
		for _ in 0..100 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			if occurrences(&log, b"late-cam") >= 1 {
				break;
			}
			settle().await;
		}
		let bytes = log.writes.lock().unwrap().clone();
		assert_eq!(
			namespace_events(&bytes, version),
			vec![
				(ietf::Namespace::ID, "early-cam".to_owned()),
				(ietf::Namespace::ID, "late-cam".to_owned()),
			],
			"{version:?}: announced later",
		);

		drop(early);
		for _ in 0..100 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			if occurrences(&log, b"early-cam") >= 2 {
				break;
			}
			settle().await;
		}
		let bytes = log.writes.lock().unwrap().clone();
		assert_eq!(
			namespace_events(&bytes, version),
			vec![
				(ietf::Namespace::ID, "early-cam".to_owned()),
				(ietf::Namespace::ID, "late-cam".to_owned()),
				(ietf::NamespaceDone::ID, "early-cam".to_owned()),
			],
			"{version:?}: NAMESPACE_DONE when it ends",
		);
	}
}

/// Send capacity can park an admitted stream's header. That must not wedge the loop:
/// withdrawals queued behind it still need to progress. A withdrawal ends its request's
/// own stream, which needs no new open, so it is visible while every open is blocked.
#[kio::test]
async fn a_parked_open_still_lets_a_namespace_be_withdrawn() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let first = origin.announce("first-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	// The first advertisement has send capacity, and the peer answers it.
	let gate = kio::Producer::new(true);
	let ok = publish_namespace_ok(VERSION).await;
	let session = crate::lite::test_transport::ScriptedSession::gated_open(vec![ok.clone(), ok], gate.consume());
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"first-cam") > 0 {
			break;
		}
		settle().await;
	}
	assert_eq!(
		occurrences(&log, b"first-cam"),
		1,
		"the first advertisement never went out"
	);

	// Send capacity runs out before the second advertisement can send its header.
	set_gate(&gate, false);
	let _second = origin.announce("second-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	// Retiring the first needs no new stream, so the loop has to reach
	// it despite the open above.
	drop(first);

	let ended = || {
		log.trail()
			.into_iter()
			.any(|(_, sent)| !matches!(sent, crate::lite::test_transport::Sent::Write(_)))
	};
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if ended() {
			break;
		}
		tick().await;
	}
	assert!(ended(), "the withdrawal never went out: the open wedged the loop");

	// Send capacity returns, and nothing else about the origin changes.
	set_gate(&gate, true);

	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"second-cam") > 0 {
			break;
		}
		tick().await;
	}
	assert_eq!(
		occurrences(&log, b"second-cam"),
		1,
		"never retried once credit returned"
	);
}

/// A namespace nobody can advertise any more is not pending, whatever happened before.
/// `deferred` outliving the want would arm the retry timer forever for a wire message
/// that can never happen: not a spin, but a session that never sleeps.
#[kio::test]
async fn a_namespace_that_stops_being_advertisable_stops_being_deferred() {
	let assigned = crate::Hop::new(777).unwrap();

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();

	// A route that already passed through us must never be forwarded: `select`
	// wants nothing, which is what the peer already holds.
	let mut hops = crate::Hops::new();
	hops.push(crate::Hop::new(1).unwrap()).unwrap();

	let session = crate::lite::test_transport::SinkSession::new(Default::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::new(assigned.id()).unwrap(),
		declared(Some(false)),
		Version::Draft18,
	);

	// The state a refused or failed offer leaves behind: the peer holds nothing, and
	// the loop is coming back to it on a timer.
	let suffix: crate::Path = crate::Path::from_static("from/peer");
	let mut watch = Watched::new(crate::origin::RouteInfo::new().with_hops(hops));
	watch.deferred = true;

	let mut ns = Namespaces::new(cluster::Peer::default(), Target::Requests);
	ns.watched.insert(suffix.clone(), watch);

	publisher.sync_namespace(&mut ns, &suffix, &suffix).unwrap();

	assert!(
		!ns.watched[&suffix].deferred,
		"the retry timer stays armed for a namespace that can never be advertised"
	);
}

/// A minimum wait binds every path back to the namespace, not just the retry sweep.
/// A route change re-prices the advertisement; it does not excuse us from the wait the
/// peer asked for.
#[kio::test]
async fn a_route_change_still_waits_out_a_refusal() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	// One identity, so the second route re-prices the identity rather than restart it.
	let identity = crate::Identity::random();
	let cam = origin
		.announce(
			"solo-cam",
			crate::origin::RouteInfo::new().with_identity(identity.clone(), 0),
		)
		.unwrap();
	settle().await;

	// Refused with a wait far longer than any backoff the loop would take on its own.
	let refusal = publish_namespace_error(VERSION, 600_000).await;
	let session =
		crate::lite::test_transport::ScriptedSession::per_stream(vec![refusal.clone(), refusal.clone(), refusal]);
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"solo-cam") > 0 {
			break;
		}
		settle().await;
	}
	assert_eq!(occurrences(&log, b"solo-cam"), 1, "the advertisement never went out");

	// A cheaper second route makes the advertisement worth re-pricing, which is a
	// path back into the reconciliation that does not go through the retry timer.
	let _standby = origin
		.announce(
			"solo-cam",
			crate::origin::RouteInfo::new().with_identity(identity, 0).with_cost(0),
		)
		.unwrap();

	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		tick().await;
	}

	assert_eq!(
		occurrences(&log, b"solo-cam"),
		1,
		"re-offered inside the wait the peer asked for"
	);

	drop(cam);
}

/// A SETUP slot for a peer that negotiated the cluster extension, so an
/// advertisement carries a path and a cost worth repricing.
fn clustered(solicit: Option<bool>) -> peer::PeerSetup {
	let slot = peer::PeerSetup::default();
	slot.set(peer::Peer {
		cluster: cluster::Peer {
			hop: Some(crate::Hop::new(9).unwrap()),
			cost: None,
		},
		solicit,
		hidden: false,
		active_count: false,
		flate: false,
	});
	slot
}

/// The bytes of one REQUEST_UPDATE, framed as the publisher writes it.
async fn request_update(version: Version, msg: &ietf::PublishNamespaceUpdate) -> Vec<u8> {
	let log = crate::lite::test_transport::Log::default();
	let mut writer = crate::coding::Writer::new(
		crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
		version,
	);
	writer.varint(ietf::PublishNamespaceUpdate::ID).await.unwrap();
	writer.encode(msg).await.unwrap();
	log.writes.lock().unwrap().clone()
}

/// A relay that starts carrying a namespace reprices it with REQUEST_UPDATE on the
/// request that already carries it, sending the changed parameter only. The new cost
/// is 0, which has to be explicit: REQUEST_UPDATE keeps an omitted parameter, so
/// leaving it out would keep the old price.
#[kio::test]
async fn a_repricing_is_a_request_update() {
	const VERSION: Version = Version::Draft18;

	// Forward the update at once: the hold is not what this checks.
	let origin = crate::origin::Config {
		update_hold: Duration::ZERO,
		..crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap())
	}
	.produce();
	// One identity, so the warm route re-prices the identity rather than restart it.
	let identity = crate::Identity::random();
	let _cold = origin
		.announce(
			"cam",
			crate::origin::RouteInfo::new()
				.with_identity(identity.clone(), 0)
				.with_cost(4),
		)
		.unwrap();
	settle().await;

	// One stream, answering the PUBLISH_NAMESPACE. The update goes unanswered: an answer
	// scripted ahead of it would arrive while the request is idle, which is a violation.
	let ok = publish_namespace_ok(VERSION).await;
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![ok]);
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		clustered(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"cam") >= 1 {
			break;
		}
		settle().await;
	}
	assert_eq!(occurrences(&log, b"cam"), 1, "the advertisement never went out");

	// We start carrying it: a free route outranks the cold one.
	let _warm = origin
		.announce(
			"cam",
			crate::origin::RouteInfo::new().with_identity(identity, 0).with_cost(0),
		)
		.unwrap();

	// The request consumed id 1, so the update takes the next of our parity. The
	// path is unchanged and omitted; the cost is an explicit 0.
	let expected = request_update(
		VERSION,
		&ietf::PublishNamespaceUpdate {
			request_id: RequestId(3),
			hops: None,
			cost: Some(0),
			authorization_token: None,
		},
	)
	.await;
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, &expected) >= 1 {
			break;
		}
		settle().await;
	}

	assert_eq!(occurrences(&log, &expected), 1, "REQUEST_UPDATE with an explicit 0");
	assert_eq!(occurrences(&log, b"cam"), 1, "PUBLISH_NAMESPACE was not repeated");
	assert_eq!(log.bi_opens(), 1, "the update rode the request's own stream");
}

/// A route from a different original publisher under the same identity (a replica)
/// withdraws the advertisement and makes it again on a fresh request rather than
/// updating it: a moq-cluster-01 receiver closes the session over an update that
/// changes the first HOP_PATH entry.
#[kio::test]
async fn a_replica_change_advertises_again() {
	const VERSION: Version = Version::Draft18;

	let origin = unheld_origin();
	let publisher_a = crate::Hops::try_from(vec![crate::Hop::new(7).unwrap()]).unwrap();
	let publisher_b = crate::Hops::try_from(vec![crate::Hop::new(8).unwrap()]).unwrap();
	let identity = crate::Identity::random();
	let _from_a = origin
		.announce(
			"cam",
			crate::origin::RouteInfo::new()
				.with_identity(identity.clone(), 0)
				.with_hops(publisher_a)
				.with_cost(4),
		)
		.unwrap();
	settle().await;

	let ok = publish_namespace_ok(VERSION).await;
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![ok.clone(), ok]);
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		clustered(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	poll_until(&mut run, &log, b"cam", 1).await;
	assert_eq!(occurrences(&log, b"cam"), 1, "the advertisement never went out");

	// A cheaper route from B wins the selection.
	let _from_b = origin
		.announce(
			"cam",
			crate::origin::RouteInfo::new()
				.with_identity(identity, 0)
				.with_hops(publisher_b)
				.with_cost(0),
		)
		.unwrap();
	poll_until(&mut run, &log, b"cam", 2).await;

	assert_eq!(occurrences(&log, b"cam"), 2, "PUBLISH_NAMESPACE was not made again");
	assert_eq!(log.bi_opens(), 2, "a fresh stream for the fresh request");
	// The new request carries B's path in full, our own hop (1) appended.
	let path = {
		let mut buf = Vec::new();
		let hops = crate::Hops::try_from(vec![crate::Hop::new(8).unwrap(), crate::Hop::new(1).unwrap()]).unwrap();
		let path = cluster::HopPath::new(hops);
		let mut w = crate::coding::Encoder::new(&mut buf, VERSION.into());
		super::super::Param::param_encode(&path, &mut w, VERSION).unwrap();
		buf
	};
	assert_eq!(occurrences(&log, &path), 1, "B's path rides the new request");
	let update = request_update(
		VERSION,
		&ietf::PublishNamespaceUpdate {
			request_id: RequestId(3),
			hops: Some(cluster::HopPath::new(
				crate::Hops::try_from(vec![crate::Hop::new(8).unwrap(), crate::Hop::new(1).unwrap()]).unwrap(),
			)),
			cost: Some(0),
			authorization_token: None,
		},
	)
	.await;
	assert_eq!(occurrences(&log, &update), 0, "an update named another publisher");
}

/// The same on a SUBSCRIBE_NAMESPACE stream: NAMESPACE has no update of its own, and a
/// repeat naming another original publisher closes a moq-cluster-01 session, so it is
/// NAMESPACE_DONE then a fresh NAMESPACE on the same stream.
#[kio::test]
async fn a_replica_change_renames_a_solicited_namespace() {
	const VERSION: Version = Version::Draft18;

	let origin = unheld_origin();
	let identity = crate::Identity::random();
	let route = |hop: u64, cost: u64| {
		crate::origin::RouteInfo::new()
			.with_identity(identity.clone(), 0)
			.with_hops(crate::Hops::try_from(vec![crate::Hop::new(hop).unwrap()]).unwrap())
			.with_cost(cost)
	};
	let _from_a = origin.announce("cam", route(7, 4)).unwrap();
	settle().await;

	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new()]);
	let log = session.log.clone();
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		clustered(Some(true)),
		VERSION,
	);
	let stream = Stream::open(&crate::driver::Transport::new(session.clone()), VERSION)
		.await
		.unwrap();
	let msg = ietf::SubscribeNamespace {
		authorization_token: None,
		request_id: RequestId(1),
		namespace: crate::Path::from_static(""),
		hidden: false,
	};
	let mut run = std::pin::pin!(publisher.run_subscribe_namespace_stream(stream, msg));
	poll_until(&mut run, &log, b"cam", 1).await;
	assert_eq!(occurrences(&log, b"cam"), 1, "the advertisement never went out");

	let done = {
		let log = crate::lite::test_transport::Log::default();
		let mut writer = crate::coding::Writer::new(
			crate::transport::boxed::SendStream::new(crate::lite::test_transport::SinkSend::new(log.clone())),
			VERSION,
		);
		writer.varint(ietf::NamespaceDone::ID).await.unwrap();
		writer
			.encode(&ietf::NamespaceDone {
				suffix: crate::Path::from_static("cam"),
			})
			.await
			.unwrap();
		log.writes.lock().unwrap().clone()
	};

	// A cheaper route from B, the same identity, wins the selection.
	let _from_b = origin.announce("cam", route(8, 0)).unwrap();
	poll_until(&mut run, &log, b"cam", 3).await;

	let bytes = log.writes.lock().unwrap().clone();
	let at = |needle: &[u8]| bytes.windows(needle.len()).position(|window| window == needle);
	let done_at = at(&done).expect("NAMESPACE_DONE before the new publisher");
	assert_eq!(occurrences(&log, &done), 1);
	assert_eq!(occurrences(&log, b"cam"), 3, "NAMESPACE, NAMESPACE_DONE, NAMESPACE");
	// B's path, our hop (1) appended, as the HOP_PATH value: length 2, then 8 and 1.
	let path = at(&[0x02, 0x08, 0x01]).expect("B's path was advertised");
	assert!(done_at < path, "the withdrawal goes first");
	assert_eq!(log.bi_opens(), 1, "all on the one stream");
}

/// The token a request carries for `value`, as the publisher writes it.
fn auth_token(value: &[u8]) -> super::super::token::RequestToken {
	super::super::token::RequestToken(crate::setup::Token {
		kind: crate::setup::Token::OUT_OF_BAND,
		value: value.to_vec(),
	})
}

/// A publisher on `VERSION` whose auth handle carries tokens on requests, advertising
/// `origin` unsolicited, with one script per stream it opens.
fn auth_publisher(
	origin: &crate::origin::Producer,
	auth: &crate::auth::Link,
	scripts: Vec<Vec<u8>>,
	version: Version,
) -> (Publisher, crate::lite::test_transport::Log) {
	let session = crate::lite::test_transport::ScriptedSession::per_stream(scripts);
	let log = session.log.clone();
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		version,
	)
	.with_auth(auth.clone());
	(publisher, log)
}

/// An origin that forwards route updates at once: the hold is not what these check.
fn unheld_origin() -> crate::origin::Producer {
	crate::origin::Config {
		update_hold: Duration::ZERO,
		..crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap())
	}
	.produce()
}

/// Poll the loop until `needle` shows up `count` times, or give up after 100 settles.
async fn poll_until<F: std::future::Future>(
	run: &mut std::pin::Pin<&mut F>,
	log: &crate::lite::test_transport::Log,
	needle: &[u8],
	count: usize,
) {
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(log, needle) >= count {
			return;
		}
		settle().await;
	}
}

/// A route's auth rides its PUBLISH_NAMESPACE as the request's token, and swapping it
/// renews the request in place: REQUEST_UPDATE on the same stream, carrying only the
/// new token.
#[kio::test]
async fn swapping_a_route_auth_is_a_request_update() {
	swaps_a_route_auth(Version::Draft18).await;
}

async fn swaps_a_route_auth(version: Version) {
	let origin = unheld_origin();
	let auth = crate::auth::Link::ietf();
	let first = auth.present(bytes::Bytes::from_static(b"first-secret"), false).unwrap();
	let second = auth
		.present(bytes::Bytes::from_static(b"second-secret"), false)
		.unwrap();
	let cam = origin
		.announce("cam", crate::origin::RouteInfo::new().with_auth(first))
		.unwrap();
	settle().await;

	// From draft 18 the update goes unanswered: an answer scripted ahead of it would
	// arrive while the request is idle.
	let ok = publish_namespace_ok(version).await;
	let script = ok;
	let (publisher, log) = auth_publisher(&origin, &auth, vec![script], version);
	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	poll_until(&mut run, &log, b"cam", 1).await;
	assert_eq!(
		occurrences(&log, b"cam"),
		1,
		"{version}: the advertisement never went out"
	);
	assert_eq!(
		occurrences(&log, b"first-secret"),
		1,
		"{version}: PUBLISH_NAMESPACE carries the auth"
	);

	cam.update(crate::origin::RouteInfo::new().with_auth(second)).unwrap();
	let expected = request_update(
		version,
		&ietf::PublishNamespaceUpdate {
			request_id: RequestId(3),
			hops: None,
			cost: None,
			authorization_token: Some(auth_token(b"second-secret")),
		},
	)
	.await;
	poll_until(&mut run, &log, &expected, 1).await;

	assert_eq!(
		occurrences(&log, &expected),
		1,
		"{version}: REQUEST_UPDATE with the new token"
	);
	// Let its answer land, which leaves the request standing.
	for _ in 0..10 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		settle().await;
	}
	assert_eq!(
		occurrences(&log, b"cam"),
		1,
		"{version}: PUBLISH_NAMESPACE was not repeated"
	);
	assert_eq!(log.bi_opens(), 1, "{version}: the update rode the request's own stream");
}

/// An auth another handle issued is not this session's to present: the route is
/// advertised under the session's scope, and the credential never reaches this peer.
#[kio::test]
async fn a_foreign_route_auth_is_not_carried() {
	const VERSION: Version = Version::Draft18;

	let origin = unheld_origin();
	let other = crate::auth::Link::ietf();
	let foreign = other
		.present(bytes::Bytes::from_static(b"foreign-secret"), false)
		.unwrap();
	let _cam = origin
		.announce("cam", crate::origin::RouteInfo::new().with_auth(foreign))
		.unwrap();
	settle().await;

	let ok = publish_namespace_ok(VERSION).await;
	let (publisher, log) = auth_publisher(&origin, &crate::auth::Link::ietf(), vec![ok], VERSION);
	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	poll_until(&mut run, &log, b"cam", 1).await;

	assert_eq!(occurrences(&log, b"cam"), 1, "the advertisement never went out");
	assert_eq!(
		occurrences(&log, b"foreign-secret"),
		0,
		"sent another handle's credential"
	);
}

/// moq-transport cannot name an auth on a request that had none, so naming one
/// withdraws the request and makes it again with the token.
#[kio::test]
async fn naming_an_auth_restarts_an_unnamed_request() {
	const VERSION: Version = Version::Draft18;

	let origin = unheld_origin();
	let auth = crate::auth::Link::ietf();
	let token = auth.present(bytes::Bytes::from_static(b"late-secret"), false).unwrap();
	let cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	let ok = publish_namespace_ok(VERSION).await;
	let (publisher, log) = auth_publisher(&origin, &auth, vec![ok.clone(), ok], VERSION);
	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	poll_until(&mut run, &log, b"cam", 1).await;
	assert_eq!(occurrences(&log, b"late-secret"), 0, "named before it had an auth");

	cam.update(crate::origin::RouteInfo::new().with_auth(token)).unwrap();
	poll_until(&mut run, &log, b"cam", 2).await;

	assert_eq!(occurrences(&log, b"cam"), 2, "the request was not made again");
	assert_eq!(occurrences(&log, b"late-secret"), 1, "the new request carries the auth");
	assert_eq!(log.bi_opens(), 2, "a fresh stream for the fresh request");
}

/// Renewals wait on their answers side by side: one the peer has not answered holds up
/// neither another namespace's renewal nor a new announcement.
#[kio::test]
async fn renewals_are_in_flight_together() {
	const VERSION: Version = Version::Draft18;

	let origin = unheld_origin();
	let auth = crate::auth::Link::ietf();
	let present = |token: &'static [u8]| auth.present(bytes::Bytes::from_static(token), false).unwrap();
	let a = origin
		.announce("cam-a", crate::origin::RouteInfo::new().with_auth(present(b"a-first")))
		.unwrap();
	let b = origin
		.announce("cam-b", crate::origin::RouteInfo::new().with_auth(present(b"b-first")))
		.unwrap();
	settle().await;

	// Each advertisement is answered and its update never is.
	let ok = publish_namespace_ok(VERSION).await;
	let (publisher, log) = auth_publisher(&origin, &auth, vec![ok.clone(), ok.clone(), ok], VERSION);
	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	poll_until(&mut run, &log, b"cam-b", 1).await;
	assert_eq!(occurrences(&log, b"cam-a"), 1, "cam-a was never advertised");
	assert_eq!(occurrences(&log, b"cam-b"), 1, "cam-b was never advertised");

	a.update(crate::origin::RouteInfo::new().with_auth(present(b"a-second")))
		.unwrap();
	b.update(crate::origin::RouteInfo::new().with_auth(present(b"b-second")))
		.unwrap();
	poll_until(&mut run, &log, b"b-second", 1).await;
	assert_eq!(occurrences(&log, b"a-second"), 1, "cam-a's renewal never went out");
	assert_eq!(
		occurrences(&log, b"b-second"),
		1,
		"cam-b's renewal waited on cam-a's answer"
	);

	let _c = origin.announce("cam-c", crate::origin::RouteInfo::new()).unwrap();
	poll_until(&mut run, &log, b"cam-c", 1).await;
	assert_eq!(
		occurrences(&log, b"cam-c"),
		1,
		"a new announcement waited on the renewals"
	);
}

/// From draft 18 an idle advertisement keeps reading, so a peer that FINs or resets its
/// answer while nothing is pending has the namespace offered again, after a wait that
/// doubles each time so a peer ending every advertisement does not get a request loop.
#[kio::test]
async fn an_idle_advertisement_that_ends_is_offered_again() {
	use crate::transport::memory;
	const VERSION: Version = Version::Draft18;

	for fin in [true, false] {
		let origin = unheld_origin();
		let _cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();
		settle().await;

		let (session, peer) = memory::pair(memory::Config::default());
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			declared(Some(false)),
			VERSION,
		);
		let run = kio::clock::sim::spawn(publisher.run_publish_namespaces());

		let offered = async || {
			let mut stream = kio::clock::timeout(
				Duration::from_secs(10),
				Stream::accept(&mut crate::driver::Transport::new(peer.clone()), VERSION),
			)
			.await
			.expect("no advertisement")
			.unwrap();
			assert_eq!(stream.reader.varint().await.unwrap(), ietf::PublishNamespace::ID);
			let _: ietf::Body = stream.reader.decode().await.unwrap();
			stream
		};
		let mut stream = offered().await;
		for wait in [100, 200, 400, 800].map(Duration::from_millis) {
			let mut ok = bytes::Bytes::from(publish_namespace_ok(VERSION).await);
			stream.writer.write_all(&mut ok).await.unwrap();
			// Paused time advances once every task is idle: the answer was read, and the
			// advertisement is parked on its idle reader.
			kio::clock::sleep(Duration::from_millis(1)).await;
			match fin {
				true => stream.writer.finish().unwrap(),
				false => stream.writer.abort(&Error::Stream(StreamError::Cancel)),
			}
			let ended = kio::clock::Instant::now();
			stream = offered().await;
			assert!(
				ended.elapsed() >= wait,
				"fin={fin}: re-offered after {:?}",
				ended.elapsed()
			);
		}
		assert!(!run.is_finished(), "fin={fin}: the loop ended");
	}
}

/// A peer that resets or ends one namespace's PUBLISH_NAMESPACE before answering it ends
/// only that advertisement: the next namespace is still answered and withdrawn as usual,
/// and the failed one is offered again after a backoff rather than in a loop.
#[kio::test]
async fn a_failed_advertisement_ends_only_its_namespace() {
	for version in [Version::Draft18] {
		for fin in [true, false] {
			fails_one_advertisement(version, fin).await;
		}
	}
}

async fn fails_one_advertisement(version: Version, fin: bool) {
	use crate::transport::memory;

	let origin = unheld_origin();
	let mut cams: HashMap<&str, _> = ["a-cam", "b-cam"]
		.into_iter()
		.map(|name| (name, origin.announce(name, crate::origin::RouteInfo::new()).unwrap()))
		.collect();
	settle().await;

	let (session, peer) = memory::pair(memory::Config::default());
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		version,
	);
	let run = kio::clock::sim::spawn(publisher.run_publish_namespaces());

	// The next advertisement, with the namespace it names.
	let offered = async || {
		let mut stream = kio::clock::timeout(
			Duration::from_secs(10),
			Stream::accept(&mut crate::driver::Transport::new(peer.clone()), version),
		)
		.await
		.expect("no advertisement")
		.unwrap();
		assert_eq!(stream.reader.varint().await.unwrap(), ietf::PublishNamespace::ID);
		let body: ietf::Body = stream.reader.decode().await.unwrap();
		let name = match body.0.windows(5).any(|window| window == b"a-cam") {
			true => "a-cam",
			false => "b-cam",
		};
		(stream, name)
	};

	let (mut failed, first) = offered().await;
	match fin {
		true => failed.writer.finish().unwrap(),
		false => failed.writer.abort(&Error::Stream(StreamError::Cancel)),
	}
	let ended = kio::clock::Instant::now();

	let (mut held, second) = offered().await;
	assert_ne!(
		first, second,
		"{version} fin={fin}: the other namespace was never offered"
	);
	let mut ok = bytes::Bytes::from(publish_namespace_ok(version).await);
	held.writer.write_all(&mut ok).await.unwrap();

	let (mut again, name) = offered().await;
	assert_eq!(
		name, first,
		"{version} fin={fin}: the failed namespace was not offered again"
	);
	assert!(
		ended.elapsed() >= RETRY_BASE,
		"{version} fin={fin}: re-offered after {:?}",
		ended.elapsed()
	);
	// Answered, so the loop moves on now rather than withdrawing it at its deadline.
	let mut ok = bytes::Bytes::from(publish_namespace_ok(version).await);
	again.writer.write_all(&mut ok).await.unwrap();

	cams.remove(second);
	assert!(
		held.reader.varint().await.is_err(),
		"{version} fin={fin}: not withdrawn"
	);
	assert!(!run.is_finished(), "{version} fin={fin}: the loop ended");
}

/// A PUBLISH_NAMESPACE whose header fails to send backs off that namespace rather than
/// closing the session.
#[kio::test]
async fn a_failed_header_backs_off_the_namespace() {
	use crate::transport::memory;

	for version in [Version::Draft18] {
		let origin = unheld_origin();
		// A token too big for the header's u16 length, so the header fails after its stream
		// opened and its request ID was spent. A message goes out whole, so this is the one
		// failure a fresh in-memory stream can be made to show.
		let auth = crate::auth::Link::ietf();
		let token = auth.present(bytes::Bytes::from(vec![0; 70_000]), false).unwrap();
		let _cam = origin
			.announce("cam", crate::origin::RouteInfo::new().with_auth(token))
			.unwrap();
		settle().await;

		let (session, peer) = memory::pair(memory::Config::default());
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			declared(Some(false)),
			version,
		)
		.with_auth(auth.clone());
		let run = kio::clock::sim::spawn(publisher.run_publish_namespaces());

		kio::clock::timeout(
			Duration::from_secs(10),
			Stream::accept(&mut crate::driver::Transport::new(peer.clone()), version),
		)
		.await
		.expect("no advertisement")
		.unwrap();

		// Offered again after the backoff, on a session that stays open.
		kio::clock::timeout(
			Duration::from_secs(10),
			Stream::accept(&mut crate::driver::Transport::new(peer.clone()), version),
		)
		.await
		.unwrap_or_else(|_| panic!("{version}: not offered again"))
		.unwrap();
		assert!(!run.is_finished(), "{version}: the loop ended");
	}
}

/// A peer that resets a request's stream while its renewal is in flight ends only that
/// request: the loop keeps running and advertises the namespace afresh.
#[kio::test]
async fn a_reset_renewal_ends_only_its_request() {
	const VERSION: Version = Version::Draft18;

	let origin = unheld_origin();
	let auth = crate::auth::Link::ietf();
	let present = |token: &'static [u8]| auth.present(bytes::Bytes::from_static(token), false).unwrap();
	let cam = origin
		.announce("cam", crate::origin::RouteInfo::new().with_auth(present(b"first")))
		.unwrap();
	settle().await;

	let ok = publish_namespace_ok(VERSION).await;
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![ok.clone(), ok]);
	let log = session.log.clone();
	let peer = session.clone();
	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		VERSION,
	)
	.with_auth(auth.clone());
	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	poll_until(&mut run, &log, b"first", 1).await;
	// The idle request has read its OK and parked, so the reset waits for the renewal
	// to wake it.
	peer.close(crate::lite::test_transport::Close::Reset);
	cam.update(crate::origin::RouteInfo::new().with_auth(present(b"second")))
		.unwrap();
	poll_until(&mut run, &log, b"second", 1).await;
	assert!(futures::poll!(run.as_mut()).is_pending());
	assert_eq!(log.resets().len(), 1, "the reset request was not withdrawn");

	// The advertisement comes back on the retry, jittered up to RETRY_BASE, which
	// outlasts poll_until.
	kio::clock::sleep(RETRY_BASE).await;
	poll_until(&mut run, &log, b"second", 2).await;
	assert_eq!(
		occurrences(&log, b"second"),
		2,
		"the renewal and the advertisement made again after the reset"
	);
	assert_eq!(log.bi_opens(), 2, "the reset request was replaced");
}

/// An update the peer never answers drops its request once the timeout passes, and
/// the retry advertises the namespace afresh under the current auth.
#[kio::test]
async fn an_unanswered_renewal_advertises_again() {
	advertises_again_unanswered(Version::Draft18).await;
}

async fn advertises_again_unanswered(version: Version) {
	let origin = unheld_origin();
	let auth = crate::auth::Link::ietf();
	let present = |token: &'static [u8]| auth.present(bytes::Bytes::from_static(token), false).unwrap();
	let cam = origin
		.announce("cam", crate::origin::RouteInfo::new().with_auth(present(b"first")))
		.unwrap();
	settle().await;

	let ok = publish_namespace_ok(version).await;
	let (publisher, log) = auth_publisher(&origin, &auth, vec![ok.clone(), ok], version);
	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	poll_until(&mut run, &log, b"first", 1).await;
	cam.update(crate::origin::RouteInfo::new().with_auth(present(b"second")))
		.unwrap();
	poll_until(&mut run, &log, b"second", 1).await;
	assert_eq!(occurrences(&log, b"second"), 1, "the renewal never went out");

	for _ in 0..20 {
		if occurrences(&log, b"second") >= 2 {
			break;
		}
		assert!(futures::poll!(run.as_mut()).is_pending());
		kio::clock::sleep(Duration::from_secs(1)).await;
	}
	assert_eq!(
		occurrences(&log, b"second"),
		2,
		"{version}: the unanswered renewal was never retried"
	);
}

/// moq-transport has no restart: another source winning a namespace under another identity
/// withdraws it and advertises it afresh, so the peer resubscribes.
#[kio::test]
async fn a_restart_re_advertises_the_namespace() {
	const VERSION: Version = Version::Draft18;

	// Forward the restart at once: the hold is not what this checks.
	let origin = crate::origin::Config {
		update_hold: Duration::ZERO,
		..crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap())
	}
	.produce();
	let _old = origin
		.announce("cam", crate::origin::RouteInfo::new().with_cost(4))
		.unwrap();
	settle().await;

	let ok = publish_namespace_ok(VERSION).await;
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![ok.clone(), ok]);
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		clustered(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"cam") >= 1 {
			break;
		}
		settle().await;
	}
	assert_eq!(occurrences(&log, b"cam"), 1, "the advertisement never went out");

	let _new = origin
		.announce("cam", crate::origin::RouteInfo::new().with_cost(0))
		.unwrap();
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"cam") >= 2 {
			break;
		}
		settle().await;
	}

	assert_eq!(occurrences(&log, b"cam"), 2, "advertised afresh");
	assert_eq!(log.bi_opens(), 2, "on a fresh request stream");
}

/// A peer that refuses an update closes the stream, which withdraws the
/// advertisement. The namespace is then not held at all, so it comes back as a fresh
/// PUBLISH_NAMESPACE once the refusal's wait is out, not as another update on a
/// stream the peer already ended.
#[kio::test]
async fn a_refused_update_is_re_advertised_fresh() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let identity = crate::Identity::random();
	let _cold = origin
		.announce(
			"cam",
			crate::origin::RouteInfo::new()
				.with_identity(identity.clone(), 0)
				.with_cost(4),
		)
		.unwrap();
	settle().await;

	// Stream 1 accepts the advertisement and refuses its update, with a wait shorter
	// than the retry sweep. The streams share one script, so the refusal is queued once
	// the idle request has read its OK.
	let ok = publish_namespace_ok(VERSION).await;
	let refusal = publish_namespace_error(VERSION, 50).await;
	let session = crate::lite::test_transport::ScriptedSession::new(ok);
	let log = session.log.clone();
	let peer = session.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		clustered(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"cam") >= 1 {
			break;
		}
		settle().await;
	}
	assert_eq!(occurrences(&log, b"cam"), 1, "the advertisement never went out");

	peer.push(&refusal);
	let _warm = origin
		.announce(
			"cam",
			crate::origin::RouteInfo::new().with_identity(identity, 0).with_cost(0),
		)
		.unwrap();

	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"cam") >= 2 {
			break;
		}
		tick().await;
	}

	assert_eq!(occurrences(&log, b"cam"), 2, "re-advertised after the refusal");
	assert_eq!(log.bi_opens(), 2, "on a fresh request stream");
	let update = request_update(
		VERSION,
		&ietf::PublishNamespaceUpdate {
			request_id: RequestId(3),
			hops: None,
			cost: Some(0),
			authorization_token: None,
		},
	)
	.await;
	assert_eq!(occurrences(&log, &update), 1, "only the one update was attempted");
}

/// A peer that never answers one advertisement must not hold the next namespace back.
#[kio::test]
async fn a_silent_answer_still_lets_the_next_namespace_be_advertised() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _first = origin.announce("first-cam", crate::origin::RouteInfo::new()).unwrap();
	let _second = origin.announce("second-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	// Every stream opens and then goes silent: an exhausted script parks rather than
	// reporting EOF, which is the peer that takes the request and answers nothing.
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new(), Vec::new()]);
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());
	assert!(futures::poll!(run.as_mut()).is_pending());

	// Both leave before an answer deadline, without advancing simulated time.
	assert!(
		occurrences(&log, b"first-cam") > 0,
		"the first advertisement never went out"
	);
	assert!(
		occurrences(&log, b"second-cam") > 0,
		"the silent answer wedged the loop: the second namespace never went out"
	);
}

/// Local withdrawal, refusal, and peer stream ends release an advertisement even when
/// send credit holds back its first message or an update, including a partial message.
#[kio::test]
async fn stalled_advertisements_observe_local_and_peer_ends() {
	use crate::lite::test_transport::{Close, Log, ScriptedSession, Sent, SinkSend};

	#[derive(Clone, Copy, Debug)]
	enum Stage {
		FirstWrite,
		FirstAnswer,
		UpdateWrite,
	}
	#[derive(Clone, Copy, Debug)]
	enum End {
		Local,
		Fin,
		Reset,
		Refused,
	}

	for version in [Version::Draft18, Version::Draft22, Version::Draft23] {
		for stage in [Stage::FirstWrite, Stage::FirstAnswer, Stage::UpdateWrite] {
			for partial in [0, 1] {
				if matches!(stage, Stage::FirstAnswer) && partial == 1 {
					continue;
				}
				for end in [End::Local, End::Fin, End::Reset, End::Refused] {
					let origin = unheld_origin();
					let auth = crate::auth::Link::ietf();
					let first = auth.present(bytes::Bytes::from_static(b"first"), false).unwrap();
					let mut first_grant = first.grant();
					let cam = origin
						.announce("cam", crate::origin::RouteInfo::new().with_auth(first))
						.unwrap();
					settle().await;

					let encoded = Log::default();
					let mut writer = Writer::new(SinkSend::new(encoded.clone()), version);
					writer
						.encode_message(&ietf::PublishNamespace {
							request_id: RequestId(1),
							track_namespace: crate::Path::from_static("cam"),
							params: Default::default(),
							authorization_token: Some(auth_token(b"first")),
						})
						.await
						.unwrap();
					let initial = encoded.writes.lock().unwrap().len();
					let window = match stage {
						Stage::FirstWrite => partial,
						_ => initial + partial,
					};
					let answer = match stage {
						Stage::UpdateWrite => publish_namespace_ok(version).await,
						_ => Vec::new(),
					};
					let session = ScriptedSession::new(answer).with_send_window(window).with_read_wakes();
					let log = session.log.clone();
					let peer = session.clone();
					let publisher = Publisher::new(
						crate::clock::sim(),
						crate::driver::Transport::new(session),
						origin.consume(),
						Control::new(false),
						crate::NodeId::TEST_PEER,
						declared(Some(false)),
						version,
					)
					.with_auth(auth.clone());
					let mut run = std::pin::pin!(publisher.run_publish_namespaces());
					assert!(futures::poll!(run.as_mut()).is_pending());
					if matches!(stage, Stage::UpdateWrite) {
						let second = auth.present(bytes::Bytes::from_static(b"second"), false).unwrap();
						cam.update(crate::origin::RouteInfo::new().with_auth(second)).unwrap();
						settle().await;
						assert!(futures::poll!(run.as_mut()).is_pending());
						assert!(
							first_grant.poll_changed(&kio::Waiter::noop()).is_pending(),
							"{version}: dropped the credential before its replacement flushed"
						);
					}
					assert_eq!(
						log.writes.lock().unwrap().len(),
						window,
						"{version}, {stage:?}, {end:?}"
					);
					if !matches!(stage, Stage::FirstAnswer) {
						// Backpressure alone is not an unanswered request, however long it lasts.
						kio::clock::sim::advance(ADVERTISE_TIMEOUT * 2).await;
						assert!(futures::poll!(run.as_mut()).is_pending());
						assert!(log.resets().is_empty());
					}
					match end {
						End::Local => drop(cam),
						End::Fin => peer.close(Close::Fin),
						End::Reset => peer.close(Close::Reset),
						End::Refused => peer.push(&publish_namespace_error(version, 0).await),
					}
					settle().await;
					assert!(futures::poll!(run.as_mut()).is_pending());
					assert_eq!(
						log.resets(),
						vec![super::super::error::CANCELLED],
						"{version}, {stage:?}, {end:?}, partial={partial}"
					);
					assert_eq!(log.stops(), vec![super::super::error::CANCELLED]);
					if matches!(end, End::Local) || matches!(stage, Stage::UpdateWrite) {
						assert!(matches!(
							first_grant.poll_changed(&kio::Waiter::noop()),
							Poll::Ready(Err(Error::Stream(StreamError::Cancel)))
						));
					}
					assert!(!log.trail().iter().any(|(_, sent)| matches!(sent, Sent::Finish)));
				}
			}
		}
	}
}

/// An advertisement the peer never answers is given up at its deadline: its own stream's
/// reset ends it.
#[kio::test]
async fn an_unanswered_advertisement_is_withdrawn() {
	for version in [Version::Draft18] {
		let origin = unheld_origin();
		let _cam = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();
		settle().await;

		// The peer takes the request and answers nothing.
		let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new()]);
		let log = session.log.clone();
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			Control::new(false),
			crate::NodeId::TEST_PEER,
			declared(Some(false)),
			version,
		);
		let mut run = std::pin::pin!(publisher.run_publish_namespaces());
		poll_until(&mut run, &log, b"cam", 1).await;

		let withdrawn = || !log.resets().is_empty();
		kio::clock::sleep(ADVERTISE_TIMEOUT - Duration::from_millis(10)).await;
		assert!(futures::poll!(run.as_mut()).is_pending());
		assert!(!withdrawn(), "{version}: withdrawn before its deadline");

		kio::clock::sleep(Duration::from_millis(20)).await;
		assert!(futures::poll!(run.as_mut()).is_pending());
		assert!(
			withdrawn(),
			"{version}: the unanswered advertisement was never withdrawn"
		);
		assert_eq!(log.stops(), vec![super::super::error::CANCELLED], "{version}");
	}
}

/// An advertisement waiting for credit spends no request ID and comes back once credit
/// returns, whether it was still waiting or had given up for the retry timer; without
/// that the namespace stays undiscoverable for the life of the session.
#[kio::test]
async fn an_advertisement_without_credit_is_retried_and_spends_no_id() {
	for version in [Version::Draft18] {
		let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let _cam = origin.announce("lonely-cam", crate::origin::RouteInfo::new()).unwrap();
		settle().await;
		let session =
			crate::lite::test_transport::ScriptedSession::new(publish_namespace_ok(version).await).without_credit();
		let log = session.log.clone();
		let control = Control::new(false);
		let publisher = Publisher::new(
			crate::clock::sim(),
			crate::driver::Transport::new(session.clone()),
			origin.consume(),
			control.clone(),
			crate::NodeId::TEST_PEER,
			declared(Some(false)),
			version,
		);
		let mut run = std::pin::pin!(publisher.run_publish_namespaces());
		assert!(futures::poll!(run.as_mut()).is_pending());
		assert_eq!(log.bi_opens(), 0, "{version}: waits without opening a stream");

		// Credit returns. Nothing else changes: no publish, no unannounce, no route move.
		session.grant_credit();
		for _ in 0..100 {
			assert!(futures::poll!(run.as_mut()).is_pending());
			if occurrences(&log, b"lonely-cam") > 0 {
				break;
			}
			tick().await;
		}
		assert_eq!(
			occurrences(&log, b"lonely-cam"),
			1,
			"{version}: never came back on its own"
		);
		assert!(log.closes().is_empty());
		assert_eq!(
			control.next_request_id(),
			RequestId(3),
			"{version}: only the admitted attempt spends an ID"
		);
	}
}

/// Send capacity returning raises no signal of its own: no announce, no route change, nothing
/// the loop is watching. Only a retry brings the namespace back, and without one it
/// stays undiscoverable for the life of the session.
#[kio::test]
async fn an_advertisement_waiting_for_send_capacity_is_retried_on_its_own() {
	const VERSION: Version = Version::Draft18;

	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let _cam = origin.announce("lonely-cam", crate::origin::RouteInfo::new()).unwrap();
	settle().await;

	// No send capacity from the start: an admitted header cannot finish.
	let gate = kio::Producer::new(false);
	let ok = publish_namespace_ok(VERSION).await;
	let session = crate::lite::test_transport::ScriptedSession::gated_open(vec![ok], gate.consume());
	let log = session.log.clone();

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		declared(Some(false)),
		VERSION,
	);

	let mut run = std::pin::pin!(publisher.run_publish_namespaces());

	// Well past the point where the open gives up.
	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		tick().await;
	}
	assert_eq!(occurrences(&log, b"lonely-cam"), 0, "advertised without a stream");

	// Send capacity returns. Nothing else changes: no publish, no unannounce, no route move.
	set_gate(&gate, true);

	for _ in 0..100 {
		assert!(futures::poll!(run.as_mut()).is_pending());
		if occurrences(&log, b"lonely-cam") > 0 {
			break;
		}
		tick().await;
	}
	assert_eq!(occurrences(&log, b"lonely-cam"), 1, "never came back on its own");
}

/// Advance far enough that a parked open gives up and its retry comes due, without
/// making the test wait: time is paused, so this only moves the clock the loop reads.
async fn tick() {
	kio::clock::sim::advance(Duration::from_millis(200)).await;
}

fn set_gate(gate: &kio::Producer<bool>, open: bool) {
	let Ok(mut gate) = gate.write() else {
		panic!("gate closed")
	};
	*gate = open;
}

/// A publisher talking to a scripted peer that never answers, over one bidi stream.
struct Harness {
	publisher: Publisher,
	session: crate::lite::test_transport::ScriptedSession,
	log: crate::lite::test_transport::Log,
	/// Keeps the origin alive; the publisher only holds a consumer.
	_origin: origin::Producer,
}

fn harness(version: Version) -> Harness {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let session = crate::lite::test_transport::ScriptedSession::per_stream(vec![Vec::new()]);
	let log = session.log.clone();

	// Serving a request blocks on the peer's SETUP, which no scripted peer sends here.
	let peer_setup = peer::PeerSetup::default();
	peer_setup.set(peer::Peer::default());

	let publisher = Publisher::new(
		crate::clock::sim(),
		crate::driver::Transport::new(session.clone()),
		origin.consume(),
		Control::new(false),
		crate::NodeId::TEST_PEER,
		peer_setup,
		version,
	);

	Harness {
		publisher,
		session,
		log,
		_origin: origin,
	}
}

/// Subscribe to a path nothing publishes, returning what the peer would read off the
/// request stream plus the reset codes the stream recorded.
async fn subscribe_missing(version: Version) -> (Vec<u8>, Vec<u32>) {
	let h = harness(version);

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	h.publisher
		.clone()
		.run_subscribe_stream(
			stream,
			ietf::Subscribe {
				new_group: None,
				request_id: RequestId(1),
				track_namespace: crate::Path::from_static("nothing/here"),
				track_name: "video".into(),
				subscriber_priority: 128,
				group_order: GroupOrder::Descending,
				filter: Filter::NextObject,
				fill: None,
				properties_wanted: true,
				forward: true,
				rendezvous: false,
				range_filters: false,
				authorization_token: None,
			},
		)
		.await
		.unwrap();

	let writes = h.log.writes.lock().unwrap().clone();
	(writes, h.log.resets())
}

/// Send a FETCH we refuse, returning the same pair.
async fn fetch_refused(version: Version, fetch_type: FetchType<'static>) -> (Vec<u8>, Vec<u32>) {
	let h = harness(version);

	let stream = Stream::open(&crate::driver::Transport::new(h.session.clone()), version)
		.await
		.unwrap();
	h.publisher
		.clone()
		.run_fetch_stream(
			stream,
			ietf::Fetch {
				authorization_token: None,
				request_id: RequestId(1),
				subscriber_priority: 128,
				group_order: GroupOrder::Descending,
				fetch_type,
				range_filters: false,
				fill_timeout: false,
				properties_wanted: true,
			},
		)
		.await
		.unwrap();

	let writes = h.log.writes.lock().unwrap().clone();
	(writes, h.log.resets())
}

/// A SUBSCRIBE for a path with no publisher is refused with REQUEST_ERROR, and the refusal
/// has to survive the trip. `Writer` resets the stream on drop, and a reset that races the
/// write discards the bytes the peer has not read yet, which leaves the subscriber waiting
/// on a request we already refused. Finishing first makes the drop-time reset a no-op.
#[kio::test]
async fn missing_broadcast_is_refused_without_resetting_the_stream() {
	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		let (writes, resets) = subscribe_missing(version).await;

		assert!(!writes.is_empty(), "{version}: nothing was sent");
		assert_eq!(
			writes[0],
			ietf::RequestError::ID as u8,
			"{version}: not a REQUEST_ERROR"
		);
		assert!(resets.is_empty(), "{version}: stream reset, discarding the error");
	}
}

/// Every FETCH we refuse goes out through its own error encoder, so it needs the same
/// finish: a reset there loses the rejection the same way.
#[kio::test]
async fn a_refused_fetch_does_not_reset_the_stream() {
	let refused = || {
		[
			(
				"standalone",
				FetchType::Standalone {
					namespace: crate::Path::from_static("nothing/here"),
					track: "video".into(),
					start: Location { group: 0, object: 0 },
					end: Location { group: 1, object: 0 },
				},
			),
			(
				"empty range",
				FetchType::Standalone {
					namespace: crate::Path::from_static("nothing/here"),
					track: "video".into(),
					start: Location { group: 2, object: 0 },
					end: Location { group: 1, object: 0 },
				},
			),
		]
	};

	for version in [Version::Draft18, Version::Draft20, Version::Draft22, Version::Draft23] {
		for (label, fetch_type) in refused() {
			let (writes, resets) = fetch_refused(version, fetch_type).await;

			assert!(!writes.is_empty(), "{version} {label}: nothing was sent");
			assert_eq!(
				writes[0],
				ietf::RequestError::ID as u8,
				"{version} {label}: not a REQUEST_ERROR"
			);
			assert!(
				resets.is_empty(),
				"{version} {label}: stream reset, discarding the error"
			);
		}
	}
}

#[test]
fn fetch_payload_coalesces_its_length_and_flushes_empty_objects() {
	use crate::lite::test_transport::{Log, SinkSend};
	for data in [&b""[..], &b"abc"[..]] {
		let log = Log::default();
		let send = crate::transport::boxed::SendStream::new(SinkSend::new(log.clone()));
		let mut writer = Writer::new(Ranked::new(send, None), Version::Draft22);
		writer.buffer_raw(&[42]);
		let mut object = FetchPayloadWrite::new(bytes::Bytes::from_static(data).into());
		assert!(matches!(
			object.poll(&kio::Waiter::noop(), &mut writer),
			Poll::Ready(Ok(()))
		));
		assert!(writer.is_flushed());
		assert_eq!(writer.written(), 2 + data.len() as u64);
		assert_eq!(
			*log.writes.lock().unwrap(),
			[&[42, data.len() as u8][..], data].concat()
		);
		if !data.is_empty() {
			assert_eq!(log.offers.lock().unwrap()[0], (5, false));
		}
	}
}

/// A request waiting on its stream is on each wait list at most once, however often it wakes.
#[kio::test]
async fn a_waiting_namespace_request_registers_once() {
	let version = Version::Draft22;
	let session = crate::lite::test_transport::ScriptedSession::new(Vec::new()).with_read_wakes();
	let transport = crate::driver::Transport::new(session.clone());
	let woken = Arc::new(Woken::default());
	let suffix = crate::Path::from_static("cam");
	let mut requests = HashMap::from([(
		suffix.clone(),
		NamespaceRequest {
			path: suffix.clone(),
			stream: Stream::open(&transport, version).await.unwrap(),
			messages: super::super::request_stream::Messages::new(transport.clone()),
			answer: None,
			auth: None,
			accepted: false,
			queued: false,
			pending: Some(NamespacePending::Writing { _auth: None }),
			waker: woken.waker(suffix.clone()),
			park: kio::Park::default(),
		},
	)]);
	let mut inflight = VecDeque::new();
	let now = crate::clock::Instant::now();
	let waiter = kio::Waiter::noop();
	let mut poll = || Publisher::poll_answer(&mut requests, &mut inflight, &woken, now, &waiter).is_pending();

	woken.suffixes.lock().unwrap().push(suffix);
	assert!(poll());
	let message = [&[ietf::RequestOk::ID as u8, 0, 100][..], &[0; 29]].concat();
	for (wake, byte) in message.into_iter().enumerate() {
		session.push(&[byte]);
		assert_eq!(woken.suffixes.lock().unwrap().len(), 1, "wake {wake}");
		assert!(poll());
	}
}
