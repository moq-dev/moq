//! A text rendition: its cues served as WebVTT segments on the broadcast's grid.
//!
//! Segment `n` spans the grid's line `n` to line `n + 1` (see the `grid` module), so its number
//! names the same span as every media rendition's segment `n`, and a player lines them up. Every
//! cue showing during the span is written whole, so a cue crossing a line repeats in each segment
//! it overlaps, as HLS requires. Cue times stay on the broadcast clock and use a constant
//! `X-TIMESTAMP-MAP`, so players line them up with CMAF media without duplicating a crossing cue.
//!
//! A [`Watch`] reads the track's groups as they arrive, decoding their cues to learn when a span
//! is settled. A span is listed once every cue starting in it is final ([`Decoder::pending`]), and
//! then once a later frame of the track passes its end, or once a video or audio rendition lists a
//! segment the rendition's catalog `delay` and `jitter` past it: text is sparse (a transcript
//! group is one utterance, and silence has no group at all), so only the media's edge closes a
//! quiet span, as an empty segment. Listing starts at the oldest segment the media lists, no further
//! back than the feed's lookback, so a late watch never lists spans the media already dropped.
//! Nothing here ever holds back a video or audio rendition.
//!
//! A segment's row lists the groups it decodes, from the first one holding a cue that shows in it
//! (or one still showing when it starts), and how many frames of a group still open to read, so a
//! [`Read`] decodes the same frames on every request without waiting on a group the publisher is
//! still writing.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};
use std::task::{Poll, ready};

use bytes::Bytes;
use moq_mux::container::Container as _;
use moq_mux::container::text::{Cue, Decoder, Error as TextError};

use super::super::grid;
use super::Rendition;
use super::lineage::{Claim, poll_retired};
use super::media::Media;
use super::read::{GroupTrack, Span, is_unservable};
use crate::Result;
use crate::export::segments;

/// The cues `frame` makes final. A frame without a payload is an endpoint marker, as the sidecar
/// exports read it. One whose payload decodes to no cue is skipped, alike on every edge.
fn decode(decoder: &mut Decoder, frame: &moq_mux::container::Frame) -> Result<Vec<Cue>> {
	if frame.payload.is_empty() {
		return match decoder.end(frame.timestamp) {
			Ok(cue) => Ok(cue.into_iter().collect()),
			Err(err) if unmappable(&err) => Err(moq_mux::Error::from(err).into()),
			Err(err) => {
				tracing::debug!(%err, "skipping a text frame that failed to decode");
				Ok(Vec::new())
			}
		};
	}
	match decoder.decode(frame) {
		Ok(cues) => Ok(cues),
		Err(err) if unmappable(&err) => Err(moq_mux::Error::from(err).into()),
		Err(err) => {
			tracing::debug!(%err, "skipping a text frame that failed to decode");
			Ok(Vec::new())
		}
	}
}

/// A malformed payload can be ignored, but a timestamp outside HLS's representable range must
/// fail the rendition.
fn unmappable(error: &TextError) -> bool {
	matches!(error, TextError::Overflow)
		|| matches!(error, TextError::InvalidVtt(message) if message.contains("overflow"))
		|| matches!(error, TextError::InvalidTtml(message) if message.contains("overflow"))
}

/// A time in nanoseconds, or `None` for a key without a timescale, which places nothing.
fn nanos(timestamp: moq_net::Timestamp) -> Result<u128> {
	timestamp.as_nanos().map_err(moq_mux::Error::from).map_err(Into::into)
}

fn timestamp(nanos: u128) -> Result<moq_net::Timestamp> {
	let nanos = u64::try_from(nanos)
		.map_err(|_| moq_mux::Error::UnmappableTimestamp("text cue timestamp exceeds HLS Timestamp".into()))?;
	moq_net::Timestamp::from_nanos(nanos)
		.map_err(moq_mux::Error::from)
		.map_err(Into::into)
}

/// One group the watcher read: where its frames and the cues they start reach.
struct Indexed {
	start: u64,
	/// Its first frame's time.
	first: Option<u128>,
	/// The earliest and latest time its frames and cues reach.
	reach: Option<(u128, u128)>,
	/// The frames read so far.
	frames: usize,
	/// Read to its end.
	ended: bool,
}

impl Indexed {
	fn extend(&mut self, from: u128, to: u128) {
		self.reach = Some(match self.reach {
			Some((lo, hi)) => (lo.min(from), hi.max(to)),
			None => (from, to),
		});
	}

	/// Whether a cue it starts may show during `[a, b)`.
	fn shows(&self, a: u128, b: u128) -> bool {
		self.reach.is_some_and(|(lo, hi)| lo < b && hi > a)
	}
}

