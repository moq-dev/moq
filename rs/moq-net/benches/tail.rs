//! The end check of a received track whose declared end still waits on its tail.
//!
//! `track_pending_tail` holds a reader at a hole below a pending end on every track, each
//! track caching `groups` groups above the hole, and re-polls one of those readers. The
//! check is judged by the track's record of arrivals, so a cost that grows with the groups
//! cached or the tracks held shows up as a slope over either axis.
//!
//! `proven_gap` keeps `tracks` lite-07 subscriptions with `groups` gaps each in one bounded pool, and
//! opens one gap and closes another in one of them. Each change is billed and ranks the
//! subscription among those that may end for the pool, so a scan of them, or of the gaps, shows up as
//! a slope over that axis.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench tail`.

use std::{fmt, task::Poll, time::Duration};

use moq_net::frame::Frame;
use moq_net::{broadcast, cache, track};

/// Tracks each holding a reader at the tail.
const TRACKS: [usize; 3] = [1, 32, 1024];

/// Groups each track caches above the hole.
const GROUPS: [usize; 3] = [1, 32, 1024];

/// Tracks held and groups each caches, named `<tracks>x<groups>`.
#[derive(Clone, Copy)]
struct Case {
	tracks: usize,
	groups: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "{}x{}", self.tracks, self.groups)
	}
}

fn cases() -> Vec<Case> {
	TRACKS
		.into_iter()
		.flat_map(|tracks| GROUPS.map(|groups| Case { tracks, groups }))
		.collect()
}

/// Readers held at a hole below a pending end, one per track.
struct Held {
	_broadcast: broadcast::Producer,
	_tracks: Vec<track::Producer>,
	readers: Vec<track::Subscriber>,
}

impl Held {
	fn new(Case { tracks, groups }: Case) -> Self {
		let broadcast = broadcast::Info::default().produce();
		let waiter = kio::Waiter::noop();
		let mut readers = Vec::with_capacity(tracks);
		let tracks = (0..tracks)
			.map(|i| {
				let mut track = broadcast
					.create_track(format!("bench{i}"), moq_net::track::Info::default().with_max_age(None))
					.unwrap();
				// A budget wide enough that no cached group is skipped as stale.
				let mut reader = track.subscribe(track::Subscription::default().with_ranges([track::Range::from(
					track::Start::Live {
						min: Some(Duration::from_secs(3600)),
						max: Some(Duration::from_secs(3600)),
					},
				)]));
				moq_net::fuzz::start_at(&mut track, 0).unwrap();
				let end = track::Position::group(groups as u64 + 1);
				moq_net::fuzz::received(&track);
				track.finish_at(end).unwrap();
				// Group 0 never arrives: the hole that holds the reader.
				let writer = track.requests();
				for key in 1..=groups as u64 {
					writer
						.create_group(Frame::new(moq_net::Timestamp::unscaled(key), &b"x"[..]))
						.unwrap()
						.finish()
						.unwrap();
				}
				for _ in 0..groups {
					assert!(matches!(reader.poll_recv_group(&waiter), Poll::Ready(Ok(Some(_)))));
				}
				assert!(reader.poll_recv_group(&waiter).is_pending(), "held at the hole");
				readers.push(reader);
				track
			})
			.collect();
		Self {
			_broadcast: broadcast,
			_tracks: tracks,
			readers,
		}
	}
}

/// Subscriptions of one session, each with gaps nothing accounted for.
struct Proven {
	_broadcast: broadcast::Producer,
	_tracks: Vec<track::Producer>,
	tails: Vec<moq_net::fuzz::ProvenTail>,
	groups: u64,
	// The lowest gap still open in the first tail.
	next: u64,
}

impl Proven {
	fn new(Case { tracks, groups }: Case) -> Self {
		let mut info = broadcast::Info::default();
		// Bounded, but holding them all.
		info.pool = cache::Pool::new(cache::Config::default().with_capacity(1 << 40));
		let broadcast = info.produce();
		let tracks: Vec<_> = (0..tracks)
			.map(|i| {
				broadcast
					.create_track(format!("bench{i}"), track::Info::default())
					.unwrap()
			})
			.collect();
		let tails = tracks
			.iter()
			.map(|track| {
				let mut tail = moq_net::fuzz::ProvenTail::new(track);
				for key in 0..=groups as u64 {
					tail.account(2 * key..2 * key + 1);
				}
				tail
			})
			.collect();
		Self {
			_broadcast: broadcast,
			_tracks: tracks,
			tails,
			groups: groups as u64,
			next: 0,
		}
	}
}

mod proven_gap {
	use swole::bench;

	use super::{Case, Proven, cases};

	#[bench(args = cases(), setup = Proven::new, items = |_: Case| 2)]
	fn open_and_close(held: &mut Proven) {
		let (low, high) = (2 * held.next, 2 * (held.next + held.groups + 1));
		held.tails[0].account(high..high + 1);
		held.tails[0].account(low + 1..low + 2);
		held.next += 1;
	}
}

mod track_pending_tail {
	use swole::bench;

	use super::{Case, Held, cases};

	#[bench(args = cases(), setup = Held::new, items = |_: Case| 1)]
	fn repoll(held: &mut Held) {
		assert!(held.readers[0].poll_recv_group(&kio::Waiter::noop()).is_pending());
	}
}

fn main() {
	swole::main();
}
