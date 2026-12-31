//! [`Observer`]: what a [`Playout`](super::Playout) has played, read without holding it up.
//!
//! The playout keeps its latest state and running counters in one watch, so a
//! reader that falls behind skips to the newest rather than queueing every
//! write. Utterances, the one thing a reader needs each of, go out over a
//! bounded queue.

use std::task::{Poll, ready};
use std::time::Duration;

use kio::clock::Instant;

/// Utterances the queue holds between reads. A declared silence ends one at
/// most every packet, so this is over a second of the worst case.
const UTTERANCES: usize = 64;

/// Where a playout's audio is sounding, as of its last write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Playhead {
	/// Where the media written so far ends, holes included.
	pub end: Duration,
	/// When that end sounds.
	pub sounds: Instant,
	/// Where the playhead stood at the write, which it never falls back behind:
	/// silence padded ahead of the write plays no media. `None` on a new timeline.
	pub floor: Option<Duration>,
}

impl Playhead {
	/// The media time sounding at `now`: projected back from [`end`](Self::end) at
	/// the wall rate, held at it once the sink has nothing left, and never behind
	/// [`floor`](Self::floor).
	pub fn at(&self, now: Instant) -> Duration {
		let projected = self.end.saturating_sub(self.sounds.saturating_duration_since(now));
		self.floor.map_or(projected, |floor| projected.max(floor)).min(self.end)
	}
}

/// Audio resuming after a declared silence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Utterance {
	/// The media time it starts at.
	pub start: Duration,
	/// When its first write was accepted.
	pub at: Instant,
}

/// What a [`Playout`](super::Playout) has played: its latest state and running totals.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Observation {
	/// Where the audio written so far sounds, once anything was written.
	pub playhead: Option<Playhead>,
	/// Received audio discarded rather than played, to bound the delay: refused by a
	/// full sink, or skipped onto the clock by one that reports it
	/// ([`Sink::trimmed`](super::Sink::trimmed)), as a [`Mix`](super::Mix)'s does. A
	/// device's own skips are its `playback::Observation`'s. Silence that filled a hole in
	/// the media counts too.
	pub trimmed: Duration,
	/// Spells of discarding, however many frames each spans. Skipping onto the clock
	/// counts once per continuous late episode, however many reads it spans.
	pub skips: u64,
	/// Utterances started after a declared silence, including any the
	/// [`Observer`]'s queue dropped.
	pub utterances: u64,
	/// Times a sink ran dry while still being written, other than for a declared
	/// silence. Counted by the next write, or the end.
	pub underruns: u64,
	/// Audio the time stretch removed by playing faster, including silence that filled a
	/// hole in the media. Inaudible by design, unlike a trim.
	pub accelerated: Duration,
}

/// Reads what a [`Playout`](super::Playout) has played. Cheap to clone.
///
/// Clones share one utterance queue, so each utterance goes to whichever reads it first.
#[derive(Clone)]
pub struct Observer {
	state: kio::Consumer<Observation>,
	utterances: kio::Queue<Utterance>,
}

impl Observer {
	/// The latest observation.
	pub fn observation(&self) -> Observation {
		*self.state.read()
	}

	/// The latest observation once it differs from `seen`, or `None` once the
	/// playout ended and its last observation was returned.
	#[kio::wrapper]
	pub fn poll_changed(&self, waiter: &kio::Waiter, seen: Observation) -> Poll<Option<Observation>> {
		let changed = ready!(self.state.poll(waiter, |state| match **state != seen {
			true => Poll::Ready(**state),
			false => Poll::Pending,
		}));
		Poll::Ready(changed.ok())
	}

	/// The next utterance, or `None` once the playout ended and every queued one
	/// was read. Holds at most 64 unread: later ones are counted in
	/// [`Observation::utterances`] but dropped until this catches up.
	#[kio::wrapper]
	pub fn poll_utterance(&self, waiter: &kio::Waiter) -> Poll<Option<Utterance>> {
		Poll::Ready(ready!(self.utterances.poll_pop(waiter)).ok())
	}
}

/// The playout's side of its [`Observer`]s, which end once it goes.
pub(super) struct Observing {
	state: kio::Producer<Observation>,
	utterances: kio::Queue<Utterance>,
	/// The next write starts a new timeline, so the playhead has no floor.
	restart: bool,
}

impl Default for Observing {
	fn default() -> Self {
		Self {
			state: kio::Producer::new(Observation::default()),
			utterances: kio::Queue::bounded(UTTERANCES),
			restart: false,
		}
	}
}

impl Observing {
	pub(super) fn observer(&self) -> Observer {
		Observer {
			state: self.state.consume(),
			utterances: self.utterances.clone(),
		}
	}

