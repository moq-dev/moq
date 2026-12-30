use super::*;
use crate::coding::{Decode, Reader};
use crate::lite::test_transport::*;
use crate::model::ProduceTest;
use std::sync::Mutex;

type TestPublisher = Publisher;

const VERSION: Version = Version::Lite06;

#[test]
fn initial_replay_keeps_the_last_event_and_its_order() {
	let update = |prefix: &'static str, cost| crate::announce::Announce {
		prefix: crate::Path::try_from(prefix).unwrap(),
		route: origin::RouteInfo::new().with_cost(cost),
	};
	let events = [
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce: update("a", 1),
		},
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce: update("b", 2),
		},
		origin::RouteEvent {
			kind: origin::RouteKind::Update,
			announce: update("a", 3),
		},
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce: update("c", 4),
		},
		origin::RouteEvent {
			kind: origin::RouteKind::End,
			announce: update("b", 2),
		},
		origin::RouteEvent {
			kind: origin::RouteKind::Restart,
			announce: update("c", 5),
		},
		origin::RouteEvent {
			kind: origin::RouteKind::End,
			announce: update("c", 5),
		},
		origin::RouteEvent {
			kind: origin::RouteKind::Start,
			announce: update("b", 6),
		},
	];
	let initial: Vec<_> = super::super::replay::initial(events)
		.into_iter()
		.map(|update| (update.prefix, update.route.cost))
		.collect();
	assert_eq!(
		initial,
		vec![
			(crate::Path::from_static("a"), origin::Cost::new(3)),
			(crate::Path::from_static("b"), origin::Cost::new(6))
		]
	);
}

/// A lite-07 prefix too long to lie beneath the handle's root names nothing there,
/// so the answer announces nothing rather than what the root holds.
#[test]
fn a_lite07_prefix_past_the_root_announces_nothing() {
	let origin = Hop::new(1).unwrap().produce();
	let root = "r".repeat(100);
	let _route = origin.announce(format!("{root}/x"), origin::RouteInfo::new()).unwrap();
	let consumer = origin.consume().scope(root.as_str(), &crate::Prefixes::all()).unwrap();
	let prefix = crate::Path::new(&"p".repeat(crate::Path::MAX_BYTES - 50)).unwrap();
	let mut answer = super::routed::Answer::alone(consumer);
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};
	answer.request(false, Vec::new(), vec![(prefix, true)]).unwrap();
	assert_eq!(
		sent(&mut answer),
		[
			lite::AnnounceBroadcast::Ok,
			lite::AnnounceBroadcast::Synced { prefix: 0 }
		]
	);
}

/// TEMPORARY MIGRATION, delete at the 0.24 version cut (see `path::sendable`): a prefix this
/// release never sends is answered with nothing, and the rest of the request still is.
#[test]
fn a_lite07_prefix_0_22_refuses_announces_nothing_alone() {
	let path = |path: &str| crate::Path::new(path).unwrap();
	let origin = Hop::new(1).unwrap().produce();
	let _room = origin.announce("room", origin::RouteInfo::new()).unwrap();
	let _ok = origin.announce("ok", origin::RouteInfo::new()).unwrap();
	let mut answer = super::routed::Answer::alone(origin.consume());
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let prefixes = vec![(path(r"room/a\/"), true), (path("ok"), true)];
	answer.request(false, Vec::new(), prefixes).unwrap();
	answer.drain(&mut writer).unwrap();
	assert!(writer.poll_flush(&kio::Waiter::noop()).is_ready());
	let sent = wire.take_announces();
	let starts = sent.iter().filter(|msg| {
		!matches!(
			msg,
			lite::AnnounceBroadcast::Ok | lite::AnnounceBroadcast::Synced { .. }
		)
	});
	assert_eq!(starts.count(), 1, "{sent:?}");
	for prefix in [0, 1] {
		assert!(sent.contains(&lite::AnnounceBroadcast::Synced { prefix }), "{sent:?}");
	}
}

