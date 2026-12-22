use super::*;
use crate::broadcast;

#[test]
fn a_limit_reports_each_change_to_every_clone() {
	let cap = Cap::new(Rate::from_kbps(8));
	let limit = Limit::default();
	let mut watch = limit.clone();
	assert_eq!(watch.get(), None);
	assert!(watch.poll_changed(&kio::Waiter::noop()).is_pending());

	limit.set(cap);
	assert_eq!(watch.poll_changed(&kio::Waiter::noop()), Poll::Ready(Some(cap)));
	assert!(watch.poll_changed(&kio::Waiter::noop()).is_pending());

	// A clone starts at the current cap.
	let mut late = limit.clone();
	assert!(late.poll_changed(&kio::Waiter::noop()).is_pending());
	limit.set(None);
	assert_eq!(late.poll_changed(&kio::Waiter::noop()), Poll::Ready(None));
}

#[test]
fn a_limit_get_marks_the_cap_seen() {
	let low = Cap::new(Rate::from_kbps(8));
	let high = Cap::new(Rate::from_kbps(16));
	let limit = Limit::new(low);
	let mut watch = limit.clone();

	// A cap read between the clone and a restore still reports the restore.
	limit.set(high);
	assert_eq!(watch.get(), Some(high));
	limit.set(low);
	assert_eq!(watch.poll_changed(&kio::Waiter::noop()), Poll::Ready(Some(low)));
}

/// Priorities matching `hang`'s, which is what the allocator sees in practice.
const AUDIO: i8 = 80;
const VIDEO: i8 = 60;

/// Divide `estimate` among `wants`, returning the slice for `id`, or `None` when `id`
/// isn't among them.
fn allocate(estimate: Rate, wants: &[Want], id: u64) -> Option<Rate> {
	let entries = wants.iter().map(|want| (*want, track::AudienceState::Active));
	plan(estimate, entries).grant(id)
}

/// A division of `estimate` among `entries`, in registration order, with no tracks to watch.
fn plan(estimate: Rate, entries: impl IntoIterator<Item = (Want, track::AudienceState)>) -> Plan {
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
					true => track::AudienceState::Active,
					false => track::AudienceState::Idle,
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
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
struct Woken(std::sync::atomic::AtomicBool);

#[cfg(feature = "async")]
impl std::task::Wake for Woken {
	fn wake(self: std::sync::Arc<Self>) {
		self.wake_by_ref();
	}

	fn wake_by_ref(self: &std::sync::Arc<Self>) {
		self.0.store(true, std::sync::atomic::Ordering::SeqCst);
	}
}

#[cfg(feature = "async")]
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
}

/// Regression: a share whose slice didn't move still has to leave the estimate's
/// waker armed. Reservations cap the slice, so most estimate changes don't reach
/// it, and a poll that returned the value without arming anything would park the
/// encoder with nothing left to wake it.
#[kio::test]
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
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
	assert_eq!(sibling.rate(), Some(bps(1_000_000)));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(12_000_000)));

	retired.update(Rate::ZERO);
	assert_eq!(retired.rate(), Some(Rate::ZERO));
	assert_eq!(replacement.rate(), Some(bps(1_500_000)));
	assert_eq!(sibling.rate(), Some(bps(1_500_000)));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(8_000_000)));
	retired.update(Rate::ZERO);
	assert!(target.poll_changed(&waiter).is_pending());

	// The registration remains usable, so an encoder may resume in place.
	retired.update(bps(4_000_000));
	assert_eq!(sibling.rate(), Some(bps(1_000_000)));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(12_000_000)));
	assert!(encoder.demand().is_wanted());
}

/// A reader parked on `changed` has to be woken by its own reservation moving, not
/// just by the estimate or a sibling: the encoder is sitting in a `select!` on it.
#[kio::test]
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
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

/// The target sums every reservation, demanded or not, and follows each one
/// being added, moved, released, or pruned with its track, waking the session
/// that follows it.
#[test]
#[cfg(feature = "async")]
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
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(4_000_000)));

	// Nobody watches this one, which is exactly the rung that must still be funded.
	let (_idle_broadcast, idle_track) = track(VIDEO);
	let idle = allocator.reserve(&idle_track.demand(), bps(1_000_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(5_000_000)));

	idle.update(bps(2_000_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(6_000_000)));

	drop(watched);
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(2_000_000)));

	// A closed track's claim leaves with the next registration, even while its
	// reservation is still held.
	idle_track.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	let (_other_broadcast, other) = track(VIDEO);
	let _other = allocator.reserve(&other.demand(), bps(500_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(500_000)));
	drop(idle);
	assert!(
		target.poll_changed(&waiter).is_pending(),
		"a pruned claim is not released twice"
	);
}

/// A reservation is probed while a session follows its allocator's target, and a
/// reader parked on an unchanged slice is woken when that flips.
#[test]
#[cfg(feature = "async")]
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
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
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
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
	assert!(grant.probed());

	drop(target);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
	assert!(!grant.probed());
	assert!(!estimate.consume().probed(), "a whole estimate is never probed");
}

/// A viewer cap limits the grant without hiding the uplink probe state.
#[test]
#[cfg(feature = "async")]
fn capped_allocator_preserves_probed() {
	let connection = Connection::new(2_000_000);
	let cap = Producer::new();
	cap.set(Some(bps(500_000))).unwrap();
	let allocator = connection.allocator.capped(&Allocator::new(cap.consume()));
	let (_broadcast, producer) = track(VIDEO);
	let _sub = watched_by(&producer, connection.audience);
	let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let _target = connection.allocator.target();
	let waiter = kio::Waiter::noop();
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(500_000)));
	assert_eq!(grant.peek(), Some(bps(500_000)));
	assert!(grant.probed(), "the cap must not clear the uplink probe state");
	cap.set(None).unwrap();
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
	allocator.set_target(Some(Rate::ZERO));
	assert!(!grant.probed());
}