/// What a [`Watch`] knows of the track's cues, and which segment it lists next.
struct Index {
	/// The segment length in nanoseconds, at least one.
	length: u128,
	decoder: Decoder,
	/// A `utf8` cue shows until the next frame, which may be in a later group.
	utf8: bool,
	/// Every group still needed for a segment not yet listed, oldest first.
	groups: VecDeque<Indexed>,
	/// The group being read, the newest in `groups`.
	current: Option<moq_net::group::Consumer>,
	/// The group of the newest frame with a payload, which starts any `utf8` cue still showing.
	previous: Option<u64>,
	/// The newest frame's time.
	latest: Option<u128>,
	/// The scale of the newest frame, for converting a group's declared end.
	scale: Option<moq_net::Timescale>,
}

/// Playlist-local cursor over the shared decoded index.
struct Listing {
	/// The next segment to list, once the watcher knows where to start.
	next: Option<u64>,
	/// The first segment still covered by the shared index when this alias joins it.
	floor: Option<u64>,
	/// The next segment listed starts a new discontinuity.
	broken: bool,
	/// The last aggregate media edge observed, used to park until it changes.
	edge: Option<(u64, u64)>,
	/// The tag resolved from the bound sibling publisher identity.
	tag: Arc<str>,
}

impl Listing {
	fn new(rendition: &Rendition) -> Self {
		Self {
			next: None,
			floor: None,
			broken: false,
			edge: None,
			tag: rendition.tag.clone(),
		}
	}

	fn reset(&mut self, rendition: &Rendition) {
		self.next = None;
		self.floor = None;
		self.broken = true;
		self.edge = None;
		self.tag = rendition.tag.clone();
	}
}

impl Index {
	fn new(rendition: &Rendition) -> Result<Self> {
		let config = rendition.text_config().expect("a text rendition");
		Ok(Self {
			length: rendition.segment.as_nanos().max(1),
			decoder: Decoder::new(&config.format).map_err(moq_mux::Error::from)?,
			utf8: config.format == hang::catalog::TextFormat::Utf8,
			groups: VecDeque::new(),
			current: None,
			previous: None,
			latest: None,
			scale: None,
		})
	}

	fn reset(&mut self, rendition: &Rendition) -> Result<()> {
		let config = rendition.text_config().expect("a text rendition");
		self.decoder = Decoder::new(&config.format).map_err(moq_mux::Error::from)?;
		self.groups.clear();
		self.current = None;
		self.previous = None;
		self.latest = None;
		self.scale = None;
		Ok(())
	}

	/// Start reading `group`.
	fn open(&mut self, group: moq_net::group::Consumer) {
		self.groups.push_back(Indexed {
			start: group.start,
			first: None,
			reach: None,
			frames: 0,
			ended: false,
		});
		self.current = Some(group);
	}

	/// The group being read ended, or failed: a transcript segment it left unfinished never
	/// finalizes.
	fn close(&mut self, lost: bool) -> Result<()> {
		let end = self
			.current
			.as_ref()
			.and_then(|group| group.end())
			.and_then(|end| self.scale.and_then(|scale| moq_net::Timestamp::new(end, scale).ok()));
		self.decoder.group_end(end).map_err(moq_mux::Error::from)?;
		if end.is_some()
			&& let Some(cue) = self.decoder.cut()
		{
			let start = nanos(cue.start)?;
			let end = nanos(cue.end)?;
			let current = self.groups.back().map(|group| group.start).unwrap_or_default();
			let owner = if self.utf8 && Some(start) < self.latest {
				self.previous.unwrap_or(current)
			} else {
				current
			};
			if let Some(group) = self.groups.iter_mut().rfind(|group| group.start == owner) {
				group.extend(start, end);
			}
		}
		if lost && let Some(cue) = self.decoder.cut() {
			let start = nanos(cue.start)?;
			let end = nanos(cue.end)?;
			let current = self.groups.back().map(|group| group.start).unwrap_or_default();
			let owner = if self.utf8 && Some(start) < self.latest {
				self.previous.unwrap_or(current)
			} else {
				current
			};
			let index = self
				.groups
				.iter()
				.rposition(|group| group.start == owner)
				.unwrap_or_else(|| self.groups.len().saturating_sub(1));
			if let Some(group) = self.groups.get_mut(index) {
				group.extend(start, end);
			}
		}
		self.current = None;
		if let Some(group) = self.groups.back_mut() {
			group.ended = true;
		}
		Ok(())
	}

	/// Flush a cue whose group ended cleanly and whose declared boundary is now known.
	fn finish(&mut self) -> Result<()> {
		if let Some(cue) = self.decoder.cut() {
			let start = nanos(cue.start)?;
			let end = nanos(cue.end)?;
			let current = self.groups.back().map(|group| group.start).unwrap_or_default();
			let owner = if self.utf8 && Some(start) < self.latest {
				self.previous.unwrap_or(current)
			} else {
				current
			};
			if let Some(group) = self.groups.iter_mut().rfind(|group| group.start == owner) {
				group.extend(start, end);
			}
		}
		Ok(())
	}