/// A lite-07 peer sends one edit at a time, names only prefixes its edits leave in
/// effect, and asks for no prefix at or below another: each is a protocol violation.
#[test]
fn a_lite07_request_naming_no_prefix_or_nested_is_a_violation() {
	let path = |path: &str| crate::Path::new(path).unwrap();
	let origin = Hop::new(1).unwrap().produce();
	let answer = || super::routed::Answer::alone(origin.consume());
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};

	// One edit at a time: a second before the first is answered, whole or its first
	// part, is refused, so a peer that never reads its answers leaves one edit here.
	let mut first = answer();
	first.request(false, Vec::new(), vec![(path("a"), false)]).unwrap();
	for more in [false, true] {
		let refused = first.request(more, Vec::new(), vec![(path("z"), false)]);
		assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");
	}
	let oks = |answers: &[lite::AnnounceBroadcast]| {
		let oks = answers.iter().filter(|msg| **msg == lite::AnnounceBroadcast::Ok);
		oks.count()
	};
	assert_eq!(oks(&sent(&mut first)), 1);
	first.request(false, vec![0], vec![(path("b"), false)]).unwrap();
	assert_eq!(oks(&sent(&mut first)), 1);

	// A prefix that is not in effect, one asked for twice, and one below another.
	for (remove, add) in [
		(vec![0], Vec::new()),
		(Vec::new(), vec![path("b")]),
		(Vec::new(), vec![path("b/c")]),
		(Vec::new(), vec![path("")]),
		(Vec::new(), vec![path("x"), path("x/y")]),
	] {
		let add: Vec<_> = add.into_iter().map(|path| (path, false)).collect();
		let refused = first.request(false, remove.clone(), add.clone());
		assert!(matches!(refused, Err(Error::ProtocolViolation)), "{remove:?} {add:?}");
	}

	// A set past one message.
	let mut wide = answer();
	let long = "p".repeat(crate::Path::MAX_BYTES - 8);
	let add: Vec<_> = (0..80).map(|i| (path(&format!("{i:02}/{long}")), false)).collect();
	let refused = wide.request(false, Vec::new(), add.clone());
	assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");

	// An edit in parts takes effect, and is answered, only at its last.
	let mut parts = answer();
	parts.request(true, Vec::new(), vec![(path("a"), false)]).unwrap();
	assert!(parts.continuing());
	assert!(sent(&mut parts).is_empty());
	parts.request(false, Vec::new(), vec![(path("b"), false)]).unwrap();
	assert!(!parts.continuing());
	assert_eq!(sent(&mut parts)[0], lite::AnnounceBroadcast::Ok);
	// Its parts remove only what the set held before it, so not a prefix one adds.
	parts.request(true, vec![0], vec![(path("c"), false)]).unwrap();
	let refused = parts.request(false, vec![2], Vec::new());
	assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");

	// Parts fail as soon as their Adds alone pass the limit, or they remove more
	// prefixes than the set holds, before the last arrives.
	let mut wide = answer();
	wide.request(true, Vec::new(), add[..10].to_vec()).unwrap();
	let refused = wide.request(true, Vec::new(), add[10..].to_vec());
	assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");
	let mut few = answer();
	let refused = few.request(true, vec![0, 1], Vec::new());
	assert!(matches!(refused, Err(Error::ProtocolViolation)), "{refused:?}");
}

/// A lite-07 prefix wider than the grant is answered region by region: a claim above a
/// region is presented at the region, and nothing outside the grant is told. A grant
/// change is answered before the ANNOUNCE_OK of the next edit, even one that changes
/// nothing, mounts beneath a newly granted region included; a narrowing loses what it
/// no longer shows.
#[kio::test]
async fn a_lite07_prefix_wider_than_the_grant_is_answered_region_by_region() {
	let path = |path: &str| crate::Path::new(path).unwrap();
	let subtrees = |paths: &[&str]| -> crate::Prefixes {
		paths
			.iter()
			.map(|path| crate::Prefix::try_from(*path).unwrap())
			.collect()
	};
	let origin = Hop::new(1).unwrap().produce();
	let _above = origin.announce("a", origin::RouteInfo::new()).unwrap();
	let _ax = origin.announce("a/b/x", origin::RouteInfo::new()).unwrap();
	let _cy = origin.announce("c/y", origin::RouteInfo::new()).unwrap();
	let _outside = origin.announce("d/z", origin::RouteInfo::new()).unwrap();
	let _cam = origin.announce("src/cam", origin::RouteInfo::new()).unwrap();
	let consumer = (origin.mount("e/m", "src").unwrap())
		.scope("", &crate::Prefixes::all())
		.unwrap()
		.consume();
	let auth = crate::auth::Link::new(false);
	let limit = |paths: &[&str]| {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = subtrees(paths);
		grant.expires = None;
		grant
	};
	auth.handle().authorize(&limit(&["a/b"]));
	let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};
	// The paths the peer is told, each with how far above it its claim is.
	let mut decoder = lite::AnnounceDecoder::default();
	let mut started = |msgs: &[lite::AnnounceBroadcast]| -> Vec<(String, u64)> {
		let mut told = Vec::new();
		for msg in msgs {
			match msg {
				lite::AnnounceBroadcast::Start { suffix, claim, .. } => {
					let path = decoder.start(Some(suffix.clone())).unwrap().unwrap();
					told.push((path.to_string(), claim.item.above));
				}
				lite::AnnounceBroadcast::End { id, .. } => {
					decoder.end(*id).unwrap();
				}
				_ => {}
			}
		}
		told.sort();
		told
	};

	answer.request(false, Vec::new(), vec![(path(""), true)]).unwrap();
	let first = sent(&mut answer);
	assert_eq!(first[0], lite::AnnounceBroadcast::Ok);
	let told = started(&first);
	// `a` covers the region from one segment above it; `c/y` and `d/z` lie outside.
	assert_eq!(told, [("a/b".to_string(), 1), ("a/b/x".to_string(), 0)], "{first:?}");
	assert_eq!(first.last(), Some(&lite::AnnounceBroadcast::Synced { prefix: 0 }));

	// The grant widens to `c` and the mount point `e`, unread until the next edit: the
	// edit changes nothing, and its ANNOUNCE_OK follows both.
	auth.handle().authorize(&limit(&["a/b", "c", "e"]));
	answer.request(false, Vec::new(), Vec::new()).unwrap();
	let widened = sent(&mut answer);
	let ok = widened.iter().position(|msg| *msg == lite::AnnounceBroadcast::Ok);
	assert_eq!(ok, Some(widened.len() - 1), "{widened:?}");
	let told = started(&widened);
	assert_eq!(
		told,
		[("c/y".to_string(), 0), ("e/m/cam".to_string(), 0)],
		"{widened:?}"
	);

	// Narrowed back, what it no longer shows is lost.
	auth.handle().authorize(&limit(&["a/b"]));
	answer.poll_permit(&waiter).unwrap();
	let narrowed = sent(&mut answer);
	let lost = narrowed
		.iter()
		.filter(|msg| matches!(msg, lite::AnnounceBroadcast::End { lost: true, .. }));
	assert_eq!(lost.count(), 2, "{narrowed:?}");

	// Widened to everything, the root replaces the region as what is read: `a/b/x` is
	// told again by the wider read rather than ended, and only the claim above the
	// region moves, lost where it was presented and told at its own path.
	auth.handle().authorize(&limit(&[""]));
	answer.poll_permit(&waiter).unwrap();
	let whole = sent(&mut answer);
	let ends: Vec<_> = (whole.iter())
		.filter_map(|msg| match msg {
			lite::AnnounceBroadcast::End { lost, .. } => Some(*lost),
			_ => None,
		})
		.collect();
	assert_eq!(ends, [true], "{whole:?}");
	let told = started(&whole);
	assert!(told.contains(&("a".to_string(), 0)), "{whole:?}");
	assert!(!told.iter().any(|(path, _)| path == "a/b/x"), "{whole:?}");
}