#[test]
fn releasing_a_cap_restores_the_ceiling_without_an_uplink_estimate() {
	let cap = Producer::new();
	cap.set(Some(bps(500_000))).unwrap();
	let allocator = Allocator::unlimited().capped(&Allocator::new(cap.consume()));
	let (_broadcast, producer) = track(VIDEO);
	let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let waiter = kio::Waiter::noop();
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(500_000)));
	cap.set(None).unwrap();
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(4_000_000)));
	reservation.update(bps(2_000_000));
	assert_eq!(grant.peek(), Some(bps(2_000_000)));
	assert!(!grant.probed());
}

/// The override replaces the sum for every clone until it is cleared.
#[test]
fn an_override_replaces_the_sum() {
	let allocator = Allocator::unlimited();
	let mut target = allocator.target();
	let waiter = kio::Waiter::noop();

	let (_broadcast, producer) = track(VIDEO);
	let _reserved = allocator.reserve(&producer.demand(), bps(4_000_000));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(4_000_000)));

	allocator.clone().set_target(Some(Rate::ZERO));
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(Rate::ZERO));

	allocator.set_target(None);
	assert_eq!(target.poll_changed(&waiter), Poll::Ready(bps(4_000_000)));
}

/// Several broadcasts on one connection each read their own slice of the receive
/// estimate, max-min fair by ceiling, so together they never claim more than it.
#[test]
fn viewers_split_the_estimate_max_min_fair() {
	let estimate = Producer::new();
	let viewers = Viewers::new(estimate.weak());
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

/// The connection's readers joining or leaving wake a share parked on its sibling, as demand does.
#[kio::test]
#[cfg(feature = "async")]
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
	// Nobody reads it yet: the highest slice it would get back.
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));
	assert_eq!(registered(&allocator), 2, "one claim per connection");

	let primary_sub = watched_by(&producer, primary.audience);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)), "only the primary reads it");
	let backup_sub = watched_by(&producer, backup.audience);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));

	// The backup's readers leave: the primary alone sets the rate again.
	drop(backup_sub);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));
	drop(primary_sub);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));

	// A connection with no estimate drops out, and none at all is "hold your rate".
	primary.estimate.set(None).unwrap();
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	backup.estimate.set(None).unwrap();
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
#[cfg(feature = "async")]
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
#[cfg(feature = "async")]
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
	let primary = Connection::new(3_000_000);
	let backup = Connection::new(200_000);
	let allocator = Allocator::lowest([
		primary.allocator.clone(),
		backup.allocator.clone(),
		primary.allocator.clone(),
	]);
	let (_broadcast, producer) = track(VIDEO);
	let reservation = allocator.reserve(&producer.demand(), bps(10_000_000));
	assert_eq!(registered(&allocator), 2, "one claim per connection");
	assert_eq!(reservation.rate(), Some(bps(3_000_000)));

	drop(primary.estimate);
	assert_eq!(reservation.rate(), Some(bps(200_000)));
	assert_eq!(reservation.consume().peek(), Some(bps(200_000)));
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
	assert_eq!(reservation.rate(), Some(bps(3_000_000)));
	assert_eq!(Allocator::lowest([]).reserve(&producer.demand(), bps(1)).rate(), None);
}

/// Every bit per second [`Allocator::set_target`] or the reservations ask `connection` to probe for.
fn probe_target(connection: &Connection) -> Rate {
	match connection.allocator.target().poll_changed(&kio::Waiter::noop()) {
		Poll::Ready(target) => target,
		Poll::Pending => unreachable!("the first poll reports the target"),
	}
}

/// A reservation made before anything joined claims on each member as it joins, follows
/// the fastest while nobody reads the track, and holds its rate again once they have all left.
#[test]
fn a_set_follows_its_members_as_they_come_and_go() {
	let set = Lowest::new();
	let (_broadcast, producer) = track(VIDEO);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let waiter = kio::Waiter::noop();
	assert_eq!(reservation.rate(), None);
	assert!(!grant.probed());
	assert!(grant.poll_changed(&waiter).is_pending());

	let first = Connection::new(1_000_000);
	assert!(!first.estimate.demand().wanted());
	let first_member = set.add(first.allocator.clone());
	assert_eq!(registered(&first.allocator), 1);
	assert!(first.estimate.demand().wanted(), "joining requests the estimate");
	assert_eq!(probe_target(&first), bps(4_000_000));
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	assert_eq!(grant.peek(), Some(bps(1_000_000)));
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(1_000_000)));

	let second = Connection::new(3_000_000);
	let second_member = set.add(second.allocator.clone());
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(3_000_000)));

	drop(second_member);
	assert_eq!(registered(&second.allocator), 0);
	assert_eq!(probe_target(&second), Rate::ZERO);
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(1_000_000)));
	assert!(
		!second.estimate.demand().wanted(),
		"leaving stops requesting the estimate"
	);

	drop(first_member);
	assert_eq!(reservation.rate(), None);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(None))));
	assert!(
		grant.poll_changed(&waiter).is_pending(),
		"the set can still take members"
	);
}

/// The headline case: a congested viewer reading only the audio, or nothing, never caps the
/// video another viewer reads, though it does cap the track they share.
#[test]
fn a_slow_viewer_caps_only_what_it_reads() {
	let set = Lowest::new();
	let fast = Connection::new(8_000_000);
	let slow = Connection::new(100_000);
	let idle = Connection::new(10_000);
	let _members = [&fast, &slow, &idle].map(|viewer| set.add(viewer.allocator.clone()));

	let (_audio_broadcast, audio) = track(AUDIO);
	let (_video_broadcast, video) = track(VIDEO);
	let allocator = set.allocator();
	let audio_share = allocator.reserve(&audio.demand(), bps(128_000));
	let video_share = allocator.reserve(&video.demand(), bps(4_000_000));

	let _fast_audio = watched_by(&audio, fast.audience);
	let _fast_video = watched_by(&video, fast.audience);
	assert_eq!(audio_share.rate(), Some(bps(128_000)));
	assert_eq!(video_share.rate(), Some(bps(4_000_000)), "nobody else reads it");

	let _slow_audio = watched_by(&audio, slow.audience);
	assert_eq!(audio_share.rate(), Some(bps(100_000)), "the shared track adapts");
	assert_eq!(
		video_share.rate(),
		Some(bps(4_000_000)),
		"the slow viewer reads no video"
	);

	let slow_video = watched_by(&video, slow.audience);
	assert_eq!(
		video_share.rate(),
		Some(Rate::ZERO),
		"audio takes all the slow viewer has"
	);
	drop(slow_video);
	assert_eq!(video_share.rate(), Some(bps(4_000_000)));
}

