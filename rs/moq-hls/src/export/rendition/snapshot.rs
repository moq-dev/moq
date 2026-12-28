//! Rendering the media playlist and the DASH representation from the listed window.

use std::sync::Arc;
use std::task::{Poll, ready};
use std::time::Duration;

use super::super::playlist::{LowLatency, Segment, Snapshot};
use super::super::{Sources, mpd, segments};
use super::Rendition;
use super::config::{Config, TIMESCALE};
use super::init::LoadInit;
use crate::Result;

impl Rendition {
	/// Ready once the playlist is renderable or failed, i.e. once
	/// [`media_playlist`](Self::media_playlist) would return `Some` or an error: it lists a
	/// segment, or its media track ended, its media is denied, or its window failed. Bounding the
	/// wait is the caller's policy (the serve path wraps this in its own timeout).
	#[kio::wrapper]
	pub fn poll_playable(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.poll_media(waiter);
		if self.media.refusal().is_some() || self.media.is_minted() {
			return Poll::Ready(());
		}
		// A replacement's playlist lists its predecessors' segments until it has its own.
		if self.live.poll_listed(waiter).is_ready()
			|| self
				.listed_lineage()
				.iter()
				.any(|rendition| rendition.live.poll_rows(waiter).is_ready())
		{
			return Poll::Ready(());
		}
		Poll::Pending
	}

	/// Ready once the DASH [representation](Self::representation) lists a segment or this
	/// rendition fails, as [`poll_playable`](Self::poll_playable) does for the media playlist:
	/// this identity lists a segment of its own (or its media track ended), its media is denied,
	/// or its window failed. A predecessor's segments don't count: the DASH manifest lists none of
	/// them.
	#[cfg_attr(test, kio::wrapper)]
	pub(crate) fn poll_represented(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.poll_media(waiter);
		if self.media.refusal().is_some() || self.media.is_minted() {
			return Poll::Ready(());
		}
		self.live.poll_listed(waiter)
	}

	/// Render this rendition's media playlist from its current window, or `None` when there is
	/// nothing to serve yet (no segment, and the media track has not ended) -- a playlist with no
	/// segments confuses players, so a server should treat `None` as "not ready" rather than
	/// serve it.
	///
	/// Fails with [`MediaFailed`](crate::Error::MediaFailed) once this rendition's media track
	/// failed, or [`CatalogFailed`](crate::Error::CatalogFailed) once the catalog did, rather
	/// than ending a truncated playlist with `EXT-X-ENDLIST`. A server should answer that with an
	/// uncacheable error.
	///
	/// A denied referenced broadcast propagates the underlying authorization error; it is
	/// not missing media. The HTTP server answers it with 403 and no-store.
	///
	/// The playlist names each init segment by a hash of the bytes, so it is also `None` until
	/// the init of every listed segment is known. An inline-parameter-set codec (no catalog `description`) only learns
	/// it from media: await [`init`](Self::init) first.
	///
	/// `query` is an optional query string (without the leading `?`, e.g. `jwt=<token>`)
	/// appended to every child URL (the init map and each segment), so a stock player that does
	/// not replay request headers still carries a credential on its follow-up requests. It is an
	/// argument rather than a [`Config`](super::super::Config) field because one broadcaster fans out
	/// to viewers holding different tokens.
	pub fn media_playlist(&self, query: Option<&str>) -> Result<Option<String>> {
		Ok(self.media_playlist_with_sources(query)?.map(|(body, _)| body))
	}

	/// [`media_playlist`](Self::media_playlist) and the sources from the same window snapshot.
	pub(crate) fn media_playlist_with_sources(&self, query: Option<&str>) -> Result<Option<(String, Sources)>> {
		self.render_playlist(query, None)
	}

