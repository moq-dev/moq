//! Playlists over recorded media: a whole recording, or any range of it.
//!
//! A live playlist follows its track into a sliding window. A [`Playlist`] instead reads the
//! groups its range covers when it renders, so an archive downloads the frame tables of that one
//! rendition over that range, and no other rendition's. Each read is one scan: it reads the
//! catalog updates in force, places the groups they describe on the same grid the live window
//! numbers segments on, and stops once the grid closed the range's last segment. It reads what
//! was published when it started and never waits for more, so it ends on a growing recording too.
//!
//! A segment or init a playlist names is found again the same way, by scanning only its own slot,
//! so any server can answer it without having rendered the playlist.

use std::collections::{HashMap, VecDeque};
use std::ops::{Bound, RangeBounds};
use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

use moq_mux::catalog::History;
use moq_net::{Timescale, Timestamp, track};

use super::super::playlist::{Segment, Snapshot};
use super::super::{Sources, grid, segments};
use super::config::{Config, target_duration};
use super::follow::{credit, timed_row};
use super::init::{Init, InitRead};
use super::read::{First, GroupTrack, Opened, Reach, first_frame};
use super::watch::Probe;
use super::{Kind, Rendition, index};
use crate::{Error, Result};

/// The most segments one playlist lists: three days of two-second segments.
const MAX_SEGMENTS: usize = 1 << 17;
/// The most groups one scan reads: two days of 20 ms audio groups.
const MAX_GROUPS: usize = 1 << 23;
/// The most keyframes one scan downloads to learn their picture size: one for each segment listed.
/// Codecs that can resize without a catalog update need one per keyframe, and a group of one frame
/// that may be a discontinuity marker, as every LOC one may without a declared end, needs one.
const MAX_PROBES: usize = MAX_SEGMENTS;
/// The most catalog updates one scan reads.
const MAX_UPDATES: usize = 1 << 16;
/// The most configs one scan lists segments of.
const MAX_CONFIGS: usize = 256;

/// How long a scan waits for its track to say what it published. One that says nothing, as a track
/// still waiting for its first group does, lists as holding nothing yet.
const QUIET: Duration = Duration::from_secs(5);

/// The segments scanned ahead of the first one wanted. What a segment lists depends only on those
/// just before it: whether it continues them, and how far their media runs into its slot.
const LEAD: u64 = 4;
/// The keyframes downloaded at once, and the segments held while theirs arrive.
const AHEAD: usize = 16;

/// The media playlist of a range of a rendition's recording; see [`Rendition::vod`].
#[derive(Clone)]
pub struct Playlist {
	rendition: Arc<Rendition>,
	span: Span,
	/// Where the master's playlists start together, in nanoseconds.
	align: Option<u128>,
}

/// A span of media time in nanoseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Span {
	start: u128,
	end: Option<u128>,
}

impl Span {
	fn new(range: impl RangeBounds<Duration>) -> Self {
		Self {
			start: match range.start_bound() {
				Bound::Included(at) => at.as_nanos(),
				Bound::Excluded(at) => at.as_nanos() + 1,
				Bound::Unbounded => 0,
			},
			end: match range.end_bound() {
				Bound::Included(at) => Some(at.as_nanos() + 1),
				Bound::Excluded(at) => Some(at.as_nanos()),
				Bound::Unbounded => None,
			},
		}
	}

	/// Whether it overlaps a segment from `pts` to `end`, one of no length at its start included.
	fn holds(&self, pts: Timestamp, end: Duration) -> bool {
		let (start, stop) = (super::super::nanos(pts), end.as_nanos());
		self.end.is_none_or(|end| start < end) && (stop > self.start || start >= self.start)
	}
}

impl Rendition {
	/// The media playlist of `range` of this rendition's recording, in media time: `..` for all of
	/// it. It lists every segment the range overlaps, whatever the live window holds, so it suits a
	/// broadcast that keeps its history, as an archive does.
	pub fn vod(self: &Arc<Self>, range: impl RangeBounds<Duration>) -> Playlist {
		Playlist {
			rendition: self.clone(),
			span: Span::new(range),
			align: None,
		}
	}
}

impl Playlist {
	/// List it for a master whose variants start together at `start`, the
	/// [`vod_start`](crate::export::Broadcaster::vod_start) of the range: counted from 0, each group
	/// for as long as it lasts, with nothing for the segments it runs over, and gaps from `start` to
	/// the first segment recorded if that is at least a segment later.
	///
	/// A player lines the variants of a VOD master up by where each playlist starts, so one that
	/// starts late, as a rendition added mid-recording does, has to say so. One holding the start of
	/// the range isn't late, though another's segment there starts earlier.
	///
	/// Only a complete playlist is listed so. Without this it keeps a number for every segment, as
	/// a live one does, since a player that reloaded it until it completed must find the same ones.
	pub fn with_align(mut self, start: Duration) -> Self {
		self.align = Some(start.as_nanos());
		self
	}

	/// Render the playlist, or `None` when the range holds no recorded segment.
	///
	/// It reads the range afresh and ends with what was published when it started. Once the track
	/// ended, or recorded past the range, it is a complete VOD playlist
	/// (`#EXT-X-PLAYLIST-TYPE:VOD` and `#EXT-X-ENDLIST`) whose target duration is its longest
	/// segment's. Until then it lists the segments complete so far, like a live playlist, or none
	/// once a track has published nothing for five seconds.
	///
	/// A segment number a long group runs over is listed as a gap, of no length if the group fits what
	/// a live segment may last, unless the playlist is [aligned](Self::with_align). Media a finished
	/// recording can't read is listed as gaps, as is media between two served configs that was
	/// recorded under one HLS can't serve. A segment still open, or whose first groups can't be proven
	/// known, is left out. Each config the catalog declared over the
	/// range, and each picture size its keyframes did, maps its own init behind a discontinuity.
	///
	/// Fails with [`RangeTooLong`](Error::RangeTooLong) when the range holds more than one playlist
	/// lists, or `query` on every segment makes it over 64 MiB, and with [`UntimedTrack`](Error::UntimedTrack) when nothing places the track's groups
	/// in time. `query` propagates exactly as in [`Rendition::media_playlist`].
	pub async fn render(&self, query: Option<&str>) -> Result<Option<String>> {
		Ok(self.render_with_sources(query).await?.map(|(body, _)| body))
	}

	/// [`render`](Self::render) and the sources of the listed segments.
	pub(crate) async fn render_with_sources(&self, query: Option<&str>) -> Result<Option<(String, Sources)>> {
		if self.span.end.is_some_and(|end| end <= self.span.start) || self.rendition.is_minted() {
			return Ok(None);
		}
		let mut render = Render::Scanning(Box::new(Scan::new(&self.rendition, Want::Span(self.span))));
		kio::wait(|waiter| render.poll(self, waiter, query)).await
	}
}

/// Finds where the playlists of a range start together; see [`Broadcaster::vod_start`].
///
/// [`Broadcaster::vod_start`]: crate::export::Broadcaster::vod_start
pub(crate) struct Start {
	span: Span,
	scans: Vec<Scan>,
	/// The earliest start found so far, in nanoseconds.
	first: Option<u128>,
	/// Each rendition's first segment start, first media sample, and segment length, in nanoseconds.
	media: Vec<(u128, u128, u128)>,
	/// Some rendition may still record more of the range.
	growing: bool,
}

pub(crate) struct StartInfo {
	pub(crate) start: Duration,
	#[cfg_attr(
		not(feature = "server"),
		expect(dead_code, reason = "the HTTP server consumes this field")
	)]
	pub(crate) offset: Option<Duration>,
	pub(crate) complete: bool,
}

fn start_offset(first: u128, media: &[(u128, u128, u128)]) -> Option<Duration> {
	let media = media
		.iter()
		.filter(|(start, _, length)| *start < first.saturating_add(*length))
		.map(|(_, media, _)| *media)
		.max()
		.unwrap_or(first);
	let offset = media.saturating_sub(first);
	(offset > 0).then(|| Duration::from_nanos(u64::try_from(offset).unwrap_or(u64::MAX)))
}

impl Start {
	pub(crate) fn new(renditions: &[Arc<Rendition>], range: impl RangeBounds<Duration>) -> Self {
		let span = Span::new(range);
		let empty = span.end.is_some_and(|end| end <= span.start);
		let served = renditions.iter().filter(|rendition| !empty && !rendition.is_minted());
		Self {
			span,
			scans: served
				.map(|rendition| Scan::new(rendition, Want::First(span)))
				.collect(),
			first: None,
			media: Vec::new(),
			growing: false,
		}
	}

