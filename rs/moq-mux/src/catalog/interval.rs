//! The broadcast's join interval: `sync.interval`, declared once from every media track's
//! longest group.
//!
//! Each video and audio track a catalog mints joins as a [`Member`], carrying its hint (the GOP an
//! encoder or ingest knows it writes) or, without one, the longest group its
//! [`Estimator`](super::Estimator) measured over its first window of a second or a group, whichever
//! is longer. Nothing is declared while a reservation gate still buffers the initial catalog, since
//! a reserved track may yet join, nor until the track set is known to be complete: either the gate
//! opened on several media tracks at once (see [`Intervals::open`]), or some track has written a
//! whole window, so the tracks a publisher adds one at a time are all present. Then, once every
//! member present has its interval, the catalog declares the largest, unless the publisher already
//! set `sync.interval` itself. A track set whose members are all hinted declares in the initial
//! catalog. The interval is the grid an HLS or DASH export numbers
//! segments on, so it is never changed once declared: a track that later reports a longer group
//! overruns it, which the export tolerates, and a warning says so.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

/// Declares the interval on the catalog: called at most once per broadcast, outside every lock.
pub(crate) type Declare = Box<dyn Fn(Duration) + Send + Sync>;

/// Every member's interval, shared by a catalog's clones.
#[derive(Clone, Default)]
pub(crate) struct Intervals(Arc<Mutex<State>>);

#[derive(Default)]
struct State {
	/// Each present member's interval, `None` while it is still measuring.
	members: BTreeMap<u64, Option<Duration>>,
	next: u64,
	/// The track set is complete: a reservation gate opened on several tracks at once, or some
	/// track has written a whole window or finished, so the publisher has had time to add its tracks.
	settled: bool,
	/// A reservation gate buffers the initial catalog, so a reserved track may still join: what the
	/// members report accumulates, and the gate opening declares (see [`Intervals::open`]).
	held: bool,
	/// The declaration was made by the gate opening, so a failed opening undoes it.
	opened: bool,
	/// The longest interval of a member that left, which the declaration still covers.
	departed: Option<Duration>,
	/// The interval declared, once declared.
	declared: Option<Duration>,
	/// A member's longer group was already warned about, so the warning does not repeat.
	warned: bool,
}

impl State {
	/// The interval to declare now, if this is the moment: nothing is declared yet, no gate
	/// [holds](Self::held) it, the track set is [settled](Self::settled), and every present member
	/// has its interval.
	fn ready(&mut self) -> Option<Duration> {
		if self.declared.is_some() || self.held || !self.settled {
			return None;
		}
		let present = self
			.members
			.values()
			.try_fold(Duration::ZERO, |max, interval| Some(max.max((*interval)?)))?;
		let interval = present.max(self.departed.unwrap_or_default());
		if interval.is_zero() {
			return None;
		}
		self.declared = Some(interval);
		Some(interval)
	}

	/// Warn once that a member's group overran the declared interval.
	fn check(&mut self, interval: Duration) {
		if let Some(declared) = self.declared
			&& interval > declared
			&& !self.warned
		{
			self.warned = true;
			tracing::warn!(
				?interval,
				?declared,
				"a track's groups are longer than the declared join interval; HLS lists them as overruns"
			);
		}
	}
}

impl Intervals {
	/// Join with `hint`, the track's known longest group, or `None` to measure it.
	pub fn join(&self, hint: Option<Duration>, declare: Declare) -> Member {
		let hint = hint.filter(|hint| !hint.is_zero());
		let id = {
			let mut state = self.lock();
			let id = state.next;
			state.next += 1;
			state.members.insert(id, hint);
			if let Some(hint) = hint {
				state.check(hint);
			}
			id
		};
		Member {
			intervals: self.clone(),
			id,
			interval: hint,
			hinted: hint.is_some(),
			reported: None,
			finished: false,
			declare,
		}
	}

	/// A reservation gate started buffering the initial catalog: hold the declaration until it
	/// [opens](Self::open), since a reserved track may still join.
	pub fn hold(&self) {
		self.lock().held = true;
	}

	/// A reservation gate opened, making the initial catalog publish: the members present then are
	/// the publisher's batched track set, so the interval to declare in that catalog, once every one
	/// of them has its interval, from a hint or a window it wrote while the gate held. A lone member
	/// could be the first of tracks added one at a time, such as a short audio GOP ahead of a longer
	/// video one, so without a window of its own it still waits for one.
	///
	/// The caller writes the result into the catalog it is about to publish: unlike a [`Declare`],
	/// this runs under the catalog's lock. If that publish fails and the gate goes back to
	/// buffering, [`reclose`](Self::reclose) undoes this.
	pub fn open(&self) -> Option<Duration> {
		let mut state = self.lock();
		state.held = false;
		if state.members.len() >= 2 {
			state.settled = true;
		}
		let declared = state.ready();
		state.opened = declared.is_some();
		declared
	}

