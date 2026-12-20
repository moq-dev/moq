use super::super::Info;
use super::*;
use crate::frame::Frame;

/// An event as `+name`, `-name`, `~name` (finished), or `synced`, a datagram track's name
/// prefixed `d:`.
fn show(event: TracksEvent) -> String {
	let named = |kind: Kind, name: Arc<str>| match kind {
		Kind::Track => name.to_string(),
		Kind::Datagrams => format!("d:{name}"),
	};
	match event {
		TracksEvent::Added { name, info } => format!("+{}", named(info.kind(), name)),
		TracksEvent::Removed { kind, name } => format!("-{}", named(kind, name)),
		TracksEvent::Finished { kind, name } => format!("~{}", named(kind, name)),
		TracksEvent::Synced => "synced".into(),
	}
}

fn show_update(update: TracksUpdate) -> String {
	match update {
		TracksUpdate::Event(event) => show(event),
		TracksUpdate::Incomplete => "incomplete".into(),
	}
}

/// The next event as [`show`] has it, `end`, or `error: ..`; `None` while pending.
fn next(tracks: &mut Tracks) -> Option<String> {
	match tracks.poll_next(&kio::Waiter::noop()) {
		Poll::Pending => None,
		Poll::Ready(Ok(Some(event))) => Some(show(event)),
		Poll::Ready(Ok(None)) => Some("end".into()),
		Poll::Ready(Err(err)) => Some(format!("error: {err}")),
	}
}

/// Every event ready now, through the end of the listing.
/// A waker that looks the broadcast up again, as an inline executor polling its task would.
struct Reenter {
	consumer: crate::broadcast::Consumer,
	woken: std::sync::atomic::AtomicBool,
}

impl Reenter {
	fn new(consumer: &crate::broadcast::Consumer) -> Arc<Self> {
		Arc::new(Self {
			consumer: consumer.clone(),
			woken: false.into(),
		})
	}

	fn waiter(self: &Arc<Self>) -> kio::Waiter {
		kio::Waiter::new(std::task::Waker::from(self.clone()))
	}

	fn woken(&self) -> bool {
		self.woken.load(std::sync::atomic::Ordering::SeqCst)
	}
}

