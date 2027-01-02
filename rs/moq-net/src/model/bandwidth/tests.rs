use super::*;
use crate::broadcast;

/// Priorities matching `hang`'s, which is what the allocator sees in practice.
const AUDIO: i8 = 80;
const VIDEO: i8 = 60;

/// Divide `estimate` among `wants`, returning the slice for `id`, or `None` when `id`
/// isn't among them.
fn allocate(estimate: Rate, wants: &[Want], id: u64) -> Option<Rate> {
	let entries = wants.iter().map(|want| (*want, track::DemandState::Active));
	plan(estimate, entries).grant(id)
}

/// A division of `estimate` among `entries`, in registration order, with no tracks to watch.
fn plan(estimate: Rate, entries: impl IntoIterator<Item = (Want, track::DemandState)>) -> Plan {
	let entries = entries
		.into_iter()
		.map(|(want, state)| Planned { want, state, grant: 0 })
		.collect();
	Plan::divided(estimate, 0, 0, entries, kio::Waiter::noop())
}

/// How many claims `allocator`'s registry holds.
fn registered(allocator: &Allocator) -> usize {
	allocator
		.dividers()
		.iter()
		.map(|divider| divider.registry.read().entries.len())
		.sum()
}

/// Bits per second, so the tables below stay readable.
fn bps(bps: u64) -> Rate {
	Rate::from_bps(bps)
}

fn want(id: u64, priority: i8, max: u64) -> Want {
	Want {
		id,
		priority,
		max: bps(max),
	}
}

/// A standalone track at `priority`, plus the broadcast keeping it alive.
fn track(priority: i8) -> (broadcast::Producer, track::Producer) {
	let broadcast = broadcast::Info::default().produce();
	let track = broadcast
		.create_track("t", track::Info::timed().with_priority(priority))
		.unwrap();
	(broadcast, track)
}

#[test]
fn strict_priority_fills_the_top_tier_first() {
	let wants = [want(0, AUDIO, 128_000), want(1, VIDEO, 4_000_000)];

	// Audio takes its reservation off the top; video gets what's left. This is
	// the job `rate::Policy::headroom` used to approximate with a flat 10%.
	assert_eq!(allocate(bps(2_000_000), &wants, 0), Some(bps(128_000)));
	assert_eq!(allocate(bps(2_000_000), &wants, 1), Some(bps(1_872_000)));
}

#[test]
fn a_starved_tier_gets_nothing() {
	let wants = [want(0, AUDIO, 2_000_000), want(1, VIDEO, 4_000_000)];

	assert_eq!(allocate(bps(1_000_000), &wants, 0), Some(bps(1_000_000)));
	// Strict, not weighted: the lower tier is not owed a floor. Its encoder
	// clamps to `rate::Policy::min` and the transport sheds what won't fit.
	assert_eq!(allocate(bps(1_000_000), &wants, 1), Some(bps(0)));
}

/// A publisher that doesn't set [`track::Info::priority`] puts audio and video
/// in one tier. That has to come out right anyway, and it does: max-min fair
/// satisfies the small claim first, so audio still gets its full reservation
/// and video takes the rest. Priority only changes the answer once a tier's
/// smaller claims outgrow an even split.
#[test]
fn one_tier_still_serves_audio_before_video() {
	let flat = [want(0, 0, 128_000), want(1, 0, 4_000_000)];
	let tiered = [want(0, AUDIO, 128_000), want(1, VIDEO, 4_000_000)];

	for wants in [flat, tiered] {
		assert_eq!(allocate(bps(2_000_000), &wants, 0), Some(bps(128_000)));
		assert_eq!(allocate(bps(2_000_000), &wants, 1), Some(bps(1_872_000)));
	}
}

#[test]
fn an_even_tier_splits_evenly() {
	let wants = [want(0, VIDEO, 4_000_000), want(1, VIDEO, 4_000_000)];

	assert_eq!(allocate(bps(6_000_000), &wants, 0), Some(bps(3_000_000)));
	assert_eq!(allocate(bps(6_000_000), &wants, 1), Some(bps(3_000_000)));
}

/// Max-min fair, not an even split: a 360p rung sharing with a 1080p one takes
/// only what it asked for and leaves the rest, instead of both being held to half.
#[test]
fn a_small_share_frees_what_it_does_not_want() {
	let wants = [want(0, VIDEO, 1_000_000), want(1, VIDEO, 8_000_000)];

	assert_eq!(allocate(bps(6_000_000), &wants, 0), Some(bps(1_000_000)));
	assert_eq!(allocate(bps(6_000_000), &wants, 1), Some(bps(5_000_000)));
}

/// Capping at the reservation is what keeps an uncongested link encoding at
/// exactly the configured rate. Spreading the surplus instead would only matter
/// if senders scaled a fraction of their grant, which is what headroom did.
#[test]
fn surplus_is_left_unclaimed() {
	assert_eq!(
		allocate(bps(10_000_000), &[want(0, VIDEO, 4_000_000)], 0),
		Some(bps(4_000_000))
	);
}

#[test]
fn an_unregistered_share_has_no_grant() {
	assert_eq!(allocate(bps(1_000_000), &[], 0), None);
	assert_eq!(allocate(bps(1_000_000), &[want(0, VIDEO, 1_000)], 7), None);
}

/// One share's slice, dividing every tier again for it alone: the reference a shared
/// division is checked against.
fn sequential(estimate: Rate, wants: &[Want], id: u64) -> Option<Rate> {
	let mut budget = estimate.as_bps();
	let mut tier = wants.iter().map(|want| want.priority).max();
	while let Some(priority) = tier {
		let mut members: Vec<&Want> = wants.iter().filter(|want| want.priority == priority).collect();
		members.sort_by_key(|want| want.max);
		let mut remaining = members.len() as u64;
		for want in members {
			let grant = want.max.as_bps().min(budget / remaining);
			if want.id == id {
				return Some(Rate::from_bps(grant));
			}
			budget -= grant;
			remaining -= 1;
		}
		tier = wants
			.iter()
			.map(|want| want.priority)
			.filter(|other| *other < priority)
			.max();
	}
	None
}

/// Every slice of one shared division, active or idle, matches dividing the table
/// again for that share alone, across tiers, tied ceilings and rounding.
#[test]
fn one_division_matches_each_share_dividing_alone() {
	let mut seed = 42u64;
	let mut next = |bound: u64| {
		seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
		(seed >> 33) % bound
	};
	for _ in 0..2_000 {
		let count = next(12) + 1;
		let tiers = next(4) + 1;
		let entries: Vec<(Want, bool)> = (0..count)
			.map(|id| {
				let want = want(id, next(tiers) as i8 - 1, next(5) * 300 + next(3));
				(want, next(3) > 0)
			})
			.collect();
		let estimate = bps(next(count * 1_600));
		let active: Vec<Want> = entries
			.iter()
			.filter(|(_, active)| *active)
			.map(|(want, _)| *want)
			.collect();

		let mut plan = plan(
			estimate,
			entries.iter().map(|(want, active)| {
				let state = match active {
					true => track::DemandState::Active,
					false => track::DemandState::Idle,
				};
				(*want, state)
			}),
		);

		// A cached order must also serve a new estimate and clear grants when a tier starves.
		for estimate in [estimate, Rate::ZERO, bps(next(count * 1_600))] {
			plan.divide(estimate);
			for (want, is_active) in &entries {
				let expected = match is_active {
					true => sequential(estimate, &active, want.id),
					false => {
						let mut rejoined = active.clone();
						rejoined.push(*want);
						rejoined.sort_by_key(|want| want.id);
						sequential(estimate, &rejoined, want.id)
					}
				};
				assert_eq!(
					plan.grant(want.id),
					expected,
					"{want:?} among {entries:?} sharing {estimate:?}"
				);
			}
		}
	}
}

