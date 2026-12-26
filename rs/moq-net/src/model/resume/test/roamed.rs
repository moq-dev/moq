//! A replaced route that goes silent without closing: the track ends once the serving route
//! accounts for every key, not once the silent one closes.

use super::*;

/// A copy whose wire names every start, as a lite-07 session's does, so a gap on it never folds.
/// Its groups land as a fetch's do: the session names no skip for the keys inside one.
fn proven_copy() -> track::Producer {
	let copy = received_copy();
	copy.proven();
	copy
}

fn open(copy: &track::Producer, key: u64) -> group::Producer {
	let mut group = copy.create_empty(group::Info { start: key }).unwrap();
	group.write_frame(Frame::new(ts(key), b"x".as_ref())).unwrap();
	group
}

fn land(copy: &track::Producer, key: u64, end: u64) {
	open(copy, key).finish_at(end).unwrap();
}

/// A reader that took groups 10 and 40 from a copy that lost 20, then moved to a new copy. Nothing
/// says what came before 10, and nothing waits for it.
fn roam() -> (Producer, track::Producer, track::Producer, track::Subscriber) {
	let routes = Producer::new();
	let logical = logical(&routes);
	let old = proven_copy();
	routes.serve(old.consume());
	let mut sub = history(&logical);
	land(&old, 10, 20);
	assert_eq!(recv(&mut sub).start, 10);
	land(&old, 40, 60);
	assert_eq!(recv(&mut sub).start, 40);
	let new = proven_copy();
	routes.serve(new.consume());
	assert!(sub.poll_recv_group(&kio::Waiter::noop()).is_pending());
	(routes, old, new, sub)
}

/// The starts of every group ready now.
fn drain(sub: &mut track::Subscriber) -> Vec<u64> {
	let mut starts = Vec::new();
	while let Poll::Ready(Ok(Some(group))) = sub.poll_recv_group(&kio::Waiter::noop()) {
		starts.push(group.start);
	}
	starts.sort_unstable();
	starts
}

fn ended(sub: &mut track::Subscriber, waiter: &kio::Waiter) -> bool {
	matches!(sub.poll_recv_group(waiter), Poll::Ready(Ok(None)))
}

/// A group still open when the track finishes settles its keys as it ends, which wakes the read.
#[test]
fn a_group_ending_late_settles_the_keys_it_spans() {
	let (_routes, _old, new, mut sub) = roam();
	let late = open(&new, 20);
	land(&new, 40, 60);
	land(&new, 60, 80);
	let _finished = new.finish().unwrap();
	assert_eq!(drain(&mut sub), [20, 60]);
	let wake = Arc::new(Wake::default());
	let waiter = kio::Waiter::new(wake.clone().into());
	assert!(!ended(&mut sub, &waiter));
	wake.0.store(false, std::sync::atomic::Ordering::Relaxed);
	late.finish_at(40).unwrap();
	assert!(wake.0.load(std::sync::atomic::Ordering::Relaxed));
	assert!(ended(&mut sub, &kio::Waiter::noop()));
}

/// A route lacking a group proves nothing about the route it replaced: the late group arrives,
/// and the track ends after it.
#[test]
fn a_late_group_on_the_old_route_still_arrives() {
	let (_routes, old, new, mut sub) = roam();
	land(&new, 40, 60);
	land(&new, 60, 80);
	let _finished = new.finish().unwrap();
	assert_eq!(recv(&mut sub).start, 60);
	assert!(!ended(&mut sub, &kio::Waiter::noop()));
	land(&old, 20, 40);
	assert_eq!(recv(&mut sub).start, 20);
	assert!(ended(&mut sub, &kio::Waiter::noop()));
}
