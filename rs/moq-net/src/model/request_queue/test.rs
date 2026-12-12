use super::*;

#[test]
fn insert_gated_on_handlers() {
	let mut requests = RequestQueue::<u64, &str>::default();
	assert_eq!(requests.insert(1, "a"), Err("a"));

	requests.add_handler();
	assert!(requests.insert(1, "a").is_ok());
	assert_eq!(requests.pop(), Some(1));
	assert_eq!(requests.pop(), None);

	assert!(requests.remove_handler());
	assert_eq!(requests.insert(2, "b"), Err("b"));
}

#[test]
fn popped_stays_joinable_until_removed() {
	let mut requests = RequestQueue::<u64, &str>::default();
	requests.add_handler();
	assert!(requests.insert(1, "a").is_ok());

	// Popping hands the request to a handler, which leaves it joinable: a later
	// caller wanting the same key shares its result rather than queuing a second.
	assert_eq!(requests.pop(), Some(1));
	assert_eq!(requests.join(&1), Some(&mut "a"));
	assert!(!requests.has_queued());

	assert_eq!(requests.remove(&1), Some("a"));
	assert!(requests.is_empty());
}

#[test]
fn remove_if_guards_identity() {
	let mut requests = RequestQueue::<u64, &str>::default();
	requests.add_handler();
	assert!(requests.insert(1, "old").is_ok());

	// A stale owner (matching "old") must not clobber the newer entry.
	*requests.join(&1).unwrap() = "new";
	assert_eq!(requests.remove_if(&1, |v| *v == "old"), None);
	assert_eq!(requests.remove_if(&1, |v| *v == "new"), Some("new"));
	// Still queued, so the removal also purged its queue entry.
	assert!(!requests.has_queued());
}

#[test]
fn take_after_pop_keeps_the_queue_order() {
	let mut requests = RequestQueue::<u64, &str>::default();
	requests.add_handler();
	for (key, value) in [(1, "a"), (2, "b"), (3, "c")] {
		assert!(requests.insert(key, value).is_ok());
	}
	assert_eq!(requests.pop(), Some(1));
	assert_eq!(requests.take(&1), Some("a"));
	assert_eq!(requests.take(&2), Some("b"));
	assert_eq!(requests.pop(), Some(3));
	assert_eq!(requests.pop(), None);
}

#[test]
fn drain_queued_spares_popped() {
	let mut requests = RequestQueue::<u64, &str>::default();
	requests.add_handler();
	assert!(requests.insert(1, "handed out").is_ok());
	assert!(requests.insert(2, "queued").is_ok());
	assert_eq!(requests.pop(), Some(1));

	assert!(requests.remove_handler());
	assert_eq!(requests.drain_queued(), vec!["queued"]);

	// The handed-out request is still pending, owned by its handler.
	assert_eq!(requests.get(&1), Some(&"handed out"));
	assert!(!requests.has_queued());
}
