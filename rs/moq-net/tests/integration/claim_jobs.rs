#![cfg(feature = "async")]

//! A worker claiming a prefix answers each request by publishing the exact path, a job with
//! an identity of its own. The claim keeps its identity whatever its jobs do, so a job's end
//! moves nothing but its own path, and a restarted job is another stream. A reader that
//! resolved the path through the claim meets the job's identity once its route arrives: on
//! every wire its first subscription through the claim is reset rather than spliced onto
//! another stream, and the next one reads the job.

use crate::support;
use support::AppendNext;

use std::{cell::RefCell, rc::Rc, time::Duration};

use moq_net::{Error, Identity, Version, origin, track};
use support::harness::{MockConnectOptions, MockPair, connect_mock};

const TEST_TIMEOUT: Duration = Duration::from_secs(600);

fn produce_origin(hop: u64) -> origin::Producer {
	let mut config = origin::Config::new(std::num::NonZeroU64::new(hop).unwrap());
	config.proxy = true;
	let (producer, driver) = origin::Producer::new(config);
	support::harness::spawn(driver);
	producer
}

fn lite07() -> Version {
	"moq-lite-07".parse().unwrap()
}

fn lite06() -> Version {
	"moq-lite-06".parse().unwrap()
}

/// Have `to` pull everything `from` publishes, over a link priced at `cost`.
async fn link(version: Version, from: &origin::Producer, to: &origin::Producer, cost: u64) -> MockPair {
	let mut options = MockConnectOptions::new(version);
	options.server_publish = Some(from.consume());
	options.client_subscribe = Some(to.clone());
	options.cost = Some(cost);
	connect_mock(options).await
}

/// Let every task settle. Time is paused, so this returns once the runtime is idle.
pub(super) async fn settle() {
	kio::clock::sleep(Duration::from_millis(500)).await;
}

/// A worker claiming `claim`, answering each request with an output whose `video` track
/// carries the worker's name and how many outputs it made before.
pub(super) struct Worker {
	pub(super) claim: Rc<origin::Claim>,
	outputs: Rc<RefCell<Vec<(origin::Route, track::Producer)>>>,
	pub(super) origin: origin::Producer,
}

impl Worker {
	pub(super) fn new(hop: u64, claim: &str, name: &'static str) -> Self {
		let origin = produce_origin(hop);
		let claim = Rc::new(origin.claim(claim, origin::RouteOptions::default()).unwrap());
		let outputs = Rc::new(RefCell::new(Vec::new()));
		let (handler, served) = (claim.clone(), outputs.clone());
		drop(kio::clock::sim::spawn(async move {
			while let Some(request) = handler.requested().await {
				let prepared = request.route(origin::RouteOptions::hidden()).unwrap();
				let track = prepared
					.broadcast()
					.create_track(
						"video",
						track::Info::default().with_timescale(moq_net::Timescale::MILLI),
					)
					.unwrap();
				let tag = format!("{name}{}", served.borrow().len());
				let group = track.append_next(tag.into_bytes()).unwrap();
				group.finish().unwrap();
				prepared.announce().unwrap();
				served.borrow_mut().push((prepared, track));
			}
		}));
		Self { claim, outputs, origin }
	}

	/// The identity of the latest output, a stream of its own.
	pub(super) fn job(&self) -> Identity {
		self.outputs.borrow().last().expect("an output").0.identity()
	}

	/// How many outputs the worker was asked for.
	pub(super) fn served(&self) -> usize {
		self.outputs.borrow().len()
	}

	/// End the latest output, as a worker does when the job stops.
	fn stop(&self) {
		let (output, _) = self.outputs.borrow_mut().pop().expect("an output");
		output.broadcast().close();
	}
}