	/// The publish that [opened](Self::open) the gate failed and the gate buffers again: hold the
	/// declaration once more, forgetting the one the opening made, which never reached the wire.
	pub fn reclose(&self) {
		let mut state = self.lock();
		state.held = true;
		if std::mem::take(&mut state.opened) {
			state.declared = None;
		}
	}

	/// The interval declared, once every member had one.
	#[cfg(test)]
	pub fn declared(&self) -> Option<Duration> {
		self.lock().declared
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, State> {
		self.0.lock().unwrap_or_else(PoisonError::into_inner)
	}
}

/// One media track's place among the [`Intervals`], removed on drop.
pub(crate) struct Member {
	intervals: Intervals,
	id: u64,
	/// The hint, or the longest group measured so far.
	interval: Option<Duration>,
	/// The interval is a hint, which no measurement replaces.
	hinted: bool,
	/// The longest group reported, so an unchanged report costs no lock.
	reported: Option<Duration>,
	/// The track ended cleanly, so its media is all it will measure (see [`finish`](Self::finish)).
	finished: bool,
	declare: Declare,
}

impl Member {
	/// The track's interval: its hint, or what was measured so far.
	pub fn interval(&self) -> Option<Duration> {
		self.interval
	}

	/// Report the longest group measured so far, once a window has closed. A hint is never
	/// replaced, but its track's first window still counts toward the declaration.
	pub fn report(&mut self, measured: Option<Duration>) {
		let Some(measured) = measured.filter(|measured| !measured.is_zero()) else {
			return;
		};
		if self.reported.is_some_and(|reported| reported >= measured) {
			return;
		}
		self.reported = Some(measured);
		let ready = {
			let mut state = self.intervals.lock();
			state.settled = true;
			state.check(measured);
			if !self.hinted
				&& let Some(slot) = state.members.get_mut(&self.id)
			{
				*slot = Some(slot.map_or(measured, |interval| interval.max(measured)));
			}
			state.ready()
		};
		if !self.hinted {
			self.interval = Some(measured);
		}
		if let Some(interval) = ready {
			(self.declare)(interval);
		}
	}
}

impl Member {
	/// The track ended cleanly, having measured `partial` at most: a track shorter than a window
	/// declares what it saw, the longest group or else its whole span, so a short publication
	/// still declares its interval.
	pub fn finish(&mut self, partial: Option<Duration>) {
		if !self.hinted
			&& let Some(partial) = partial.filter(|partial| !partial.is_zero())
		{
			let mut state = self.intervals.lock();
			if let Some(slot @ None) = state.members.get_mut(&self.id) {
				*slot = Some(partial);
				self.interval = Some(partial);
			}
		}
		self.finished = true;
	}
}

impl Drop for Member {
	fn drop(&mut self) {
		// A track that ends no longer holds the declaration back, but what it measured or hinted
		// still counts, and a finished one is all it will ever measure.
		let ready = {
			let mut state = self.intervals.lock();
			if let Some(Some(interval)) = state.members.remove(&self.id) {
				state.departed = state.departed.max(Some(interval));
			}
			state.settled |= self.finished;
			state.ready()
		};
		if let Some(interval) = ready {
			(self.declare)(interval);
		}
	}
}

#[cfg(test)]
mod test {
	use super::*;

	fn secs(secs: f64) -> Duration {
		Duration::from_secs_f64(secs)
	}

	fn recorder() -> (Arc<Mutex<Vec<Duration>>>, impl Fn() -> Declare) {
		let declared = Arc::new(Mutex::new(Vec::new()));
		let make = {
			let declared = declared.clone();
			move || -> Declare {
				let declared = declared.clone();
				Box::new(move |interval| declared.lock().unwrap().push(interval))
			}
		};
		(declared, make)
	}

	#[test]
	fn nothing_is_declared_before_a_window_closes() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		let mut audio = intervals.join(Some(secs(0.1)), declare());
		let video = intervals.join(Some(secs(3.0)), declare());
		assert!(
			declared.lock().unwrap().is_empty(),
			"the tracks have written nothing yet"
		);
		audio.report(Some(secs(0.02)));
		assert_eq!(
			*declared.lock().unwrap(),
			[secs(3.0)],
			"the largest hint, not the first"
		);
		drop(video);
		assert_eq!(intervals.declared(), Some(secs(3.0)), "fixed once declared");
	}

