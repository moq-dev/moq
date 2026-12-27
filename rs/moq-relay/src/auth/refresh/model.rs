//! One narrowing or late renewal, a revocation, and the original deadline, in every
//! order relative to the relay polling its lease. A gateway without a session
//! must stop on narrowing. The in-band watcher instead delivers the new grant.

use super::{Grant, Role, lease, tests};
use crate::auth::Lease;
use klaw::{Disabled, Machine, Property};
use moq_auth::Prefix;
use std::rc::{Rc, Weak};
use std::sync::{
	Arc,
	atomic::{AtomicBool, Ordering},
};
use std::task::{Context, Poll, Wake, Waker};
use std::time::Duration;

/// Not `klaw::Tasks`, which owns its future and stops polling it at the end: the watcher here is
/// polled again after its end and inspected between polls.
#[derive(Default)]
struct Ready(AtomicBool);

impl Wake for Ready {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::Relaxed);
	}
}

// The test owns the runtime so its tasks drop before thread-local destructors run.
// Only the schedules and their observations belong in the search key.
thread_local! {
	static RUNTIME: std::cell::RefCell<Weak<tokio::runtime::Runtime>> = const { std::cell::RefCell::new(Weak::new()) };
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Event {
	Narrow,
	Renew,
	Revoke,
	Expire,
	Poll,
}

use Event::*;

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
enum Seen {
	#[default]
	Original,
	Narrower,
	Revoked,
	Expired,
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
struct Watch {
	history: Vec<Event>,
	seen: Seen,
}

impl Watch {
	fn saw(&self, event: Event) -> bool {
		self.history.contains(&event)
	}

	fn ended(&self) -> bool {
		matches!(self.seen, Seen::Revoked | Seen::Expired)
	}

	// Reconstruct independent producer and consumer handles on every branch.
	fn replay(&self, runtime: &tokio::runtime::Runtime) -> Seen {
		let _entered = runtime.enter();
		let clock = kio::clock::Installed::current().unwrap();
		let lifetime = Duration::from_secs(1);
		let expires = clock.wall() + lifetime;
		let grant = |path: &str| {
			let prefix: Prefix = path.parse().unwrap();
			let mut grant = Grant::new(prefix.clone(), prefix);
			grant.expires = Some(expires);
			grant
		};
		let (producer, consumer) = lease::Producer::new(grant("live"));
		let mut producer = Some(producer);
		let mut gateway = Lease::new("tenant", consumer.clone()).unwrap();
		let mut gateway = std::pin::pin!(gateway.ended());
		let (_client, _server, mut session) =
			runtime.block_on(Box::pin(tests::connect(Lease::new("tenant", consumer).unwrap())));
		let crate::auth::Watch::Refresh(refresh) = &mut session.watch else {
			unreachable!()
		};
		let mut ready = Arc::new(Ready::default());
		let mut seen = Seen::Original;
		let mut parked = false;
		let mut narrowed = false;
		let mut revoked = false;
		for event in &self.history {
			match event {
				Narrow | Renew => {
					narrowed = *event == Narrow;
					let mut fresh = grant(if narrowed { "live/room" } else { "live" });
					// Even a fresh deadline cannot revive an already withdrawn credential.
					fresh.expires = Some(clock.wall() + lifetime);
					producer.as_ref().unwrap().update(fresh);
				}
				Revoke => {
					revoked = true;
					producer.take().unwrap().revoke(lease::Reason::Refused);
				}
				Expire => {
					clock.advance(lifetime).unwrap();
				}
				Poll => {
					let terminal = matches!(seen, Seen::Expired | Seen::Revoked);
					let expired = clock.wall() >= expires;
					if parked && !terminal {
						assert!(ready.0.load(Ordering::Relaxed), "parked refresh was never woken");
					}
					// A new waker each time, so a watcher still waking an older one looks parked.
					ready = Arc::default();
					// Refresh owns the armed credential futures across calls to ended().
					let result = std::pin::pin!(refresh.ended()).poll(&mut Context::from_waker(&ready.clone().into()));
					ready.0.store(false, Ordering::Relaxed);
					parked = result.is_pending();
					if terminal {
						assert!(
							result.is_pending() && refresh.credentials.is_empty(),
							"ended credential reopened"
						);
						continue;
					}
					if seen == Seen::Original {
						let verdict = gateway.as_mut().poll(&mut Context::from_waker(Waker::noop()));
						if expired {
							assert_eq!(verdict, Poll::Ready(lease::Reason::Expired), "{:?}", self.history);
						} else {
							assert_eq!(verdict.is_ready(), narrowed || revoked);
						}
					}
					if expired || revoked {
						let Poll::Ready(end) = result else {
							panic!("missed terminal verdict")
						};
						assert!(refresh.credentials.is_empty());
						seen = if expired {
							assert_eq!(end.reason(), lease::Reason::Expired);
							Seen::Expired
						} else {
							assert_eq!(end.reason(), lease::Reason::Refused);
							Seen::Revoked
						};
					} else {
						assert!(result.is_pending());
						let credential = refresh.credentials.iter().find(|(id, _)| *id == 0).unwrap().1;
						let expected = grant(if narrowed { "live/room" } else { "live" });
						assert_eq!(credential.grant, expected);
						for role in [None, Some(Role::Publisher), Some(Role::Subscriber)] {
							let scoped = credential.wire(role);
							assert_eq!(scoped.expires, Some(expires));
							assert_eq!(scoped.publish.is_empty(), role == Some(Role::Subscriber));
							assert_eq!(scoped.subscribe.is_empty(), role == Some(Role::Publisher));
							assert!(expected.publish.path.covers(&scoped.publish));
							assert!(expected.subscribe.path.covers(&scoped.subscribe));
						}
						if narrowed {
							seen = Seen::Narrower;
						}
					}
				}
			}
		}
		seen
	}
}

impl Machine for Watch {
	type Event = Event;

	fn step(&self, event: Event, cx: &mut klaw::Step<'_, Self>) -> Result<(), Disabled> {
		if self.history.last() == Some(&event)
			|| (event != Poll && self.saw(event))
			|| (event == Renew && !self.saw(Expire))
			|| (matches!(event, Narrow | Renew) && (self.saw(Revoke) || self.saw(Narrow) || self.saw(Renew)))
		{
			return Err(Disabled);
		}
		let next = cx.mutate();
		next.history.push(event);
		if event == Poll {
			let seen = RUNTIME.with_borrow(|rt| next.replay(&rt.upgrade().unwrap()));
			assert!(!next.ended() || next.seen == seen);
			next.seen = seen;
		}
		Ok(())
	}

	fn events(&self, out: &mut Vec<Event>) {
		out.extend([Expire, Renew, Narrow, Revoke, Poll]);
	}

	fn quiet(&self) -> Result<(), &'static str> {
		self.ended().then_some(()).ok_or("unobserved end")
	}
}

#[test]
fn lease_changes_propagate() {
	let runtime = Rc::new(
		tokio::runtime::Builder::new_current_thread()
			.enable_all()
			.start_paused(true)
			.build()
			.unwrap(),
	);
	kio::clock::Manual::new().install(runtime.handle());
	RUNTIME.set(Rc::downgrade(&runtime));
	let mut checker = klaw::checker(Watch::default());
	for (name, events, seen) in [
		("narrowed", &[Poll, Narrow, Poll][..], Seen::Narrower),
		(
			"expired after a revocation",
			&[Poll, Revoke, Poll, Expire, Poll],
			Seen::Revoked,
		),
		(
			"narrowed after an expiry",
			&[Poll, Expire, Poll, Narrow, Poll],
			Seen::Expired,
		),
		("revoked past a narrowing", &[Narrow, Revoke, Poll], Seen::Revoked),
		("expired once narrowed", &[Narrow, Poll, Expire, Poll], Seen::Expired),
		("expired past a narrowing", &[Expire, Narrow, Poll], Seen::Expired),
		("expired past a renewal", &[Poll, Expire, Renew, Poll], Seen::Expired),
	] {
		checker = checker.cover(name, move |s| s.history == events && s.seen == seen);
	}
	// Only a poll changes what the watcher saw, so one step away means the very next poll. A
	// terminal change therefore dominates whatever update is pending beside it.
	checker
		.properties(&[
			Property::can_reach_within(
				"refresh reaches watcher",
				1,
				|s: &Watch| s.saw(Narrow),
				|s| s.seen != Seen::Original,
			),
			Property::can_reach_within("revocation reaches watcher", 1, |s: &Watch| s.saw(Revoke), Watch::ended),
			Property::can_reach_within("expiry reaches watcher", 1, |s: &Watch| s.saw(Expire), Watch::ended),
		])
		.unwrap();
}