/// Every announce event already delivered, as `(kind, prefix, identity)`.
pub(super) async fn drain(announced: &mut origin::Routes) -> Vec<(&'static str, String, Identity)> {
	let mut events = Vec::new();
	while let Ok(event) = kio::clock::timeout(Duration::from_secs(1), announced.next()).await {
		let (kind, announce) = match event.expect("announce ended") {
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				announce: a,
				..
			} => ("start", a),
			origin::RouteEvent {
				kind: origin::RouteKind::Update,
				announce: a,
				..
			} => ("update", a),
			origin::RouteEvent {
				kind: origin::RouteKind::Restart,
				announce: a,
				..
			} => ("restart", a),
			origin::RouteEvent {
				kind: origin::RouteKind::End,
				announce: a,
				..
			} => ("end", a),
			origin::RouteEvent {
				kind: origin::RouteKind::Offline,
				announce: a,
				..
			} => ("offline", a),
			other => panic!("unexpected route event {other:?}"),
		};
		events.push((kind, announce.prefix.to_string(), announce.route.identity().clone()));
	}
	events
}

/// The events without their identities.
pub(super) fn kinds(events: &[(&'static str, String, Identity)]) -> Vec<(&'static str, String)> {
	events.iter().map(|(kind, prefix, _)| (*kind, prefix.clone())).collect()
}

/// The first frame of `video` at `path` through `origin` on the first subscription, or
/// `None` when that subscription was reset before a group arrived.
async fn first(origin: &origin::Producer, path: &str) -> Option<String> {
	let broadcast = origin.consume().request(path, None).await.unwrap();
	let mut subscription = broadcast.track("video").unwrap().subscribe(None).await.ok()?;
	let mut group = kio::clock::timeout(Duration::from_secs(10), subscription.recv_group())
		.await
		.expect("subscription hung")
		.ok()??;
	let frame = group.read_frame().await.unwrap().expect("a frame");
	Some(String::from_utf8(frame.payload.to_vec()).unwrap())
}

/// The first frame at `path` through `origin`. Unless the first subscription through the
/// claim `continues`, it resets, and the next one reads.
pub(super) async fn watch(continues: bool, origin: &origin::Producer, path: &str) -> String {
	if !continues {
		assert_eq!(first(origin, path).await, None, "the first subscription continued");
		settle().await;
	}
	first(origin, path).await.expect("the subscription was reset")
}

/// `W -> R -> E`: the edge's first subscription through `W`'s claim is reset once the job's
/// own route reaches it, on every wire, and the next one reads the job: lite-07 carries the
/// job's identity, which differs from the claim's, and an older wire mints one per
/// announcement. At the claim's own path the job's route replaces the claim's stream there.
async fn chain(version: Version, claim: &str) {
	let worker = Worker::new(1, claim, "w");
	let relay = produce_origin(2);
	let edge = produce_origin(3);
	let _upstream = link(version, &worker.origin, &relay, 1).await;
	let _downstream = link(version, &relay, &edge, 1).await;
	settle().await;

	let mut at_relay = relay.consume().routes();
	let mut at_edge = edge.consume().routes();
	let claimed = [("start", claim.to_string())];
	assert_eq!(kinds(&drain(&mut at_relay).await), claimed, "{version}");
	assert_eq!(kinds(&drain(&mut at_edge).await), claimed, "{version}");
	let routing = worker.claim.identity();

	assert_eq!(watch(false, &edge, "pool/p").await, "w0", "{version}");
	assert_eq!(worker.served(), 1, "{version}");
	assert_eq!(worker.claim.identity(), routing, "{version}: the job moved the claim");

	let job = worker.outputs.borrow()[0].0.identity();
	assert_ne!(job, routing, "{version}: the job took the claim's identity");
	// An older wire carries the replacement at the claim's own path as an end and a start.
	let answered = match (claim == "pool/p", version == lite07()) {
		(false, _) => vec![("start", "pool/p".to_string())],
		(true, true) => vec![("restart", "pool/p".to_string())],
		(true, false) => vec![("end", "pool/p".to_string()), ("start", "pool/p".to_string())],
	};
	for (at, events) in [
		("relay", drain(&mut at_relay).await),
		("edge", drain(&mut at_edge).await),
	] {
		assert_eq!(kinds(&events), answered, "{version}: at the {at}");
		if version == lite07() {
			assert_eq!(events[0].2, job, "{version}: at the {at}");
		}
	}

	// A late snapshot starts what stands.
	let mut late = edge.consume().routes();
	let mut snapshot = vec![("start", "pool/p".to_string())];
	if claim != "pool/p" {
		snapshot.insert(0, ("start", claim.to_string()));
	}
	assert_eq!(kinds(&drain(&mut late).await), snapshot, "{version}: a late snapshot");
}

macro_rules! chain_tests {
	($($name:ident: $version:expr, $claim:literal,)*) => {
		$(
			#[kio::test]
			async fn $name() {
				kio::clock::timeout(TEST_TIMEOUT, chain($version, $claim))
					.await
					.expect("timed out");
			}
		)*
	};
}

chain_tests! {
	beneath_the_claim_lite06: lite06(), "pool",
	beneath_the_claim_lite07: lite07(), "pool",
	at_the_claim_lite06: lite06(), "pool/p",
	at_the_claim_lite07: lite07(), "pool/p",
}

/// A job that stops ends only its own stream, end to end: the claim keeps its identity and
/// announces nothing, the next request for the path wakes the worker for another stream, and
/// a request pinned to the ended job's identity is refused without waking it.
#[kio::test]
async fn a_restarted_job_is_another_stream() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let worker = Worker::new(1, "pool", "w");
		let relay = produce_origin(2);
		let edge = produce_origin(3);
		let _upstream = link(lite07(), &worker.origin, &relay, 1).await;
		let _downstream = link(lite07(), &relay, &edge, 1).await;
		settle().await;

		let mut at_edge = edge.consume().routes();
		drain(&mut at_edge).await;
		let routing = worker.claim.identity();
		assert_eq!(watch(false, &edge, "pool/p").await, "w0");
		let spent = worker.outputs.borrow()[0].0.identity();
		drain(&mut at_edge).await;

		worker.stop();
		settle().await;
		assert_eq!(worker.claim.identity(), routing, "the job's end moved the claim");
		assert_eq!(
			drain(&mut at_edge).await,
			[("end", "pool/p".to_string(), spent.clone())],
			"only the job's path ends"
		);

		let pinned = edge.consume().request("pool/p", spent.clone()).await.err();
		assert!(
			matches!(pinned, Some(Error::Stream(moq_net::StreamError::Unroutable))),
			"{pinned:?}"
		);
		assert_eq!(worker.served(), 0, "a pinned request woke the worker");

		assert_eq!(watch(false, &edge, "pool/p").await, "w0");
		assert_eq!(worker.served(), 1);
		let restarted = worker.outputs.borrow()[0].0.identity();
		assert_ne!(restarted, spent);
		assert_ne!(restarted, routing);
	})
	.await
	.expect("timed out");
}

