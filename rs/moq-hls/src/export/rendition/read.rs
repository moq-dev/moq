//! Reading groups: how far their frames reach, and the spans segment fetches download.

use std::task::{Poll, ready};

use moq_mux::container::fmp4::Muxer;

use super::fetch::Size;
use super::index;
use crate::Result;

/// What a group's frames reach: the timestamps of its samples, where one ends explicitly, and a
/// discontinuity marker, read as they are decoded.
#[derive(Default)]
pub(super) struct Reach {
	/// The newest samples' pts, in nanoseconds, at most twice [`Reach::KEEP`].
	pub(super) stamps: Vec<u128>,
	/// The shortest spacing between the samples folded out of `stamps`.
	step: Option<u128>,
	/// The latest end a sample states with its own duration, in nanoseconds.
	ends: Option<u128>,
	/// A frame with no payload: where the publisher says the content stops.
	marker: Option<moq_net::Timestamp>,
}

impl Reach {
	/// The newest distinct stamps kept when folding, well past any reordering a codec does, so a
	/// group read as its frames arrive costs bounded memory however long it runs.
	pub(super) const KEEP: usize = 64;

	/// Count every sample `frames` decodes to.
	pub(super) fn add(&mut self, frames: Vec<moq_mux::container::Frame>) {
		for frame in frames {
			// A sample with no time can't reach anywhere on the grid.
			let Ok(pts) = frame.timestamp.as_nanos() else {
				continue;
			};
			if frame.payload.is_empty() {
				self.marker = Some(frame.timestamp);
				continue;
			}
			self.stamps.push(pts);
			if let Some(Ok(duration)) = frame.duration.map(moq_net::Timestamp::as_nanos) {
				self.ends = self.ends.max(Some(pts + duration));
			}
		}
		if self.stamps.len() > 2 * Self::KEEP {
			self.fold();
		}
	}

	/// Fold all but the newest [`Reach::KEEP`] distinct stamps into the shortest spacing.
	fn fold(&mut self) {
		self.stamps.sort_unstable();
		self.stamps.dedup();
		let older = self.stamps.len().saturating_sub(Self::KEEP);
		let step = self.stamps[..(older + 1).min(self.stamps.len())]
			.windows(2)
			.map(|pair| pair[1] - pair[0])
			.min();
		self.step = self.step.into_iter().chain(step).min();
		self.stamps.drain(..older);
	}

	/// The newest sample's pts, which places a pending group once it passes the next line.
	pub(super) fn newest(&self) -> Option<moq_net::Timestamp> {
		self.stamps.iter().max().copied().map(super::super::timestamp)
	}

	/// Where the last sample starts, which places the group on the grid, and where the content
	/// ends, which times its segment.
	///
	/// A duration marker is both. Otherwise the end is the latest a sample states, else its newest
	/// sample plus the shortest spacing between them, else `spacing`, the gap from the group
	/// before, capped at `interval` so a lone frame after a long group never claims its length.
	pub(super) fn finish(
		mut self,
		spacing: Option<std::time::Duration>,
		interval: std::time::Duration,
	) -> (Option<moq_net::Timestamp>, Option<moq_net::Timestamp>) {
		if self.marker.is_some() {
			return (self.marker, self.marker);
		}
		self.stamps.sort_unstable();
		self.stamps.dedup();
		let Some(&newest) = self.stamps.last() else {
			return (None, None);
		};
		let step = self
			.stamps
			.windows(2)
			.map(|pair| pair[1] - pair[0])
			.chain(self.step)
			.min()
			.or_else(|| spacing.map(|spacing| spacing.min(interval).as_nanos()));
		let end = self
			.ends
			.filter(|end| *end > newest)
			.or_else(|| step.map(|step| newest + step));
		(Some(super::super::timestamp(newest)), end.map(super::super::timestamp))
	}
}

/// What a group's first frame holds.
pub(super) enum First {
	Media(Box<Opened>),
	/// A discontinuity marker, a frame with no payload: the content stops at its timestamp.
	Marker(moq_net::Timestamp),
}

