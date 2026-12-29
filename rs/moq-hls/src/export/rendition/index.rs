//! The ordered feed the grid reads. Only payload reads decode the container.

use std::task::{Poll, ready};

use hang::catalog::Container;
use moq_mux::container::Container as _;
use moq_net::{Timestamp, group, meta, track};

use super::Rendition;
use super::read::{First, Opened, Reach, times};

/// Whether a live index places `rendition`'s groups by their frame times alone, reading no payload.
pub(super) fn timed(rendition: &Rendition) -> bool {
	!rendition.resizes() && by_headers(rendition.config.container())
}

/// Whether the transport times of `container`'s frames track the newest sample so far.
pub(super) fn by_headers(container: &Container) -> bool {
	// A CMAF frame can hold an entire fragment.
	matches!(container, Container::Legacy | Container::Raw | Container::Loc)
}

pub(super) enum Opening {
	Headers(meta::Subscribing, track::Consumer),
	Payload(track::Subscribing),
}

impl Opening {
	/// Follow `track` under `subscription`, by its `headers` alone when they place its groups.
	pub(super) fn new(
		broadcast: &moq_net::broadcast::Consumer,
		track: track::Consumer,
		headers: bool,
		subscription: track::Subscription,
	) -> moq_net::Result<Self> {
		let track = track.unmetered();
		if headers {
			match broadcast.meta(track.name()) {
				Ok(meta) => {
					return Ok(Self::Headers(
						meta.unmetered().subscribe(subscription).into_inner(),
						track,
					));
				}
				// End refuses fresh lookups. The info query already pinned the payload copy,
				// which can still drain the original broadcast's last groups.
				Err(_) if broadcast.poll_closed(&kio::Waiter::noop()).is_ready() => {}
				Err(err) => return Err(err),
			}
		}
		Ok(Self::Payload(track.subscribe(subscription).into_inner()))
	}