	#[test]
	fn an_unmeasured_member_holds_the_declaration_back() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		let mut audio = intervals.join(None, declare());
		let mut video = intervals.join(None, declare());
		audio.report(Some(secs(0.02)));
		assert!(declared.lock().unwrap().is_empty(), "the video is still measuring");
		video.report(Some(secs(2.0)));
		assert_eq!(*declared.lock().unwrap(), [secs(2.0)]);
		video.report(Some(secs(3.0)));
		assert_eq!(*declared.lock().unwrap(), [secs(2.0)], "fixed once declared");
	}

	#[test]
	fn a_member_dropped_while_measuring_releases_the_declaration() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		let mut audio = intervals.join(None, declare());
		let video = intervals.join(None, declare());
		audio.report(Some(secs(1.0)));
		drop(video);
		assert_eq!(*declared.lock().unwrap(), [secs(1.0)]);
	}

	/// A publication shorter than a window still declares: each finished track counts what it
	/// saw, or its hint.
	#[test]
	fn a_short_publication_declares_at_its_end() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		let mut video = intervals.join(Some(secs(2.0)), declare());
		let mut audio = intervals.join(None, declare());
		video.finish(Some(secs(0.5)));
		drop(video);
		assert!(declared.lock().unwrap().is_empty(), "the audio is still measuring");
		audio.finish(Some(secs(0.1)));
		drop(audio);
		assert_eq!(
			*declared.lock().unwrap(),
			[secs(2.0)],
			"the hint, though the video left first"
		);
	}

	/// A gate opening on hinted tracks declares the largest hint at once, with nothing written.
	#[test]
	fn a_settled_hinted_set_declares_the_largest_hint() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		let _audio = intervals.join(Some(secs(0.1)), declare());
		let _video = intervals.join(Some(secs(2.0)), declare());
		assert_eq!(intervals.open(), Some(secs(2.0)));
		assert!(
			declared.lock().unwrap().is_empty(),
			"the caller writes it, not a callback"
		);
		assert_eq!(intervals.declared(), Some(secs(2.0)));
	}

	/// A lone member at the gate may be the first of tracks added one at a time.
	#[test]
	fn a_lone_hinted_member_waits_for_a_window() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		let mut audio = intervals.join(Some(secs(0.1)), declare());
		assert_eq!(intervals.open(), None, "a longer video may follow");
		let _video = intervals.join(Some(secs(2.0)), declare());
		audio.report(Some(secs(0.02)));
		assert_eq!(*declared.lock().unwrap(), [secs(2.0)], "not the audio's 100ms");
	}

	/// A window written while the gate holds declares nothing: a longer track reserved alongside may
	/// join before the gate opens, and the opening declares the largest of them.
	#[test]
	fn a_held_gate_waits_for_every_reserved_track() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		intervals.hold();
		let mut audio = intervals.join(Some(secs(0.1)), declare());
		audio.report(Some(secs(0.02)));
		drop(intervals.join(Some(secs(0.5)), declare()));
		assert!(declared.lock().unwrap().is_empty(), "the gate still holds");
		let _video = intervals.join(Some(secs(2.0)), declare());
		assert_eq!(intervals.open(), Some(secs(2.0)));
		assert!(declared.lock().unwrap().is_empty(), "the caller writes it");
	}

	/// A lone member that wrote a window while the gate held declares when the gate opens.
	#[test]
	fn a_lone_member_with_a_window_declares_at_the_opening() {
		let (_, declare) = recorder();
		let intervals = Intervals::default();
		intervals.hold();
		let mut audio = intervals.join(Some(secs(0.1)), declare());
		audio.report(Some(secs(0.02)));
		assert_eq!(intervals.open(), Some(secs(0.1)));
	}

	/// A failed opening forgets its declaration, so the next opening declares afresh.
	#[test]
	fn a_reclosed_gate_declares_again() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		intervals.hold();
		let _audio = intervals.join(Some(secs(0.1)), declare());
		let _video = intervals.join(Some(secs(2.0)), declare());
		assert_eq!(intervals.open(), Some(secs(2.0)));
		intervals.reclose();
		assert_eq!(intervals.declared(), None, "never reached the wire");
		let _late = intervals.join(Some(secs(4.0)), declare());
		assert!(declared.lock().unwrap().is_empty(), "held again");
		assert_eq!(intervals.open(), Some(secs(4.0)));
	}

	/// An unhinted member of a settled set is probed before the declaration.
	#[test]
	fn a_settled_set_waits_for_its_unhinted_member() {
		let (declared, declare) = recorder();
		let intervals = Intervals::default();
		let _audio = intervals.join(Some(secs(0.1)), declare());
		let mut video = intervals.join(None, declare());
		assert_eq!(intervals.open(), None, "the video is still measuring");
		video.report(Some(secs(2.0)));
		assert_eq!(*declared.lock().unwrap(), [secs(2.0)]);
	}

	#[test]
	fn a_hint_is_never_replaced_by_a_measurement() {
		let (_, declare) = recorder();
		let intervals = Intervals::default();
		let mut video = intervals.join(Some(secs(2.0)), declare());
		video.report(Some(secs(1.0)));
		video.report(Some(secs(3.0)));
		assert_eq!(video.interval(), Some(secs(2.0)));
	}
}