/// The headline case: two encoders on one connection must not each target the
/// whole estimate.
#[kio::test]
async fn concurrent_tracks_split_the_estimate() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());

	let (_first_broadcast, first) = track(VIDEO);
	let _first_sub = first.subscribe(None);
	let first = allocator.reserve(&first.demand(), bps(4_000_000));
	let mut first_share = first.consume();

	estimate.set(Some(bps(2_000_000))).unwrap();
	// Alone, it gets everything it asked for that the link can carry.
	assert_eq!(first_share.changed().await.unwrap(), Some(bps(2_000_000)));

	// A second encoder starts. The first must give half back without anyone
	// telling it to, or the two together target 200% of the uplink.
	let (_second_broadcast, second) = track(VIDEO);
	let _second_sub = second.subscribe(None);
	let second_share = allocator.reserve(&second.demand(), bps(4_000_000));

	assert_eq!(first_share.changed().await.unwrap(), Some(bps(1_000_000)));
	assert_eq!(second_share.rate(), Some(bps(1_000_000)));
}

/// An unwatched track releases its reservation to the others, since an on-demand sender
/// stops encoding entirely while nothing is subscribed, but still reads the slice it
/// would get back, which is what a stopped rendition its viewers left resumes on.
#[test]
fn an_idle_track_claims_nothing() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	estimate.set(Some(bps(2_000_000))).unwrap();

	let (_watched_broadcast, watched) = track(VIDEO);
	let _watched_sub = watched.subscribe(None);
	let watched_share = allocator.reserve(&watched.demand(), bps(4_000_000));

	let (_idle_broadcast, idle) = track(VIDEO);
	let idle_share = allocator.reserve(&idle.demand(), bps(4_000_000));

	assert_eq!(watched_share.rate(), Some(bps(2_000_000)));
	// What it would get if a viewer joined: an even split with the watched track.
	assert_eq!(idle_share.rate(), Some(bps(1_000_000)));

	// It joins, and the split happens.
	let _idle_sub = idle.subscribe(None);
	assert_eq!(watched_share.rate(), Some(bps(1_000_000)));
	assert_eq!(idle_share.rate(), Some(bps(1_000_000)));
}

/// Demand transitions have to wake a parked share, not just change what a later
/// `peek` would see; the encoder is sitting in a `select!` on `changed`.
#[kio::test]
async fn a_share_wakes_when_a_sibling_goes_idle() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	estimate.set(Some(bps(2_000_000))).unwrap();

	let (_mine_broadcast, mine) = track(VIDEO);
	let _mine_sub = mine.subscribe(None);
	let mine_share_reserved = allocator.reserve(&mine.demand(), bps(4_000_000));
	let mut mine_share = mine_share_reserved.consume();

	let (_sibling_broadcast, sibling) = track(VIDEO);
	let sibling_sub = sibling.subscribe(None);
	let _sibling_share = allocator.reserve(&sibling.demand(), bps(4_000_000));

	assert_eq!(mine_share.changed().await.unwrap(), Some(bps(1_000_000)));

	// The sibling's last viewer leaves, so its half comes back to us.
	drop(sibling_sub);
	assert_eq!(mine_share.changed().await.unwrap(), Some(bps(2_000_000)));
}

/// Records whether a parked poll was actually woken, which re-reading state on a
/// fresh `poll` can't tell you: a lost wakeup still looks correct on the next poll
/// and only shows up as a task that never runs again.
#[derive(Default)]
struct Woken(std::sync::atomic::AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: std::sync::Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &std::sync::Arc<Self>) {
		self.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

impl Woken {
	/// A flag and its waiter. Both are returned because a [`kio::WaiterList`]
	/// holds only a `Weak`, so a waiter dropped at the end of the calling
	/// statement takes its own registration with it and never fires.
	fn new() -> (std::sync::Arc<Self>, kio::Waiter) {
		let flag = std::sync::Arc::new(Self::default());
		let waiter = kio::Waiter::new(std::task::Waker::from(flag.clone()));
		(flag, waiter)
	}

	fn woken(&self) -> bool {
		self.0.load(std::sync::atomic::Ordering::SeqCst)
	}

	/// Whether it was woken since the last take.
	fn take(&self) -> bool {
		self.0.swap(false, std::sync::atomic::Ordering::SeqCst)
	}
}

/// Regression: a share whose slice didn't move still has to leave the estimate's
/// waker armed. Reservations cap the slice, so most estimate changes don't reach
/// it, and a poll that returned the value without arming anything would park the
/// encoder with nothing left to wake it.
#[kio::test]
async fn an_unchanged_slice_keeps_watching_the_estimate() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());

	let (_broadcast, track) = track(VIDEO);
	let _sub = track.subscribe(None);
	let share_reserved = allocator.reserve(&track.demand(), bps(4_000_000));
	let mut share = share_reserved.consume();

	estimate.set(Some(bps(10_000_000))).unwrap();
	assert_eq!(share.changed().await.unwrap(), Some(bps(4_000_000)));

	// Still miles above the reservation, so the slice holds at 4 Mbps: the share
	// observes the change, decides it doesn't move, and parks.
	let (woken, waiter) = Woken::new();
	estimate.set(Some(bps(9_000_000))).unwrap();
	assert!(share.poll_changed(&waiter).is_pending());

	// The estimate finally drops past the reservation: this has to reach it.
	estimate.set(Some(bps(1_000_000))).unwrap();
	assert!(woken.woken(), "a parked share must be woken by the next estimate");
	assert_eq!(share.changed().await.unwrap(), Some(bps(1_000_000)));
}

/// The same, for the other input: a sibling's demand.
#[kio::test]
async fn a_parked_share_is_woken_by_sibling_demand() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	estimate.set(Some(bps(2_000_000))).unwrap();

	let (_mine_broadcast, mine) = track(VIDEO);
	let _mine_sub = mine.subscribe(None);
	let share_reserved = allocator.reserve(&mine.demand(), bps(4_000_000));
	let mut share = share_reserved.consume();

	let (_sibling_broadcast, sibling) = track(VIDEO);
	let sibling_sub = sibling.subscribe(None);
	let _sibling_share = allocator.reserve(&sibling.demand(), bps(4_000_000));

	assert_eq!(share.changed().await.unwrap(), Some(bps(1_000_000)));

	let (woken, waiter) = Woken::new();
	assert!(share.poll_changed(&waiter).is_pending());
	drop(sibling_sub);
	assert!(woken.woken(), "a sibling going idle must wake a parked share");
}

/// A share follows the estimate's own lifecycle: unavailable while disconnected
/// (hold the current rate), terminal once the session is gone for good.
#[kio::test]
async fn a_share_follows_the_estimate_lifecycle() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());

	let (_broadcast, track) = track(VIDEO);
	let _sub = track.subscribe(None);
	let share_reserved = allocator.reserve(&track.demand(), bps(4_000_000));
	let mut share = share_reserved.consume();

	estimate.set(Some(bps(2_000_000))).unwrap();
	assert_eq!(share.changed().await.unwrap(), Some(bps(2_000_000)));

	estimate.set(None).unwrap();
	assert_eq!(share.changed().await.unwrap(), None);

	drop(estimate);
	assert!(share.changed().await.is_err());
	assert!(share.changed().await.is_err());
}

/// A closed track's entry can't linger: it would be walked on every poll for the
/// rest of the connection, and a long-lived publisher churns tracks.
#[test]
fn a_closed_track_is_pruned() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());

	// Both shares are held: dropping one releases its reservation on its own,
	// which would prove nothing about pruning the track that closed.
	let (_first_broadcast, first) = track(VIDEO);
	let _first_share = allocator.reserve(&first.demand(), bps(4_000_000));
	first.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();

	let (_second_broadcast, second) = track(VIDEO);
	let _second_share = allocator.reserve(&second.demand(), bps(4_000_000));

	assert_eq!(registered(&allocator), 1);
}