	/// Decode a frame of the group being read, noting where its cues reach.
	fn frame(&mut self, container: &moq_mux::catalog::hang::Wire, frame: moq_net::frame::Frame) -> Result<()> {
		let Some(current) = self.groups.back_mut() else {
			return Ok(());
		};
		current.frames += 1;
		let current = current.start;
		let decoded = match container.decode(frame) {
			Ok(decoded) => decoded,
			Err(err) => {
				tracing::debug!(group = current, %err, "skipping a text frame its container cannot decode");
				return Ok(());
			}
		};
		for frame in decoded {
			self.scale = frame.timestamp.scale();
			let at = nanos(frame.timestamp)?;
			timestamp(at)?;
			self.latest = Some(self.latest.map_or(at, |latest| latest.max(at)));
			let group = self.groups.back_mut().expect("the group being read");
			group.first.get_or_insert(at);
			group.extend(at, at);
			for cue in decode(&mut self.decoder, &frame)? {
				let start = nanos(cue.start)?;
				let end = nanos(cue.end)?;
				timestamp(start)?;
				timestamp(end)?;
				// A `utf8` cue the frame ended started at an earlier frame, maybe in an earlier group.
				let owner = match self.utf8 && start < at {
					true => self.previous.unwrap_or(current),
					false => current,
				};
				let index = self.groups.iter().rposition(|group| group.start == owner);
				let index = index.unwrap_or(self.groups.len() - 1);
				self.groups[index].extend(start, end);
			}
			if !frame.payload.is_empty() {
				self.previous = Some(current);
			}
		}
		Ok(())
	}

	/// Line `segment`'s time.
	fn line(&self, segment: u64) -> u128 {
		u128::from(segment).saturating_mul(self.length)
	}

	/// The segment holding time `at`.
	fn segment(&self, at: u128) -> Result<u64> {
		let segment = u64::try_from(at / self.length)
			.map_err(|_| moq_mux::Error::UnmappableTimestamp("text cue timestamp exceeds HLS Timestamp".into()))?;
		segment
			.checked_add(1)
			.ok_or_else(|| moq_mux::Error::UnmappableTimestamp("text cue timestamp exceeds HLS Timestamp".into()))?;
		Ok(segment)
	}

	/// The row of `segment`: the groups from the first starting a cue that shows in it through the
	/// first starting past it, the frames of a group still open read so far, which a fetch reads
	/// no further.
	fn row(&self, listing: &Listing, rendition: &Rendition, segment: u64) -> Result<(segments::Row, Vec<usize>)> {
		let next = segment
			.checked_add(1)
			.ok_or_else(|| moq_mux::Error::UnmappableTimestamp("text cue timestamp exceeds HLS Timestamp".into()))?;
		let (a, b) = (self.line(segment), self.line(next));
		let first = self.groups.iter().position(|group| group.shows(a, b));
		let (groups, limits) = match first {
			Some(first) => {
				let last = (first..self.groups.len())
					.find(|&index| self.groups[index].first.is_some_and(|start| start >= b))
					.unwrap_or(self.groups.len() - 1);
				let limits = self.groups.range(first..=last).map(|group| group.frames).collect();
				let groups = grid::Groups::list(self.groups.range(first..=last).map(|group| group.start));
				(groups, limits)
			}
			None => (grid::Groups::default(), Vec::new()),
		};
		let pts = timestamp(a)?;
		let start = crate::export::span(pts);
		let end = crate::export::span(timestamp(b)?).max(start);
		Ok((
			segments::Row {
				index: segment,
				segment,
				tag: listing.tag.clone(),
				groups,
				duration: end - start,
				pts,
				media: pts,
				end,
				discontinuity: rendition.fanout.stamp(&rendition.key(), listing.broken),
				broken: listing.broken,
				parts: Vec::new(),
				original: None,
				stop: false,
				complete: true,
				content: None,
			},
			limits,
		))
	}

