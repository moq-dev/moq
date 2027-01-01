use super::*;
use crate::{Grant, Prefix, Prefixes, Request, Transport};
#[cfg(feature = "client")]
use std::sync::Arc;
#[cfg(feature = "client")]
use std::sync::atomic::{AtomicUsize, Ordering};

fn prefixes(paths: &[&str]) -> Prefixes {
	paths.iter().map(|path| path.parse::<Prefix>().unwrap()).collect()
}

fn request(path: &str, role: Option<Role>) -> Request {
	let mut request = Request::new("gateway", Transport::Rtmp, path);
	request.role = role;
	request
}

fn grant(publish: &[&str], subscribe: &[&str]) -> Grant {
	Grant::new(prefixes(publish), prefixes(subscribe))
}

fn enforce_all() -> Capabilities {
	Capabilities::new()
		.with_root_rewrite(true)
		.with_mounts(true)
		.with_link(true)
		.with_rate(true)
		.with_hidden(true)
}

fn rate(bps: u64) -> Rate {
	Rate::from_bps(bps).unwrap()
}

async fn admit(grant: Grant) -> (crate::lease::Producer, Guard) {
	let (producer, consumer) = crate::lease::Producer::new(grant);
	let guard = Admitter::lease(consumer, enforce_all(), "rtmp/1")
		.admit(request("/room", None))
		.await
		.unwrap();
	(producer, guard)
}

fn poll_ended(guard: &mut Guard) -> Poll<Reason> {
	let mut ended = std::pin::pin!(guard.ended());
	ended
		.as_mut()
		.poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
}

#[cfg(feature = "client")]
#[derive(Clone)]
struct ClientServer {
	grant: Grant,
	ends: Arc<AtomicUsize>,
	ended: Arc<tokio::sync::Notify>,
}

#[cfg(feature = "client")]
impl ClientServer {
	fn new(grant: Grant) -> Self {
		Self {
			grant,
			ends: Arc::new(AtomicUsize::new(0)),
			ended: Arc::new(tokio::sync::Notify::new()),
		}
	}
}

#[cfg(feature = "client")]
impl crate::client::Server for ClientServer {
	async fn request(&self, _request: &Request) -> Result<Grant, crate::client::Failure> {
		Ok(self.grant.clone())
	}

	async fn end(&self, _request: &Request) -> crate::Result<()> {
		self.ends.fetch_add(1, Ordering::SeqCst);
		self.ended.notify_one();
		Ok(())
	}
}

#[tokio::test]
async fn fixed_grant_admits_and_hold_reports_done() {
	let source = grant(&[""], &[]);
	let admitter = Admitter::fixed(source, Capabilities::default(), "rtmp/1");
	let guard = admitter.admit(request("/room", Some(Role::Publisher))).await.unwrap();
	assert_eq!(guard.path().as_str(), "room");
	assert_eq!(guard.tier(), None);
	assert!(guard.allows(&Path::from_static("room/media"), Role::Publisher));
	assert_eq!(guard.hold(async { 7 }).await, Ok(7));
}

#[tokio::test]
async fn malformed_paths_are_rejected_before_the_source_runs() {
	let admitter = Admitter::fixed(grant(&["media"], &[]), Capabilities::default(), "rtmp/1");
	for path in ["/room/", "/room//media", "/room/../other", "/room/./media"] {
		let denied = admitter.admit(request(path, Some(Role::Publisher))).await.unwrap_err();
		assert_eq!(denied.status(), Status::BadRequest, "{path}");
		assert!(!denied.message().contains(path), "{path}");
	}
}

