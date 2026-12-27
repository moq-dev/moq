//! A live copy whose publisher retracts the group its answers placed a time start at.

use super::*;

/// The time every range here asks from.
const TIME: u64 = 1_500;

/// A lite-07 copy's serve loop, polled by hand between the messages its publisher sends.
struct Copy {
	h: Harness,
	serving: ServeLoop,
	track: crate::track::Consumer,
}

impl Copy {
	fn new() -> Self {
		let h = Harness::new(Version::Lite07);
		let request = h._broadcast.reserve_track("video").unwrap();
		let serving = ServeLoop::new(&h.serve, request, track::Info::timed());
		let track = h._broadcast.consume().track("video").unwrap();
		Self { h, serving, track }
	}

	fn run(&mut self) {
		assert!(self.serving.poll(&self.h.serve, &kio::Waiter::noop()).is_pending());
	}

	/// A reader from [`TIME`] through `end`, waiting on where it starts.
	async fn seek(&mut self, end: Option<u64>, priority: i8) -> track::Ordered {
		let range = track::Range {
			start: track::Start::Time(TIME),
			end,
			..Default::default()
		};
		let subscription = Subscription::default().with_ranges([range]).with_max(None);
		let reader = self.track.subscribe(subscription.prioritized(priority)).await.unwrap();
		self.run();
		reader.ordered()
	}

	/// The Range IDs still waiting on their SUBSCRIBE_START.
	fn unanswered(&self) -> Vec<u64> {
		let Sub::Active(active) = &self.serving.sub else {
			panic!("no subscription is open");
		};
		(active.live.iter().map(|(id, _)| id))
			.filter(|id| !active.starts.contains_key(id))
			.collect()
	}

	/// The publisher starts range `id` at `group`, while its largest is group 2000.
	fn answer(&mut self, id: u64, group: u64) {
		let start = lite::SubscribeStart {
			id,
			start: Some(group),
			largest: lite::Edge::Largest(lite::Largest {
				position: Position::group(2_000),
				ended: false,
			}),
		};
		let moved = self.serving.record_start(&self.h.serve, &start).unwrap();
		(self.serving.apply_starts(&self.h.serve, start.largest, moved)).unwrap();
	}

	/// Group `key` starts arriving, its first frame in.
	fn open(&self, key: u64) -> group::Producer {
		let mut group = self.serving.serving.create_empty(group::Info { start: key }).unwrap();
		(group.write_frame(Frame::new(crate::Timestamp::from_millis(key).unwrap(), &b"x"[..]))).unwrap();
		group
	}

	/// The publisher resets group `key` as skipped.
	fn retract(&self, key: u64) {
		self.serving.serving.skip_groups(key..key + 1);
	}
}

/// With no room left for another skip, the copy forgets one below the rest as soon as it hears it. A
/// late answer still places nobody at the group it retracts, and a time asked afresh is placed where
/// its publisher says again, however often it skips the group.
#[kio::test]
async fn a_skip_forgotten_at_once_still_withdraws_its_answers() {
	let mut copy = Copy::new();
	for run in 0..2_000 {
		copy.retract(10_000 + 2 * run);
	}
	let _bounded = copy.seek(Some(1_600), 1).await;
	let _open = copy.seek(None, 0).await;
	let [first, second] = copy.unanswered()[..] else {
		panic!("each asks with a range of its own");
	};
	copy.answer(first, 1_000);
	let _retracted = copy.open(1_000);
	copy.run();
	let mut waiting = copy.seek(Some(TIME), 0).await;
	copy.retract(1_000);
	assert!(!waiting.is_skipped(1_000..1_001), "no room to remember it");
	copy.run();
	copy.answer(second, 1_000);
	copy.run();
	assert!(waiting.next_group().now_or_never().is_none(), "nothing places it");

	let [probe] = copy.unanswered()[..] else {
		panic!("the time is asked afresh");
	};
	// Where the group below ends, which the publisher skips again as it answers.
	copy.answer(probe, 1_000);
	copy.serving.serving.skip_groups(1_000..2_000);
	copy.run();
	let Sub::Active(active) = &copy.serving.sub else {
		panic!("no subscription is open");
	};
	let added: Vec<_> = (active.live.iter())
		.filter(|(id, _)| *id > probe)
		.map(|(_, range)| range.start)
		.collect();
	let fill = Some(lite::Anchor::Absolute(Position::group(1_000)));
	assert_eq!(
		added,
		[fill],
		"placed there, the reader asks only for the group whose skip the copy forgot"
	);
}