	/// The start, once every rendition said where its playlist starts, or `None` when none has any.
	pub(crate) fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Option<StartInfo>> {
		let Self {
			span,
			scans,
			first,
			media,
			growing,
		} = self;
		scans.retain_mut(|scan| {
			loop {
				let listing = match scan.poll(waiter) {
					Poll::Pending => return true,
					Poll::Ready(Ok(listing)) => listing,
					// Its own playlist says so.
					Poll::Ready(Err(err)) => {
						tracing::debug!(rendition = scan.root.name, %err, "aligning a master without a rendition");
						return false;
					}
				};
				let found = listing.entries.iter().find(|entry| !entry.is_covered());
				if let (Want::First(_), Some(entry)) = (scan.want, found) {
					let start = super::super::nanos(entry.row.pts);
					*first = Some(first.map_or(start, |first| first.min(start)));
					let media_at = super::super::nanos(entry.row.media);
					media.push((start, media_at, scan.root.segment.as_nanos().max(1)));
					// Whether more may come is judged at the other end.
					let last = scan.edge.unwrap_or(start);
					let start = span.end.map_or(last, |end| end.min(last)).max(span.start);
					*scan = Scan::new(&scan.root, Want::Last(Span { start, end: span.end }));
					continue;
				}
				*growing |= !listing.complete;
				return false;
			}
		});
		match scans.is_empty() {
			true => Poll::Ready(first.map(|first| StartInfo {
				start: super::super::span(super::super::timestamp(first)),
				offset: start_offset(first, media),
				complete: !*growing,
			})),
			false => Poll::Pending,
		}
	}
}

/// Where a [`Playlist`]'s render is.
enum Render {
	Scanning(Box<Scan>),
	/// Naming the init each run of one config maps.
	Mapping {
		listing: Listing,
		/// The entry whose init is next, counting only those that start a config.
		starts: std::vec::IntoIter<usize>,
		loading: Option<(usize, LoadInit)>,
		/// The init file each entry of a config start maps, by entry.
		maps: Vec<(usize, String)>,
	},
	Done,
}

impl Render {
	fn poll(
		&mut self,
		playlist: &Playlist,
		waiter: &kio::Waiter,
		query: Option<&str>,
	) -> Poll<Result<Option<(String, Sources)>>> {
		loop {
			match self {
				Self::Scanning(scan) => {
					let mut listing = ready!(scan.poll(waiter))?;
					match playlist.align {
						Some(align) if listing.complete => listing.align(playlist, align)?,
						_ => listing.reload(playlist.span),
					}
					if listing.entries.is_empty() {
						*self = Self::Done;
						return Poll::Ready(Ok(None));
					}
					let mut current = None;
					let starts: Vec<_> = (listing.entries.iter().enumerate())
						.filter(|(_, entry)| !entry.row.stop && current.replace(entry.config) != Some(entry.config))
						.map(|(at, _)| at)
						.collect();
					*self = Self::Mapping {
						listing,
						starts: starts.into_iter(),
						loading: None,
						maps: Vec::new(),
					};
				}
				Self::Mapping {
					listing,
					starts,
					loading,
					maps,
				} => {
					let (at, load) = match loading {
						Some(loading) => loading,
						None => match starts.next() {
							Some(at) => {
								let entry = &listing.entries[at];
								loading.insert((at, LoadInit::new(&listing.configs[entry.config], entry)?))
							}
							None => {
								let rendered = listing.render(&playlist.rendition, maps, query);
								*self = Self::Done;
								return Poll::Ready(rendered.map(Some));
							}
						},
					};
					let (at, init) = (*at, ready!(load.poll(waiter))?);
					*loading = None;
					match init {
						Some(init) => maps.push((at, format!("{}.{}", init.hash, listing.entries[at].first))),
						// Nothing decodes the run without one.
						None => {
							let end = starts.as_slice().first().copied().unwrap_or(listing.entries.len());
							for entry in &mut listing.entries[at..end] {
								entry.row.stop = true;
							}
						}
					}
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				Self::Done => panic!("polled a finished playlist render"),
			}
		}
	}
}

/// Builds the init a run of segments decodes under: from the catalog, or else from the run's first
/// keyframe, whose parameter sets may differ from another run's under the same config.
enum LoadInit {
	Built(Option<Arc<Init>>),
	Reading {
		rendition: Arc<Rendition>,
		binding: Arc<moq_mux::Binding>,
		read: Box<InitRead>,
	},
}

impl LoadInit {
	fn new(rendition: &Arc<Rendition>, entry: &Entry) -> Result<Self> {
		let muxer = rendition.muxer()?;
		Ok(match muxer.init()? {
			Some(bytes) => Self::Built(Some(Arc::new(Init::new(bytes)))),
			None => Self::Reading {
				rendition: rendition.clone(),
				binding: rendition.authorize()?,
				read: Box::new(InitRead::new(muxer, entry.row.groups.first().into_iter().collect())),
			},
		})
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<Arc<Init>>>> {
		match self {
			Self::Built(init) => Poll::Ready(Ok(init.take())),
			Self::Reading {
				rendition,
				binding,
				read,
			} => {
				let bytes = ready!(read.poll(waiter, &rendition.media, binding))?;
				Poll::Ready(Ok(bytes.map(|bytes| Arc::new(Init::new(bytes)))))
			}
		}
	}
}

impl Rendition {
	/// The recorded segment `id` names beyond the live window, or `None` when the recording holds no
	/// complete segment by that name.
	pub(crate) async fn recorded(self: &Arc<Self>, id: &segments::Id) -> Result<Option<segments::Parts>> {
		let segments::At::Sequence(segment) = id.at;
		if self.is_minted() || self.generation().as_deref() != id.generation.as_deref() {
			return Ok(None);
		}
		let mut scan = Scan::new(self, Want::Slots(segment, segment));
		let mut listing = match kio::wait(|waiter| scan.poll(waiter)).await {
			// Nothing times its track, or no playlist could name the segment.
			Err(err) if err.is_range_refused() => return Ok(None),
			listing => listing?,
		};
		let Some(at) = (listing.entries.iter()).position(|entry| !entry.row.stop && *entry.row.tag == *id.tag) else {
			return Ok(None);
		};
		let entry = listing.entries.swap_remove(at);
		let cut = listing.configs[entry.config].coalesce(id, super::Fetch::new(entry.row));
		Ok(Some(segments::Parts::new(cut, true)))
	}

	/// The init a [`Playlist`] mapped as `{hash}.{first}`, `first` being where the first group
	/// decoding under it starts, in nanoseconds.
	pub(super) async fn recorded_init(
		self: &Arc<Self>,
		hash: &str,
		first: u128,
	) -> Result<Option<(bytes::Bytes, Sources)>> {
		// A group belongs to the slot it starts in or the next.
		let slot = u64::try_from(first / self.segment.as_nanos().max(1)).unwrap_or(u64::MAX);
		let mut scan = Scan::new(self, Want::Slots(slot, slot.saturating_add(1)));
		let listing = kio::wait(|waiter| scan.poll(waiter)).await?;
		let Some(entry) = (listing.entries.iter()).find(|entry| !entry.row.stop && entry.first == first) else {
			return Ok(None);
		};
		let rendition = &listing.configs[entry.config];
		let mut load = LoadInit::new(rendition, entry)?;
		let init = kio::wait(|waiter| load.poll(waiter)).await?;
		Ok(init
			.filter(|init| init.hash == hash)
			.map(|init| (init.bytes.clone(), rendition.sources())))
	}

	/// A rendition serving the same name under `config` that lists nothing live.
	pub(super) fn under(&self, config: &Config) -> Result<Arc<Self>> {
		let (name, interval) = (self.name.clone(), self.interval);
		let (clock, fanout) = (self.clock, self.fanout.clone());
		let rendition = match config {
			Config::Video(config) => Self::video(name, config, &self.source, interval, clock, fanout)?,
			Config::Audio(config) => Self::audio(name, config, &self.source, interval, clock, fanout)?,
			Config::Text(config) => Self::text(name, config, &self.source, interval, clock, fanout)?,
		};
		rendition.label_run(self.generation());
		Ok(Arc::new(rendition))
	}

	/// The config `catalog` gives this rendition. One that leaves it out says nothing of the media
	/// still published.
	pub(super) fn config_of(&self, catalog: &moq_mux::catalog::hang::Catalog) -> Option<Config> {
		match self.kind {
			Kind::Video => catalog.video.renditions.get(&self.name).cloned().map(Config::Video),
			Kind::Audio => catalog.audio.renditions.get(&self.name).cloned().map(Config::Audio),
			Kind::Text => None,
		}
	}

	pub(super) fn matches(&self, config: &Config) -> bool {
		match config {
			Config::Video(config) => self.matches_video(config),
			Config::Audio(config) => self.matches_audio(config),
			Config::Text(config) => self.matches_text(config),
		}
	}

	/// Whether `other` reads the same groups off the same track.
	fn reads_as(&self, other: &Self) -> bool {
		self.continues(other) && self.config.container() == other.config.container()
	}

