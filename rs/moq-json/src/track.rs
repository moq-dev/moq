//! The subscription a JSON reader opens for itself, and joins again for a group it lost.

use std::task::{Poll, ready};

use moq_net::track::{self, Info, Item, Ordered, Start, Subscriber, Subscription};

use crate::Result;

/// How many times in a row a reader joins the track again without reading a new frame, so a group
/// that is always reset is given up until the next one. Through an origin, which itself asks twice
/// more, that survives 26 resets; a publisher short of stream credit was seen to reset one nine
/// times within an update or two.
const MAX_REJOINS: u32 = 8;

/// How a reader takes groups off its subscription: in key order, or as they arrive.
pub(crate) trait Reads {
	fn open(subscriber: Subscriber) -> Self;
	fn info(&self) -> &Info;
	fn update(&mut self, subscription: Subscription) -> moq_net::Result<()>;
}

impl Reads for Ordered {
	fn open(subscriber: Subscriber) -> Self {
		subscriber.ordered()
	}

	fn info(&self) -> &Info {
		Ordered::info(self)
	}

	fn update(&mut self, subscription: Subscription) -> moq_net::Result<()> {
		Ordered::update(self, subscription)
	}
}

impl Reads for Subscriber {
	fn open(subscriber: Subscriber) -> Self {
		subscriber
	}

	fn info(&self) -> &Info {
		Subscriber::info(self)
	}

	fn update(&mut self, subscription: Subscription) -> moq_net::Result<()> {
		Subscriber::update(self, subscription)
	}
}

/// A reader's own subscription, resolved by its first read.
pub(crate) enum Track<R> {
	Subscribing(track::Subscribing),
	// Boxed: the reader dwarfs the pending subscription.
	Open(Box<R>),
}

impl<R: Reads> Track<R> {
	/// Subscribe now when the track already resolves, as an in-process one does, so the publisher
	/// sees the reader before its first read; otherwise the first read resolves it, and reports a
	/// refusal.
	pub fn join(source: &track::Consumer, subscription: Subscription) -> Self {
		let mut track = Self::Subscribing(source.subscribe(subscription).into_inner());
		let _ = track.poll_open(&kio::Waiter::noop());
		track
	}

	/// The resolved subscription, waiting for it first. A refusal repeats.
	pub fn poll_open(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<&mut R>> {
		if let Self::Subscribing(pending) = self {
			*self = Self::Open(Box::new(R::open(ready!(pending.poll_ok(waiter))?)));
		}
		let Self::Open(track) = self else {
			unreachable!("resolved above")
		};
		Poll::Ready(Ok(track))
	}

	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		Poll::Ready(Ok(ready!(self.poll_open(waiter))?.info().clone()))
	}

	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		match self {
			Self::Subscribing(track) => Ok(track.update(subscription)?),
			Self::Open(track) => Ok(track.update(subscription)?),
		}
	}
}

/// A track read in key order, joined again when its newest group is lost: its publisher may not
/// open another for a long time.
pub(crate) struct Rejoining {
	source: track::Consumer,
	/// What the reader last asked for, which every later join asks again.
	subscription: Subscription,
	track: Track<Ordered>,
	/// The lowest group still worth reading, since a track joined again repeats older ones.
	floor: u64,
	/// The newest group lost.
	lost: Option<Lost>,
	/// The group [`Self::track`] was joined again for, below which it asks for no history.
	resumed: Option<u64>,
}

struct Lost {
	group: u64,
	/// How many times the track was joined again since the last new frame.
	rejoins: u32,
	/// No group past it was taken, nor the track joined again, since it was last lost.
	waiting: bool,
}

impl Rejoining {
	pub fn new(source: track::Consumer, subscription: Subscription) -> Self {
		Self {
			track: Track::join(&source, subscription.clone()),
			source,
			subscription,
			floor: 0,
			lost: None,
			resumed: None,
		}
	}

	pub fn name(&self) -> &str {
		self.source.name()
	}

	pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<Info>> {
		self.track.poll_info(waiter)
	}