	/// List every segment now settled; `ended` once the track ended, every cue is final.
	fn list(
		&mut self,
		listing: &mut Listing,
		rendition: &Rendition,
		waiter: &kio::Waiter,
		ended: bool,
	) -> Result<Option<u64>> {
		// The media's live edge, read before the claim is held.
		if let Poll::Ready(edge) = rendition.fanout.poll_media_edge(waiter, listing.edge) {
			listing.edge = edge;
		}
		let listed = listing.edge;
		let edge = listed.map(|(_, newest)| newest);
		let mut claim = rendition.claim();
		if claim.retired {
			return Ok(None);
		}
		let earliest = self
			.groups
			.iter()
			.filter_map(|group| group.reach.map(|(lo, _)| lo))
			.min();
		let floor = listing.floor.unwrap_or_default();
		let next = match (listing.next, listed, earliest) {
			(Some(next), _, _) => next.max(floor),
			// Starting where the media's playlist does, as far back as the subscription reached,
			// so the subtitles cover the same window with every cue still showing there read.
			(None, Some((oldest, newest)), _) => {
				let reach = u64::try_from(super::media::FEED_MAX_DELAY.as_nanos() / self.length).unwrap_or(u64::MAX);
				oldest.max(newest.saturating_sub(reach)).max(floor)
			}
			(None, None, Some(earliest)) if ended => self.segment(earliest)?.max(floor),
			_ => return Ok(None),
		};
		let mut next = next.max(claim.start);
		let mut jumped = None;
		// Spans more than a window behind the edge would slide out of every playlist before the
		// next one is listed.
		if let Some(edge) = edge
			&& edge > next.saturating_add(segments::MAX_SEGMENTS as u64)
		{
			next = edge - segments::MAX_SEGMENTS as u64;
			listing.broken = true;
			jumped = Some(next);
		}
		let hold = u64::try_from(rendition.text_lag().as_nanos().div_ceil(self.length)).unwrap_or(u64::MAX);
		let mut content = self
			.groups
			.iter()
			.filter_map(|group| group.reach.map(|(_, hi)| hi))
			.chain(self.latest)
			.max();
		if ended {
			let media = edge.map(|edge| self.line(edge.saturating_add(1)));
			let limit = self.latest.or(media).map(|latest| latest.max(media.unwrap_or(latest)));
			if let Some(limit) = limit {
				content = content.map(|content| content.min(limit));
			}
		}
		// Where the loop below could list up to: rows further than a window behind it would slide
		// out as soon as they were pushed, so they are skipped rather than built. Text far ahead of
		// a stalled media edge, or a last cue reaching far ahead, would otherwise cost a row per
		// segment of the gap.
		let horizon = match ended {
			true => content
				.map(|content| self.segment(content))
				.transpose()?
				.map(|content| content.saturating_add(1)),
			false => self
				.latest
				.map(|latest| self.segment(latest))
				.transpose()?
				.max(edge.map(|edge| edge.saturating_sub(hold).saturating_add(1))),
		};
		if let Some(horizon) = horizon
			&& horizon > next.saturating_add(segments::MAX_SEGMENTS as u64)
		{
			next = horizon - segments::MAX_SEGMENTS as u64;
			let line = self.line(next);
			let current = self.current.as_ref().map(|group| group.start);
			self.groups
				.retain(|group| Some(group.start) == current || group.reach.is_some_and(|(_, hi)| hi >= line));
			listing.broken = true;
			jumped = Some(next);
		}
		if let Some(start) = jumped
			&& !ended
		{
			listing.next = Some(start);
			return Ok(Some(start));
		}
		if let Some(start) = jumped {
			next = start;
		}
		loop {
			let b_segment = next.checked_add(1).ok_or_else(|| {
				moq_mux::Error::UnmappableTimestamp("text cue timestamp exceeds HLS Timestamp".into())
			})?;
			let b = self.line(b_segment);
			let listable = match ended {
				// Every cue is final: list through the last one's end.
				true => content.is_some_and(|content| self.line(next) < content),
				false => {
					let open = self
						.decoder
						.pending()
						.and_then(|open| nanos(open).ok())
						.is_some_and(|open| open < b);
					let passed = self.latest.is_some_and(|latest| latest >= b);
					let quiet = edge.is_some_and(|edge| edge >= next.saturating_add(hold));
					(!open) && (passed || quiet)
				}
			};
			if !listable {
				break;
			}
			let (row, limits) = self.row(listing, rendition, next)?;
			rendition.push_all(vec![row]);
			rendition.set_text_frame_limits(listing.tag.clone(), next, limits);
			listing.broken = false;
			next = next.checked_add(1).ok_or_else(|| {
				moq_mux::Error::UnmappableTimestamp("text cue timestamp exceeds HLS Timestamp".into())
			})?;
			claim.next = next;
			// Shared aliases prune the decoded groups at their slowest cursor.
		}
		listing.next = Some(next);
		Ok(jumped)
	}
}

/// One decoder and timing-only index shared by every rendition alias of a text track.
pub(crate) struct Shared {
	state: Mutex<SharedState>,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one shared watcher per text track, and the subscribing variant is short-lived"
)]
enum Step {
	Bind,
	Track,
	Subscribing {
		_track: moq_net::track::Consumer,
		subscribing: moq_net::track::Subscribing,
	},
	Reading,
}

enum PollResult {
	CaughtUp,
	Ended,
}