	pub(crate) fn render_playlist(
		&self,
		query: Option<&str>,
		low_latency: Option<LowLatency>,
	) -> Result<Option<(String, Sources)>> {
		if self.is_minted() {
			return Ok(None);
		}
		// Read the run before the rows (see `restart`).
		let run = self.run();
		let (mut snapshot, sources) = self.snapshot_as(run.generation.clone(), low_latency.is_some())?;
		snapshot.hold_back = low_latency.map(|ll| ll.hold_back);
		snapshot.skip &= low_latency.is_some_and(|ll| ll.skip);
		if low_latency.is_none() {
			// A recorder and the synchronous library API never start or advertise HTTP reloads.
			snapshot.part_target = None;
			snapshot.open = None;
		}
		if snapshot.part_target.is_none() {
			snapshot.open = None;
		}
		if snapshot.open.is_none() && !snapshot.finished {
			while snapshot
				.segments
				.last()
				.is_some_and(|segment| segment.gap && segment.duration.is_zero())
			{
				snapshot.segments.pop();
			}
		}
		// A live playlist must contain a complete segment before exposing its open parts.
		// Players that do not load parts otherwise receive a 200 playlist with no EXTINF.
		if low_latency.is_some() && snapshot.segments.is_empty() && snapshot.open.is_some() && !snapshot.finished {
			return Ok(None);
		}
		if snapshot.segments.is_empty() && snapshot.open.is_none() && (!snapshot.finished || self.live.unserved()) {
			return Ok(None);
		}
		// A predecessor's segment maps its own init, `""` while that is not built.
		if snapshot.segments.iter().any(|s| s.map.as_deref() == Some("")) {
			return Ok(None);
		}
		// Nothing maps this identity's init until it lists a segment of its own, and an inline
		// codec builds it only from that segment.
		// Keep serving complete inherited rows while a replacement's first own init is building.
		// The open row will return with its own map once that init is cached.
		if snapshot.segments.iter().any(|segment| segment.map.is_some())
			&& snapshot.open.as_ref().is_some_and(|open| open.map.is_none())
			&& self.built_init(&run).is_none()
		{
			snapshot.open = None;
		}
		let mapped = snapshot.segments.is_empty()
			|| snapshot.segments.iter().any(|s| s.map.is_none())
			|| snapshot.open.as_ref().is_some_and(|open| open.map.is_none());
		let init = match mapped {
			true => match self.built_init(&run) {
				Some(init) => init.hash.clone(),
				None => return Ok(None),
			},
			false => String::new(),
		};
		Ok(Some((super::super::render_media(&snapshot, &init, query)?, sources)))
	}

	/// Wait until the media playlist is servable, then render it: at least one segment is
	/// listed and the `EXT-X-MAP` init segment it names is built, so a player never loads a
	/// map that 404s. `None` when the init cannot be built yet.
	///
	/// Waits without bound for the first segment; bounding it is the caller's policy. `query`
	/// propagates exactly as in [`media_playlist`](Self::media_playlist).
	///
	/// A failed rendition or catalog fails it as in [`media_playlist`](Self::media_playlist).
	pub async fn playlist(&self, query: Option<&str>) -> Result<Option<String>> {
		Ok(self.playlist_with_sources(query).await?.map(|(body, _)| body))
	}

	/// [`playlist`](Self::playlist) and the sources from the rendered window.
	pub(crate) async fn playlist_with_sources(&self, query: Option<&str>) -> Result<Option<(String, Sources)>> {
		self.load_playlist(query, None).await
	}

	pub(crate) async fn load_playlist(
		&self,
		query: Option<&str>,
		low_latency: Option<LowLatency>,
	) -> Result<Option<(String, Sources)>> {
		let mut playlist = Playlist::Start;
		kio::wait(|waiter| playlist.poll(self, waiter, query, low_latency)).await
	}

	/// Snapshot the media playlist from the current window.
	#[cfg(test)]
	pub(crate) fn snapshot(&self) -> Snapshot {
		self.try_snapshot().expect("the rendition failed")
	}

	/// Snapshot the media playlist, or the error its rendition failed with.
	#[cfg(test)]
	pub(crate) fn try_snapshot(&self) -> Result<Snapshot> {
		self.snapshot_as(self.generation(), false).map(|(snapshot, _)| snapshot)
	}

