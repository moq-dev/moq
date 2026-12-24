//! Keeps a raw reader's live joins where they started, for a stated [`Delay::min`].
//!
//! No subscription carries the min, and a live join reaches back as far as its max. So a reader
//! stating one joins that narrow. Widening the join at once would ask for the backlog below, so
//! it is held as history from where it started. Once the max has passed since, every group below
//! has been superseded for longer than it, so the join returns to live at the max.
//! `moq-ffi` carries this module and its tests too, until `Delivery` replaces `Delay` in 0.23.0.
#![expect(deprecated, reason = "`Delay::min` until `Delivery` replaces `Delay` in 0.23.0")]

use std::task::Poll;
use std::time::Duration;

use kio::clock::Instant;
use moq_mux::container::Delay;
use moq_net::track::{Control, Range, Start, Subscription};

/// A raw reader's subscription and where its live joins started. Dropping it ends its [`Keeper`].
pub(crate) struct Join {
	control: Control,
	state: kio::Shared<State>,
}

struct State {
	/// Taken once the reader leaves: a control keeps the subscription in the track's demand.
	control: Option<Control>,
	delay: Delay,
	/// When the latest narrow join was asked.
	joined: Instant,
	/// The live joins held as history.
	held: Vec<Held>,
	/// The keeper has something new to look at.
	changed: bool,
}

/// A live join held as history: the start and end of the range it became, and since when.
#[derive(Clone, Copy)]
struct Held {
	start: u64,
	end: Option<u64>,
	since: Instant,
}

/// `subscription` as a reader at `delay` first asks for it: each range starting at the oldest
/// group joins live, reaching back by the min alone when one is stated.
pub(crate) fn subscription(delay: Delay, subscription: Subscription) -> Subscription {
	let max = match delay.min {
		Some(min) => Some(delay.max.map_or(min, |max| max.min(min))),
		None => delay.max,
	};
	Delay::default().with_max(max).subscription(subscription)
}

/// How far back `range` joins live while that is short of `max`, `None` being no limit.
fn narrow(range: &Range, max: Option<Duration>) -> Option<Duration> {
	match range.start {
		Start::Live { max: Some(reach), .. } => Some(reach).filter(|reach| max.is_none_or(|max| max > *reach)),
		_ => None,
	}
}

impl Join {
	/// The joins of a track subscribed with [`subscription`] at `delay`, and what returns them to
	/// live.
	pub fn new(control: Control, delay: Delay) -> (Self, Keeper) {
		let state = kio::Shared::new(State {
			control: Some(control.clone()),
			delay,
			joined: kio::clock::now(),
			held: Vec::new(),
			changed: false,
		});
		let keeper = Keeper(state.clone());
		(Self { control, state }, keeper)
	}

	pub fn control(&self) -> &Control {
		&self.control
	}

	/// Whether a range asks for any of `groups`, so not getting them is a loss rather than what a live
	/// join left out.
	pub fn asks(&self, groups: &std::ops::Range<u64>) -> bool {
		(self.control.subscription().ranges.iter()).any(|range| {
			let after = match range.start {
				Start::Live { .. } => false,
				Start::Time(start) => start < groups.end,
				_ => true,
			};
			after && range.end.is_none_or(|end| groups.start <= end)
		})
	}

	/// Whether [`Self::start`] can still hold a join.
	pub fn starting(&self) -> bool {
		let max = self.state.read().delay.max;
		let ranges = self.control.subscription().ranges;
		// Among other ranges, only a join at the latest group can be told where it started.
		let reaches = |reach: Duration| ranges.len() == 1 || reach.is_zero();
		ranges.iter().filter_map(|range| narrow(range, max)).any(reaches)
	}

	/// Hold each join still to start: at `floor`, the start its only range resolved to, or for a
	/// join at the latest group, at `latest`, the latest one known.
	pub fn start(&self, floor: Option<u64>, latest: Option<u64>) {
		let mut state = self.state.lock();
		let mut next = self.control.subscription();
		let floor = floor.filter(|_| next.ranges.len() == 1);
		// A group history asks for says nothing about the joins beside it.
		let asked = |range: &Range, group| !state.live(range) && history(range, group);
		let latest = latest.filter(|latest| !next.ranges.iter().any(|range| asked(range, *latest)));
		let since = kio::clock::now();
		let mut held = state.held.clone();
		for range in &mut next.ranges {
			let Some(reach) = narrow(range, state.delay.max) else {
				continue;
			};
			let Some(start) = floor.or(latest.filter(|_| reach.is_zero())) else {
				continue;
			};
			if range.end.is_none_or(|end| end >= start) {
				range.start = Start::Time(start);
				let end = range.end;
				held.push(Held { start, end, since });
			}
		}
		// A track that ended refuses this, with nothing left to ask for.
		if held.len() > state.held.len() && self.control.update(next).is_ok() {
			state.held = held;
			state.changed = true;
		}
	}

