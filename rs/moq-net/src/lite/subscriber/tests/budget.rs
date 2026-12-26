//! A session whose proven tails hold too many runs together ends its costliest subscription, for
//! a fresh one to resume, and no other.

use super::*;
use crate::lite::test_transport::{ScriptedSession, Sent};

/// The runs each session may hold here.
const MAX: usize = 100;

fn session(scripts: Vec<Vec<u8>>) -> (ScriptedSession, Subscriber) {
	let session = ScriptedSession::per_stream(scripts);
	let mut subscriber = pipelining(crate::driver::Transport::new(session.clone()), Version::Lite07);
	subscriber.budget = tail::Budget::new(MAX);
	(session, subscriber)
}

fn everything() -> Subscription {
	Subscription::default().with_range(..).with_max(None)
}

fn start() -> lite::SubscribeResponse {
	lite::SubscribeResponse::Start(lite::SubscribeStart {
		id: 0,
		start: Some(0),
		largest: lite::Edge::Empty,
	})
}

/// The feed starts at group 0, then enough single starts are skipped to hold `gaps` between them.
fn gappy(gaps: u64) -> Vec<u8> {
	let skips = (0..=gaps).map(|i| {
		lite::SubscribeResponse::Skip(lite::SubscribeSkip {
			groups: 2 * i + 1..2 * i + 2,
		})
	});
	encode_responses(Version::Lite07, std::iter::once(start()).chain(skips))
}

/// Drive `run` until it is parked, or done.
fn drive(run: &mut TrackServeRun) -> Poll<()> {
	for _ in 0..32 {
		if kio::Task::poll(run, &kio::Waiter::noop()).is_ready() {
			return Poll::Ready(());
		}
	}
	Poll::Pending
}

fn is_cancel<T>(res: &Result<T, Error>) -> bool {
	matches!(res, Err(Error::Stream(crate::StreamError::Cancel)))
}

#[kio::test]
async fn only_the_costliest_subscription_ends() {
	let info = || track_info_bytes(Version::Lite07);
	let (wire, subscriber) = session(vec![info(), gappy(60), info(), gappy(41)]);
	let (_, elsewhere) = session(vec![info(), gappy(MAX as u64)]);
	let (other, mut other_run) = subscribing(&elsewhere, everything());
	let (costly, mut costly_run) = subscribing(&subscriber, everything());
	assert!(drive(&mut other_run).is_pending());
	assert!(drive(&mut costly_run).is_pending(), "within the cap alone");
	let (cheap, mut cheap_run) = subscribing(&subscriber, everything());
	assert!(drive(&mut cheap_run).is_pending());

	assert!(drive(&mut costly_run).is_ready(), "over the cap together");
	let mut costly = costly.now_or_never().expect("accepted").unwrap();
	let end = costly.recv_group().now_or_never().expect("ended");
	assert!(is_cancel(&end) && end.is_err_and(|err| err.retryable()));
	assert!(
		wire.log
			.trail()
			.iter()
			.any(|(stream, sent)| *stream == 1 && matches!(sent, Sent::Reset(_))),
		"its SUBSCRIBE is reset"
	);
	assert_eq!(subscriber.budget.runs(), 41, "it let go of its runs");
	assert_eq!(subscriber.subscribes.lock().len(), 1);

	assert!(drive(&mut cheap_run).is_pending() && drive(&mut other_run).is_pending());
	for reader in [cheap, other] {
		let mut reader = reader.now_or_never().expect("accepted").unwrap();
		assert!(reader.recv_group().now_or_never().is_none(), "it goes on");
	}
	assert_eq!(elsewhere.budget.runs(), MAX);
}

/// A copy whose track finished still recovers groups its cache let go. Cut meanwhile, its reader
/// is told, bounded or not, rather than passing the missing groups to a clean end.
#[kio::test]
async fn a_finished_track_cut_mid_recovery_ends_with_an_error() {
	for range in [None, Some(5)].map(|end| crate::track::Range::span(Some(0), end).expect("not empty")) {
		let (_wire, subscriber) = session(finished_then_recovering());
		let demand = Subscription::default().with_ranges([range]).with_max(None);
		let (reader, mut run) = subscribing(&subscriber, demand);
		assert!(drive(&mut run).is_pending());
		let mut reader = reader.now_or_never().expect("accepted").unwrap();
		finish_and_evict(&subscriber, &mut run);
		let mut got = recover(&mut reader, &mut run).await;

		fill_budget(&subscriber);
		let _ = drive(&mut run);
		assert!(run.finished.is_none(), "{range:?}: the copy ended");
		let end = loop {
			match reader.recv_group().now_or_never().expect("the reader is told") {
				Ok(Some(group)) => got.push(group.start),
				other => break other.map(|_| ()),
			}
		};
		assert!(is_cancel(&end), "{range:?}: got {got:?}, then {end:?}");
		assert_eq!(subscriber.budget.runs(), 0);
	}
}