struct SharedState {
	index: Index,
	held: Option<(Arc<Media>, Arc<moq_mux::Binding>)>,
	groups: Option<moq_net::track::Ordered>,
	reset: Option<u64>,
	step: Step,
	ended: bool,
	resolved_identity: Option<moq_net::Identity>,
	horizon: u64,
	horizon_start: Option<u64>,
	failed: Option<crate::Error>,
	aliases: std::collections::BTreeMap<u64, u64>,
	next_alias: u64,
	max_groups: usize,
	pruned: u64,
}

impl Shared {
	pub(crate) fn new(rendition: &Rendition) -> Self {
		Self {
			state: Mutex::new(SharedState {
				index: Index::new(rendition).expect("text decoder validated by rendition constructor"),
				held: None,
				groups: None,
				reset: None,
				step: Step::Bind,
				ended: false,
				resolved_identity: None,
				horizon: 0,
				horizon_start: None,
				failed: None,
				aliases: std::collections::BTreeMap::new(),
				next_alias: 0,
				max_groups: usize::try_from(rendition.max_groups()).unwrap_or(usize::MAX),
				pruned: 0,
			}),
		}
	}

	fn identity(&self) -> Option<moq_net::Identity> {
		self.state
			.lock()
			.expect("text index lock poisoned")
			.resolved_identity
			.clone()
	}

	fn horizon(&self) -> u64 {
		self.state.lock().expect("text index lock poisoned").horizon
	}

	fn horizon_start(&self) -> Option<u64> {
		self.state.lock().expect("text index lock poisoned").horizon_start
	}

	fn register(&self) -> u64 {
		let mut state = self.state.lock().expect("text index lock poisoned");
		let alias = state.next_alias;
		state.next_alias = state.next_alias.saturating_add(1);
		state.aliases.insert(alias, 0);
		alias
	}

	fn unregister(&self, alias: u64) {
		let mut state = self.state.lock().expect("text index lock poisoned");
		state.aliases.remove(&alias);
		Self::prune(&mut state);
	}

	fn list(
		&self,
		alias: u64,
		listing: &mut Listing,
		rendition: &Rendition,
		waiter: &kio::Waiter,
		ended: bool,
	) -> Result<bool> {
		let mut state = self.state.lock().expect("text index lock poisoned");
		if listing.next.is_none() {
			listing.floor = Some(state.pruned);
		}
		let jumped = state.index.list(listing, rendition, waiter, ended)?;
		if let Some(next) = listing.next {
			state.aliases.insert(alias, next);
		}
		if let Some(start) = jumped
			&& !ended
		{
			state.horizon_start = Some(start);
			state.horizon = state.horizon.wrapping_add(1);
			rendition.reset_text_horizon();
			state.index.reset(rendition)?;
			state.groups = None;
			state.held = None;
			state.step = Step::Bind;
			state.ended = false;
			state.resolved_identity = None;
			state.failed = None;
			state.pruned = 0;
			state.aliases.values_mut().for_each(|next| *next = 0);
			return Ok(true);
		}
		Self::prune(&mut state);
		Ok(false)
	}

	fn prune(state: &mut SharedState) {
		let Some(next) = state.aliases.values().copied().min() else {
			return;
		};
		let line = state.index.line(next);
		let behind = |group: &Indexed| !group.reach.is_some_and(|(_, hi)| hi >= line);
		while state.index.groups.len() > 1 && state.index.groups.front().is_some_and(behind) {
			state.index.groups.pop_front();
			state.pruned = state.pruned.max(next);
		}
		while state.index.groups.len() > state.max_groups {
			state.index.groups.pop_front();
			state.pruned = state.pruned.max(next);
		}
	}