impl std::task::Wake for Reenter {
	fn wake(self: Arc<Self>) {
		let _ = self.consumer.track("other");
		self.woken.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

fn drain(tracks: &mut Tracks) -> Vec<String> {
	let mut events = Vec::new();
	while let Some(event) = next(tracks) {
		let end = event == "end" || event.starts_with("error");
		events.push(event);
		if end {
			break;
		}
	}
	events
}

fn pending(tracks: &Tracks) -> usize {
	tracks.queue.read().pending.len()
}

const NONE: [&str; 0] = [];

/// A removal re-added after SYNCED was owed still lets the changes queued behind it out first.
#[test]
fn a_readd_after_sync_keeps_synced_behind_queued_changes() {
	let key = |name: &str| (Kind::Track, Arc::from(name));
	let info = || Listed::Track(track::Info::default());
	let mut queue = Queue::default();
	queue.remove(&key("a"), false);
	queue.add(key("b"), info());
	queue.sync();
	// Churn coalesces in place, so it owes SYNCED nothing extra.
	for _ in 0..3 {
		queue.add(key("a"), info());
		queue.remove(&key("a"), false);
	}
	queue.add(key("a"), info());
	let mut events = Vec::new();
	while queue.is_ready() {
		events.push(show_update(queue.next().unwrap().unwrap()));
	}
	assert_eq!(events, ["-a", "+a", "+b", "synced"]);
}

/// Re-adds of tracks the reader saw, queued after SYNCED was owed, never postpone it.
#[test]
fn readds_after_sync_never_postpone_synced() {
	let key = |name: &str| (Kind::Track, Arc::from(name));
	let info = || Listed::Track(track::Info::default());
	let mut queue = Queue::default();
	queue.sync();
	let mut events = Vec::new();
	// An order that kept a re-add ahead of a counted SYNCED forever.
	for name in ["a", "b", "a", "a", "b", "b", "a", "a"] {
		if events.iter().any(|event| event == "synced") {
			break;
		}
		queue.remove(&key(name), false);
		queue.add(key(name), info());
		events.push(show_update(queue.next().unwrap().unwrap()));
	}
	assert_eq!(events, ["synced"]);
}

/// Under random churn and reads, the reader's view stays consistent, SYNCED follows every
/// track listed throughout since the sync within two reads per change then queued, and a
/// drained reader sees exactly the live set.
#[test]
fn random_churn_keeps_synced_complete_and_prompt() {
	use rand::{RngExt, SeedableRng};
	use std::collections::BTreeSet;

	let key = |name: &str| (Kind::Track, Arc::from(name));
	let info = || Listed::Track(track::Info::default());
	for seed in 0..256u64 {
		let mut rng = rand::rngs::StdRng::seed_from_u64(seed);
		let mut queue = Queue::default();
		let mut live = BTreeSet::new();
		let mut seen = BTreeSet::new();
		// Tracks listed throughout since the sync, and the reads SYNCED may still take.
		let mut owed: Option<(BTreeSet<String>, usize)> = None;
		let mut sent = false;
		let read = |queue: &mut Queue,
		            seen: &mut BTreeSet<String>,
		            owed: &mut Option<(BTreeSet<String>, usize)>,
		            sent: &mut bool| {
			let event = show_update(queue.next().unwrap().unwrap());
			if event == "synced" {
				let (throughout, _) = owed.take().expect("SYNCED before the listing synced");
				assert!(
					throughout.is_subset(seen),
					"seed {seed}: {throughout:?} unseen at SYNCED"
				);
				*sent = true;
				return;
			}
			if let Some((_, left)) = owed {
				*left = left
					.checked_sub(1)
					.unwrap_or_else(|| panic!("seed {seed}: SYNCED postponed"));
			}
			let name = event[1..].to_string();
			match &event[..1] {
				"+" => assert!(seen.insert(name), "seed {seed}: added twice"),
				_ => assert!(seen.remove(&name), "seed {seed}: removed unseen"),
			}
		};
		for _ in 0..200 {
			match rng.random_range(0..10) {
				0..5 => {
					let name = format!("t{}", rng.random_range(0..6));
					if live.remove(&name) {
						queue.remove(&key(&name), false);
						if let Some((throughout, _)) = &mut owed {
							throughout.remove(&name);
						}
					} else {
						queue.add(key(&name), info());
						live.insert(name);
					}
				}
				5 if owed.is_none() && !sent => {
					queue.sync();
					owed = Some((live.clone(), 2 * queue.pending.len()));
				}
				_ if queue.is_ready() => read(&mut queue, &mut seen, &mut owed, &mut sent),
				_ => {}
			}
		}
		if !sent {
			queue.sync();
			owed.get_or_insert_with(|| (live.clone(), 2 * queue.pending.len()));
		}
		while queue.is_ready() {
			read(&mut queue, &mut seen, &mut owed, &mut sent);
		}
		assert!(sent, "seed {seed}: never synced");
		assert_eq!(seen, live, "seed {seed}: drained view differs");
	}
}

#[test]
fn tracks_present_arrive_before_synced() {
	let broadcast = Info::new().produce();
	let _a = broadcast.create_track("a", None).unwrap();
	let _b = broadcast.create_track("b", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "+b", "synced"]);
}

#[test]
fn an_empty_listing_syncs_at_once() {
	let broadcast = Info::new().produce();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["synced"]);
	let _a = broadcast.create_track("a", None).unwrap();
	assert_eq!(drain(&mut tracks), ["+a"]);
}