	/// The picture size its catalog config declares.
	fn declared_size(&self) -> Option<(u32, u32)> {
		match &self.config {
			Config::Video(config) => config.coded_width.zip(config.coded_height),
			Config::Audio(_) | Config::Text(_) => None,
		}
	}
}

/// What a [`Scan`] lists.
#[derive(Clone, Copy)]
enum Want {
	/// Every segment overlapping a span, by its first group alone.
	Span(Span),
	/// The segments of a span through the first one listed in a complete playlist, placed without
	/// reading their media.
	First(Span),
	/// The segments of a span placed as for [`First`](Self::First), for whether more may come.
	Last(Span),
	/// The segments numbered from the first through the second, with every group.
	Slots(u64, u64),
}

impl Want {
	/// Whether it lists `row`, or would with its `live` timing.
	fn holds(&self, row: &segments::Row, live: (Timestamp, Timestamp)) -> bool {
		match self {
			Self::Slots(first, last) => (first..=last).contains(&&row.segment),
			// How the playlist lists them decides.
			Self::Span(span) => span.holds(row.pts, row.end) || span.holds(live.0, super::super::span(live.1)),
			Self::First(span) | Self::Last(span) => span.holds(row.pts, row.end),
		}
	}
}

/// One listed segment.
struct Entry {
	row: segments::Row,
	/// The config it decodes under, in [`Listing::configs`].
	config: usize,
	/// Where its first group starts, in nanoseconds.
	first: u128,
	/// Where its `EXTINF` runs while more may be recorded; see [`Listing::reload`].
	live: (Timestamp, Timestamp),
}

impl Entry {
	/// Whether media listed before it plays through its whole slot. A slot missing its media lasts
	/// at least from where that media ends to the next segment.
	fn is_covered(&self) -> bool {
		self.row.stop && self.row.duration.is_zero()
	}
}

/// What a [`Scan`] found.
struct Listing {
	entries: Vec<Entry>,
	configs: Vec<Arc<Rendition>>,
	/// No later media can change it: the track ended, or the recording is past the range.
	complete: bool,
	/// See [`Playlist::with_align`].
	aligned: bool,
}

impl Listing {
	/// List it as [`Playlist::with_align`] says.
	fn align(&mut self, playlist: &Playlist, align: u128) -> Result<()> {
		self.aligned = true;
		let span = playlist.span;
		(self.entries).retain(|entry| !entry.is_covered() && span.holds(entry.row.pts, entry.row.end));
		let Some(first) = self.entries.first() else {
			return Ok(());
		};
		let rendition = &playlist.rendition;
		let length = rendition.segment.as_nanos().max(1);
		let until = super::super::nanos(first.row.pts);
		// Players allow variants to start within a segment of each other.
		if until < align.max(playlist.span.start).saturating_add(length) {
			return Ok(());
		}
		let padding = usize::try_from((until - align) / length + 1).unwrap_or(usize::MAX);
		if self.entries.len().saturating_add(padding) > MAX_SEGMENTS {
			return Err(Error::RangeTooLong);
		}
		// Each gap ends at a segment's line, unless that leaves either side under half as long: hls.js
		// hangs on a gap shorter than the tolerance it looks segments up with.
		let lines = (align / length + 1..u128::from(first.row.segment)).map(|segment| segment * length);
		let lines = lines.filter(|line| line - align >= length / 2 && until.saturating_sub(*line) >= length / 2);
		let starts: Vec<_> = std::iter::once(align).chain(lines).collect();
		let config = first.config;
		let mut gaps = Vec::with_capacity(starts.len() + self.entries.len());
		for (at, start) in starts.iter().enumerate() {
			let end = starts.get(at + 1).copied().unwrap_or(until);
			let [pts, end] = [*start, end].map(super::super::timestamp);
			let segment = u64::try_from(start / length).unwrap_or(u64::MAX);
			let slot = grid::Slot::Gap { segment, pts, end };
			gaps.push(Entry {
				row: timed_row(rendition, u64::MAX, &rendition.tag, slot, &mut None),
				config,
				first: *start,
				live: (pts, end),
			});
		}
		gaps.append(&mut self.entries);
		self.entries = gaps;
		Ok(())
	}

	/// List it as a playlist players may have reloaded, or will. Its target duration may not change,
	/// so no group runs past it, and every slot stays listed: neither the store pruning the oldest nor
	/// the range completing may renumber the rest.
	fn reload(&mut self, span: Span) {
		for Entry { row, live, .. } in &mut self.entries {
			let (pts, end) = (live.0, super::super::span(live.1));
			row.media = if row.stop { pts } else { row.media };
			row.pts = pts;
			row.end = end;
			row.duration = end.saturating_sub(super::super::span(pts));
			// The media before it already covers it.
			row.stop |= row.duration.is_zero();
		}
		(self.entries).retain(|entry| span.holds(entry.row.pts, entry.row.end));
		// hls.js loads the last entry even when it has no duration, and media before the range covers
		// the first ones that have none.
		while self.entries.last().is_some_and(Entry::is_covered) {
			self.entries.pop();
		}
		let covered = self.entries.iter().take_while(|entry| entry.is_covered()).count();
		self.entries.drain(..covered);
	}

	/// Render the playlist mapping the init files `maps` names from each entry on.
	fn render(
		&self,
		rendition: &Rendition,
		maps: &[(usize, String)],
		query: Option<&str>,
	) -> Result<(String, Sources)> {
		let mut sources = Sources::default();
		let mut starts = maps.iter().peekable();
		// Gaps before the first media name no init: hls.js hangs when the gap it starts on has one.
		let mut map = None;
		let mut segments = Vec::with_capacity(self.entries.len());
		let mut longest = Duration::ZERO;
		for (at, entry) in self.entries.iter().enumerate() {
			let start = starts.next_if(|(start, _)| *start == at);
			if let Some((_, start)) = start {
				map = Some(start.clone());
				self.configs[entry.config].add_sources(&mut sources);
			}
			let row = &entry.row;
			longest = longest.max(row.duration);
			segments.push(Segment {
				segment: row.segment,
				tag: row.tag.to_string(),
				map: map.clone(),
				duration: row.duration,
				gap: row.stop,
				// Its first init follows nothing.
				discontinuity: start.is_some_and(|start| start.0 != maps[0].0),
				program_date_time: rendition.wall_clock(row.media),
				parts: Vec::new(),
			});
		}
		if maps.is_empty() {
			rendition.add_sources(&mut sources);
		}
		let longest = (longest.as_secs() + u64::from(longest.subsec_nanos() > 0)).max(1);
		let snapshot = Snapshot {
			target_duration: match self.complete {
				true => longest,
				// A later segment may still be as long as a live one.
				false => longest.max(target_duration(rendition.segment)),
			},
			media_sequence: match self.aligned {
				true => 0,
				false => self.entries.first().map_or(0, |entry| entry.row.segment),
			},
			discontinuity_sequence: 0,
			segments,
			finished: self.complete,
			vod: self.complete,
			generation: rendition.generation(),
			part_target: None,
			hold_back: None,
			open: None,
			skip: false,
		};
		Ok((super::super::render_media(&snapshot, "", query)?, sources))
	}
}

/// A config from the group starting at or after `from` on, in nanoseconds.
struct Era {
	from: u128,
	/// `None` for a config HLS can't serve.
	config: Option<usize>,
}

/// A group on the grid.
struct Placed {
	/// Its position among the groups fed to the grid, which knows it by this alone: a key only
	/// tells apart one track's groups.
	ordinal: u64,
	key: u64,
	/// Where it starts, and where its first sample does.
	place: Timestamp,
	media: Timestamp,
	config: usize,
	source: Arc<GroupTrack>,
	size: Size,
	/// Groups are missing right before it, and right after it.
	before: bool,
	after: bool,
}

/// The picture size a group's keyframe declares.
enum Size {
	Known(Option<(u32, u32)>),
	/// Only its payload says.
	Unread,
	/// Its payload can't be read.
	Lost,
}

/// The picture sizes scans of a rendition read, so reloading the playlist of a recording that still
/// grows downloads only its new keyframes.
#[derive(Default)]
pub(super) struct Sizes(Mutex<HashMap<SizeOf, Option<(u32, u32)>>>);

/// The broadcast, track and group a size was read of.
type SizeOf = (Option<moq_net::Identity>, String, u64);

impl Sizes {
	fn key(placed: &Placed) -> SizeOf {
		let GroupTrack { broadcast, track, .. } = &*placed.source;
		(broadcast.info().identity.clone(), track.name().to_string(), placed.key)
	}

	fn get(&self, placed: &Placed) -> Option<Option<(u32, u32)>> {
		self.0
			.lock()
			.expect("sizes lock poisoned")
			.get(&Self::key(placed))
			.copied()
	}

	/// Keep the size read of `placed`, forgetting the rest once they outnumber what one scan reads.
	fn insert(&self, placed: &Placed) {
		let Size::Known(size) = placed.size else { return };
		let mut sizes = self.0.lock().expect("sizes lock poisoned");
		if sizes.len() >= MAX_PROBES {
			sizes.clear();
		}
		sizes.insert(Self::key(placed), size);
	}
}

/// A segment waiting for its keyframes' picture sizes.
struct Queued {
	row: segments::Row,
	/// See [`Entry::live`].
	live: (Timestamp, Timestamp),
	config: usize,
	held: Vec<Placed>,
	unread: usize,
}

/// Lists the segments a range of a recording holds.
struct Scan {
	root: Arc<Rendition>,
	want: Want,
	length: u128,
	/// Every config met, this rendition's own among them once a catalog update names it.
	configs: Vec<Arc<Rendition>>,
	eras: Vec<Era>,
	history: Option<History>,
	/// How far the catalog was read: not at all, through a time, or to its end.
	catalogued: Option<Option<u128>>,
	updates: usize,
	groups: usize,
	probes: usize,