	/// The state a sink adds its counters to.
	pub(super) fn state(&self) -> kio::Producer<Observation> {
		self.state.clone()
	}

	/// The media written so far ends at `end`, of which `buffered` is still queued at `now`.
	pub(super) fn wrote(&mut self, end: Duration, buffered: Duration, now: Instant) {
		let restart = std::mem::take(&mut self.restart);
		let Ok(mut state) = self.state.write() else { return };
		let floor = match restart {
			true => None,
			false => state.playhead.map(|playhead| playhead.at(now)),
		};
		state.playhead = now.checked_add(buffered).map(|sounds| Playhead { end, sounds, floor });
	}

	/// A fresh sink opened, on a timeline unrelated to what was written before.
	pub(super) fn restarted(&mut self) {
		self.restart = true;
	}

	/// Received `audio` was discarded, starting a new spell if `skip`.
	pub(super) fn trimmed(&mut self, audio: Duration, skip: bool) {
		let Ok(mut state) = self.state.write() else { return };
		state.trimmed += audio;
		state.skips += skip as u64;
	}

	/// Audio resumed after a declared silence at media `start`.
	pub(super) fn utterance(&mut self, start: Duration, at: Instant) {
		if let Ok(mut state) = self.state.write() {
			state.utterances += 1;
		}
		// A full queue drops it: the reader fell behind, and the count still has it.
		let _ = self.utterances.try_push(Utterance { start, at });
	}
}

impl Drop for Observing {
	fn drop(&mut self) {
		self.utterances.close();
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const DELAY: Duration = Duration::from_millis(100);

	/// The playhead runs at the wall rate from the last write and stops at its
	/// end, which is what a speaker that ran dry is still sounding.
	#[test]
	fn the_playhead_projects_the_last_write_and_holds_at_its_end() {
		let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let mut observing = Observing::default();
		let observer = observing.observer();
		assert_eq!(observer.observation().playhead, None);

		observing.wrote(Duration::from_secs(10), Duration::from_millis(200), now);
		let playhead = observer.observation().playhead.unwrap();
		assert_eq!(playhead.at(now), Duration::from_millis(9_800));
		let later = now.saturating_add(Duration::from_millis(150));
		assert_eq!(playhead.at(later), Duration::from_millis(9_950));
		let dry = now.saturating_add(Duration::from_secs(1));
		assert_eq!(playhead.at(dry), Duration::from_secs(10));
	}

	/// Silence padded ahead of a frame after the speaker ran dry plays no media,
	/// so the playhead holds instead of replaying media already heard.
	#[test]
	fn the_playhead_holds_through_refill_padding() {
		let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
		let mut observing = Observing::default();
		let observer = observing.observer();
		let at = |now| observer.observation().playhead.unwrap().at(now);
		observing.wrote(Duration::from_secs(10), Duration::from_millis(200), now);
		let dry = now.saturating_add(Duration::from_secs(1));
		assert_eq!(at(dry), Duration::from_secs(10));

		// 100 ms of padding, then a 20 ms frame continuing from 10 s.
		observing.wrote(Duration::from_millis(10_020), Duration::from_millis(120), dry);
		assert_eq!(at(dry), Duration::from_secs(10));
		let padded = dry.saturating_add(Duration::from_millis(100));
		assert_eq!(at(padded), Duration::from_secs(10));
		let played = dry.saturating_add(Duration::from_millis(110));
		assert_eq!(at(played), Duration::from_millis(10_010));

		// A new timeline may start anywhere.
		observing.restarted();
		observing.wrote(Duration::from_secs(2), DELAY, played);
		assert_eq!(at(played), Duration::from_millis(1_900));
	}

	/// A reader that falls behind loses utterances past the queue's bound, never
	/// the count, and reads the rest once the playout ends.
	#[test]
	fn utterances_past_the_bound_are_counted_and_dropped() {
		let now = Instant::ZERO;
		let mut observing = Observing::default();
		let observer = observing.observer();
		for index in 0..UTTERANCES as u64 + 3 {
			observing.utterance(Duration::from_secs(index), now);
		}
		assert_eq!(observer.observation().utterances, UTTERANCES as u64 + 3);
		drop(observing);
		let waiter = kio::Waiter::noop();
		let mut read = 0;
		while let Poll::Ready(Some(utterance)) = observer.poll_utterance(&waiter) {
			assert_eq!(utterance.start, Duration::from_secs(read));
			read += 1;
		}
		assert_eq!(read, UTTERANCES as u64);
		assert_eq!(observer.poll_utterance(&waiter), Poll::Ready(None));
	}
}