/// A group opening on media.
pub(super) struct Opened {
	/// Where it goes on the grid: its start, or else its first sample's pts.
	pub(super) place: moq_net::Timestamp,
	/// Its first sample's pts.
	pub(super) media: moq_net::Timestamp,
	/// The frames read to tell it from a marker.
	pub(super) frames: index::Frames,
	/// What the samples decoded so far reach.
	pub(super) reach: Reach,
	/// The picture size its keyframe declares.
	pub(super) size: Option<(u32, u32)>,
	/// The timescale its start and end count in, which a scale-less session has none of.
	pub(super) scale: Option<moq_net::Timescale>,
}

/// When `frames`, decoded from one wire frame at `wire`, arrive for the part cutter (see
/// [`Muxer::poll_read_parts`](moq_mux::container::fmp4::Muxer::poll_read_parts)): the wire time, or
/// each sample's own in a `fragment` holding several and on a session carrying no times.
pub(super) fn times(
	wire: moq_net::Timestamp,
	fragment: bool,
	frames: &[moq_mux::container::Frame],
) -> impl Iterator<Item = u128> {
	let wire = (wire.scale().is_some() && !fragment).then_some(wire);
	(frames.iter())
		.filter(|frame| !frame.payload.is_empty())
		.filter_map(move |frame| wire.unwrap_or(frame.timestamp).as_nanos().ok())
}

/// The first frame of the group keyed `start`, or `None` when it can't be read. `probe` reads its
/// picture size; one it can't parse declares none, leaving the hand-over to arrival order.
pub(super) fn first_frame(
	container: &moq_mux::catalog::hang::Wire,
	fragment: bool,
	start: u64,
	frame: moq_net::frame::Frame,
	probe: Option<&mut Muxer>,
) -> Option<First> {
	use moq_mux::container::Container as _;
	let scale = frame.timestamp.scale();
	let stamp = frame.timestamp;
	let decoded = container.decode(frame).ok()?;
	let first = decoded.first()?;
	// A scale-less session carries the group key, not a time, so the container's own is used.
	let pts = if scale.is_some() { stamp } else { first.timestamp };
	// The grid places only times.
	pts.scale()?;
	if first.payload.is_empty() {
		return Some(First::Marker(pts));
	}
	// A timed track keys each group by its start, which may sit below its first frame.
	let place = match scale {
		Some(scale) => moq_net::Timestamp::new(start, scale).ok()?,
		None => pts,
	};
	let size = probe.and_then(|probe| probe.picture_size(first).ok().flatten());
	let times = times(stamp, fragment, &decoded).collect();
	let mut reach = Reach::default();
	reach.add(decoded);
	Some(First::Media(Box::new(Opened {
		place,
		media: pts,
		frames: index::Frames {
			newest: reach.newest().unwrap_or(pts),
			times,
		},
		reach,
		size,
		scale,
	})))
}

/// A bound track, with the addressing its group keys support.
#[derive(Clone)]
pub(super) struct GroupTrack {
	pub(super) broadcast: moq_net::broadcast::Consumer,
	pub(super) track: moq_net::track::Consumer,
	pub(super) timed: bool,
}

impl GroupTrack {
	/// Subscribe to [`Span::subscription`].
	pub(super) fn span(&self, first: u64, last: impl Into<Option<u64>>) -> Span {
		Span::Subscribing {
			pending: self
				.track
				.subscribe(Span::subscription(first, last.into()))
				.into_inner(),
		}
	}

	/// Look up the one group starting at `sequence`: by key on a timed track, else through a span
	/// of just that group.
	pub(super) fn lookup(&self, sequence: u64) -> GroupLookup {
		match self.timed {
			true => GroupLookup::Fetch(self.track.fetch_group(sequence, None).into_inner()),
			false => GroupLookup::Subscribe(Box::new(self.span(sequence, sequence))),
		}
	}
}

/// A lookup of one group, by [`GroupTrack::lookup`].
pub(super) enum GroupLookup {
	Fetch(moq_net::track::Fetching),
	// Prove Send at the existing box so playlist init reads stop here instead
	// of recursing through the ordered subscription.
	Subscribe(Box<dyn std::borrow::BorrowMut<Span> + Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>),
}

