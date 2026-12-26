//! A track between whoever pushes it into a switch and whoever takes it out: a link or a handle
//! on either side.

use std::{
	sync::Arc,
	task::{Poll, ready},
};

use super::{Error, Offer, RefuseCode, Tune};
use crate::{Path, StreamError, group, track};

/// How far a push came, which both its sides follow and either may end.
enum State {
	Offered,
	Accepted(Tune),
	Over(End),
}

/// How a push ended. The first word stands.
#[derive(Clone, Debug)]
pub(super) enum End {
	/// The taking side never took it.
	Refused(RefuseCode),
	/// Either side cut it.
	Cut(StreamError),
	/// The taking side has all of it, and last wanted it so.
	Finished(Tune),
}

impl From<End> for Result<(), Error> {
	fn from(end: End) -> Self {
		match end {
			End::Refused(code) => Err(Error::Refused(code)),
			End::Cut(err) => Err(Error::Reset(err)),
			End::Finished(_) => Ok(()),
		}
	}
}

/// What the two sides of a push share.
#[derive(Clone)]
pub(super) struct Handoff(kio::Shared<State>);

impl Handoff {
	pub fn new() -> Self {
		Self(kio::Shared::new(State::Offered))
	}

	/// The taking side wants the track so, from now on. No-op once over.
	pub fn tune(&self, tune: Tune) {
		let mut state = self.0.lock();
		let moved = match &*state {
			State::Offered => true,
			State::Accepted(was) => *was != tune,
			State::Over(_) => false,
		};
		if moved {
			*state = State::Accepted(tune);
		}
	}

	/// End it, unless it already did.
	pub fn end(&self, end: End) {
		let mut state = self.0.lock();
		if !matches!(&*state, State::Over(_)) {
			*state = State::Over(end);
		}
	}

	/// The taking side has all of the track. No-op on one that is over or was not taken.
	pub fn finish(&self) {
		let mut state = self.0.lock();
		if let State::Accepted(tune) = &*state {
			let tune = *tune;
			*state = State::Over(End::Finished(tune));
		}
	}

	/// How the taking side wants the track, unless it is over or was not taken yet.
	pub fn tuned(&self) -> Option<Tune> {
		match &*self.0.read() {
			State::Accepted(tune) => Some(*tune),
			State::Offered | State::Over(_) => None,
		}
	}

	/// How the taking side wants the track, once that differs from `last`, or how it ended.
	pub fn poll_tune(&self, last: Option<Tune>, waiter: &kio::Waiter) -> Poll<Result<Tune, End>> {
		let mut answer = None;
		let _ = self.0.poll(waiter, |state| {
			answer = match &**state {
				State::Offered => None,
				State::Accepted(tune) => (last != Some(*tune)).then_some(Ok(*tune)),
				State::Over(end) => Some(Err(end.clone())),
			};
			match answer.is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		});
		answer.map_or(Poll::Pending, Poll::Ready)
	}

	/// How it ended.
	pub fn poll_end(&self, waiter: &kio::Waiter) -> Poll<End> {
		let mut answer = None;
		let _ = self.0.poll(waiter, |state| match &**state {
			State::Over(end) => {
				answer = Some(end.clone());
				Poll::Ready(())
			}
			State::Offered | State::Accepted(_) => Poll::Pending,
		});
		answer.map_or(Poll::Pending, Poll::Ready)
	}
}

/// One side of a push, whose drop cuts it.
pub(super) struct Side {
	pub handoff: Handoff,
	/// What dropping it says.
	unsaid: End,
}

impl Side {
	pub fn new(handoff: Handoff, unsaid: End) -> Self {
		Self { handoff, unsaid }
	}
}

impl Drop for Side {
	fn drop(&mut self) {
		self.handoff.end(self.unsaid.clone());
	}
}

/// A track on its way to whoever takes it.
pub(super) struct Call {
	pub offer: Arc<Offer>,
	pub info: track::Info,
	pub track: track::Consumer,
	/// The taking side.
	pub side: Side,
}

/// A track someone pushed to a prefix listened at here. Dropping it refuses the track.
pub struct Incoming {
	prefix: Path,
	call: Call,
}