/// Dropping the reservation hands the room back. The registry only ever prunes
/// tracks that have *closed*, so a claim left behind by a track that is still
/// publishing would stand for the rest of the connection.
#[kio::test]
async fn dropping_a_reservation_releases_it() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	estimate.set(Some(bps(2_000_000))).unwrap();

	let (_first_broadcast, first) = track(VIDEO);
	let _first_sub = first.subscribe(None);
	let first_reserved = allocator.reserve(&first.demand(), bps(4_000_000));

	let (_second_broadcast, second) = track(VIDEO);
	let _second_sub = second.subscribe(None);
	let second_reserved = allocator.reserve(&second.demand(), bps(4_000_000));
	assert_eq!(second_reserved.rate(), Some(bps(1_000_000)));

	// A read handle is not the claim: the reservation outliving it is what keeps the
	// room, and the reservation going away is what returns it.
	let mut orphan = first_reserved.consume();
	assert_eq!(orphan.changed().await.unwrap(), Some(bps(1_000_000)));

	drop(first_reserved);
	assert_eq!(registered(&allocator), 1);
	assert_eq!(second_reserved.rate(), Some(bps(2_000_000)));

	// The orphaned reader is woken and told, rather than being left parked on a slice
	// that will never move again. It reports the same "hold your rate" as a missing
	// estimate, not a grant of zero that would tell an encoder to stop.
	assert_eq!(orphan.changed().await.unwrap(), None);
	assert_eq!(orphan.peek(), None);
}

/// A sender whose ceiling moved (a capture reopening at a resolution it negotiated
/// with the device) changes the claim in place. Re-reserving instead would claim
/// twice, since nothing releases the first entry while the track is still alive.
#[test]
fn update_changes_the_claim_in_place() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	estimate.set(Some(bps(6_000_000))).unwrap();

	let (_small_broadcast, small) = track(VIDEO);
	let _small_sub = small.subscribe(None);
	let small_reserved = allocator.reserve(&small.demand(), bps(1_000_000));

	let (_large_broadcast, large) = track(VIDEO);
	let _large_sub = large.subscribe(None);
	let large_reserved = allocator.reserve(&large.demand(), bps(8_000_000));

	// Max-min fair: the small claim is satisfied in full, the rest goes to the other.
	assert_eq!(small_reserved.rate(), Some(bps(1_000_000)));
	assert_eq!(large_reserved.rate(), Some(bps(5_000_000)));

	// It reopens at a mode that can use much more, and the split follows without a
	// second entry appearing.
	small_reserved.update(bps(4_000_000));
	assert_eq!(registered(&allocator), 2);
	assert_eq!(small_reserved.rate(), Some(bps(3_000_000)));
	assert_eq!(large_reserved.rate(), Some(bps(3_000_000)));

	// And back down, which has to release the difference rather than hold it.
	small_reserved.update(bps(1_000_000));
	assert_eq!(large_reserved.rate(), Some(bps(5_000_000)));
}

/// Collected-language callers can relinquish a ceiling before their retained
/// handle is finalized, without ending the track or waiting for its subscribers.
#[test]
fn zero_ceiling_releases_share_and_probe_target() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	estimate.set(Some(bps(3_000_000))).unwrap();
	let mut target = allocator.target();
	let waiter = kio::Waiter::noop();

	let (_encoder_broadcast, encoder) = track(VIDEO);
	let _encoder_sub = encoder.subscribe(None);
	let retired = allocator.reserve(&encoder.demand(), bps(4_000_000));
	let replacement = allocator.reserve(&encoder.demand(), bps(4_000_000));
	let (_sibling_broadcast, sibling) = track(VIDEO);
	let _sibling_sub = sibling.subscribe(None);
	let sibling = allocator.reserve(&sibling.demand(), bps(4_000_000));
	assert_eq!(sibling.rate(), Some(bps(800_000)));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(15_000_000)));

	retired.update(Rate::ZERO);
	assert_eq!(retired.rate(), Some(Rate::ZERO));
	assert_eq!(replacement.rate(), Some(bps(1_200_000)));
	assert_eq!(sibling.rate(), Some(bps(1_200_000)));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(10_000_000)));
	retired.update(Rate::ZERO);
	assert!(target.poll_changed(&waiter).is_pending());

	// The registration remains usable, so an encoder may resume in place.
	retired.update(bps(4_000_000));
	assert_eq!(sibling.rate(), Some(bps(800_000)));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(15_000_000)));
	assert!(encoder.demand().is_wanted());
}

/// A reader parked on `changed` has to be woken by its own reservation moving, not
/// just by the estimate or a sibling: the encoder is sitting in a `select!` on it.
#[kio::test]
async fn update_wakes_a_parked_reader() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	estimate.set(Some(bps(6_000_000))).unwrap();

	let (_broadcast, producer) = track(VIDEO);
	let _sub = producer.subscribe(None);
	let reserved = allocator.reserve(&producer.demand(), bps(1_000_000));
	let mut share = reserved.consume();
	assert_eq!(share.changed().await.unwrap(), Some(bps(1_000_000)));

	let (woken, waiter) = Woken::new();
	assert!(share.poll_changed(&waiter).is_pending());

	reserved.update(bps(4_000_000));
	assert!(woken.woken(), "raising the ceiling must wake the reader");
	assert_eq!(share.changed().await.unwrap(), Some(bps(4_000_000)));
}

/// The registry is the allocator's, not a share's: a share that outlives every
/// allocator reports the estimate as gone rather than keeping the channel open.
#[kio::test]
async fn a_share_outliving_the_allocator_reports_closed() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());

	let (_broadcast, producer) = track(VIDEO);
	let _sub = producer.subscribe(None);
	let share_reserved = allocator.reserve(&producer.demand(), bps(4_000_000));
	let mut share = share_reserved.consume();

	drop(allocator);
	drop(estimate);
	assert!(share.changed().await.is_err());
}

/// An unavailable estimate and a dead producer must not look alike: a caller
/// holds its rate for the former and stops watching for the latter.
/// Reporting closure as `Ok(None)` would spin any `select!` over `changed()`,
/// because a closed channel is always immediately ready.
#[kio::test]
async fn closed_is_distinct_from_unavailable() {
	let producer = Producer::new();
	let mut consumer = producer.consume();

	producer.set(Some(bps(1_000_000))).unwrap();
	assert_eq!(consumer.changed().await.unwrap(), Some(bps(1_000_000)));

	// Live, but the estimate went away (e.g. disconnected): still watchable.
	producer.set(None).unwrap();
	assert_eq!(consumer.changed().await.unwrap(), None);

	// Gone for good.
	drop(producer);
	assert!(consumer.changed().await.is_err());
	// And it stays terminal rather than flapping back to a value.
	assert!(consumer.changed().await.is_err());
}

/// The probe must buy back exactly the headroom withheld before dividing the uplink.
#[test]
fn probed_budget_funds_audio_first_and_recovers_every_ceiling() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	let mut target = allocator.target();
	let (_audio_broadcast, audio) = track(AUDIO);
	let (_video_broadcast, video) = track(VIDEO);
	let _audio_sub = audio.subscribe(None);
	let _video_sub = video.subscribe(None);
	let sound = allocator.reserve(&audio.demand(), bps(51_000));
	let picture = allocator.reserve(&video.demand(), bps(3_978_545));
	let nested = Allocator::new(picture.consume());
	let child = nested.reserve(&video.demand(), bps(4_000_000));

	estimate.set(Some(bps(700_000))).unwrap();
	assert_eq!(sound.rate(), Some(bps(51_000)));
	assert_eq!(picture.rate(), Some(bps(509_000)));
	assert_eq!(child.rate(), picture.rate());

	let full = bps(5_036_932);
	assert_eq!(target.poll_changed(&kio::Waiter::noop()), Poll::Ready(full));
	estimate.set(Some(full)).unwrap();
	assert_eq!(sound.rate(), Some(bps(51_000)));
	assert_eq!(picture.rate(), Some(bps(3_978_545)));
}