	run: Option<Box<Run>>,
	grid: grid::Grid,
	/// The groups the grid holds, oldest first.
	placed: VecDeque<Placed>,
	ordinal: u64,
	/// Groups are missing right before the next one placed.
	missed: bool,
	/// A whole segment was seen, or groups before the first one read are known to exist. Until
	/// then nothing lists, as another server may know of earlier groups in the slot.
	started: bool,
	/// How far the last row's media runs, listed complete and as live.
	covered: Option<Timestamp>,
	covered_live: Option<Timestamp>,
	/// How far the groups of the runs before this one reach, in nanoseconds.
	reached: u128,
	/// The last segment wanted is closed.
	satisfied: bool,
	/// Where the newest group the track published starts, in nanoseconds.
	edge: Option<u128>,

	/// Segments waiting for picture sizes, the first being the `listed`th.
	queued: VecDeque<Queued>,
	listed: u64,
	unread: VecDeque<(u64, usize)>,
	reading: Vec<(u64, usize, Probe)>,
	entries: Vec<Entry>,
	/// Every group was read, and whether the listing is complete.
	ended: Option<bool>,
	budget: kio::coop::Budget,
}

/// How far a [`Run`] got.
enum Ran {
	/// A step.
	On,
	/// Every group its configs cover was read, or for the last run every group there is.
	Over,
	/// The newest group published was read while the track goes on.
	Edge,
}

/// The newest group read.
#[derive(Clone, Copy)]
struct Last {
	start: u64,
	/// Its GROUP_END, which with its start covers its keys.
	end: Option<u64>,
}

/// Reads one track over the consecutive configs that read it alike.
struct Run {
	/// The first of its configs' eras.
	era: usize,
	lead: Arc<Rendition>,
	binding: Arc<moq_mux::Binding>,
	source: Option<Arc<GroupTrack>>,
	scale: Timescale,
	headers: bool,
	/// Keeps the track's feed live, so what was published stays known.
	live: Option<moq_net::meta::Ordered>,
	/// The newest group when the run opened, unless the track had ended.
	edge: Option<u64>,
	/// Where to read from in nanoseconds, or the oldest group.
	at: Option<u128>,
	/// How many segments the next step back takes, while no group at or before `at` is found.
	back: u64,
	/// Where to read to in nanoseconds, or everything.
	to: Option<u128>,
	/// How many segments the next extension of `to` adds.
	ahead: u64,
	/// A group to read on from was found.
	anchored: bool,
	reader: Option<index::Reader>,
	/// Whether the reader handed over the last group read before it again, and any later one.
	replayed: bool,
	/// The last group read before the reader.
	resumed: Option<u64>,
	last: Option<Last>,
	/// The newest key delivered or given up on.
	passed: Option<u64>,
	/// The newest group, its first sample, and what its frames reached.
	latest: Option<(index::Group, Timestamp, Reach)>,
	unread: bool,
	spacing: Option<Duration>,
	/// Fires after [`QUIET`].
	quiet: kio::clock::Sleep,
	step: Step,
}

/// Where a [`Run`] is.
enum Step {
	Track,
	Live(moq_net::meta::Subscribing),
	Largest,
	Open,
	Opening(index::Opening),
	/// Waiting for the next group.
	Next,
	/// Reading a group's first frame, which places it.
	First(index::Group),
	/// A possible marker, which a second frame or a later end rules out.
	Candidate(index::Candidate),
	Marker(Probe, index::Candidate),
	/// Reading the newest group to its end.
	Body,
	/// Fetching the last group to time its last sample.
	Tail(track::Fetching),
	End(moq_net::group::Consumer, Reach),
}

impl Scan {
	fn new(rendition: &Arc<Rendition>, want: Want) -> Self {
		Self {
			root: rendition.clone(),
			want,
			length: rendition.segment.as_nanos().max(1),
			configs: Vec::new(),
			eras: Vec::new(),
			history: None,
			catalogued: None,
			updates: 0,
			groups: 0,
			probes: 0,
			run: None,
			// More gaps than this fail the scan.
			grid: grid::Grid::with_limit(rendition.segment, MAX_SEGMENTS + 1, rendition.max_groups()),
			placed: VecDeque::new(),
			ordinal: 0,
			missed: false,
			started: false,
			covered: None,
			covered_live: None,
			reached: 0,
			satisfied: false,
			edge: None,
			queued: VecDeque::new(),
			listed: 0,
			unread: VecDeque::new(),
			reading: Vec::new(),
			entries: Vec::new(),
			ended: None,
			budget: kio::coop::Budget::new(32),
		}
	}

	/// The segment to read from, or `None` to read from the oldest group.
	fn anchor(&self) -> Option<u128> {
		let first = match self.want {
			Want::Span(span) | Want::First(span) => (span.start / self.length).saturating_sub(u128::from(LEAD)),
			// Its first segments may be listed wrong, which says nothing of whether more follow.
			Want::Last(span) => span.start / self.length,
			Want::Slots(first, _) => u128::from(first.saturating_sub(LEAD)),
		};
		(first > 0).then(|| first.saturating_mul(self.length))
	}

	/// Where the groups closing the last segment wanted should be found, or `None` to read all.
	fn target(&self) -> Option<u128> {
		let after = match self.want {
			Want::Span(span) | Want::First(span) | Want::Last(span) => span.end?.div_ceil(self.length),
			Want::Slots(_, last) => u128::from(last) + 1,
		};
		Some((after + 2).saturating_mul(self.length))
	}

	/// The listing, once every segment wanted is closed or the recording holds no more.
	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Result<Listing>> {
		loop {
			ready!(self.budget.poll_yield(waiter));
			let ready = self.poll_sizes(waiter)?;
			if matches!(self.want, Want::First(_)) && self.entries.iter().any(|entry| !entry.is_covered()) {
				self.ended = Some(false);
			}
			if let Some(complete) = self.ended {
				if !self.queued.is_empty() {
					return Poll::Pending;
				}
				return Poll::Ready(Ok(Listing {
					entries: std::mem::take(&mut self.entries),
					configs: std::mem::take(&mut self.configs),
					complete,
					aligned: false,
				}));
			}
			ready!(ready);
			let mut run = match self.run.take() {
				Some(run) => run,
				None => {
					let target = self.target();
					if !ready!(self.poll_catalog(waiter, target))? {
						// The broadcast is gone, and its recording with it.
						self.ended = Some(true);
						continue;
					}
					self.read_from(0)?;
					let Some(run) = self.run.take() else {
						continue;
					};
					run
				}
			};
			let ran = run.poll(self, waiter);
			if self.satisfied {
				self.ended = Some(true);
				continue;
			}
			match ran {
				Poll::Pending => {
					if matches!(run.step, Step::Track | Step::Live(_) | Step::Largest)
						&& waiter.poll_future(std::pin::Pin::new(&mut run.quiet)).is_ready()
					{
						self.ended = Some(false);
						continue;
					}
					self.run = Some(run);
					return Poll::Pending;
				}
				Poll::Ready(ran) => match ran? {
					Ran::On => self.run = Some(run),
					Ran::Over => {
						if let Some(Last { start, end }) = run.last {
							self.reached = time(end.unwrap_or(0).max(start + 1), run.scale);
						}
						match self.next_run(&run) {
							Some(era) => self.read_from(era)?,
							None => self.ended = Some(true),
						}
					}
					Ran::Edge => self.ended = Some(false),
				},
			}
		}
	}

	/// Read the catalog updates through `to`, or every one: false once the broadcast closed.
	fn poll_catalog(&mut self, waiter: &kio::Waiter, to: Option<u128>) -> Poll<Result<bool>> {
		loop {
			let Some(history) = &mut self.history else {
				let from = match self.catalogued {
					Some(None) => return Poll::Ready(Ok(true)),
					Some(Some(read)) if to.is_some_and(|to| to <= read) => return Poll::Ready(Ok(true)),
					Some(read) => read,
					None => self.anchor(),
				};
				let broadcast = self.root.source.broadcast();
				if broadcast.is_closed() {
					return Poll::Ready(Ok(self.catalogued.is_some()));
				}
				// Whoever drives this export supplies its catalog, so the broadcast has none to read.
				let Some(format) = self.root.fanout.format.get().copied() else {
					self.current()?;
					self.catalogued = Some(None);
					continue;
				};
				let span = from.map(super::super::timestamp)..to.map(super::super::timestamp);
				self.history = Some(History::new(&broadcast, format, span));
				continue;
			};
			ready!(self.budget.poll_yield(waiter));
			let Some(update) = ready!(history.poll_next(waiter))? else {
				self.history = None;
				self.catalogued = Some(to);
				self.current()?;
				return Poll::Ready(Ok(true));
			};
			self.updates += 1;
			if self.updates > MAX_UPDATES {
				return Poll::Ready(Err(Error::RangeTooLong));
			}
			let Some(config) = self.root.config_of(&update.value) else {
				continue;
			};
			let served = self.serving(&config);
			let config = served.as_ref().ok().map(|served| self.config(served.clone()));
			let config = config.transpose()?;
			if self.eras.last().is_some_and(|era| era.config == config) {
				continue;
			}
			if let Err(err) = served {
				tracing::warn!(rendition = self.root.name, %err, "leaving out media recorded under an unservable config");
			}
			let from = match self.eras.is_empty() {
				// Media older than the first update known has no other config.
				true => 0,
				// Without a timeline each update replaces the one before.
				false => update.at.as_nanos().unwrap_or(0),
			};
			self.eras.push(Era { from, config });
		}
	}