	pub(super) fn poll(&self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Reader>> {
		Poll::Ready(Ok(match self {
			Self::Headers(sub, track) => Reader::Headers(ready!(sub.poll_ok(waiter))?.ordered(), track.clone()),
			Self::Payload(sub) => Reader::Payload(ready!(sub.poll_ok(waiter))?.ordered()),
		}))
	}
}

pub(super) enum Reader {
	Headers(meta::Ordered, track::Consumer),
	Payload(track::Ordered),
}

/// The next item from the ordered index, retaining a gap instead of silently passing it.
pub(super) enum Item {
	Group(Group),
	Gap { range: std::ops::Range<u64>, skipped: bool },
}

impl Reader {
	/// Where the track ends, once it says.
	pub(super) fn poll_finished(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<track::Position>> {
		match self {
			Self::Headers(reader, ..) => reader.poll_finished(waiter),
			Self::Payload(reader) => reader.poll_finished(waiter),
		}
	}

	pub(super) fn update(&mut self, subscription: track::Subscription) -> moq_net::Result<()> {
		match self {
			Self::Headers(reader, ..) => reader.update(subscription),
			Self::Payload(reader) => reader.update(subscription),
		}
	}

	/// The largest location the publisher reported to this subscription. The payload track of a
	/// [`Self::Headers`] reader may be idle and never learn it.
	pub(super) fn poll_largest(&mut self, waiter: &kio::Waiter) -> Poll<Option<track::Position>> {
		match self {
			Self::Headers(reader, ..) => reader.poll_largest(waiter),
			Self::Payload(reader) => reader.poll_largest(waiter),
		}
	}

	pub(super) fn is_skipped(&self, range: std::ops::Range<u64>) -> bool {
		match self {
			Self::Headers(reader, ..) => reader.is_skipped(range),
			Self::Payload(reader) => reader.is_skipped(range),
		}
	}

	pub(super) fn poll_next_skip(&mut self, waiter: &kio::Waiter) -> Poll<Option<std::ops::Range<u64>>> {
		match self {
			Self::Headers(reader, ..) => reader.poll_next_skip(waiter),
			Self::Payload(reader) => reader.poll_next_skip(waiter),
		}
	}

	pub(super) fn poll_next_item(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<Item>>> {
		match self {
			Self::Headers(reader, _) => reader.poll_next_item(waiter).map_ok(|item| {
				item.map(|item| match item {
					moq_net::meta::Item::Group(group) => Item::Group(Group::Headers(group)),
					moq_net::meta::Item::Gap { range, .. } => Item::Gap {
						range: range.clone(),
						skipped: reader.is_skipped(range.clone()),
					},
					_ => unreachable!("meta ordered items are groups or gaps"),
				})
			}),
			Self::Payload(reader) => reader.poll_next_item(waiter).map_ok(|item| {
				item.map(|item| match item {
					moq_net::track::Item::Group(group) => Item::Group(Group::Payload(group)),
					moq_net::track::Item::Gap { range, .. } => Item::Gap {
						range: range.clone(),
						skipped: reader.is_skipped(range.clone()),
					},
					_ => unreachable!("track ordered items are groups or gaps"),
				})
			}),
		}
	}
}

#[derive(Clone)]
pub(super) enum Group {
	Headers(meta::Group),
	Payload(group::Consumer),
}

impl Group {
	pub(super) fn start(&self) -> u64 {
		match self {
			Self::Headers(group) => group.start,
			Self::Payload(group) => group.start,
		}
	}

	pub(super) fn poll_end(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<u64>>> {
		Poll::Ready(Ok(match self {
			Self::Headers(group) => {
				ready!(group.poll_finished(waiter))?;
				group.end()
			}
			Self::Payload(group) => {
				ready!(group.poll_finished(waiter))?;
				group.end()
			}
		}))
	}

	/// The group's next frame holding a sample, adding what it decodes to `reach`.
	pub(super) fn poll_reach(
		&mut self,
		waiter: &kio::Waiter,
		container: &moq_mux::catalog::hang::Wire,
		fragment: bool,
		reach: &mut Reach,
	) -> Poll<moq_net::Result<Option<Frames>>> {
		match self {
			Self::Headers(group) => group.poll_next_header(waiter).map_ok(|header| {
				header.map(|header| Frames {
					newest: header.timestamp,
					times: header.timestamp.as_nanos().into_iter().collect(),
				})
			}),
			Self::Payload(group) => loop {
				let Some(frame) = ready!(group.poll_read_frame(waiter))? else {
					return Poll::Ready(Ok(None));
				};
				let wire = frame.timestamp;
				if let Ok(decoded) = container.decode(frame) {
					let times = times(wire, fragment, &decoded).collect();
					reach.add(decoded);
					if let Some(newest) = reach.newest() {
						return Poll::Ready(Ok(Some(Frames { newest, times })));
					}
				}
			},
		}
	}
}

/// What one more read of a group found.
pub(super) struct Frames {
	/// The most recent presentation time so far.
	pub(super) newest: Timestamp,
	/// When each new frame arrives, in nanoseconds and decode order (see [`times`]).
	pub(super) times: Vec<u128>,
}

/// A group whose first frame arrived, until its timing says what it holds.
///
/// One frame time and no stated end past it is nothing to play: the publisher marks a pause that
/// way, so the content before it stops there. No size or payload is read to tell. A publisher
/// sending one timed frame a group states its ends to be listed.
pub(super) struct Candidate {
	group: meta::Group,
	first: Timestamp,
	place: Timestamp,
}

impl Candidate {
	/// `group`, its first frame at `first`, or `None` when nothing places it.
	pub(super) fn new(group: meta::Group, first: Timestamp) -> Option<Self> {
		let place = Timestamp::new(group.start, first.scale()?).ok()?;
		Some(Self { group, first, place })
	}

	/// Where the grid places it, and its first frame's time.
	pub(super) fn at(&self) -> (Timestamp, Timestamp) {
		(self.place, self.first)
	}

	pub(super) fn group(&self) -> &meta::Group {
		&self.group
	}

	/// Ready once a later frame or the group's end says what it holds.
	pub(super) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<First>> {
		while let Some(next) = ready!(self.group.poll_next_header(waiter))? {
			if next.timestamp.value() > self.first.value() {
				return Poll::Ready(Ok(self.media(Some(next.timestamp))));
			}
		}
		Poll::Ready(Ok(match self.group.end() {
			Some(end) if end > self.first.value() => self.media(None),
			_ => First::Marker(self.first),
		}))
	}

	/// It holds media, its next frame time `next` if that said so.
	pub(super) fn media(&self, next: Option<Timestamp>) -> First {
		let times = [Some(self.first), next].into_iter().flatten();
		First::Media(Box::new(Opened {
			place: self.place,
			media: self.first,
			frames: Frames {
				newest: next.unwrap_or(self.first),
				times: times.filter_map(|at| at.as_nanos().ok()).collect(),
			},
			reach: Reach::default(),
			size: None,
			scale: self.first.scale(),
		}))
	}
}