	/// Replace the preferences, keeping the join of each range starting at the oldest group that the
	/// subscription already asks with the same end. A refusal leaves them as they were.
	pub fn update(&self, asked: Subscription, delay: Delay) -> moq_net::Result<()> {
		let mut state = self.state.lock();
		let current = self.control.subscription();
		let mut next = subscription(delay, asked.clone());
		for (range, asked) in next.ranges.iter_mut().zip(&asked.ranges) {
			if asked.start != Start::Oldest {
				continue;
			}
			let mut kept = (current.ranges.iter()).filter(|kept| kept.end == range.end && state.live(kept));
			match kept.next() {
				// Still to start, so it stays as narrow as it was asked.
				Some(kept) if narrow(kept, state.delay.max).is_some() && narrow(kept, delay.max).is_some() => {
					range.start = kept.start;
				}
				Some(kept) => {
					range.start = match kept.start {
						Start::Live { min, .. } => Start::Live { min, max: delay.max },
						start => start,
					}
				}
				None if narrow(range, delay.max).is_some() => state.joined = kio::clock::now(),
				None => {}
			}
		}
		match self.control.update(next) {
			// A track that ended has nothing left to ask for.
			Ok(()) | Err(moq_net::Error::Closed) => {}
			Err(err) => return Err(err),
		}
		state.delay = delay;
		state.release();
		state.changed = true;
		Ok(())
	}
}

impl Drop for Join {
	fn drop(&mut self) {
		let mut state = self.state.lock();
		state.control = None;
		state.changed = true;
	}
}

/// Whether `range` asks for `group` as history.
fn history(range: &Range, group: u64) -> bool {
	let after = match range.start {
		Start::Live { .. } => false,
		Start::Time(start) => start <= group,
		_ => true,
	};
	after && range.end.is_none_or(|end| group <= end)
}

impl State {
	/// Whether `range` is a live join, or was one before it was held.
	fn live(&self, range: &Range) -> bool {
		matches!(range.start, Start::Live { .. }) || self.held(range).is_some()
	}

	fn held(&self, range: &Range) -> Option<Held> {
		(self.held.iter().copied()).find(|held| range.start == Start::Time(held.start) && range.end == held.end)
	}

	/// When `range` can join live at the max with nothing below where it started coming back, `None`
	/// when it already does or never can.
	fn releases(&self, range: &Range) -> Option<Instant> {
		let max = self.delay.max?;
		match (self.held(range), narrow(range, Some(max))) {
			(Some(held), _) => Some(held.since.saturating_add(max)),
			// One never told where it started left out what was superseded for longer than its reach.
			(None, Some(reach)) => Some(self.joined.saturating_add(max.saturating_sub(reach))),
			(None, None) => None,
		}
	}

	/// Return each join whose time has come to live, answering when the next one's does.
	fn release(&mut self) -> Option<Instant> {
		let control = self.control.as_ref()?;
		let now = kio::clock::now();
		let current = control.subscription();
		let mut next = current.clone();
		let mut wake: Option<Instant> = None;
		for range in &mut next.ranges {
			match self.releases(range) {
				Some(at) if at <= now => {
					range.start = Start::Live {
						min: None,
						max: self.delay.max,
					}
				}
				Some(at) => wake = Some(wake.map_or(at, |wake| wake.min(at))),
				None => {}
			}
		}
		// A track that ended refuses this, with nothing left to ask for.
		if next != current && control.update(next).is_err() {
			return None;
		}
		let ranges = control.subscription().ranges;
		self.held.retain(|held| {
			(ranges.iter()).any(|range| range.start == Start::Time(held.start) && range.end == held.end)
		});
		wake
	}
}

/// Returns a [`Join`]'s ranges to live, until it drops.
pub(crate) struct Keeper(kio::Shared<State>);

impl Keeper {
	/// Keep the joins while `read` runs.
	pub async fn beside<T>(self, read: impl Future<Output = T>) -> T {
		let mut read = std::pin::pin!(read);
		tokio::select! {
			biased;
			result = &mut read => result,
			() = self.run() => read.await,
		}
	}

	async fn run(self) {
		loop {
			let wake = {
				let mut state = self.0.lock();
				if state.control.is_none() {
					return;
				}
				state.changed = false;
				state.release()
			};
			let changed = async {
				let changed = |state: &kio::Ref<'_, State>| match state.changed {
					true => Poll::Ready(()),
					false => Poll::Pending,
				};
				drop(self.0.wait(changed).await);
			};
			let released = async {
				match wake {
					Some(wake) => kio::clock::sleep_until(wake).await,
					None => std::future::pending().await,
				}
			};
			tokio::select! {
				_ = changed => {}
				_ = released => {}
			}
		}
	}
}