	/// Read everything under this rendition's own config when no update said otherwise.
	fn current(&mut self) -> Result<()> {
		if self.eras.is_empty() {
			let config = self.config(self.root.clone())?;
			self.eras.push(Era {
				from: 0,
				config: Some(config),
			});
		}
		Ok(())
	}

	/// The rendition serving `config`, or why HLS can't serve it.
	fn serving(&self, config: &Config) -> Result<Arc<Rendition>> {
		let mut known = self.configs.iter().chain([&self.root]);
		if let Some(known) = known.find(|known| known.matches(config)) {
			return Ok(known.clone());
		}
		let rendition = self.root.under(config)?;
		// Its init may be what can't be built.
		rendition.muxer()?;
		Ok(rendition)
	}

	/// The index of `rendition` in [`configs`](Self::configs).
	fn config(&mut self, rendition: Arc<Rendition>) -> Result<usize> {
		if let Some(known) = self.configs.iter().position(|known| Arc::ptr_eq(known, &rendition)) {
			return Ok(known);
		}
		if self.configs.len() >= MAX_CONFIGS {
			return Err(Error::RangeTooLong);
		}
		self.configs.push(rendition);
		Ok(self.configs.len() - 1)
	}

	/// The config of the group starting at `at` nanoseconds, or for media under none HLS serves, the
	/// one before it, or else the first.
	fn config_at(&self, at: u128) -> usize {
		let after = self.eras.partition_point(|era| era.from <= at);
		let mut served = self.eras[..after].iter().rev().chain(&self.eras[after..]);
		(served.find_map(|era| era.config)).expect("a run reads a served config")
	}

	/// The config of the group `run` reads that starts at `at` nanoseconds. One that started just
	/// before the run took over is under the run's all the same.
	fn config_in(&self, run: &Run, at: u128) -> usize {
		self.config_at(at.max(self.eras[run.era].from))
	}

	/// The first era after those `run` reads.
	fn next_run(&self, run: &Run) -> Option<usize> {
		(run.era + 1..self.eras.len()).find(|next| {
			let config = self.eras[*next].config;
			config.is_none_or(|config| !self.configs[config].reads_as(&run.lead))
		})
	}

	/// Read the eras from `era` on, passing over those HLS can't serve.
	///
	/// A segment reaching into one lists as a gap whichever side it lies, so a scan starting past
	/// one lists what a scan over it does.
	fn read_from(&mut self, era: usize) -> Result<()> {
		let served = (era..self.eras.len()).find_map(|at| Some((at, self.eras[at].config?)));
		if served.is_none_or(|(at, _)| at > era) {
			self.break_continuity()?;
		}
		match served {
			Some((at, config)) => self.run = Some(Box::new(Run::new(self, at, config)?)),
			None => self.ended = Some(true),
		}
		Ok(())
	}

	/// Feed the grid a group, returning the slots it completes.
	fn place(&mut self, run: &Run, key: u64, place: Timestamp, media: Timestamp, size: Size) -> Vec<grid::Slot> {
		let ordinal = self.ordinal;
		self.ordinal += 1;
		// An overfull segment lists as a gap, so only the newest groups, which may start the next,
		// are still needed.
		if self.placed.len() > super::MAX_SEGMENT_GROUPS as usize + 2 {
			self.placed.remove(self.placed.len() - 3);
		}
		self.placed.push_back(Placed {
			ordinal,
			key,
			place,
			media,
			config: self.config_in(run, super::super::nanos(place)),
			source: run.source.clone().expect("the run opened its track"),
			size,
			before: std::mem::take(&mut self.missed),
			after: false,
		});
		self.grid.group(ordinal, place, media)
	}

	/// Groups between the last one placed and the next are missing. Each may have belonged to the
	/// segment of either.
	fn miss(&mut self) {
		if let Some(last) = self.placed.back_mut() {
			last.after = true;
		}
		self.missed = true;
	}

	/// Drop what the grid holds because groups before the next may be missing, listing the open
	/// segment as a gap.
	fn break_continuity(&mut self) -> Result<()> {
		let slots = self.grid.break_continuity();
		self.placed.clear();
		self.close(slots)
	}

	/// Where the last of `groups` ends when only the next group placed says, if none may be missing
	/// between them.
	fn successor(&self, groups: &grid::Groups) -> Option<Timestamp> {
		let last = groups.last()?;
		let at = self.placed.binary_search_by_key(&last, |placed| placed.ordinal).ok()?;
		let (last, next) = (&self.placed[at], self.placed.get(at + 1)?);
		// Two tracks' keys can't say whether anything is missing between them.
		(!last.after && Arc::ptr_eq(&last.source, &next.source)).then_some(next.media)
	}

	/// Take the slots the grid completed.
	fn close(&mut self, mut slots: Vec<grid::Slot>) -> Result<()> {
		for at in 1..slots.len() {
			let [media, gap] = &mut slots[at - 1..=at] else {
				unreachable!("two slots")
			};
			// What a hole lost runs from the end of the last group before it, not from the next line.
			if let grid::Slot::Media {
				groups,
				start,
				end,
				content: grid::ContentEnd::Declared(content),
				..
			} = media && let grid::Slot::Gap { pts, .. } = gap
				&& (*start..*end).contains(content)
				&& let Ok(last) = (self.placed).binary_search_by_key(&groups.last(), |placed| Some(placed.ordinal))
				&& self.placed[last].after
			{
				*end = *content;
				*pts = *content;
			}
		}
		for slot in slots {
			self.close_slot(slot)?;
		}
		Ok(())
	}

	fn close_slot(&mut self, mut slot: grid::Slot) -> Result<()> {
		let (segment, pts, end) = match &slot {
			grid::Slot::Media {
				segment, start, end, ..
			} => (*segment, *start, *end),
			grid::Slot::Gap { segment, pts, end } => (*segment, *pts, *end),
			// A key never falls below the one before it, nor a run before the last.
			grid::Slot::Reset => {
				(self.covered, self.covered_live) = (None, None);
				return Ok(());
			}
		};
		self.satisfied |= match self.want {
			Want::Span(span) | Want::First(span) | Want::Last(span) => {
				span.end.is_some_and(|wanted| super::super::nanos(end) >= wanted)
			}
			Want::Slots(_, last) => segment >= last,
		};
		let mut held = Vec::new();
		let mut declared = None;
		if let grid::Slot::Media { groups, content, .. } = &mut slot {
			declared = Some(*content);
			if let grid::ContentEnd::Inferred(_) = content
				&& let Some(at) = self.successor(groups)
			{
				*content = grid::ContentEnd::Declared(at);
			}
			held = self.take(groups);
		}
		// As live: a segment whose first groups may be missing never lists as media, and nothing
		// lists before the first whole one.
		let slot = match slot {
			grid::Slot::Media { whole: false, .. } if self.started => {
				held.clear();
				grid::Slot::Gap { segment, pts, end }
			}
			grid::Slot::Media { whole: true, .. } => {
				self.started = true;
				slot
			}
			slot if self.started => slot,
			_ => return Ok(()),
		};
		let config = match held.first() {
			Some(first) => first.config,
			None => self.config_at(super::super::nanos(pts)),
		};
		let rendition = &self.configs[config];
		let (length, target) = (rendition.segment, target_duration(rendition.segment));
		// A recorded group plays for as long as it lasts, which a live playlist can't promise.
		let row = timed_row(rendition, u64::MAX, &rendition.tag, slot, &mut self.covered);
		let declared = declared.filter(|_| !row.stop);
		let live = credit(length, target, (pts, end), declared, &mut self.covered_live);
		if row.stop {
			held.clear();
		}
		if !self.want.holds(&row, live) {
			return Ok(());
		}
		if self.entries.len() + self.queued.len() >= MAX_SEGMENTS {
			return Err(Error::RangeTooLong);
		}
		let seq = self.listed + self.queued.len() as u64;
		let mut unread = 0;
		for (at, placed) in held.iter_mut().enumerate() {
			if !matches!(placed.size, Size::Unread) {
				continue;
			}
			// Counted even when known, so a range fits or doesn't whoever asked before.
			self.count_probes(1)?;
			match self.root.sizes.get(placed) {
				Some(size) => placed.size = Size::Known(size),
				None => {
					self.unread.push_back((seq, at));
					unread += 1;
				}
			}
		}
		self.queued.push_back(Queued {
			row,
			live,
			config,
			held,
			unread,
		});
		Ok(())
	}

	/// The groups of a completed slot, dropping any older one no slot kept.
	fn take(&mut self, groups: &grid::Groups) -> Vec<Placed> {
		let Some(first) = groups.first() else {
			return Vec::new();
		};
		let after = first + groups.len() as u64;
		let stale = self.placed.partition_point(|placed| placed.ordinal < first);
		self.placed.drain(..stale);
		let held = self.placed.partition_point(|placed| placed.ordinal < after);
		self.placed.drain(..held).collect()
	}