/// A sender parked while nothing had joined is woken by the first member, by a member
/// leaving, and by the set closing.
#[kio::test]
#[cfg(feature = "async")]
async fn membership_wakes_a_parked_reader() {
	let set = Lowest::new();
	let (_broadcast, producer) = track(VIDEO);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let first = Connection::new(2_000_000);
	let second = Connection::new(1_000_000);

	let (woken, waiter) = Woken::new();
	assert!(grant.poll_changed(&waiter).is_pending());
	let first_member = set.add(first.allocator.clone());
	assert!(woken.woken(), "a member joining must wake the reader");
	assert_eq!(grant.changed().await.unwrap(), Some(bps(2_000_000)));
	let second_member = set.add(second.allocator.clone());

	let (woken, waiter) = Woken::new();
	assert!(grant.poll_changed(&waiter).is_pending());
	drop(first_member);
	assert!(woken.woken(), "a member leaving must wake the reader");
	assert_eq!(grant.changed().await.unwrap(), Some(bps(1_000_000)));

	drop(second_member);
	assert_eq!(grant.changed().await.unwrap(), None);
	let (woken, waiter) = Woken::new();
	assert!(grant.poll_changed(&waiter).is_pending());
	drop(set);
	assert!(woken.woken(), "the set closing must wake the reader");
	assert!(grant.changed().await.is_err());
}

/// Dropping the last handle leaves the members there counting until they go, and only then
/// reports the estimate gone.
#[test]
fn a_closed_set_drains_its_members() {
	let set = Lowest::new();
	let allocator = set.clone().allocator();
	let first = Connection::new(2_000_000);
	let second = Connection::new(1_000_000);
	let first_member = set.add(first.allocator.clone());
	let _second_member = set.add(second.allocator.clone());
	let (_broadcast, producer) = track(VIDEO);
	let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let waiter = kio::Waiter::noop();

	drop(set);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(2_000_000)));
	drop(first_member);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(rate))) if rate == bps(1_000_000)));
	// A member still held whose estimate is gone for good is no longer live.
	drop(second.estimate);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Err(_))));

	let late = allocator.reserve(&producer.demand(), bps(4_000_000));
	assert_eq!(late.rate(), None);
	assert!(matches!(late.consume().poll_changed(&waiter), Poll::Ready(Err(_))));
}

/// While a set can still take members, every estimate being gone is "hold your rate".
#[test]
fn an_open_set_outlives_every_estimate() {
	let set = Lowest::new();
	let connection = Connection::new(1_000_000);
	let _member = set.add(connection.allocator.clone());
	let (_broadcast, producer) = track(VIDEO);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();
	let waiter = kio::Waiter::noop();
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(Some(_)))));
	drop(connection.estimate);
	assert!(matches!(grant.poll_changed(&waiter), Poll::Ready(Ok(None))));
	assert!(grant.poll_changed(&waiter).is_pending());
}

/// A new ceiling reaches the members there and the ones that join later, and dropping the
/// reservation releases its claim on every one.
#[test]
fn updating_a_set_reservation_reaches_later_members() {
	let set = Lowest::new();
	let early = Connection::new(8_000_000);
	let late = Connection::new(8_000_000);
	let _early = set.add(early.allocator.clone());
	let (_broadcast, producer) = track(VIDEO);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));
	reservation.update(bps(1_000_000));
	assert_eq!(probe_target(&early), bps(1_000_000));
	let _late = set.add(late.allocator.clone());
	assert_eq!(probe_target(&late), bps(1_000_000));
	reservation.update(bps(2_000_000));
	assert_eq!([&early, &late].map(probe_target), [bps(2_000_000); 2]);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));

	let grant = reservation.consume();
	drop(reservation);
	assert_eq!([&early, &late].map(probe_target), [Rate::ZERO; 2]);
	assert_eq!(grant.peek(), None);
	// A consumer outliving it doesn't have a later member claimed on.
	let after = Connection::new(1_000_000);
	let _after = set.add(after.allocator.clone());
	assert_eq!(registered(&after.allocator), 0);
	assert_eq!(grant.peek(), None);
}

/// A track read some other way than through a member, as by a local export, is not held to
/// what a member that doesn't read it would get, nor to what one that left was granted.
#[kio::test]
#[cfg(feature = "async")]
async fn a_reader_outside_the_set_sets_no_ceiling() {
	let set = Lowest::new();
	let slow = Connection::new(500_000);
	let (_broadcast, producer) = track(VIDEO);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));
	let fixed = Allocator::lowest([slow.allocator.clone()]).reserve(&producer.demand(), bps(4_000_000));
	let mut grant = reservation.consume();

	let member = set.add(slow.allocator.clone());
	assert_eq!(grant.changed().await.unwrap(), Some(bps(500_000)), "nobody reads it");
	let outside = producer.subscribe(None);
	assert_eq!(grant.changed().await.unwrap(), Some(bps(4_000_000)));
	assert_eq!(fixed.rate(), Some(bps(4_000_000)));
	assert!(!grant.probed(), "no member probes for a reader it doesn't carry");

	// The member's own readers still decide, estimate or not, until it leaves.
	let inside = watched_by(&producer, slow.audience);
	assert_eq!(
		grant.changed().await.unwrap(),
		Some(bps(250_000)),
		"shared with the other claim"
	);
	slow.estimate.set(None).unwrap();
	assert_eq!(grant.changed().await.unwrap(), None);
	slow.estimate.set(Some(bps(500_000))).unwrap();
	assert_eq!(grant.changed().await.unwrap(), Some(bps(250_000)));
	drop((inside, member));
	assert_eq!(
		grant.changed().await.unwrap(),
		Some(bps(4_000_000)),
		"nothing left to hold it"
	);

	// With no member at all, it still follows the ceiling and the reader.
	reservation.update(bps(3_000_000));
	assert_eq!(grant.changed().await.unwrap(), Some(bps(3_000_000)));
	drop(outside);
	assert_eq!(grant.changed().await.unwrap(), None);
	let _outside = producer.subscribe(None);
	assert_eq!(grant.changed().await.unwrap(), Some(bps(3_000_000)));
	drop(reservation);
	assert_eq!(grant.changed().await.unwrap(), None, "released");
}