	fn poll(&self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<PollResult>> {
		let mut state = self.state.lock().expect("text index lock poisoned");
		let mut budget = kio::coop::Budget::new(64);
		loop {
			ready!(budget.poll_yield(waiter));
			if let Some(err) = state.failed.clone() {
				return Poll::Ready(Err(err));
			}
			let reset = rendition.fanout.text_epoch();
			if state.reset != Some(reset) {
				if state.reset.is_some() {
					state.index.reset(rendition)?;
					state.groups = None;
					state.held = None;
					state.step = Step::Bind;
					state.ended = false;
					state.resolved_identity = None;
					state.failed = None;
					state.horizon_start = None;
					state.pruned = 0;
					state.aliases.values_mut().for_each(|next| *next = 0);
				}
				state.reset = Some(reset);
			}
			if state.ended {
				return Poll::Ready(Ok(PollResult::Ended));
			}
			match &mut state.step {
				Step::Bind => {
					state.held = Some((rendition.media.clone(), rendition.authorize()?));
					state.step = Step::Track;
				}
				Step::Track => {
					let (media, binding) = state.held.as_ref().expect("bound above");
					let track = match media.poll_track_or_refusal(binding, waiter) {
						Poll::Pending => {
							if rendition.fanout.poll_finished(waiter).is_ready()
								&& matches!(
									binding.poll_status(waiter),
									Poll::Ready(moq_mux::binding::Status::Unannounced)
								) {
								state.ended = true;
								return Poll::Ready(Ok(PollResult::Ended));
							}
							return Poll::Pending;
						}
						Poll::Ready(result) => result?,
					};
					let Some((broadcast, track)) = track else {
						state.ended = true;
						return Poll::Ready(Ok(PollResult::Ended));
					};
					let info = ready!(track.info().into_inner().poll_ok(waiter))?;
					*rendition.max_age.lock().expect("max age lock poisoned") = info.max_age;
					state.resolved_identity = broadcast.info().identity.clone();
					let subscription =
						moq_net::track::Subscription::default().with_ranges([moq_net::track::Start::Live {
							min: Some(super::media::FEED_MAX_DELAY),
							max: Some(super::media::FEED_MAX_DELAY),
						}
						.into()]);
					let track = track.unmetered();
					let subscribing = track.subscribe(subscription).into_inner();
					state.step = Step::Subscribing {
						_track: track,
						subscribing,
					};
				}
				Step::Subscribing { subscribing, .. } => {
					let subscriber = ready!(subscribing.poll_ok(waiter))?;
					state.groups = Some(subscriber.ordered());
					state.step = Step::Reading;
				}
				Step::Reading => {
					match &mut state.index.current {
						Some(group) => match group.poll_read_frame(waiter) {
							Poll::Ready(Ok(Some(frame))) => {
								if let Err(err) = state.index.frame(&rendition.container, frame) {
									state.failed = Some(err.clone());
									return Poll::Ready(Err(err));
								}
								continue;
							}
							Poll::Ready(Ok(None)) => {
								if let Err(err) = state.index.close(false) {
									state.failed = Some(err.clone());
									return Poll::Ready(Err(err));
								}
								continue;
							}
							Poll::Ready(Err(_)) => {
								if let Err(err) = state.index.close(true) {
									state.failed = Some(err.clone());
									return Poll::Ready(Err(err));
								}
								continue;
							}
							Poll::Pending => {}
						},
						None => {
							let groups = state.groups.as_mut().expect("subscribed above");
							match groups.poll_next_group(waiter)? {
								Poll::Ready(Some(group)) => {
									state.index.open(group);
									continue;
								}
								Poll::Ready(None) => {
									if let Err(err) = state.index.finish() {
										state.failed = Some(err.clone());
										return Poll::Ready(Err(err));
									}
									state.ended = true;
									return Poll::Ready(Ok(PollResult::Ended));
								}
								Poll::Pending => {}
							}
						}
					}
					return Poll::Ready(Ok(PollResult::CaughtUp));
				}
			}
		}
	}
}

/// Follows a text rendition's track into its window until the track ends or fails. All aliases
/// of one bound track call the same [`Shared`] decoder, while each retains its own playlist cursor.
pub(super) struct Watch {
	rendition: Weak<Rendition>,
	claim: kio::Consumer<Claim>,
	track: String,
	shared: Option<Arc<Shared>>,
	alias: Option<u64>,
	listing: Option<Listing>,
	previous: Option<Arc<Rendition>>,
	started: bool,
	reset: Option<u64>,
	horizon: Option<u64>,
}

impl Watch {
	pub(super) fn new(rendition: &Arc<Rendition>) -> Self {
		Self {
			rendition: Arc::downgrade(rendition),
			claim: rendition.claim.consume(),
			track: rendition.track().to_string(),
			shared: None,
			alias: None,
			listing: None,
			previous: None,
			started: false,
			reset: None,
			horizon: None,
		}
	}