	fn count_probes(&mut self, probes: usize) -> Result<()> {
		self.probes += probes;
		match self.probes > MAX_PROBES {
			true => Err(Error::RangeTooLong),
			false => Ok(()),
		}
	}

	/// Read the queued segments' picture sizes and list each one whose sizes are known: pending
	/// while as many wait as may.
	fn poll_sizes(&mut self, waiter: &kio::Waiter) -> Result<Poll<()>> {
		loop {
			while self.reading.len() < AHEAD
				&& let Some((seq, at)) = self.unread.pop_front()
			{
				let placed = &self.queued[(seq - self.listed) as usize].held[at];
				let probe = self.root.probe_first(&placed.source.track, placed.key, "size");
				self.reading.push((seq, at, probe));
			}
			let mut read = Vec::new();
			self.reading
				.retain_mut(|(seq, at, probe)| match probe.poll_first(waiter) {
					Poll::Pending => true,
					Poll::Ready(frame) => {
						read.push((*seq, *at, frame));
						false
					}
				});
			for (seq, at, frame) in &mut read {
				let queued = &mut self.queued[(*seq - self.listed) as usize];
				queued.unread -= 1;
				let placed = &mut queued.held[*at];
				let rendition = &self.configs[placed.config];
				placed.size = match frame {
					Ok(frame) => Size::Known(match frame.take() {
						Some(frame) => {
							let mut muxer = rendition.muxer()?;
							let fragments = rendition.config.fragments();
							match first_frame(&rendition.container, fragments, placed.key, frame, Some(&mut muxer)) {
								Some(First::Media(opened)) => opened.size,
								_ => None,
							}
						}
						None => None,
					}),
					// The table named the group but the store can't read it.
					Err(err) => {
						tracing::warn!(track = %rendition.track(), group = placed.key, %err, "listing a segment whose keyframe can't be read as a gap");
						Size::Lost
					}
				};
			}
			for (seq, at, _) in &read {
				self.root
					.sizes
					.insert(&self.queued[(*seq - self.listed) as usize].held[*at]);
			}
			while self.queued.front().is_some_and(|queued| queued.unread == 0) {
				let queued = self.queued.pop_front().expect("checked above");
				self.listed += 1;
				self.list(queued)?;
			}
			if read.is_empty() {
				return Ok(match self.queued.len() < AHEAD {
					true => Poll::Ready(()),
					false => Poll::Pending,
				});
			}
		}
	}

	/// List a segment, split where its groups change config.
	fn list(&mut self, queued: Queued) -> Result<()> {
		let Queued {
			mut row,
			live,
			config,
			held,
			..
		} = queued;
		if held.is_empty() || held.iter().any(|placed| matches!(placed.size, Size::Lost)) {
			let first = super::super::nanos(row.pts);
			row.stop = true;
			row.complete = false;
			row.content = None;
			row.groups = Default::default();
			self.entries.push(Entry {
				row,
				config,
				first,
				live,
			});
			return Ok(());
		}
		let mut configs = Vec::with_capacity(held.len());
		for placed in &held {
			configs.push(self.resized(placed.config, &placed.size)?);
		}
		let mut starts: Vec<_> = (0..held.len())
			.filter(|at| *at == 0 || configs[*at] != configs[*at - 1])
			.collect();
		let split = starts.len() > 1;
		starts.push(held.len());
		let mut pts = row.pts;
		for part in starts.windows(2) {
			let (first, next) = (&held[part[0]], held.get(part[1]));
			let groups = &held[part[0]..part[1]];
			let mut part_row = row.clone();
			part_row.pts = pts;
			if part[0] > 0 {
				part_row.media = first.media;
			}
			if let Some(next) = next {
				let end = super::super::span(next.place).clamp(super::super::span(pts), row.end);
				part_row.end = end;
				part_row.content = Some(super::super::span(next.media));
				pts = if pts < next.place { next.place } else { pts };
			}
			part_row.duration = part_row.end.saturating_sub(super::super::span(part_row.pts));
			let config = configs[part[0]];
			let identity = first.source.broadcast.info().identity.as_ref();
			part_row.tag = self.configs[config].segment_tag(identity);
			let last = groups.last().map(|placed| placed.key);
			let line = u128::from(row.segment) * self.length;
			let short = |placed: &Placed| {
				// No group before one holding the segment's line belongs to it.
				placed.after || placed.before && super::super::nanos(placed.place) > line
			};
			if groups.iter().any(short) {
				// Another server may hold the groups missing here, and serve the segment whole.
				let tag = format!("{}/{}", part_row.tag, groups.len());
				part_row.tag = segments::cut(&tag, last, part_row.end).into();
			}
			if split {
				part_row.tag = segments::cut(&part_row.tag, last, part_row.end).into();
			}
			part_row.groups = match self.want {
				Want::Span(_) | Want::First(_) | Want::Last(_) => grid::Groups::one(first.key),
				Want::Slots(..) => grid::Groups::list(groups.iter().map(|placed| placed.key)),
			};
			let live = {
				let start = if part[0] == 0 { live.0 } else { part_row.pts };
				let end = next.map_or(live.1, |next| if next.place > start { next.place } else { start });
				(start, end)
			};
			if split && !self.want.holds(&part_row, live) {
				continue;
			}
			// The media before it already covers a part of no duration.
			if part_row.duration.is_zero() {
				part_row.stop = true;
				part_row.groups = Default::default();
			}
			self.entries.push(Entry {
				row: part_row,
				config,
				first: super::super::nanos(first.place),
				live,
			});
		}
		Ok(())
	}

	/// The config of a group under `config` whose keyframe declares `size`.
	fn resized(&mut self, config: usize, size: &Size) -> Result<usize> {
		let rendition = &self.configs[config];
		let (Size::Known(Some((width, height))), Config::Video(declared)) = (size, &rendition.config) else {
			return Ok(config);
		};
		if rendition.declared_size() == Some((*width, *height)) {
			return Ok(config);
		}
		let mut resized = declared.clone();
		resized.coded_width = Some(*width);
		resized.coded_height = Some(*height);
		let rendition = self.serving(&Config::Video(resized))?;
		self.config(rendition)
	}
}

/// The key of `track` at `nanos`, rounded down.
pub(super) fn key(nanos: u128, scale: Timescale) -> u64 {
	let key = nanos.saturating_mul(u128::from(u64::from(scale))) / 1_000_000_000;
	// The largest timestamp.
	u64::try_from(key).unwrap_or(u64::MAX).min((1 << 61) - 1)
}

/// Where the group keyed `key` starts, in nanoseconds.
fn time(key: u64, scale: Timescale) -> u128 {
	u128::from(key) * 1_000_000_000 / u128::from(u64::from(scale))
}

/// What a read that ended means for its run.
enum Ended {
	/// Read on with another reader.
	Again,
	/// Every group was read, but the ones after the last are missing up to where the track ends.
	Lost(Option<u64>),
}

impl Run {
	fn new(scan: &Scan, era: usize, config: usize) -> Result<Self> {
		let lead = scan.configs[config].clone();
		let binding = lead.authorize()?;
		// A key and its first header place a group to its segment whatever contains its media.
		let headers = matches!(scan.want, Want::First(_) | Want::Last(_)) || index::by_headers(lead.config.container());
		Ok(Self {
			era,
			lead,
			binding,
			source: None,
			scale: Timescale::MILLI,
			headers,
			live: None,
			edge: None,
			at: match era {
				0 => scan.anchor(),
				era => Some(scan.eras[era].from),
			},
			back: LEAD,
			to: scan.target(),
			ahead: LEAD,
			anchored: false,
			reader: None,
			replayed: false,
			resumed: None,
			last: None,
			passed: None,
			latest: None,
			unread: false,
			spacing: None,
			quiet: kio::clock::sleep(QUIET),
			step: Step::Track,
		})
	}