/// Grant changes queued before the answer drains each move the reads they queued, in
/// order: one that keeps a region keeps its mount and claim, though a later one
/// replaces that mount, and the claim every grant shows is never ended.
#[kio::test]
async fn lite07_grant_changes_queued_back_to_back_apply_in_order() {
	let path = |path: &str| crate::Path::new(path).unwrap();
	let origin = Hop::new(1).unwrap().produce();
	let _cam = origin.announce("src/m", origin::RouteInfo::new()).unwrap();
	let consumer = (origin.mount("a", "src").unwrap())
		.scope("", &crate::Prefixes::all())
		.unwrap()
		.consume();
	let auth = crate::auth::Link::new(false);
	let limit = |prefixes: &[&str]| {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = prefixes
			.iter()
			.map(|prefix| crate::Prefix::try_from(*prefix).unwrap())
			.collect();
		grant.expires = None;
		grant
	};
	auth.handle().authorize(&limit(&["a", "x"]));
	let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};

	answer.request(false, Vec::new(), vec![(path(""), true)]).unwrap();
	let first = sent(&mut answer);
	let starts = first
		.iter()
		.filter(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }));
	assert_eq!(starts.count(), 1, "{first:?}");

	// `a` alone keeps the region `a`; `a/m` then reads `a/m` in place of `a`.
	auth.handle().authorize(&limit(&["a"]));
	answer.poll_permit(&waiter).unwrap();
	auth.handle().authorize(&limit(&["a/m"]));
	answer.poll_permit(&waiter).unwrap();
	let changed = sent(&mut answer);
	let ends = changed
		.iter()
		.filter(|msg| matches!(msg, lite::AnnounceBroadcast::End { .. }));
	assert_eq!(ends.count(), 0, "{changed:?}");
}