proptest::proptest! {
	/// The target is the smallest transport rate funding the reservation, or
	/// the largest representable rate if even that falls short.
	#[test]
	fn probe_target_is_minimal_or_saturated(ceiling: u64) {
		let estimate = Producer::new();
		let allocator = Allocator::new(estimate.consume());
		let (_broadcast, video) = track(VIDEO);
		let reservation = allocator.reserve(&video.demand(), bps(ceiling));
		let mut probe = allocator.target();
		let Poll::Ready(target) = probe.poll_changed(&kio::Waiter::noop()) else {
			panic!("missing initial probe target");
		};
		let rate = target.as_bps();
		estimate.set(Some(target)).unwrap();
		let capacity = u64::MAX - u64::MAX.div_ceil(5);
		proptest::prop_assert_eq!(reservation.rate(), Some(bps(ceiling.min(capacity))));
		if rate > 0 {
			estimate.set(Some(bps(rate - 1))).unwrap();
			proptest::prop_assert!(reservation.rate().unwrap() < bps(ceiling));
		}
	}
}

/// The target sums every reservation, demanded or not, and follows each one
/// being added, moved, released, or pruned with its track, waking the session
/// that follows it.
#[test]
fn the_target_sums_every_reservation() {
	let allocator = Allocator::unlimited();
	let mut target = allocator.target();
	let (woken, waiter) = Woken::new();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Rate::ZERO));
	assert!(target.poll_changed(&waiter).is_pending());

	let (_watched_broadcast, watched) = track(VIDEO);
	let _sub = watched.subscribe(None);
	let watched = allocator.reserve(&watched.demand(), bps(4_000_000));
	assert!(woken.woken(), "a reservation must wake the session");
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(5_000_000)));

	// Nobody watches this one, which is exactly the rung that must still be funded.
	let (_idle_broadcast, idle_track) = track(VIDEO);
	let idle = allocator.reserve(&idle_track.demand(), bps(1_000_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(6_250_000)));

	idle.update(bps(2_000_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(7_500_000)));

	drop(watched);
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(2_500_000)));

	// A closed track's claim leaves with the next registration, even while its
	// reservation is still held.
	idle_track.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	let (_other_broadcast, other) = track(VIDEO);
	let _other = allocator.reserve(&other.demand(), bps(500_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(625_000)));
	drop(idle);
	assert!(
		target.poll_changed(&waiter).is_pending(),
		"a pruned claim is not released twice"
	);
}

/// A reservation is probed while a session follows its allocator's target, and a
/// parked reader sees the new budget even without a new estimate.
#[test]
fn a_following_session_marks_reservations_probed() {
	let estimate = Producer::new();
	estimate.set(Some(bps(2_000_000))).unwrap();
	let allocator = Allocator::new(estimate.consume());
	let (_broadcast, producer) = track(VIDEO);
	let _sub = producer.subscribe(None);
	let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let (woken, waiter) = Woken::new();
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
	assert!(!grant.probed());
	assert!(grant.poll_changed(&waiter).is_pending());

	let target = allocator.target();
	assert!(woken.woken(), "a session starting to probe must wake the reader");
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(1_600_000)));
	assert!(grant.probed());
	assert!(grant.poll_changed(&waiter).is_pending());

	// A zero target turns probing off, though the session still follows it.
	let (woken, waiter) = Woken::new();
	assert!(grant.poll_changed(&waiter).is_pending());
	allocator.set_target(Some(Rate::ZERO));
	assert!(woken.woken(), "turning probing off must wake the reader");
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
	assert!(!grant.probed());
	allocator.set_target(None);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(1_600_000)));
	assert!(grant.probed());

	drop(target);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
	assert!(!grant.probed());
	assert!(!estimate.consume().probed(), "a whole estimate is never probed");
}

/// The override replaces the sum for every clone until it is cleared.
#[test]
fn an_override_replaces_the_sum() {
	let allocator = Allocator::unlimited();
	let mut target = allocator.target();
	let waiter = kio::Waiter::noop();

	let (_broadcast, producer) = track(VIDEO);
	let _reserved = allocator.reserve(&producer.demand(), bps(4_000_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(5_000_000)));

	allocator.clone().set_target(Some(Rate::ZERO));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Rate::ZERO));

	allocator.set_target(Some(bps(7_000_001)));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(7_000_001)));

	allocator.set_target(None);
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(5_000_000)));
}

/// Several broadcasts on one connection each read their own slice of the receive
/// estimate, max-min fair by ceiling, so together they never claim more than it.
#[test]
fn viewers_split_the_estimate_max_min_fair() {
	let estimate = Producer::new();
	let viewers = Viewers::new(estimate.weak());
	let _target = viewers.target();
	let small = viewers.watch(bps(1_000_000)).unwrap();
	let large = viewers.watch(bps(8_000_000)).unwrap();
	assert_eq!(small.rate(), None, "no estimate yet: hold the selection");

	estimate.set(Some(bps(6_000_000))).unwrap();
	assert_eq!(small.rate(), Some(bps(1_000_000)));
	assert_eq!(large.rate(), Some(bps(5_000_000)));

	let third = viewers.watch(bps(4_000_000)).unwrap();
	let grants = [&small, &large, &third].map(|viewer| viewer.rate().unwrap());
	assert_eq!(grants, [bps(1_000_000), bps(2_500_000), bps(2_500_000)]);
	assert!(grants.iter().map(|rate| rate.as_bps()).sum::<u64>() <= 6_000_000);

	// A viewer that leaves hands its slice back.
	drop(third);
	assert_eq!(large.rate(), Some(bps(5_000_000)));
}

/// The PROBE target sums every live viewer's ceiling until overridden.
#[test]
fn the_viewers_target_sums_their_ceilings() {
	let viewers = Viewers::default();
	let mut target = viewers.target();
	let waiter = kio::Waiter::noop();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Rate::ZERO));

	let first = viewers.watch(bps(3_000_000)).unwrap();
	let second = viewers.clone().watch(bps(2_000_000)).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(5_000_000)));
	first.update(bps(1_000_000)).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(3_000_000)));

	viewers.set_target(Some(Rate::ZERO)).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Rate::ZERO));
	viewers.set_target(None).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(3_000_000)));

	drop(second);
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(1_000_000)));
	drop(first);
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Rate::ZERO));
}

/// The viewers' ceilings sum to at most what every PROBE encoding carries: a viewer,
/// update, or override past it is refused and leaves the target as it was.
#[test]
fn viewer_targets_stay_encodable() {
	let viewers = Viewers::default();
	let mut target = viewers.target();
	let waiter = kio::Waiter::noop();
	let max = Viewers::MAX_TARGET.as_bps();
	let bounds = |res: Result<()>| matches!(res, Err(Error::BoundsExceeded(_)));

	assert!(bounds(viewers.watch(bps(max + 1)).map(drop)));
	let first = viewers.watch(bps(max - 1)).unwrap();
	assert!(bounds(viewers.watch(bps(2)).map(drop)), "the sum would pass the limit");
	let second = viewers.watch(bps(1)).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Viewers::MAX_TARGET));

	assert!(bounds(second.update(bps(2))));
	first.update(bps(1)).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(2)));
	second.update(bps(max - 1)).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Viewers::MAX_TARGET));

	viewers.set_target(Some(bps(1_000_000))).unwrap();
	assert!(bounds(viewers.set_target(Some(bps(max + 1)))));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(1_000_000)));
	viewers.set_target(Some(Viewers::MAX_TARGET)).unwrap();
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Viewers::MAX_TARGET));
}

/// A held reservation is what requests the send estimate; the allocator alone is not, so
/// a session whose allocator nobody reserves on leaves its transport unsampled.
#[test]
fn a_reservation_requests_the_estimate() {
	let estimate = Producer::new();
	let allocator = Allocator::new(estimate.consume());
	assert!(!estimate.demand().wanted());

	let (_broadcast, track) = track(VIDEO);
	let reservation = allocator.reserve(&track.demand(), bps(1_000_000));
	assert!(estimate.demand().wanted());
	let share = reservation.consume();
	drop(reservation);
	assert!(
		estimate.demand().wanted(),
		"a share read from the reservation still wants it"
	);
	drop(share);
	assert!(!estimate.demand().wanted());
}