	fn poll_watch(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool>> {
		if poll_retired(&self.claim, waiter).is_ready() {
			return Poll::Ready(Ok(true));
		}
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(Ok(true));
		};
		let listing = self.listing.get_or_insert_with(|| Listing::new(&rendition));
		let shared = self
			.shared
			.get_or_insert_with(|| rendition.fanout.text_index(&rendition))
			.clone();
		let alias = *self.alias.get_or_insert_with(|| shared.register());
		let horizon = shared.horizon();
		if self.horizon != Some(horizon) {
			if self.horizon.is_some() {
				listing.reset(&rendition);
				listing.next = shared.horizon_start();
				self.previous = None;
				self.started = false;
			}
			self.horizon = Some(horizon);
		}
		let reset = rendition.live.resets();
		if self.reset != Some(reset) {
			if self.reset.is_some() {
				listing.reset(&rendition);
				self.previous = None;
				self.started = false;
			}
			self.reset = Some(reset);
		}
		if !self.started {
			if self.previous.is_none() {
				self.previous = rendition.lineage().pop();
				listing.broken |= self.previous.is_some();
			}
			if let Some(previous) = &self.previous {
				ready!(previous.live.poll_closed(waiter));
				let next = previous.claim().next;
				let mut claim = rendition.claim();
				claim.start = claim.start.max(next);
				claim.next = claim.next.max(next);
			}
			self.started = true;
		}
		loop {
			match shared.poll(&rendition, waiter) {
				Poll::Pending => return Poll::Pending,
				Poll::Ready(Ok(PollResult::CaughtUp)) => {
					if let Some(identity) = shared.identity() {
						listing.tag = rendition.segment_tag(Some(&identity));
					}
					if shared.list(alias, listing, &rendition, waiter, false)? {
						self.horizon = Some(shared.horizon());
						continue;
					}
					return Poll::Pending;
				}
				Poll::Ready(Ok(PollResult::Ended)) => {
					if let Some(identity) = shared.identity() {
						listing.tag = rendition.segment_tag(Some(&identity));
					}
					shared.list(alias, listing, &rendition, &kio::Waiter::noop(), true)?;
					return Poll::Ready(Ok(true));
				}
				Poll::Ready(Err(err)) => return Poll::Ready(Err(err)),
			}
		}
	}
}

impl kio::Task for Watch {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let result = ready!(self.poll_watch(waiter));
		self.finish(result)
	}
}

impl Watch {
	/// Record how the watch ended in the rendition's window.
	fn finish(&mut self, result: Result<bool>) -> Poll<()> {
		if let (Some(shared), Some(alias)) = (self.shared.as_ref(), self.alias.take()) {
			shared.unregister(alias);
		}
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(());
		};
		match result {
			Ok(_) => rendition.end(),
			Err(_) if !rendition.media.admits(&rendition.live) => {}
			Err(err) => {
				tracing::error!(track = %self.track, %err, "text track failed; failing the rendition's playlist");
				rendition.fail(crate::Error::MediaFailed {
					track: self.track.clone(),
					source: Box::new(err),
				});
			}
		}
		rendition.close();
		Poll::Ready(())
	}
}

impl Drop for Watch {
	fn drop(&mut self) {
		if let (Some(shared), Some(alias)) = (self.shared.as_ref(), self.alias.take()) {
			shared.unregister(alias);
		}
	}
}

/// Decodes a text row's groups into its WebVTT segment; see the module docs.
#[derive(Default)]
pub(crate) struct Read(Reading);

#[derive(Default)]
#[expect(
	clippy::large_enum_variant,
	reason = "one per segment request, and the reading variant is the working state"
)]
enum Reading {
	#[default]
	Start,
	Track {
		binding: Arc<moq_mux::Binding>,
	},
	Groups {
		_binding: Arc<moq_mux::Binding>,
		source: GroupTrack,
		/// One subscription to the row's span, its groups delivered oldest first.
		span: Span,
		starts: std::iter::Peekable<std::vec::IntoIter<(u64, usize)>>,
		/// The group being read, and how many of its frames were.
		group: Option<(moq_net::group::Consumer, usize, usize)>,
		decoder: Decoder,
		cues: Vec<Cue>,
	},
}