/// A grant that narrows before a prefix's SYNCED replaces the mount its initial set
/// waits on with one beneath the narrower region, and SYNCED waits for that one too.
#[kio::test]
async fn a_lite07_mount_replaced_before_synced_still_holds_it() {
	let path = |path: &str| crate::Path::new(path).unwrap();
	let origin = Hop::new(1).unwrap().produce();
	let _cam = origin.announce("src/m/cam", origin::RouteInfo::new()).unwrap();
	let consumer = (origin.mount("a", "src").unwrap())
		.scope("", &crate::Prefixes::all())
		.unwrap()
		.consume();
	let auth = crate::auth::Link::new(false);
	let limit = |prefix: &str| {
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefix::try_from(prefix).unwrap().into();
		grant.expires = None;
		grant
	};
	auth.handle().authorize(&limit("a"));
	let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();

	answer.request(false, Vec::new(), vec![(path(""), true)]).unwrap();
	// Narrowed before the mount at `a` sent its initial set: `a/m` is read in its place.
	auth.handle().authorize(&limit("a/m"));
	answer.poll_permit(&waiter).unwrap();
	answer.drain(&mut writer).unwrap();
	assert!(writer.poll_flush(&waiter).is_ready());
	let msgs = wire.take_announces();
	let start = msgs
		.iter()
		.position(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }));
	let synced = msgs
		.iter()
		.position(|msg| *msg == lite::AnnounceBroadcast::Synced { prefix: 0 });
	assert!(start.is_some() && start < synced, "{msgs:?}");
}

/// A claim at a path above the scope is shown where it is presented: `a` under `a/x`, at
/// the region one segment beneath it. One within the region is shown at its own path,
/// and nothing is shown to a handle scoped to `a/y`, which shares no path with the grant.
#[kio::test]
async fn a_lite07_claim_above_what_the_scope_matches_is_shown() {
	let path = |path: &str| crate::Path::new(path).unwrap();
	let origin = Hop::new(1).unwrap().produce();
	let _a = origin.announce("a", origin::RouteInfo::new()).unwrap();
	let _deep = origin.announce("a/x/y", origin::RouteInfo::new()).unwrap();
	let _b = origin.announce("b", origin::RouteInfo::new()).unwrap();
	let auth = crate::auth::Link::new(false);
	auth.handle().authorize(&{
		let mut grant = crate::auth::Grant::default();
		grant.publish = crate::Prefixes::new();
		grant.subscribe = crate::Prefix::try_from("a/x").unwrap().into();
		grant.expires = None;
		grant
	});
	let waiter = kio::Waiter::noop();
	let disjoint = (origin.consume())
		.scope("", &crate::Prefix::try_from("a/y").unwrap().into())
		.unwrap();
	let shown = [("a/x".to_string(), 1), ("a/x/y".to_string(), 0)];
	for (consumer, asked, expected) in [
		(origin.consume(), "", &shown[..]),
		(origin.consume(), "a", &shown[..]),
		(disjoint, "", &[][..]),
	] {
		let log = Log::default();
		let mut wire = Wire {
			writes: log.writes.clone(),
			cursor: 0,
			version: Version::Lite07,
		};
		let mut writer = Writer::new(
			crate::transport::boxed::SendStream::new(SinkSend::new(log)),
			Version::Lite07,
		);
		let mut answer = super::routed::Answer::alone_on(consumer, auth.clone());
		answer.request(false, Vec::new(), vec![(path(asked), true)]).unwrap();
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		let msgs = wire.take_announces();
		let mut decoder = lite::AnnounceDecoder::default();
		let mut told: Vec<(String, u64)> = (msgs.iter())
			.filter_map(|msg| match msg {
				lite::AnnounceBroadcast::Start { suffix, claim, .. } => {
					let path = decoder.start(Some(suffix.clone())).unwrap().unwrap();
					Some((path.to_string(), claim.item.above))
				}
				_ => None,
			})
			.collect();
		told.sort();
		assert_eq!(told, expected, "{asked:?}: {msgs:?}");
		assert_eq!(msgs.last(), Some(&lite::AnnounceBroadcast::Synced { prefix: 0 }));
	}
}

/// A lite-07 edit removing a prefix and adding it again, as a peer changing its
/// Hidden opt-in does, tells what a mount beneath it presents again under the new
/// Prefix ID: both ends dropped the claim with the prefix, so nothing ends.
#[kio::test]
async fn a_lite07_prefix_asked_again_keeps_its_mount() {
	let origin = Hop::new(1).unwrap().produce();
	let _cam = origin
		.announce("tenant-a/public/cam", origin::RouteInfo::new())
		.unwrap();
	let consumer = (origin.mount("tenant-b/shared", "tenant-a/public").unwrap())
		.scope("tenant-b", &crate::Prefixes::all())
		.unwrap()
		.consume();
	let mut answer = super::routed::Answer::alone(consumer);
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};
	let shared = crate::Path::from_static("shared");
	answer
		.request(false, Vec::new(), vec![(shared.clone(), false)])
		.unwrap();
	kio::clock::sim::yield_now().await;
	let first = sent(&mut answer);
	let told = |msgs: &[lite::AnnounceBroadcast]| {
		let starts = msgs
			.iter()
			.filter(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }));
		let ends = msgs
			.iter()
			.filter(|msg| matches!(msg, lite::AnnounceBroadcast::End { .. }));
		(starts.count(), ends.count())
	};
	assert_eq!(told(&first), (1, 0), "{first:?}");

	answer.request(false, vec![0], vec![(shared, true)]).unwrap();
	kio::clock::sim::yield_now().await;
	let again = sent(&mut answer);
	assert_eq!(again[0], lite::AnnounceBroadcast::Ok);
	assert_eq!(told(&again), (1, 0), "{again:?}");

	// Widened past the mount point, the claim is told once more, at the wider prefix.
	answer
		.request(false, vec![1], vec![(crate::Path::empty(), true)])
		.unwrap();
	kio::clock::sim::yield_now().await;
	let wider = sent(&mut answer);
	assert_eq!(wider[0], lite::AnnounceBroadcast::Ok);
	assert_eq!(told(&wider), (1, 0), "{wider:?}");
	assert_eq!(wider.last(), Some(&lite::AnnounceBroadcast::Synced { prefix: 2 }));
}