/// Two ranges ask from one time, and the reset retracting the group both start at overtakes the
/// second's answer. That answer places nobody, so a later reader starts at the group below.
#[kio::test]
async fn a_late_answer_does_not_restore_a_retracted_start() {
	let mut copy = Copy::new();
	let _bounded = copy.seek(Some(1_600), 1).await;
	let _open = copy.seek(None, 0).await;
	let [first, second] = copy.unanswered()[..] else {
		panic!("each asks with a range of its own");
	};
	copy.answer(first, 1_000);
	let _retracted = copy.open(1_000);
	copy.run();

	copy.retract(1_000);
	copy.run();
	copy.answer(second, 1_000);
	copy.run();

	let mut later = copy.seek(Some(TIME), 0).await;
	assert!(
		later.next_group().now_or_never().is_none(),
		"nothing says where it starts"
	);
	let [probe] = copy.unanswered()[..] else {
		panic!("the time is asked afresh");
	};
	let _below = copy.open(500);
	copy.answer(probe, 500);
	copy.run();
	let group = later.next_group().now_or_never().expect("placed").unwrap().unwrap();
	assert_eq!(group.start, 500);
}

/// A retraction that lands while no subscription is open says nothing of the next one's answers,
/// which may name the same start: where the group below ends.
#[kio::test]
async fn an_idle_retraction_spares_the_next_subscription() {
	let mut copy = Copy::new();
	let reader = copy.seek(Some(TIME), 0).await;
	let _cancelled = copy.open(1_000);
	copy.answer(copy.unanswered()[0], 1_000);
	copy.run();
	drop(reader);
	copy.run();
	assert!(matches!(copy.serving.sub, Sub::None), "nobody reads the copy");
	// A fetch brings the group back, then hears it is retracted.
	let _fetched = copy.open(1_000);
	copy.retract(1_000);
	copy.run();

	let mut returning = copy.seek(None, 0).await;
	assert!(
		returning.next_group().now_or_never().is_none(),
		"nothing says where it starts"
	);
	copy.run();
	copy.answer(copy.unanswered()[0], 1_000);
	copy.serving.serving.skip_groups(1_001..2_000);
	let _next = copy.open(2_000);
	copy.run();
	let group = returning.next_group().now_or_never().expect("placed").unwrap().unwrap();
	assert_eq!(group.start, 2_000);
}

/// The reset retracting a group overtakes the only answer naming it, or the group is skipped before
/// any of it arrives, so nothing the copy held or heard first says the answer is stale. A reader
/// still starts at the group below, asked afresh.
#[kio::test]
async fn an_answer_naming_a_skipped_group_is_asked_again() {
	for (held, answered) in [(true, false), (false, false), (false, true)] {
		let mut copy = Copy::new();
		let _first = copy.seek(None, 0).await;
		let id = copy.unanswered()[0];
		let _retracted = held.then(|| copy.open(1_000));
		if answered {
			copy.answer(id, 1_000);
			copy.run();
			copy.retract(1_000);
		} else {
			copy.retract(1_000);
			copy.run();
			copy.answer(id, 1_000);
		}
		copy.run();

		let at = format!("held: {held}, answered first: {answered}");
		let mut later = copy.seek(Some(TIME), 0).await;
		assert!(later.next_group().now_or_never().is_none(), "nothing places it, {at}");
		copy.run();
		let [probe] = copy.unanswered()[..] else {
			panic!("the time is asked afresh, {at}");
		};
		let _below = copy.open(500);
		copy.answer(probe, 500);
		copy.run();
		let group = later.next_group().now_or_never().expect("placed").unwrap().unwrap();
		assert_eq!(group.start, 500, "{at}");
	}
}