/// A datagram track the producer creates is listed with its info until it ends, finished
/// or not.
#[test]
fn a_datagram_track_is_listed_until_it_ends() {
	let broadcast = Info::new().produce();
	let early = broadcast
		.create_datagrams("early", datagram::Info::default().with_priority(4))
		.unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	let Poll::Ready(Ok(Some(TracksEvent::Added {
		info: Listed::Datagrams(info),
		..
	}))) = tracks.poll_next(&kio::Waiter::noop())
	else {
		panic!("expected the datagram track");
	};
	assert_eq!(info.priority, 4);
	assert_eq!(drain(&mut tracks), ["synced"]);

	let late = broadcast.create_datagrams("late", Default::default()).unwrap();
	let gone = broadcast.create_datagrams("gone", Default::default()).unwrap();
	assert_eq!(drain(&mut tracks), ["+d:late", "+d:gone"]);
	let clone = early.clone();
	early.finish();
	drop(clone);
	late.abort(Error::Stream(crate::StreamError::Cancel));
	drop(gone);
	assert_eq!(drain(&mut tracks), ["~d:early", "-d:late", "-d:gone"]);

	// A name ended is free for a new track, listed afresh.
	let _early = broadcast.create_datagrams("early", Default::default()).unwrap();
	assert_eq!(drain(&mut tracks), ["+d:early"]);
}

/// A track of groups and a datagram track of one name are listed apart, and each leaves
/// on its own.
#[test]
fn the_two_kinds_of_a_name_are_listed_apart() {
	let broadcast = Info::new().produce();
	let track = broadcast.create_track("a", None).unwrap();
	let datagrams = broadcast.create_datagrams("a", Default::default()).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "+d:a", "synced"]);
	drop(track);
	assert_eq!(drain(&mut tracks), ["-a"]);
	datagrams.finish();
	assert_eq!(drain(&mut tracks), ["~d:a"]);

	let lister = broadcast.requests().lister().unwrap();
	lister.add("b", track::Info::default()).unwrap();
	lister.add("b", datagram::Info::default()).unwrap();
	assert!(matches!(
		lister.add("b", datagram::Info::default()),
		Err(Error::Duplicate)
	));
	lister.synced();
	assert_eq!(drain(&mut tracks), ["+b", "+d:b"]);
	lister.finish(Kind::Datagrams, "b").unwrap();
	assert!(matches!(
		lister.remove(Kind::Datagrams, "b"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	lister.remove(Kind::Track, "b").unwrap();
	assert_eq!(drain(&mut tracks), ["~d:b", "-b"]);
}

/// Dropping a listed track's producer wakes a listing reader once the broadcast unlocks,
/// so an inline executor can look the broadcast up again from the wake.
#[test]
fn unlisting_wakes_a_reader_after_unlocking() {
	let broadcast = Info::new().produce();
	let consumer = broadcast.consume();
	let mut tracks = consumer.tracks().unwrap();
	let track = broadcast.create_track("a", track::Info::timed()).unwrap();
	assert_eq!(drain(&mut tracks), ["synced", "+a"]);

	let reenter = Reenter::new(&consumer);
	let waiter = reenter.waiter();
	assert!(tracks.poll_next(&waiter).is_pending());
	drop(track);
	assert!(reenter.woken());
}

/// A datagram track a consumer asked for and a handler served is not in the inventory,
/// as a track served on request is not.
#[test]
fn a_datagram_track_served_on_request_is_never_listed() {
	let broadcast = Info::new().produce();
	let mut requests = broadcast.requests().datagrams();
	let consumer = broadcast.consume();
	let mut tracks = consumer.tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["synced"]);
	let _reader = consumer.datagrams("x").unwrap();
	let Poll::Ready(Ok(request)) = requests.poll_requested(&kio::Waiter::noop()) else {
		panic!("expected the request");
	};
	let _x = request.accept(Default::default());
	assert_eq!(drain(&mut tracks), NONE);
}

/// Creating a datagram track a consumer already asked for serves that consumer, and lists it.
#[test]
fn a_created_datagram_track_lists_though_it_was_asked_for() {
	let broadcast = Info::new().produce();
	let _requests = broadcast.requests().datagrams();
	let consumer = broadcast.consume();
	let mut tracks = consumer.tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["synced"]);
	let _reader = consumer.datagrams("x").unwrap();
	let x = broadcast.create_datagrams("x", Default::default()).unwrap();
	assert_eq!(drain(&mut tracks), ["+d:x"]);
	drop(x);
	assert_eq!(drain(&mut tracks), ["-d:x"]);
}