/// A track nobody reads follows the fastest connection, so a slow one never keeps it from being
/// offered, on a fixed set and a changing one alike. Whoever reads it decides at once.
#[test]
fn an_unread_track_follows_the_fastest_connection() {
	let slow = Connection::new(200_000);
	let fast = Connection::new(3_000_000);
	let _slow_target = slow.allocator.target();
	let set = Lowest::new();
	let _slow = set.add(slow.allocator.clone());
	let fixed = Allocator::lowest([slow.allocator.clone(), fast.allocator.clone()]);
	let (_broadcast, producer) = track(VIDEO);
	let changing = set.allocator().reserve(&producer.demand(), bps(1_000_000));
	assert_eq!(changing.rate(), Some(bps(200_000)));
	assert!(changing.consume().probed());

	let joined = set.add(fast.allocator.clone());
	assert_eq!(changing.rate(), Some(bps(1_000_000)));
	assert!(
		!changing.consume().probed(),
		"the one it follows has no session probing"
	);
	let fast_target = fast.allocator.target();
	assert!(changing.consume().probed());

	let reading = watched_by(&producer, slow.audience);
	assert_eq!(changing.rate(), Some(bps(200_000)));
	drop((reading, fast_target, joined));
	assert_eq!(changing.rate(), Some(bps(200_000)));
	drop(changing);

	let fixed = fixed.reserve(&producer.demand(), bps(1_000_000));
	assert_eq!(fixed.rate(), Some(bps(1_000_000)));
	let _reading = watched_by(&producer, slow.audience);
	assert_eq!(fixed.rate(), Some(bps(200_000)));
}

/// An origin subscribes to a source for a viewer before the viewer's own copy does, and lets
/// go after it. Neither gap reads as someone outside the set watching at full rate.
#[test]
fn an_origin_subscribing_for_a_viewer_is_not_a_reader() {
	let now = crate::clock::Instant::ZERO;
	let waiter = kio::Waiter::noop();
	let (origin, mut driver) = crate::origin::Producer::new(crate::origin::Config::default());
	let server = origin.forward("room", crate::origin::RouteInfo::new()).unwrap();
	let (broadcast, producer) = track(VIDEO);

	let slow = Connection::new(500_000);
	let reservation = Allocator::lowest([slow.allocator.clone()]).reserve(&producer.demand(), bps(4_000_000));
	assert_eq!(reservation.rate(), Some(bps(500_000)), "nobody reads it");

	// Subscribe through the origin for `audience`, returning the rate while only the origin
	// has subscribed, and the subscriber once it reads.
	let mut watch = |audience: Option<track::Audience>| {
		let session = crate::stats::Session::default().with_audience(audience);
		let mut requesting = origin.consume().with_stats(session).request("room", None);
		driver.poll(now, &waiter).unwrap();
		while let Poll::Ready(Some(request)) = server.poll_requested(&waiter) {
			request.serve(&broadcast);
		}
		driver.poll(now, &waiter).unwrap();
		let Poll::Ready(Ok(remote)) = requesting.poll_ok(&waiter) else {
			panic!("the broadcast resolves");
		};
		let pending = remote.track("t").unwrap().subscribe(None);
		driver.poll(now, &waiter).unwrap();
		assert!(producer.demand().wanted(), "the origin subscribed");
		let before = reservation.rate();
		let Poll::Ready(Ok(mut subscriber)) = pending.poll_ok(&waiter) else {
			panic!("the track resolves");
		};
		assert!(subscriber.poll_recv_group(&waiter).is_pending());
		(before, subscriber, remote)
	};

	let (before, inside, _inside) = watch(Some(slow.audience));
	assert_eq!(before, Some(bps(500_000)), "the origin is not a reader");
	assert_eq!(reservation.rate(), Some(bps(500_000)));
	drop(inside);
	assert!(producer.demand().wanted(), "the origin has yet to let go");
	assert_eq!(reservation.rate(), Some(bps(500_000)));

	// Someone the set doesn't carry is a reader once it reads, tagged or not.
	for audience in [None, Some(track::Audience::new())] {
		let (_, outside, _outside) = watch(audience);
		assert_eq!(reservation.rate(), Some(bps(4_000_000)));
		drop(outside);
		assert_eq!(reservation.rate(), Some(bps(500_000)));
	}
}