/// Two ranges from one time name different groups. The higher is skipped while the lower places the
/// time, so once the lower's range retires, the higher must not place readers again.
#[kio::test]
async fn a_hidden_answer_does_not_outlive_its_group() {
	let mut copy = Copy::new();
	let _open = copy.seek(None, 0).await;
	let high = copy.unanswered()[0];
	copy.answer(high, 1_000);
	let _retracted = copy.open(1_000);
	let bounded = copy.seek(Some(1_600), 1).await;
	let low = copy.unanswered()[0];
	let _below = copy.open(500);
	copy.answer(low, 500);
	copy.run();
	copy.retract(1_000);
	copy.run();
	drop(bounded);
	copy.run();
	// Any later answer reports the ranges left.
	let Sub::Active(active) = &mut copy.serving.sub else {
		panic!("no subscription is open");
	};
	active.report_starts(&copy.serving.serving);
	copy.run();

	let mut later = copy.seek(Some(TIME), 0).await;
	assert!(later.next_group().now_or_never().is_none(), "nothing places it");
	copy.run();
	assert_eq!(copy.unanswered().len(), 1, "the time is asked afresh");
}

impl Copy {
	/// Fill the drop set with skips above every key the tests use, so the copy forgets any other skip as
	/// soon as it hears it.
	fn fill_skips(&self) {
		for run in 0..track::MAX_FINAL_RUNS as u64 + 1 {
			self.retract(10_000 + 2 * run);
		}
	}

	/// The Range ID of the one probe waiting on its answer.
	fn probe(&self) -> u64 {
		let [probe] = self.unanswered()[..] else {
			panic!("the time is asked afresh: {:?}", self.unanswered());
		};
		probe
	}
}

/// A forgotten skip above a group that is still open casts doubt on the answer naming it, so its time is
/// asked again. The same answer then stands, but only until the publisher retracts that group too:
/// later readers start at the group below.
#[kio::test]
async fn a_doubted_answer_still_goes_with_its_group() {
	let mut copy = Copy::new();
	copy.fill_skips();
	let mut waiting = copy.seek(None, 0).await;
	let first = copy.probe();
	copy.retract(1_200);
	let _retracted = copy.open(1_000);
	copy.answer(first, 1_000);
	copy.run();
	assert!(waiting.next_group().now_or_never().is_none(), "the skip may name 1000");
	// A range of a reader's own, which stays once its readers are placed, as a probe does not.
	let _bounded = copy.seek(Some(1_600), 1).await;
	for id in copy.unanswered() {
		copy.answer(id, 1_000);
	}
	copy.run();
	let group = waiting.next_group().now_or_never().expect("placed").unwrap().unwrap();
	assert_eq!(group.start, 1_000);
	// Skipping any other group leaves the answer standing.
	copy.retract(1_300);
	copy.run();
	assert!(copy.unanswered().is_empty(), "nothing is asked again");
	let mut placed = copy.seek(Some(TIME), 0).await;
	assert!(placed.next_group().now_or_never().is_some(), "still placed at 1000");
	drop(placed);

	copy.retract(1_000);
	copy.run();
	let mut later = copy.seek(Some(TIME), 0).await;
	assert!(later.next_group().now_or_never().is_none(), "nothing places it");
	let probe = copy.probe();
	let _below = copy.open(500);
	copy.answer(probe, 500);
	copy.run();
	let group = later.next_group().now_or_never().expect("placed").unwrap().unwrap();
	assert_eq!(group.start, 500);
}

/// Skips the copy forgets keep landing between each question and its answer. The time is asked again only
/// once while none of them names the group answered, and once more when one does, however often the
/// publisher skips it again.
#[kio::test]
async fn forgotten_skips_ask_a_time_again_a_bounded_number_of_times() {
	for (skipped, expected) in [(&[1_200][..], 2), (&[1_200, 1_000], 3)] {
		let skip = |copy: &Copy| skipped.iter().for_each(|&key| copy.retract(key));
		let mut copy = Copy::new();
		copy.fill_skips();
		let _waiting = copy.seek(None, 0).await;
		let mut asked = 0;
		while let [id] = copy.unanswered()[..] {
			asked += 1;
			assert!(asked <= expected, "skipping {skipped:?} asks forever");
			skip(&copy);
			copy.answer(id, 1_000);
			copy.run();
		}
		assert_eq!(asked, expected, "skipping {skipped:?}");
		skip(&copy);
		copy.run();
		assert!(
			copy.unanswered().is_empty(),
			"nothing is asked again, skipping {skipped:?}"
		);
	}
}