	/// Retune the open subscription and every later join.
	pub fn update(&mut self, subscription: Subscription) -> Result<()> {
		// History below the group last joined for was read before that join, so it isn't asked for
		// again. With nothing else left to ask, the read ends as the ranges do.
		let asked = self.resumed.and_then(|group| resume(&subscription, group));
		self.track.update(asked.unwrap_or_else(|| subscription.clone()))?;
		self.subscription = subscription;
		Ok(())
	}

	/// Read nothing below `group` from here on.
	pub fn advance(&mut self, group: u64) {
		self.floor = self.floor.max(group);
	}

	/// A frame not read before was, so the track may be joined again as often as at first.
	pub fn progress(&mut self) {
		if let Some(lost) = &mut self.lost {
			lost.rejoins = 0;
		}
	}

	/// Note that `group` was lost, or every group up to it.
	pub fn lose(&mut self, group: u64) {
		if group < self.floor {
			return;
		}
		match &mut self.lost {
			Some(lost) if group <= lost.group => lost.waiting = true,
			lost => {
				*lost = Some(Lost {
					group,
					rejoins: 0,
					waiting: true,
				});
			}
		}
	}

	/// The next group past any already taken, noting each one the track gave up on.
	pub fn poll_next_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::group::Consumer>>> {
		loop {
			match ready!(ready!(self.track.poll_open(waiter))?.poll_next_item(waiter)?) {
				Some(Item::Group(group)) if group.start < self.floor => {}
				Some(Item::Group(group)) => {
					if let Some(lost) = &mut self.lost {
						lost.waiting = false;
					}
					return Poll::Ready(Ok(Some(group)));
				}
				Some(Item::Gap { range, .. }) => self.lose(range.end.saturating_sub(1)),
				Some(_) => {}
				None => return Poll::Ready(Ok(None)),
			}
		}
	}

	/// The next group, joining the track again when the newest was lost and nothing newer is here.
	/// A track that ended is not joined again.
	pub fn poll_newest_group(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<moq_net::group::Consumer>>> {
		loop {
			let next = self.poll_next_group(waiter)?;
			// Ranges that end are read once their last group was handed out, though it was lost since.
			let done = match &next {
				Poll::Ready(Some(_)) => true,
				Poll::Ready(None) => self.ended(),
				Poll::Pending => false,
			};
			if done || !self.rejoin() {
				return next.map(Ok);
			}
		}
	}

	/// Whether the track itself ended, rather than only the ranges asked of it.
	fn ended(&mut self) -> bool {
		match &mut self.track {
			Track::Subscribing(_) => false,
			Track::Open(track) => track.poll_finished(&kio::Waiter::noop()).is_ready(),
		}
	}

	/// Join the track again for the newest group lost, unless none is or it was given up.
	fn rejoin(&mut self) -> bool {
		let Some(lost) = self.lost.as_mut().filter(|lost| lost.waiting) else {
			return false;
		};
		lost.waiting = false;
		if lost.rejoins == MAX_REJOINS {
			return false;
		}
		let Some(subscription) = resume(&self.subscription, lost.group) else {
			return false;
		};
		lost.rejoins += 1;
		let group = lost.group;
		let mut track = Track::join(&self.source, subscription);
		// An ended broadcast takes no subscription, but the track already open reads on.
		if matches!(track.poll_open(&kio::Waiter::noop()), Poll::Ready(Err(_))) {
			return false;
		}
		// The old subscription drops only now, so the track stays wanted throughout.
		self.track = track;
		self.resumed = Some(group);
		true
	}
}

/// `subscription` asking for no history below `group`, or `None` when it wants nothing from there
/// on. A live join is placed by its own delay.
fn resume(subscription: &Subscription, group: u64) -> Option<Subscription> {
	let mut ranges = subscription.ranges.clone();
	ranges.retain(|range| range.end.is_none_or(|end| group <= end));
	for range in &mut ranges {
		match range.start {
			Start::Oldest => range.start = Start::Time(group),
			Start::Time(start) if start < group => range.start = Start::Time(group),
			_ => {}
		}
	}
	(!ranges.is_empty()).then(|| subscription.clone().with_ranges(ranges))
}

#[cfg(test)]
mod test;