	/// Snapshot the media playlist from the current window, labeled `generation`.
	fn snapshot_as(&self, generation: Option<Arc<str>>, ll: bool) -> Result<(Snapshot, Sources)> {
		self.media.sync(&self.live);
		let mut window = self.live.window();
		if let Some(err) = self.failure(&window) {
			return Err(err);
		}
		let finished = window.ended;
		#[cfg(feature = "server")]
		let has_open = ll && window.open.is_some();
		#[cfg(not(feature = "server"))]
		let has_open = false;
		#[cfg(feature = "server")]
		let opens = match ll && !finished {
			true => self.inherited_opens(),
			false => Vec::new(),
		};
		let inherited = self.playlist_rows(&mut window.segments);
		// Collect only after trimming, once per owner, before the snapshot loses row ownership.
		let mut sources = Sources::default();
		for rows in inherited.chunk_by(|a, b| Arc::ptr_eq(&a.0, &b.0)) {
			rows[0].0.add_sources(&mut sources);
		}
		if !window.segments.is_empty() || (finished && inherited.is_empty()) || has_open {
			self.add_sources(&mut sources);
		}
		#[cfg(feature = "server")]
		let inherited_open = {
			let last = window.segments.last().or(inherited.last().map(|(_, row)| row));
			let next = last.and_then(|row| row.segment.checked_add(1));
			opens.into_iter().find(|(_, open)| Some(open.segment) == next)
		};
		#[cfg(feature = "server")]
		if let Some((owner, _)) = &inherited_open {
			owner.add_sources(&mut sources);
		}
		Ok((
			self.snapshot_from_window(
				inherited,
				window,
				finished,
				generation,
				ll,
				#[cfg(feature = "server")]
				inherited_open,
			),
			sources,
		))
	}

	/// Apply the same live edge to init loading, source attribution and rendering.
	pub(super) fn playlist_rows(&self, own: &mut Vec<segments::Row>) -> Vec<(Arc<Rendition>, segments::Row)> {
		let mut inherited = self.inherited(own);
		// hls.js loads the last entry even when it has no duration. Keep covered slots out of the
		// rendered rows until the following segment lists.
		let covered = |row: &segments::Row| row.stop && row.duration.is_zero();
		while own.last().is_some_and(covered) {
			own.pop();
		}
		if own.is_empty() {
			while inherited.last().is_some_and(|(_, row)| covered(row)) {
				inherited.pop();
			}
		}
		inherited
	}

	/// The init its segments map once a replacement lists them, or `""` while that is not built.
	fn inherited_map(&self) -> String {
		self.built_init(&self.run())
			.map_or_else(String::new, |init| init.hash.clone())
	}