/// The same behind a relay's front, which asks the route again rather than ending its reader:
/// cleanly, as an abort past a settled end would, or at all.
#[kio::test]
async fn a_front_asks_again_for_a_finished_track_cut_mid_recovery() {
	for bound in [None, Some(5)] {
		let range = crate::track::Range::span(Some(0), bound).expect("not empty");
		let (_wire, subscriber) = session(finished_then_recovering());
		let origin = origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
		let route = origin.route("room", origin::RouteOptions::default()).unwrap();
		let mut requests = route.broadcast().requests();
		route.announce().unwrap();
		let front = origin.consume().follow("room", None).unwrap().available().await;
		let track = front.unwrap().unwrap().track("video").unwrap();
		let demand = Subscription::default().with_ranges([range]).with_max(None);
		let reader = track.subscribe(demand);
		let mut run = serving(&subscriber, requests.requested_track().await.unwrap());
		assert!(drive(&mut run).is_pending());
		let mut reader = reader.await.unwrap();
		finish_and_evict(&subscriber, &mut run);
		let mut got = recover(&mut reader, &mut run).await;

		fill_budget(&subscriber);
		let _ = drive(&mut run);
		assert!(run.finished.is_none(), "{range:?}: the copy ended");
		loop {
			kio::clock::sleep(Duration::from_millis(1)).await;
			match reader.recv_group().now_or_never() {
				Some(Ok(Some(group))) => got.push(group.start),
				Some(end) => panic!("{range:?}: got {got:?}, then {:?}", end.map(|_| ())),
				None => break,
			}
		}
		let again = kio::clock::timeout(Duration::from_secs(1), requests.requested_track()).await;
		let again = again.expect("the route is asked again").unwrap();

		// Nothing the cut copy owed counts as lost: the fresh one delivers it.
		let copy = again.accept(reader.info().clone());
		write_all(&copy);
		let _ended = copy.finish().unwrap();
		let end = loop {
			let next = kio::clock::timeout(Duration::from_secs(1), reader.recv_group()).await;
			match next.expect("the fresh copy answers") {
				Ok(Some(group)) => got.push(group.start),
				end => break end.map(|_| ()),
			}
		};
		assert!(end.is_ok(), "{range:?}: {end:?}");
		got.sort();
		assert_eq!(got, (0..bound.unwrap_or(6)).collect::<Vec<_>>());
	}
}

/// A feed that ends past group 5, then the subscription recovering what its copy evicted.
fn finished_then_recovering() -> Vec<Vec<u8>> {
	let version = Version::Lite07;
	let end = lite::SubscribeResponse::End(lite::SubscribeEnd { group: 6 });
	vec![
		track_info_bytes(version),
		encode_responses(version, [start(), end]),
		encode_responses(version, [start()]),
	]
}

fn write_all(copy: &crate::track::Producer) {
	for key in 0..6 {
		let mut group = copy.create_empty(group::Info { start: key }).unwrap();
		group.write_frame(Frame::new(group.key_time(), &b"x"[..])).unwrap();
		group.finish().unwrap();
	}
}

/// Every group lands, and the cache lets go of all but the last before anyone reads them.
fn finish_and_evict(subscriber: &Subscriber, run: &mut TrackServeRun) {
	let (copy, tail) = {
		let subscribes = subscriber.subscribes.lock();
		let entry = subscribes.get(&0).expect("subscribed");
		let TrackTarget::Copy(copy) = &entry.target else {
			panic!("the copy was accepted");
		};
		(copy.producer.clone(), entry.tail.clone())
	};
	write_all(&copy);
	for key in 0..5 {
		copy.evict(key);
	}
	drop(copy);
	tail.write().ok().unwrap().account(0..6, subscriber.runtime.now());
	drop(tail);
	assert!(drive(run).is_pending());
	assert!(run.finished.is_some(), "the feed's tail settled");
}

/// Read until the reader's misses are out on a subscription of their own.
async fn recover(reader: &mut crate::track::Subscriber, run: &mut TrackServeRun) -> Vec<u64> {
	let mut got = Vec::new();
	for _ in 0..8 {
		match reader.recv_group().now_or_never() {
			Some(Ok(Some(group))) => got.push(group.start),
			Some(end) => panic!("groups are still owed: {:?}", end.map(|_| ())),
			None => {}
		}
		assert!(drive(run).is_pending());
		kio::clock::sleep(Duration::from_millis(1)).await;
	}
	assert!(
		run.finished
			.as_ref()
			.is_some_and(|finished| !finished.range_fills.is_empty())
	);
	got
}

/// The recovery leaves more gaps open than the session may hold.
fn fill_budget(subscriber: &Subscriber) {
	let tail = {
		let subscribes = subscriber.subscribes.lock();
		let entry = subscribes.values().next().expect("the recovery subscribed");
		entry.tail.clone()
	};
	for i in 0..MAX as u64 + 2 {
		let key = 10 + 2 * i;
		let _ = tail
			.write()
			.map(|mut tail| tail.account(key..key + 1, subscriber.runtime.now()));
	}
}