/// A connection reached several ways is claimed once, until the last way is gone.
#[test]
fn a_connection_joining_twice_counts_once() {
	let set = Lowest::new();
	let nested = Lowest::new();
	let connection = Connection::new(2_000_000);
	let other = Connection::new(3_000_000);
	let allocator = Allocator::lowest([connection.allocator.clone(), set.allocator()]);
	let (_broadcast, producer) = track(VIDEO);
	let _sub = watched_by(&producer, connection.audience);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));

	let members = [
		set.add(connection.allocator.clone()),
		set.add(connection.allocator.clone()),
		set.add(Allocator::lowest([
			other.allocator.clone(),
			connection.allocator.clone(),
		])),
	];
	let _nested = set.add(nested.allocator());
	let deepest = nested.add(connection.allocator.clone());
	let fixed = allocator.reserve(&producer.demand(), bps(4_000_000));
	for member in members.into_iter().chain([deepest]) {
		assert_eq!(registered(&connection.allocator), 2, "one per reservation");
		assert_eq!(reservation.rate(), Some(bps(1_000_000)));
		drop(member);
	}
	assert_eq!(registered(&connection.allocator), 1);
	assert_eq!(
		reservation.rate(),
		Some(bps(4_000_000)),
		"still read, but not through the set"
	);
	assert_eq!(fixed.rate(), Some(bps(2_000_000)), "the fixed connection stays");
}

/// Handles to one registry may divide different estimates, as a reconnecting connection's and
/// its session's do: the claim follows one that is still a member.
#[test]
fn a_claim_moves_to_the_estimate_that_remains() {
	let set = Lowest::new();
	let connection = Connection::new(1_000_000);
	let persistent = Producer::new();
	persistent.set(Some(bps(2_000_000))).unwrap();
	let Kind::One(divider) = &connection.allocator.0 else {
		unreachable!("one connection's allocator")
	};
	let reconnecting = Allocator(Kind::One(Divider {
		estimate: persistent.consume().into(),
		estimate_id: next_id(),
		..divider.clone()
	}));
	let session = set.add(connection.allocator.clone());
	let _reconnecting = set.add(reconnecting);
	let (_broadcast, producer) = track(VIDEO);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));
	assert_eq!(reservation.rate(), Some(bps(1_000_000)));
	drop(session);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));
	assert_eq!(registered(&connection.allocator), 1);
}

/// Adding a set to itself, through another set, or through a slice of its own does nothing.
#[test]
fn a_set_never_joins_itself() {
	let (outer, inner) = (Lowest::new(), Lowest::new());
	let connection = Connection::new(2_000_000);
	let _connection = inner.add(connection.allocator.clone());
	let _inner = outer.add(inner.allocator());
	let (_broadcast, producer) = track(VIDEO);
	let reservation = outer.allocator().reserve(&producer.demand(), bps(4_000_000));

	let slice = Allocator::new(reservation.consume());
	let inert = [
		outer.add(outer.allocator()),
		inner.add(outer.allocator()),
		inner.add(Allocator::lowest([connection.allocator.clone(), outer.allocator()])),
		inner.add(slice.clone()),
		inner.add(Allocator::new(slice.reserve(&producer.demand(), bps(1)).consume())),
	];
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));
	outer.set_target(Some(bps(7)));
	assert_eq!(probe_target(&connection), bps(7));
	drop(inert);
	assert_eq!(reservation.rate(), Some(bps(2_000_000)));
}

/// An override reaches every member, there or later, through nested sets, and never touches a
/// member's own while the set has none.
#[test]
fn a_set_target_covers_later_members() {
	let set = Lowest::new();
	let nested = Lowest::new();
	let own = Connection::new(1_000_000);
	own.allocator.set_target(Some(bps(5)));
	let _own = set.add(own.allocator.clone());
	let _nested = set.add(nested.allocator());
	assert_eq!(probe_target(&own), bps(5), "joining leaves its own override");

	set.allocator().set_target(Some(bps(7)));
	assert_eq!(probe_target(&own), bps(7));
	let late = Connection::new(1_000_000);
	let _late = set.add(late.allocator.clone());
	let deep = Connection::new(1_000_000);
	let _deep = nested.add(deep.allocator.clone());
	assert_eq!([&late, &deep].map(probe_target), [bps(7); 2]);

	set.set_target(None);
	assert_eq!([&own, &late, &deep].map(probe_target), [Rate::ZERO; 3]);
	let after = Connection::new(1_000_000);
	after.allocator.set_target(Some(bps(3)));
	let _after = set.add(after.allocator.clone());
	assert_eq!(probe_target(&after), bps(3));
}

/// A member joining claims nothing for a track that closed.
#[test]
fn a_closed_track_is_not_claimed_on_a_new_member() {
	let set = Lowest::new();
	let (_broadcast, producer) = track(VIDEO);
	let reservation = set.allocator().reserve(&producer.demand(), bps(4_000_000));
	producer.abort(Error::Stream(crate::StreamError::Cancel)).unwrap();
	let connection = Connection::new(1_000_000);
	let _member = set.add(connection.allocator.clone());
	assert_eq!(registered(&connection.allocator), 0);
	assert_eq!(reservation.rate(), None);
}

/// A member claims for the reservations in the order they were made, whenever it joins, so
/// one that rejoins splits an uneven remainder as it did before.
#[test]
fn a_rejoining_member_keeps_the_reservations_in_order() {
	let set = Lowest::new();
	let connection = Connection::new(1_000);
	let tracks: Vec<_> = (0..7).map(|_| track(VIDEO)).collect();
	let _subs: Vec<_> = (tracks.iter())
		.map(|(_, track)| watched_by(track, connection.audience))
		.collect();
	let reservations: Vec<_> = (tracks.iter())
		.map(|(_, track)| set.allocator().reserve(&track.demand(), bps(4_000)))
		.collect();
	for _ in 0..2 {
		let _member = set.add(connection.allocator.clone());
		let slices: Vec<_> = (reservations.iter())
			.map(|reservation| reservation.rate().unwrap().as_bps())
			.collect();
		assert_eq!(slices, [142, 143, 143, 143, 143, 143, 143]);
	}
}

/// A set keeps nothing of a reservation that is gone.
#[test]
fn a_dropped_reservation_is_forgotten_by_its_sets() {
	let set = Lowest::new();
	let connection = Connection::new(1_000_000);
	let _member = set.add(connection.allocator.clone());
	let (_broadcast, producer) = track(VIDEO);
	let allocator = set.allocator();
	for _ in 0..3 {
		let reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
		assert_eq!(set.followers(), 1);
		drop(reservation);
		assert_eq!(set.followers(), 0);
	}

	let nested = Lowest::new();
	let _reservation = allocator.reserve(&producer.demand(), bps(4_000_000));
	let member = set.add(nested.allocator());
	assert_eq!(nested.followers(), 1);
	drop(member);
	assert_eq!(nested.followers(), 0, "no longer reached");
}

