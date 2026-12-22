//! Spike, never lands: a caught-up reader's place in its track's [`super::ring`], which hands
//! it each new group without the track lock, the cursor's walk, or the front's reader walk.
//!
//! A reader joins only while it is parked having read everything the track holds, and leaves
//! for the general path as soon as anything but the next live group happens.

use super::*;

/// How many groups a fast reader takes between settling its records, which the general path
/// does on each. Only the settling is put off: the keys themselves are kept until then.
const SETTLE: usize = 64;

/// What the log carries.
#[derive(Clone)]
pub(super) enum Landed {
	Group {
		group: group::Handle,
		/// The arrival position past it, where a cursor that took it resumes its walk.
		arrivals: usize,
	},
	/// Keys the publisher will never produce, none of which landed.
	Skipped(ops::Range<u64>),
}

/// See the module docs.
pub(crate) struct Fast {
	log: ring::Reader<Landed>,
	taken: Vec<u64>,
	skipped: Vec<ops::Range<u64>>,
	arrivals: usize,
}

/// What [`Subscriber::poll_fast`] found.
#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
pub(crate) enum FastRead {
	Group(group::Consumer),
	/// Keys to tell the peer are skipped, some of which the general path may have told.
	Skipped(ops::Range<u64>),
	/// The log closed: [leave](Subscriber::leave_fast) for the general path.
	Closed,
	Parked,
}

impl Fast {
	/// Hand a pending wake on to the thread's other readers of the track.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn relay(&self) {
		self.log.relay();
	}

	/// Read on from `caught_up`, joined after the general path looked again: what this logged
	/// before it was handed out there already, while a skip in between is still told here.
	#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
	pub(crate) fn activate(&mut self, caught_up: Self) {
		self.arrivals = caught_up.arrivals;
	}
}

impl TrackState {
	/// Log live group `key`, or close the log when `regular` is false: the group is not simply
	/// the next one, so its readers must judge it.
	pub(super) fn log_landed(&mut self, group: &group::Handle, regular: bool) {
		let arrivals = self.data.next_arrival;
		let log = self.data.log.get_mut().unwrap_or_else(PoisonError::into_inner);
		let Some(writer) = log else { return };
		if !regular || !writer.is_read() {
			*log = None;
			return;
		}
		writer.push(Landed::Group {
			group: group.clone(),
			arrivals,
		});
	}

	/// Log `groups` as skipped.
	pub(super) fn log_skipped(&mut self, groups: ops::Range<u64>) {
		if let Some(writer) = self.data.log.get_mut().unwrap_or_else(PoisonError::into_inner) {
			writer.push(Landed::Skipped(groups));
		}
	}

	/// Send every fast reader back to the general path, for a change the log cannot carry.
	pub(super) fn close_log(&mut self) {
		*self.data.log.get_mut().unwrap_or_else(PoisonError::into_inner) = None;
	}
}