/// `W -> R -> E` on lite-07, with `W` claiming `pool/p` at cost 0 and answering with a job at
/// that same path at cost 1. Ranked in one tier, cost first, the claim would keep winning the
/// path its job answers at every hop and ask for another job, which looped. The job is refused
/// where it is created instead, so the worker is asked once and the edge reads nothing. The
/// handler stops at a second ask, so a regression fails rather than spins.
#[kio::test]
async fn a_job_priced_above_its_claim_is_refused_across_relays() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let worker = produce_origin(1);
		let claim = Rc::new(worker.claim("pool/p", origin::RouteOptions::default()).unwrap());
		let asked = Rc::new(RefCell::new(Vec::new()));
		let (handler, answers) = (claim.clone(), asked.clone());
		drop(kio::clock::sim::spawn(async move {
			while let Some(request) = handler.requested().await {
				let job = request.route(origin::RouteOptions::default().with_cost(1));
				answers.borrow_mut().push(job.err());
				if answers.borrow().len() > 1 {
					break;
				}
			}
		}));
		let relay = produce_origin(2);
		let edge = produce_origin(3);
		let _upstream = link(lite07(), &worker, &relay, 1).await;
		let _downstream = link(lite07(), &relay, &edge, 1).await;
		settle().await;

		// A carried route's refusal strands the edge's subscription until another route serves
		// the path, so the reader reads nothing, waiting rather than asking again.
		let broadcast = edge.consume().request("pool/p", None).await.unwrap();
		let read = kio::clock::timeout(Duration::from_secs(10), async {
			let mut subscription = broadcast.track("video")?.subscribe(None).await?;
			subscription.recv_group().await
		})
		.await;
		assert!(!matches!(read, Ok(Ok(Some(_)))), "the reader read a job");
		settle().await;
		let asked = asked.borrow();
		assert_eq!(asked.len(), 1, "the worker was asked for another job");
		assert!(
			matches!(asked[0], Some(Error::Stream(moq_net::StreamError::Unroutable))),
			"{:?}",
			asked[0]
		);
	})
	.await
	.expect("timed out");
}

