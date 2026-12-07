//! A text rendition: its cues served as WebVTT segments on the broadcast's grid.
//!
//! Segment `n` spans the grid's line `n` to line `n + 1` (see the `grid` module), so its number
//! names the same span as every media rendition's segment `n`, and a player lines them up. Every
//! cue showing during the span is written whole, so a cue crossing a line repeats in each segment
//! it overlaps, as HLS requires. Cue times stay on the broadcast clock, the timeline each CMAF
//! segment's `tfdt` carries, so a segment needs no `X-TIMESTAMP-MAP`: without one, cue time 0 is
//! media time 0 (RFC 8216 3.5), which is already where the media's clock starts.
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
use std::sync::{Arc, Weak};
use std::task::{Poll, ready};

use bytes::Bytes;
use moq_mux::container::Container as _;
use moq_mux::container::text::{Cue, Decoder};

use super::{Claim, GroupTrack, Media, Rendition, Span, feed_range, is_unservable, poll_retired};
use crate::Result;
use crate::export::{grid, segments};

/// The cues `frame` makes final. A frame without a payload is an endpoint marker, as the sidecar
/// exports read it. One whose payload decodes to no cue is skipped, alike on every edge.
fn decode(decoder: &mut Decoder, frame: &moq_mux::container::Frame) -> Vec<Cue> {
	if frame.payload.is_empty() {
		return decoder.end(frame.timestamp).into_iter().collect();
	}
	decoder.decode(frame).unwrap_or_else(|err| {
		tracing::debug!(%err, "skipping a text frame that decodes to no cue");
		Vec::new()
	})
}