impl GroupLookup {
	/// The group starting at `sequence`, or the error saying it is unservable, as
	/// [`Span::poll_group`] does.
	pub(super) fn poll_group(
		&mut self,
		waiter: &kio::Waiter,
		sequence: u64,
		broadcast: &moq_net::broadcast::Consumer,
	) -> Poll<Result<std::result::Result<moq_net::group::Consumer, moq_net::Error>>> {
		match self {
			Self::Fetch(fetching) => Poll::Ready(match ready!(kio::Task::poll(fetching, waiter)) {
				Ok(group) => Ok(Ok(group)),
				Err(err) if is_unservable(&err, broadcast) => Ok(Err(err)),
				Err(err) => Err(err.into()),
			}),
			Self::Subscribe(span) => span.as_mut().borrow_mut().poll_group(waiter, sequence, broadcast),
		}
	}
}

/// A subscription to a segment's span of groups, read oldest first.
#[expect(
	clippy::large_enum_variant,
	reason = "one per segment request, and the reading variant is the working state"
)]
pub(super) enum Span {
	Subscribing {
		pending: moq_net::track::Subscribing,
	},
	Reading {
		ordered: moq_net::track::Ordered,
		// One budget covers both skipped items and consecutive groups read by Fetch.
		budget: kio::coop::Budget,
	},
}

impl Span {
	pub(super) fn poll_item(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<moq_net::track::Item>>> {
		if let Self::Subscribing { pending } = self {
			match ready!(pending.poll_ok(waiter)) {
				Ok(subscriber) => {
					*self = Self::Reading {
						ordered: subscriber.ordered(),
						budget: kio::coop::Budget::new(32),
					};
				}
				Err(err) => return Poll::Ready(Err(err)),
			}
		}
		let Self::Reading { ordered, budget } = self else {
			unreachable!("subscribed above");
		};
		ready!(budget.poll_yield(waiter));
		ordered.poll_next_item(waiter)
	}

	/// The groups from the one starting at `first` through the one starting at `last`, or every
	/// later one when `None`.
	///
	/// A scale-less track reads `Start::Time` as a bare group key, so one range serves both kinds;
	/// it also filters what a legacy upstream replays through the shared feed. No live budget: it
	/// would expire a group while the indexer waits out a gap after it.
	fn subscription(first: u64, last: Option<u64>) -> moq_net::track::Subscription {
		let range = moq_net::track::Range::from(moq_net::track::Start::Time(first))
			.with_end(last)
			.with_order(moq_net::track::Order::Ascending);
		moq_net::track::Subscription::default().with_ranges([range])
	}

	/// End an endless span from `first` at the group starting at `last`.
	pub(super) fn end_at(&mut self, first: u64, last: u64) {
		let subscription = Self::subscription(first, Some(last));
		// An ended track asks for nothing more, so there is nothing to end.
		let _ = match self {
			Self::Subscribing { pending } => pending.update(subscription),
			Self::Reading { ordered, .. } => ordered.update(subscription),
		};
	}

	pub(super) fn is_skipped(&self, range: std::ops::Range<u64>) -> bool {
		match self {
			Self::Subscribing { .. } => false,
			Self::Reading { ordered, .. } => ordered.is_skipped(range),
		}
	}

	/// The group starting at `sequence`, passing any older one the span starts at, or the error
	/// saying it is unservable, as [`GroupRead::poll`] does.
	pub(super) fn poll_group(
		&mut self,
		waiter: &kio::Waiter,
		sequence: u64,
		broadcast: &moq_net::broadcast::Consumer,
	) -> Poll<Result<std::result::Result<moq_net::group::Consumer, moq_net::Error>>> {
		let unservable = |err: moq_net::Error| match is_unservable(&err, broadcast) {
			true => Ok(Err(err)),
			false => Err(err.into()),
		};
		loop {
			let item = match ready!(self.poll_item(waiter)) {
				Ok(item) => item,
				Err(err) => return Poll::Ready(unservable(err)),
			};
			return Poll::Ready(match item {
				// The group containing the span's start, when the one starting there is gone.
				Some(moq_net::track::Item::Group(group)) if group.start < sequence => continue,
				Some(moq_net::track::Item::Group(group)) if group.start == sequence => Ok(Ok(group)),
				Some(moq_net::track::Item::Gap { range, .. }) if range.end <= sequence => continue,
				// The publisher dropped it, which is final: unavailable media is a missing row,
				// while a drop that denies the group stays a denial.
				Some(moq_net::track::Item::Gap { range, error, .. }) if range.contains(&sequence) => match error {
					moq_net::Error::Stream(moq_net::StreamError::Unauthorized) => Err(error.into()),
					error => Ok(Err(error)),
				},
				// Past it, or the span ended without it: it is gone.
				_ => Ok(Err(moq_net::Error::Stream(moq_net::StreamError::NotFound))),
			});
		}
	}
}

/// Reads one group's frames through a muxer.
pub(super) struct GroupRead {
	pub(super) sequence: u64,
	/// Looks the group up again once a transient failure cuts its read short; taken by that one
	/// retry.
	retry: Option<GroupTrack>,
	/// What a sizing read counted of the copy being read, added to the row's once it is whole.
	counted: Size,
	/// The wire frames the copy found next skips: those a failed copy read into parts already.
	resume: u64,
	pub(super) state: GroupReading,
}

pub(super) enum GroupReading {
	Looking(GroupLookup),
	Reading {
		/// The lookup that found the group, keeping its subscription active while the group may
		/// still be open.
		_lookup: Option<Box<GroupLookup>>,
		group: moq_net::group::Consumer,
		frames: Vec<moq_mux::container::Frame>,
	},
}

impl GroupRead {
	/// Look up the group starting at `sequence` in `track`, then read it.
	pub(super) fn lookup(track: &GroupTrack, sequence: u64) -> Self {
		Self {
			sequence,
			retry: Some(track.clone()),
			counted: Size::default(),
			resume: 0,
			state: GroupReading::Looking(track.lookup(sequence)),
		}
	}