/// Members joining and leaving while reservations come and go on other threads settle on
/// exactly the claims that remain.
#[test]
fn concurrent_membership_settles() {
	let outer = Lowest::new();
	let inner = Lowest::new();
	let _inner = outer.add(inner.allocator());
	let kept = Connection::new(5_000_000);
	let connections: Vec<_> = (1..=4).map(|mbps| Connection::new(mbps * 1_000_000)).collect();
	let (_broadcast, producer) = track(VIDEO);
	let reservation = outer.allocator().reserve(&producer.demand(), bps(9_000_000));
	let mut members = Vec::new();
	std::thread::scope(|scope| {
		let churning: Vec<_> = (connections.iter().enumerate())
			.map(|(index, connection)| {
				let set = if index % 2 == 0 { &outer } else { &inner };
				let demand = producer.demand();
				let kept = &kept;
				scope.spawn(move || {
					for _ in 0..200 {
						let member = set.add(connection.allocator.clone());
						let reservation = set.allocator().reserve(&demand, bps(1_000));
						assert_eq!(reservation.rate(), Some(bps(1_000)), "its own member counts");
						set.set_target(Some(bps(1)));
						drop(member);
					}
					set.add(kept.allocator.clone())
				})
			})
			.collect();
		members.extend(churning.into_iter().map(|thread| thread.join().unwrap()));
	});
	for connection in &connections {
		assert_eq!(registered(&connection.allocator), 0);
	}
	assert_eq!(registered(&kept.allocator), 1);
	assert_eq!(reservation.rate(), Some(bps(5_000_000)));
}

/// The contract of [`Lowest`], [`Allocator::lowest`] and [`Allocator::capped`] restated over
/// plain lists and worked out from scratch on every read, to check the real ones against.
#[cfg(feature = "async")]
mod oracle {
	use super::*;

	/// What an allocator follows: connections and sets by index, each possibly only a cap.
	#[derive(Copy, Clone, Debug, PartialEq, Eq)]
	pub(super) enum Node {
		Connection(usize),
		Set(usize),
	}

	pub(super) type Follows = Vec<(Node, bool)>;

	#[derive(Clone, Debug, Default)]
	pub(super) struct Connection {
		pub(super) estimate: Option<u64>,
		pub(super) gone: bool,
		pub(super) probing: bool,
		pub(super) target: Option<u64>,
	}

	#[derive(Clone, Debug, Default)]
	pub(super) struct Set {
		pub(super) closed: bool,
		pub(super) target: Option<u64>,
		/// By slot; an inert member is never listed.
		pub(super) members: Vec<(usize, Follows)>,
	}

	#[derive(Clone, Debug)]
	pub(super) struct Reservation {
		pub(super) follows: Follows,
		pub(super) priority: i8,
		pub(super) max: u64,
		/// How many subscriptions each connection holds.
		pub(super) readers: Vec<usize>,
		/// How many readers use no connection here.
		pub(super) outside: usize,
		/// Whether the track closed.
		pub(super) closed: bool,
	}

	#[derive(Clone, Debug, Default)]
	pub(super) struct Model {
		pub(super) connections: Vec<Connection>,
		pub(super) sets: Vec<Set>,
		/// `None` once dropped.
		pub(super) reservations: Vec<Option<Reservation>>,
	}

	#[derive(Debug, PartialEq, Eq)]
	pub(super) struct Expected {
		pub(super) rate: Option<Rate>,
		pub(super) probed: bool,
		/// Whether nothing it follows can ever report again.
		pub(super) gone: bool,
	}

	impl Model {
		/// Each connection `follows` leads to, with whether it only caps, and every set.
		fn reach(&self, follows: &Follows) -> (BTreeMap<usize, bool>, Vec<usize>) {
			let mut connections = BTreeMap::new();
			let mut sets = Vec::new();
			let mut stack = follows.clone();
			while let Some((node, cap)) = stack.pop() {
				match node {
					Node::Connection(index) => *connections.entry(index).or_insert(true) &= cap,
					Node::Set(index) => {
						sets.push(index);
						for (_, member) in &self.sets[index].members {
							stack.extend(member.iter().map(|(node, inner)| (*node, cap || *inner)));
						}
					}
				}
			}
			(connections, sets)
		}

		/// Whether `follows` leads to `set`, so adding it there would loop.
		pub(super) fn loops(&self, set: usize, follows: &Follows) -> bool {
			self.reach(follows).1.contains(&set)
		}

		pub(super) fn retarget(&mut self, follows: &Follows, target: Option<u64>) {
			for (node, cap) in follows {
				match node {
					_ if *cap => {}
					Node::Connection(index) => self.connections[*index].target = target,
					Node::Set(index) => {
						self.sets[*index].target = target;
						for (_, member) in self.sets[*index].members.clone() {
							self.retarget(&member, target);
						}
					}
				}
			}
		}

		/// `reservation`'s slice of `connection`, counting itself whether or not it is read there.
		fn slice(&self, connection: usize, reservation: usize) -> Option<u64> {
			let estimate = self.connections[connection].estimate?;
			let wants: Vec<Want> = (self.reservations.iter().enumerate())
				.filter_map(|(id, other)| Some((id, other.as_ref()?)))
				.filter(|(id, other)| {
					let reads = other.readers[connection] > 0 || *id == reservation;
					reads && !other.closed && self.reach(&other.follows).0.contains_key(&connection)
				})
				.map(|(id, other)| want(id as u64, other.priority, other.max))
				.collect();
			sequential(bps(estimate), &wants, reservation as u64).map(|rate| rate.as_bps())
		}