impl std::fmt::Debug for Incoming {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Incoming")
			.field("offer", &self.call.offer)
			.field("info", &self.call.info)
			.field("prefix", &self.prefix)
			.finish_non_exhaustive()
	}
}

impl Incoming {
	pub(super) fn new(prefix: Path, call: Call) -> Self {
		Self { prefix, call }
	}

	/// What the publisher and the relays on the way say of the track.
	///
	/// A relay renames an Identity its publisher did not choose, so nobody passes for another who
	/// did not either. Any other is the publisher's word.
	pub fn offer(&self) -> &Offer {
		&self.call.offer
	}

	/// The track's properties, its priority and max age being the publisher's.
	pub fn info(&self) -> &track::Info {
		&self.call.info
	}

	/// The prefix listened at that covers it.
	pub fn prefix(&self) -> &Path {
		&self.prefix
	}

	/// Whether the publisher gave up on it already.
	pub fn is_closed(&self) -> bool {
		self.call.side.handoff.poll_end(&kio::Waiter::noop()).is_ready()
	}

	/// Take the track as `tune` says. Its groups are on their way only from now on.
	pub fn accept(self, tune: Tune) -> Subscriber {
		let Call {
			offer,
			info,
			track,
			mut side,
		} = self.call;
		side.unsaid = End::Cut(StreamError::Cancel);
		// Reading first, so no group arrives before anyone reads.
		let feed = Feed::new(&track, tune.reading());
		side.handoff.tune(tune);
		Subscriber {
			offer,
			info,
			feed,
			tune,
			side,
			last: None,
		}
	}

	/// Turn the track away, before any of its groups is sent.
	pub fn refuse(self, code: RefuseCode) {
		self.call.side.handoff.end(End::Refused(code));
	}
}

/// A track taken from whoever pushes it. Dropping it hangs up on them.
pub struct Subscriber {
	offer: Arc<Offer>,
	info: track::Info,
	feed: Feed,
	tune: Tune,
	side: Side,
	/// The latest group there was, if any, once the push was found cut. A publisher on this switch
	/// may go on writing to the track it withdrew.
	last: Option<Option<u64>>,
}

impl std::fmt::Debug for Subscriber {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Subscriber")
			.field("offer", &self.offer)
			.field("tune", &self.tune)
			.finish_non_exhaustive()
	}
}

impl Subscriber {
	/// What the publisher and the relays on the way say of the track.
	pub fn offer(&self) -> &Offer {
		&self.offer
	}

	/// The track's properties, its priority and max age being the publisher's.
	pub fn info(&self) -> &track::Info {
		&self.info
	}

	/// How it is taken now.
	pub fn tune(&self) -> Tune {
		self.tune
	}

	/// Take it otherwise from now on, which every relay on the way and the publisher follow.
	pub fn update(&mut self, tune: Tune) {
		self.tune = tune;
		self.feed.tune(tune.reading());
		self.side.handoff.tune(tune);
	}

	/// The next group, as it arrives, or `None` once the publisher finished the track.
	///
	/// Fails once the push is cut and the groups it left behind are read, those already handed out
	/// readable as far as they came.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<group::Consumer>, crate::Error>> {
		let cut = match self.side.handoff.poll_end(waiter) {
			Poll::Pending => None,
			Poll::Ready(End::Finished(_)) => return Poll::Ready(Ok(None)),
			Poll::Ready(End::Cut(err)) => Some(err),
			// Only the taking side refuses, and it took the track.
			Poll::Ready(End::Refused(_)) => Some(StreamError::Cancel),
		};
		if cut.is_some() && self.last.is_none() {
			self.last = Some(self.feed.latest());
		}
		let next = self.feed.poll(waiter, |track, waiter| track.poll_recv_group(waiter));
		if let Poll::Ready(Ok(None)) = next {
			self.side.handoff.finish();
			return next;
		}
		let Some(err) = cut else { return next };
		let left = matches!(&next, Poll::Ready(Ok(Some(group))) if Some(group.start) <= self.last.flatten());
		if left || matches!(next, Poll::Ready(Err(_))) {
			return next;
		}
		// Nothing written since is the listener's, however the track goes on.
		self.feed = Feed::Failed(err.clone().into());
		Poll::Ready(Err(err.into()))
	}
}