/// A time in nanoseconds, or `None` for a key without a timescale, which places nothing.
fn nanos(timestamp: moq_net::Timestamp) -> Option<u128> {
	timestamp.as_nanos().ok()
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
	/// The next segment to list, once the watcher knows where to start.
	next: Option<u64>,
	/// The next segment listed starts a new discontinuity.
	broken: bool,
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
			next: None,
			broken: false,
		})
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
	fn close(&mut self) {
		self.decoder.group_end();
		self.current = None;
		if let Some(group) = self.groups.back_mut() {
			group.ended = true;
		}
	}

	/// Decode a frame of the group being read, noting where its cues reach.
	fn frame(&mut self, container: &moq_mux::catalog::hang::Wire, frame: moq_net::frame::Frame) {
		let Some(current) = self.groups.back_mut() else {
			return;
		};
		current.frames += 1;
		let current = current.start;
		let Ok(decoded) = container.decode(frame) else {
			tracing::debug!(group = current, "skipping a text frame its container can't decode");
			return;
		};
		for frame in decoded {
			let Some(at) = nanos(frame.timestamp) else {
				continue;
			};
			self.latest = Some(self.latest.map_or(at, |latest| latest.max(at)));
			let group = self.groups.back_mut().expect("the group being read");
			group.first.get_or_insert(at);
			group.extend(at, at);
			for cue in decode(&mut self.decoder, &frame) {
				let (Some(start), Some(end)) = (nanos(cue.start), nanos(cue.end)) else {
					continue;
				};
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
	}

	/// Line `segment`'s time.
	fn line(&self, segment: u64) -> u128 {
		u128::from(segment).saturating_mul(self.length)
	}

	/// The segment holding time `at`.
	fn segment(&self, at: u128) -> u64 {
		u64::try_from(at / self.length).unwrap_or(u64::MAX)
	}

	/// The row of `segment`: the groups from the first starting a cue that shows in it through the
	/// first starting past it, the frames of a group still open read so far, which a fetch reads
	/// no further.
	fn row(&self, rendition: &Rendition, segment: u64) -> segments::Row {
		let (a, b) = (self.line(segment), self.line(segment + 1));
		let first = self.groups.iter().position(|group| group.shows(a, b));
		let (groups, frames) = match first {
			Some(first) => {
				let last = (first..self.groups.len())
					.find(|&index| self.groups[index].first.is_some_and(|start| start >= b))
					.unwrap_or(self.groups.len() - 1);
				let listed = &self.groups[last];
				let frames = (!listed.ended).then_some(listed.frames);
				let groups = self.groups.range(first..=last).map(|group| group.start).collect();
				(groups, frames)
			}
			None => (grid::Groups::default(), None),
		};
		let timestamp = |nanos: u128| {
			moq_net::Timestamp::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX)).unwrap_or(moq_net::Timestamp::ZERO)
		};
		let pts = timestamp(a);
		let start = crate::export::span(pts);
		let end = crate::export::span(timestamp(b)).max(start);
		segments::Row {
			index: segment,
			segment,
			tag: rendition.tag.clone(),
			groups,
			duration: end - start,
			pts,
			media: pts,
			end,
			discontinuity: rendition.fanout.stamp(&rendition.key(), self.broken, end),
			stop: false,
			complete: true,
			content: None,
			frames,
		}
	}

	/// List every segment now settled; `ended` once the track ended, every cue is final.
	fn list(&mut self, rendition: &Rendition, waiter: &kio::Waiter, ended: bool) {
		// The media's live edge, read before the claim is held.
		let listed = rendition.fanout.poll_media_edge(waiter);
		let edge = listed.map(|(_, newest)| newest);
		let mut claim = rendition.claim();
		if claim.retired {
			return;
		}
		let earliest = self
			.groups
			.iter()
			.filter_map(|group| group.reach.map(|(lo, _)| lo))
			.min();
		let next = match (self.next, listed, earliest) {
			(Some(next), _, _) => next,
			// Starting where the media's playlist does, as far back as the subscription reached,
			// so the subtitles cover the same window with every cue still showing there read.
			(None, Some((oldest, newest)), _) => {
				let reach = u64::try_from(super::FEED_MAX_DELAY.as_nanos() / self.length).unwrap_or(u64::MAX);
				oldest.max(newest.saturating_sub(reach))
			}
			(None, None, Some(earliest)) if ended => self.segment(earliest),
			_ => return self.bound(rendition),
		};
		let mut next = next.max(claim.start);
		// Spans more than a window behind the edge would slide out of every playlist before the
		// next one is listed.
		if let Some(edge) = edge
			&& edge > next.saturating_add(segments::MAX_SEGMENTS as u64)
		{
			next = edge - segments::MAX_SEGMENTS as u64;
			self.broken = true;
		}
		let hold = u64::try_from(rendition.lag().as_nanos().div_ceil(self.length)).unwrap_or(u64::MAX);
		let content = self
			.groups
			.iter()
			.filter_map(|group| group.reach.map(|(_, hi)| hi))
			.chain(self.latest)
			.max();
		// Where the loop below could list up to: rows further than a window behind it would slide
		// out as soon as they were pushed, so they are skipped rather than built. Text far ahead of
		// a stalled media edge, or a last cue reaching far ahead, would otherwise cost a row per
		// segment of the gap.
		let horizon = match ended {
			true => content.map(|content| self.segment(content).saturating_add(1)),
			false => self
				.latest
				.map(|latest| self.segment(latest))
				.max(edge.map(|edge| edge.saturating_sub(hold).saturating_add(1))),
		};
		if let Some(horizon) = horizon
			&& horizon > next.saturating_add(segments::MAX_SEGMENTS as u64)
		{
			next = horizon - segments::MAX_SEGMENTS as u64;
		}
		loop {
			let b = self.line(next + 1);
			let listable = match ended {
				// Every cue is final: list through the last one's end.
				true => content.is_some_and(|content| self.line(next) < content),
				false => {
					let open = self.decoder.pending().and_then(nanos).is_some_and(|open| open < b);
					let passed = self.latest.is_some_and(|latest| latest >= b);
					let quiet = edge.is_some_and(|edge| edge >= next.saturating_add(hold));
					!open && (passed || quiet)
				}
			};
			if !listable {
				break;
			}
			let row = self.row(rendition, next);
			rendition.push(row);
			self.broken = false;
			next += 1;
			claim.next = next;
			// What no later span can show is never read again; the group being read stays. A
			// group reaching just to the line stays too: a `utf8` cue held there gets its end from
			// a later frame.
			let a = self.line(next);
			let behind = |group: &Indexed| !group.reach.is_some_and(|(_, hi)| hi >= a);
			while self.groups.len() > 1 && self.groups.front().is_some_and(behind) {
				self.groups.pop_front();
			}
		}
		self.next = Some(next);
		self.bound(rendition);
	}

	/// A publisher that never lets a span settle, or text with no media to list against, can't
	/// grow the index past what one segment fetches.
	fn bound(&mut self, rendition: &Rendition) {
		let max = usize::try_from(rendition.max_groups()).unwrap_or(usize::MAX);
		while self.groups.len() > max {
			self.groups.pop_front();
		}
	}
}