/// Two workers claim `pool` on `R`, each with its own identity. `R`'s reader resolved through
/// the cheaper one reads that worker's answer, and the other is never asked.
#[kio::test]
async fn two_workers_keep_their_own_readers() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let relay = produce_origin(3);
		let a = Worker::new(1, "pool", "a");
		let b = Worker::new(2, "pool", "b");
		let _a = link(lite07(), &a.origin, &relay, 1).await;
		let _b = link(lite07(), &b.origin, &relay, 10).await;
		settle().await;
		assert_ne!(a.claim.identity(), b.claim.identity());

		let mut announced = relay.consume().routes();
		assert_eq!(kinds(&drain(&mut announced).await), [("start", "pool".to_string())]);

		assert_eq!(watch(false, &relay, "pool/p").await, "a0");
		assert_eq!(
			drain(&mut announced).await,
			[("start", "pool/p".to_string(), a.outputs.borrow()[0].0.identity())]
		);
		assert_eq!(a.served(), 1);
		assert_eq!(b.served(), 0);
	})
	.await
	.expect("timed out");
}

/// A broadcast published at the path without answering a request is a stream of its own,
/// even from the worker holding the claim.
#[kio::test]
async fn an_unrequested_publish_is_its_own_stream() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let worker = Worker::new(1, "pool", "w");
		let relay = produce_origin(2);
		let _link = link(lite07(), &worker.origin, &relay, 1).await;
		settle().await;

		let mut announced = relay.consume().routes();
		assert_eq!(kinds(&drain(&mut announced).await), [("start", "pool".to_string())]);

		let direct = worker.origin.route("pool/q", origin::RouteOptions::default()).unwrap();
		assert_ne!(direct.identity(), worker.claim.identity());
		settle().await;
		assert_eq!(
			drain(&mut announced).await,
			[("start", "pool/q".to_string(), direct.identity())]
		);
	})
	.await
	.expect("timed out");
}

/// `W -> R` on lite-07 and `R -> E` on lite-06: once the relay reads the job, the older edge
/// reads it too, served by the same output.
#[kio::test]
async fn an_older_downstream_reads_the_same_output() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let worker = Worker::new(1, "pool", "w");
		let relay = produce_origin(2);
		let edge = produce_origin(3);
		let _upstream = link(lite07(), &worker.origin, &relay, 1).await;
		let _downstream = link(lite06(), &relay, &edge, 1).await;
		settle().await;

		let mut at_relay = relay.consume().routes();
		let mut at_edge = edge.consume().routes();
		drain(&mut at_relay).await;
		drain(&mut at_edge).await;

		assert_eq!(watch(false, &relay, "pool/p").await, "w0");
		assert_eq!(kinds(&drain(&mut at_relay).await), [("start", "pool/p".to_string())]);
		assert_eq!(kinds(&drain(&mut at_edge).await), [("start", "pool/p".to_string())]);
		assert_eq!(first(&edge, "pool/p").await.as_deref(), Some("w0"));
		assert_eq!(worker.served(), 1, "the edge asked the worker again");
	})
	.await
	.expect("timed out");
}