		/// How many live reservations claim on `connection`.
		pub(super) fn claims(&self, connection: usize) -> usize {
			(self.reservations.iter().flatten())
				.filter(|reservation| !reservation.closed)
				.filter(|reservation| self.reach(&reservation.follows).0.contains_key(&connection))
				.count()
		}

		pub(super) fn expected(&self, index: usize) -> Expected {
			let reservation = self.reservations[index].as_ref().expect("a live reservation");
			let (connections, sets) = self.reach(&reservation.follows);
			let live: Vec<_> = (connections.into_iter())
				.filter(|(connection, _)| !self.connections[*connection].gone)
				.collect();
			let gone = live.is_empty() && sets.iter().all(|set| self.sets[*set].closed);
			let (caps, networks): (Vec<_>, Vec<_>) = live.into_iter().partition(|(_, cap)| *cap);
			let reads = |connection: usize| reservation.readers[connection] > 0;
			let anyone = networks.iter().any(|(connection, _)| reads(*connection));
			// Read, but by nothing followed: there is no slice to follow.
			let joinable = sets.iter().any(|set| !self.sets[*set].closed);
			let elsewhere = !anyone
				&& (reservation.outside > 0 || reservation.readers.iter().any(|readers| *readers > 0))
				&& (joinable || !networks.is_empty());
			// Every one reading it, or the fastest while none does, that has an estimate.
			let mut followed: Vec<(u64, bool)> = (networks.iter())
				.filter(|(connection, _)| reads(*connection) || !(anyone || elsewhere))
				.filter_map(|(connection, _)| {
					let state = &self.connections[*connection];
					let probed = state.probing && state.target != Some(0);
					Some((self.slice(*connection, index)?, probed))
				})
				.collect();
			if !anyone {
				followed.sort_unstable();
				followed.drain(..followed.len().saturating_sub(1));
			}
			let capped = caps
				.iter()
				.map(|(connection, _)| self.slice(*connection, index).unwrap_or(reservation.max));
			Expected {
				rate: (followed.iter().map(|(rate, _)| *rate))
					.chain(elsewhere.then_some(reservation.max))
					.chain(capped)
					.min()
					.map(bps),
				probed: !followed.is_empty() && followed.iter().all(|(_, probed)| *probed),
				gone,
			}
		}
	}
}