/// Follows a text rendition's track into its window until the track ends or fails; see the
/// module docs.
pub(super) struct Watch {
	rendition: Weak<Rendition>,
	claim: kio::Consumer<Claim>,
	/// The track name, for the failure it reports.
	track: String,
	/// Built on the first poll.
	index: Option<Index>,
	/// The rendition's media and the binding it is read through, held while the watch runs.
	held: Option<(Arc<Media>, Arc<moq_mux::Binding>)>,
	groups: Option<moq_net::track::Ordered>,
	step: Step,
}

/// Where a [`Watch`] is.
#[allow(
	clippy::large_enum_variant,
	reason = "one per watched rendition, and the subscribing variant is short-lived"
)]
enum Step {
	Start,
	/// Waiting for the predecessor to list all it will.
	Previous(Arc<Rendition>),
	Bind,
	/// Waiting for the bound broadcast to serve the track.
	Track,
	Subscribing {
		_track: moq_net::track::Consumer,
		subscribing: moq_net::track::Subscribing,
	},
	/// Reading each group's frames as they arrive.
	Reading,
}

impl Watch {
	pub(super) fn new(rendition: &Arc<Rendition>) -> Self {
		Self {
			rendition: Arc::downgrade(rendition),
			claim: rendition.claim.consume(),
			track: rendition.track().to_string(),
			index: None,
			held: None,
			groups: None,
			step: Step::Start,
		}
	}

	fn poll_watch(&mut self, waiter: &kio::Waiter) -> Poll<Result<()>> {
		let index = self.index.as_mut().expect("built on the first poll");
		loop {
			if poll_retired(&self.claim, waiter).is_ready() {
				return Poll::Ready(Ok(()));
			}
			let Some(rendition) = self.rendition.upgrade() else {
				return Poll::Ready(Ok(()));
			};
			match &mut self.step {
				Step::Start => {
					// A replacement lists nothing until its predecessor listed all it will, then
					// starts where it stopped, behind a discontinuity.
					let previous = rendition.previous();
					index.broken = previous.is_some();
					self.step = match previous {
						Some(previous) => Step::Previous(previous),
						None => Step::Bind,
					};
				}
				Step::Previous(previous) => {
					ready!(previous.live.poll_closed(waiter));
					let next = previous.claim().next;
					let mut claim = rendition.claim();
					claim.start = claim.start.max(next);
					claim.next = claim.next.max(next);
					drop(claim);
					self.step = Step::Bind;
				}
				Step::Bind => {
					self.held = Some((rendition.media.clone(), rendition.authorize()?));
					self.step = Step::Track;
				}
				Step::Track => {
					let (media, binding) = self.held.as_ref().expect("bound above");
					let Some((_, track)) = ready!(media.poll_track_or_refusal(binding, waiter))? else {
						return Poll::Ready(Ok(()));
					};
					let subscription = moq_net::track::Subscription::default().with_ranges([feed_range()]);
					// The export's own bookkeeping, as the media index is: a metered source counts
					// only the segments clients fetch.
					let track = track.unmetered();
					let subscribing = track.subscribe(subscription).into_inner();
					self.step = Step::Subscribing {
						_track: track,
						subscribing,
					};
				}
				Step::Subscribing { subscribing, .. } => {
					let subscriber = ready!(subscribing.poll_ok(waiter))?;
					self.groups = Some(subscriber.ordered());
					self.step = Step::Reading;
				}
				Step::Reading => {
					// Everything that arrived is read before listing, so the media's edge never
					// closes a span over cues already waiting. The group being read is read to its
					// end before the next is taken, as the media index does, so a fetch of any
					// earlier group never waits on its publisher.
					match &mut index.current {
						Some(group) => match group.poll_read_frame(waiter) {
							Poll::Ready(Ok(Some(frame))) => {
								index.frame(&rendition.container, frame);
								continue;
							}
							Poll::Ready(Ok(None) | Err(_)) => {
								index.close();
								continue;
							}
							Poll::Pending => {}
						},
						None => {
							let groups = self.groups.as_mut().expect("subscribed above");
							match groups.poll_next_group(waiter)? {
								Poll::Ready(Some(group)) => {
									index.open(group);
									continue;
								}
								Poll::Ready(None) => {
									index.list(&rendition, &kio::Waiter::noop(), true);
									return Poll::Ready(Ok(()));
								}
								Poll::Pending => {}
							}
						}
					}
					index.list(&rendition, waiter, false);
					return Poll::Pending;
				}
			}
		}
	}
}