	/// The snapshot listing `inherited` (see [`inherited`](Self::inherited)), then `window`.
	///
	/// An inherited segment maps its identity's init, or `""` while that is not built, which
	/// [`media_playlist`](Self::media_playlist) refuses to render.
	fn snapshot_from_window(
		&self,
		inherited: Vec<(Arc<Rendition>, segments::Row)>,
		window: segments::Window,
		finished: bool,
		generation: Option<Arc<str>>,
		ll: bool,
		#[cfg(feature = "server")] inherited_open: Option<(Arc<Rendition>, segments::Open)>,
	) -> Snapshot {
		let media_sequence = inherited.first().map_or(window.sequence, |(_, row)| row.segment);
		let discontinuity_sequence = inherited
			.first()
			.map_or(window.discontinuity, |(_, row)| row.discontinuity);
		// While the first listed segment starts a discontinuity, its tag has slid into the sequence.
		// A player merging a delta update would keep that tag from its last playlist and count the
		// discontinuity twice, so it gets the full playlist until the segment slides out.
		let skip = inherited
			.first()
			.map(|(_, row)| row)
			.or(window.segments.first())
			.is_some_and(|row| !row.broken);
		let rows = inherited
			.iter()
			.map(|(rendition, row)| {
				// Cached once built, so this is a read for every row after the first.
				(Some(rendition.inherited_map()), row)
			})
			.chain(window.segments.iter().map(|row| (None, row)));
		let mut previous = None;
		#[cfg(feature = "server")]
		let index = self.parts.read().clone();
		#[cfg(feature = "server")]
		let index = if index.resets == window.resets {
			index
		} else {
			Arc::default()
		};
		#[cfg(feature = "server")]
		let mut rows: Vec<_> = rows.collect();
		#[cfg(not(feature = "server"))]
		let rows: Vec<_> = rows.collect();
		#[cfg(not(feature = "server"))]
		let _ = ll;
		// Do not publish a completed segment before its CMAF parts have finished cutting. A
		// subsequent playlist cannot add PART tags after the parent URI has appeared.
		#[cfg(feature = "server")]
		let mut popped = None;
		#[cfg(feature = "server")]
		if ll && !finished {
			while let Some((_, row)) = rows.last() {
				if row.stop && row.duration.is_zero() {
					let cutting = rows[..rows.len() - 1]
						.iter()
						.rev()
						.find(|(_, previous)| !previous.stop)
						.is_some_and(|(_, previous)| {
							index.is_listed_cutting(&generation, &previous.tag, previous.segment, &previous.groups)
						});
					if cutting {
						rows.pop();
						continue;
					}
				}
				if !row.stop && index.is_listed_cutting(&generation, &row.tag, row.segment, &row.groups) {
					popped = rows.pop();
					continue;
				}
				break;
			}
		}
		#[cfg(feature = "server")]
		let next = rows.last().and_then(|(_, row)| row.segment.checked_add(1));
		#[cfg(feature = "server")]
		let popped_open = popped.as_ref().and_then(|(map, row)| {
			(!finished
				&& rows
					.last()
					.is_none_or(|(_, previous)| previous.segment.checked_add(1) == Some(row.segment)))
			.then(|| {
				(
					map.clone(),
					(*row).clone(),
					rows.last()
						.is_some_and(|(_, previous)| previous.discontinuity != row.discontinuity),
				)
			})
		});
		#[cfg(feature = "server")]
		let leads = rows.is_empty();
		let segments = rows
			.into_iter()
			.map(|(map, s)| {
				let discontinuity = previous.replace(s.discontinuity).is_some_and(|p| p != s.discontinuity);
				Segment {
					segment: s.segment,
					tag: s.tag.to_string(),
					map,
					duration: s.duration,
					gap: s.stop,
					discontinuity,
					program_date_time: self.wall_clock(s.media),
					#[cfg(feature = "server")]
					parts: index.get(&generation, &s.tag, s.segment, &s.groups, true),
					#[cfg(not(feature = "server"))]
					parts: Vec::new(),
				}
			})
			.collect();
		#[cfg(feature = "server")]
		let open = if let Some((map, row, discontinuity)) = popped_open {
			(!index.is_unavailable(&generation, &row.tag, row.segment, &row.groups)).then(|| {
				super::super::playlist::OpenSegment {
					segment: row.segment,
					tag: row.tag.to_string(),
					map,
					discontinuity,
					parts: index.get(&generation, &row.tag, row.segment, &row.groups, false),
				}
			})
		} else {
			let own = window.open.map(|open| (None, open));
			let inherited = inherited_open.map(|(owner, open)| (Some(owner.inherited_map()), open));
			own.into_iter()
				.chain(inherited)
				.find(|(_, open)| Some(open.segment) == next)
				.filter(|(_, open)| {
					!finished && !index.is_unavailable(&generation, &open.tag, open.segment, &open.groups)
				})
				.map(|(map, open)| super::super::playlist::OpenSegment {
					segment: open.segment,
					tag: open.tag.to_string(),
					map,
					discontinuity: !leads && open.broken,
					parts: index.get(&generation, &open.tag, open.segment, &open.groups, false),
				})
		};
		// A predecessor's init that is not built can't be mapped yet.
		#[cfg(feature = "server")]
		let open = open.filter(|open| open.map.as_deref() != Some(""));
		Snapshot {
			target_duration: self.target_duration,
			media_sequence,
			discontinuity_sequence,
			segments,
			finished,
			vod: false,
			generation,
			part_target: self.part_target(),
			hold_back: None,
			#[cfg(feature = "server")]
			open,
			#[cfg(not(feature = "server"))]
			open: None,
			skip,
		}
	}