	fn poll(&mut self, scan: &mut Scan, waiter: &kio::Waiter) -> Poll<Result<Ran>> {
		match &mut self.step {
			Step::Track => {
				let source = ready!(self.lead.media.poll_group_track(&self.binding, waiter, true))?;
				let Some(source) = source else {
					// A track the catalog moved to without publishing it holds nothing to list, unless
					// the broadcast goes on and it is yet to come.
					if self.era == 0 || scan.next_run(self).is_some() {
						return Poll::Ready(Ok(Ran::Over));
					}
					if scan.root.fanout.poll_finished(waiter).is_pending() {
						return Poll::Ready(Ok(Ran::Edge));
					}
					// So the segment the run before left open is the last.
					let slots = (scan.grid).finish(Some(super::super::timestamp(scan.reached)), None);
					scan.close(slots)?;
					return Poll::Ready(Ok(Ran::Over));
				};
				let info = ready!(source.track.info().into_inner().poll_ok(waiter))?;
				let Some(scale) = info.timescale else {
					return Poll::Ready(Err(Error::UntimedTrack {
						track: self.lead.track().to_string(),
					}));
				};
				self.scale = scale;
				self.step = match source.broadcast.meta(source.track.name()) {
					Ok(meta) => {
						let newest = track::Range::from(track::Start::Live {
							min: None,
							max: Some(Duration::ZERO),
						});
						let subscription = track::Subscription::default().with_ranges([newest]);
						Step::Live(meta.unmetered().subscribe(subscription).into_inner())
					}
					// End refuses fresh lookups, but the payload copy can still drain.
					Err(_) if source.broadcast.is_closed() => {
						self.headers = false;
						Step::Open
					}
					Err(err) => return Poll::Ready(Err(err.into())),
				};
				self.source = Some(Arc::new(source));
			}
			Step::Live(subscribing) => {
				self.live = Some(ready!(subscribing.poll_ok(waiter))?.ordered());
				self.step = Step::Largest;
			}
			Step::Largest => {
				let live = self.live.as_mut().expect("subscribed above");
				self.edge = ready!(live.poll_largest(waiter)).map(|largest| largest.group);
				scan.edge = self.edge.map(|edge| time(edge, self.scale));
				// A start past everything published would wait for the publisher.
				if let (Some(edge), Some(at)) = (self.edge, &mut self.at) {
					*at = time(edge, self.scale).min(*at);
				}
				self.step = Step::Open;
			}
			Step::Open => {
				// Which configs, and so which tracks, the groups read next belong to.
				ready!(scan.poll_catalog(waiter, self.to))?;
				let start = (self.at).map_or(track::Start::Oldest, |at| track::Start::Time(key(at, self.scale)));
				let range = track::Range::from(start)
					.with_end(self.to.map(|to| key(to, self.scale)))
					.with_order(track::Order::Ascending);
				let subscription = track::Subscription::default().with_ranges([range]);
				let source = self.source.as_ref().expect("opened above");
				let opening = index::Opening::new(&source.broadcast, source.track.clone(), self.headers, subscription)?;
				self.replayed = false;
				self.resumed = self.last.map(|last| last.start);
				self.step = Step::Opening(opening);
			}
			Step::Opening(opening) => match ready!(opening.poll(waiter)) {
				Ok(reader) => {
					self.reader = Some(reader);
					self.step = Step::Next;
				}
				Err(err) => return self.end(scan, waiter, Some(err)),
			},
			Step::Next => {
				let item = match self.reader.as_mut().expect("opened above").poll_next_item(waiter) {
					Poll::Ready(Ok(Some(item))) => item,
					Poll::Ready(Ok(None)) => return self.end(scan, waiter, None),
					Poll::Ready(Err(err)) => return self.end(scan, waiter, Some(err)),
					Poll::Pending => return self.parked(scan, waiter, self.passed),
				};
				let group = match item {
					index::Item::Group(group) => group,
					// Whether anything is missing there is judged once the next group arrives.
					index::Item::Gap { range, .. } => {
						self.passed = self.passed.max(range.end.checked_sub(1));
						return Poll::Ready(Ok(Ran::On));
					}
				};
				let start = group.start();
				self.passed = self.passed.max(Some(start));
				if let Some(last) = self.last
					&& start <= last.start
				{
					self.replayed |= start == last.start;
					return Poll::Ready(Ok(Ran::On));
				}
				let at = time(start, self.scale);
				if !self.anchored {
					// It starts past the time asked for, so what preceded it is unknown.
					if self.era == 0 && self.at.is_some_and(|asked| at > asked) {
						self.step_back(scan);
						return Poll::Ready(Ok(Ran::On));
					}
					self.anchored = true;
					scan.started |= self.at.is_some();
				}
				if let Some(next) = scan.next_run(self)
					&& at >= scan.eras[next].from
				{
					return Poll::Ready(Ok(Ran::Over));
				}
				// It started while the run before still had media, on a track it had yet to switch to. A
				// catalog update may trail the first group it describes, which then has no other copy.
				if self.era > 0 && at < scan.eras[self.era].from.min(scan.reached) {
					return Poll::Ready(Ok(Ran::On));
				}
				scan.groups += 1;
				if scan.groups > MAX_GROUPS {
					return Poll::Ready(Err(Error::RangeTooLong));
				}
				self.join(scan, start)?;
				self.step = Step::First(group);
			}
			Step::First(group) => {
				let start = group.start();
				let first = match group {
					index::Group::Payload(group) => match group.poll_read_frame(waiter) {
						Poll::Pending => return self.parked(scan, waiter, Some(start)),
						Poll::Ready(Ok(Some(frame))) => {
							// The payload is in hand, so the size needs no probe of its own.
							let config = &scan.configs[scan.config_in(self, time(start, self.scale))];
							let mut muxer = config.resizes().then(|| config.muxer()).transpose()?;
							let fragments = self.lead.config.fragments();
							first_frame(&self.lead.container, fragments, start, frame, muxer.as_mut())
						}
						Poll::Ready(Ok(None) | Err(_)) => None,
					},
					// A reader joining mid-group has no keyframe or discontinuity to place.
					index::Group::Headers(group) if group.index() != 0 => None,
					index::Group::Headers(group) => {
						let first = match group.poll_next_header(waiter) {
							Poll::Pending => return self.parked(scan, waiter, Some(start)),
							Poll::Ready(first) => first.ok().flatten(),
						};
						match first.and_then(|first| index::Candidate::new(group.clone(), first.timestamp)) {
							Some(candidate) if matches!(scan.want, Want::First(_) | Want::Last(_)) => {
								Some(candidate.media(None))
							}
							Some(candidate) => {
								self.step = Step::Candidate(candidate);
								return Poll::Ready(Ok(Ran::On));
							}
							None => None,
						}
					}
				};
				let Step::First(group) = std::mem::replace(&mut self.step, Step::Next) else {
					unreachable!("reading the first frame");
				};
				self.first(scan, group, first)?;
			}
			Step::Candidate(candidate) => {
				let start = candidate.group().start;
				let first = match candidate.poll(waiter) {
					Poll::Pending => return self.parked(scan, waiter, Some(start)),
					// As live, it stays in its segment, whose request then refuses.
					Poll::Ready(Err(_)) => candidate.media(None),
					Poll::Ready(Ok(first)) => first,
				};
				let group = index::Group::Headers(candidate.group().clone());
				// The live index reads this config's payloads, so it lists a lone frame that isn't empty.
				if matches!(first, First::Marker(_)) && self.lead.resizes() {
					scan.count_probes(1)?;
					let source = self.source.as_ref().expect("opened above");
					let probe = scan.root.probe_first(&source.track, start, "marker");
					let Step::Candidate(candidate) = std::mem::replace(&mut self.step, Step::Next) else {
						unreachable!("reading a candidate");
					};
					self.step = Step::Marker(probe, candidate);
					return Poll::Ready(Ok(Ran::On));
				}
				self.first(scan, group, Some(first))?;
			}
			Step::Marker(probe, candidate) => {
				let group = candidate.group().clone();
				let first = match ready!(probe.poll_first(waiter)) {
					Ok(frame) => frame.and_then(|frame| {
						let fragments = self.lead.config.fragments();
						first_frame(&self.lead.container, fragments, group.start, frame, None)
					}),
					Err(_) => Some(candidate.media(None)),
				};
				self.first(scan, index::Group::Headers(group), first)?;
			}
			Step::Body => {
				let Some((group, _, reach)) = &mut self.latest else {
					self.step = Step::Next;
					return Poll::Ready(Ok(Ran::On));
				};
				let start = Some(group.start());
				while self.unread && scan.grid.pending() {
					let newest =
						match group.poll_reach(waiter, &self.lead.container, self.lead.config.fragments(), reach) {
							Poll::Pending => return self.parked(scan, waiter, start),
							Poll::Ready(Ok(Some(frames))) => frames.newest,
							Poll::Ready(Ok(None) | Err(_)) => {
								self.unread = false;
								break;
							}
						};
					let slots = scan.grid.reach(newest);
					scan.close(slots)?;
				}
				let end = match group.poll_end(waiter) {
					Poll::Pending => return self.parked(scan, waiter, start),
					Poll::Ready(end) => end,
				};
				self.step = Step::Next;
				match end {
					Ok(end) => {
						let last = self.last.as_mut().expect("read above");
						last.end = end;
						if let Some(end) = end.and_then(|end| Timestamp::new(end, self.scale).ok()) {
							let slots = scan.grid.end(end);
							scan.close(slots)?;
						}
					}
					// Cut short, it can't be served, nor can the segment holding it.
					Err(_) => {
						self.latest = None;
						scan.break_continuity()?;
					}
				}
			}
			Step::Tail(fetch) => {
				self.step = match ready!(kio::Task::poll(fetch, waiter)) {
					Ok(group) => Step::End(group, Reach::default()),
					Err(err) => {
						tracing::warn!(track = %self.lead.track(), %err, "listing a last segment that can't be read as a gap");
						scan.break_continuity()?;
						return Poll::Ready(Ok(Ran::Over));
					}
				};
			}
			Step::End(group, reach) => {
				loop {
					match ready!(group.poll_read_frame(waiter)) {
						Ok(Some(frame)) => {
							if let Ok(decoded) = moq_mux::container::Container::decode(&*self.lead.container, frame) {
								reach.add(decoded);
							}
						}
						Ok(None) => break,
						Err(err) => {
							tracing::warn!(track = %self.lead.track(), %err, "listing a last segment that can't be read as a gap");
							scan.break_continuity()?;
							return Poll::Ready(Ok(Ran::Over));
						}
					}
				}
				let (reach, end) = std::mem::take(reach).finish(self.spacing, self.lead.interval);
				let slots = scan.grid.finish(reach, end);
				scan.close(slots)?;
				return Poll::Ready(Ok(Ran::Over));
			}
		}
		Poll::Ready(Ok(Ran::On))
	}