/// A held viewer is what requests the receive estimate (and so PROBE); the registry
/// alone is not, so a session holding one opens no PROBE stream.
#[test]
fn a_viewer_requests_the_estimate() {
	let estimate = Producer::new();
	let viewers = Viewers::new(estimate.weak());
	assert!(!estimate.demand().wanted());

	let viewer = viewers.watch(bps(1_000_000)).unwrap();
	assert!(estimate.demand().wanted());
	let grant = viewer.consume();
	drop(viewer);
	assert!(
		estimate.demand().wanted(),
		"a grant read from the viewer still wants it"
	);
	drop(grant);
	assert!(!estimate.demand().wanted());
}

/// A subscription to `track` that a session serving `audience`'s connection made.
fn watched_by(track: &track::Producer, audience: track::Audience) -> track::Subscriber {
	let scope = crate::stats::Session::default()
		.with_audience(Some(audience))
		.egress(crate::Path::default());
	let pending = track.consume().with_stats(scope).subscribe(None).into_inner();
	match pending.poll_ok(&kio::Waiter::noop()) {
		Poll::Ready(Ok(subscriber)) => subscriber,
		_ => panic!("a local track resolves at once"),
	}
}

/// One connection: its estimate, its allocator, and the audience its session tags.
struct Connection {
	estimate: Producer,
	allocator: Allocator,
	audience: track::Audience,
}

impl Connection {
	fn new(estimate: u64) -> Self {
		let producer = Producer::new();
		producer.set(Some(bps(estimate))).unwrap();
		let allocator = Allocator::new(producer.consume());
		let audience = allocator.audience().expect("one connection's allocator");
		Self {
			estimate: producer,
			allocator,
			audience,
		}
	}
}

/// A session's allocator counts only the subscriptions its own connection serves: a track
/// read locally or over another connection claims nothing here, though it still reads what
/// it would get back.
#[test]
fn a_connection_counts_only_its_own_readers() {
	let connection = Connection::new(2_000_000);
	let other = track::Audience::new();

	let (_watched_broadcast, watched) = track(VIDEO);
	let _watched_sub = watched_by(&watched, connection.audience);
	let watched_share = connection.allocator.reserve(&watched.demand(), bps(4_000_000));

	let (_elsewhere_broadcast, elsewhere) = track(VIDEO);
	let _local = elsewhere.subscribe(None);
	let elsewhere_sub = watched_by(&elsewhere, other);
	let elsewhere_share = connection.allocator.reserve(&elsewhere.demand(), bps(4_000_000));

	assert_eq!(watched_share.rate(), Some(bps(2_000_000)));
	assert_eq!(elsewhere_share.rate(), Some(bps(1_000_000)), "what it would get back");

	// This connection starts reading it too, and the split happens.
	let _here = watched_by(&elsewhere, connection.audience);
	assert_eq!(watched_share.rate(), Some(bps(1_000_000)));
	assert_eq!(elsewhere_share.rate(), Some(bps(1_000_000)));
	drop(elsewhere_sub);
	assert_eq!(watched_share.rate(), Some(bps(1_000_000)));
}

/// An unread track follows connections serving another track, rather than an idle failover.
#[test]
fn lowest_ignores_idle_connections_when_another_serves() {
	let primary = Connection::new(4_000_000);
	let backup = Connection::new(1_000_000);
	let allocator = Allocator::lowest([primary.allocator.clone(), backup.allocator.clone()]);

	let (_half_broadcast, half) = track(VIDEO);
	let _half_sub = watched_by(&half, primary.audience);
	let _half_reservation = allocator.reserve(&half.demand(), bps(4_000_000));

	let (_canvas_broadcast, canvas) = track(VIDEO);
	let canvas_reservation = allocator.reserve(&canvas.demand(), bps(4_000_000));

	// The primary serves the half-size rendition. The idle backup's 1 Mb/s estimate
	// does not cap the unread canvas, which follows the primary's 2 Mb/s slice.
	assert_eq!(canvas_reservation.rate(), Some(bps(2_000_000)));
}

/// Moving a viewer between renditions never hands the sender the idle backup's slice.
#[kio::test]
async fn lowest_wakes_on_another_tracks_first_and_last_reader() {
	let primary = Connection::new(4_000_000);
	let backup = Connection::new(1_000_000);
	let _target = primary.allocator.target();
	let allocator = Allocator::lowest([primary.allocator.clone(), backup.allocator.clone()]);

	let broadcast = broadcast::Info::default().produce();
	let half = broadcast
		.create_track("half", track::Info::timed().with_priority(VIDEO))
		.unwrap();
	let canvas = broadcast
		.create_track("canvas", track::Info::timed().with_priority(VIDEO))
		.unwrap();
	let _half = allocator.reserve(&half.demand(), bps(4_000_000));
	let reservation = allocator.reserve(&canvas.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	assert_eq!(grant.changed().await.unwrap(), Some(bps(1_000_000)));
	assert!(!grant.probed());

	let (woken, waiter) = Woken::new();
	assert!(grant.poll_changed(&waiter).is_pending());
	let half_sub = watched_by(&half, primary.audience);
	assert!(woken.woken());
	assert_eq!(grant.changed().await.unwrap(), Some(bps(1_600_000)));
	assert!(grant.probed());

	// The viewer joins canvas before leaving half, then switches back the same way.
	let canvas_sub = watched_by(&canvas, primary.audience);
	assert!(grant.poll_changed(&waiter).is_pending());
	drop(half_sub);
	assert_eq!(grant.changed().await.unwrap(), Some(bps(3_200_000)));
	let half_sub = watched_by(&half, primary.audience);
	assert_eq!(grant.changed().await.unwrap(), Some(bps(1_600_000)));
	drop(canvas_sub);
	assert!(grant.poll_changed(&waiter).is_pending());

	primary.estimate.set(None).unwrap();
	assert_eq!(grant.changed().await.unwrap(), None);
	assert!(!grant.probed());
	primary.estimate.set(Some(bps(4_000_000))).unwrap();
	assert_eq!(grant.changed().await.unwrap(), Some(bps(1_600_000)));

	let (woken, waiter) = Woken::new();
	assert!(grant.poll_changed(&waiter).is_pending());
	drop(half_sub);
	assert!(woken.woken());
	assert_eq!(grant.changed().await.unwrap(), Some(bps(1_000_000)));
	assert!(!grant.probed());
}

/// The connection's readers joining or leaving wake a share parked on its sibling, as demand does.
#[kio::test]
async fn a_connections_reader_leaving_wakes_its_siblings() {
	let connection = Connection::new(2_000_000);

	let (_mine_broadcast, mine) = track(VIDEO);
	let _mine_sub = watched_by(&mine, connection.audience);
	let mine_reserved = connection.allocator.reserve(&mine.demand(), bps(4_000_000));
	let mut mine_share = mine_reserved.consume();

	let (_sibling_broadcast, sibling) = track(VIDEO);
	// A local reader keeps the track wanted throughout, so only the connection's moves.
	let _local = sibling.subscribe(None);
	let sibling_sub = watched_by(&sibling, connection.audience);
	let _sibling_share = connection.allocator.reserve(&sibling.demand(), bps(4_000_000));
	assert_eq!(mine_share.changed().await.unwrap(), Some(bps(1_000_000)));

	drop(sibling_sub);
	assert_eq!(mine_share.changed().await.unwrap(), Some(bps(2_000_000)));
	let _again = watched_by(&sibling, connection.audience);
	assert_eq!(mine_share.changed().await.unwrap(), Some(bps(1_000_000)));
}

/// A track on several connections follows the lowest slice among those reading it, and a
/// connection whose readers left sets no ceiling, so the sender is not held to its slice.
#[test]
fn lowest_follows_the_lowest_reading_connection() {
	let primary = Connection::new(2_000_000);
	let backup = Connection::new(1_000_000);
	let allocator = Allocator::lowest([primary.allocator.clone(), backup.allocator.clone()]);

	let (_broadcast, producer) = track(VIDEO);
	let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	// Nobody reads it yet: the lowest slice it would get back.
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	assert_eq!(registered(&allocator), 2, "one claim per connection");

	let primary_sub = watched_by(&producer, primary.audience);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)), "only the primary reads it");
	let backup_sub = watched_by(&producer, backup.audience);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));

	// The backup's readers leave: the primary alone sets the rate again.
	drop(backup_sub);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));
	drop(primary_sub);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));

	// A connection with no estimate drops out, and none at all is "hold your rate".
	backup.estimate.set(None).unwrap();
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));
	primary.estimate.set(None).unwrap();
	assert_eq!(reservation.rate(), None);

	// A reader without an estimate holds the rate rather than following an idle connection.
	backup.estimate.set(Some(bps(1_000_000))).unwrap();
	let primary_sub = watched_by(&producer, primary.audience);
	assert_eq!(reservation.rate(), None, "the only reader has no estimate");
	drop(primary_sub);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));

	reservation.update(bps(500_000));
	primary.estimate.set(Some(bps(2_000_000))).unwrap();
	assert_eq!(
		reservation.rate(),
		Some(bps(500_000)),
		"the ceiling moved on every connection"
	);
	drop(reservation);
	assert_eq!(registered(&allocator), 0);
}