/// A lite-07 edit drops every claim within a prefix it removes at both ends, so a
/// narrowing to a mount point and a widening back each tell the mount's claim again
/// between the ANNOUNCE_OK and the SYNCED, and never end it.
#[kio::test]
async fn a_lite07_mount_claim_is_told_again_after_a_narrowing_and_a_widening() {
	let origin = Hop::new(1).unwrap().produce();
	let _cam = origin
		.announce("tenant-a/public/cam", origin::RouteInfo::new())
		.unwrap();
	let consumer = (origin.mount("tenant-b/shared", "tenant-a/public").unwrap())
		.scope("tenant-b", &crate::Prefixes::all())
		.unwrap()
		.consume();
	let mut answer = super::routed::Answer::alone(consumer);
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};
	answer
		.request(false, Vec::new(), vec![(crate::Path::empty(), true)])
		.unwrap();
	kio::clock::sim::yield_now().await;
	let mut first = sent(&mut answer);
	kio::clock::sim::yield_now().await;
	first.extend(sent(&mut answer));
	let shared = crate::Path::from_static("shared");
	let told = |msgs: &[lite::AnnounceBroadcast]| {
		(msgs.iter())
			.filter(|msg| matches!(msg, lite::AnnounceBroadcast::Start { .. }))
			.count()
	};
	assert_eq!(told(&first), 1, "{first:?}");

	// Narrowed to the mount point, then widened back to the root.
	for (remove, add, prefix) in [(0, shared.clone(), 1), (1, crate::Path::empty(), 2)] {
		answer.request(false, vec![remove], vec![(add, true)]).unwrap();
		kio::clock::sim::yield_now().await;
		let sent = sent(&mut answer);
		assert_eq!(sent.first(), Some(&lite::AnnounceBroadcast::Ok), "{sent:?}");
		assert_eq!(
			sent.last(),
			Some(&lite::AnnounceBroadcast::Synced { prefix }),
			"{sent:?}"
		);
		assert_eq!((told(&sent), sent.len()), (1, 3), "{sent:?}");
	}
}

/// A lite-07 claim covering the requested prefix from above is presented there with
/// how far above it is, and a narrowing tells it again at the narrower prefix, one
/// further above.
#[kio::test]
async fn a_lite07_narrowing_tells_a_covering_claim_further_above() {
	let origin = Hop::new(1).unwrap().produce();
	let _a = origin.announce("a", origin::RouteInfo::new()).unwrap();
	let mut answer = super::routed::Answer::alone(origin.consume());
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};
	answer
		.request(false, Vec::new(), vec![(crate::Path::from_static("a/b"), false)])
		.unwrap();
	kio::clock::sim::yield_now().await;
	let mut first = sent(&mut answer);
	kio::clock::sim::yield_now().await;
	first.extend(sent(&mut answer));
	let above = |msgs: &[lite::AnnounceBroadcast]| -> Vec<u64> {
		(msgs.iter())
			.filter_map(|msg| match msg {
				lite::AnnounceBroadcast::Start { claim, .. } => Some(claim.item.above),
				_ => None,
			})
			.collect()
	};
	assert_eq!(above(&first), [1], "{first:?}");

	answer
		.request(false, vec![0], vec![(crate::Path::from_static("a/b/c"), false)])
		.unwrap();
	kio::clock::sim::yield_now().await;
	let sent = sent(&mut answer);
	assert_eq!(sent.first(), Some(&lite::AnnounceBroadcast::Ok), "{sent:?}");
	assert_eq!(above(&sent), [2], "{sent:?}");
	assert_eq!(
		sent.last(),
		Some(&lite::AnnounceBroadcast::Synced { prefix: 1 }),
		"{sent:?}"
	);
}