	/// Settle what the group starting at `start` says of the one before it.
	fn join(&mut self, scan: &mut Scan, start: u64) -> Result<()> {
		// A run continues the one before: the two tracks' keys can't say otherwise.
		let Some(last) = self.last else {
			return Ok(());
		};
		if self.hole(start) {
			scan.miss();
		}
		if let Some(end) = last.end
			&& end < start
			&& scan.grid.pending()
			&& let Ok(end) = Timestamp::new(end, self.scale)
		{
			let slots = scan.grid.stop(end);
			scan.close(slots)?;
		}
		Ok(())
	}

	/// Whether groups are missing between the last one and `next`: keys not declared skipped.
	///
	/// Its publisher may have skipped them without the recording saying so, or the store can't read
	/// them. A gap reported there doesn't say which: a relay reports either as not found.
	fn hole(&self, next: u64) -> bool {
		let (Some(last), Some(reader)) = (self.last, &self.reader) else {
			return false;
		};
		let hole = (last.start + 1).max(last.end.unwrap_or(0))..next;
		!hole.is_empty() && !reader.is_skipped(hole)
	}

	/// Place a group by its first frame.
	fn first(&mut self, scan: &mut Scan, group: index::Group, first: Option<First>) -> Result<()> {
		let start = group.start();
		self.step = Step::Body;
		let Some(first) = first else {
			// Without `last` moving past it, its key reads as missing.
			tracing::warn!(track = %self.lead.track(), group = start, "skipping a group without a timed first frame");
			self.step = Step::Next;
			return Ok(());
		};
		let slots = match first {
			First::Marker(at) => {
				self.latest = None;
				self.step = Step::Next;
				scan.grid.stop(at)
			}
			First::Media(opened) => {
				let Opened {
					place,
					media,
					frames,
					reach,
					size,
					..
				} = *opened;
				if let Some((_, previous, _)) = &self.latest {
					self.spacing = (media.checked_sub(*previous).ok())
						.map(super::super::span)
						.or(self.spacing);
				}
				let resizes = scan.configs[scan.config_in(self, super::super::nanos(place))].resizes();
				let size = match &group {
					index::Group::Headers(..) if resizes && !matches!(scan.want, Want::First(_) | Want::Last(_)) => {
						Size::Unread
					}
					index::Group::Payload(..) if resizes => {
						scan.count_probes(1)?;
						Size::Known(size)
					}
					_ => Size::Known(None),
				};
				let mut slots = scan.place(self, start, place, media, size);
				slots.extend(scan.grid.reach(frames.newest));
				self.latest = Some((group, media, reach));
				self.unread = true;
				slots
			}
		};
		self.last = Some(Last { start, end: None });
		scan.close(slots)
	}

	/// Look further back for the group before the first one wanted.
	fn step_back(&mut self, scan: &Scan) {
		let back = u128::from(self.back).saturating_mul(scan.length);
		self.at = (self.at.unwrap_or(0).checked_sub(back)).filter(|at| *at > 0);
		self.back = self.back.saturating_mul(2);
		self.passed = None;
		self.step = Step::Open;
	}

	/// Read further past the range for the groups that close its last segment.
	fn read_past(&mut self, scan: &Scan) {
		self.to = self.to.map(|to| {
			let ahead = u128::from(self.ahead).saturating_mul(scan.length);
			to.saturating_add(ahead)
		});
		self.ahead = self.ahead.saturating_mul(2);
		self.step = Step::Open;
	}

	/// A read of the group keyed `at`, or past it, is pending. That is the publisher yet to go on
	/// when nothing newer is published, unless the track ended: the rest is then on its way.
	fn parked(&mut self, scan: &Scan, waiter: &kio::Waiter, at: Option<u64>) -> Poll<Result<Ran>> {
		let reader = self.reader.as_mut().expect("reading");
		if self.edge.is_none() || at < self.edge || reader.poll_finished(waiter).is_ready() {
			return Poll::Pending;
		}
		Poll::Ready(Ok(match scan.next_run(self) {
			// The catalog moved on from this track, so the publisher may never end it.
			Some(_) => Ran::Over,
			None => Ran::Edge,
		}))
	}

	/// The reader ended, or failed with `err`.
	fn end(&mut self, scan: &mut Scan, waiter: &kio::Waiter, err: Option<moq_net::Error>) -> Poll<Result<Ran>> {
		match self.ended(scan, waiter, err)? {
			Ended::Again => return Poll::Ready(Ok(Ran::On)),
			Ended::Lost(Some(end)) => {
				tracing::warn!(track = %self.lead.track(), "listing a recording's missing end as a gap");
				scan.miss();
				// The last group started below the end, so it fills the slot it started in. Placing one
				// there spans every slot up to it, all of them gaps.
				if let Ok(last) = Timestamp::new(end - 1, self.scale) {
					let content = (self.last.and_then(|last| last.end))
						.and_then(|end| Timestamp::new(end, self.scale).ok())
						.unwrap_or(last);
					let slots = scan.grid.stop(content);
					scan.close(slots)?;
					if scan.grid.open() != Some((super::super::nanos(last) / scan.length) as u64) {
						self.latest = None;
						let mut slots = scan.grid.group(scan.ordinal, last, last);
						slots.extend(scan.grid.stop(last));
						slots.extend(scan.grid.break_continuity());
						scan.ordinal += 1;
						scan.close(slots)?;
					}
				}
			}
			Ended::Lost(None) => {}
		}
		if scan.next_run(self).is_some() {
			return Poll::Ready(Ok(Ran::Over));
		}
		// That it ended is all there is to know.
		if matches!(scan.want, Want::Last(_)) {
			return Poll::Ready(Ok(Ran::Over));
		}
		// As live, a declared end times the last sample, else its payload does.
		let declared = (self.last.and_then(|last| last.end)).and_then(|end| Timestamp::new(end, self.scale).ok());
		self.step = match self.latest.take() {
			Some((index::Group::Headers(group), ..)) if declared.is_none() => {
				scan.count_probes(1)?;
				let source = self.source.as_ref().expect("opened above");
				Step::Tail(scan.root.probe(&source.track, group.start, "tail").into_inner())
			}
			Some((index::Group::Payload(group), _, reach)) if declared.is_none() || scan.grid.pending() => {
				Step::End(group, reach)
			}
			latest => {
				let slots = scan.grid.finish(None, declared.filter(|_| latest.is_some()));
				scan.close(slots)?;
				return Poll::Ready(Ok(Ran::Over));
			}
		};
		Poll::Ready(Ok(Ran::On))
	}

	fn ended(&mut self, scan: &mut Scan, waiter: &kio::Waiter, err: Option<moq_net::Error>) -> Result<Ended> {
		// Where the track ends, once it says.
		let finished = match self.reader.as_mut().map(|reader| reader.poll_finished(waiter)) {
			Some(Poll::Ready(Ok(end))) => Some(end.group),
			_ => None,
		};
		if !self.anchored {
			// The store may hold the group containing the start without being able to read it, and
			// nothing names the next. An older one leads to it.
			if self.at.is_some() {
				self.step_back(scan);
				return Ok(Ended::Again);
			}
			return match err {
				None => Ok(Ended::Lost(None)),
				// The oldest objects can't be read, so the first group that can is past the range.
				Some(_) if self.to.is_some_and(|to| Some(key(to, self.scale)) <= self.edge) => {
					self.read_past(scan);
					Ok(Ended::Again)
				}
				Some(err) => Err(err.into()),
			};
		}
		let last = self.last;
		let resume = last.map(|last| time_up(last.start, self.scale));
		if let Some(err) = err {
			// A finished track hands over every group it can read before saying it lacks some, and
			// a broken one stops anywhere. Reading on from the last group until nothing more can be
			// placed tells them apart.
			let Some(last) = last else {
				return Err(err.into());
			};
			if self.resumed != Some(last.start) {
				self.at = resume;
				self.step = Step::Open;
				return Ok(Ended::Again);
			}
			let Some(finished) = finished.filter(|_| self.replayed) else {
				return Err(err.into());
			};
			if self.to.is_none_or(|to| key(to, self.scale) >= finished) {
				return Ok(Ended::Lost(Some(finished).filter(|end| self.hole(*end))));
			}
		} else if self
			.to
			.is_none_or(|to| finished.is_some_and(|end| key(to, self.scale) >= end))
		{
			return Ok(Ended::Lost(finished.filter(|end| self.hole(*end))));
		}
		// The groups read don't close the last segment wanted.
		self.at = resume.or(self.at);
		self.read_past(scan);
		Ok(Ended::Again)
	}
}

/// The time whose [`key`] is `key`, in nanoseconds.
fn time_up(key: u64, scale: Timescale) -> u128 {
	(u128::from(key) * 1_000_000_000).div_ceil(u128::from(u64::from(scale)))
}

#[cfg(test)]
#[path = "vod_test.rs"]
mod test;