/// The headline case: a sender following the primary's collapsed slice is handed the
/// backup's once the primary is lost, rather than holding the last slice it was granted.
#[kio::test]
async fn losing_the_primary_hands_over_the_backup() {
	let primary = Connection::new(4_000_000);
	let backup = Connection::new(3_000_000);
	let allocator = Allocator::lowest([primary.allocator.clone(), backup.allocator.clone()]);

	let (_broadcast, producer) = track(VIDEO);
	let primary_sub = watched_by(&producer, primary.audience);
	let _backup_sub = watched_by(&producer, backup.audience);
	let reservation = allocator.reserve(&producer.demand(), bps(10_000_000));
	let mut rate = reservation.consume();
	assert_eq!(rate.changed().await.unwrap(), Some(bps(3_000_000)));

	// The primary's queue fills, so its estimate collapses and the sender follows it down.
	primary.estimate.set(Some(bps(200_000))).unwrap();
	assert_eq!(rate.changed().await.unwrap(), Some(bps(200_000)));

	// Then it is lost: its subscriptions end with its session, and so does its estimate.
	drop(primary_sub);
	let Connection { estimate, .. } = primary;
	drop(estimate);
	assert_eq!(rate.changed().await.unwrap(), Some(bps(3_000_000)));

	// Once every connection is gone for good, so is the rate.
	drop(backup.estimate);
	assert!(rate.changed().await.is_err());
}

/// A combined slice is probed only while every connection it follows is, since the lowest
/// can rise only once each of them can.
#[test]
fn lowest_is_probed_once_every_counted_connection_is() {
	let primary = Connection::new(2_000_000);
	let backup = Connection::new(1_000_000);
	let allocator = Allocator::lowest([primary.allocator.clone(), backup.allocator.clone()]);
	let (_broadcast, producer) = track(VIDEO);
	let _primary_sub = watched_by(&producer, primary.audience);
	let backup_sub = watched_by(&producer, backup.audience);
	let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	let grant = reservation.consume();

	let _primary_target = primary.allocator.target();
	assert!(!grant.probed(), "the backup counts and nobody probes it");
	drop(backup_sub);
	assert!(grant.probed(), "only the probed primary counts");
	assert!(
		allocator.target().poll_changed(&kio::Waiter::noop()).is_pending(),
		"a combined allocator probes for nothing itself"
	);
	allocator.set_target(Some(Rate::ZERO));
	assert!(!grant.probed(), "the override reaches every connection");
}

/// A stateless read drops a connection gone for good, as a poll does, and a connection
/// passed twice claims once.
#[test]
fn lowest_drops_a_gone_connection_when_read() {
	let primary = Connection::new(200_000);
	let backup = Connection::new(3_000_000);
	let allocator = Allocator::lowest([
		primary.allocator.clone(),
		backup.allocator.clone(),
		primary.allocator.clone(),
	]);
	let (_broadcast, producer) = track(VIDEO);
	let reservation = allocator.reserve(&producer.demand(), bps(10_000_000));
	assert_eq!(registered(&allocator), 2, "one claim per connection");
	assert_eq!(reservation.rate(), Some(bps(200_000)));

	drop(primary.estimate);
	assert_eq!(reservation.rate(), Some(bps(3_000_000)));
	assert_eq!(reservation.consume().peek(), Some(bps(3_000_000)));
}

/// Combining flattens, so a combination of combinations claims once per connection.
#[test]
fn lowest_flattens() {
	let connections: Vec<_> = (1..=3).map(|mbps| Connection::new(mbps * 1_000_000)).collect();
	let inner = Allocator::lowest([connections[0].allocator.clone(), connections[1].allocator.clone()]);
	let allocator = Allocator::lowest([inner, connections[2].allocator.clone()]);
	let (_broadcast, producer) = track(VIDEO);
	let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	assert_eq!(registered(&allocator), 3);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	assert_eq!(Allocator::lowest([]).reserve(&producer.demand(), bps(1)).rate(), None);
}

// Compare real reservations against a two-pass model. Select by subscription
// first, then divide each estimate equally between its video tracks.
proptest::proptest! {
	#[test]
	fn lowest_matches_readers_then_serving_then_all(
		links in proptest::collection::vec(
			(proptest::option::of(0u64..=10_000), proptest::bool::ANY, proptest::bool::ANY, proptest::bool::ANY),
			0..8,
		)
	) {
		let (_broadcast, half) = track(VIDEO);
		let (_other, canvas) = track(VIDEO);
		let mut subscriptions = Vec::new();
		let mut targets = Vec::new();
		let mut connections = Vec::new();
		for &(estimate, reads_half, reads_canvas, probes) in &links {
			let link = Connection::new(0);
			link.estimate.set(estimate.map(bps)).unwrap();
			if reads_half {
				subscriptions.push(watched_by(&half, link.audience));
			}
			if reads_canvas {
				subscriptions.push(watched_by(&canvas, link.audience));
			}
			if probes {
				targets.push(link.allocator.target());
			}
			connections.push(link);
		}
		let allocator = Allocator::lowest(connections.iter().map(|link| link.allocator.clone()));
		let _half = allocator.reserve(&half.demand(), bps(10_000));
		let reservation = allocator.reserve(&canvas.demand(), bps(10_000));

		let readers = links.iter().any(|link| link.2);
		let serving = links.iter().any(|link| link.1);
		let mut selected = links.iter()
			.filter(|&&(_, half, canvas, _)| if readers { canvas } else { !serving || half })
			.filter_map(|&(rate, half, _, probes)| {
				// Half was registered first, leaving canvas the odd bit.
				rate.map(|rate| {
					let budget = if probes { rate - rate.div_ceil(5) } else { rate };
					(if half { budget.div_ceil(2) } else { budget }, probes)
				})
			});
		let expected = selected.clone().map(|(rate, _)| bps(rate)).min();
		proptest::prop_assert_eq!(reservation.rate(), expected);
		proptest::prop_assert_eq!(reservation.consume().probed(), expected.is_some() && selected.all(|(_, probes)| probes));
	}
}

/// One session sharing an allocator that follows its sessions, polled by hand.
struct Sharing {
	estimate: Producer,
	audience: track::Audience,
	adoption: Adoption,
	_target: Option<Target>,
}

impl Sharing {
	fn new(allocator: &Allocator, estimate: Option<Rate>) -> Self {
		Self::opened_by(Side::Accepted, allocator, estimate)
	}

