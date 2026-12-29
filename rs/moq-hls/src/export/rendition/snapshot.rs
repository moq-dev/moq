//! Rendering the media playlist from the listed window.

use std::sync::Arc;
use std::task::{Poll, ready};
use std::time::Duration;

use super::super::playlist::{LowLatency, OpenSegment, Segment, Snapshot, recent};
use super::super::{Sources, segments};
use super::Rendition;
use super::init::LoadInit;
use crate::Result;

impl Rendition {
	/// The segments its predecessors still have open, each with its identity: the playlist keeps
	/// listing one until that predecessor lists or drops it.
	///
	/// Read before the rows, so a segment listed in between is found in either.
	fn inherited_opens(&self) -> Vec<(Arc<Rendition>, segments::Open)> {
		let open = |previous: Arc<Rendition>| {
			let window = previous.live.window();
			let open = window.open.filter(|_| !window.closed)?;
			Some((previous, open))
		};
		self.lineage().into_iter().filter_map(open).collect()
	}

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
		if self.live.poll_listed(waiter).is_ready() || self.poll_inherits(waiter).is_ready() {
			return Poll::Ready(());
		}
		Poll::Pending
	}

	/// Ready once a predecessor has segments this playlist lists.
	fn poll_inherits(&self, waiter: &kio::Waiter) -> Poll<()> {
		match (self.listed_lineage().iter()).any(|rendition| rendition.live.poll_rows(waiter).is_ready()) {
			true => Poll::Ready(()),
			false => Poll::Pending,
		}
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
		let resets = self.live.resets();
		let (mut snapshot, sources) = self.snapshot_as(run.generation.clone(), low_latency.is_some())?;
		if self.kind == super::Kind::Text {
			if snapshot.segments.is_empty() && (!snapshot.finished || self.live.unserved()) {
				return Ok(None);
			}
			return Ok(Some((super::super::render_text_media(&snapshot, query)?, sources)));
		}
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
		let playlist = super::super::render_media(&snapshot, &init, query)?;
		self.live.opened_at(snapshot.media_sequence, resets);
		Ok(Some((playlist, sources)))
	}

	/// Wait until the media playlist is servable, then render it: at least one segment is
	/// listed, the segments the track already held are too, a video playlist has one its broadcast's
	/// audio covers to open at, and the `EXT-X-MAP` init segment it names is built, so a player never
	/// loads a map that 404s. `None` when the init cannot be built yet.
	///
	/// Waits without bound for those segments; bounding it is the caller's policy, as is falling
	/// back to [`media_playlist`](Self::media_playlist) for what is listed so far. `query`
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
	pub(super) fn snapshot_as(&self, generation: Option<Arc<str>>, ll: bool) -> Result<(Snapshot, Sources)> {
		self.media.sync(&self.live);
		let mut window = self.live.window();
		if let Some(err) = self.failure(&window) {
			return Err(err);
		}
		let finished = window.ended;
		let has_open = ll && window.open.is_some();
		let opens = match ll && !finished {
			true => self.inherited_opens(),
			false => Vec::new(),
		};
		let inherited = self.playlist_rows(&mut window);
		// Collect only after trimming, once per owner, before the snapshot loses row ownership.
		let mut sources = Sources::default();
		for rows in inherited.chunk_by(|a, b| Arc::ptr_eq(&a.0, &b.0)) {
			rows[0].0.add_sources(&mut sources);
		}
		if !window.segments.is_empty() || (finished && inherited.is_empty()) || has_open {
			self.add_sources(&mut sources);
		}
		let inherited_open = {
			let last = window.segments.last().or(inherited.last().map(|(_, row)| row));
			let next = last.and_then(|row| row.segment.checked_add(1));
			opens.into_iter().find(|(_, open)| Some(open.segment) == next)
		};
		if let Some((owner, _)) = &inherited_open {
			owner.add_sources(&mut sources);
		}
		Ok((
			self.snapshot_from_window(inherited, window, finished, generation, ll, inherited_open),
			sources,
		))
	}

	/// Apply the same live edge and [opening](super::align) to init loading, source attribution and
	/// rendering.
	pub(super) fn playlist_rows(&self, window: &mut segments::Window) -> Vec<(Arc<Rendition>, segments::Row)> {
		let mut inherited = self.inherited(&window.segments);
		let own = &mut window.segments;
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
		let skip = self.uncovered(&inherited, window);
		let theirs = skip.min(inherited.len());
		inherited.drain(..theirs);
		window.segments.drain(..skip - theirs);
		if let Some(first) = window.segments.first() {
			window.sequence = first.segment;
			window.discontinuity = first.discontinuity;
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
		inherited_open: Option<(Arc<Rendition>, segments::Open)>,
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
		let rows: Vec<_> = rows.collect();
		// Parts stay listed for three target durations, half what a delta update never skips.
		let boundary = Duration::from_secs(self.target_duration.saturating_mul(3));
		let recent = recent(boundary, rows.iter().rev().map(|(_, row)| row.duration));
		let parts_from = match ll {
			true => rows.len() - recent,
			false => rows.len(),
		};
		let next = rows.last().and_then(|(_, row)| row.segment.checked_add(1));
		let leads = rows.is_empty();
		let segments = rows
			.into_iter()
			.enumerate()
			.map(|(index, (map, s))| {
				let discontinuity = previous.replace(s.discontinuity).is_some_and(|p| p != s.discontinuity);
				Segment {
					segment: s.segment,
					tag: s.tag.to_string(),
					map,
					duration: s.duration,
					gap: s.stop,
					discontinuity,
					program_date_time: self.wall_clock(s.media),
					parts: match index >= parts_from {
						true => s.parts.clone(),
						false => Vec::new(),
					},
				}
			})
			.collect();
		let own = window.open.map(|open| (None, open));
		let inherited = inherited_open.map(|(owner, open)| (Some(owner.inherited_map()), open));
		let open = own
			.into_iter()
			.chain(inherited)
			.find(|(_, open)| !finished && Some(open.segment) == next)
			// A predecessor's init that is not built can't be mapped yet.
			.filter(|(map, _)| map.as_deref() != Some(""))
			.map(|(map, open)| OpenSegment {
				segment: open.segment,
				tag: open.tag.to_string(),
				map,
				discontinuity: !leads && open.broken,
				parts: open.parts,
			});
		Snapshot {
			target_duration: self.target_duration,
			media_sequence,
			discontinuity_sequence,
			segments,
			finished,
			vod: false,
			generation,
			part_target: Some(self.part_target()),
			hold_back: None,
			open,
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
		if self.kind == super::Kind::Text {
			return match self.poll_resolved(waiter) {
				Poll::Ready(true) => Poll::Ready(()),
				Poll::Ready(false) | Poll::Pending => Poll::Pending,
			};
		}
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
		if self.live.unserved() && self.poll_inherits(waiter).is_pending() {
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
	/// Waiting for the watcher to list its backlog and a segment the audio covers, once the init is
	/// built: a caller that gives up on the rest can then render what is listed.
	Joining,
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
					if rendition.kind == super::Kind::Text {
						return Poll::Ready(rendition.render_playlist(query, low_latency));
					}
					// Build the inits the listed segments map. An inline-codec init needs a keyframe
					// group fetched first. Building it caches, so the player's follow-up GET of the
					// init is free.
					let mut window = rendition.live.window();
					let mut inherited = rendition.playlist_rows(&mut window);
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
						*self = Self::Joining;
					}
				}
				Self::Joining => {
					// The first segments listed are only the oldest of what the watcher joined on. A
					// player starting on those alone runs out before its next reload. A predecessor's
					// rows already hold a whole window.
					if rendition.poll_inherits(waiter).is_pending() {
						ready!(rendition.live.poll_joined(waiter));
						ready!(rendition.poll_opens(waiter));
						rendition.check()?;
					}
					// Cached, unless the publisher restarted meanwhile.
					*self = Self::Again(LoadInit::default());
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