#[test]
fn a_listed_track_reports_its_info() {
	let broadcast = Info::new().produce();
	let _a = broadcast
		.create_track("a", track::Info::default().with_priority(9))
		.unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	let Poll::Ready(Ok(Some(TracksEvent::Added {
		info: Listed::Track(info),
		..
	}))) = tracks.poll_next(&kio::Waiter::noop())
	else {
		panic!("expected the track");
	};
	assert_eq!(info.priority, 9);
}

#[test]
fn a_track_leaving_the_table_is_removed() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let b = broadcast.create_track("b", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "+b", "synced"]);
	drop(a);
	b.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	assert_eq!(drain(&mut tracks), ["-a", "-b"]);
}

/// A track dropped unfinished stays listed while its fill handler still serves its history.
#[test]
fn a_dropped_track_is_listed_while_its_history_is_served() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let fills = a.requests();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "synced"]);
	drop(a);
	assert_eq!(drain(&mut tracks), NONE);
	drop(fills);
	assert_eq!(drain(&mut tracks), ["-a"]);
}

/// A track whose producer declared its end leaves as finished; one dropped or aborted
/// without an end leaves unfinished.
#[test]
fn a_removal_says_whether_the_track_finished() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let b = broadcast.create_track("b", None).unwrap();
	let c = broadcast.create_track("c", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "+b", "+c", "synced"]);
	let a = a.finish().unwrap();
	drop(a);
	drop(b);
	let c = c.finish().unwrap();
	c.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	assert_eq!(drain(&mut tracks), ["~a", "-b", "-c"]);
}

/// A finished track listed again under its name is still reported as having finished
/// first, and the re-add follows.
#[test]
fn a_finished_track_listed_again_collapses_in_place() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "synced"]);
	let a = a.finish().unwrap();
	drop(a);
	let _a = broadcast.create_track("a", None).unwrap();
	assert_eq!(pending(&tracks), 1, "the removal and re-add collapse");
	assert_eq!(drain(&mut tracks), ["~a", "+a"]);
}

/// A handler's answer reports each track as its upstream ended it.
#[test]
fn a_lister_finishes_or_removes_a_track() {
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	lister.add("up", track::Info::default()).unwrap();
	lister.add("gone", track::Info::default()).unwrap();
	lister.synced();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+up", "+gone", "synced"]);
	lister.finish(Kind::Track, "up").unwrap();
	lister.remove(Kind::Track, "gone").unwrap();
	assert_eq!(drain(&mut tracks), ["~up", "-gone"]);
	assert!(matches!(
		lister.finish(Kind::Track, "up"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
}

/// A clean end reports each track that left before it, and how, but not one the reader
/// never saw; an error ends at once.
#[test]
fn a_clean_end_follows_the_removals_before_it() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let b = broadcast.create_track("b", None).unwrap();
	let live = broadcast.create_track("live", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "+b", "+live", "synced"]);
	let a = a.finish().unwrap();
	drop(a);
	drop(b);
	let _unseen = broadcast.create_track("unseen", None).unwrap();
	let _live = live.finish().unwrap();
	broadcast.close();
	assert_eq!(drain(&mut tracks), ["~a", "-b", "~live", "end"]);

	// The producer's finished track is what a handler's answer of its name served.
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	lister.add("a", track::Info::default()).unwrap();
	lister.synced();
	let a = broadcast.create_track("a", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "synced"]);
	let _a = a.finish().unwrap();
	broadcast.close();
	assert_eq!(drain(&mut tracks), ["~a", "end"]);

	// A handler's end is clean too, and its abort is not.
	for abort in [false, true] {
		let broadcast = Info::new().produce();
		let lister = broadcast.requests().lister().unwrap();
		lister.add("up", track::Info::default()).unwrap();
		lister.synced();
		let mut tracks = broadcast.consume().tracks().unwrap();
		assert_eq!(drain(&mut tracks), ["+up", "synced"]);
		lister.finish(Kind::Track, "up").unwrap();
		match abort {
			true => {
				lister.abort(Error::Stream(crate::StreamError::Cancel));
				assert_eq!(
					drain(&mut tracks),
					[format!("error: {}", Error::Stream(crate::StreamError::Cancel))]
				);
			}
			false => {
				lister.end();
				assert_eq!(drain(&mut tracks), ["~up", "end"]);
			}
		}
	}
}