#[cfg_attr(not(feature = "async"), expect(dead_code, reason = "async-only"))]
impl Subscriber {
	/// Join the fast path, parking `watch` on what ends it besides the log. `None` unless this
	/// reader follows one route's live edge and has read everything on it.
	pub(crate) fn join_fast(&mut self, watch: &kio::Waiter) -> Option<Fast> {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				let caught_up = cursor.filter.window.is_settled()
					&& cursor.filter.window.end().is_none()
					&& cursor.end_key.is_none()
					&& cursor.filter.returned.is_empty()
					&& !cursor.awaits_fill();
				if !caught_up {
					return None;
				}
				let state = cursor.state.read();
				// Groups land under this lock, so the reader misses none between the two paths.
				if !matches!(state.outcome, Outcome::Open)
					|| cursor.index != state.data.next_arrival
					|| !(state.data.newest_produced).is_some_and(|key| {
						// A verdict past the newest group may be told later, on a deadline the
						// general path holds.
						cursor.record.delivered.contains(key)
							&& state.data.drops.map.overlapping(&(key..u64::MAX)).next().is_none()
					})
				{
					return None;
				}
				let log = (state.data.log.lock().unwrap_or_else(PoisonError::into_inner))
					.get_or_insert_with(ring::Writer::new)
					.reader();
				let arrivals = state.data.next_arrival;
				drop(state);
				// Its registrations on the track go with it, or every group would still wake it.
				cursor.idle = None;
				Some(Fast {
					log,
					taken: Vec::with_capacity(SETTLE),
					skipped: Vec::with_capacity(SETTLE),
					arrivals,
				})
			}
			Inner::Resume(resume, _) => {
				let fast = resume.join_fast(watch)?;
				Some(fast)
			}
		}
	}

	/// The next group off the log, or park `waiter` for one.
	pub(crate) fn poll_fast(&mut self, fast: &mut Fast, waiter: &kio::Waiter) -> FastRead {
		loop {
			let (group, arrivals) = match fast.log.poll(waiter) {
				ring::Next::Entry(Landed::Group { group, arrivals }) => (group, arrivals),
				ring::Next::Entry(Landed::Skipped(groups)) => {
					fast.skipped.push(groups.clone());
					if fast.skipped.len() == SETTLE {
						self.settle_fast(fast);
					}
					return FastRead::Skipped(groups);
				}
				ring::Next::Closed => return FastRead::Closed,
				ring::Next::Parked => return FastRead::Parked,
			};
			if arrivals <= fast.arrivals {
				continue;
			}
			fast.arrivals = arrivals;
			fast.taken.push(group.start);
			if fast.taken.len() == SETTLE {
				self.settle_fast(fast);
			}
			return FastRead::Group(self.hand_out_fast(&group));
		}
	}

	/// Hand out `group` as a take does, its records left to [`Self::settle_fast`].
	pub(in super::super) fn hand_out_fast(&mut self, group: &group::Handle) -> group::Consumer {
		let consumer = match &mut self.inner {
			Inner::Plain(cursor) => {
				let consumer = group.peek();
				consumer.cache_refresh();
				cursor.deliver(consumer)
			}
			Inner::Resume(resume, _) => resume.hand_out_fast(group),
		};
		let meter = self.stats.meter().for_group(self.stats_sub.as_ref(), group.start);
		consumer.with_meter(meter)
	}

	fn settle_fast(&mut self, fast: &mut Fast) {
		self.settle_skipped(&fast.skipped);
		fast.skipped.clear();
		self.settle_taken(&fast.taken, fast.arrivals);
		fast.taken.clear();
	}

	/// Record `runs` as told skipped on the copy that logged them, as its own drop scan would,
	/// or it would ask for them again once the cache forgets them.
	pub(in super::super) fn settle_skipped(&mut self, runs: &[ops::Range<u64>]) {
		match &mut self.inner {
			Inner::Plain(cursor) => {
				for run in runs {
					cursor.record.tell(run.clone(), Report::Final);
					if let Some(misses) = &mut cursor.misses {
						misses.give_up_skipped(run.clone(), &mut Vec::new());
					}
				}
			}
			Inner::Resume(resume, _) => resume.settle_skipped(runs),
		}
	}

	/// Record `keys`, ascending, as handed out, on every layer.
	pub(in super::super) fn settle_taken(&mut self, keys: &[u64], arrivals: usize) {
		let Some((&last, rest)) = keys.split_last() else {
			return;
		};
		match &mut self.inner {
			Inner::Plain(cursor) => {
				cursor.index = arrivals;
				for key in rest {
					cursor.record.delivered.insert(*key);
				}
			}
			Inner::Resume(resume, logical) => {
				resume.settle_taken(keys, arrivals);
				for key in rest {
					logical.record.delivered.insert(*key);
				}
			}
		}
		self.arrival_end = self.arrival_end.max(last + 1);
		self.hand_out(last, false);
		for key in keys {
			self.settle_if_dropping(*key);
		}
		self.settle_record(Some(last));
	}

	/// Return to the general path, which reads on from the last group handed out.
	pub(crate) fn leave_fast(&mut self, mut fast: Fast) {
		self.settle_fast(&mut fast);
	}
}