impl Read {
	/// The row's WebVTT segment, or `None` when a group it decodes is gone.
	pub(crate) fn poll(
		&mut self,
		rendition: &Rendition,
		row: &segments::Row,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<Bytes>>> {
		let a = crate::export::nanos(row.pts);
		let b = a + row.duration.as_nanos();
		loop {
			match &mut self.0 {
				Reading::Start => {
					let binding = rendition.authorize()?;
					let (Some(_), Some(_)) = (row.groups.first(), row.groups.last()) else {
						// No cue shows during the span: a segment of the header alone.
						return Poll::Ready(body(Vec::new(), a, b).map(Some));
					};
					if row.groups.len() as u64 > rendition.max_groups() {
						return Poll::Ready(Ok(None));
					}
					self.0 = Reading::Track { binding };
				}
				Reading::Track { binding } => {
					let Some(source) = ready!(rendition.media.poll_group_track(binding, waiter, false))? else {
						return Poll::Ready(Ok(None));
					};
					let (Some(first), Some(last)) = (row.groups.first(), row.groups.last()) else {
						unreachable!("checked above");
					};
					let config = rendition.text_config().expect("a text rendition");
					let decoder = Decoder::new(&config.format).map_err(moq_mux::Error::from)?;
					self.0 = Reading::Groups {
						_binding: binding.clone(),
						span: source.span(first, last),
						source,
						starts: (0..row.groups.len())
							.filter_map(|index| row.groups.get(index))
							.zip(
								rendition
									.text_frame_limits(&row.tag, row.segment)
									.unwrap_or_default()
									.into_iter()
									.chain(std::iter::repeat(usize::MAX)),
							)
							.collect::<Vec<_>>()
							.into_iter()
							.peekable(),
						group: None,
						decoder,
						cues: Vec::new(),
					};
				}
				Reading::Groups {
					source,
					span,
					starts,
					group,
					decoder,
					cues,
					..
				} => {
					let (current, read, limit) = match group {
						Some(group) => group,
						None => {
							let Some(&(sequence, limit)) = starts.peek() else {
								return Poll::Ready(body(std::mem::take(cues), a, b).map(Some));
							};
							match ready!(span.poll_group(waiter, sequence, &source.broadcast))? {
								Ok(next) => {
									starts.next();
									group.insert((next, 0, limit))
								}
								Err(miss) => {
									tracing::warn!(segment = row.segment, group = sequence, err = %miss, "abandoning a listed text segment: a group is unavailable");
									return Poll::Ready(Ok(None));
								}
							}
						}
					};
					// The last group may still be open: read only the frames its row was listed with.
					let last = starts.peek().is_none();
					let frame = match ready!(current.poll_read_frame(waiter)) {
						Ok(Some(frame)) => frame,
						Ok(None) => {
							let end = current.end().and_then(|end| {
								current
									.timescale()
									.and_then(|scale| moq_net::Timestamp::new(end, scale).ok())
							});
							decoder.group_end(end).map_err(moq_mux::Error::from)?;
							if end.is_some()
								&& let Some(cue) = decoder.cut()
							{
								cues.push(cue);
							}
							*group = None;
							continue;
						}
						Err(err) if is_unservable(&err, &source.broadcast) => {
							tracing::warn!(segment = row.segment, %err, "abandoning a listed text segment: a group is unavailable");
							return Poll::Ready(Ok(None));
						}
						Err(err) => return Poll::Ready(Err(err.into())),
					};
					*read += 1;
					let decoded = match rendition.container.decode(frame) {
						Ok(decoded) => decoded,
						Err(err) => {
							tracing::debug!(segment = row.segment, %err, "skipping a text frame its container cannot decode");
							continue;
						}
					};
					let mut past = false;
					for frame in decoded {
						past |= nanos(frame.timestamp)? >= b;
						cues.extend(decode(decoder, &frame)?);
					}
					// Frames arrive in time order: nothing later starts a cue in the span.
					if past || (last && starts.peek().is_none() && *read >= *limit) {
						if last && starts.peek().is_none() && *read >= *limit {
							let end = current.end().and_then(|end| {
								current
									.timescale()
									.and_then(|scale| moq_net::Timestamp::new(end, scale).ok())
							});
							decoder.group_end(end).map_err(moq_mux::Error::from)?;
							if end.is_some()
								&& let Some(cue) = decoder.cut()
							{
								cues.push(cue);
							}
						}
						return Poll::Ready(body(std::mem::take(cues), a, b).map(Some));
					}
				}
			}
		}
	}
}

/// The WebVTT segment holding every cue of `cues` that shows during `[a, b)` nanoseconds, in
/// start order. Cue times stay on the broadcast clock and a constant map anchors that clock to
/// the media timeline, so a cue crossing a segment boundary is not duplicated by players.
/// Invalid cue timestamps fail the rendition instead of being silently dropped.
fn body(cues: Vec<Cue>, a: u128, b: u128) -> Result<Bytes> {
	// Compared at one scale, since timestamps of different scales tie by scale.
	let micros = |nanos: u128| -> Result<moq_net::Timestamp> {
		moq_net::Timestamp::from_micros(
			u64::try_from(nanos / 1000)
				.map_err(|_| moq_mux::Error::UnmappableTimestamp("text cue timestamp exceeds HLS Timestamp".into()))?,
		)
		.map_err(moq_mux::Error::from)
		.map_err(Into::into)
	};
	let span = micros(a)?..micros(b)?;
	let mut cues: Vec<Cue> = cues
		.into_iter()
		.filter_map(|cue| -> Option<Result<Cue>> {
			let start = match cue.start.as_nanos().map_err(moq_mux::Error::from) {
				Ok(start) => start,
				Err(err) => return Some(Err(err.into())),
			};
			let end = match cue.end.as_nanos().map_err(moq_mux::Error::from) {
				Ok(end) => end,
				Err(err) => return Some(Err(err.into())),
			};
			if end <= a || start >= b {
				return None;
			}
			Some(Ok(cue))
		})
		.collect::<Result<Vec<_>>>()?;
	cues.sort_by_key(|cue| cue.start.as_micros().unwrap_or_default());
	let segment = moq_mux::container::vtt::segment(&cues, span).map_err(moq_mux::Error::from)?;
	let body = segment
		.strip_prefix("WEBVTT\n\n")
		.expect("the VTT segment writer always emits its header");
	Ok(format!("WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00:00.000,MPEGTS:0\n\n{body}").into())
}