/// A lite-07 stream to a peer that exchanges no routes tells each claim it shows as
/// the claim starts and ends, with no route or floor: a claim hidden from the peer
/// is never told, and one its publisher withdrew ends as withdrawn, not lost.
#[kio::test]
async fn a_lite07_claim_is_told_only_while_shown() {
	let origin = Hop::new(1).unwrap().produce();
	let _stats = origin.announce(".stats/node", origin::RouteInfo::new()).unwrap();
	let mut answer = super::routed::Answer::alone(origin.consume());
	let log = Log::default();
	let mut wire = Wire {
		writes: log.writes.clone(),
		cursor: 0,
		version: Version::Lite07,
	};
	let mut writer = Writer::new(
		crate::transport::boxed::SendStream::new(SinkSend::new(log)),
		Version::Lite07,
	);
	let waiter = kio::Waiter::noop();
	let mut sent = |answer: &mut super::routed::Answer| {
		answer.drain(&mut writer).unwrap();
		assert!(writer.poll_flush(&waiter).is_ready());
		wire.take_announces()
	};
	answer
		.request(false, Vec::new(), vec![(crate::Path::empty(), false)])
		.unwrap();
	assert_eq!(
		sent(&mut answer),
		[
			lite::AnnounceBroadcast::Ok,
			lite::AnnounceBroadcast::Synced { prefix: 0 }
		],
		"nothing shown"
	);

	let shown = origin.announce("x", origin::RouteInfo::new()).unwrap();
	// The origin feeds its node from a task.
	kio::clock::sim::yield_now().await;
	let announces = sent(&mut answer);
	assert!(
		matches!(announces.as_slice(), [lite::AnnounceBroadcast::Start { .. }]),
		"{announces:?}"
	);

	drop(shown);
	kio::clock::sim::yield_now().await;
	assert_eq!(sent(&mut answer), [lite::AnnounceBroadcast::End { id: 0, lost: false }]);

	let _again = origin.announce("y", origin::RouteInfo::new()).unwrap();
	kio::clock::sim::yield_now().await;
	let announces = sent(&mut answer);
	assert!(
		matches!(announces.as_slice(), [lite::AnnounceBroadcast::Start { .. }]),
		"{announces:?}"
	);
}

/// The hops stamped on every harness route.
fn pub_hops() -> Hops {
	Hops::try_from(vec![Hop::new(9).unwrap()]).unwrap()
}

/// A cursor over the captured announce-stream bytes, decoding messages
/// incrementally so each test step asserts exactly what it caused.
struct Wire {
	writes: Arc<Mutex<Vec<u8>>>,
	cursor: usize,
	version: Version,
}

impl Wire {
	fn pending(&self) -> Vec<u8> {
		self.writes.lock().unwrap()[self.cursor..].to_vec()
	}

	/// Decode the AnnounceOk that opens the stream.
	fn take_ok(&mut self) -> lite::AnnounceOk {
		let buf = self.pending();
		let mut slice = &buf[..];
		let ok = crate::coding::decode_buf(&mut slice, self.version, |r, v| lite::AnnounceOk::decode(r, v))
			.expect("announce ok");
		self.cursor += buf.len() - slice.len();
		ok
	}

	/// Decode every announce message written since the last call.
	fn take_announces(&mut self) -> Vec<lite::AnnounceBroadcast> {
		let buf = self.pending();
		let mut slice = &buf[..];
		let mut msgs = Vec::new();
		while !slice.is_empty() {
			msgs.push(
				crate::coding::decode_buf(&mut slice, self.version, |r, v| lite::AnnounceBroadcast::decode(r, v))
					.expect("announce message"),
			);
		}
		self.cursor += buf.len();
		msgs
	}

	/// Assert nothing hit the wire since the last decode.
	fn assert_quiet(&self) {
		let pending = self.pending();
		assert!(pending.is_empty(), "unexpected wire bytes: {pending:?}");
	}
}

struct Harness {
	/// Held for the whole test: dropping the origin producer retracts every
	/// route under it, which would end the announce loop.
	origin: origin::Producer,
	/// The initial announcement; drop to retract, update to restart.
	announcement: crate::model::AnnounceProducer,
	wire: Wire,
	task: kio::clock::sim::JoinHandle<Result<(), Error>>,
}

impl Harness {
	/// Assert the loop is quiet *and* still alive. A panicked announce task
	/// also writes nothing, so silence alone would pass for the wrong reason
	/// (`kio::clock::sim::spawn` parks the panic in the handle until it's joined).
	fn assert_idle(&self) {
		self.wire.assert_quiet();
		assert!(!self.task.is_finished(), "the announce loop ended unexpectedly");
	}
}

async fn settle() {
	kio::clock::sleep(Duration::from_millis(1)).await;
}

/// Announce one route with cost 7 and run the announce loop against it.
async fn harness() -> Harness {
	harness_on(VERSION).await
}

/// [`harness`] on another version.
async fn harness_on(version: Version) -> Harness {
	harness_with(version, None).await
}

