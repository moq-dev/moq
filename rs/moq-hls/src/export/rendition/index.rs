//! The ordered feed the grid reads. Only payload reads decode the container.

use std::task::{Poll, ready};

use hang::catalog::Container;
use moq_mux::container::Container as _;
use moq_net::{Timestamp, frame, group, meta, track};

use super::Rendition;
use super::config::Config;
use super::read::{First, Reach};

/// A timed container whose transport timestamps track the newest sample so far.
#[derive(Clone, Copy)]
pub(super) enum Headers {
	Legacy,
	Raw,
	Loc,
}

impl Headers {
	/// The headers a live index follows, or `None` when it needs payloads.
	pub(super) fn for_rendition(rendition: &Rendition) -> Option<Self> {
		if rendition.resizes() {
			return None;
		}
		Self::for_container(match &rendition.config {
			Config::Video(config) => &config.container,
			Config::Audio(config) => &config.container,
		})
	}

	/// The headers `container` places groups by, or `None` when only payloads can.
	pub(super) fn for_container(container: &Container) -> Option<Self> {
		match container {
			Container::Legacy => Some(Self::Legacy),
			Container::Raw => Some(Self::Raw),
			Container::Loc => Some(Self::Loc),
			// A CMAF frame can hold an entire fragment.
			_ => None,
		}
	}

	/// Only frame zero can make a group a discontinuity. A trailing duration marker
	/// never needs a live probe: only the final group's timing uses it.
	fn candidate(self, header: frame::Info) -> bool {
		match self {
			Self::Raw => false,
			// Rescaling can move the timestamp across a QUIC varint width boundary.
			// The decoder also accepts non-minimal encodings.
			Self::Legacy => matches!(header.size, 1 | 2 | 4 | 8),
			// Unknown LOC properties can fill the entire frame at any size.
			Self::Loc => true,
		}
	}
}

pub(super) enum Opening {
	Headers(meta::Subscribing, track::Consumer, Headers),
	Payload(track::Subscribing),
}

impl Opening {
	/// Follow `track` under `subscription`, as `headers` when they place its groups.
	pub(super) fn new(
		broadcast: &moq_net::broadcast::Consumer,
		track: track::Consumer,
		headers: Option<Headers>,
		subscription: track::Subscription,
	) -> moq_net::Result<Self> {
		let track = track.unmetered();
		if let Some(format) = headers {
			match broadcast.meta(track.name()) {
				Ok(meta) => {
					return Ok(Self::Headers(
						meta.unmetered().subscribe(subscription).into_inner(),
						track,
						format,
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
			Self::Headers(sub, track, format) => {
				Reader::Headers(ready!(sub.poll_ok(waiter))?.ordered(), track.clone(), *format)
			}
			Self::Payload(sub) => Reader::Payload(ready!(sub.poll_ok(waiter))?.ordered()),
		}))
	}
}

pub(super) enum Reader {
	Headers(meta::Ordered, track::Consumer, Headers),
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
			Self::Headers(reader, _, format) => reader.poll_next_item(waiter).map_ok(|item| {
				item.map(|item| match item {
					moq_net::meta::Item::Group(group) => Item::Group(Group::Headers(group, *format)),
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
	Headers(meta::Group, Headers),
	Payload(group::Consumer),
}

impl Group {
	pub(super) fn start(&self) -> u64 {
		match self {
			Self::Headers(group, _) => group.start,
			Self::Payload(group) => group.start,
		}
	}

	pub(super) fn poll_end(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<u64>>> {
		Poll::Ready(Ok(match self {
			Self::Headers(group, _) => {
				ready!(group.poll_finished(waiter))?;
				group.end()
			}
			Self::Payload(group) => {
				ready!(group.poll_finished(waiter))?;
				group.end()
			}
		}))
	}

	/// The most recent presentation time after one more frame, while placing a live group.
	pub(super) fn poll_reach(
		&mut self,
		waiter: &kio::Waiter,
		container: &moq_mux::catalog::hang::Wire,
		reach: &mut Reach,
	) -> Poll<moq_net::Result<Option<Timestamp>>> {
		match self {
			Self::Headers(group, _) => group
				.poll_next_header(waiter)
				.map_ok(|header| header.map(|header| header.timestamp)),
			Self::Payload(group) => loop {
				let Some(frame) = ready!(group.poll_read_frame(waiter))? else {
					return Poll::Ready(Ok(None));
				};
				if let Ok(decoded) = container.decode(frame) {
					reach.add(decoded);
					if let Some(newest) = reach.newest() {
						return Poll::Ready(Ok(Some(newest)));
					}
				}
			},
		}
	}
}

pub(super) enum Start {
	Placed(Option<First>),
	/// The first header might be a marker. Wait only until a second frame or the end.
	Check(frame::Info),
}

impl Headers {
	pub(super) fn first(self, start: u64, header: frame::Info) -> Start {
		if header.size == 0 {
			// Only raw can hold an empty sample without a prefix. A bare data
			// discontinuity on a prefixed track decodes to no sample.
			Start::Placed(matches!(self, Self::Raw).then_some(First::Marker(header.timestamp)))
		} else if self.candidate(header) {
			Start::Check(header)
		} else {
			Start::Placed(First::header(start, header))
		}
	}
}

impl First {
	pub(super) fn header(start: u64, header: frame::Info) -> Option<Self> {
		let scale = header.timestamp.scale()?;
		let place = Timestamp::new(start, scale).ok()?;
		Some(Self::Media(
			place,
			header.timestamp,
			Reach::default(),
			None,
			Some(scale),
		))
	}
}

#[test]
fn marker_candidates_include_rescaled_legacy_and_extended_loc() {
	use moq_mux::container::loc;
	let mut legacy = bytes::BytesMut::new();
	hang::container::Frame {
		timestamp: moq_net::Timestamp::from_micros(64).unwrap(),
		payload: Default::default(),
	}
	.encode(&mut legacy)
	.unwrap();
	let mut loc = vec![24, 16, 0, 1, 20];
	loc.extend([0; 20]);
	assert!(loc::decode(loc.clone().into()).unwrap().payload.is_empty());
	for (format, size) in [(Headers::Legacy, legacy.len()), (Headers::Loc, loc.len())] {
		let header = moq_net::frame::Info {
			timestamp: moq_net::Timestamp::from_millis(0).unwrap(),
			size: size as u64,
		};
		assert!(matches!(format.first(0, header), Start::Check(_)));
	}
}