#[test]
fn a_recreated_track_is_removed_before_it_is_added_again() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "synced"]);
	drop(a);
	let _a = broadcast.create_track("a", None).unwrap();
	assert_eq!(pending(&tracks), 1, "the removal and re-add collapse");
	assert_eq!(drain(&mut tracks), ["-a", "+a"]);
}

#[test]
fn a_reserved_track_is_listed_once_accepted() {
	let broadcast = Info::new().produce();
	let request = broadcast.reserve_track("a").unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["synced"]);
	let a = request.accept(None);
	assert_eq!(drain(&mut tracks), ["+a"]);
	drop(a);
	assert_eq!(drain(&mut tracks), ["-a"]);
}

/// A reservation that is never listed is still read by anyone who names it.
#[test]
fn an_unlisted_track_is_read_by_name_but_never_listed() {
	let broadcast = Info::new().produce();
	let consumer = broadcast.consume();
	let mut tracks = consumer.tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["synced"]);
	let request = broadcast.reserve_unlisted_track("a").unwrap();
	let a = request.accept(None);
	let mut group = a.append_empty(crate::Timestamp::unscaled(0)).unwrap();
	group
		.write_frame(Frame::new(crate::Timestamp::unscaled(0), vec![7]))
		.unwrap();
	group.finish().unwrap();

	let waiter = kio::Waiter::noop();
	let Poll::Ready(Ok(mut reader)) = consumer.track("a").unwrap().subscribe(None).poll_ok(&waiter) else {
		panic!("the track is read by name");
	};
	let Poll::Ready(Ok(Some(mut group))) = reader.poll_recv_group(&waiter) else {
		panic!("expected the group");
	};
	let Poll::Ready(Ok(Some(frame))) = group.poll_read_frame(&waiter) else {
		panic!("expected the frame");
	};
	assert_eq!(&frame.payload[..], [7]);
	drop(a);
	assert_eq!(drain(&mut tracks), NONE);
}

#[test]
fn a_staged_track_is_listed_until_dropped_uncommitted() {
	let broadcast = Info::new().produce();
	let request = broadcast.reserve_track("a").unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["synced"]);
	let staged = request.stage(None);
	assert_eq!(drain(&mut tracks), ["+a"]);
	drop(staged);
	assert_eq!(drain(&mut tracks), ["-a"]);
}

#[test]
fn a_track_served_on_request_is_never_listed() {
	let broadcast = Info::new().produce();
	let mut dynamic = broadcast.requests();
	let consumer = broadcast.consume();
	let mut tracks = consumer.tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["synced"]);
	// Listing asks the handler for nothing.
	dynamic.assert_no_request();

	let _resolved = consumer
		.resolve_track(&"x".into(), crate::model::track::Read::Info)
		.unwrap();
	let _x = dynamic.assert_request().accept(None);
	assert_eq!(drain(&mut tracks), NONE);
}

#[test]
fn an_initial_track_removed_before_it_is_read_is_omitted() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let _b = broadcast.create_track("b", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	drop(a);
	assert_eq!(drain(&mut tracks), ["+b", "synced"]);
}