	/// Read `group`, already delivered from `track`.
	pub(super) fn read(track: &GroupTrack, group: moq_net::group::Consumer) -> Self {
		Self {
			sequence: group.start,
			retry: Some(track.clone()),
			counted: Size::default(),
			resume: 0,
			state: GroupReading::Reading {
				_lookup: None,
				group,
				frames: Vec::new(),
			},
		}
	}

	/// Look the group up afresh, once, after `err` cut its read short and asking again may
	/// succeed, reading the copy found from its wire frame `resume`. A peer's CANCELLED reset ends
	/// only that delivery, so the lookup answers whether the group is still servable: a whole copy,
	/// or a miss such as NotFound.
	fn refetch(&mut self, err: &moq_net::Error, resume: u64) -> bool {
		if err.retry() == moq_net::Retry::Never {
			return false;
		}
		let Some(track) = self.retry.take() else {
			return false;
		};
		self.counted = Size::default();
		self.resume = resume;
		self.state = GroupReading::Looking(track.lookup(self.sequence));
		true
	}

	/// Where the group ends, once read to its end, when its GROUP_END says.
	pub(super) fn declared(&self) -> Option<moq_net::Timestamp> {
		let GroupReading::Reading { group, .. } = &self.state else {
			return None;
		};
		let end = moq_net::Timestamp::new(group.end()?, group.timescale()?).ok()?;
		moq_net::Timestamp::from_micros(end.as_micros().ok()? as u64).ok()
	}