	fn opened_by(side: Side, allocator: &Allocator, estimate: Option<Rate>) -> Self {
		Self::session(side, allocator, estimate, false)
	}

	fn session(side: Side, allocator: &Allocator, estimate: Option<Rate>, probes: bool) -> Self {
		let allocator = allocator.adopt(side);
		let producer = Producer::for_session(probes);
		producer.set(estimate).unwrap();
		Self {
			estimate: producer,
			audience: allocator.audience().expect("one registry"),
			adoption: allocator.adoption().expect("no estimate of its own"),
			_target: probes.then(|| allocator.target()),
		}
	}

	/// What the session's driver does each turn, with an estimate that is always sampled.
	fn turn(&mut self, waiter: &kio::Waiter) {
		self.adoption.poll(Some(&self.estimate), waiter);
		self.adoption.publish();
	}
}

/// The best session reading a reserved track sets the rate, whichever it reads: a slow viewer
/// affects only itself, and an idle one, however fast, says nothing of the path now.
#[test]
fn sharing_sessions_follow_the_best_reader() {
	let allocator = Allocator::unlimited();
	let (_video_broadcast, video) = track(VIDEO);
	let (_catalog_broadcast, catalog) = track(VIDEO);
	let reservation = allocator.reserve(&video.demand(), bps(10_000_000));
	let mut sessions: Vec<_> = [Some(1_000_000), Some(4_000_000), Some(9_000_000), None]
		.map(|estimate| Sharing::new(&allocator, estimate.map(bps)))
		.into();
	let turn = |sessions: &mut Vec<Sharing>| {
		sessions
			.iter_mut()
			.for_each(|session| session.turn(&kio::Waiter::noop()))
	};

	// A subscription to a track nothing reserved is no reason to count.
	let _catalogs: Vec<_> = sessions
		.iter()
		.map(|session| watched_by(&catalog, session.audience))
		.collect();
	turn(&mut sessions);
	assert_eq!(reservation.rate(), None, "nobody reads the video");
	assert!(
		sessions.iter().all(|session| !session.estimate.demand().wanted()),
		"sampled for nothing"
	);

	let slow = watched_by(&video, sessions[0].audience);
	turn(&mut sessions);
	assert_eq!(
		reservation.rate(),
		Some(bps(1_000_000)),
		"alone, the slow one is the best"
	);
	let fast = watched_by(&video, sessions[1].audience);
	turn(&mut sessions);
	assert_eq!(reservation.rate(), Some(bps(4_000_000)));
	let _unmeasured = watched_by(&video, sessions[3].audience);
	turn(&mut sessions);
	assert_eq!(reservation.rate(), Some(bps(4_000_000)));

	// The fast one pauses, then the slow one, and the senders hold.
	drop(fast);
	turn(&mut sessions);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	drop(slow);
	turn(&mut sessions);
	assert_eq!(reservation.rate(), None);
	assert!(!sessions[0].estimate.demand().wanted());

	// One that closes while reading is withdrawn.
	let _reading = watched_by(&video, sessions[2].audience);
	turn(&mut sessions);
	assert_eq!(reservation.rate(), Some(bps(9_000_000)));
	sessions.remove(2);
	assert_eq!(reservation.rate(), None);
}

/// A dialed session sets the rate over any accepted one, faster or slower, but only while it
/// reads: its relay's audience is why, and an idle relay has none.
#[test]
fn a_dialed_session_outranks_the_accepted_while_it_reads() {
	let allocator = Allocator::unlimited();
	let (_broadcast, video) = track(VIDEO);
	let reservation = allocator.reserve(&video.demand(), bps(10_000_000));
	let mut uplink = Sharing::opened_by(Side::Dialed, &allocator, Some(bps(2_000_000)));
	let mut viewer = Sharing::new(&allocator, Some(bps(5_000_000)));
	let _watching = watched_by(&video, viewer.audience);
	let mut rate = |uplink: &mut Sharing, estimate| {
		viewer.estimate.set(Some(bps(estimate))).unwrap();
		uplink.turn(&kio::Waiter::noop());
		viewer.turn(&kio::Waiter::noop());
		reservation.rate()
	};
	assert_eq!(rate(&mut uplink, 5_000_000), Some(bps(5_000_000)), "nobody relayed");

	let relayed = watched_by(&video, uplink.audience);
	for estimate in [5_000_000, 1_000_000] {
		assert_eq!(rate(&mut uplink, estimate), Some(bps(2_000_000)));
	}
	// Without an estimate, the relay's audience still keeps the viewer's from applying.
	uplink.estimate.set(None).unwrap();
	assert_eq!(rate(&mut uplink, 1_000_000), None);

	drop(relayed);
	assert_eq!(rate(&mut uplink, 1_000_000), Some(bps(1_000_000)), "it went idle");
}

/// The sessions share one division: a track any of them reads claims its slice from the others'.
#[test]
fn sharing_sessions_divide_one_estimate() {
	let allocator = Allocator::unlimited();
	let (_low_broadcast, low) = track(VIDEO);
	let (_high_broadcast, high) = track(VIDEO);
	let low_reservation = allocator.reserve(&low.demand(), bps(1_000_000));
	let high_reservation = allocator.reserve(&high.demand(), bps(4_000_000));
	let mut sessions = [2_000_000, 3_000_000].map(|estimate| Sharing::new(&allocator, Some(bps(estimate))));
	let _low = watched_by(&low, sessions[0].audience);
	let _high = watched_by(&high, sessions[1].audience);
	// A local reader is no viewer, so its track claims nothing.
	let (_local_broadcast, local) = track(VIDEO);
	let _local = local.subscribe(None);
	let _local_reservation = allocator.reserve(&local.demand(), bps(4_000_000));
	sessions
		.iter_mut()
		.for_each(|session| session.turn(&kio::Waiter::noop()));
	assert_eq!(low_reservation.rate(), Some(bps(1_000_000)));
	assert_eq!(high_reservation.rate(), Some(bps(2_000_000)));
}

/// A QUIC viewer cannot probe a TCP relay's path. Changing the selected session
/// must wake a parked sender even if both report exactly the same raw rate.
#[test]
fn shared_headroom_follows_the_selected_transport() {
	let allocator = Allocator::unlimited();
	let (_broadcast, video) = track(VIDEO);
	let reservation = allocator.reserve(&video.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let estimate = Some(bps(4_500_000));
	let mut viewer = Sharing::session(Side::Accepted, &allocator, estimate, true);
	let _local = watched_by(&video, viewer.audience);
	viewer.turn(&kio::Waiter::noop());
	let (woken, waiter) = Woken::new();
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(3_600_000)));
	assert!(grant.probed());

	// A dialed relay wins by side. An accepted TCP viewer wins the tie on usable budget.
	for side in [Side::Dialed, Side::Accepted] {
		let mut tcp = Sharing::opened_by(side, &allocator, estimate);
		let remote = watched_by(&video, tcp.audience);
		assert!(grant.poll_changed(&waiter).is_pending());
		woken.take();
		tcp.turn(&kio::Waiter::noop());
		assert!(woken.take());
		assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(4_000_000)));
		assert!(!grant.probed());

		drop(remote);
		tcp.turn(&kio::Waiter::noop());
		assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(3_600_000)));
		assert!(grant.probed());
	}
}