	/// Whether the multivariant playlist advertises this rendition, i.e. a player can start it.
	///
	/// Every segment starts at a group, and every group at a keyframe, so a rendition can start
	/// as soon as it lists anything.
	pub(crate) fn is_advertised(&self) -> bool {
		self.poll_advertised(&kio::Waiter::noop()).is_ready()
	}

	/// Poll until [`is_advertised`](Self::is_advertised), for the master route's long-poll.
	pub(crate) fn poll_advertised(&self, waiter: &kio::Waiter) -> Poll<()> {
		// A rendition whose media failed alone cannot make a usable master entry, whether it is
		// automatic or explicitly selectable.
		if self.failed_alone() {
			return Poll::Pending;
		}
		if !self.autoselect() {
			return match self.poll_resolved(waiter) {
				Poll::Ready(true) => Poll::Ready(()),
				Poll::Ready(false) | Poll::Pending => Poll::Pending,
			};
		}
		// Only a predecessor's segments could play.
		if self.live.unserved()
			&& !self
				.listed_lineage()
				.iter()
				.any(|rendition| rendition.live.poll_rows(waiter).is_ready())
		{
			return Poll::Pending;
		}
		self.poll_playable(waiter)
	}

	/// Whether only its live window failed, as when the store can't read the newest object of a
	/// recording: the rest may still list as a [`vod::Playlist`](super::vod::Playlist).
	pub(crate) fn is_recorded(&self) -> bool {
		self.fanout.failure().is_none()
			&& self.authorize().is_ok()
			&& self.poll_resolved(&kio::Waiter::noop()) == Poll::Ready(true)
			&& !self.is_minted()
	}

	/// This rendition's DASH representation: its master-level metadata plus its segments as
	/// `(t, d)` pairs in milliseconds (the row values verbatim, so `$Time$` addressing resolves
	/// exactly). `None` until the init is known, as for [`media_playlist`](Self::media_playlist),
	/// and failing like it. Also `None` while it lists a time past `u64::MAX` milliseconds, which
	/// `S@t` cannot carry: a coarse track timescale reaches that far, and HLS still serves it.
	pub(crate) fn representation(&self) -> Result<Option<mpd::Representation>> {
		// Read the run before the rows (see `restart`).
		let run = self.run();
		self.media.sync(&self.live);
		if self.media.is_minted() {
			return Ok(None);
		}
		let window = self.live.window();
		if let Some(err) = self.failure(&window) {
			return Err(err);
		}
		let Some(init) = self.built_init(&run) else {
			return Ok(None);
		};
		let ended = window.ended;
		let Some(segments) = window
			.segments
			.iter()
			.filter(|row| !row.stop)
			.map(|row| {
				// Timed by its media, as its `tfdt` is, from its first sample to where its content
				// ends: each end in whole milliseconds, so a contiguous next segment's `t` meets it.
				let t = u64::try_from(super::super::span(row.media).as_millis()).ok()?;
				let end = u64::try_from(row.content.unwrap_or(row.end).as_millis()).ok()?;
				Some((t, end.saturating_sub(t)))
			})
			// A zero-duration segment cannot be requested by DASH timing.
			.filter(|segment| segment.is_none_or(|(_, d)| d > 0))
			.collect::<Option<Vec<_>>>()
		else {
			return Ok(None);
		};
		let depth = match self.live.shortened() {
			// It lists less than the window for good, so only what it lists may be sought.
			true => segments.last().map_or(Duration::ZERO, |(t, d)| {
				Duration::from_millis(t.saturating_add(*d).saturating_sub(segments[0].0)).min(self.fanout.window)
			}),
			false => self.fanout.window,
		};
		let (framerate, sample_rate, channel_count) = match &self.config {
			Config::Video(_) => (self.metadata().framerate, None, None),
			Config::Audio(config) => (None, Some(config.sample_rate), Some(config.channel_count)),
		};
		let tag = self
			.segment_tag(self.media.source().and_then(|source| source.identity).as_ref())
			.to_string();
		Ok(Some(mpd::Representation {
			name: self.name.clone(),
			kind: self.kind,
			bandwidth: self.bandwidth(),
			codec: self.codec.clone(),
			width: self.width,
			height: self.height,
			framerate,
			sample_rate,
			channel_count,
			timescale: TIMESCALE,
			segments,
			ended,
			depth,
			tag,
			init: init.hash.clone(),
			generation: run.generation.clone(),
		}))
	}
}