impl kio::Task for Watch {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.index.is_none() {
			match self.rendition.upgrade().map(|rendition| Index::new(&rendition)) {
				None => return Poll::Ready(()),
				Some(Ok(index)) => self.index = Some(index),
				Some(Err(err)) => return self.finish(Err(err)),
			}
		}
		let result = ready!(self.poll_watch(waiter));
		self.finish(result)
	}
}

impl Watch {
	/// Record how the watch ended in the rendition's window.
	fn finish(&self, result: Result<()>) -> Poll<()> {
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(());
		};
		match result {
			Ok(()) => rendition.end(),
			// A bound sibling that ended takes its track down with it, ending the rendition.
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

/// Decodes a text row's groups into its WebVTT segment; see the module docs.
#[derive(Default)]
pub(super) struct Read(Reading);

#[derive(Default)]
#[allow(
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
		starts: std::iter::Peekable<std::vec::IntoIter<u64>>,
		/// The group being read, and how many of its frames were.
		group: Option<(moq_net::group::Consumer, usize)>,
		decoder: Decoder,
		cues: Vec<Cue>,
	},
}

impl Read {
	/// The row's WebVTT segment, or `None` when a group it decodes is gone.
	pub(super) fn poll(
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
					let Some(source) = ready!(rendition.media.poll_group_track(binding, waiter))? else {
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
						starts: row.groups.starts().peekable(),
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
					let (current, read) = match group {
						Some(group) => group,
						None => {
							let Some(&sequence) = starts.peek() else {
								return Poll::Ready(body(std::mem::take(cues), a, b).map(Some));
							};
							match ready!(span.poll_group(waiter, sequence, &source.broadcast))? {
								Ok(next) => {
									starts.next();
									group.insert((next, 0))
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
					if last && row.frames == Some(*read) {
						return Poll::Ready(body(std::mem::take(cues), a, b).map(Some));
					}
					let frame = match ready!(current.poll_read_frame(waiter)) {
						Ok(Some(frame)) => frame,
						Ok(None) => {
							decoder.group_end();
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
					let Ok(decoded) = rendition.container.decode(frame) else {
						continue;
					};
					let mut past = false;
					for frame in decoded {
						past |= nanos(frame.timestamp).is_some_and(|at| at >= b);
						cues.extend(decode(decoder, &frame));
					}
					// Frames arrive in time order: nothing later starts a cue in the span.
					if past {
						return Poll::Ready(body(std::mem::take(cues), a, b).map(Some));
					}
				}
			}
		}
	}
}

/// The WebVTT segment holding every cue of `cues` that shows during `[a, b)` nanoseconds, in
/// start order. A cue WebVTT can't carry is left out rather than failing its whole segment.
fn body(cues: Vec<Cue>, a: u128, b: u128) -> Result<Bytes> {
	// Compared at one scale, since timestamps of different scales tie by scale.
	let micros = |nanos: u128| moq_net::Timestamp::from_micros(u64::try_from(nanos / 1000).ok()?).ok();
	let at = |timestamp: moq_net::Timestamp| micros(timestamp.as_nanos().ok()?);
	let mut cues: Vec<Cue> = cues
		.into_iter()
		.filter_map(|mut cue| {
			cue.start = at(cue.start)?;
			cue.end = at(cue.end)?;
			moq_mux::container::vtt::write(&mut String::new(), &cue).ok()?;
			Some(cue)
		})
		.collect();
	cues.sort_by_key(|cue| cue.start.as_micros().unwrap_or_default());
	let (Some(a), Some(b)) = (micros(a), micros(b)) else {
		return Ok(Bytes::from_static(moq_mux::container::vtt::HEADER.as_bytes()));
	};
	let segment = moq_mux::container::vtt::segment(&cues, a..b).map_err(moq_mux::Error::from)?;
	Ok(segment.into())
}