/// Any sequence of members, reservations, readers, estimates and targets changing leaves every
/// reservation reading what [`oracle`] works out from scratch, wakes whoever is parked on one
/// that moved, and claims once per connection.
#[test]
#[cfg(feature = "async")]
fn a_set_matches_the_stateless_oracle() {
	use oracle::{Follows, Model, Node};

	const CONNECTIONS: usize = 4;
	const SETS: usize = 3;
	const SEEDS: u64 = 300;
	const STEPS: usize = 120;

	struct Held {
		reservation: Reservation,
		grant: Consumer,
		_broadcast: broadcast::Producer,
		track: track::Producer,
		readers: Vec<Vec<track::Subscriber>>,
		outside: Vec<track::Subscriber>,
		unread: Option<kio::Pending<track::Subscribing>>,
		/// What `grant` last reported, or `None` once it ended.
		seen: Option<(Option<Rate>, bool)>,
		parked: Option<(std::sync::Arc<Woken>, kio::Waiter)>,
	}

	struct Live {
		allocator: Allocator,
		audience: track::Audience,
		estimate: Option<Producer>,
		probing: Option<Target>,
	}

	for seed in 0..SEEDS {
		let mut state = seed + 1;
		let mut next = |bound: usize| {
			state = u64::wrapping_mul(state, 6364136223846793005).wrapping_add(1442695040888963407);
			((state >> 33) % bound as u64) as usize
		};
		let mut model = Model::default();
		let mut live: Vec<Live> = (0..CONNECTIONS)
			.map(|_| {
				let estimate = Producer::new();
				let allocator = Allocator::new(estimate.consume());
				Live {
					audience: allocator.audience().unwrap(),
					allocator,
					estimate: Some(estimate),
					probing: None,
				}
			})
			.collect();
		model.connections.resize_with(CONNECTIONS, Default::default);
		// The allocators outlive the handles, as an encoder's does the listener's.
		let mut sets: Vec<Option<Lowest>> = (0..SETS).map(|_| Some(Lowest::new())).collect();
		let minted: Vec<Allocator> = sets.iter().flatten().map(Lowest::allocator).collect();
		model.sets.resize_with(SETS, Default::default);
		let mut members: Vec<(usize, Option<Member>)> = Vec::new();
		let mut held: Vec<Option<Held>> = Vec::new();

		for step in 0..STEPS {
			// One allocator, or two combined or one capping the other.
			let mut follow = |live: &[Live]| -> (Allocator, Follows) {
				let mut one = || match next(2) {
					0 => {
						let index = next(CONNECTIONS);
						(live[index].allocator.clone(), Node::Connection(index))
					}
					_ => {
						let index = next(SETS);
						(minted[index].clone(), Node::Set(index))
					}
				};
				let ((first, a), (second, b)) = (one(), one());
				match next(6) {
					0 => (Allocator::lowest([first, second]), vec![(a, false), (b, false)]),
					1 => (first.capped(&second), vec![(a, false), (b, true)]),
					_ => (first, vec![(a, false)]),
				}
			};
			let (allocator, follows) = follow(&live);
			let connection = next(CONNECTIONS);
			let set = next(SETS);
			let slot = (!held.is_empty()).then(|| next(held.len()));
			let op = next(24);
			match op {
				0..=4 => {
					if let Some(handle) = &sets[set] {
						let member = handle.add(allocator);
						if !model.loops(set, &follows) {
							if let Some(target) = model.sets[set].target {
								model.retarget(&follows, Some(target));
							}
							model.sets[set].members.push((members.len(), follows));
						}
						members.push((set, Some(member)));
					}
				}
				5..=7 => {
					if !members.is_empty() {
						let index = next(members.len());
						let (set, member) = &mut members[index];
						drop(member.take());
						model.sets[*set].members.retain(|(slot, _)| *slot != index);
					}
				}
				8..=10 if held.iter().flatten().count() < 6 => {
					let priority = next(3) as i8;
					let (broadcast, track) = track(priority);
					// Distinct ceilings, so the slices never turn on the order claims were made in.
					let max = (next(2_000) * 1_000 + held.len() + 1) as u64;
					// One connection's own allocator keeps its last estimate once that is gone.
					let reservation = Allocator::lowest([allocator]).reserve(&track.demand(), bps(max));
					held.push(Some(Held {
						grant: reservation.consume(),
						reservation,
						_broadcast: broadcast,
						track,
						readers: (0..CONNECTIONS).map(|_| Vec::new()).collect(),
						outside: Vec::new(),
						unread: None,
						seen: Some((None, false)),
						parked: None,
					}));
					model.reservations.push(Some(oracle::Reservation {
						follows,
						priority,
						max,
						readers: vec![0; CONNECTIONS],
						outside: 0,
						closed: false,
					}));
				}
				11 => {
					if let Some(slot) = slot {
						drop(held[slot].take());
						model.reservations[slot] = None;
					}
				}
				12..=16 => {
					if let Some(slot) = slot
						&& let (Some(held), Some(model)) = (&mut held[slot], &mut model.reservations[slot])
						&& !model.closed
					{
						match next(7) {
							0 => drop(held.outside.pop()),
							1 => held.outside.push(watched_by(&held.track, track::Audience::new())),
							2 | 3 => drop(held.readers[connection].pop()),
							// Demand with no reader, as an origin holds, changes nothing.
							4 => {
								held.unread = match held.unread.take() {
									Some(_) => None,
									None => Some(held.track.consume().subscribe(None)),
								}
							}
							_ => held.readers[connection].push(watched_by(&held.track, live[connection].audience)),
						}
						model.readers[connection] = held.readers[connection].len();
						model.outside = held.outside.len();
					}
				}
				17 => {
					if let Some(slot) = slot
						&& let (Some(held), Some(model)) = (&held[slot], &mut model.reservations[slot])
					{
						let max = (next(2_000) * 1_000 + slot + 1) as u64;
						held.reservation.update(bps(max));
						model.max = max;
					}
				}
				18..=20 => {
					if let Some(estimate) = &live[connection].estimate {
						let rate = (next(5) > 0).then(|| next(4_000_000) as u64);
						estimate.set(rate.map(bps)).unwrap();
						model.connections[connection].estimate = rate;
					}
				}
				21 => {
					let live = &mut live[connection];
					live.probing = match live.probing.take() {
						Some(_) => None,
						None => Some(live.allocator.target()),
					};
					model.connections[connection].probing = live.probing.is_some();
				}
				22 => {
					let target = [None, Some(0), Some(1 + next(1_000_000) as u64)][next(3)];
					allocator.set_target(target.map(bps));
					model.retarget(&follows, target);
				}
				// Rarely, something ends for good.
				_ => match next(6) {
					0 => {
						live[connection].estimate = None;
						model.connections[connection].estimate = None;
						model.connections[connection].gone = true;
					}
					1 => {
						sets[set] = None;
						model.sets[set].closed = true;
					}
					2 => {
						if let Some(slot) = slot
							&& let (Some(held), Some(model)) = (&held[slot], &mut model.reservations[slot])
							&& !model.closed
						{
							held.track
								.clone()
								.abort(Error::Stream(crate::StreamError::Cancel))
								.unwrap();
							model.closed = true;
						}
					}
					_ => {}
				},
			}

			let context = || format!("seed {seed} step {step} op {op}");
			for (connection, live) in live.iter().enumerate() {
				let expected = &model.connections[connection].target;
				if let (Some(expected), Some(_)) = (expected, &live.probing) {
					let mut target = live.allocator.target();
					assert_eq!(
						target.poll_changed(&kio::Waiter::noop()),
						Poll::Ready(bps(*expected)),
						"{}",
						context()
					);
				}
				if model
					.reservations
					.iter()
					.flatten()
					.all(|reservation| !reservation.closed)
				{
					assert_eq!(registered(&live.allocator), model.claims(connection), "{}", context());
				}
			}
			for (index, held) in held.iter_mut().enumerate() {
				let Some(held) = held else { continue };
				if model.reservations[index].as_ref().unwrap().closed {
					// Nothing reads a closed track, and which connections it had claimed on
					// before closing decides when its reader ends.
					assert_eq!(held.reservation.rate(), None, "{}", context());
					continue;
				}
				let expected = model.expected(index);
				let context = || format!("{} reservation {index}: {expected:?} of {model:#?}", context());
				assert_eq!(held.reservation.rate(), expected.rate, "{}", context());
				assert_eq!(held.grant.peek(), expected.rate, "{}", context());
				assert_eq!(held.grant.probed(), expected.probed, "{}", context());

				// A new reservation has parked on nothing yet.
				let now = (!expected.gone).then_some((expected.rate, expected.probed));
				let parked = held.parked.replace(Woken::new());
				if let Some((woken, _)) = parked {
					assert!(now == held.seen || woken.woken(), "never woken: {}", context());
				}
				let (_, waiter) = held.parked.as_ref().unwrap();
				let polled = held.grant.poll_changed(waiter);
				match now {
					None => assert!(matches!(polled, Poll::Ready(Err(_))), "{polled:?} {}", context()),
					_ if now == held.seen => assert!(polled.is_pending(), "{polled:?} {}", context()),
					Some((rate, _)) => {
						assert!(
							matches!(polled, Poll::Ready(Ok(polled)) if polled == rate),
							"{polled:?} {}",
							context()
						);
						assert!(held.grant.poll_changed(waiter).is_pending(), "{}", context());
					}
				}
				held.seen = now;
			}
		}
	}
}