/// Renders a media playlist once it is servable; see [`Rendition::playlist`].
enum Playlist {
	Start,
	Playable,
	/// Building the init of each inherited identity in turn, then this identity's own.
	Inits {
		inherited: Vec<Arc<Rendition>>,
		/// This identity's own init is mapped only once it lists a segment (see `media_playlist`).
		mapped: bool,
		load: LoadInit,
	},
	/// Building this identity's own init, which it mapped since the render was checked.
	Again(LoadInit),
	Done,
}

impl Playlist {
	fn poll(
		&mut self,
		rendition: &Rendition,
		waiter: &kio::Waiter,
		query: Option<&str>,
		low_latency: Option<LowLatency>,
	) -> Poll<Result<Option<(String, Sources)>>> {
		let result = ready!(self.poll_state(rendition, waiter, query, low_latency));
		*self = Self::Done;
		Poll::Ready(result)
	}

	fn poll_state(
		&mut self,
		rendition: &Rendition,
		waiter: &kio::Waiter,
		query: Option<&str>,
		low_latency: Option<LowLatency>,
	) -> Poll<Result<Option<(String, Sources)>>> {
		loop {
			match self {
				Self::Start => {
					// A denied reference is refused before anything else, so no other error masks it.
					rendition.authorize()?;
					if rendition.media.is_minted() {
						return Poll::Ready(Ok(None));
					}
					*self = Self::Playable;
				}
				Self::Playable => {
					ready!(rendition.poll_playable(waiter));
					// A failed media track may never supply the keyframe an inline init waits for.
					rendition.check()?;
					if rendition.media.is_minted() {
						return Poll::Ready(Ok(None));
					}
					// Build the inits the listed segments map. An inline-codec init needs a keyframe
					// group fetched first. Building it caches, so the player's follow-up GET of the
					// init is free.
					let mut window = rendition.live.window();
					let mut inherited = rendition.playlist_rows(&mut window.segments);
					inherited.dedup_by(|(a, _), (b, _)| Arc::ptr_eq(a, b));
					let mapped = !window.segments.is_empty() || inherited.is_empty();
					// Loaded in reverse, popping the oldest first.
					let inherited = inherited.into_iter().rev().map(|(rendition, _)| rendition).collect();
					*self = Self::Inits {
						inherited,
						mapped,
						load: LoadInit::default(),
					};
				}
				Self::Inits {
					inherited,
					mapped,
					load,
				} => {
					let loading = match inherited.last() {
						Some(previous) => &**previous,
						None if *mapped => rendition,
						None => {
							let rendered = rendition.render_playlist(query, low_latency)?;
							if rendered.is_some() {
								return Poll::Ready(Ok(rendered));
							}
							// It listed its first segment meanwhile.
							*self = Self::Again(LoadInit::default());
							continue;
						}
					};
					if ready!(load.poll(loading, waiter))?.is_none() {
						return Poll::Ready(Ok(None));
					}
					*load = LoadInit::default();
					if inherited.pop().is_none() {
						// This identity's own init, which it maps.
						return Poll::Ready(rendition.render_playlist(query, low_latency));
					}
				}
				Self::Again(load) => {
					if ready!(load.poll(rendition, waiter))?.is_none() {
						return Poll::Ready(Ok(None));
					}
					return Poll::Ready(rendition.render_playlist(query, low_latency));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				Self::Done => panic!("polled a finished playlist render"),
			}
		}
	}
}

/// How many leading rows of `segments` a jump in their numbering cuts off, looking only at the
/// first `inherited` rows and the one after them.
///
/// A media playlist numbers its rows from the first one's segment, so rows listed before a jump
/// would shift every later row's media sequence number once they slide out.
pub(super) fn broken(segments: &[u64], inherited: usize) -> usize {
	(1..segments.len().min(inherited + 1))
		.rev()
		.find(|&i| segments[i - 1].checked_add(1) != Some(segments[i]))
		.unwrap_or(0)
}