/// A relay answers with what it holds now: an upstream still delivering its own
/// initial set never delays the ANNOUNCE_OK, so a peer syncs with this relay.
#[kio::test]
async fn a_silent_upstream_never_delays_the_answer() {
	let origin = Hop::new(1).unwrap().produce();
	let _route = origin.announce("cam", crate::origin::RouteInfo::new()).unwrap();
	// An upstream that never answers its announce request.
	let _silent = origin.clone().with_link(crate::origin::Link::Upstream).snapshot("");

	let log = Log::default();
	let writes = log.writes.clone();
	let consumer = origin.consume();
	assert!(!consumer.routes().is_synced(), "the relay itself is still syncing");
	let mut stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(SinkSend::new(log)), VERSION),
		reader: Reader::new(crate::transport::boxed::RecvStream::new(PendingRecv), VERSION),
	};
	let _task = kio::clock::sim::spawn(async move {
		let mut announced = origin::Feed::alone(&consumer);
		let self_origin = crate::Hop::from(consumer.node());
		TestPublisher::run_announce(&mut stream, &consumer, &mut announced, self_origin, VERSION, None).await
	});
	settle().await;

	let mut wire = Wire {
		writes,
		cursor: 0,
		version: VERSION,
	};
	assert_eq!(wire.take_ok().active, 1, "answered with the current view");
	assert_eq!(wire.take_announces().len(), 1);
}

/// [`harness_on`], announcing under `auth`'s grant.
async fn harness_with(version: Version, auth: Option<crate::auth::Link>) -> Harness {
	let origin = Hop::new(1).unwrap().produce();
	let announcement = origin
		.announce(
			"cam",
			crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(7),
		)
		.unwrap();

	let log = Log::default();
	let writes = log.writes.clone();
	let consumer = origin.consume();
	let mut stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(SinkSend::new(log)), version),
		reader: Reader::new(crate::transport::boxed::RecvStream::new(PendingRecv), version),
	};
	let task = kio::clock::sim::spawn(async move {
		let mut announced = origin::Feed::alone(&consumer);
		let self_origin = crate::Hop::from(consumer.node());
		TestPublisher::run_announce(&mut stream, &consumer, &mut announced, self_origin, version, auth).await
	});
	settle().await;

	let mut wire = Wire {
		writes,
		cursor: 0,
		version,
	};
	assert_eq!(
		wire.take_ok().active,
		if version.has_synced() { 0 } else { 1 },
		"initial count on old versions"
	);
	let mut initial = wire.take_announces();
	if version.has_synced() {
		assert_eq!(initial.pop(), Some(lite::AnnounceBroadcast::Synced { prefix: 0 }));
	}
	match initial.as_slice() {
		[lite::AnnounceBroadcast::Active { suffix, hops, cost, .. }] => {
			assert_eq!(suffix.rest.as_str(), "cam");
			assert_eq!(hops, &pub_hops());
			assert_eq!(*cost, crate::origin::Cost::new(7));
		}
		other => panic!("expected the initial announce, got {other:?}"),
	}

	Harness {
		origin,
		announcement,
		wire,
		task,
	}
}

/// A live announce goes out as an Active with a fresh id; its retraction
/// references the id.
#[kio::test]
async fn announce_and_retract() {
	let mut h = harness().await;

	let late = h
		.origin
		.announce("mic", crate::origin::RouteInfo::new().with_hops(pub_hops()))
		.unwrap();
	settle().await;
	match h.wire.take_announces().as_slice() {
		[lite::AnnounceBroadcast::Active { suffix, .. }] => assert_eq!(suffix.rest.as_str(), "mic"),
		other => panic!("expected an announce, got {other:?}"),
	}

	drop(late);
	settle().await;
	match h.wire.take_announces().as_slice() {
		// "cam" took id 0 in the initial burst, so "mic" is id 1.
		[lite::AnnounceBroadcast::EndedId { id: 1 }] => {}
		other => panic!("expected the retraction, got {other:?}"),
	}
	h.assert_idle();
}

/// A metadata update restarts the advertisement in place, keeping its id.
#[kio::test]
async fn update_restarts_in_place() {
	let mut h = harness().await;

	h.announcement
		.update(crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(3))
		.unwrap();
	kio::clock::sleep(crate::origin::Config::default().update_hold).await;
	settle().await;
	match h.wire.take_announces().as_slice() {
		[lite::AnnounceBroadcast::Update { id: 0, hops, cost }] => {
			assert_eq!(hops, &pub_hops());
			assert_eq!(*cost, crate::origin::Cost::new(3));
		}
		other => panic!("expected a restart, got {other:?}"),
	}
	h.assert_idle();
}

/// An identical update never reaches the wire: the origin coalesces it away.
#[kio::test]
async fn identical_update_is_quiet() {
	let h = harness().await;
	h.announcement
		.update(crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(7))
		.unwrap();
	settle().await;
	h.assert_idle();
}