#[test]
fn churn_never_postpones_synced() {
	let broadcast = Info::new().produce();
	let _a = broadcast.create_track("a", None).unwrap();
	let _b = broadcast.create_track("b", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	// New names keep arriving faster than the reader drains them.
	let _c = broadcast.create_track("c", None).unwrap();
	assert_eq!(next(&mut tracks).as_deref(), Some("+a"));
	let _d = broadcast.create_track("d", None).unwrap();
	assert_eq!(next(&mut tracks).as_deref(), Some("+b"));
	let _e = broadcast.create_track("e", None).unwrap();
	assert_eq!(drain(&mut tracks), ["synced", "+c", "+d", "+e"]);
}

/// A track removed before it was read owes SYNCED nothing, and a later change follows it.
#[test]
fn a_cancelled_track_owes_synced_nothing() {
	let broadcast = Info::new().produce();
	let a = broadcast.create_track("a", None).unwrap();
	let _b = broadcast.create_track("b", None).unwrap();
	let c = broadcast.create_track("c", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(next(&mut tracks).as_deref(), Some("+a"));
	drop(a);
	drop(c);
	assert_eq!(drain(&mut tracks), ["+b", "synced", "-a"]);
}

#[test]
fn a_stalled_reader_holds_one_change_per_name() {
	let broadcast = Info::new().produce();
	let seen = broadcast.create_track("seen", None).unwrap();
	let _stay = broadcast.create_track("stay", None).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+seen", "+stay", "synced"]);
	drop(seen);
	for round in 0..1000 {
		let churn = broadcast.create_track(format!("churn{round}"), None).unwrap();
		let seen = broadcast.create_track("seen", None).unwrap();
		drop(churn);
		drop(seen);
		assert!(pending(&tracks) <= 2, "round {round}: {}", pending(&tracks));
	}
	assert_eq!(drain(&mut tracks), ["-seen"]);
}

#[test]
fn the_broadcast_ending_ends_the_listing() {
	let broadcast = Info::new().produce();
	let _a = broadcast.create_track("a", None).unwrap();
	let consumer = broadcast.consume();
	let mut tracks = consumer.tracks().unwrap();
	broadcast.close();
	assert_eq!(drain(&mut tracks), ["end"]);
	assert!(matches!(
		consumer.tracks(),
		Err(Error::Stream(crate::StreamError::Unroutable))
	));
}

#[test]
fn readers_wait_for_the_lister_to_sync() {
	let broadcast = Info::new().produce();
	let _own = broadcast.create_track("own", None).unwrap();
	let lister = broadcast.requests().lister().unwrap();
	let waiter = kio::Waiter::noop();
	assert!(lister.poll_wanted(&waiter).is_pending());

	let mut tracks = broadcast.consume().tracks().unwrap();
	assert!(matches!(lister.poll_wanted(&waiter), Poll::Ready(Ok(()))));
	assert_eq!(drain(&mut tracks), ["+own"], "not synced until the lister says so");
	lister.add("up", track::Info::default()).unwrap();
	assert!(matches!(
		lister.add("up", track::Info::default()),
		Err(Error::Duplicate)
	));
	lister.synced();
	assert_eq!(drain(&mut tracks), ["+up", "synced"]);

	lister.remove(Kind::Track, "up").unwrap();
	assert!(matches!(
		lister.remove(Kind::Track, "up"),
		Err(Error::Stream(crate::StreamError::NotFound))
	));
	assert_eq!(drain(&mut tracks), ["-up"]);

	assert!(lister.poll_unwanted(&waiter).is_pending());
	drop(tracks);
	assert!(matches!(lister.poll_unwanted(&waiter), Poll::Ready(Ok(()))));
}

#[test]
fn a_name_listed_by_both_is_reported_once() {
	let broadcast = Info::new().produce();
	let own = broadcast.create_track("a", None).unwrap();
	let lister = broadcast.requests().lister().unwrap();
	lister.add("a", track::Info::default()).unwrap();
	lister.synced();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+a", "synced"]);
	drop(own);
	assert_eq!(drain(&mut tracks), NONE, "still answered");
	lister.remove(Kind::Track, "a").unwrap();
	assert_eq!(drain(&mut tracks), ["-a"]);
}

#[test]
fn an_aborted_answer_fails_its_readers_and_a_later_reader_asks_again() {
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	let waiter = kio::Waiter::noop();
	let mut tracks = broadcast.consume().tracks().unwrap();
	lister.add("up", track::Info::default()).unwrap();
	lister.abort(Error::Stream(crate::StreamError::NotFound));
	assert_eq!(
		drain(&mut tracks),
		[format!("error: {}", Error::Stream(crate::StreamError::NotFound))]
	);
	assert!(
		matches!(lister.poll_unwanted(&waiter), Poll::Ready(Ok(()))),
		"a failed reader is not demand"
	);

	let mut again = broadcast.consume().tracks().unwrap();
	assert!(matches!(lister.poll_wanted(&waiter), Poll::Ready(Ok(()))));
	assert_eq!(drain(&mut again), NONE, "a fresh answer");
	lister.synced();
	assert_eq!(drain(&mut again), ["synced"]);
	drop(tracks);
	assert!(
		lister.poll_unwanted(&waiter).is_pending(),
		"a failed reader releases nothing"
	);
}

#[test]
fn a_dropped_lister_withdraws_its_answer_and_syncs() {
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	lister.add("up", track::Info::default()).unwrap();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(drain(&mut tracks), ["+up"]);
	drop(lister);
	assert_eq!(drain(&mut tracks), ["-up", "synced"]);
}

/// An owner holds one listing per broadcast: its newer listing ends the older, while
/// other owners and other broadcasts keep theirs.
#[test]
fn an_owner_lists_each_broadcast_once() {
	let broadcast = Info::new().produce();
	let other = Info::new().produce();
	let _a = broadcast.create_track("a", None).unwrap();
	let owner = Owner::new();

	let mut older = broadcast.consume().tracks_as(owner).unwrap();
	let mut elsewhere = other.consume().tracks_as(owner).unwrap();
	let mut stranger = broadcast.consume().tracks_as(Owner::new()).unwrap();
	let mut newer = broadcast.consume().tracks_as(owner).unwrap();
	assert_eq!(
		drain(&mut older),
		[format!("error: {}", Error::Stream(crate::StreamError::Cancel))]
	);
	assert_eq!(drain(&mut newer), ["+a", "synced"]);
	assert_eq!(
		drain(&mut elsewhere),
		["synced"],
		"another broadcast is its own listing"
	);
	assert_eq!(
		drain(&mut stranger),
		["+a", "synced"],
		"another owner keeps its listing"
	);

	// The replaced reader leaving releases nothing of the newer one's.
	drop(older);
	let _b = broadcast.create_track("b", None).unwrap();
	assert_eq!(drain(&mut newer), ["+b"]);
	assert_eq!(broadcast.state.lock().listing.readers.values().count(), 2);
	drop(newer);
	assert_eq!(broadcast.state.lock().listing.readers.values().count(), 1);
	assert!(
		broadcast.state.lock().listing.owners.len() == 1,
		"the stranger's entry stays"
	);
}

/// A producer's track replaced under a name the handler also lists never stopped
/// being listed, so readers see nothing.
#[test]
fn an_answered_name_survives_its_own_track_being_replaced() {
	let mut listing = ListingState::default();
	let first = listing.list_own("a".into(), track::Info::default().into());
	listing.answer_add("a".into(), track::Info::default().into()).unwrap();
	let (queue, _) = listing.read(None);
	assert!(matches!(
		queue.lock().next(),
		Ok(Some(TracksUpdate::Event(TracksEvent::Added { .. })))
	));
	// The new track of the name lists before the earlier one unlists.
	listing.list_own("a".into(), track::Info::default().into());
	listing.unlist_own(&(Kind::Track, "a".into()), first, false);
	assert!(queue.lock().pending.is_empty(), "the name never stopped being listed");
}

/// One answer per broadcast: a second handler's answer would share the first's sync
/// and outlive the handler that gave it.
#[test]
fn a_broadcast_has_one_lister() {
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	assert!(matches!(broadcast.requests().lister(), Err(Error::Duplicate)));
	drop(lister);
	broadcast.requests().lister().expect("the first lister left");
}

#[test]
fn an_ended_answer_ends_its_readers_and_a_later_reader_asks_again() {
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	let waiter = kio::Waiter::noop();
	let mut tracks = broadcast.consume().tracks().unwrap();
	lister.add("up", track::Info::default()).unwrap();
	lister.synced();
	assert_eq!(drain(&mut tracks), ["+up", "synced"]);
	lister.end();
	assert_eq!(drain(&mut tracks), ["end"]);
	assert!(matches!(lister.poll_unwanted(&waiter), Poll::Ready(Ok(()))));

	let mut again = broadcast.consume().tracks().unwrap();
	assert!(matches!(lister.poll_wanted(&waiter), Poll::Ready(Ok(()))));
	assert_eq!(drain(&mut again), NONE, "the finished answer was withdrawn");
}

#[test]
fn a_cleared_answer_unsyncs_a_reader_still_waiting() {
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	let _a = broadcast.create_track("a", None).unwrap();
	let _b = broadcast.create_track("b", None).unwrap();
	lister.synced();
	let mut tracks = broadcast.consume().tracks().unwrap();
	assert_eq!(next(&mut tracks).as_deref(), Some("+a"));
	lister.clear();
	assert_eq!(drain(&mut tracks), ["+b"], "the answer restarted");
	lister.synced();
	assert_eq!(drain(&mut tracks), ["synced"]);
}

#[test]
fn a_lister_sees_the_broadcast_end() {
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	broadcast.close();
	assert!(matches!(
		lister.poll_wanted(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Closed))
	));
	assert!(matches!(lister.add("a", track::Info::default()), Err(Error::Closed)));
}

#[test]
fn stalled_readers_see_one_loss_before_reconciliation() {
	fn unwind_safe<T: std::panic::UnwindSafe + std::panic::RefUnwindSafe>() {}
	unwind_safe::<Tracks>();
	unwind_safe::<TracksEvent>();
	let broadcast = Info::new().produce();
	let lister = broadcast.requests().lister().unwrap();
	let mut updates = broadcast.consume().tracks().unwrap();
	let mut legacy = broadcast.consume().tracks().unwrap();
	let read = |reader: &mut Tracks| match reader.poll_next_update(&kio::Waiter::noop()) {
		Poll::Ready(Ok(Some(TracksUpdate::Event(event)))) => show(event),
		Poll::Ready(Ok(Some(TracksUpdate::Incomplete))) => "incomplete".into(),
		other => panic!("expected an update, got {other:?}"),
	};
	lister.synced();
	assert_eq!(read(&mut updates), "synced");
	assert_eq!(drain(&mut legacy), ["synced"]);
	for _ in 0..3 {
		lister.unsync();
		lister.synced();
	}
	lister.unsync();
	lister.add("a", track::Info::default()).unwrap();
	lister.synced();
	lister.add("b", track::Info::default()).unwrap();
	for expected in ["incomplete", "+a", "synced", "+b"] {
		assert_eq!(read(&mut updates), expected);
	}
	assert_eq!(drain(&mut legacy), ["+a", "+b"]);
	lister.unsync();
	lister.abort(Error::Stream(crate::StreamError::Unauthorized));
	assert!(matches!(
		updates.poll_next_update(&kio::Waiter::noop()),
		Poll::Ready(Err(Error::Stream(crate::StreamError::Unauthorized)))
	));
}

#[path = "lifecycle_model.rs"]
mod lifecycle_model;