/// Reads the copy of a track a hop holds.
pub(super) enum Feed {
	/// The copy has yet to answer.
	Asking(Box<track::Subscribing>, track::Subscription),
	Reading(Box<track::Subscriber>),
	Failed(crate::Error),
}

impl Feed {
	pub fn new(track: &track::Consumer, wanted: track::Subscription) -> Self {
		let mut feed = Self::Asking(Box::new(track.subscribe(wanted.clone()).into_inner()), wanted);
		// Every copy that is pushed knows its properties, so this is ready at once.
		let _ = feed.poll(&kio::Waiter::noop(), |_, _| Poll::<Result<(), _>>::Pending);
		feed
	}

	/// Ask for it otherwise.
	pub fn tune(&mut self, wanted: track::Subscription) {
		match self {
			Self::Asking(_, asked) => *asked = wanted,
			// Moot on a track that ended.
			Self::Reading(track) => _ = track.update(wanted),
			Self::Failed(_) => {}
		}
	}

	/// Group `key` waits for a stream now, in the place of `back`, which goes back to the track.
	pub fn hold(&mut self, key: Option<u64>, back: Option<u64>) {
		let Self::Reading(track) = self else { return };
		if let Some(back) = back {
			track.give_back(back);
		}
		track.hold(key);
	}

	/// The start of the latest group, if any came.
	fn latest(&self) -> Option<u64> {
		match self {
			Self::Reading(track) => track.latest_key(),
			Self::Asking(..) | Self::Failed(_) => None,
		}
	}

	/// The units of the track's timestamps, if it has any.
	pub fn timescale(&self) -> Option<crate::Timescale> {
		match self {
			Self::Reading(track) => track.info().timescale,
			Self::Asking(..) | Self::Failed(_) => None,
		}
	}

	/// Read through `read`, once there is something to read.
	pub fn poll<T>(
		&mut self,
		waiter: &kio::Waiter,
		read: impl FnOnce(&mut track::Subscriber, &kio::Waiter) -> Poll<Result<T, crate::Error>>,
	) -> Poll<Result<T, crate::Error>> {
		if let Self::Asking(asking, wanted) = self {
			let wanted = wanted.clone();
			match ready!(kio::Task::poll(&mut **asking, waiter)) {
				Ok(track) => {
					*self = Self::Reading(Box::new(track));
					self.tune(wanted);
				}
				Err(err) => *self = Self::Failed(err),
			}
		}
		match self {
			Self::Reading(track) => read(track, waiter),
			Self::Failed(err) => Poll::Ready(Err(err.clone())),
			Self::Asking(..) => Poll::Pending,
		}
	}
}

/// A track pushed from here. Dropping it withdraws the track, so keep it until
/// [`Self::poll_closed`] says the listener has all of it.
pub struct Publish {
	side: Side,
}

impl std::fmt::Debug for Publish {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Publish").finish_non_exhaustive()
	}
}

impl Publish {
	pub(super) fn new(handoff: Handoff) -> Self {
		Self {
			side: Side::new(handoff, End::Cut(StreamError::Cancel)),
		}
	}

	/// How the listener wants the track, once it takes it. No group is sent before.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_accepted(&self, waiter: &kio::Waiter) -> Poll<Result<Tune, Error>> {
		Poll::Ready(match ready!(self.side.handoff.poll_tune(None, waiter)) {
			Ok(tune) => Ok(tune),
			Err(End::Finished(tune)) => Ok(tune),
			Err(End::Refused(code)) => Err(Error::Refused(code)),
			Err(End::Cut(err)) => Err(Error::Reset(err)),
		})
	}

	/// Ready once the push is over: `Ok` when the listener has all of a finished track, or why it
	/// never took it or no longer does. Publish again to reach whoever else listens there.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		self.side.handoff.poll_end(waiter).map(Into::into)
	}
}