/// A new best route the wire cannot tell apart (another session, same chain and
/// cost) under another identity is another source, in either direction: an end and
/// a fresh start.
#[kio::test]
async fn source_flip_restarts() {
	let mut h = harness_on(Version::Lite06).await;
	let route = crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(7);
	let newer = h.origin.announce("cam", route.clone()).unwrap();
	// A restart waits out the update hold like an update.
	kio::clock::sleep(crate::origin::Config::default().update_hold).await;
	settle().await;
	let restarted = |msgs: Vec<lite::AnnounceBroadcast>| match msgs.as_slice() {
		[
			lite::AnnounceBroadcast::EndedId { .. },
			lite::AnnounceBroadcast::Active { suffix, .. },
		] => {
			assert_eq!(suffix.rest.as_str(), "cam")
		}
		other => panic!("expected a restart, got {other:?}"),
	};
	restarted(h.wire.take_announces());

	drop(newer);
	kio::clock::sleep(crate::origin::Config::default().update_hold).await;
	settle().await;
	restarted(h.wire.take_announces());
	h.assert_idle();
}

/// Costs past the wire ceiling clamp to the same value, so moving between them
/// sends nothing.
#[kio::test]
async fn clamped_cost_change_is_quiet() {
	let mut h = harness().await;
	let route = |cost| crate::origin::RouteInfo::new().with_hops(pub_hops()).with_cost(cost);
	h.announcement.update(route(u64::MAX)).unwrap();
	kio::clock::sleep(crate::origin::Config::default().update_hold).await;
	settle().await;
	assert_eq!(h.wire.take_announces().len(), 1, "expected the clamped restart");

	h.announcement.update(route(u64::MAX - 1)).unwrap();
	kio::clock::sleep(crate::origin::Config::default().update_hold).await;
	settle().await;
	h.assert_idle();
}

/// A route whose chain contains the excluded peer is invisible to that peer's
/// announce stream (control-plane split horizon via the cursor).
#[kio::test]
async fn excluded_routes_are_filtered() {
	let peer = Hop::new(42).unwrap();
	let origin = Hop::new(1).unwrap().produce();

	let tainted = Hops::try_from(vec![peer]).unwrap();
	let _tainted = origin
		.announce("echoed", crate::origin::RouteInfo::new().with_hops(tainted))
		.unwrap();
	let _clean = origin
		.announce("local", crate::origin::RouteInfo::new().with_hops(pub_hops()))
		.unwrap();

	let log = Log::default();
	let writes = log.writes.clone();
	let consumer = origin.consume().excluding(peer);
	let mut stream = Stream::<Transport, Version> {
		writer: Writer::new(crate::transport::boxed::SendStream::new(SinkSend::new(log)), VERSION),
		reader: Reader::new(crate::transport::boxed::RecvStream::new(PendingRecv), VERSION),
	};
	let task = kio::clock::sim::spawn(async move {
		let mut announced = origin::Feed::alone(&consumer);
		let self_origin = crate::Hop::from(consumer.node());
		TestPublisher::run_announce(&mut stream, &consumer, &mut announced, self_origin, VERSION, None).await
	});
	settle().await;

	let mut wire = Wire {
		writes,
		cursor: 0,
		version: VERSION,
	};
	assert_eq!(wire.take_ok().active, 1, "only the clean route is announced");
	match wire.take_announces().as_slice() {
		[lite::AnnounceBroadcast::Active { suffix, .. }] => assert_eq!(suffix.rest.as_str(), "local"),
		other => panic!("expected the clean announce, got {other:?}"),
	}
	task.abort();
}

/// A route announced after the initial burst goes out as ANNOUNCE_START.
#[kio::test]
async fn late_route_emits_announce_start() {
	let mut h = harness().await;
	let _late = h
		.origin
		.announce("mic", crate::origin::RouteInfo::new().with_hops(pub_hops()))
		.unwrap();
	settle().await;
	match h.wire.take_announces().as_slice() {
		[lite::AnnounceBroadcast::Active { suffix, .. }] => assert_eq!(suffix.rest.as_str(), "mic"),
		other => panic!("expected ANNOUNCE_START, got {other:?}"),
	}
	h.assert_idle();
}

/// A cost past the wire ceiling is clamped rather than rejected.
#[kio::test]
async fn cost_clamps_to_the_wire_ceiling() {
	let mut h = harness().await;
	h.announcement
		.update(
			crate::origin::RouteInfo::new()
				.with_hops(pub_hops())
				.with_cost(u64::MAX),
		)
		.unwrap();
	kio::clock::sleep(crate::origin::Config::default().update_hold).await;
	settle().await;
	match h.wire.take_announces().as_slice() {
		[lite::AnnounceBroadcast::Update { cost, .. }] => {
			assert_eq!(*cost, crate::origin::Cost::MAX);
		}
		other => panic!("expected a clamped restart, got {other:?}"),
	}
}