	/// Finish any lookup, so the group is in hand, or return the error saying it is unservable.
	fn poll_open(
		&mut self,
		waiter: &kio::Waiter,
		broadcast: &moq_net::broadcast::Consumer,
	) -> Poll<Result<std::result::Result<(), moq_net::Error>>> {
		let GroupReading::Looking(lookup) = &mut self.state else {
			return Poll::Ready(Ok(Ok(())));
		};
		let mut group = match ready!(lookup.poll_group(waiter, self.sequence, broadcast))? {
			Ok(group) => group,
			Err(miss) => return Poll::Ready(Ok(Err(miss))),
		};
		group.skip_to(self.resume);
		let reading = GroupReading::Reading {
			_lookup: None,
			group,
			frames: Vec::new(),
		};
		let GroupReading::Looking(lookup) = std::mem::replace(&mut self.state, reading) else {
			unreachable!("looking above");
		};
		if let GroupReading::Reading { _lookup, .. } = &mut self.state {
			*_lookup = Some(Box::new(lookup));
		}
		Poll::Ready(Ok(Ok(())))
	}

	/// Count the group's frames and their bytes into `size` once it is read whole, keeping none;
	/// an unservable group is an error as in [`poll`](Self::poll).
	pub(super) fn poll_size(
		&mut self,
		waiter: &kio::Waiter,
		broadcast: &moq_net::broadcast::Consumer,
		size: &mut Size,
	) -> Poll<Result<std::result::Result<(), moq_net::Error>>> {
		loop {
			if let Err(miss) = ready!(self.poll_open(waiter, broadcast))? {
				return Poll::Ready(Ok(Err(miss)));
			}
			let GroupReading::Reading { group, .. } = &mut self.state else {
				unreachable!("opened above");
			};
			let err = match ready!(group.poll_read_frame(waiter)) {
				Ok(Some(frame)) => {
					self.counted.frames += 1;
					self.counted.bytes += frame.payload.len();
					continue;
				}
				Ok(None) => {
					size.frames += self.counted.frames;
					size.bytes += self.counted.bytes;
					return Poll::Ready(Ok(Ok(())));
				}
				Err(err) => err,
			};
			if is_unservable(&err, broadcast) {
				return Poll::Ready(Ok(Err(err)));
			}
			if !self.refetch(&err, 0) {
				return Poll::Ready(Err(err.into()));
			}
		}
	}

	/// The group's frames, or the error saying it is no longer (or not yet) servable rather than a
	/// bare `None`: a caller abandoning a segment can only explain itself with it.
	///
	/// A mid-read cache eviction (the group aged out of the relay while we were reading it) is
	/// such a miss too. Without this the eviction would surface as a 500; it's really the same
	/// "group gone" 404 as a fetch-time miss. A transient failure mid-read looks the group up once
	/// more (see [`refetch`](Self::refetch)) rather than failing the read or skipping the group.
	pub(super) fn poll(
		&mut self,
		waiter: &kio::Waiter,
		muxer: &mut Muxer,
		broadcast: &moq_net::broadcast::Consumer,
	) -> Poll<Result<std::result::Result<Vec<moq_mux::container::Frame>, moq_net::Error>>> {
		loop {
			if let Err(miss) = ready!(self.poll_open(waiter, broadcast))? {
				return Poll::Ready(Ok(Err(miss)));
			}
			let GroupReading::Reading { group, frames, .. } = &mut self.state else {
				unreachable!("opened above");
			};
			let err = match ready!(muxer.poll_read(waiter, group, frames)) {
				Ok(frames) => return Poll::Ready(Ok(Ok(frames))),
				Err(err) => err,
			};
			// Read whole, so a copy looked up again is read from its start.
			if let Some(miss) = self.failed(err, broadcast, 0)? {
				return Poll::Ready(Ok(Err(miss)));
			}
		}
	}
}

impl GroupRead {
	/// How a read that failed with `err` goes on: the miss saying the group can't be served, else
	/// `None` once it was looked up again to read from wire frame `resume` (see
	/// [`refetch`](Self::refetch)), else the error.
	fn failed(
		&mut self,
		err: moq_mux::Error,
		broadcast: &moq_net::broadcast::Consumer,
		resume: u64,
	) -> Result<Option<moq_net::Error>> {
		if let Some(miss) = net_errors(&err).find(|err| is_unservable(err, broadcast)) {
			return Ok(Some(miss.clone()));
		}
		let cause = net_errors(&err).next().cloned();
		match cause.is_some_and(|cause| self.refetch(&cause, resume)) {
			true => Ok(None),
			false => Err(err.into()),
		}
	}