/// `W -> R` on lite-06 and `R -> E` on lite-07: the older hop mints an identity for each
/// announcement, so the edge's first subscription through the claim sees another broadcast
/// rather than a splice, and the next one reads.
#[kio::test]
async fn an_older_upstream_hop_restarts_the_reader() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let worker = Worker::new(1, "pool", "w");
		let relay = produce_origin(2);
		let edge = produce_origin(3);
		let _upstream = link(lite06(), &worker.origin, &relay, 1).await;
		let _downstream = link(lite07(), &relay, &edge, 1).await;
		settle().await;

		assert_eq!(watch(false, &edge, "pool/p").await, "w0");
		assert_eq!(worker.served(), 1);
	})
	.await
	.expect("timed out");
}

/// `W -> {R1, R2} -> E` on lite-07: both relays carry the claim and its answer under their own
/// identities, so the edge reads the job whichever way it routes, once its first
/// subscription through the claim is reset.
#[kio::test]
async fn a_diamond_reads_the_job_either_way() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let worker = Worker::new(1, "pool", "w");
		let left = produce_origin(2);
		let right = produce_origin(3);
		let edge = produce_origin(4);
		let _links = [
			link(lite07(), &worker.origin, &left, 1).await,
			link(lite07(), &worker.origin, &right, 1).await,
			link(lite07(), &left, &edge, 1).await,
			link(lite07(), &right, &edge, 2).await,
		];
		settle().await;

		assert_eq!(watch(false, &edge, "pool/p").await, "w0");
		assert_eq!(worker.served(), 1);
		let mut late = edge.consume().routes();
		assert_eq!(
			drain(&mut late).await,
			[
				("start", "pool".to_string(), worker.claim.identity()),
				("start", "pool/p".to_string(), worker.outputs.borrow()[0].0.identity()),
			]
		);
	})
	.await
	.expect("timed out");
}

/// The race moq-dev/moq#10443 reported, over latency-bearing lite-07 hops `W -> R1 -> R2 -> E`:
/// a job beneath the claim ends while a request for a sibling path, resolved through the claim
/// before the end, is on its way to `W`. The end touches only the job's path, so every hop
/// still routes the sibling through the claim's identity, and the sibling's reader gets its
/// job, never `Unroutable`.
#[kio::test]
async fn a_sibling_request_survives_a_jobs_end_across_relays() {
	kio::clock::timeout(TEST_TIMEOUT, async {
		let worker = Worker::new(1, "pool", "w");
		let [near, far, edge] = [2, 3, 4].map(produce_origin);
		let mut links = Vec::new();
		for (from, to) in [(&worker.origin, &near), (&near, &far), (&far, &edge)] {
			let mut options = MockConnectOptions::new(lite07());
			options.server_publish = Some(from.consume());
			options.client_subscribe = Some(to.clone());
			options.latency = Duration::from_millis(40);
			links.push(connect_mock(options).await);
		}
		settle().await;
		let routing = worker.claim.identity();

		assert_eq!(watch(false, &edge, "pool/a").await, "w0");
		settle().await;

		// Resolved through the claim, under its identity, before the job's end leaves `W`.
		let sibling = edge.consume().request("pool/b", None).await.unwrap();
		let subscribing = sibling.track("video").unwrap().subscribe(None);
		worker.stop();
		if let Ok(mut subscription) = subscribing.await {
			let read = kio::clock::timeout(Duration::from_secs(10), subscription.recv_group()).await;
			assert!(read.is_ok(), "the subscription hung");
		}
		// Its job reset that first subscription, as any first reader's: the request reached
		// the worker rather than a hop refusing the claim's identity on the way.
		assert_eq!(worker.served(), 1, "the sibling's request never reached the worker");
		settle().await;
		assert_eq!(worker.claim.identity(), routing, "the job's end moved the claim");
		assert_eq!(first(&edge, "pool/b").await.as_deref(), Some("w0"));
		assert_eq!(worker.served(), 1);
	})
	.await
	.expect("timed out");
}