#[cfg(feature = "client")]
#[tokio::test]
async fn client_admission_uses_the_shared_guard() {
	let client = crate::Client::with_transport(ClientServer::new(grant(&[""], &[])));
	let guard = Admitter::client(client, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	assert_eq!(guard.path().as_str(), "room");
	assert!(guard.allows(&Path::from_static("room/live"), Role::Publisher));
}

#[cfg(feature = "client")]
#[tokio::test]
async fn client_guard_reports_one_end_on_completion() {
	let server = ClientServer::new(grant(&[""], &[]));
	let client = crate::Client::with_transport(server.clone());
	let guard = Admitter::client(client, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	let observed = guard.consumer().clone();
	assert_eq!(guard.hold(async {}).await, Ok(()));
	observed.reported().await;
	assert_eq!(server.ends.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "client")]
#[tokio::test]
async fn client_admission_denial_reports_one_end() {
	let mut capped = grant(&[""], &[]);
	capped.publish.rate = Some(crate::Rate::from_bps(8_000).unwrap());
	let server = ClientServer::new(capped);
	let client = crate::Client::with_transport(server.clone());
	let denied = Admitter::client(client, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap_err();
	assert_eq!(denied.status(), Status::Forbidden);
	server.ended.notified().await;
	assert_eq!(server.ends.load(Ordering::SeqCst), 1);
}

#[cfg(feature = "client")]
#[tokio::test]
async fn cancelling_client_hold_reports_one_end() {
	let server = ClientServer::new(grant(&[""], &[]));
	let client = crate::Client::with_transport(server.clone());
	let guard = Admitter::client(client, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	let task = tokio::spawn(guard.hold(std::future::pending::<()>()));
	task.abort();
	server.ended.notified().await;
	assert_eq!(server.ends.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn admission_rejects_a_grant_that_does_not_cover_the_requested_path() {
	let (_producer, consumer) = crate::lease::Producer::new(grant(&["media"], &[]));
	let denied = Admitter::lease(consumer, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap_err();
	assert_eq!(denied.status(), Status::Forbidden);
}

#[tokio::test]
async fn fixed_grants_are_rooted_at_the_request_path() {
	let grant = grant(&["anon"], &[]);
	let admitter = Admitter::fixed(grant, Capabilities::default(), "rtmp/1");
	assert_eq!(
		admitter
			.admit(request("/tenant-a", Some(Role::Publisher)))
			.await
			.unwrap_err()
			.status(),
		Status::Forbidden
	);
	let guard = admitter
		.admit(request("/anon/room", Some(Role::Publisher)))
		.await
		.unwrap();
	assert_eq!(guard.path().as_str(), "anon/room");
	assert!(guard.allows(&Path::from_static("anon/room/live"), Role::Publisher));
}

#[tokio::test]
async fn fixed_root_is_preserved_and_requires_root_capability() {
	let mut source = grant(&[""], &[]);
	source.root = Some("canonical".into());
	assert_eq!(
		Admitter::fixed(source.clone(), Capabilities::default(), "rtmp/1")
			.admit(request("/vanity", Some(Role::Publisher)))
			.await
			.unwrap_err()
			.status(),
		Status::Forbidden
	);
	let guard = Admitter::fixed(source, Capabilities::new().with_root_rewrite(true), "rtmp/1")
		.admit(request("/vanity", Some(Role::Publisher)))
		.await
		.unwrap();
	assert_eq!(guard.path().as_str(), "canonical");
}

#[test]
fn fixed_mount_treats_stars_as_literal_path_segments() {
	let mut source = grant(&[], &[""]);
	source.mounts.insert("svc/*".into(), "origin".into());
	for (path, at, target) in [("svc", "*", "origin"), ("svc/*/cam", "", "origin/cam")] {
		let rebased = rebase_fixed(source.clone(), path).unwrap();
		assert_eq!(rebased.mounts.get(at).map(String::as_str), Some(target));
	}
	assert!(rebase_fixed(source, "svc/other").unwrap().mounts.is_empty());
}

#[tokio::test]
async fn fixed_mount_rebases_its_target_when_dialed_below_the_mount() {
	let mut source = grant(&[], &[""]);
	source.mounts.insert("svc".into(), "origin/svc".into());
	let guard = Admitter::fixed(source, Capabilities::new().with_mounts(true), "rtmp/1")
		.admit(request("/svc/cam", Some(Role::Subscriber)))
		.await
		.unwrap();
	assert_eq!(guard.grant().mounts.get(""), Some(&"origin/svc/cam".to_string()));
}

#[tokio::test]
async fn fixed_mount_rebase_refuses_a_target_past_the_path_limit() {
	let mut source = grant(&[], &[""]);
	let target = std::iter::repeat_n("segment", 32).collect::<Vec<_>>().join("/");
	source.mounts.insert("svc".into(), target);
	let denied = Admitter::fixed(source, Capabilities::new().with_mounts(true), "rtmp/1")
		.admit(request("/svc/cam", Some(Role::Subscriber)))
		.await
		.unwrap_err();
	assert_eq!(denied.status(), Status::BadRequest);
}

#[tokio::test]
async fn fixed_hidden_exclusion_cannot_be_bypassed_by_dialing_hidden() {
	let mut source = grant(&[""], &[]);
	source.publish.exclude_hidden = prefixes(&[""]);
	let denied = Admitter::fixed(source, Capabilities::new().with_hidden(true), "rtmp/1")
		.admit(request("/.robots/d1", Some(Role::Publisher)))
		.await
		.unwrap_err();
	assert_eq!(denied.status(), Status::Forbidden);
}

#[tokio::test]
async fn check_rejects_paths_outside_the_root_and_read_only_mounts() {
	let mut grant = grant(&[""], &[]);
	grant.mounts.insert("svc".into(), "origin/svc".into());
	let (producer, consumer) = crate::lease::Producer::new(grant);
	let guard = Admitter::lease(consumer, Capabilities::default().with_mounts(true), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	assert_eq!(
		guard
			.check(&Path::from_static("other/live"), Role::Publisher)
			.unwrap_err()
			.status(),
		Status::Forbidden
	);
	assert_eq!(
		guard
			.check(&Path::from_static("room/svc/live"), Role::Publisher)
			.unwrap_err()
			.status(),
		Status::Forbidden
	);
	producer.revoke(Reason::Expired);
}

#[tokio::test]
async fn hidden_exclusions_apply_only_below_the_excluded_prefix() {
	let mut grant = grant(&[""], &[]);
	grant.publish.exclude_hidden = prefixes(&[".robots/d1"]);
	let (producer, consumer) = crate::lease::Producer::new(grant);
	let guard = Admitter::lease(consumer, Capabilities::default().with_hidden(true), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	assert!(guard.allows(&Path::from_static("room/.robots/d1/camera"), Role::Publisher));
	assert!(!guard.allows(&Path::from_static("room/.robots/d1/.secret"), Role::Publisher));
	producer.revoke(Reason::Expired);
}

#[tokio::test]
async fn unsupported_capabilities_fail_closed() {
	let cases = [
		("root", {
			let mut grant = grant(&[""], &[]);
			grant.root = Some("canonical".into());
			grant
		}),
		("mounts", {
			let mut grant = grant(&[""], &[]);
			grant.mounts.insert("svc".into(), "origin/svc".into());
			grant
		}),
		("link", {
			let mut grant = grant(&[""], &[]);
			grant.link = Some(crate::Link::Peer);
			grant
		}),
		("rate", {
			let mut grant = grant(&[""], &[]);
			grant.publish.rate = Some(crate::Rate::from_bps(8_000).unwrap());
			grant
		}),
		("hidden", {
			let mut grant = grant(&[""], &[]);
			grant.publish.exclude_hidden = prefixes(&["media"]);
			grant
		}),
	];
	for (name, grant) in cases {
		let (_producer, consumer) = crate::lease::Producer::new(grant);
		let denied = Admitter::lease(consumer, Capabilities::default(), "rtmp/1")
			.admit(request("/room", Some(Role::Publisher)))
			.await
			.unwrap_err();
		assert_eq!(denied.status(), Status::Forbidden, "{name}");
	}
}

#[tokio::test]
async fn refusal_messages_are_redacted_and_statuses_are_semantic() {
	assert_eq!(
		Denied::from(Refusal {
			reason: crate::refusal::Reason::Forbidden,
			..Default::default()
		})
		.status(),
		Status::Forbidden
	);
	assert_eq!(
		Denied::from(Refusal {
			reason: crate::refusal::Reason::Limit,
			..Default::default()
		})
		.status(),
		Status::TooManyRequests
	);
	let denied = Denied::from(Error::Unavailable("private server address and token".into()));
	assert_eq!(denied.status(), Status::Unavailable);
	assert!(!denied.message().contains("private"));
	assert!(!denied.message().contains("token"));
}

#[tokio::test]
async fn a_narrowing_update_ends_hold() {
	let initial = grant(&[""], &[]);
	let (producer, consumer) = crate::lease::Producer::new(initial);
	let admitter = Admitter::lease(consumer, Capabilities::default(), "rtmp/1");
	let guard = admitter.admit(request("/room", Some(Role::Publisher))).await.unwrap();
	let task = tokio::spawn(guard.hold(std::future::pending::<()>()));
	producer.update(grant(&["media"], &[]));
	assert_eq!(task.await.unwrap(), Err(Reason::Narrowed));
}

#[tokio::test]
async fn widening_then_restoring_the_admitted_scope_keeps_the_hold() {
	let initial = grant(&[""], &[]);
	let (producer, consumer) = crate::lease::Producer::new(initial);
	let guard = Admitter::lease(consumer, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	let task = tokio::spawn(guard.hold(std::future::pending::<()>())) as tokio::task::JoinHandle<_>;
	producer.update(grant(&[""], &["extra"]));
	tokio::task::yield_now().await;
	assert!(!task.is_finished());
	producer.update(grant(&[""], &[]));
	tokio::task::yield_now().await;
	assert!(!task.is_finished());
	producer.revoke(Reason::Expired);
	assert_eq!(task.await.unwrap(), Err(Reason::Expired));
}

#[tokio::test]
async fn only_a_tighter_rate_ends_the_guard() {
	const LOW: u64 = 4_000;
	const MID: u64 = 8_000;
	const HIGH: u64 = 16_000;
	let cases = [
		("unchanged", Some(MID), Some(MID), true),
		("still uncapped", None, None, true),
		("raised", Some(MID), Some(HIGH), true),
		("removed", Some(MID), None, true),
		("tightened", Some(MID), Some(LOW), false),
		("added", None, Some(HIGH), false),
	];
	for publish in [true, false] {
		for (name, before, after, kept) in cases {
			let capped = |bps: Option<u64>| {
				let mut grant = grant(&[""], &[""]);
				let side = if publish {
					&mut grant.publish.rate
				} else {
					&mut grant.subscribe.rate
				};
				*side = bps.map(rate);
				grant
			};
			let (producer, mut guard) = admit(capped(before)).await;
			producer.update(capped(after));
			let expected = if kept {
				Poll::Pending
			} else {
				Poll::Ready(Reason::Narrowed)
			};
			assert_eq!(poll_ended(&mut guard), expected, "{name}, publish: {publish}");
		}
	}
}

/// The gateway enforces the admitted cap throughout, so that is what each update is held to.
#[tokio::test]
async fn a_rate_is_compared_with_the_admitted_one() {
	let capped = |bps: Option<u64>| {
		let mut grant = grant(&[""], &[]);
		grant.publish.rate = bps.map(rate);
		grant
	};
	let (producer, mut guard) = admit(capped(Some(8_000))).await;
	for bps in [Some(16_000), Some(12_000), None, Some(8_000)] {
		producer.update(capped(bps));
		assert_eq!(poll_ended(&mut guard), Poll::Pending, "{bps:?}");
		assert_eq!(guard.publish_rate(), Some(rate(8_000)));
	}
	producer.update(capped(Some(7_999)));
	assert_eq!(poll_ended(&mut guard), Poll::Ready(Reason::Narrowed));
}

#[tokio::test]
async fn ended_repeats_its_reason_and_close_reports_the_bytes() {
	let (producer, mut guard) = admit(grant(&[""], &[])).await;
	assert_eq!(poll_ended(&mut guard), Poll::Pending);
	producer.update(grant(&["media"], &[]));
	assert_eq!(guard.ended().await, Reason::Narrowed);
	assert_eq!(poll_ended(&mut guard), Poll::Ready(Reason::Narrowed));

	let bytes = Bytes { sent: 3, received: 5 };
	assert_eq!(guard.close(Reason::Narrowed, bytes), Reason::Narrowed);
	assert_eq!(producer.closed().await, (Reason::Narrowed, bytes));
}

#[tokio::test]
async fn close_reports_the_gateways_own_reason_and_bytes() {
	let (producer, guard) = admit(grant(&[""], &[])).await;
	let bytes = Bytes { sent: 3, received: 5 };
	let ended = Reason::Session("disconnected".into());
	assert_eq!(guard.close("disconnected", bytes), ended);
	assert_eq!(producer.closed().await, (ended, bytes));
}

#[tokio::test]
async fn a_revocation_outranks_the_gateways_close_reason() {
	let (producer, mut guard) = admit(grant(&[""], &[])).await;
	producer.revoke(Reason::Refused);
	assert_eq!(poll_ended(&mut guard), Poll::Ready(Reason::Refused));
	assert_eq!(guard.close("disconnected", Bytes::default()), Reason::Refused);
}

/// A gateway polls `ended` afresh around each transfer; the countdown must not restart, and
/// a renewal moves it.
#[kio::test]
async fn cancelling_ended_keeps_the_deadline() {
	let expiring = |after| {
		let mut grant = grant(&[""], &[]);
		grant.expires = Some(kio::clock::wall() + Duration::from_secs(after));
		grant
	};
	let (producer, mut guard) = admit(expiring(2)).await;
	assert_eq!(poll_ended(&mut guard), Poll::Pending);
	kio::clock::sim::advance(Duration::from_secs(1)).await;
	assert_eq!(poll_ended(&mut guard), Poll::Pending);

	producer.update(expiring(3));
	assert_eq!(poll_ended(&mut guard), Poll::Pending);
	kio::clock::sim::advance(Duration::from_secs(2)).await;
	assert_eq!(poll_ended(&mut guard), Poll::Pending);
	kio::clock::sim::advance(Duration::from_secs(1)).await;
	assert_eq!(poll_ended(&mut guard), Poll::Ready(Reason::Expired));
}

#[tokio::test]
async fn root_mount_and_link_changes_end_a_hold() {
	for change in 0..3 {
		let initial = grant(&[""], &[]);
		let (producer, consumer) = crate::lease::Producer::new(initial);
		let guard = Admitter::lease(consumer, enforce_all(), "rtmp/1")
			.admit(request("/room", Some(Role::Publisher)))
			.await
			.unwrap();
		let task = tokio::spawn(guard.hold(std::future::pending::<()>()));
		let mut fresh = grant(&[""], &[]);
		match change {
			0 => fresh.root = Some("canonical".into()),
			1 => {
				fresh.mounts.insert("svc".into(), "origin/svc".into());
			}
			_ => fresh.link = Some(crate::Link::Peer),
		}
		producer.update(fresh);
		assert_eq!(task.await.unwrap(), Err(Reason::Narrowed));
	}
}

#[kio::test]
async fn fixed_expiry_ends_hold() {
	let mut grant = grant(&[""], &[]);
	grant.expires = Some(kio::clock::wall() + Duration::from_secs(1));
	let admitter = Admitter::fixed(grant, Capabilities::default(), "rtmp/1");
	let guard = admitter.admit(request("/room", Some(Role::Publisher))).await.unwrap();
	let task = kio::clock::sim::spawn(guard.hold(std::future::pending::<()>()));
	kio::clock::sim::advance(Duration::from_secs(1)).await;
	assert_eq!(task.await.unwrap(), Err(Reason::Expired));
}

#[tokio::test]
async fn normal_completion_closes_the_lease_once() {
	let (producer, consumer) = crate::lease::Producer::new(grant(&[""], &[]));
	let guard = Admitter::lease(consumer, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	assert_eq!(guard.hold(async {}).await, Ok(()));
	assert_eq!(
		producer.closed().await,
		(Reason::Session("done".into()), crate::Bytes::default())
	);
	assert_eq!(producer.revoke(Reason::Expired), Reason::Session("done".into()));
}

#[tokio::test]
async fn cancelling_hold_drops_the_lease() {
	let (producer, consumer) = crate::lease::Producer::new(grant(&[""], &[]));
	let guard = Admitter::lease(consumer, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	let task = tokio::spawn(guard.hold(std::future::pending::<()>()));
	task.abort();
	assert_eq!(producer.closed().await.0, Reason::Dropped);
}

#[tokio::test]
async fn an_unsupported_revalidated_rate_ends_the_hold() {
	let initial = grant(&[""], &[]);
	let (producer, consumer) = crate::lease::Producer::new(initial);
	let guard = Admitter::lease(consumer, Capabilities::default(), "rtmp/1")
		.admit(request("/room", Some(Role::Publisher)))
		.await
		.unwrap();
	let task = tokio::spawn(guard.hold(std::future::pending::<()>()));
	let mut capped = grant(&[""], &[]);
	capped.publish.rate = Some(crate::Rate::from_bps(8_000).unwrap());
	producer.update(capped);
	assert_eq!(task.await.unwrap(), Err(Reason::Narrowed));
}