	/// The parts the group's next frames cut into `parts`, as [`Muxer::poll_read_parts`] reads
	/// them, or `None` once it was read to its end; an unservable group is an error as in
	/// [`poll`](Self::poll). A transient failure looks the group up once more, reading on past the
	/// wire frames `parts` holds already.
	pub(super) fn poll_parts(
		&mut self,
		waiter: &kio::Waiter,
		muxer: &mut Muxer,
		parts: &mut moq_mux::container::fmp4::Parts,
		broadcast: &moq_net::broadcast::Consumer,
	) -> Poll<Result<std::result::Result<Option<Vec<moq_mux::container::fmp4::Part>>, moq_net::Error>>> {
		loop {
			if let Err(miss) = ready!(self.poll_open(waiter, broadcast))? {
				return Poll::Ready(Ok(Err(miss)));
			}
			let GroupReading::Reading { group, .. } = &mut self.state else {
				unreachable!("opened above");
			};
			let err = match ready!(muxer.poll_read_parts(waiter, group, parts)) {
				Ok(cut) => return Poll::Ready(Ok(Ok(cut))),
				Err(err) => err,
			};
			let resume = group.index();
			if let Some(miss) = self.failed(err, broadcast, resume)? {
				return Poll::Ready(Ok(Err(miss)));
			}
		}
	}
}

/// True if a fetch failure means the segment can never be served: a 404, not a 500.
pub(super) fn is_unservable(err: &moq_net::Error, broadcast: &moq_net::broadcast::Consumer) -> bool {
	is_cache_miss(err) || is_gone_publisher(err, broadcast)
}

/// True if a moq-net error means the group left (or hasn't reached) the relay cache: a 404, not
/// a 500.
///
/// Matches the stream-scoped codes, whether this side found the miss or a moq-lite reset
/// decoded to it after [`StreamError::from_code`](moq_net::StreamError::from_code). IETF has
/// no stream-reset value for a miss (`ietf::error::to_stream_code` sends INTERNAL_ERROR),
/// so one arrives as `Error::Stream(StreamError::Internal)` and answers 500. Inspect the
/// variant, not a collapsed integer: session unauthorized and stream delivery-timeout are
/// also 2 in their own registries.
pub(super) fn is_cache_miss(err: &moq_net::Error) -> bool {
	matches!(
		err,
		moq_net::Error::Stream(
			moq_net::StreamError::NotFound
				| moq_net::StreamError::Skip
				| moq_net::StreamError::Old
				| moq_net::StreamError::Evicted
		)
	)
}

/// True if the bound publisher is gone, so a listed segment can never be served.
///
/// An application dropping its producer leaves the track unservable. A CANCELLED stream reads
/// the same whether this side or an upstream peer chose it, and a peer's ends only that
/// delivery, so it is not a loss: a publisher giving a group up drops it or answers NotFound.
/// A cancellation counts only once the bound broadcast closed.
pub(super) fn is_gone_publisher(err: &moq_net::Error, broadcast: &moq_net::broadcast::Consumer) -> bool {
	broadcast.is_closed() || matches!(err, moq_net::Error::Dropped)
}

/// [`is_cache_miss`] for a group read, which reaches us wrapped in whichever container the track
/// uses: plain transport for a raw read, `Hang` for the legacy container (what the JS and native
/// encoders publish), `Cmaf` for fMP4.
///
/// Walks the source chain rather than matching those wrappings, since missing one turns that
/// container's evictions back into server errors while the rest 404, and `moq_mux::Error` is
/// `#[non_exhaustive]`: a container added later would silently reintroduce the bug.
pub(super) fn net_errors(err: &moq_mux::Error) -> impl Iterator<Item = &moq_net::Error> {
	std::iter::successors(Some(err as &(dyn std::error::Error + 'static)), |err| err.source())
		.filter_map(|err| err.downcast_ref::<moq_net::Error>())
}