/// Nothing but events: a session parked on its turn wakes as a reservation, its reader or the
/// reader's leaving makes it count or stop, and not for another session's reader.
#[test]
fn a_sharing_session_wakes_as_it_starts_and_stops_counting() {
	let allocator = Allocator::unlimited();
	let (_broadcast, video) = track(VIDEO);
	let mut session = Sharing::new(&allocator, Some(bps(1_000_000)));
	let other = Sharing::new(&allocator, Some(bps(2_000_000)));
	let reader = watched_by(&video, session.audience);
	let (woken, waiter) = Woken::new();
	session.turn(&waiter);
	woken.take();

	let reservation = allocator.reserve(&video.demand(), bps(10_000_000));
	assert!(woken.take(), "a reservation");
	session.turn(&waiter);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	// Taking the estimate may wake its own session once more.
	session.turn(&waiter);
	woken.take();

	let elsewhere = watched_by(&video, other.audience);
	drop(elsewhere);
	assert!(!woken.take(), "another session's reader");

	drop(reader);
	assert!(woken.take(), "its reader left");
	session.turn(&waiter);
	assert_eq!(reservation.rate(), None);
	session.turn(&waiter);
	woken.take();
	let _reader = watched_by(&video, session.audience);
	assert!(woken.take(), "its reader came back");
	session.turn(&waiter);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	session.turn(&waiter);
	woken.take();

	drop(reservation);
	assert!(woken.take(), "nothing reserves");
	session.turn(&waiter);
	assert!(!session.estimate.demand().wanted());
}

/// An allocator that brings its own estimate keeps it, whatever sessions share it.
#[test]
fn an_estimate_of_its_own_is_kept() {
	let estimate = Producer::new();
	for allocator in [
		Allocator::new(estimate.consume()),
		Allocator::detached(),
		Allocator::lowest([]),
	] {
		assert!(allocator.adopt(Side::Dialed).adoption().is_none());
	}
}

// Random joins, leaves, reads, reservations and estimates, each turned only when woken as a
// driver is, against the rule computed from scratch.
proptest::proptest! {
	#[test]
	fn sharing_matches_the_best_reader_from_scratch(
		steps in proptest::collection::vec((0usize..6, 0usize..4, 0usize..3, proptest::option::of(1u64..=1_000)), 1..60),
	) {
		const CEILING: u64 = 1_000;
		let side = |at| if at == 0 { Side::Dialed } else { Side::Accepted };
		let allocator = Allocator::unlimited();
		let tracks: Vec<_> = (0..3).map(|_| track(VIDEO)).collect();
		let mut reservations: [Option<Reservation>; 3] = Default::default();
		// Each session, its wakeups, its estimate and its reader of each track.
		type Slot = (Sharing, std::sync::Arc<Woken>, kio::Waiter, Option<u64>, [Option<track::Subscriber>; 3]);
		let mut sessions: [Option<Slot>; 4] = Default::default();
		for (op, at, which, rate) in steps {
			match op {
				0 => {
					let sharing = Sharing::session(side(at), &allocator, rate.map(bps), at % 2 == 0);
					let (woken, waiter) = Woken::new();
					let mut slot = (sharing, woken, waiter, rate, Default::default());
					slot.0.turn(&slot.2);
					sessions[at] = Some(slot);
				}
				1 => sessions[at] = None,
				2 => reservations[which] = Some(allocator.reserve(&tracks[which].1.demand(), bps(CEILING))),
				3 => reservations[which] = None,
				4 => if let Some((sharing, _, _, _, readers)) = &mut sessions[at] {
					readers[which] = match readers[which].take() {
						Some(_) => None,
						None => Some(watched_by(&tracks[which].1, sharing.audience)),
					};
				},
				_ => if let Some((sharing, _, waiter, estimate, _)) = &mut sessions[at] {
					// The sampler moves it within the session's own turn.
					*estimate = rate;
					sharing.estimate.set(rate.map(bps)).unwrap();
					sharing.turn(waiter);
				},
			}
			for (sharing, woken, waiter, _, _) in sessions.iter_mut().flatten() {
				// A turn may wake its own session as it takes or lets go of the estimate, but settles.
				let turns = (0..4).take_while(|_| woken.take()).map(|_| sharing.turn(waiter)).count();
				proptest::prop_assert!(turns < 4, "a session keeps waking itself");
			}

			let reserved = |index: usize| reservations[index].is_some();
			let counting: Vec<_> = sessions.iter().enumerate()
				.filter_map(|(at, slot)| Some((side(at), slot.as_ref()?)))
				.filter(|(_, (.., readers))| (0..3).any(|index| reserved(index) && readers[index].is_some()))
				.collect();
			let dialed = counting.iter().any(|(side, _)| *side == Side::Dialed);
			let best = counting.iter()
				.filter(|(side, _)| !dialed || *side == Side::Dialed)
				.filter_map(|(_, (session, _, _, estimate, _))| {
					let rate = (*estimate)?;
					Some(if session._target.is_some() { rate * 4 / 5 } else { rate })
				})
				.max();
			let read = |index: usize| sessions.iter().flatten().any(|(.., readers)| readers[index].is_some());
			// Every ceiling is alike, so the division is an even one, odd bits to the last served.
			let claims = (0..3).filter(|&index| reserved(index) && read(index)).count() as u64;
			for (index, reservation) in reservations.iter().enumerate() {
				let Some(reservation) = reservation else { continue };
				let sharers = claims + u64::from(!read(index));
				match (reservation.rate(), best) {
					(rate, None) => proptest::prop_assert_eq!(rate, None),
					(Some(rate), Some(best)) => {
						let even = best.min(sharers * CEILING) / sharers;
						proptest::prop_assert!((even..=even + 1).contains(&rate.as_bps()), "{:?} of {}/{}", rate, best, sharers);
					}
					(None, best) => proptest::prop_assert!(false, "no rate with {best:?} read"),
				}
			}
		}
	}
}

#[test]
fn adoption_follows_the_largest_media_budget() {
	let allocator = Allocator::unlimited();
	let (_broadcast, video) = track(VIDEO);
	let reservation = allocator.reserve(&video.demand(), bps(6_000_000));
	let grant = reservation.consume();
	let mut quic = Sharing::session(Side::Accepted, &allocator, Some(bps(4_500_000)), true);
	let mut tcp = Sharing::new(&allocator, Some(bps(4_000_000)));
	let _first = watched_by(&video, quic.audience);
	let _second = watched_by(&video, tcp.audience);
	quic.turn(&kio::Waiter::noop());
	tcp.turn(&kio::Waiter::noop());
	assert_eq!(grant.peek(), Some(bps(4_000_000)));
	assert!(!grant.probed());

	// Retargeting changes which path wins even without another session turn.
	allocator.set_target(Some(Rate::ZERO));
	assert_eq!(grant.peek(), Some(bps(4_500_000)));
	assert!(!grant.probed());
	allocator.set_target(None);
	assert_eq!(grant.peek(), Some(bps(4_000_000)));
	// Keep the unprobed session on a tie, then switch as soon as it falls behind.
	tcp.estimate.set(Some(bps(3_600_000))).unwrap();
	tcp.turn(&kio::Waiter::noop());
	assert_eq!(grant.peek(), Some(bps(3_600_000)));
	assert!(!grant.probed());
	tcp.estimate.set(Some(bps(3_599_999))).unwrap();
	tcp.turn(&kio::Waiter::noop());
	assert!(grant.probed());
	drop(tcp);
	assert_eq!(grant.peek(), Some(bps(3_600_000)));
	assert!(grant.probed());
}

#[test]
fn nested_grants_keep_their_budget_and_probe_status() {
	let (_broadcast, video) = track(VIDEO);
	for lowest in [false, true] {
		let producer = Producer::for_session(true);
		producer.set(Some(bps(5_000_000))).unwrap();
		let parent = Allocator::new(producer.consume());
		let _target = parent.target();
		let source = if lowest {
			Allocator::lowest([parent.clone()])
		} else {
			parent.clone()
		};
		let reservation = source.reserve(&video.demand(), bps(6_000_000));
		let nested = Allocator::new(reservation.consume());
		let _nested_target = nested.target();
		let claim = nested.reserve(&video.demand(), bps(6_000_000));
		let grant = claim.consume();
		assert_eq!(grant.peek(), Some(bps(4_000_000)));
		assert!(grant.probed());
		parent.set_target(Some(Rate::ZERO));
		assert_eq!(grant.peek(), Some(bps(5_000_000)));
		assert!(!grant.probed());
	}
}
