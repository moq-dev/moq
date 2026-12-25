//! One rendition: playlists from its media groups on the broadcast's grid, and segments fetched on
//! demand.

mod index;
#[cfg(feature = "server")]
mod parts;
pub mod vod;

use kio::clock::Wall;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::task::{Poll, ready};
use std::time::Duration;

use bytes::Bytes;
use hang::catalog::{AudioConfig, Clock, Reference, VideoConfig};
use moq_mux::container::fmp4::Muxer;

use super::driver::Owner;
use super::playlist::{LowLatency, Segment, Snapshot};
use super::{Source, Sources, grid, mpd, renditions, segments};
use crate::Result;

/// Fallback advertised bitrates when the catalog doesn't carry one.
const DEFAULT_VIDEO_BITRATE: u64 = 2_000_000;
const DEFAULT_AUDIO_BITRATE: u64 = 128_000;

/// The fallback advertised bitrate for a rendition of this kind.
fn default_bandwidth(kind: Kind) -> u64 {
	match kind {
		Kind::Video => DEFAULT_VIDEO_BITRATE,
		Kind::Audio => DEFAULT_AUDIO_BITRATE,
	}
}

/// The fewest groups one segment request may fetch: see [`Rendition::max_groups`].
const MIN_SEGMENT_GROUPS: u64 = 1024;

/// The most groups one segment request ever fetches, whatever interval the catalog declares: see
/// [`Rendition::max_groups`]. 20 ms audio groups fill it in about 22 minutes.
pub(crate) const MAX_SEGMENT_GROUPS: u64 = 1 << 16;

/// DASH timelines are in milliseconds.
const TIMESCALE: u32 = 1000;

/// Whether a rendition carries video or audio.
///
/// Also the first URL path component of a rendition (`/{broadcast}/{kind}/{name}/...`),
/// so video and audio renditions that share a name don't collide.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Kind {
	/// A video rendition.
	Video,
	/// An audio rendition.
	Audio,
}

impl Kind {
	/// Parse a rendition URL path component.
	pub fn parse(value: &str) -> Option<Self> {
		match value {
			"video" => Some(Self::Video),
			"audio" => Some(Self::Audio),
			_ => None,
		}
	}

	/// The URL path component for this kind (`"video"` / `"audio"`).
	pub fn as_str(self) -> &'static str {
		match self {
			Kind::Video => "video",
			Kind::Audio => "audio",
		}
	}
}

/// How far behind the live edge a reader keeping up still asks for a group: a cursor's feed always,
/// and the media watcher once it caught up. A segment is listed only once a later one starts, so a
/// cursor keeping up fetches it at the live edge; the budget only has to cover a burst (a publisher
/// catching up) and a cursor that fell behind, which fetches anything older itself. The default zero
/// would deliver only the newest group of a burst.
const FEED_MAX_DELAY: Duration = Duration::from_secs(30);

/// Join with every group within `max` of the live edge, giving up on one further behind. Narrowing
/// `max` later keeps where it joined.
fn feed(max: Duration) -> moq_net::track::Subscription {
	let range = moq_net::track::Range::from(moq_net::track::Start::Live {
		min: None,
		max: Some(max),
	})
	.with_order(moq_net::track::Order::Ascending);
	moq_net::track::Subscription::default().with_ranges([range])
}

/// A built init segment, with the content hash that versions its URL (`init.{hash}.mp4`).
///
/// Hashing the bytes rather than a list of catalog fields covers every input that shapes the
/// init, and lets two edges serving the same rendition agree on the URL without coordinating.
struct Init {
	bytes: Bytes,
	hash: String,
}

impl Init {
	fn new(bytes: Bytes) -> Self {
		// 64 bits: the URL only has to tell apart the inits one rendition name ever carries.
		let hash = rind::digest::digest(&rind::digest::SHA256, &bytes).as_ref()[..8]
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect();
		Self { bytes, hash }
	}
}

/// The publisher run a rendition lists: the label its segment URLs carry and the init built
/// from its media. Read and replaced together, so a render never pairs one run's label with
/// another run's init.
#[derive(Clone, Default)]
struct Run {
	generation: Option<Arc<str>>,
	init: Option<Arc<Init>>,
	/// Bumped by every restart, so an init build that straddles one isn't cached for the new run.
	epoch: u64,
}

/// The rendition's normalized catalog config: what its [tag](segments::tag) hashes and every
/// [`Muxer`] it builds reads, so a segment URL names the same bytes on every edge, whenever the
/// edge built the rendition. Fields a publisher edits in place never reach the bytes.
#[derive(Clone)]
enum Config {
	Video(VideoConfig),
	Audio(AudioConfig),
}

/// The broadcast serving this rendition's media. A sibling that ends ends the rendition: it is
/// never rebound onto whatever serves the path next.
struct Media {
	catalog: Source,
	lazy: bool,
	named: bool,
	handle: Mutex<Handle>,
	track: String,
	/// The rendition reads another broadcast than the catalog's.
	sibling: bool,
}

struct Handle {
	binding: Arc<moq_mux::Binding>,
	/// The query pinning the track instance. Even an info query creates publisher demand, so a
	/// lazy rendition holds it only while serving media.
	capture: Capture,
}

/// A rendition's query on its track.
#[expect(clippy::large_enum_variant, reason = "one per rendition, held in place")]
enum Capture {
	/// Nothing asked yet, a lazy rendition released it, or the lookup failed: the next read
	/// looks the track up again.
	Idle,
	/// The query, through the binding, which follows a cold claim onto its job until it answers.
	Capturing {
		opening: moq_mux::binding::Open<Query>,
		/// The last query that failed, kept since End refuses any later lookup so reads of the
		/// track still see its failure.
		failed: Arc<Mutex<Option<(moq_net::broadcast::Consumer, moq_net::track::Resolving)>>>,
	},
	/// The query and the broadcast it answered on, pinning that track instance.
	Ready {
		broadcast: moq_net::broadcast::Consumer,
		resolving: moq_net::track::Resolving,
	},
}

/// Queries a track's info, answering with the query itself, which pins the instance.
struct Query {
	broadcast: moq_net::broadcast::Consumer,
	resolving: Option<moq_net::track::Resolving>,
	failed: Arc<Mutex<Option<(moq_net::broadcast::Consumer, moq_net::track::Resolving)>>>,
}

impl kio::Task for Query {
	type Output = moq_net::Result<moq_net::track::Resolving>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		let resolving = self.resolving.as_ref().expect("answers once");
		let answer = ready!(resolving.poll_ok(waiter));
		let resolving = self.resolving.take().expect("answers once");
		Poll::Ready(match answer {
			Ok(_) => Ok(resolving),
			Err(err) => {
				*self.failed.lock().expect("failed lock poisoned") = Some((self.broadcast.clone(), resolving));
				Err(err)
			}
		})
	}
}

impl Handle {
	/// Query track `name` through the binding, until it answers or fails. The lookup is made on
	/// the first poll: the query installs the identity, and reads pin to it through the query,
	/// since End may refuse any lookup made after this one. When `enforce_named` is set, any
	/// broadcast without a publisher-named (non-minted) identity is refused inside the opener
	/// before requesting the track, including across provisional-pin retries.
	fn poll_capture(&mut self, name: &str, enforce_named: bool, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.capture {
				Capture::Idle => {
					let failed = Arc::new(Mutex::new(None));
					let slot = failed.clone();
					let track = name.to_string();
					let opening = self
						.binding
						.open(move |broadcast| {
							// Clear any prior attempt's failure before looking up on a new pin, so
							// a refused lookup on the replacement never reuses the old broadcast's
							// failed query.
							*slot.lock().expect("failed lock poisoned") = None;
							if enforce_named
								&& !broadcast
									.info()
									.identity
									.as_ref()
									.is_some_and(|identity| !identity.is_minted())
							{
								return Err(moq_net::Error::Stream(moq_net::StreamError::NotFound).into());
							}
							let track = broadcast.track(&track)?;
							Ok(Query {
								broadcast: broadcast.clone(),
								resolving: Some(track.info().into_inner()),
								failed: slot.clone(),
							})
						})
						.into_inner();
					self.capture = Capture::Capturing { opening, failed };
				}
				Capture::Capturing { opening, failed } => {
					let result = ready!(opening.poll_ok(waiter));
					let failed = failed.lock().expect("failed lock poisoned").take();
					self.capture = match result {
						Ok((broadcast, resolving)) => Capture::Ready { broadcast, resolving },
						// The binding settled on the broadcast the query failed on, so reads go
						// through that query and see its failure, as any read of the track does.
						Err(_) => match failed {
							Some((broadcast, resolving)) => Capture::Ready { broadcast, resolving },
							// The lookup itself was refused: the next read tries again.
							None => {
								self.capture = Capture::Idle;
								return Poll::Ready(());
							}
						},
					};
				}
				Capture::Ready { .. } => return Poll::Ready(()),
			}
		}
	}
}

impl Media {
	fn bind(
		source: &moq_mux::Source,
		reference: &impl hang::catalog::Reference,
		track: &str,
		lazy: bool,
		named: bool,
	) -> moq_mux::Result<Self> {
		let rel = reference.broadcast();
		let mut handle = Handle {
			binding: Arc::new(source.bind(rel)?),
			capture: Capture::Idle,
		};
		let sibling = source.resolve_reference(rel) != source.resolve_reference(None);
		let enforce_named = named && sibling;
		if !lazy {
			// Ask for the track now: an eager rendition pins it as soon as it answers, while
			// `enforce_named` refuses minted siblings inside the opener before requesting a track.
			let _ = handle.poll_capture(track, enforce_named, &kio::Waiter::noop());
		}
		Ok(Self {
			catalog: Source::new(source.broadcast().info()),
			lazy,
			named,
			handle: Mutex::new(handle),
			track: track.to_string(),
			// `bind` already rejected an escaping reference, so both sides name a path.
			sibling,
		})
	}

	/// Whether incoming rows should be listed: not once the window stopped listing, as it does
	/// when the bound sibling ends.
	fn admits(&self, window: &segments::Producer) -> bool {
		self.sync(window);
		window.lists()
	}

	/// End the window when a bound sibling has ended; retain its rows and media for draining.
	fn sync(&self, window: &segments::Producer) -> Arc<moq_mux::Binding> {
		self.poll_sync(&kio::Waiter::noop(), window)
	}

	/// Register a sibling broadcast's close and retain its track before new lookups are refused.
	fn poll_sync(&self, waiter: &kio::Waiter, window: &segments::Producer) -> Arc<moq_mux::Binding> {
		let mut handle = self.handle.lock().expect("media lock poisoned");
		let enforce_named = self.sibling && self.named;
		if enforce_named
			&& matches!(
				handle.binding.poll_broadcast(waiter),
				Poll::Ready(Ok(ref broadcast)) if self.is_minted_sibling(broadcast)
			) {
			return handle.binding.clone();
		}
		if !self.lazy && handle.binding.poll_broadcast(waiter).is_ready() {
			let _ = handle.poll_capture(&self.track, enforce_named, waiter);
		}
		// The catalog watcher already owns the lifetime of its own broadcast. Only a
		// sibling can end independently and needs a close waiter per rendition.
		if !self.sibling {
			return handle.binding.clone();
		}
		// Closed for good: a cold claim's broadcast closing hands off to its job instead. Once
		// `Capture::Ready` holds a broadcast, watch that captured broadcast directly so a failed
		// query on a provisional binding still ends the rendition when its broadcast closes.
		let closed = match &handle.capture {
			Capture::Ready { broadcast, .. } => broadcast.poll_closed(waiter).is_ready(),
			_ => {
				matches!(handle.binding.poll_broadcast(waiter), Poll::Ready(Ok(_)))
					&& handle.binding.poll_closed(waiter).is_ready()
			}
		};
		if closed {
			// End and Restart both drain only the pinned identity. Looking its path up again
			// could serve a replacement under the old track's rows.
			window.end();
		}
		handle.binding.clone()
	}

	/// Whether `broadcast` is disallowed because this is a named-only export and `broadcast` is a
	/// sibling without a publisher-named (non-minted) identity.
	fn is_minted_sibling(&self, broadcast: &moq_net::broadcast::Consumer) -> bool {
		self.sibling
			&& self.named
			&& !broadcast
				.info()
				.identity
				.as_ref()
				.is_some_and(|identity| !identity.is_minted())
	}

	/// Opening the track settles the binding before it can list rows. The pin survives even
	/// when a lazy watcher releases its track or a replacement takes over the path.
	fn source(&self) -> Option<Source> {
		let handle = self.handle.lock().expect("media lock poisoned");
		match handle.binding.poll_broadcast(&kio::Waiter::noop()) {
			Poll::Ready(Ok(broadcast)) => Some(Source::new(broadcast.info())),
			_ => None,
		}
	}

	/// Whether this rendition's settled binding is a sibling broadcast without a publisher-named
	/// identity under `Config::named`.
	fn is_minted(&self) -> bool {
		let handle = self.handle.lock().expect("media lock poisoned");
		matches!(
			handle.binding.poll_broadcast(&kio::Waiter::noop()),
			Poll::Ready(Ok(broadcast)) if self.is_minted_sibling(&broadcast)
		)
	}

	/// The settled authorization refusal of this rendition's referenced broadcast.
	fn refusal(&self) -> Option<crate::Error> {
		let handle = self.handle.lock().expect("media lock poisoned");
		match handle.binding.poll_broadcast(&kio::Waiter::noop()) {
			Poll::Ready(Err(err @ moq_mux::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)))) => {
				Some(err.into())
			}
			_ => None,
		}
	}

	/// The media track handle on `binding`, with that bound broadcast so a fetch can tell a
	/// gone publisher from a live failure.
	///
	/// `binding` is the handle captured with the rows being served. Collecting the answer
	/// never looks the path up ad hoc: a same-path republish installs a new broadcast whose
	/// group numbering restarts, and those bytes must not be served under rows produced for
	/// the publisher it replaced.
	fn poll_track_or_refusal(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<(moq_net::broadcast::Consumer, moq_net::track::Consumer)>>> {
		let track = ready!(self.poll_track(binding, waiter));
		// The bind can be refused while this read waits. Preserve that exact identity's
		// authorization error; other failed or disconnected references stay missing.
		if track.is_none()
			&& let Poll::Ready(Err(
				err @ moq_mux::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)),
			)) = binding.poll_broadcast(&kio::Waiter::noop())
		{
			return Poll::Ready(Err(err.into()));
		}
		Poll::Ready(Ok(track))
	}

	fn poll_track(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
	) -> Poll<Option<(moq_net::broadcast::Consumer, moq_net::track::Consumer)>> {
		let Ok(broadcast) = std::task::ready!(binding.poll_broadcast(waiter)) else {
			return Poll::Ready(None);
		};
		if self.is_minted_sibling(&broadcast) {
			return Poll::Ready(None);
		}
		let mut handle = self.handle.lock().expect("media lock poisoned");
		ready!(handle.poll_capture(&self.track, self.sibling && self.named, waiter));
		Poll::Ready(match &handle.capture {
			Capture::Ready { broadcast, resolving } if !self.is_minted_sibling(broadcast) => {
				Some((broadcast.clone(), resolving.track()))
			}
			_ => None,
		})
	}

	/// Resolve the pinned track's addressing before constructing a media read.
	fn poll_group_track(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
		unmetered: bool,
	) -> Poll<Result<Option<GroupTrack>>> {
		let Some((broadcast, track)) = ready!(self.poll_track_or_refusal(binding, waiter))? else {
			return Poll::Ready(Ok(None));
		};
		let timed = match ready!(track.info().into_inner().poll_ok(waiter)) {
			Ok(info) => info.timescale.is_some(),
			Err(err) if is_unservable(&err, &broadcast) => return Poll::Ready(Ok(None)),
			Err(err) => return Poll::Ready(Err(err.into())),
		};
		Poll::Ready(Ok(Some(GroupTrack {
			broadcast,
			track: if unmetered { track.unmetered() } else { track },
			timed,
		})))
	}
}

/// Clear the video fields that don't change how the rendition decodes or is muxed, so a config
/// the publisher only re-measured or re-labelled compares equal to the one already being served.
///
/// A denylist rather than an allowlist on purpose: a field the catalog gains later counts as
/// decode-relevant until someone decides otherwise, so the failure mode is a needless rebuild
/// rather than serving an init segment that no longer describes the media.
fn normalize_video(config: &VideoConfig) -> VideoConfig {
	let mut config = config.clone();
	config.bitrate = None;
	config.jitter = None;
	config.delay = None;
	config.label = None;
	config.enabled = true;
	config.preference = 0;
	// A publisher may edit it in place. Nothing muxed reads it.
	config.framerate = None;
	config
}

/// The audio counterpart of [`normalize_video`].
fn normalize_audio(config: &AudioConfig) -> AudioConfig {
	let mut config = config.clone();
	config.bitrate = None;
	config.jitter = None;
	config.delay = None;
	config.label = None;
	config.lang = None;
	config.enabled = true;
	config
}

/// `EXT-X-TARGETDURATION` for segments `length` long: twice that, in whole seconds rounded up, and
/// at least one. That is twice the interval when a segment is one interval (maintainer,
/// 2026-11-03), and 2 s for 1 s segments of 20 ms audio groups.
///
/// A segment starts at the group containing its line, which can start up to one interval, at most
/// one length, before it, and ends where the next segment starts, at or before the next line, so a
/// segment of groups within the interval stays under twice the length, whatever shifts the GOP
/// phase: a join, a cut, a resize, or a live interval change. A gap runs from its line to the next
/// segment's start, which a resuming group past its own line puts under two lengths later. Only an
/// overrun, a group longer than the interval, can exceed it; one whose rounded `EXTINF` does is
/// listed anyway (see [`Rendition::overrun`]).
fn target_duration(length: Duration) -> u64 {
	let twice = length.saturating_mul(2);
	(twice.as_secs() + u64::from(twice.subsec_nanos() > 0)).max(1)
}

/// Round a decode step up to the next whole frame. Without a known frame cadence
/// (including variable-duration audio packets), the first cut fixes the target.
fn part_target(interval: Duration, rate: Option<f64>) -> Arc<Mutex<PartTarget>> {
	let mut target = PartTarget::AtLeast(Duration::ZERO);
	if let Some(rate) = rate.filter(|r| r.is_finite() && *r > 0.) {
		let step = grid::part_step(grid::segment_length(interval)).as_secs_f64();
		let parts = (step * rate).ceil().max(1.0);
		let duration_secs = ((parts + 1.0) / rate).min(parts / rate / 0.9);
		if let Ok(duration) = Duration::try_from_secs_f64(duration_secs) {
			target.fix(duration);
		}
	}
	Arc::new(Mutex::new(target))
}

/// The `EXT-X-PART-INF:PART-TARGET` of one playlist URI, which a replacement shares with its
/// predecessor (see [`Rendition::after`]).
#[derive(Clone, Copy)]
enum PartTarget {
	/// Nothing is cut or stated yet. A replacement declared at least this much for its own parts.
	AtLeast(Duration),
	/// Stated by the playlist, so it never changes.
	Fixed(Duration),
}

impl PartTarget {
	fn get(self) -> Option<Duration> {
		match self {
			Self::AtLeast(_) => None,
			Self::Fixed(target) => Some(target),
		}
	}

	/// Raise what a target not fixed yet will be at least.
	fn raise(&mut self, declared: Duration) {
		if let Self::AtLeast(floor) = self {
			*floor = declared.max(*floor);
		}
	}

	/// Fix the target to fit a part of `duration`, unless it is already fixed.
	fn fix(&mut self, duration: Duration) {
		if let Self::AtLeast(floor) = *self {
			*self = Self::Fixed(floor.max(duration));
		}
	}
}

/// Refuse a container whose groups have no defined place on the segment grid.
///
/// A CTS group could land by its successor's decode time or by a decoded frame's presentation
/// time, so where it went would depend on which arrived first.
fn gridded(container: &hang::catalog::Container) -> moq_mux::Result<()> {
	match container {
		hang::catalog::Container::Cts => Err(moq_mux::Error::UnsupportedContainer("cts".to_string())),
		_ => Ok(()),
	}
}

/// The segment [tag](segments::tag) of `track` numbered on a grid of `interval` by the grid's
/// [rules](grid::RULES) and muxed under the normalized `config`, hashing its catalog JSON, which
/// every edge encodes alike.
fn tag<T: serde::Serialize>(track: &str, interval: Duration, config: &T) -> Arc<str> {
	// It was parsed from catalog JSON, so it encodes back.
	let config = serde_json::to_vec(config).expect("a catalog config encodes as JSON");
	let track = format!("{track}@{}#{}", interval.as_nanos(), grid::RULES);
	Arc::from(segments::tag(&track, &config))
}

/// Where a retired rendition stops listing its segments, for its replacement to take over.
pub(crate) struct Handoff {
	/// The first segment it will not list. Every track of the broadcast numbers its segments on
	/// the same grid, so the replacement's segments continue the numbering.
	next: u64,
	/// Its `EXT-X-TARGETDURATION`, which a replacement serving the same playlist URI keeps.
	target_duration: u64,
	part_target: Arc<Mutex<PartTarget>>,
	/// The retired identity, whose lineage the replacement takes (see [`Rendition::after`]).
	retired: Arc<Rendition>,
	/// It lists or still waits to list a segment, which the replacement keeps listing.
	lists: bool,
}

/// The retired identities whose segments a rendition still serves, oldest first: those its playlist
/// lists ahead of its own, and those it dropped too recently for its players to be done with. Only
/// the newest identity owns any, so dropping it never recurses through them.
enum Lineage {
	Owned(Vec<Arc<Rendition>>),
	/// Replaced in turn: the replacement owns them, and requests in flight here still reach them.
	Replaced(Vec<Weak<Rendition>>),
}

impl Default for Lineage {
	fn default() -> Self {
		Self::Owned(Vec::new())
	}
}

impl Lineage {
	fn list(&self) -> Vec<Arc<Rendition>> {
		match self {
			Self::Owned(list) => list.clone(),
			Self::Replaced(list) => list.iter().filter_map(Weak::upgrade).collect(),
		}
	}

	/// Hand every identity to a replacement.
	fn take(&mut self) -> Vec<Arc<Rendition>> {
		let list = self.list();
		*self = Self::Replaced(list.iter().map(Arc::downgrade).collect());
		list
	}

	fn release(&mut self, released: &[Arc<Rendition>]) {
		let kept = |held: *const Rendition| !released.iter().any(|gone| std::ptr::eq(Arc::as_ptr(gone), held));
		match self {
			Self::Owned(list) => list.retain(|held| kept(Arc::as_ptr(held))),
			Self::Replaced(list) => list.retain(|held| kept(held.as_ptr())),
		}
	}
}

/// Which segments a rendition lists, shared by its media watcher and [`Rendition::retire`] so a
/// replacement starts exactly where a retired identity stops.
#[derive(Default)]
struct Claim {
	/// Segments numbered below this are a predecessor's (see [`Rendition::after`]).
	start: u64,
	/// A predecessor claimed segments, so the first one listed starts a discontinuity, even once
	/// none of theirs is left to list.
	broken: bool,
	/// The first segment this identity will not list: the one after its open segment, else the
	/// one after the newest it listed. Final once a retired identity's window closes.
	next: u64,
	/// The last listed end, including media credited past a grid line before a resize.
	covered: Option<moq_net::Timestamp>,
	/// Set by [`Rendition::retire`]: only the groups it had already read are listed.
	retired: bool,
	/// A segment waits on a later one to start before it is listed: one numbered from
	/// [`start`](Self::start), since those before it are skipped.
	pending: bool,
	/// The newest group this identity read from its track.
	seen: Option<u64>,
	/// Set by [`Rendition::retire`] to [`seen`](Self::seen), or to the group before a
	/// [`handover`](Rendition::handover): the groups this identity still lists are those up to it,
	/// and a replacement on the same track lists only groups past it.
	boundary: Option<u64>,
	/// Retired, where the replacement starts: the first group past the boundary.
	theirs_at: Option<At>,
	/// The oldest group no completed segment holds, and the open segment if one is: what a retire
	/// can still hand over.
	unplaced: Option<(u64, Option<u64>)>,
	/// The picture size the newest group declared in band.
	size: Option<(u32, u32)>,
	/// The newest group declaring a picture size other than the one before it: every later group
	/// read shares its size.
	resized: Option<Resize>,
}

/// A group whose keyframe changed the picture size in band.
#[derive(Clone, Copy)]
struct Resize {
	group: u64,
	at: At,
	size: (u32, u32),
}

/// Where a group goes on the grid, and where its first frame's media starts: they differ when its
/// start is below its keyframe.
#[derive(Clone, Copy, Debug)]
struct At {
	place: moq_net::Timestamp,
	media: moq_net::Timestamp,
}

/// What a rendition is advertised at, from its catalog config.
#[derive(Clone, Copy)]
enum Price {
	/// The catalog's bitrate: its encoder's ceiling, which nothing measured raises.
	Declared(u64),
	/// No bitrate declared: video at what its coded size typically costs, if known, else the kind's
	/// default, and never below the peak segment rate served (see [`Rendition::bandwidth`]).
	Estimated(Option<u64>),
}

/// Catalog hints that can change without replacing the media or its window.
pub(super) struct Metadata {
	price: Price,
	framerate: Option<f64>,
	enabled: bool,
	lang: Option<String>,
	label: Option<String>,
}

impl From<&AudioConfig> for Metadata {
	fn from(config: &AudioConfig) -> Self {
		Self {
			price: config.bitrate.map_or(Price::Estimated(None), Price::Declared),
			framerate: None,
			enabled: config.enabled,
			lang: config.lang.clone().filter(|lang| !lang.trim().is_empty()),
			label: config.label.clone().filter(|label| !label.trim().is_empty()),
		}
	}
}

impl From<&VideoConfig> for Metadata {
	fn from(config: &VideoConfig) -> Self {
		Self {
			// A sized rendition that declares no bitrate, such as a transcoder's copy of its
			// source, is advertised at what a typical encoder caps its size at, so it still ranks
			// above smaller rungs that declare theirs.
			price: match config.bitrate {
				Some(bitrate) => Price::Declared(bitrate),
				None => Price::Estimated(config.expected_bitrate()),
			},
			framerate: config.framerate,
			enabled: config.enabled,
			lang: None,
			label: config.label.clone().filter(|label| !label.trim().is_empty()),
		}
	}
}

/// A single HLS rendition: master-playlist metadata, its window over its media track's groups
/// numbered on the broadcast's grid (which renders its media playlist), and on-demand segment
/// fetching.
pub struct Rendition {
	/// The rendition's catalog ID, also its URL path component.
	pub name: String,
	/// Whether this rendition is video or audio.
	pub kind: Kind,
	metadata: RwLock<Metadata>,
	/// Coded width, for the master playlist `RESOLUTION` (video only).
	pub width: Option<u32>,
	/// Coded height, for the master playlist `RESOLUTION` (video only).
	pub height: Option<u32>,
	/// RFC 6381 codec string for the master playlist `CODECS` attribute.
	pub codec: String,

	config: Config,
	/// Resolves the broadcasts a config names, for the configs this rendition had before.
	source: moq_mux::Source,
	/// The container its media track carries, to decode a group's first frame.
	container: Arc<moq_mux::catalog::hang::Wire>,
	/// The catalog's `sync.interval`, which fixes [`segment`](Self::segment).
	interval: Duration,
	/// The segment length the grid numbers this rendition's segments on (see
	/// [`grid::segment_length`]).
	segment: Duration,
	/// Fixed `EXT-X-PART-INF:PART-TARGET` for this playlist URI.
	part_target: Arc<Mutex<PartTarget>>,
	/// The [tag](segments::tag) of the media track numbered on [`interval`](Self::interval)'s
	/// grid and muxed under this config, in every segment URL.
	tag: Arc<str>,
	/// `EXT-X-TARGETDURATION`, in whole seconds: twice the interval rounded up (see
	/// [`target_duration`]), or a predecessor's (see [`after`](Self::after)), until
	/// [`pin`](Self::pin) sets the one its playlist URI keeps while it stays in the catalog.
	target_duration: u64,
	/// Segments listed past the target duration, counted to rate-limit their warning.
	overruns: AtomicU64,
	/// The peak rate, in bits per second, of the whole segments this edge served, which floors an
	/// undeclared [`bandwidth`](Self::bandwidth); zero before any.
	served: AtomicU64,
	/// Payload group lookups made for indexing, apart from delivery to clients.
	pub(super) probes: AtomicU64,
	/// What [`vod`] scans read of its keyframes.
	sizes: vod::Sizes,
	/// The catalog's `sync.clock`: the wall anchor segment times map through. Absent when the
	/// publisher exposes none.
	clock: Option<Clock>,
	/// This rendition's window over its segments.
	live: Arc<segments::Producer>,
	/// The max age of its media track, once its info is known; `None` before, or without one.
	max_age: Mutex<Option<Duration>>,
	/// What every rendition of the broadcast shares: discontinuity counts and the run.
	fanout: Arc<renditions::Fanout>,
	/// Follows the media track's groups into [`live`](Self::live); ends when the rendition drops.
	watcher: Mutex<Watcher>,
	/// Which segments this identity lists. A channel so the media watcher wakes once a
	/// [`retire`](Self::retire) leaves no segment pending.
	claim: kio::Producer<Claim>,
	/// The retired identities this one replaced under the same playlist URI, whose segments its playlist
	/// still lists ahead of its own until the window slides past them (see [`after`](Self::after)).
	/// Each is released once it lists none, or by a restart.
	lineage: Mutex<Lineage>,
	/// The broadcast serving this rendition's media. A sibling is bound when the rendition is
	/// created, and ends the rendition when it ends. Shared with a background init build.
	media: Arc<Media>,
	/// The current publisher run: the embedder's label every segment URL carries (see
	/// [`Broadcaster::set_generation`](super::Broadcaster::set_generation)) and the init, built
	/// on first request. A catalog reconfigure rebuilds the whole rendition, while a new
	/// generation drops the init, since a restarted inline-codec publisher may carry new
	/// parameter sets under the same catalog. Shared state so a render can wait for the init.
	run: kio::Producer<Run>,
	/// Serializes init builds, so concurrent first requests fetch the keyframe group once. A
	/// background build (see [`start_init`](Self::start_init)) holds it for its whole run.
	building: Building,
	/// The background init build; ends when the rendition drops.
	build: Mutex<Option<Owner>>,
	/// Each segment being cut, by its run and first group, so concurrent requests for one segment
	/// share one group fetch and one cut. Weak, so the cut ends once nobody reads it.
	cuts: Mutex<HashMap<FetchKey, Weak<SharedCut>>>,
	/// The media watcher has placed the first live largest group for this reset.
	caught_up: Mutex<Option<u64>>,
	#[cfg(feature = "server")]
	parts: kio::Producer<Arc<parts::Index>>,
}

/// A segment's run, track tag, number, and first group: a restart or a reset window reuses tags
/// and numbers for other groups, whose requests must never join this fetch.
type FetchKey = (Option<Arc<str>>, Arc<str>, u64, Option<u64>);

#[derive(Default)]
struct Watcher {
	media: Option<Owner>,
	parts: Option<Owner>,
	idle: Option<Owner>,
	#[cfg(feature = "server")]
	requests: usize,

	stopped: bool,
}

/// Admits one init build at a time; the others wait for it.
#[derive(Clone, Default)]
struct Building(kio::Shared<bool>);

/// A held [`Building`], released on drop.
struct Built(kio::Shared<bool>);

impl Building {
	/// Hold it now, unless a build already does.
	fn try_hold(&self) -> Option<Built> {
		let mut held = self.0.lock();
		if *held {
			return None;
		}
		*held = true;
		Some(Built(self.0.clone()))
	}

	/// Hold it once no build does.
	fn poll_hold(&self, waiter: &kio::Waiter) -> Poll<Built> {
		let mut held = ready!(self.0.poll(waiter, |held| match **held {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}));
		*held = true;
		Poll::Ready(Built(self.0.clone()))
	}

	fn is_held(&self) -> bool {
		*self.0.read()
	}
}

impl Drop for Built {
	fn drop(&mut self) {
		*self.0.lock() = false;
	}
}

/// Keeps the part index and lazy media demanded for the whole response, including its first encode.
#[cfg(feature = "server")]
pub(crate) struct Demand(Option<Arc<Rendition>>);

#[cfg(feature = "server")]
impl Drop for Demand {
	fn drop(&mut self) {
		let Some(rendition) = self.0.take() else { return };
		let mut watcher = rendition.watcher.lock().expect("watcher lock poisoned");
		watcher.requests -= 1;
		if watcher.requests != 0 || watcher.stopped {
			return;
		}
		// RFC 8216 6.3.4 permits a reload after one target duration (half when unchanged).
		// Three target durations allow that reload and two more intervals of request latency.
		// Release also forgets the listed rows, so never before a live window would have evicted
		// every row the last response listed: the playlist window plus one target duration, since
		// eviction happens only as a later segment is listed. Start at completion, so an encode or
		// slow fetch never expires mid-request.
		let target = Duration::from_secs(rendition.target_duration());
		let duration = target
			.saturating_mul(3)
			.max(rendition.fanout.window.saturating_add(target));
		watcher.idle = Some(rendition.fanout.spawn(Idle {
			rendition: Arc::downgrade(&rendition),
			duration,
			sleep: None,
		}));
	}
}

/// Releases the index and any lazy media once the rendition went `duration` without a request.
#[cfg(feature = "server")]
struct Idle {
	rendition: Weak<Rendition>,
	duration: Duration,
	/// Started on the first poll.
	sleep: Option<kio::clock::Sleep>,
}

#[cfg(feature = "server")]
impl kio::Task for Idle {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		let duration = self.duration;
		let sleep = self.sleep.get_or_insert_with(|| kio::clock::sleep(duration));
		std::task::ready!(waiter.poll_future(std::pin::Pin::new(sleep)));
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(());
		};
		// Released below, but dropped after the claim: closing a predecessor's would nest the two.
		let _lineage = rendition.lineage();
		let mut claim = rendition.claim();
		let mut watcher = rendition.watcher.lock().expect("watcher lock poisoned");
		// A finished window keeps listing what it listed, inherited predecessor rows included,
		// and keeps its track pin: reads of its retained groups go through it, since a closed
		// sibling refuses any later lookup. Its finished watcher stays too, so no request follows
		// the ended track again.
		if watcher.requests != 0 {
			return Poll::Ready(());
		}
		watcher.parts.take();
		if rendition.live.finished() {
			return Poll::Ready(());
		}
		*rendition.parts.write_any() = Arc::default();
		if !rendition.media.lazy {
			return Poll::Ready(());
		}
		rendition.media.handle.lock().expect("media lock poisoned").capture = Capture::Idle;
		watcher.media.take();
		// A resumed watcher never rewrites already-addressed segments or lists a partial segment
		// it had open when the last player left.
		claim.start = claim.next;
		claim.broken = false;
		claim.pending = false;
		claim.unplaced = None;
		claim.seen = None;
		claim.size = None;
		claim.resized = None;
		if claim.retired {
			// A replacement waits for this window to close before reading its own track.
			// Stopping the watcher must finish that handover too.
			rendition.live.cut();
		} else {
			rendition.live.clear();
			claim.covered = None;
			*rendition.lineage_mut() = Lineage::default();
		}
		Poll::Ready(())
	}
}

impl Rendition {
	/// Whether `config` describes the same media this rendition is already serving, i.e. whether
	/// it decodes and muxes identically from the same track. Fields the publisher revises
	/// without touching the media (its bitrate, jitter, framerate, a label) are
	/// ignored here, and the bitrate and framerate are picked up by [`refresh`](Self::refresh)
	/// instead.
	pub(crate) fn matches_video(&self, config: &VideoConfig) -> bool {
		let Config::Video(current) = &self.config else {
			return false;
		};
		normalize_video(current) == normalize_video(config)
	}

	/// The audio counterpart of [`matches_video`](Self::matches_video).
	pub(crate) fn matches_audio(&self, config: &AudioConfig) -> bool {
		let Config::Audio(current) = &self.config else {
			return false;
		};
		normalize_audio(current) == normalize_audio(config)
	}

	/// Whether this rendition follows `previous` onto the same media track: the same track name in
	/// the same broadcast, whose group sequences continue across the two.
	fn continues(&self, previous: &Rendition) -> bool {
		use hang::catalog::Reference;
		let source = |rendition: &Rendition| match &rendition.config {
			Config::Video(config) => config.broadcast().cloned(),
			Config::Audio(config) => config.broadcast().cloned(),
		};
		self.track() == previous.track() && source(self) == source(previous)
	}

	/// Whether a keyframe may change the picture size without a catalog update. Only avc1 and hvc1
	/// fix it out of band; for other codecs every keyframe says which init its segment decodes under.
	fn resizes(&self) -> bool {
		use hang::catalog::VideoCodec;
		let Config::Video(config) = &self.config else {
			return false;
		};
		let fixed = match &config.codec {
			VideoCodec::H264(h) => !h.in_band,
			VideoCodec::H265(h) => !h.in_band,
			_ => false,
		};
		!fixed
			|| config
				.description
				.as_ref()
				.is_none_or(|description| description.is_empty())
			|| self.built_init(&self.run()).is_none()
	}

	/// The media track this rendition lists and serves.
	pub fn track(&self) -> &str {
		&self.media.track
	}

	/// The catalog's `sync.interval`, which fixes the [segment length](Self::segment_length).
	pub(super) fn interval(&self) -> Duration {
		self.interval
	}

	/// How long a segment is: the smallest whole multiple of the interval that is at least a
	/// second, the grid every rendition numbers its segments on.
	#[cfg(test)]
	pub(super) fn segment_length(&self) -> Duration {
		self.segment
	}

	/// The most groups one segment request fetches: one per millisecond of the segment length,
	/// between [`MIN_SEGMENT_GROUPS`] and [`MAX_SEGMENT_GROUPS`]. This bounds a request's work by
	/// the media it serves, while neither a publisher grouping far finer than its interval nor one
	/// declaring a huge interval can turn one request into an endless fetch loop.
	pub(crate) fn max_groups(&self) -> u64 {
		u64::try_from(self.segment.as_millis())
			.unwrap_or(u64::MAX)
			.clamp(MIN_SEGMENT_GROUPS, MAX_SEGMENT_GROUPS)
	}

	/// The deterministic segment tag for this rendition, hashing a pinned sibling's non-minted
	/// identity independent of `Config::named` so HLS open/listed rows and DASH agree, two edges
	/// bound to different named siblings never collide, and edges over transports that mint
	/// per-session identities still derive the same URL.
	fn segment_tag(&self, identity: Option<&moq_net::Identity>) -> Arc<str> {
		if !self.media.sibling {
			return self.tag.clone();
		}
		match identity.filter(|identity| !identity.is_minted()) {
			Some(identity) => Arc::from(segments::tag(&format!("{}@{}", self.tag, super::token(identity)), b"")),
			None => self.tag.clone(),
		}
	}

	/// The deterministic LL-HLS part step shared by audio, video, and other renditions.
	fn part_step(&self) -> Duration {
		grid::part_step(self.segment)
	}

	/// The part target the playlist states, once fixed.
	fn part_target(&self) -> Option<Duration> {
		self.part_target.lock().expect("part target lock poisoned").get()
	}

	/// The advertised bitrate in bits per second, for the master playlist `BANDWIDTH` attribute
	/// and the DASH `bandwidth`: the catalog's bitrate, else for video what its coded size typically
	/// costs ([`VideoConfig::expected_bitrate`]), else a per-kind default. An undeclared one never
	/// advertises less than the peak segment rate this edge served, as HLS defines `BANDWIDTH`, so a
	/// source sending more than its size's typical cost isn't offered to a player that can't carry it.
	pub fn bandwidth(&self) -> u64 {
		let price = self.metadata().price;
		match price {
			Price::Declared(bitrate) => bitrate,
			Price::Estimated(estimate) => {
				let served = self.served.load(Ordering::Relaxed);
				estimate.unwrap_or(default_bandwidth(self.kind)).max(served)
			}
		}
	}

	/// Count a whole segment this edge served: `bytes` of media presenting for `duration`. It is
	/// measured over at least the segment length, so a segment a break cut short can't spike the
	/// peak, which only ever rises.
	fn serve(&self, bytes: usize, duration: Duration) {
		let nanos = duration.max(self.segment).as_nanos().max(1);
		let rate = u64::try_from(bytes as u128 * 8 * 1_000_000_000 / nanos).unwrap_or(u64::MAX);
		self.served.fetch_max(rate, Ordering::Relaxed);
	}

	/// Update mutable catalog metadata without resetting the rendition.
	///
	/// A publisher may edit a rendition's bitrate, framerate, or label in place: rebuilding the
	/// rendition for it would reset the playlist window, the cached init segment, and
	/// `EXT-X-MEDIA-SEQUENCE`. A disable keeps all three too, so a rendition that re-enables resumes
	/// where it was.
	pub(super) fn refresh(&self, metadata: Metadata) {
		*self.metadata.write().expect("metadata lock poisoned") = metadata;
	}

	fn metadata(&self) -> std::sync::RwLockReadGuard<'_, Metadata> {
		self.metadata.read().expect("metadata lock poisoned")
	}

	/// The audio rendition's BCP-47 language, when known.
	pub fn lang(&self) -> Option<String> {
		self.metadata().lang.clone()
	}

	/// The latest display label, when supplied by the catalog.
	pub fn label(&self) -> Option<String> {
		self.metadata().label.clone()
	}

	/// Take the language and label from the same catalog update.
	pub(super) fn audio_variant(&self, uri: String, include: Option<&str>) -> super::master::LiveAudio {
		let bandwidth = self.bandwidth();
		let metadata = self.metadata();
		let name = metadata.label.clone().unwrap_or_else(|| match include {
			Some(id) => format!("{id}/{}", self.name),
			None => self.name.clone(),
		});
		super::master::LiveAudio {
			variant: super::master::AudioVariant {
				name,
				uri,
				bandwidth,
				codec: self.codec.clone(),
			},
			lang: metadata.lang.clone(),
		}
	}

	/// Whether the catalog enables this rendition, so the master playlist and DASH manifest
	/// list it. The media playlist serves either way.
	pub(crate) fn is_enabled(&self) -> bool {
		self.metadata().enabled
	}

	/// Build a video rendition numbering its media track's groups on a grid of `interval`, timed
	/// by the catalog's `sync.clock`.
	///
	/// Fails when the config's `broadcast` reference escapes above the origin root, so it names no
	/// broadcast, or its container is unknown, malformed, or has no grid placement (CTS), so its
	/// media can't be served.
	pub(crate) fn video(
		name: String,
		config: &VideoConfig,
		source: &moq_mux::Source,
		interval: Duration,
		clock: Option<Clock>,
		fanout: Arc<renditions::Fanout>,
	) -> moq_mux::Result<Self> {
		let track = config.track(&name);
		gridded(&config.container)?;
		let container = Arc::new(moq_mux::catalog::hang::Wire::try_from(config)?);
		let media = Media::bind(source, config, track, fanout.lazy, fanout.named)?;
		let normalized = normalize_video(config);
		Ok(Self {
			tag: tag(track, interval, &normalized),
			container,
			name,
			kind: Kind::Video,
			metadata: RwLock::new(config.into()),
			width: config.coded_width,
			height: config.coded_height,
			codec: config.codec.to_string(),
			config: Config::Video(normalized),
			source: source.clone(),
			target_duration: target_duration(grid::segment_length(interval)),
			overruns: AtomicU64::new(0),
			served: AtomicU64::new(0),
			probes: AtomicU64::new(0),
			sizes: Default::default(),
			interval,
			segment: grid::segment_length(interval),
			part_target: part_target(interval, config.framerate),
			clock,
			live: Arc::new(segments::Producer::new(0)),
			max_age: Mutex::default(),
			fanout,
			watcher: Mutex::default(),
			claim: kio::Producer::default(),
			lineage: Mutex::default(),
			media: Arc::new(media),
			run: kio::Producer::default(),
			building: Building::default(),
			build: Mutex::new(None),
			cuts: Mutex::default(),
			caught_up: Mutex::default(),
			#[cfg(feature = "server")]
			parts: kio::Producer::default(),
		})
	}

	/// Build an audio rendition numbering its groups on a grid of `interval`, failing like
	/// [`video`](Self::video).
	pub(crate) fn audio(
		name: String,
		config: &AudioConfig,
		source: &moq_mux::Source,
		interval: Duration,
		clock: Option<Clock>,
		fanout: Arc<renditions::Fanout>,
	) -> moq_mux::Result<Self> {
		let track = config.track(&name);
		gridded(&config.container)?;
		let container = Arc::new(moq_mux::catalog::hang::Wire::try_from(config)?);
		let media = Media::bind(source, config, track, fanout.lazy, fanout.named)?;
		let normalized = normalize_audio(config);
		Ok(Self {
			tag: tag(track, interval, &normalized),
			container,
			name,
			kind: Kind::Audio,
			metadata: RwLock::new(config.into()),
			width: None,
			height: None,
			codec: config.codec.to_string(),
			config: Config::Audio(normalized),
			source: source.clone(),
			target_duration: target_duration(grid::segment_length(interval)),
			overruns: AtomicU64::new(0),
			served: AtomicU64::new(0),
			probes: AtomicU64::new(0),
			sizes: Default::default(),
			interval,
			segment: grid::segment_length(interval),
			part_target: part_target(
				interval,
				match &config.codec {
					hang::catalog::AudioCodec::AAC(codec) => {
						Some(f64::from(config.sample_rate) / if codec.profile >= 5 { 2048.0 } else { 1024.0 })
					}
					_ => None,
				},
			),
			clock,
			live: Arc::new(segments::Producer::new(0)),
			max_age: Mutex::default(),
			fanout,
			watcher: Mutex::default(),
			claim: kio::Producer::default(),
			lineage: Mutex::default(),
			media: Arc::new(media),
			run: kio::Producer::default(),
			building: Building::default(),
			build: Mutex::new(None),
			cuts: Mutex::default(),
			caught_up: Mutex::default(),
			#[cfg(feature = "server")]
			parts: kio::Producer::default(),
		})
	}

	/// Start following this rendition's media track onto the grid.
	pub(crate) fn watch(self: &Arc<Self>) {
		let watcher = self.fanout.spawn(WatchMedia::new(self));
		self.watcher.lock().expect("watcher lock poisoned").media = Some(watcher);
	}

	/// How far behind the live edge the media watcher joins, so a track already holding the
	/// playlist window lists all of it.
	fn reach(&self) -> Duration {
		// No playlist lists more, however long its window.
		let listed = (self.fanout.window).min(self.segment.saturating_mul(segments::MAX_SEGMENTS as u32));
		// The join can land inside a segment, which is not listed, and the newest is still open.
		let target = Duration::from_secs(self.target_duration());
		listed.saturating_add(target.saturating_mul(2)).max(FEED_MAX_DELAY)
	}

	fn mark_caught_up(&self, resets: u64) {
		*self.caught_up.lock().expect("caught-up lock poisoned") = Some(resets);
	}

	#[cfg(feature = "server")]
	fn caught_up(&self, resets: u64) -> bool {
		*self.caught_up.lock().expect("caught-up lock poisoned") == Some(resets)
	}

	#[cfg(feature = "server")]
	pub(crate) fn is_lazy(&self) -> bool {
		self.media.lazy
	}

	#[cfg(feature = "server")]
	pub(crate) fn demand(self: &Arc<Self>) -> Demand {
		self.request(false)
	}

	/// Playlist demand owns one part cursor per recent segment across all viewers.
	#[cfg(feature = "server")]
	pub(crate) fn request(self: &Arc<Self>, playlist: bool) -> Demand {
		if !self.media.lazy && !playlist {
			return Demand(None);
		}
		let mut watcher = self.watcher.lock().expect("watcher lock poisoned");
		watcher.idle.take();
		watcher.requests += 1;
		if !watcher.stopped {
			if self.media.lazy && watcher.media.is_none() {
				watcher.media = Some(self.fanout.spawn(WatchMedia::new(self)));
			}
			if playlist && watcher.parts.is_none() && !self.live.finished() {
				watcher.parts = Some(self.fanout.spawn(parts::Watch::new(self)));
			}
		}
		Demand(Some(self.clone()))
	}

	/// Take over from a retired predecessor (see [`retire`](Self::retire)): keep its target
	/// duration and list only the segments it won't. Every track numbers its segments on the
	/// broadcast's grid, so the replacement continues the numbering even on another track.
	///
	/// The playlist URI keeps listing the predecessor's segments, under the
	/// init they were muxed for, until the window slides past them: a server never removes a
	/// segment from the middle or end of a live playlist (RFC 8216 6.2.2). This identity lists its
	/// own behind a discontinuity, once the predecessor has listed all it will, so the two never
	/// interleave.
	pub(crate) fn after(mut self, handoff: Option<&Handoff>) -> Self {
		let Some(handoff) = handoff else {
			return self;
		};
		// The playlist URI stays the same, so it keeps its target duration (RFC 8216 6.2.1).
		self.target_duration = handoff.target_duration;
		let start = handoff.next;
		let mut lineage = handoff.retired.lineage_mut().take();
		if handoff.lists {
			lineage.push(handoff.retired.clone());
		}
		// It keeps its part target too, so the two share one. If it isn't fixed yet, what this
		// catalog declares must fit, and so must the parts a predecessor still lists, whose length
		// only its first cut tells.
		if let Some(declared) = self.part_target() {
			let mut shared = handoff.part_target.lock().expect("part target lock poisoned");
			match lineage.is_empty() {
				true => shared.fix(declared),
				false => shared.raise(declared),
			}
		}
		self.part_target = handoff.part_target.clone();
		self.claim = kio::Producer::new(Claim {
			start,
			// A group still to be placed has no number yet, so it leaves `start` at zero.
			broken: !lineage.is_empty() || start > 0,
			next: start,
			..Claim::default()
		});
		self.live = Arc::new(segments::Producer::new(start));
		self.lineage = Mutex::new(Lineage::Owned(lineage));
		// Only the owner releases them, and it may be replaced before it lists or renders anything.
		self.inherited(&[]);
		self
	}

	/// End the window once its open segment is listed, because the catalog dropped or replaced the
	/// rendition with `successor`'s config. Returns where a replacement takes over.
	///
	/// Its track may go on (a replacement may read it too), so its end can't end the window.
	/// Ending it at once would lose the last segment of every recording, since it is listed only
	/// once a later one starts or the track ends.
	///
	/// It keeps the groups it read before the catalog update, except a [`handover`](Self::handover):
	/// the media and the catalog are separate tracks, so the successor's first group can arrive first.
	pub(crate) fn retire(self: &Arc<Self>, successor: Option<&VideoConfig>) -> Handoff {
		let (next, pending) = {
			let mut claim = self.claim();
			claim.retired = true;
			claim.boundary = claim.seen;
			if let Some(resized) = self.handover(&claim, successor) {
				claim.boundary = resized.group.checked_sub(1);
				claim.theirs_at = Some(resized.at);
				// No group of the open segment is this identity's, so it lists nothing more.
				if let Some((first, open)) = claim.unplaced
					&& first == resized.group
				{
					claim.next = open.unwrap_or(claim.next);
					claim.pending = false;
				}
			}
			(claim.next, claim.pending)
		};
		// Once retired, one that neither lists nor waits to list a segment never will, so the
		// replacement keeps only what this one was keeping: churn can't stack empty identities.
		let lists = pending || !self.live.window().segments.is_empty();
		Handoff {
			next,
			target_duration: self.target_duration,
			part_target: self.part_target.clone(),
			retired: self.clone(),
			lists,
		}
	}

	/// The group `successor`'s first on this track, when this identity read it but has not listed it:
	/// the newest in-band resize, to the picture size `successor` declares in place of this config's.
	///
	/// A track keeps its decoder identity, so the picture size is the only decoder change it carries,
	/// and only its keyframes say where that change starts (see the hang draft's Track Identity).
	fn handover(&self, claim: &Claim, successor: Option<&VideoConfig>) -> Option<Resize> {
		let (Config::Video(current), Some(successor)) = (&self.config, successor) else {
			return None;
		};
		let size = |config: &VideoConfig| config.coded_width.zip(config.coded_height);
		let same_track = successor.track(&self.name) == self.track() && successor.broadcast() == current.broadcast();
		let resized = claim.resized?;
		let (unplaced, _) = claim.unplaced?;
		let resizes = size(successor).is_some_and(|size| size == resized.size) && size(successor) != size(current);
		(same_track && resizes && resized.group >= unplaced).then_some(resized)
	}

	fn claim(&self) -> kio::Mut<'_, Claim> {
		self.claim
			.write()
			.unwrap_or_else(|_| unreachable!("the rendition holds its claim"))
	}

	fn lineage_mut(&self) -> std::sync::MutexGuard<'_, Lineage> {
		self.lineage.lock().expect("lineage lock poisoned")
	}

	/// The retired identities whose segments are still served here, oldest first: those the
	/// playlist lists, and those it dropped within their [grace](segments::Producer::row).
	fn lineage(&self) -> Vec<Arc<Rendition>> {
		self.lineage_mut().list()
	}

	/// The retired identities whose segments this one's playlist still lists, oldest first.
	fn listed_lineage(&self) -> Vec<Arc<Rendition>> {
		let mut lineage = self.lineage();
		lineage.retain(|rendition| !rendition.live.removed());
		lineage
	}

	/// The predecessors' rows listed ahead of `own`, oldest first, each with its identity.
	///
	/// They are trimmed as one window with `own`, as if one identity had listed them all, and up to
	/// the last whose media its own track may expire. Rows before a jump in the numbering are
	/// dropped, as a skip clears one identity's window. A predecessor none of whose rows is left, and
	/// that can list no other, is never listed again, and is released once its grace passes.
	fn inherited(&self, own: &[segments::Row]) -> Vec<(Arc<Rendition>, segments::Row)> {
		let (removed, lineage): (Vec<_>, Vec<_>) =
			(self.lineage().into_iter()).partition(|rendition| rendition.live.removed());
		// Predecessors only served hold no more rows than one window's grace does, unless the newest
		// alone does, so churn can't stack them.
		let mut held = 0;
		let mut released: Vec<_> = (removed.into_iter().rev())
			.filter(|rendition| {
				let served = rendition.live.served();
				let full = held > 0 && held + served > segments::MAX_SEGMENTS;
				held += served;
				served == 0 || full
			})
			.collect();
		if lineage.is_empty() {
			self.release(released);
			return Vec::new();
		}
		// Each read whole, so its rows are all it will ever list once it reads closed.
		let windows: Vec<_> = lineage.iter().map(|rendition| rendition.live.window()).collect();
		let listing: Vec<_> = windows
			.iter()
			.map(|window| (window.closed, window.segments.len()))
			.collect();
		let mut rows: std::collections::VecDeque<_> = lineage
			.iter()
			.zip(windows)
			.flat_map(|(rendition, window)| {
				window
					.segments
					.into_iter()
					.map(move |row| (Some(rendition.clone()), row))
			})
			.collect();
		let inherited = rows.len();
		rows.extend(own.iter().map(|row| (None, row.clone())));
		// Records skipped across the hand-over leave a jump the inherited rows can't bridge.
		let numbers: Vec<_> = rows.iter().map(|(_, row)| row.segment).collect();
		let mut trimmed = broken(&numbers, inherited);
		rows.drain(..trimmed);
		// Another track may serve its rows for less long than those before them.
		let expired = rows
			.back()
			.and_then(|(_, newest)| {
				rows.iter().take(rows.len() - 1).rposition(|(rendition, row)| {
					let expiry = rendition.as_ref().and_then(|rendition| rendition.expiry());
					expiry.is_some_and(|expiry| expiry.passes(row, newest))
				})
			})
			.map_or(0, |last| trimmed + last + 1);
		while trimmed < inherited {
			let rest = match rows.get(1) {
				Some((_, second)) => rows
					.back()
					.expect("two rows")
					.1
					.end
					.saturating_sub(super::span(second.pts)),
				None => Duration::ZERO,
			};
			if trimmed >= expired && !segments::evicts(self.fanout.window, rows.len(), rest) {
				break;
			}
			rows.pop_front();
			trimmed += 1;
		}
		let listed = match (rows.front(), rows.back()) {
			(Some((_, first)), Some((_, last))) => last.end.saturating_sub(super::span(first.pts)),
			_ => Duration::ZERO,
		};
		let rows: Vec<_> = rows
			.into_iter()
			.take(inherited - trimmed)
			.map(|(rendition, row)| (rendition.expect("an inherited row"), row))
			.collect();
		// Rows are trimmed oldest first, so an identity's are all gone once that many are.
		let mut end = 0;
		for (rendition, (closed, len)) in lineage.into_iter().zip(listing) {
			end += len;
			if len > 0 && end > trimmed {
				rendition.live.list(listed);
			} else if closed {
				rendition.live.remove();
				if rendition.live.served() == 0 {
					released.push(rendition);
				}
			}
		}
		if !rows.is_empty() {
			self.live.list(listed);
		}
		self.release(released);
		rows
	}

	fn release(&self, released: Vec<Arc<Rendition>>) {
		if !released.is_empty() {
			self.lineage_mut().release(&released);
		}
	}

	/// Drop the window after its timeline went back, and with it every predecessor: the new
	/// timeline may reuse their segment numbers, under the same tag once a config returns.
	pub(crate) fn rewind(&self) {
		self.live.clear();
		*self.lineage_mut() = Lineage::default();
	}

	/// When its track stops serving what it lists, if ever.
	fn expiry(&self) -> Option<segments::Expiry> {
		let max_age = *self.max_age.lock().expect("max age lock poisoned");
		max_age.map(|max_age| segments::Expiry {
			max_age,
			segment: self.segment,
		})
	}

	/// Advertise `target_duration` seconds as `EXT-X-TARGETDURATION`: the one this rendition's
	/// playlist URI keeps while it stays in the catalog.
	pub(crate) fn pin(mut self, target_duration: u64) -> Self {
		self.target_duration = target_duration;
		self
	}

	/// The `EXT-X-TARGETDURATION` of this rendition's media playlist, in whole seconds.
	pub fn target_duration(&self) -> u64 {
		self.target_duration
	}

	/// How many segments were listed past the target duration.
	#[cfg(test)]
	pub(crate) fn overruns(&self) -> u64 {
		self.overruns.load(Ordering::Relaxed)
	}

	/// Warn that segment `segment`, `duration` long, is listed past the target duration. Only on
	/// the 1st, 2nd, 4th, 8th... overrun, so a publisher whose every GOP overruns can't flood the
	/// log.
	fn overrun(&self, segment: u64, duration: Duration) {
		let overruns = self.overruns.fetch_add(1, Ordering::Relaxed) + 1;
		if overruns.is_power_of_two() {
			tracing::warn!(
				rendition = %self.name,
				segment,
				?duration,
				target_duration = self.target_duration,
				overruns,
				"a group overruns the declared join interval; listing its segment past EXT-X-TARGETDURATION"
			);
		}
	}

	/// This rendition's identity in its broadcast.
	pub(super) fn key(&self) -> renditions::Key {
		(self.kind, self.name.clone())
	}

	/// This identity's own window.
	#[cfg(test)]
	pub(crate) fn live(&self) -> &segments::Producer {
		&self.live
	}

	/// The hash of its init, once built.
	#[cfg(test)]
	pub(crate) fn built_hash(&self) -> String {
		self.built_init(&self.run()).expect("built").hash.clone()
	}

	/// The [tag](segments::tag) every segment URL carries.
	#[cfg(test)]
	pub(crate) fn tag(&self) -> &str {
		&self.tag
	}

	/// The resolved segment tag, incorporating any pinned non-minted sibling identity.
	#[cfg(test)]
	pub(crate) fn resolved_tag(&self) -> Arc<str> {
		self.segment_tag(self.media.source().and_then(|source| source.identity).as_ref())
	}

	/// List a burst of segments under one write lock, unless the bound sibling ended.
	fn push_all(&self, rows: Vec<segments::Row>) {
		if !rows.is_empty() && self.media.admits(&self.live) {
			let shortened = self.live.shortened();
			self.live.push_all(rows, self.fanout.window, self.expiry());
			if !shortened && self.live.shortened() {
				tracing::warn!(
					rendition = %self.name,
					window = ?self.fanout.window,
					max_age = ?self.expiry().map(|expiry| expiry.max_age),
					segments = self.live.window().segments.len(),
					"the track's max age can't serve the whole playlist window; listing fewer segments"
				);
			}
			// Release the predecessors this push slid out, even with nobody rendering.
			if !self.lineage().is_empty() {
				self.inherited(&self.live.window().segments);
			}
		}
	}

	/// List every segment URL under `generation` from now on, keeping the run's rows and init.
	pub(crate) fn label_run(&self, generation: Option<Arc<str>>) {
		self.run_mut().generation = generation;
	}

	/// Start a new publisher run labeled `generation`, dropping the previous run's rows and init.
	///
	/// The rows go first: renders read the run before the rows, so one that sees the new label
	/// never lists the old run's segments under it.
	pub(crate) fn restart(&self, generation: Option<Arc<str>>) {
		// A build parked on the old run's open group would hold `building`, so the new run could
		// never start its own.
		self.build.lock().expect("build lock poisoned").take();
		self.live.clear();
		// A closed window keeps its rows, so it keeps their parts too: nothing would index them again.
		#[cfg(feature = "server")]
		if !self.live.window().closed {
			*self.parts.write_any() = Arc::default();
		}
		// Its predecessors' rows are the previous run's too.
		*self.lineage_mut() = Lineage::default();
		let mut run = self.run_mut();
		*run = Run {
			generation,
			init: None,
			epoch: run.epoch + 1,
		};
	}

	fn run(&self) -> Run {
		self.run.read().clone()
	}

	fn run_mut(&self) -> kio::Mut<'_, Run> {
		self.run
			.write()
			.unwrap_or_else(|_| unreachable!("the run is never closed"))
	}

	/// Poll until the current run's init is built.
	pub(crate) fn poll_init(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.run.poll_ref(waiter, |run| match run.init {
			Some(_) => Poll::Ready(()),
			None => Poll::Pending,
		}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// The generation every segment URL currently carries.
	pub(crate) fn generation(&self) -> Option<Arc<str>> {
		self.run().generation
	}

	/// Mark this rendition's window ended (its media track finished, or it left the catalog).
	pub(crate) fn end(&self) {
		self.live.end();
	}

	/// End the window at the segments listed now, because another publisher run replaced this
	/// one, and stop following its media: what the replaced run lists later is never listed.
	pub(crate) fn cut(&self) {
		let mut watcher = self.watcher.lock().expect("watcher lock poisoned");
		watcher.stopped = true;
		watcher.idle.take();
		watcher.media.take();
		watcher.parts.take();
		self.live.cut();
		// Wakes a reload held for a cut nothing publishes any more, now that the window shows why.
		#[cfg(feature = "server")]
		let _ = self.parts.close();
	}

	/// Fail this rendition's window with `err`.
	pub(crate) fn fail(&self, err: crate::Error) {
		self.live.fail(err);
	}

	/// A cursor over this rendition's segments, with their media, in order.
	/// For a recorder mirroring the broadcast; see [`segments::Consumer`].
	pub fn segments(self: &Arc<Self>) -> segments::Consumer {
		self.live.subscribe(self.clone())
	}

	/// Close the window after recording its end or failure, so segment cursors drain it.
	/// An unmarked close fails the recording instead of reporting completion.
	pub(crate) fn close(&self) {
		self.live.close();
	}

	/// Ready once the playlist is renderable or failed, i.e. once
	/// [`media_playlist`](Self::media_playlist) would return `Some` or an error: it lists a
	/// segment, or its media track ended, its media is denied, or its window failed. Bounding the
	/// wait is the caller's policy (the serve path wraps this in its own timeout).
	#[cfg_attr(feature = "async", kio::wrapper)]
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

	/// End the window if the bound sibling ended, registering `waiter` to wake when it does, and
	/// return the binding this rendition's media is fetched through now.
	pub(crate) fn poll_media(&self, waiter: &kio::Waiter) -> Arc<moq_mux::Binding> {
		self.media.poll_sync(waiter, &self.live)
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
	/// argument rather than a [`Config`](super::Config) field because one broadcaster fans out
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
		Ok(Some((super::render_media(&snapshot, &init, query), sources)))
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

	/// Why listings refuse: the referenced media is denied, or the window failed.
	fn failure(&self, window: &segments::Window) -> Option<crate::Error> {
		self.media.refusal().or_else(|| window.failed.clone())
	}

	/// Return bound media or its authorization refusal, leaving the window alone.
	pub(crate) fn authorize(&self) -> Result<Arc<moq_mux::Binding>> {
		let binding = self.media.sync(&self.live);
		match self.media.refusal() {
			Some(err) => Err(err),
			None => Ok(binding),
		}
	}

	/// Refuse denied media or a failed window (see [`failure`](Self::failure)).
	pub(crate) fn check(&self) -> Result<()> {
		self.authorize()?;
		match self.live.failure() {
			Some(err) => Err(err),
			None => Ok(()),
		}
	}

	/// Whether this rendition's referenced broadcast is a minted sibling refused under
	/// `Config::named`.
	pub(crate) fn is_minted(&self) -> bool {
		self.media.sync(&self.live);
		self.media.is_minted()
	}

	/// Whether this rendition failed while the catalog did not, so listings leave it out while
	/// its siblings stay available.
	pub(crate) fn failed_alone(&self) -> bool {
		self.fanout.failure().is_none() && (self.is_minted() || self.check().is_err())
	}

	pub(crate) fn add_sources(&self, sources: &mut Sources) {
		let binding = self.media.source();
		// Lazy includes name the catalog by an opaque ID in the URL. A cache needs its
		// path too. Before media resolves, the catalog alone can supply an init.
		if self.media.lazy || binding.is_none() {
			sources.0.insert(self.media.catalog.clone());
		}
		sources.0.extend(binding);
	}

	fn sources(&self) -> Sources {
		let mut sources = Sources::default();
		self.add_sources(&mut sources);
		sources
	}

	/// Whether a track query pins this rendition's media identity.
	#[cfg(all(test, feature = "server"))]
	pub(crate) fn pinned(&self) -> bool {
		matches!(
			self.media.handle.lock().expect("media lock poisoned").capture,
			Capture::Capturing { .. } | Capture::Ready { .. }
		)
	}

	/// Poll until the broadcast serving this rendition's media settles: `true` once it resolved,
	/// `false` if it failed, however. A listing advertises only a resolved rendition, so never
	/// one whose authorization is pending or whose media can't be read.
	pub(crate) fn poll_resolved(&self, waiter: &kio::Waiter) -> Poll<bool> {
		self.poll_media(waiter)
			.poll_broadcast(waiter)
			.map(|result| result.is_ok_and(|broadcast| !self.media.is_minted_sibling(&broadcast)))
	}

	/// Whether a listing should wait for this rendition, registering `waiter` for that changing:
	/// not once listings [refuse](Self::poll_refused) it, nor while nothing serves the broadcast it
	/// references, though it is listed if that is announced after all.
	pub(crate) fn poll_servable(&self, waiter: &kio::Waiter) -> bool {
		self.poll_refused(waiter).is_pending() && !self.is_unannounced(waiter)
	}

	/// Whether nothing serves the broadcast this rendition references, registering `waiter` for
	/// that changing. It stays so once the catalog ended.
	pub(crate) fn is_unannounced(&self, waiter: &kio::Waiter) -> bool {
		self.live.unserved()
			|| matches!(
				self.poll_media(waiter).poll_status(waiter),
				Poll::Ready(moq_mux::binding::Status::Unannounced)
			)
	}

	/// Poll until listings of this rendition refuse (see [`check`](Self::check)), waking when its
	/// media is denied or its media track fails.
	pub(crate) fn poll_refused(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.poll_media(waiter);
		let _ = self.live.poll_failed(waiter);
		if self.media.is_minted() || self.check().is_err() {
			Poll::Ready(())
		} else {
			Poll::Pending
		}
	}

	/// Apply the same live edge to init loading, source attribution and rendering.
	fn playlist_rows(&self, own: &mut Vec<segments::Row>) -> Vec<(Arc<Rendition>, segments::Row)> {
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
				super::playlist::OpenSegment {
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
				.map(|(map, open)| super::playlist::OpenSegment {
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
		// Its playlist answers an error, so new players start on a sibling instead.
		if self.failed_alone() {
			return Poll::Pending;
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
	/// recording: the rest may still list as a [`vod::Playlist`].
	pub(crate) fn is_recorded(&self) -> bool {
		self.live.failure().is_some()
			&& self.fanout.failure().is_none()
			&& self.authorize().is_ok()
			&& self.poll_resolved(&kio::Waiter::noop()) == Poll::Ready(true)
	}

	/// This rendition's DASH representation: its master-level metadata plus its segments as
	/// `(t, d)` pairs in milliseconds (the row values verbatim, so `$Time$` addressing resolves
	/// exactly). Empty until the init is known, as for [`media_playlist`](Self::media_playlist),
	/// and failing like it.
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
		let segments = window
			.segments
			.iter()
			.filter(|row| !row.stop)
			.map(|row| {
				// Timed by its media, as its `tfdt` is, from its first sample to where its content
				// ends: each end in whole milliseconds, so a contiguous next segment's `t` meets it.
				let t = super::span(row.media).as_millis() as u64;
				let end = row.content.unwrap_or(row.end).as_millis() as u64;
				(t, end.saturating_sub(t))
			})
			// A zero-duration segment cannot be requested by DASH timing.
			.filter(|(_, d)| *d > 0)
			.collect::<Vec<_>>();
		let depth = match self.live.shortened() {
			// It lists less than the window for good, so only what it lists may be sought.
			true => segments.last().map_or(Duration::ZERO, |(t, d)| {
				Duration::from_millis(t + d - segments[0].0).min(self.fanout.window)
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

	/// Fetch and transmux the segment of the track tagged `tag` at `at`: its number, or
	/// its start in milliseconds (DASH `$Time$`).
	fn fetch_at(&self, tag: &str, at: segments::At) -> Result<Option<Fetch>> {
		self.authorize()?;
		if self.media.is_minted() {
			return Ok(None);
		}
		let sequence = match at {
			segments::At::Sequence(sequence) => sequence,
			segments::At::Pts(pts) => match self.live.segment_number_at(tag, pts) {
				Some(sequence) => sequence,
				None => return Ok(None),
			},
		};
		self.fetch_numbered(tag, sequence)
	}

	/// The wall-clock time of a media timestamp, when the catalog advertises its broadcast
	/// clock; an unrepresentable result maps to no time rather than a truncated one.
	pub(crate) fn wall_clock(&self, pts: moq_net::Timestamp) -> Option<Wall> {
		let clock = self.clock.as_ref()?;
		clock.wall_clock(pts).ok()
	}

	/// A muxer for this rendition's normalized config.
	///
	/// No field a publisher edits in place reaches it: a framerate would pick the timescale and a
	/// bitrate the AAC descriptor, so edges that built the rendition before and after an edit
	/// would serve different bytes under one URL. Each segment times its last sample
	/// from its own row instead.
	pub(crate) fn muxer(&self) -> Result<Muxer> {
		Ok(match &self.config {
			Config::Video(config) => Muxer::video(config)?,
			Config::Audio(config) => Muxer::audio(config)?,
		})
	}

	/// Subscribe to the media track on `binding` once it resolves: `None` when it never will.
	pub(crate) fn poll_subscribe(
		&self,
		binding: &moq_mux::Binding,
		waiter: &kio::Waiter,
	) -> Poll<Option<moq_net::track::Subscribing>> {
		let track = std::task::ready!(self.media.poll_track(binding, waiter));
		let feed = feed(FEED_MAX_DELAY);
		Poll::Ready(track.map(|(_, track)| track.subscribe(feed).into_inner()))
	}

	/// The CMAF init segment served at `init.{hash}.mp4`, built on first request and cached.
	///
	/// `None` when it cannot be built yet, or `hash` (a [`Resource::Init`](super::Resource::Init)
	/// hash) names any other bytes, so a URL never serves an init it does not describe.
	///
	/// For inline-parameter-set codecs (no catalog `description`), the parameter sets are
	/// resolved by fetching the newest listed segment's first group. A bound track's retained
	/// media remains usable after its broadcast ends or is replaced; replacement media is never
	/// read.
	pub async fn init(&self, hash: &str) -> Result<Option<Bytes>> {
		Ok(self.init_with_sources(hash).await?.map(|(body, _)| body))
	}

	/// [`init`](Self::init) and its media binding or, while unresolved, its catalog.
	pub(crate) async fn init_with_sources(&self, hash: &str) -> Result<Option<(Bytes, Sources)>> {
		if self.is_minted() {
			return Ok(None);
		}
		// A predecessor's segments still served map its init, which was built before any playlist
		// listed them (see `media_playlist`), so it is served without building this identity's.
		// Only the identity supplying the bytes is authorized: a denied one leaves them to this
		// identity, which may have the same config.
		for rendition in self.lineage() {
			// Its grace may pass before the next listing releases it.
			if rendition.live.removed() && rendition.live.served() == 0 {
				continue;
			}
			if let Some(init) = rendition.built_init(&rendition.run()).filter(|init| init.hash == hash)
				&& !rendition.is_minted()
				&& rendition.authorize().is_ok()
			{
				return Ok(Some((init.bytes.clone(), rendition.sources())));
			}
		}
		// A recorded init also says where it was read from, which no live one does.
		if let Some((hash, first)) = hash.split_once('.') {
			let Ok(first) = first.parse() else {
				return Ok(None);
			};
			return self.under(&self.config)?.recorded_init(hash, first).await;
		}
		let mut load = LoadInit::default();
		let init = kio::wait(|waiter| load.poll(self, waiter)).await?;
		Ok(init
			.filter(|init| init.hash == hash)
			.map(|init| (init.bytes.clone(), self.sources())))
	}

	/// The current CMAF init segment, whatever its hash, built on first request and cached.
	/// `load` holds the progress across polls, starting from [`LoadInit::default`].
	pub(crate) fn poll_latest_init(&self, waiter: &kio::Waiter, load: &mut LoadInit) -> Poll<Result<Option<Bytes>>> {
		let init = ready!(load.poll(self, waiter))?;
		Poll::Ready(Ok(init.map(|init| init.bytes.clone())))
	}

	/// `run`'s init if it is already built, or can be without media: an out-of-band codec
	/// builds its init straight from the catalog.
	fn built_init(&self, run: &Run) -> Option<Arc<Init>> {
		if let Some(init) = &run.init {
			return Some(init.clone());
		}
		// A muxer error surfaces from a `LoadInit`, which builds from media.
		let bytes = self.muxer().ok()?.init().ok()??;
		Some(self.cache_init(run.epoch, bytes))
	}

	/// Cache `bytes` as the init of the run numbered `epoch`, unless a restart has since
	/// replaced that run.
	fn cache_init(&self, epoch: u64, bytes: Bytes) -> Arc<Init> {
		let mut run = self.run_mut();
		if run.epoch != epoch {
			return Arc::new(Init::new(bytes));
		}
		run.init.get_or_insert_with(|| Arc::new(Init::new(bytes))).clone()
	}

	/// Build the init in the background unless it is built or a build is already running, so a
	/// later [`representation`](Self::representation) lists this rendition without any render
	/// waiting on its media.
	///
	/// The build never holds the rendition itself, and ends when the rendition drops, so
	/// one stuck on an open group cannot keep a torn-down export's state alive.
	pub(crate) fn start_init(self: &Arc<Self>) {
		let Ok(binding) = self.authorize() else {
			return;
		};
		if self.media.is_minted() {
			return;
		}
		let run = self.run();
		if self.built_init(&run).is_some() {
			return;
		}
		// Taken before spawning, so renders never queue tasks behind a build stuck on an open group.
		let Some(building) = self.building.try_hold() else {
			return;
		};
		let read = match self.muxer().map(|muxer| self.init_read(muxer)) {
			Ok(Some(read)) => read,
			Ok(None) => return,
			Err(err) => {
				tracing::warn!(rendition = %self.name, %err, "failed to build init segment");
				return;
			}
		};
		let build = self.fanout.spawn(InitBuild {
			_building: building,
			read,
			media: self.media.clone(),
			binding,
			rendition: Arc::downgrade(self),
			name: self.name.clone(),
			epoch: run.epoch,
		});
		*self.build.lock().expect("build lock poisoned") = Some(build);
	}

	/// Whether the init is missing while a build of it is running, so a later render may list
	/// this rendition.
	pub(crate) fn init_pending(&self) -> bool {
		self.run().init.is_none() && self.building.is_held()
	}

	/// The listed groups an inline-codec init is read from, or `None` while none is listed.
	fn init_read(&self, muxer: Muxer) -> Option<InitRead> {
		let groups = self.live.init_groups();
		(!groups.is_empty()).then(|| InitRead::new(muxer, groups))
	}

	/// Fetch and transmux the segment a [`Resource::Segment`](super::Resource::Segment) URL names.
	///
	/// Fetches every group the segment holds on this rendition (an audio segment packs many
	/// short groups) and cuts them into its [parts](Self::parts), back to back. A segment that left
	/// the playlist window stays served for its duration plus that of the longest playlist that
	/// listed it, then is found by number in the recording again, as a [`vod`](Self::vod) playlist
	/// lists it. `None` when neither holds it, it is a gap, or any group is unavailable. A metadata-only
	/// listing can outlive the publisher without ever caching the payload. After End or Restart,
	/// only the bound identity's retained media can satisfy the request. A denied referenced
	/// broadcast returns its authorization error even when the requested row is absent.
	///
	/// Only the current run's URLs are served: `None` when `id` names another
	/// [generation](super::Broadcaster::set_generation), since a restart reuses segment numbers
	/// and another run's URL would name different bytes.
	///
	/// Concurrent requests for one segment, under either of its names and through either this or
	/// [`parts`](Self::parts), share one group fetch and one cut.
	pub async fn segment(self: &Arc<Self>, id: &segments::Id) -> Result<Option<Bytes>> {
		Ok(self.segment_with_sources(id).await?.map(|(body, _)| body))
	}

	/// [`segment`](Self::segment) and the source of the groups muxed into it.
	pub(crate) async fn segment_with_sources(self: &Arc<Self>, id: &segments::Id) -> Result<Option<(Bytes, Sources)>> {
		let parts = match self.share(id, true, true)? {
			Some(parts) => Some(parts),
			None => self.recorded(id).await?,
		};
		let Some(mut parts) = parts else {
			return Ok(None);
		};
		// The cut ends unavailable if a generation change while fetching swapped the rows.
		let body = kio::wait(|waiter| parts.poll_whole(waiter)).await?;
		Ok(body.map(|body| (body, parts.owner().sources())))
	}

	/// The parts of the segment `id` names, as [`segment`](Self::segment) cuts them, so a player
	/// can start on a segment before it is whole. Each is a CMAF fragment of one step of decode
	/// time, the segment split into equal steps of at most half a second, though a part ends on a
	/// whole sample and so runs past its step by less than its last one: a 5 fps track cuts 600 ms
	/// parts on a 500 ms step.
	///
	/// Unlike [`segment`](Self::segment), the segment may still be open: its parts are cut as its
	/// groups arrive, once the grid has placed its first group and proved where it starts, so every
	/// edge cuts the same bytes. `None` when the window neither lists it nor has it open, and did not
	/// list it recently enough for [`segment`](Self::segment) to serve it without the recording. The
	/// cursor fails with [`SegmentUnavailable`](crate::Error::SegmentUnavailable) once no more of it will
	/// be served: a group is gone, or the segment was cut short or never listed. A segment cut short
	/// by a reconfigure still serves the parts cut before its cut under its original URL.
	pub fn parts(self: &Arc<Self>, id: &segments::Id) -> Result<Option<segments::Parts>> {
		self.share(id, false, true)
	}

	/// Parts the background indexer cuts without sharing its unmetered fetch with a client.
	#[cfg(feature = "server")]
	pub(crate) fn parts_unmetered(self: &Arc<Self>, id: &segments::Id) -> Result<Option<segments::Parts>> {
		self.share(id, false, false)
	}

	/// The shared cut of the segment `id` names, owned by whichever identity in this one's lineage
	/// serves it; with `listed`, only a segment the window lists.
	pub(crate) fn share(
		self: &Arc<Self>,
		id: &segments::Id,
		listed: bool,
		shared: bool,
	) -> Result<Option<segments::Parts>> {
		// A predecessor's segments still served, its cut among them, are muxed under its config. A
		// config that returns gets its tag back, but the identities' segment numbers never overlap.
		let owner = self
			.lineage()
			.into_iter()
			.find(|rendition| match listed {
				true => rendition.live.holds(&id.tag, id.at),
				false => rendition.live.serves(&id.tag, id.at),
			})
			.unwrap_or_else(|| self.clone());
		let Some(fetch) = owner.fetch_own(id, listed)? else {
			return Ok(None);
		};
		let fetch = if shared { fetch } else { fetch.unmetered() };
		let listed = fetch.listed();
		// Each request authorized and matched the run above.
		let cut = match shared {
			true => owner.coalesce(id, fetch),
			false => Arc::new(Cut::new(owner.clone(), fetch, id.generation.as_deref().map(Arc::from))),
		};
		Ok(Some(segments::Parts::new(cut, listed)))
	}

	/// [`parts`](Self::parts), or those of a segment only the recording holds, and the source of
	/// the groups cut into them.
	#[cfg(feature = "server")]
	pub(crate) async fn parts_with_sources(
		self: &Arc<Self>,
		id: &segments::Id,
	) -> Result<Option<(segments::Parts, Sources)>> {
		let parts = match self.share(id, false, true)? {
			Some(parts) => Some(parts),
			None => self.recorded(id).await?,
		};
		Ok(parts.map(|parts| {
			let sources = parts.owner().sources();
			(parts, sources)
		}))
	}

	/// The cut of `fetch`'s segment already under way, else `fetch` itself, shared with every later
	/// request for the segment until the last one reading it drops. A cut that failed is retried.
	fn coalesce(self: &Arc<Self>, id: &segments::Id, fetch: Fetch) -> Arc<SharedCut> {
		let key = (
			id.generation.as_deref().map(Arc::from),
			Arc::from(id.tag.as_str()),
			fetch.segment(),
			fetch.first(),
		);
		let mut cuts = self.cuts.lock().expect("cuts lock poisoned");
		if let Some(cut) = cuts.get(&key).and_then(Weak::upgrade)
			&& !cut.as_ref().borrow().failed()
			&& !(fetch.listed() && cut.as_ref().borrow().unavailable())
		{
			return cut;
		}
		// Forget the cuts nobody reads any more, so the map holds only those under way.
		cuts.retain(|_, cut| cut.strong_count() > 0);
		let cut: Arc<SharedCut> = Arc::new(Cut::new(self.clone(), fetch, key.0.clone()));
		cuts.insert(key, Arc::downgrade(&cut));
		cut
	}

	/// Ready once the window lists the segment `id` names, or never will: it lists a later
	/// segment of that track, stops listing, or `id` names another generation. A server that just
	/// started following a broadcast indexes its renditions one by one, so a URL another server
	/// listed may name a segment this one has yet to index. Bounding the wait is the caller's
	/// policy.
	#[cfg(feature = "server")]
	#[kio::wrapper]
	pub(crate) fn poll_indexed(&self, waiter: &kio::Waiter, id: &segments::Id) -> Poll<()> {
		self.poll_media(waiter);
		if self.media.is_minted() {
			return Poll::Ready(());
		}
		if self.generation().as_deref() != id.generation.as_deref() {
			return Poll::Ready(());
		}
		// A predecessor's segment still served is indexed, as `segment` finds it, and one
		// still listing may index it yet.
		for rendition in self.lineage() {
			if rendition.live.poll_holds(waiter, &id.tag, id.at).is_ready() {
				return Poll::Ready(());
			}
		}
		self.live.poll_indexed(waiter, &id.tag, id.at)
	}

	/// The fetch of the segment `id` names among this identity's own rows, or, unless `listed`,
	/// its open segment or a cut segment's original tag; see [`parts`](Self::parts).
	fn fetch_own(&self, id: &segments::Id, listed: bool) -> Result<Option<Fetch>> {
		self.authorize()?;
		if self.media.is_minted() {
			return Ok(None);
		}
		if self.generation().as_deref() != id.generation.as_deref() {
			return Ok(None);
		}
		if let Some(fetch) = self.fetch_at(&id.tag, id.at)? {
			return Ok(Some(fetch));
		}
		let segments::At::Sequence(segment) = id.at else {
			return Ok(None);
		};
		if listed {
			return Ok(None);
		}
		if let Some(open) = self.live.open(&id.tag, segment) {
			return Ok(Some(Fetch::open(open.tag, open.segment, open.groups)));
		}
		Ok(self.live.cut_row(&id.tag, segment).map(Fetch::cut))
	}

	/// The fetch of the segment numbered `segment` on the track tagged `tag`, whatever the run;
	/// see [`segment`](Self::segment).
	fn fetch_numbered(&self, tag: &str, segment: u64) -> Result<Option<Fetch>> {
		self.authorize()?;
		if self.media.is_minted() {
			return Ok(None);
		}
		Ok(self.live.row(tag, segment).map(Fetch::new))
	}
}

/// Fetches a segment's groups on a rendition and cuts them into parts; see [`Rendition::segment`].
pub(crate) struct Fetch {
	plan: Plan,
	state: Fetching,
	unmetered: bool,
	/// Set when only sizing the row: each frame is counted and dropped as it is read, never
	/// decoded or kept for a part.
	sizing: Option<Size>,
	/// Every part cut so far, in order, kept so each reader reads them by index whenever it
	/// polls.
	parts: Vec<moq_mux::container::fmp4::Part>,
}

/// What a [`Fetch`] cut next.
pub(crate) enum Cutting {
	/// The next part, in order.
	Part(moq_mux::container::fmp4::Part),
	/// Every part is cut: back to back, they are the segment, joined once for every reader.
	Whole(#[cfg_attr(not(feature = "server"), expect(dead_code, reason = "ranges slice it"))] Bytes),
	/// No more of the segment can be served: it is a stop, a group is gone, or an open segment
	/// was never listed under its tag. The parts already cut stay valid.
	Unavailable,
}

/// The groups a [`Fetch`] reads.
enum Plan {
	/// A listed row: its groups are final, and its last part ends where it says.
	Row(segments::Row),
	/// The segment still open on the track tagged `tag`, its groups so far: more arrive as the
	/// grid places them, until the window lists it.
	Open {
		tag: Arc<str>,
		segment: u64,
		groups: grid::Groups,
	},
	/// An open segment listed only cut short, under another tag (see [`segments::cut`]): its
	/// groups are final, but the part its cut ends may differ from what its own tag would have
	/// cut there, so only the parts before it are served under its own tag.
	Cut(segments::Row),
}

/// Where a [`Plan`]'s next group is.
enum Next {
	/// The group starting here.
	Group(u64),
	/// Every group was read.
	Done,
	/// The segment won't be listed as read so far.
	Gone,
}

impl Plan {
	fn segment(&self) -> u64 {
		match self {
			Self::Row(row) | Self::Cut(row) => row.segment,
			Self::Open { segment, .. } => *segment,
		}
	}

	/// Whether the window listed the segment, so its groups are final.
	fn listed(&self) -> bool {
		!matches!(self, Self::Open { .. })
	}

	fn groups(&self) -> &grid::Groups {
		match self {
			Self::Row(row) | Self::Cut(row) => &row.groups,
			Self::Open { groups, .. } => groups,
		}
	}

	/// The group at `index`, waiting for an open segment to place it, list itself, or go.
	fn poll_group(&mut self, waiter: &kio::Waiter, live: &segments::Producer, index: usize) -> Poll<Next> {
		loop {
			if let Some(start) = self.groups().get(index) {
				return Poll::Ready(Next::Group(start));
			}
			if self.listed() {
				return Poll::Ready(Next::Done);
			}
			if ready!(self.poll_window(waiter, live, index)) {
				return Poll::Ready(Next::Gone);
			}
		}
	}

	/// Follow an open segment through the window, `read` of its groups read: ready once it holds
	/// more groups or is listed, and `true` once it won't be listed as read, as when a publisher
	/// takes the broadcast over mid-segment.
	fn poll_window(&mut self, waiter: &kio::Waiter, live: &segments::Producer, read: usize) -> Poll<bool> {
		let Self::Open { tag, segment, groups } = self else {
			return Poll::Ready(false);
		};
		let opened = ready!(live.poll_open(waiter, tag, *segment, groups.len()));
		// What the window lists must start with the groups read, else they are another
		// segment's, as a reset window renumbers them.
		let prefix = groups.prefix(read).to_vec();
		*self = match opened {
			segments::Opened::Groups(more) if more.prefix(read) == prefix => Self::Open {
				tag: tag.clone(),
				segment: *segment,
				groups: more,
			},
			segments::Opened::Listed(row) if row.groups.prefix(read) == prefix => Self::Row(row),
			segments::Opened::Cut(row) if row.groups.prefix(read) == prefix => Self::Cut(row),
			_ => return Poll::Ready(true),
		};
		Poll::Ready(false)
	}
}

/// What a sizing [`Fetch`] counted so far, of the frames as its groups carry them.
#[derive(Default)]
struct Size {
	frames: usize,
	bytes: usize,
}

#[expect(
	clippy::large_enum_variant,
	reason = "one per segment request, and the reading variant is the working state"
)]
enum Fetching {
	Start,
	Track {
		binding: Arc<moq_mux::Binding>,
		epoch: u64,
	},
	Groups {
		_binding: Arc<moq_mux::Binding>,
		epoch: u64,
		source: GroupTrack,
		muxer: Muxer,
		/// Every group's frames, cut into parts as they are read, so duration inference sees each
		/// frame's true successor whichever group holds it.
		cut: moq_mux::container::fmp4::Parts,
		/// One subscription to the segment's groups, delivered oldest first. An open segment's has
		/// no end until the segment is listed. `None` on an untimed track, or for a client reading
		/// an open segment, which look each group up as the grid places it.
		span: Option<Span>,
		/// Whether `span` still has no end.
		endless: bool,
		/// How many of the plan's groups were read or are being read.
		next: usize,
		group: Option<GroupRead>,
		/// Where the newest group read ends, as its GROUP_END says.
		declared: Option<moq_net::Timestamp>,
	},
	/// Every group was read: the parts back to back are the segment, joined once. A sizing
	/// fetch keeps no parts.
	Whole(Bytes),
	/// No more of the segment will be served: it is a stop, a group is gone, or an open segment
	/// was never listed under its tag. The parts already cut stay valid.
	Unavailable,
	/// Reading failed, so a new request fetches afresh. Never changed once stored, so a panic
	/// can't leave it half-written, and the cursors holding a fetch stay unwind-safe.
	Failed(std::panic::AssertUnwindSafe<crate::Error>),
}

/// How far [`Fetch::poll_groups`] got.
enum Reached {
	/// A part is cut.
	Cut,
	/// Every group was read.
	Whole,
	/// It is a stop, or its media is gone.
	Missing,
}

impl Fetch {
	pub(crate) fn new(row: segments::Row) -> Self {
		Self::plan(Plan::Row(row))
	}

	fn plan(plan: Plan) -> Self {
		Self {
			plan,
			state: Fetching::Start,
			unmetered: false,
			sizing: None,
			parts: Vec::new(),
		}
	}

	pub(crate) fn unmetered(mut self) -> Self {
		self.unmetered = true;
		self
	}

	/// The segment numbered `segment` and still open on the track tagged `tag`, its groups so far.
	pub(crate) fn open(tag: Arc<str>, segment: u64, groups: grid::Groups) -> Self {
		Self::plan(Plan::Open { tag, segment, groups })
	}

	/// `row`, listed cut short under another tag than the one it opened under; see [`Plan::Cut`].
	pub(crate) fn cut(row: segments::Row) -> Self {
		Self::plan(Plan::Cut(row))
	}

	/// A fetch that only sizes the row; see [`poll_size`](Self::poll_size).
	pub(crate) fn sizing(row: segments::Row) -> Self {
		Self {
			sizing: Some(Size::default()),
			..Self::new(row)
		}
	}

	/// Whether this fetch only sizes the row.
	pub(crate) fn sizes(&self) -> bool {
		self.sizing.is_some()
	}

	/// After a pending poll, only a group already in hand can be waiting for more frames.
	/// A span lookup or a retry still looking for a copy says nothing about whether it is open.
	pub(crate) fn waiting_group(&self) -> Option<u64> {
		let Fetching::Groups { group: Some(read), .. } = &self.state else {
			return None;
		};
		matches!(read.state, GroupReading::Reading { .. }).then_some(read.sequence)
	}

	/// The listed row fetched.
	pub(crate) fn row(&self) -> &segments::Row {
		match &self.plan {
			Plan::Row(row) | Plan::Cut(row) => row,
			#[expect(clippy::panic, reason = "only listed segments have callers requesting their row")]
			Plan::Open { .. } => panic!("an open segment has no row yet"),
		}
	}

	/// The segment's number.
	pub(crate) fn segment(&self) -> u64 {
		self.plan.segment()
	}

	/// Whether the window listed the segment.
	pub(crate) fn listed(&self) -> bool {
		matches!(self.plan, Plan::Row(_))
	}

	/// The first group the segment holds.
	pub(crate) fn first(&self) -> Option<u64> {
		self.plan.groups().first()
	}

	/// Whether the fetch failed, so a new request should fetch afresh.
	fn failed(&self) -> bool {
		matches!(self.state, Fetching::Failed(_))
	}

	/// How many parts were cut, and whether the fetch ended: what a poll that made progress changed.
	fn progress(&self) -> (usize, bool) {
		let ended = matches!(
			self.state,
			Fetching::Whole(_) | Fetching::Unavailable | Fetching::Failed(_)
		);
		(self.parts.len(), ended)
	}

	/// The row's media, its parts back to back, or `None` when it is a stop or its media is gone.
	pub(crate) fn poll(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<Bytes>>> {
		self.poll_whole(rendition, waiter, 0)
	}

	/// The segment from part `from` on, its parts back to back, once every part is cut, or `None`
	/// when no more of it will be served.
	fn poll_whole(&mut self, rendition: &Rendition, waiter: &kio::Waiter, from: usize) -> Poll<Result<Option<Bytes>>> {
		loop {
			if let Some(whole) = self.whole(from) {
				return Poll::Ready(whole);
			}
			ready!(self.poll_advance(rendition, waiter));
		}
	}

	/// [`poll_whole`](Self::poll_whole), once the fetch ended, without reading further.
	fn whole(&self, from: usize) -> Option<Result<Option<Bytes>>> {
		match &self.state {
			Fetching::Whole(body) => {
				let skip = self.parts[..from.min(self.parts.len())]
					.iter()
					.map(|part| part.bytes.len())
					.sum::<usize>();
				Some(Ok(Some(body.slice(skip..))))
			}
			Fetching::Unavailable => Some(Ok(None)),
			Fetching::Failed(err) => Some(Err(err.0.clone())),
			_ => None,
		}
	}

	/// Part `index`, cutting it if it is the next, or how the segment ended before it. An empty
	/// segment is unavailable.
	pub(crate) fn poll_part(
		&mut self,
		rendition: &Rendition,
		waiter: &kio::Waiter,
		index: usize,
	) -> Poll<Result<Cutting>> {
		loop {
			if let Some(cutting) = self.cutting(index) {
				return Poll::Ready(cutting);
			}
			ready!(self.poll_advance(rendition, waiter));
		}
	}

	/// [`poll_part`](Self::poll_part), once part `index` is cut or the fetch ended, without reading
	/// further.
	fn cutting(&self, index: usize) -> Option<Result<Cutting>> {
		if let Some(part) = self.parts.get(index) {
			return Some(Ok(Cutting::Part(part.clone())));
		}
		match &self.state {
			Fetching::Whole(body) => Some(Ok(Cutting::Whole(body.clone()))),
			Fetching::Unavailable => Some(Ok(Cutting::Unavailable)),
			Fetching::Failed(err) => Some(Err(err.0.clone())),
			_ => None,
		}
	}

	/// Read on until a part is cut or the fetch ends.
	fn poll_advance(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<()> {
		debug_assert!(!self.sizes(), "a sizing fetch keeps no frames");
		self.state = match ready!(self.poll_groups(rendition, waiter)) {
			Ok(Reached::Cut) => return Poll::Ready(()),
			Ok(Reached::Missing) => Fetching::Unavailable,
			Ok(Reached::Whole) => match self.finish(rendition) {
				Ok(state) => state,
				Err(err) => Fetching::Failed(std::panic::AssertUnwindSafe(err)),
			},
			Err(err) => Fetching::Failed(std::panic::AssertUnwindSafe(err)),
		};
		Poll::Ready(())
	}

	/// Cut the last part once every group was read, ending it where the plan says, and join the
	/// parts into the segment.
	fn finish(&mut self, rendition: &Rendition) -> Result<Fetching> {
		let Fetching::Groups {
			epoch,
			muxer,
			cut,
			declared,
			..
		} = std::mem::replace(&mut self.state, Fetching::Unavailable)
		else {
			unreachable!("read every group");
		};
		let row = match &self.plan {
			Plan::Row(row) => row,
			// The part its cut ends is the cut's own.
			Plan::Cut(_) => return Ok(Fetching::Unavailable),
			Plan::Open { .. } => unreachable!("an open segment reads until it is listed"),
		};
		// The last presented sample has no successor to time it, so the segment ends where its
		// last group's GROUP_END says, else where the next group starts, unless its codec or a
		// duration marker times it. Read from the group itself, the end is the same on every edge
		// whether it arrived before or after the next group.
		let content = row
			.content
			.and_then(|content| moq_net::Timestamp::from_micros(content.as_micros() as u64).ok());
		self.parts.extend(cut.finish(declared.or(content))?);
		if self.parts.is_empty() {
			return Ok(Fetching::Unavailable);
		}
		#[cfg(feature = "_bench")]
		crate::bench::FRAGMENTS.with(|n| n.set(n.get() + 1));
		// Inline codec metadata was already decoded from these completed groups.
		// Reuse it instead of fetching a newer, possibly unfinished group.
		if let Some(bytes) = muxer.init()? {
			rendition.cache_init(epoch, bytes);
		}
		// Joined once, each part then a slice of the segment, so readers share one copy.
		let mut body = bytes::BytesMut::with_capacity(self.parts.iter().map(|part| part.bytes.len()).sum());
		for part in &self.parts {
			body.extend_from_slice(&part.bytes);
		}
		let body = body.freeze();
		let mut offset = 0;
		for part in &mut self.parts {
			let len = part.bytes.len();
			part.bytes = body.slice(offset..offset + len);
			offset += len;
		}
		rendition.serve(body.len(), row.duration);
		Ok(Fetching::Whole(body))
	}

	/// The bytes a [`sizing`](Self::sizing) fetch's groups carry, without decoding them, or
	/// `None` when it is a stop or its media is gone. Keeps no segment-wide accumulation.
	pub(crate) fn poll_size(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<usize>>> {
		let result = ready!(self.poll_groups(rendition, waiter)).map(|read| {
			let size = self.sizing.as_ref().expect("a sizing fetch");
			(matches!(read, Reached::Whole) && size.frames > 0).then_some(size.bytes)
		});
		self.state = match &result {
			Ok(Some(_)) => Fetching::Whole(Bytes::new()),
			Ok(None) => Fetching::Unavailable,
			Err(err) => Fetching::Failed(std::panic::AssertUnwindSafe(err.clone())),
		};
		Poll::Ready(result)
	}

	/// Read the plan's groups, cutting or counting their frames, until a part is cut or every
	/// group was read.
	fn poll_groups(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Reached>> {
		let plan = &mut self.plan;
		loop {
			match &mut self.state {
				Fetching::Start => {
					let binding = rendition.authorize()?;
					// Read the run before resolving the row (see `restart`), so an init decoded from
					// its groups is never cached for a run that started while they were being fetched.
					let epoch = rendition.run().epoch;
					if let Plan::Row(row) = plan
						&& row.stop
					{
						return Poll::Ready(Ok(Reached::Missing));
					}
					// A segment must be served whole. If its group span exceeds the safety cap (a
					// publisher grouping far finer than its interval), 404 rather than silently
					// truncating it to a segment shorter than its advertised duration. The live window
					// lists such a segment as a gap instead, so only a row from elsewhere reaches this.
					if plan.groups().len() as u64 > rendition.max_groups() {
						tracing::warn!(
							groups = ?plan.groups(),
							"segment spans more groups than one request fetches; refusing to truncate"
						);
						return Poll::Ready(Ok(Reached::Missing));
					}
					self.state = Fetching::Track { binding, epoch };
				}
				Fetching::Track { binding, epoch } => {
					#[cfg(feature = "_bench")]
					ready!(crate::bench::poll_range(waiter));
					let Some(source) = ready!(rendition.media.poll_group_track(binding, waiter, self.unmetered))?
					else {
						return Poll::Ready(Ok(Reached::Missing));
					};
					let groups = plan.groups();
					let (Some(first), Some(last)) = (groups.first(), groups.last()) else {
						return Poll::Ready(Ok(Reached::Missing));
					};
					// One request for the segment, rather than a round trip per group. An untimed copy
					// can't tell the keys between groups from lost ones, so a span there asks upstream
					// about each gap. Looking up each group alone crosses none.
					//
					// An open segment's request has no end yet, so only the background index makes one:
					// a client that stops reading its body would never end it. A client's lookups find
					// the groups the index's request brings.
					let span = (source.timed && (plan.listed() || self.unmetered)).then(|| {
						#[cfg(feature = "_bench")]
						crate::bench::RANGES.with(|n| {
							let (ranges, groups) = n.get();
							n.set((ranges + 1, groups + plan.groups().len()));
						});
						source.span(first, plan.listed().then_some(last))
					});
					let muxer = rendition.muxer()?;
					let cut = muxer.parts(plan.segment(), rendition.part_step())?;
					self.state = Fetching::Groups {
						_binding: binding.clone(),
						epoch: *epoch,
						source,
						muxer,
						cut,
						span,
						endless: !plan.listed(),
						next: 0,
						group: None,
						declared: None,
					};
				}
				Fetching::Groups {
					epoch,
					source,
					muxer,
					cut,
					span,
					endless,
					next,
					group,
					declared,
					..
				} => {
					let broadcast = &source.broadcast;
					// A group of an open segment may never arrive or end once it is cut short, so its
					// window is watched while waiting for either.
					if !plan.listed()
						&& let Poll::Ready(gone) = plan.poll_window(waiter, &rendition.live, *next)
					{
						if gone {
							return Poll::Ready(Ok(Reached::Missing));
						}
						continue;
					}
					// Listed with groups still owed: the next segment's groups are not this one's to ask for.
					if *endless
						&& plan.listed() && (group.is_some() || *next < plan.groups().len())
						&& let (Some(span), Some(first), Some(last)) =
							(span.as_mut(), plan.groups().first(), plan.groups().last())
					{
						span.end_at(first, last);
						*endless = false;
					}
					let read = match group {
						Some(read) => read,
						None => {
							let sequence = match ready!(plan.poll_group(waiter, &rendition.live, *next)) {
								Next::Group(sequence) => sequence,
								Next::Done => return Poll::Ready(Ok(Reached::Whole)),
								Next::Gone => return Poll::Ready(Ok(Reached::Missing)),
							};
							if plan.groups().len() as u64 > rendition.max_groups() {
								tracing::warn!(
									segment = plan.segment(),
									"open segment spans more groups than one request fetches; abandoning it"
								);
								return Poll::Ready(Ok(Reached::Missing));
							}
							let found = match span {
								None => GroupRead::lookup(source, sequence),
								Some(span) => match ready!(span.poll_group(waiter, sequence, broadcast))? {
									Ok(found) => GroupRead::read(source, found),
									Err(miss) => {
										tracing::warn!(
											segment = plan.segment(),
											group = sequence,
											err = %miss,
											"abandoning an advertised segment: a group is unavailable"
										);
										return Poll::Ready(Ok(Reached::Missing));
									}
								},
							};
							*next += 1;
							group.insert(found)
						}
					};
					let sequence = read.sequence;
					let miss = match &mut self.sizing {
						Some(size) => ready!(read.poll_size(waiter, broadcast, size))?.err(),
						None => match ready!(read.poll_parts(waiter, muxer, cut, broadcast))? {
							Ok(Some(parts)) => {
								self.parts.extend(parts);
								// Inline-codec metadata arrives with the first keyframe group. Cache it
								// as soon as a part is cut so reloads wait on the same map rendering uses.
								if let Some(bytes) = muxer.init()? {
									rendition.cache_init(*epoch, bytes);
								}
								return Poll::Ready(Ok(Reached::Cut));
							}
							Ok(None) => None,
							Err(miss) => Some(miss),
						},
					};
					let Some(miss) = miss else {
						*declared = group.take().and_then(|read| read.declared());
						continue;
					};
					tracing::warn!(
						segment = plan.segment(),
						group = sequence,
						err = %miss,
						"abandoning an advertised segment: a group is unavailable"
					);
					return Poll::Ready(Ok(Reached::Missing));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				Fetching::Whole(_) | Fetching::Unavailable | Fetching::Failed(_) => {
					panic!("polled a finished segment fetch")
				}
			}
		}
	}
}

/// One segment's parts as one [`Fetch`] cuts them, shared by every [`segments::Parts`] reading
/// it: whichever reader polls drives the fetch, and every reader waiting wakes once it cuts more.
///
/// It serves only the run its URL named: once the broadcast's generation changes, the rows may
/// have been swapped under the fetch, so every read ends unavailable.
pub(crate) struct Cut {
	rendition: Arc<Rendition>,
	segment: u64,
	/// The generation the URL named.
	generation: Option<Arc<str>>,
	cutter: kio::Bridge<Cutter>,
}

struct Cutter {
	fetch: Fetch,
	/// Polls the fetch with the bridge's waker, held while it waits.
	park: kio::Park,
}

/// Prove thread safety when sharing the cut so neither the weak cache nor a
/// reader has to prove it through the fetch and back into the owning rendition.
pub(crate) type SharedCut = dyn std::borrow::Borrow<Cut> + Send + Sync + std::panic::RefUnwindSafe;

impl Cut {
	fn new(rendition: Arc<Rendition>, fetch: Fetch, generation: Option<Arc<str>>) -> Self {
		Self {
			rendition,
			segment: fetch.segment(),
			generation,
			cutter: kio::Bridge::new(Cutter {
				fetch,
				park: kio::Park::default(),
			}),
		}
	}

	/// The identity whose segment this is.
	pub(crate) fn owner(&self) -> &Arc<Rendition> {
		&self.rendition
	}

	/// Whether the fetch failed, so a new request should fetch afresh.
	fn failed(&self) -> bool {
		self.cutter.lock().fetch.failed()
	}

	/// Whether the fetch ended unavailable, so a newly listed request should fetch afresh.
	fn unavailable(&self) -> bool {
		matches!(self.cutter.lock().fetch.state, Fetching::Unavailable)
	}

	/// Whether the broadcast moved on to another generation than the URL named.
	fn stale(&self) -> bool {
		self.rendition.generation().as_deref() != self.generation.as_deref()
	}

	/// The segment's number.
	pub(crate) fn segment(&self) -> u64 {
		self.segment
	}

	/// Part `index`, cutting it if no reader has yet, or how the cut ended before it.
	pub(crate) fn poll_part(&self, waiter: &kio::Waiter, index: usize) -> Poll<Result<Cutting>> {
		if self.stale() {
			return Poll::Ready(Ok(Cutting::Unavailable));
		}
		let cutting = ready!(self.poll_fetch(
			waiter,
			|fetch| fetch.cutting(index),
			|fetch, rendition, waiter| fetch.poll_part(rendition, waiter, index),
		));
		Poll::Ready(match self.stale() {
			true => Ok(Cutting::Unavailable),
			false => cutting,
		})
	}

	/// The segment from part `from` on, its parts back to back, once every part is cut, or `None`
	/// when no more of it will be served. Every reader shares one copy of the segment.
	pub(crate) fn poll_whole(&self, waiter: &kio::Waiter, from: usize) -> Poll<Result<Option<Bytes>>> {
		if self.stale() {
			return Poll::Ready(Ok(None));
		}
		let whole = ready!(self.poll_fetch(
			waiter,
			|fetch| fetch.whole(from),
			|fetch, rendition, waiter| fetch.poll_whole(rendition, waiter, from),
		));
		Poll::Ready(match self.stale() {
			true => Ok(None),
			false => whole,
		})
	}

	/// What `known` reads of the shared fetch, else `poll` it, waking every other reader waiting
	/// once it cut more or ended.
	fn poll_fetch<T>(
		&self,
		waiter: &kio::Waiter,
		known: impl FnOnce(&Fetch) -> Option<T>,
		poll: impl FnOnce(&mut Fetch, &Rendition, &kio::Waiter) -> Poll<T>,
	) -> Poll<T> {
		self.cutter.poll(waiter, |cutter, cx| {
			let Cutter { fetch, park } = cutter;
			// Answered without the park, which drops on ready the waiter a fetch still reading for
			// another reader registered.
			if let Some(known) = known(fetch) {
				return Poll::Ready(known);
			}
			let before = fetch.progress();
			let result = park.poll(cx, |waiter| poll(fetch, &self.rendition, waiter));
			if fetch.progress() != before {
				// Deferred until the handle unlocks, this reaches every reader registered.
				cx.waker().wake_by_ref();
			}
			result
		})
	}
}

/// Loads the current run's init, building and caching it from media if needed.
#[derive(Default)]
pub(crate) struct LoadInit(Loading);

#[derive(Default)]
#[expect(
	clippy::large_enum_variant,
	reason = "one per init load, and the reading variant is the working state"
)]
enum Loading {
	#[default]
	Start,
	/// Waiting for any other build to finish.
	Holding(Arc<moq_mux::Binding>),
	/// Reading media for the init, holding the build.
	Reading {
		binding: Arc<moq_mux::Binding>,
		_building: Built,
		epoch: u64,
		read: InitRead,
	},
	Done,
}

impl LoadInit {
	fn poll(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<Arc<Init>>>> {
		let result = ready!(self.0.poll(rendition, waiter));
		// Releases the build as the load returns.
		self.0 = Loading::Done;
		Poll::Ready(result)
	}
}

impl Loading {
	fn poll(&mut self, rendition: &Rendition, waiter: &kio::Waiter) -> Poll<Result<Option<Arc<Init>>>> {
		loop {
			match self {
				Self::Start => {
					let binding = rendition.authorize()?;
					if rendition.media.is_minted() {
						return Poll::Ready(Ok(None));
					}
					// A transmuxed segment can cache the init while another bootstrap holds
					// `building`, blocked on an unfinished group.
					if let Some(init) = rendition.run().init {
						return Poll::Ready(Ok(Some(init)));
					}
					*self = Self::Holding(binding);
				}
				Self::Holding(binding) => {
					let building = ready!(rendition.building.poll_hold(waiter));
					let run = rendition.run();
					if let Some(init) = run.init {
						return Poll::Ready(Ok(Some(init)));
					}
					// An out-of-band codec builds its init straight from the catalog; an inline one
					// returns `None` until a keyframe group is read.
					let muxer = rendition.muxer()?;
					if let Some(bytes) = muxer.init()? {
						return Poll::Ready(Ok(Some(rendition.cache_init(run.epoch, bytes))));
					}
					let Some(read) = rendition.init_read(muxer) else {
						return Poll::Ready(Ok(None));
					};
					*self = Self::Reading {
						binding: binding.clone(),
						_building: building,
						epoch: run.epoch,
						read,
					};
				}
				Self::Reading {
					binding, epoch, read, ..
				} => {
					let Some(bytes) = ready!(read.poll(waiter, &rendition.media, binding))? else {
						return Poll::Ready(Ok(None));
					};
					return Poll::Ready(Ok(Some(rendition.cache_init(*epoch, bytes))));
				}
				#[expect(clippy::panic, reason = "the caller must stop polling after Ready")]
				Self::Done => panic!("polled a finished init load"),
			}
		}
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

/// Builds an init in the background, holding the build until it ends; see
/// [`Rendition::start_init`].
struct InitBuild {
	_building: Built,
	read: InitRead,
	media: Arc<Media>,
	binding: Arc<moq_mux::Binding>,
	rendition: Weak<Rendition>,
	name: String,
	epoch: u64,
}

impl kio::Task for InitBuild {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		match ready!(self.read.poll(waiter, &self.media, &self.binding)) {
			Ok(Some(bytes)) => {
				if let Some(rendition) = self.rendition.upgrade() {
					rendition.cache_init(self.epoch, bytes);
				}
			}
			Ok(None) => {}
			Err(err) => tracing::warn!(rendition = %self.name, %err, "failed to build init segment"),
		}
		Poll::Ready(())
	}
}

#[cfg(test)]
impl Rendition {
	/// The rows this identity lists itself, oldest first.
	pub(crate) fn rows(&self) -> Vec<segments::Row> {
		self.live.window().segments
	}

	/// The segment open for its parts to be served, if any.
	pub(crate) fn open_segment(&self) -> Option<u64> {
		self.live.open_segment()
	}

	/// The current CMAF init segment, whatever its hash, built on first request and cached.
	pub(crate) async fn latest_init(&self) -> Result<Option<Bytes>> {
		let mut load = LoadInit::default();
		kio::wait(|waiter| self.poll_latest_init(waiter, &mut load)).await
	}

	/// Fetch and transmux the segment numbered `segment` on the track tagged `tag`, whatever the
	/// run.
	pub(crate) async fn numbered(&self, tag: &str, segment: u64) -> Result<Option<Bytes>> {
		let Some(mut fetch) = self.fetch_numbered(tag, segment)? else {
			return Ok(None);
		};
		kio::wait(|waiter| fetch.poll(self, waiter)).await
	}

	/// Fetch and transmux `row`'s groups.
	pub(crate) async fn fetch(&self, row: &segments::Row) -> Result<Option<Bytes>> {
		let mut fetch = Fetch::new(row.clone());
		kio::wait(|waiter| fetch.poll(self, waiter)).await
	}

	/// Start fetching the segment `id` names without awaiting it, as a request still under way
	/// does, or `None` when nothing would be fetched.
	pub(crate) fn start_segment(self: &Arc<Self>, id: &segments::Id) -> Result<Option<segments::Parts>> {
		self.share(id, true, true)
	}

	/// Fetch the listed segment numbered `segment`.
	pub(crate) async fn listed_segment(&self, segment: u64) -> Result<Option<Bytes>> {
		let tag = self
			.live
			.window()
			.segments
			.into_iter()
			.find(|row| row.segment == segment)
			.map_or_else(|| self.tag.clone(), |row| row.tag);
		self.numbered(&tag, segment).await
	}

	/// Fetch the listed segment starting at `time` milliseconds.
	pub(crate) async fn listed_segment_at(&self, time: u64) -> Result<Option<Bytes>> {
		let tag = self
			.live
			.window()
			.segments
			.into_iter()
			.find(|row| super::span(row.media).as_millis() as u64 == time)
			.map_or_else(
				|| self.segment_tag(self.media.source().and_then(|source| source.identity).as_ref()),
				|row| row.tag,
			);
		let Some(mut fetch) = self.fetch_at(&tag, segments::At::Pts(time))? else {
			return Ok(None);
		};
		kio::wait(|waiter| fetch.poll(self, waiter)).await
	}
}

/// How many leading rows of `segments` a jump in their numbering cuts off, looking only at the
/// first `inherited` rows and the one after them.
///
/// A media playlist numbers its rows from the first one's segment, so rows listed before a jump
/// would shift every later row's media sequence number once they slide out.
fn broken(segments: &[u64], inherited: usize) -> usize {
	(1..segments.len().min(inherited + 1))
		.rev()
		.find(|&i| segments[i - 1].checked_add(1) != Some(segments[i]))
		.unwrap_or(0)
}

/// Ready once the rendition is retired with no segment left waiting to list, or is gone.
fn poll_retired(claim: &kio::Consumer<Claim>, waiter: &kio::Waiter) -> Poll<()> {
	// A closed channel means the rendition is gone, which ends the watch all the same.
	match claim.poll(waiter, |claim| match claim.retired && !claim.pending {
		true => Poll::Ready(()),
		false => Poll::Pending,
	}) {
		Poll::Ready(_) => Poll::Ready(()),
		Poll::Pending => Poll::Pending,
	}
}

/// Follows a rendition's media track into its window, numbering its groups on the grid, until the
/// track ends or fails.
///
/// A segment is listed once a later one starts, which bounds its groups and its `EXTINF`, once its
/// newest group's GROUP_END reaches the next line, or once the track ends. A later one starts with
/// the group after it, as soon as a frame of that group passes the next line, so the newest group's
/// frames are read as they arrive. That group is taken only once the one before it ended or was
/// given up, so a segment it completes has the content end its fragment reads. A watcher joining mid-segment can't know the groups before its
/// first, so it lists nothing before the first segment it knows whole (see [`grid::Slot::Media`]):
/// another edge lists that segment whole, and the same URL must name the same bytes everywhere.
struct WatchMedia {
	rendition: Weak<Rendition>,
	claim: kio::Consumer<Claim>,
	/// Taken from the rendition on the first poll.
	follow: Option<Follow>,
	/// The rendition's media and the binding it is read through, held while the watch runs.
	held: Option<(Arc<Media>, Arc<moq_mux::Binding>)>,
	groups: Option<index::Reader>,
	source: Option<GroupTrack>,
	/// How far behind the live edge the watcher joins, in the track's timescale, `None` for an
	/// untimed track.
	reach: Option<u64>,
	largest: Option<u64>,
	reset: Option<u64>,
	caught_up: Option<u64>,
	step: Step,
}

/// Active upstream probe over a non-skipped reader gap.
struct Recovery {
	span: Span,
	range: std::ops::Range<u64>,
	cursor: u64,
}

/// Where a [`WatchMedia`] is.
enum Step {
	Start,
	/// Waiting for the predecessor to list all it will.
	Previous(Arc<Rendition>),
	Bind,
	/// Waiting for the bound broadcast to serve the track.
	Track,
	Subscribing(index::Opening),
	/// Asking the bound publisher for a reader gap before deciding whether it is unsafe.
	Recover(Box<Recovery>),
	/// Waiting for the next group, reading the newest one's frames as they arrive.
	Next,
	/// Reading a group's first frame, which places it (returning to recovery when set).
	First(index::Group, Option<Box<Recovery>>),
	/// A possible marker is ambiguous only if it is the only frame and there is no GROUP_END.
	Candidate(moq_net::meta::Group, index::Headers, moq_net::frame::Info),
	/// A marker probe can fail at either fetch acceptance or the first frame.
	Marker(Probe, Box<moq_net::meta::Group>, index::Headers, moq_net::frame::Info),
	/// Fetch the final group to determine the duration of its last sample.
	Tail(moq_net::track::Fetching),
	/// Reading the last group to its end once the track ended, for where its content ends.
	End(moq_net::group::Consumer, Option<Reach>),
}

enum Probe {
	Fetch(moq_net::track::Fetching),
	Read(moq_net::group::Consumer),
}

impl Probe {
	/// The group's first frame, or `None` for an empty group.
	fn poll_first(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<moq_net::frame::Frame>>> {
		if let Self::Fetch(fetch) = self {
			*self = Self::Read(ready!(kio::Task::poll(fetch, waiter))?);
		}
		let Self::Read(group) = self else {
			unreachable!("fetched above");
		};
		group.poll_read_frame(waiter)
	}
}

impl Rendition {
	fn probe(
		&self,
		track: &moq_net::track::Consumer,
		start: u64,
		reason: &'static str,
	) -> kio::Pending<moq_net::track::Fetching> {
		let probes = self.probes.fetch_add(1, Ordering::Relaxed) + 1;
		tracing::debug!(track = %self.track(), start, reason, probes, "probing media for the HLS index");
		track.fetch_group(start, None)
	}
}

/// A group read, and where it starts unless it is a marker.
type Read = (u64, Option<At>);

/// What a [`WatchMedia`] numbers its groups with, and how far it got.
struct Follow {
	track: String,
	interval: Duration,
	container: Arc<moq_mux::catalog::hang::Wire>,
	/// Reads each group's picture size.
	probe: Option<Muxer>,
	/// The next segment listed starts a new discontinuity.
	broken: bool,
	/// The last group a predecessor on the same track read: only later ones are this identity's.
	after: Option<u64>,
	grid: grid::Grid,
	/// The newest group, its first frame's pts, and what that frame reached, read again for its
	/// content's end if the track ends after it, and the gap from the group before it.
	latest: Option<(index::Group, moq_net::Timestamp, Reach)>,
	/// The newest group again, with the timescale its GROUP_END counts in, waiting for it to end;
	/// `None` once it did, or on a track without a timescale.
	ending: Option<(index::Group, moq_net::Timescale)>,
	/// A successor can bound a failed group, but track completion cannot.
	end: moq_net::Result<Option<moq_net::Timestamp>>,
	/// The picture size the newest group declared in band, from the catalog's until one does, and
	/// the newest group declaring another.
	size: Option<(u32, u32)>,
	resized: Option<u64>,
	spacing: Option<Duration>,
	/// Nothing is listed before the first segment this watcher saw start.
	whole: bool,
	/// Whether the newest group's frames are still read as they arrive, which may place it before
	/// its successor starts.
	reading: bool,
	/// Start key and declared GROUP_END (in track key units) of the most recently placed group,
	/// whose span `(start + 1)..end` proves intervening keys empty without a skip record.
	last_group: Option<u64>,
	group_end: Option<u64>,
	/// Outstanding transition gap not yet proven empty by GROUP_END or SUBSCRIBE_SKIP. Bounded to
	/// one range (O(1)) and cleared once proven or committed as a continuity break before the next
	/// group or track end.
	pending_gap: Option<std::ops::Range<u64>>,
	/// Bounded skip range proven on the payload track during `Step::Recover` since the last placed
	/// group. Metadata-indexed (`Headers`) renditions keep separate skip tables on `meta` vs payload,
	/// so retaining this range lets `Step::Next` recognize a payload-proven skipped pause before
	/// placing the next group.
	recovered_skip: Option<std::ops::Range<u64>>,
	/// The segment tag for this watch, incorporating any pinned non-minted sibling identity.
	tag: Arc<str>,
}

impl Follow {
	fn new(rendition: &Rendition) -> Self {
		Self {
			track: rendition.track().to_string(),
			interval: rendition.interval,
			container: rendition.container.clone(),
			probe: None,
			broken: false,
			after: None,
			grid: grid::Grid::new(rendition.segment, segments::MAX_SEGMENTS),
			latest: None,
			ending: None,
			end: Ok(None),
			size: match &rendition.config {
				Config::Video(config) => config.coded_width.zip(config.coded_height),
				_ => None,
			},
			resized: None,
			spacing: None,
			whole: false,
			reading: false,
			last_group: None,
			group_end: None,
			pending_gap: None,
			recovered_skip: None,
			tag: rendition.tag.clone(),
		}
	}

	/// Place a group by its start and list what that places; `Some` once the watch is done.
	fn first(&mut self, rendition: &Weak<Rendition>, group: index::Group, first: Option<First>) -> Option<Result<()>> {
		let Some(first) = first else {
			tracing::warn!(track = %self.track, group = group.start(), "skipping a group without a timed first frame");
			return None;
		};
		let (slots, read, size) = match first {
			// A discontinuity marker carries no media: the content before it ends there, and the
			// grid numbers what resumes by its own timestamps, as every edge does.
			First::Marker(at) => {
				self.latest = None;
				self.ending = None;
				self.end = Ok(None);
				self.reading = false;
				self.last_group = Some(group.start());
				self.group_end = None;
				self.recovered_skip = None;
				(self.grid.stop(at), (group.start(), None), None)
			}
			First::Media(pts, media, reach, declared, scale) => {
				let sequence = group.start();
				if let Some((_, previous, _)) = &self.latest {
					self.spacing = media.checked_sub(*previous).ok().map(super::span).or(self.spacing);
				}
				let mut slots = self.grid.group(sequence, pts, media);
				// A fragment carrying the whole group may already pass the next line.
				slots.extend(self.grid.reach(reach.newest().unwrap_or(media)));
				if let Some(size) = declared
					&& self.size != Some(size)
				{
					self.size = Some(size);
					self.resized = Some(sequence);
				}
				self.ending = scale.map(|scale| (group.clone(), scale));
				self.end = Ok(None);
				self.latest = Some((group, media, reach));
				self.reading = true;
				self.last_group = Some(sequence);
				self.group_end = None;
				self.recovered_skip = None;
				(slots, (sequence, Some(At { place: pts, media })), declared)
			}
		};
		self.list(rendition, slots, Some(read), size, false)
	}

	/// Subtract the span proven empty by the previous group's declared GROUP_END from `range`.
	fn clip_group_end(&self, mut range: std::ops::Range<u64>) -> std::ops::Range<u64> {
		if let (Some(start), Some(end)) = (self.last_group, self.group_end) {
			let after = start.saturating_add(1);
			if range.start >= after && range.start < end {
				range.start = range.start.max(end).min(range.end);
			}
		}
		range
	}

	/// Record an unproven key range for the current transition and immediately abort any open
	/// segment so no unproven bytes reach an active streaming GET.
	fn record_unproven(&mut self, rendition: &Weak<Rendition>, range: std::ops::Range<u64>) {
		let range = self.clip_group_end(range);
		if range.is_empty() {
			return;
		}
		self.pending_gap = Some(match self.pending_gap.take() {
			Some(existing) => existing.start.min(range.start)..existing.end.max(range.end),
			None => range,
		});
		if let Some(rendition) = rendition.upgrade() {
			rendition.live.set_open(None);
		}
	}

	/// Drain late skips when a transition gap is pending, clearing it (and restoring open-segment
	/// serving) if GROUP_END plus SUBSCRIBE_SKIP now prove the range empty.
	fn try_prove_pending(&mut self, rendition: &Weak<Rendition>, groups: &mut index::Reader, waiter: &kio::Waiter) {
		if self.pending_gap.is_none() {
			return;
		}
		while let Poll::Ready(Some(skip)) = groups.poll_next_skip(waiter) {
			if let Some(gap) = self.pending_gap.as_mut() {
				if skip.start <= gap.start && skip.end > gap.start {
					gap.start = skip.end.min(gap.end);
				}
				if skip.start < gap.end && skip.end >= gap.end {
					gap.end = skip.start.max(gap.start);
				}
			}
		}
		let Some(gap) = self.pending_gap.clone() else {
			return;
		};
		let gap = self.clip_group_end(gap);
		if gap.is_empty() || groups.is_skipped(gap.clone()) {
			self.pending_gap = None;
			if let Some(rendition) = rendition.upgrade() {
				let claim = rendition.claim();
				let open = self.open(&rendition, &claim);
				rendition.live.set_open(open);
			}
		} else {
			self.pending_gap = Some(gap);
		}
	}

	/// Record a skip range proven on the payload track during `Step::Recover`, merging contiguous,
	/// overlapping, or `groups`-skipped-bridged spans into one bounded range. If an intervening
	/// non-skipped gap prevents merging in O(1), record the overwritten span as unproven so a
	/// later skip on the intervening gap breaks continuity rather than silently misplacing a
	/// pending off-grid group.
	fn record_recovered_skip(
		&mut self,
		rendition: &Weak<Rendition>,
		groups: &index::Reader,
		range: std::ops::Range<u64>,
	) {
		if range.is_empty() {
			return;
		}
		let Some(existing) = self.recovered_skip.take() else {
			self.recovered_skip = Some(range);
			return;
		};
		let (first, second) = if existing.start <= range.start {
			(existing, range)
		} else {
			(range, existing)
		};
		if first.end >= second.start || groups.is_skipped(first.end..second.start) {
			self.recovered_skip = Some(first.start..first.end.max(second.end));
		} else {
			self.record_unproven(rendition, first);
			self.recovered_skip = Some(second);
		}
	}

	/// Whether `range` is proven skipped by `recovered_skip` plus `is_skipped` (covering pauses
	/// split between payload recovery and metadata skips).
	fn is_range_skipped(&self, range: std::ops::Range<u64>, is_skipped: impl Fn(std::ops::Range<u64>) -> bool) -> bool {
		if range.is_empty() {
			return true;
		}
		if let Some(recovered) = &self.recovered_skip
			&& recovered.start < range.end
			&& recovered.end > range.start
		{
			let left = range.start..range.end.min(recovered.start);
			let right = range.start.max(recovered.end)..range.end;
			return (left.is_empty() || is_skipped(left)) && (right.is_empty() || is_skipped(right));
		}
		is_skipped(range)
	}

	/// Commit any still-unproven transition gap as a continuity break before placing a later group
	/// or ending the track.
	fn commit_unproven(
		&mut self,
		rendition: &Weak<Rendition>,
		is_skipped: impl Fn(std::ops::Range<u64>) -> bool,
	) -> Option<Result<()>> {
		let gap = self.pending_gap.take()?;
		let gap = self.clip_group_end(gap);
		if self.is_range_skipped(gap, is_skipped) {
			return None;
		}
		self.break_continuity(rendition)
	}

	/// A skip rules out intervening starts, not samples: stop a pending off-grid group at its
	/// declared `GROUP_END` when the range between that end and `next_start` is declared skipped,
	/// so recovery and live reads place the pending group identically.
	fn stop_before_skipped(
		&mut self,
		rendition: &Weak<Rendition>,
		next_start: u64,
		is_skipped: impl Fn(std::ops::Range<u64>) -> bool,
	) -> Option<Result<()>> {
		if self.grid.pending()
			&& let Ok(Some(end)) = self.end
			&& end.value() < next_start
			&& self.is_range_skipped(end.value()..next_start, is_skipped)
		{
			let slots = self.grid.stop(end);
			return self.list(rendition, slots, None, None, false);
		}
		None
	}

	fn break_continuity(&mut self, rendition: &Weak<Rendition>) -> Option<Result<()>> {
		let slots = self.grid.break_continuity();
		self.pending_gap = None;
		self.recovered_skip = None;
		self.latest = None;
		self.ending = None;
		self.end = Ok(None);
		self.reading = false;
		self.last_group = None;
		self.group_end = None;
		if let Some(rendition) = rendition.upgrade() {
			// An active GET may already have borrowed the open segment. Clear it before listing any
			// replacement state so no unproven bytes reach response headers or the body.
			rendition.live.set_open(None);
		}
		self.list(rendition, slots, None, None, false)
	}

	/// Keep the group in its segment so a missing payload cannot become a gap or a short fragment.
	fn unavailable(
		&mut self,
		rendition: &Weak<Rendition>,
		group: moq_net::meta::Group,
		format: index::Headers,
		header: moq_net::frame::Info,
		err: moq_net::Error,
	) -> Option<Result<()>> {
		let first = First::header(group.start, header);
		let done = self.first(rendition, index::Group::Headers(group, format), first);
		self.reading = false;
		self.ending = None;
		self.end = Err(err);
		done
	}

	/// Wait for the newest group to end, so its GROUP_END may complete its segment before its
	/// successor starts; the segments that completes. A group that failed or declared no end leaves
	/// its segment to its successor. Its successor is placed only after this, so the content end
	/// listed is the one the fragment reads from the group when fetched (see [`Fetch`]): its
	/// GROUP_END, else the successor's start. An untimed group has no end to wait for, so it is
	/// left to its successor at once.
	///
	/// Leave an in-band resize unlisted until the catalog can hand it to the successor.
	fn poll_end(&mut self, waiter: &kio::Waiter) -> Poll<Vec<grid::Slot>> {
		let Some((group, scale)) = &mut self.ending else {
			return Poll::Ready(Vec::new());
		};
		let raw = ready!(group.poll_end(waiter));
		self.group_end = raw.as_ref().ok().copied().flatten();
		self.end = raw.map(|end| end.and_then(|end| moq_net::Timestamp::new(end, *scale).ok()));
		self.ending = None;
		let Ok(end) = self.end else {
			return Poll::Ready(Vec::new());
		};
		let unplaced = self.grid.unplaced();
		let resizing = self
			.resized
			.zip(unplaced)
			.is_some_and(|(resized, first)| resized >= first);
		let slots = match (end, resizing) {
			(Some(end), false) => self.grid.end(end),
			(Some(end), true) => {
				self.grid.declare(end);
				Vec::new()
			}
			(None, _) => Vec::new(),
		};
		Poll::Ready(slots)
	}

	fn finish(
		&mut self,
		rendition: &Weak<Rendition>,
		reach: Option<moq_net::Timestamp>,
		end: Option<moq_net::Timestamp>,
	) -> Poll<Result<()>> {
		let slots = self.grid.finish(reach, end);
		Poll::Ready(
			self.list(rendition, slots, None, None, true)
				.expect("an ended track ends the watch"),
		)
	}

	/// List what `slots` place, after reading the group `read` whose keyframe declares `size`,
	/// and which segment is open; `Some` once the watch is done.
	fn list(
		&mut self,
		rendition: &Weak<Rendition>,
		slots: Vec<grid::Slot>,
		read: Option<Read>,
		size: Option<(u32, u32)>,
		ended: bool,
	) -> Option<Result<()>> {
		let done = self.place(rendition, slots, read, size, ended);
		if let Some(rendition) = rendition.upgrade() {
			// Held while publishing it, so a retire sees no segment open past it.
			let claim = rendition.claim();
			let open = match done {
				None => self.open(&rendition, &claim),
				Some(_) => None,
			};
			rendition.live.set_open(open);
		}
		done
	}

	/// The open segment whose parts may be served before it is listed: every group it will hold is
	/// known (see [`grid::Slot::Media`]'s `whole`), and it is a segment this identity lists, as
	/// [`place`](Self::place) would once it completes, through the groups it will list.
	fn open(&self, rendition: &Rendition, claim: &Claim) -> Option<segments::Open> {
		let (segment, groups, whole) = self.grid.opened()?;
		if self.pending_gap.is_some() {
			return None;
		}
		if let (Some(covered), Some(start)) = (claim.covered, self.grid.open_start())
			&& super::span(covered).saturating_sub(super::span(start)) > rendition.segment / grid::SLACK
		{
			return None;
		}
		if segment < claim.start || !whole {
			return None;
		}
		// The first segment listed holds only this identity's groups.
		let own = self.whole
			|| self
				.after
				.is_none_or(|after| groups.first().is_some_and(|first| first > after));
		if !own || groups.len() as u64 > rendition.max_groups() {
			return None;
		}
		let mut groups = groups.clone();
		// Retired, it lists only the groups it had read, the rest being the replacement's.
		if claim.retired {
			groups = groups.through(claim.boundary?);
		}
		// A group declaring a picture size this config doesn't may start a replacement's segments
		// instead (see `Rendition::handover`).
		let size = match &rendition.config {
			Config::Video(config) => config.coded_width.zip(config.coded_height),
			Config::Audio(_) => None,
		};
		if let Some(resized) = claim.resized.as_ref().filter(|resized| Some(resized.size) != size) {
			let first = groups.first()?;
			if resized.group == first {
				return None;
			}
			if resized.group > first {
				groups = groups.through(resized.group - 1);
			}
		}
		groups.first()?;
		Some(segments::Open {
			tag: self.tag.clone(),
			segment,
			groups,
			broken: self.broken,
		})
	}

	/// List what `slots` place, after reading the group `read` whose keyframe declares `size`;
	/// `Some` once the watch is done.
	fn place(
		&mut self,
		rendition: &Weak<Rendition>,
		slots: Vec<grid::Slot>,
		read: Option<Read>,
		size: Option<(u32, u32)>,
		ended: bool,
	) -> Option<Result<()>> {
		let Self {
			track,
			grid,
			broken,
			whole,
			after,
			tag,
			..
		} = self;
		let after = *after;
		let Some(rendition) = rendition.upgrade() else {
			return Some(Ok(()));
		};
		// Listing may release a predecessor whose rows slid out and are past their grace. Its last
		// reference drops after the claim below, since closing its own claim would nest the two.
		let _lineage = rendition.lineage();
		// Held while listing, so a retire sees exactly what this identity lists.
		let mut claim = rendition.claim();
		// Retired, a group past the last it had read is the replacement's: this identity lists
		// the segments and gaps before the first holding one, and its own part of that one, then
		// stops there.
		let boundary = claim.boundary;
		let theirs = |last: Option<u64>| boundary.is_none_or(|boundary| last.is_some_and(|last| last > boundary));
		if claim.retired
			&& let Some((sequence, Some(at))) = read
			&& theirs(Some(sequence))
		{
			claim.theirs_at = claim.theirs_at.or(Some(at));
		}
		let theirs_at = claim.theirs_at;
		let mut batch = Vec::new();
		for slot in slots {
			let Some(segment) = slot.segment() else {
				batch.clear();
				tracing::warn!(%track, "media timestamps went back; resetting the playlist window");
				rendition.rewind();
				*broken = true;
				*whole = false;
				claim.covered = None;
				continue;
			};
			if segment < claim.start {
				continue;
			}
			let (slot, last) = match slot {
				grid::Slot::Media {
					segment,
					groups,
					pts,
					media,
					start,
					whole,
					..
				} if claim.retired && theirs(groups.last()) => match (boundary, theirs_at) {
					// The replacement can't list this segment's number again, so this identity
					// lists the groups it had read, ending where the replacement's group starts, with
					// its last sample running to the replacement's first frame.
					(Some(boundary), Some(at)) if groups.first().is_some_and(|first| first <= boundary) => {
						let slot = grid::Slot::Media {
							segment,
							groups: groups.through(boundary),
							pts,
							media,
							start,
							end: at.place,
							content: grid::ContentEnd::Inferred(at.media),
							whole,
						};
						(slot, true)
					}
					_ => {
						rendition.push_all(batch);
						return Some(Ok(()));
					}
				},
				slot => (slot, false),
			};
			// Once the playlist has started, any segment whose continuity was not proven whole
			// lists as EXT-X-GAP so divergent truncated bytes are never served under its URL.
			let slot = match slot {
				grid::Slot::Media {
					segment,
					start,
					end,
					whole: false,
					..
				} if *whole => grid::Slot::Gap {
					segment,
					pts: start,
					end,
				},
				slot => slot,
			};
			if !*whole {
				// The first segment listed holds only this identity's groups, and every group of its slot.
				let own = match &slot {
					grid::Slot::Media { groups, whole, .. } => {
						*whole && after.is_none_or(|after| groups.first().is_some_and(|first| first > after))
					}
					_ => false,
				};
				if !own {
					if last {
						rendition.push_all(batch);
						return Some(Ok(()));
					}
					continue;
				}
				*whole = true;
			}
			claim.next = segment + 1;
			let mut row = row(&rendition, tag, slot, *broken, &mut claim.covered);
			if last && row.groups.first().is_some() {
				// Where it stopped reading is this edge's own, so the cut gets a URL of its own.
				row.original = Some(row.tag.clone());
				row.tag = segments::cut(&row.tag, row.groups.last(), row.end).into();
			}
			batch.push(row);
			*broken = false;
			if last {
				rendition.push_all(batch);
				return Some(Ok(()));
			}
		}
		rendition.push_all(batch);
		if claim.retired && grid.open_groups().is_some_and(|groups| theirs(groups.first())) {
			return Some(Ok(()));
		}
		if let Some((sequence, _)) = read {
			claim.seen = Some(sequence);
		}
		if let (Some((group, Some(at))), Some(size)) = (read, size)
			&& claim.size != Some(size)
		{
			claim.size = Some(size);
			claim.resized = Some(Resize { group, at, size });
		}
		claim.unplaced = grid.unplaced().map(|first| (first, grid.open()));
		if !claim.retired
			&& let Some(open) = grid.open()
		{
			claim.next = claim.next.max(open + 1);
		}
		claim.pending = grid.waiting(claim.start);
		if ended {
			return Some(Ok(()));
		}
		None
	}
}

/// How a [`WatchMedia`] watch stopped.
enum WatchEnd {
	/// The media track ended cleanly (or the rendition retired / has no track).
	Ended,
	/// The broadcast ended with nothing ever announcing the one it references.
	Unserved,
	/// Refused because the bound sibling carries a minted identity under `Config::named`: close
	/// the window without ending (`EXT-X-ENDLIST`) or failing (`tracing::error!`) it.
	Minted,
}

impl WatchMedia {
	fn new(rendition: &Arc<Rendition>) -> Self {
		Self {
			rendition: Arc::downgrade(rendition),
			claim: rendition.claim.consume(),
			follow: None,
			held: None,
			groups: None,
			source: None,
			reach: None,
			largest: None,
			reset: None,
			caught_up: None,
			step: Step::Start,
		}
	}

	fn mark_caught_up(&mut self, start: u64) {
		let Some(follow) = self.follow.as_ref() else {
			return;
		};
		if follow.last_group != Some(start) || !self.largest.is_some_and(|largest| start >= largest) {
			return;
		}
		if let Some(rendition) = self.rendition.upgrade() {
			let reset = rendition.live.resets();
			if self.caught_up != Some(reset) {
				self.caught_up = Some(reset);
				rendition.mark_caught_up(reset);
				// The backlog is read, so a stuck or missing group holds up the live playlist only as
				// long as a burst may take, not the whole window. A track that already ended refuses the
				// update and has nothing left to wait for.
				if let Some(groups) = self.groups.as_mut() {
					let _ = groups.update(feed(FEED_MAX_DELAY));
				}
			}
		}
	}

	fn poll_watch(&mut self, waiter: &kio::Waiter) -> Poll<Result<WatchEnd>> {
		let ended = |done: Result<()>| done.map(|()| WatchEnd::Ended);
		loop {
			if let Some(rendition) = self.rendition.upgrade() {
				let reset = rendition.live.resets();
				if self.reset != Some(reset) {
					self.reset = Some(reset);
					self.largest = None;
					self.caught_up = None;
				}
			}
			if self.caught_up.is_none()
				&& let Some(groups) = self.groups.as_mut()
				&& let Poll::Ready(Some(position)) = groups.poll_largest(waiter)
			{
				self.largest = Some(position.group);
				// The publisher can report it after the group already landed.
				if let Some(last) = self.follow.as_ref().and_then(|follow| follow.last_group) {
					self.mark_caught_up(last);
				}
			}
			// The playlist still lists the predecessor's segments, so retiring ends it only once the
			// predecessor has listed its last. Until then only dropping the rendition ends the watch.
			let done = match self.step {
				Step::Start | Step::Previous(_) => self.claim.poll_closed(waiter),
				_ => poll_retired(&self.claim, waiter),
			};
			if done.is_ready() {
				return Poll::Ready(Ok(WatchEnd::Ended));
			}
			let follow = self.follow.as_mut().expect("taken on the first poll");
			match &mut self.step {
				Step::Start => {
					// A replacement lists nothing until its predecessor has listed all it will, so
					// their segments never interleave and its own start a new discontinuity: they
					// decode under another init. It then starts where the predecessor finally stopped,
					// and on the same track past the last group the predecessor read, which another
					// config may have muxed.
					let rendition = self.rendition.upgrade();
					follow.broken = rendition.as_ref().is_some_and(|rendition| rendition.claim().broken);
					let previous = rendition.and_then(|rendition| rendition.lineage().pop());
					self.step = match previous {
						Some(previous) => Step::Previous(previous),
						None => Step::Bind,
					};
				}
				Step::Previous(previous) => {
					ready!(previous.live.poll_closed(waiter));
					let (next, boundary, covered) = {
						let claim = previous.claim();
						(claim.next, claim.boundary, claim.covered)
					};
					// The playlist timeline continues even when a new track numbers its groups afresh.
					if let Some(rendition) = self.rendition.upgrade() {
						let mut claim = rendition.claim();
						claim.start = claim.start.max(next);
						claim.next = claim.next.max(next);
						claim.covered = covered;
						if rendition.continues(previous) {
							follow.after = boundary;
						}
					}
					self.step = Step::Bind;
				}
				Step::Bind => {
					let Some(rendition) = self.rendition.upgrade() else {
						return Poll::Ready(Ok(WatchEnd::Ended));
					};
					self.held = Some((rendition.media.clone(), rendition.authorize()?));
					self.step = Step::Track;
				}
				Step::Track => {
					let (media, binding) = self.held.as_ref().expect("bound above");
					let Some(rendition) = self.rendition.upgrade() else {
						return Poll::Ready(Ok(WatchEnd::Ended));
					};
					// The bound broadcast never serves the track: nothing to list. A minted
					// sibling under `Config::named` closes the window without marking it ended.
					let Poll::Ready(track) = media.poll_track_or_refusal(binding, waiter) else {
						// The broadcast ended without its reference ever being served, so nothing
						// will be listed: end, or a recording waits on this rendition for good.
						ready!(rendition.fanout.poll_finished(waiter));
						return match binding.poll_status(waiter) {
							Poll::Ready(moq_mux::binding::Status::Unannounced) => Poll::Ready(Ok(WatchEnd::Unserved)),
							_ => Poll::Pending,
						};
					};
					let Some((broadcast, track)) = track? else {
						return Poll::Ready(Ok(match media.is_minted() {
							true => WatchEnd::Minted,
							false => WatchEnd::Ended,
						}));
					};
					let info = ready!(track.info().into_inner().poll_ok(waiter))?;
					*rendition.max_age.lock().expect("max age lock poisoned") = info.max_age;
					self.source = Some(GroupTrack {
						broadcast: broadcast.clone(),
						track: track.clone().unmetered(),
						timed: info.timescale.is_some(),
					});
					let reach = rendition.reach().as_nanos();
					self.reach = (info.timescale)
						.and_then(|scale| u64::try_from(reach * u128::from(scale.as_u64()) / 1_000_000_000).ok());
					// The binding is settled once here and retained for the watch. A later lookup
					// could silently bind a replacement publisher under the old catalog URL.
					follow.tag = rendition.segment_tag(broadcast.info().identity.as_ref());
					let headers = index::Headers::for_rendition(&rendition).filter(|_| info.timescale.is_some());
					let opening = index::Opening::new(&broadcast, track, headers, feed(rendition.reach()))?;
					if matches!(opening, index::Opening::Payload(_)) {
						follow.probe = rendition.muxer().ok();
					}
					self.step = Step::Subscribing(opening);
				}
				Step::Subscribing(opening) => {
					self.groups = Some(ready!(opening.poll(waiter))?);
					self.step = Step::Next;
				}
				Step::Recover(recovery) => {
					let slots = ready!(follow.poll_end(waiter));
					if !slots.is_empty()
						&& let Some(done) = follow.list(&self.rendition, slots, None, None, false)
					{
						return Poll::Ready(ended(done));
					}
					let groups = self.groups.as_mut().expect("subscribed above");
					follow.try_prove_pending(&self.rendition, groups, waiter);
					let note_unproven =
						|follow: &mut Follow, span: &Span, groups: &index::Reader, hole: std::ops::Range<u64>| {
							let rem = follow.clip_group_end(hole);
							if rem.is_empty() {
								return;
							}
							if span.is_skipped(rem.clone()) {
								follow.record_recovered_skip(&self.rendition, groups, rem);
							} else if !groups.is_skipped(rem.clone()) {
								follow.record_unproven(&self.rendition, rem);
							}
						};
					let item = match ready!(recovery.span.poll_item(waiter)) {
						Ok(item) => item,
						Err(_) => {
							if recovery.cursor < recovery.range.end {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..recovery.range.end);
							}
							self.step = Step::Next;
							continue;
						}
					};
					match item {
						Some(moq_net::track::Item::Group(group)) => {
							if group.start >= recovery.range.end {
								if recovery.cursor < recovery.range.end {
									note_unproven(follow, &recovery.span, groups, recovery.cursor..recovery.range.end);
								}
								self.step = Step::Next;
								continue;
							}
							if group.start < recovery.cursor {
								continue;
							}
							if recovery.cursor < group.start {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..group.start);
							}
							if let Some(done) = follow.commit_unproven(&self.rendition, |r| {
								recovery.span.is_skipped(r.clone()) || groups.is_skipped(r)
							}) {
								return Poll::Ready(ended(done));
							}
							if let Some(done) = follow.stop_before_skipped(&self.rendition, group.start, |r| {
								recovery.span.is_skipped(r.clone()) || groups.is_skipped(r)
							}) {
								return Poll::Ready(ended(done));
							}
							recovery.cursor = group.start.saturating_add(1);
							let Step::Recover(recovery) = std::mem::replace(&mut self.step, Step::Next) else {
								unreachable!("in Recover");
							};
							self.step = Step::First(index::Group::Payload(group), Some(recovery));
						}
						Some(moq_net::track::Item::Gap { range: gap, .. }) => {
							let start = recovery.cursor.max(gap.start).min(recovery.range.end);
							let end = gap.end.min(recovery.range.end);
							// A later SUBSCRIBE_START can start `span`'s placed range past `cursor`
							// without emitting a gap for `cursor..start`; verify that prefix too.
							if recovery.cursor < start {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..start);
							}
							if start < end {
								note_unproven(follow, &recovery.span, groups, start..end);
							}
							recovery.cursor = recovery.cursor.max(end);
						}
						Some(_) => unreachable!("track ordered items are groups or gaps"),
						None => {
							if recovery.cursor < recovery.range.end {
								note_unproven(follow, &recovery.span, groups, recovery.cursor..recovery.range.end);
							}
							self.step = Step::Next;
						}
					}
				}
				Step::Next => {
					// A skip can arrive after its gap was handed out. When a transition gap is
					// pending, poll the independent skip channel before deciding continuity.
					let groups = self.groups.as_mut().expect("subscribed above");
					follow.try_prove_pending(&self.rendition, groups, waiter);
					// The newest group's frames that are in may place it before its successor starts.
					while follow.pending_gap.is_none() && follow.reading && follow.grid.pending() {
						let Some((group, _, reach)) = follow.latest.as_mut() else {
							break;
						};
						let newest = match group.poll_reach(waiter, &follow.container, reach) {
							// FIN can race this read. The completion clone never consumes headers,
							// so wait here until the reader places the group or drains it.
							Poll::Pending if matches!(group, index::Group::Headers(..)) => return Poll::Pending,
							Poll::Pending => break,
							Poll::Ready(Ok(Some(newest))) => newest,
							// A failed last group still fails at track end.
							Poll::Ready(Ok(None) | Err(_)) => {
								follow.reading = false;
								break;
							}
						};
						let slots = follow.grid.reach(newest);
						if let Some(done) = follow.list(&self.rendition, slots, None, None, false) {
							return Poll::Ready(ended(done));
						}
					}
					// It ends before its successor is taken, so a segment that successor completes
					// knows whether a GROUP_END stops its content, as the fragment's last sample
					// reads it. A fetch of that group waits for its end too, so listing waits no
					// longer than serving would. Its end may complete its segment on its own. The
					// successor waits in the subscription meanwhile, which skips it if given up on.
					let slots = ready!(follow.poll_end(waiter));
					if !slots.is_empty()
						&& let Some(done) = follow.list(&self.rendition, slots, None, None, false)
					{
						return Poll::Ready(ended(done));
					}
					let groups = self.groups.as_mut().expect("subscribed above");
					// A segment is listed from the groups that arrive, so one given up on is read past.
					self.step = match ready!(groups.poll_next_item(waiter))? {
						Some(index::Item::Group(group)) => {
							if let Some(done) = follow.commit_unproven(&self.rendition, |r| groups.is_skipped(r)) {
								return Poll::Ready(ended(done));
							}
							if let Some(done) =
								follow.stop_before_skipped(&self.rendition, group.start(), |r| groups.is_skipped(r))
							{
								return Poll::Ready(ended(done));
							}
							Step::First(group, None)
						}
						Some(index::Item::Gap { range, skipped }) => {
							if skipped {
								continue;
							}
							let mut rem = follow.clip_group_end(range);
							// A group that lands below the last one read, such as a join's backlog,
							// is reported once it is too late to place.
							if let Some(last) = follow.last_group {
								rem.start = rem.start.max(last.saturating_add(1));
							}
							// The playlist starts after what the join left out of its reach, rather
							// than missing it.
							if let Some((largest, reach)) = self.largest.zip(self.reach) {
								rem.start = rem.start.max(largest.saturating_sub(reach));
							}
							if rem.is_empty() || groups.is_skipped(rem.clone()) {
								continue;
							}
							// A reader gap is a delivery verdict, not proof that the publisher
							// never made these groups. Ask upstream before declaring it unproven.
							let Some(source) = self.source.as_ref() else {
								follow.record_unproven(&self.rendition, rem);
								continue;
							};
							// An untimed copy's gaps name the keys between groups and lost groups alike,
							// so a gap is no evidence of loss, and asking costs a round trip per group.
							if !source.timed {
								continue;
							}
							let sequence = rem.start;
							let end = rem.end.saturating_sub(1);
							self.step = Step::Recover(Box::new(Recovery {
								span: source.span(sequence, end),
								range: rem,
								cursor: sequence,
							}));
							continue;
						}
						None => {
							if let Some(done) = follow.commit_unproven(&self.rendition, |r| groups.is_skipped(r)) {
								return Poll::Ready(ended(done));
							}
							let end = follow.end.clone()?;
							match follow.latest.take() {
								// The live reader already checked every timestamp needed to place it.
								// A declared end also gives the last sample's end without a fetch.
								Some((index::Group::Headers(..), _, _)) if end.is_some() => {
									return follow.finish(&self.rendition, None, end).map(ended);
								}
								None => return follow.finish(&self.rendition, None, None).map(ended),
								Some((index::Group::Payload(group), _, reach)) => Step::End(group, Some(reach)),
								Some((index::Group::Headers(group, _), _, _)) => {
									// Wire times are running maxima for reordered samples. Only the
									// payload gives true PTS spacing, Opus durations and stop markers.
									let index::Reader::Headers(_, track, _) = groups else {
										unreachable!()
									};
									let Some(rendition) = self.rendition.upgrade() else {
										return Poll::Ready(Ok(WatchEnd::Ended));
									};
									Step::Tail(rendition.probe(track, group.start, "tail").into_inner())
								}
							}
						}
					};
				}
				Step::First(group, recovery) => {
					let start = group.start();
					let first = match group {
						index::Group::Payload(group) => match ready!(group.poll_read_frame(waiter)) {
							Ok(frame) => frame.and_then(|frame| {
								first_frame(&follow.container, group.start, frame, follow.probe.as_mut())
							}),
							Err(_) if recovery.is_some() => {
								let start = group.start;
								follow.record_unproven(&self.rendition, start..start.saturating_add(1));
								let Step::First(_, Some(recovery)) = std::mem::replace(&mut self.step, Step::Next)
								else {
									unreachable!("in First with recovery");
								};
								self.step = Step::Recover(recovery);
								continue;
							}
							Err(err) => return Poll::Ready(Err(err.into())),
						},
						// A reader joining mid-group has no keyframe or discontinuity to place.
						index::Group::Headers(group, _) if group.index() != 0 => None,
						index::Group::Headers(group, format) => match ready!(group.poll_next_header(waiter))? {
							Some(header) => match format.first(group.start, header) {
								index::Start::Placed(first) => first,
								index::Start::Check(header) => {
									self.step = Step::Candidate(group.clone(), *format, header);
									continue;
								}
							},
							None => None,
						},
					};
					let Step::First(group, recovery) = std::mem::replace(&mut self.step, Step::Next) else {
						unreachable!("reading the first frame");
					};
					if let Some(recovery) = recovery {
						self.step = Step::Recover(recovery);
					}
					let done = follow.first(&self.rendition, group, first);
					self.mark_caught_up(start);
					if let Some(done) = done {
						return Poll::Ready(ended(done));
					}
				}
				Step::Candidate(group, format, header) => {
					let second = match ready!(group.poll_next_header(waiter)) {
						Ok(second) => second,
						Err(err) => {
							let done = follow.unavailable(&self.rendition, group.clone(), *format, *header, err);
							self.step = Step::Next;
							if let Some(done) = done {
								return Poll::Ready(ended(done));
							}
							continue;
						}
					};
					// A marker can end at its own timestamp. Only a later end declares
					// presentation time for a lone frame.
					if second.is_none() && group.end().is_none_or(|end| end == header.timestamp.value()) {
						let Some(index::Reader::Headers(_, track, _)) = &self.groups else {
							unreachable!()
						};
						let Some(rendition) = self.rendition.upgrade() else {
							return Poll::Ready(Ok(WatchEnd::Ended));
						};
						self.step = Step::Marker(
							Probe::Fetch(rendition.probe(track, group.start, "marker").into_inner()),
							Box::new(group.clone()),
							*format,
							*header,
						);
						continue;
					}
					let mut first = First::header(group.start, *header);
					if let (Some(First::Media(_, _, reach, ..)), Some(second)) = (&mut first, second) {
						reach.stamps.extend(second.timestamp.as_nanos().ok());
					}
					let group = index::Group::Headers(group.clone(), *format);
					self.step = Step::Next;
					let start = group.start();
					if let Some(done) = follow.first(&self.rendition, group, first) {
						return Poll::Ready(ended(done));
					}
					self.mark_caught_up(start);
				}
				Step::Marker(probe, group, format, header) => {
					let done = match ready!(probe.poll_first(waiter)) {
						Ok(frame) => {
							let Probe::Read(payload) = probe else {
								unreachable!("read its first frame");
							};
							let start = payload.start;
							let first = frame.and_then(|frame| first_frame(&follow.container, start, frame, None));
							let done = follow.first(&self.rendition, index::Group::Payload(payload.clone()), first);
							self.step = Step::Next;
							self.mark_caught_up(start);
							done
						}
						Err(err) => {
							let done = follow.unavailable(&self.rendition, (**group).clone(), *format, *header, err);
							self.step = Step::Next;
							done
						}
					};
					if let Some(done) = done {
						return Poll::Ready(ended(done));
					}
				}
				Step::Tail(fetch) => {
					self.step = Step::End(ready!(kio::Task::poll(fetch, waiter))?, Some(Reach::default()));
				}
				Step::End(group, reach) => {
					if let Ok(Some(end)) = follow.end
						&& !follow.grid.pending()
					{
						return follow.finish(&self.rendition, None, Some(end)).map(ended);
					}
					// Read once the track has ended so every frame is in. Fails when the group does:
					// its last segment would otherwise be listed complete but truncated.
					let reach_mut = reach.as_mut().expect("read to its end once");
					while let Some(frame) = ready!(group.poll_read_frame(waiter))? {
						// The container says what a frame holds: a marker's payload is empty only once decoded.
						if let Ok(decoded) = moq_mux::container::Container::decode(&*follow.container, frame) {
							reach_mut.add(decoded);
						}
					}
					let (reach, end) = reach
						.take()
						.expect("read to its end once")
						.finish(follow.spacing, follow.interval);
					return follow.finish(&self.rendition, reach, end).map(ended);
				}
			}
		}
	}
}

impl kio::Task for WatchMedia {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		if self.follow.is_none() {
			let Some(follow) = self.rendition.upgrade().map(|rendition| Follow::new(&rendition)) else {
				return Poll::Ready(());
			};
			self.follow = Some(follow);
		}
		let result = ready!(self.poll_watch(waiter));
		let Some(rendition) = self.rendition.upgrade() else {
			return Poll::Ready(());
		};
		let track = self.follow.take().expect("taken on the first poll").track;
		match result {
			Ok(WatchEnd::Ended) => rendition.end(),
			Ok(WatchEnd::Unserved) => rendition.live.unserve(),
			// A minted sibling refused under `Config::named` closes the window without marking it
			// ended (`EXT-X-ENDLIST`) or logging a media failure.
			Ok(WatchEnd::Minted) => {}
			// A bound sibling that ended takes its track down with it: that ended the rendition,
			// whose retained rows drain, rather than failing it. A window cut or failed already
			// keeps how it stopped.
			Err(_) if !rendition.media.admits(&rendition.live) => {}
			// Never retried (the origin already rides out transient source failures), and not
			// papered over with gaps: the rendition's playlist answers the error.
			Err(err) => {
				tracing::error!(%track, %err, "media track failed; failing the rendition's playlist");
				rendition.fail(crate::Error::MediaFailed {
					track,
					source: Box::new(err),
				});
			}
		}
		rendition.close();
		Poll::Ready(())
	}
}

/// What a group's frames reach: the timestamps of its samples, where one ends explicitly, and a
/// discontinuity marker, read as they are decoded.
#[derive(Default)]
struct Reach {
	/// The newest samples' pts, in nanoseconds, at most twice [`Reach::KEEP`].
	stamps: Vec<u128>,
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
	const KEEP: usize = 64;

	/// Count every sample `frames` decodes to.
	fn add(&mut self, frames: Vec<moq_mux::container::Frame>) {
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
	fn newest(&self) -> Option<moq_net::Timestamp> {
		self.stamps.iter().max().copied().map(super::timestamp)
	}

	/// Where the last sample starts, which places the group on the grid, and where the content
	/// ends, which times its segment.
	///
	/// A duration marker is both. Otherwise the end is the latest a sample states, else its newest
	/// sample plus the shortest spacing between them, else `spacing`, the gap from the group
	/// before, capped at `interval` so a lone frame after a long group never claims its length.
	fn finish(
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
		(Some(super::timestamp(newest)), end.map(super::timestamp))
	}
}

/// What a group's first frame holds.
enum First {
	/// Media: its place, the group's start or else its first sample's pts, then its first sample's
	/// pts, with what its samples reach, the picture size its keyframe declares, and the timescale
	/// its start and end count in, which a scale-less session has none of.
	Media(
		moq_net::Timestamp,
		moq_net::Timestamp,
		Reach,
		Option<(u32, u32)>,
		Option<moq_net::Timescale>,
	),
	/// A discontinuity marker, a frame with no payload: the content stops at its timestamp.
	Marker(moq_net::Timestamp),
}

/// The first frame of the group keyed `start`, or `None` when it can't be read. `probe` reads its
/// picture size; one it can't parse declares none, leaving the hand-over to arrival order.
fn first_frame(
	container: &moq_mux::catalog::hang::Wire,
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
	let mut reach = Reach::default();
	reach.add(decoded);
	Some(First::Media(place, pts, reach, size, scale))
}

/// The row listing `slot` live, starting a new discontinuity when `broken`.
fn row(
	rendition: &Rendition,
	tag: &Arc<str>,
	slot: grid::Slot,
	broken: bool,
	covered: &mut Option<moq_net::Timestamp>,
) -> segments::Row {
	let mut row = timed_row(rendition, rendition.target_duration, tag, slot, covered);
	// A final group may exceed the target even without borrowing from a gap.
	if !row.stop && row.duration.as_secs_f64().round() as u64 > rendition.target_duration {
		rendition.overrun(row.segment, row.duration);
	}
	row.discontinuity = rendition.fanout.stamp(&rendition.key(), broken, row.end);
	row.broken = broken;
	row
}

/// The row listing `slot`, extended over the slots its media covers up to `target` seconds. It
/// continues the row before it.
fn timed_row(
	rendition: &Rendition,
	target: u64,
	tag: &Arc<str>,
	slot: grid::Slot,
	covered: &mut Option<moq_net::Timestamp>,
) -> segments::Row {
	let (segment, groups, pts, media, end, content) = match slot {
		// Listed as a gap rather than as a segment every request for would refuse.
		grid::Slot::Media {
			segment,
			groups,
			start,
			end,
			..
		} if groups.len() as u64 > rendition.max_groups() => {
			tracing::warn!(
				rendition = rendition.name,
				segment,
				?groups,
				"a segment holds more groups than one request fetches; listing it as a gap"
			);
			(segment, Default::default(), start, start, end, None)
		}
		// Timed from where its EXTINF starts, which a group resuming past its line puts at the line.
		grid::Slot::Media {
			segment,
			groups,
			media,
			start,
			end,
			content,
			..
		} => (segment, groups, start, media, end, Some(content)),
		grid::Slot::Gap { segment, pts, end } => (segment, Default::default(), pts, pts, end, None),
		grid::Slot::Reset => unreachable!("a reset lists no row"),
	};
	// A GOP can cross a line before we know whether the next group will leave that
	// slot empty. Credit the media now, then count only uncovered time in later slots.
	// Otherwise hls.js extends EXTINF to the decoded end and counts the gap again.
	let pts = covered.take().filter(|at| *at > pts).unwrap_or(pts);
	let start = super::span(pts);
	let mut end = if end < pts { pts } else { end };
	if let Some(grid::ContentEnd::Declared(at)) = content
		&& at > end
		&& super::span(at) - super::span(end) > rendition.segment / grid::SLACK
		&& super::span(at) - start <= Duration::from_secs(target)
	{
		end = at;
	}
	*covered = Some(end);
	let end = super::span(end);
	let duration = end - start;
	// A replacement track can repeat an entire slot already played on its predecessor.
	// Keep the number, but never offer that media as a zero-duration fragment.
	let content = content.filter(|_| !duration.is_zero());
	let stop = content.is_none();
	segments::Row {
		index: segment,
		segment,
		tag: tag.clone(),
		groups: if stop { Default::default() } else { groups },
		duration,
		pts,
		media: if stop { pts } else { media },
		end,
		discontinuity: 0,
		broken: false,
		stop,
		// Listed once a later segment started or the track ended, so its groups are all complete.
		complete: !stop,
		content: content.map(|end| super::span(end.timestamp())),
		original: None,
	}
}

/// A bound track, with the addressing its group keys support.
#[derive(Clone)]
struct GroupTrack {
	broadcast: moq_net::broadcast::Consumer,
	track: moq_net::track::Consumer,
	timed: bool,
}

impl GroupTrack {
	/// Subscribe to [`Span::subscription`].
	fn span(&self, first: u64, last: impl Into<Option<u64>>) -> Span {
		Span::Subscribing {
			pending: self
				.track
				.subscribe(Span::subscription(first, last.into()))
				.into_inner(),
		}
	}

	/// Look up the one group starting at `sequence`: by key on a timed track, else through a span
	/// of just that group.
	fn lookup(&self, sequence: u64) -> GroupLookup {
		match self.timed {
			true => GroupLookup::Fetch(self.track.fetch_group(sequence, None).into_inner()),
			false => GroupLookup::Subscribe(Box::new(self.span(sequence, sequence))),
		}
	}
}

/// A lookup of one group, by [`GroupTrack::lookup`].
enum GroupLookup {
	Fetch(moq_net::track::Fetching),
	// Prove Send at the existing box so playlist init reads stop here instead
	// of recursing through the ordered subscription.
	Subscribe(Box<dyn std::borrow::BorrowMut<Span> + Send + Sync + std::panic::UnwindSafe + std::panic::RefUnwindSafe>),
}

impl GroupLookup {
	/// The group starting at `sequence`, or the error saying it is unservable, as
	/// [`Span::poll_group`] does.
	fn poll_group(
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

/// An inline-codec init still to be read from media: owned, so a background build waits on it
/// without holding its rendition.
struct InitRead {
	muxer: Muxer,
	/// Groups to try in order (see [`segments::Producer::init_groups`]): a complete group first,
	/// since reading an open one waits for the publisher to finish it.
	groups: std::vec::IntoIter<u64>,
	track: Option<GroupTrack>,
	/// The group being read.
	group: Option<GroupRead>,
}

impl InitRead {
	fn new(muxer: Muxer, groups: Vec<u64>) -> Self {
		Self {
			muxer,
			groups: groups.into_iter(),
			track: None,
			group: None,
		}
	}

	/// Read the groups until one yields the init.
	fn poll(&mut self, waiter: &kio::Waiter, media: &Media, binding: &moq_mux::Binding) -> Poll<Result<Option<Bytes>>> {
		let track = match &self.track {
			Some(track) => track,
			None => match ready!(media.poll_group_track(binding, waiter, false))? {
				Some(track) => self.track.insert(track),
				None => return Poll::Ready(Ok(None)),
			},
		};
		loop {
			let read = match &mut self.group {
				Some(read) => read,
				None => match self.groups.next() {
					Some(sequence) => self.group.insert(GroupRead::lookup(track, sequence)),
					None => return Poll::Ready(Ok(None)),
				},
			};
			let read = ready!(read.poll(waiter, &mut self.muxer, &track.broadcast))?;
			self.group = None;
			// A group gone, before or mid-read, leaves the next candidate to try.
			if read.is_err() {
				continue;
			}
			if let Some(bytes) = self.muxer.init()? {
				return Poll::Ready(Ok(Some(bytes)));
			}
		}
	}
}

/// A subscription to a segment's span of groups, read oldest first.
#[expect(
	clippy::large_enum_variant,
	reason = "one per segment request, and the reading variant is the working state"
)]
enum Span {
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
	fn poll_item(&mut self, waiter: &kio::Waiter) -> Poll<moq_net::Result<Option<moq_net::track::Item>>> {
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
	fn end_at(&mut self, first: u64, last: u64) {
		let subscription = Self::subscription(first, Some(last));
		// An ended track asks for nothing more, so there is nothing to end.
		let _ = match self {
			Self::Subscribing { pending } => pending.update(subscription),
			Self::Reading { ordered, .. } => ordered.update(subscription),
		};
	}

	fn is_skipped(&self, range: std::ops::Range<u64>) -> bool {
		match self {
			Self::Subscribing { .. } => false,
			Self::Reading { ordered, .. } => ordered.is_skipped(range),
		}
	}

	/// The group starting at `sequence`, passing any older one the span starts at, or the error
	/// saying it is unservable, as [`GroupRead::poll`] does.
	fn poll_group(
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
struct GroupRead {
	sequence: u64,
	/// Looks the group up again once a transient failure cuts its read short; taken by that one
	/// retry.
	retry: Option<GroupTrack>,
	/// What a sizing read counted of the copy being read, added to the row's once it is whole.
	counted: Size,
	/// The wire frames the copy found next skips: those a failed copy read into parts already.
	resume: u64,
	state: GroupReading,
}

enum GroupReading {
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
	fn lookup(track: &GroupTrack, sequence: u64) -> Self {
		Self {
			sequence,
			retry: Some(track.clone()),
			counted: Size::default(),
			resume: 0,
			state: GroupReading::Looking(track.lookup(sequence)),
		}
	}

	/// Read `group`, already delivered from `track`.
	fn read(track: &GroupTrack, group: moq_net::group::Consumer) -> Self {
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
	fn declared(&self) -> Option<moq_net::Timestamp> {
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
	fn poll_size(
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
	fn poll(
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
	fn poll_parts(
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
fn is_unservable(err: &moq_net::Error, broadcast: &moq_net::broadcast::Consumer) -> bool {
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
fn is_cache_miss(err: &moq_net::Error) -> bool {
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
fn is_gone_publisher(err: &moq_net::Error, broadcast: &moq_net::broadcast::Consumer) -> bool {
	broadcast.is_closed() || matches!(err, moq_net::Error::Dropped)
}

/// [`is_cache_miss`] for a group read, which reaches us wrapped in whichever container the track
/// uses: plain transport for a raw read, `Hang` for the legacy container (what the JS and native
/// encoders publish), `Cmaf` for fMP4.
///
/// Walks the source chain rather than matching those wrappings, since missing one turns that
/// container's evictions back into server errors while the rest 404, and `moq_mux::Error` is
/// `#[non_exhaustive]`: a container added later would silently reintroduce the bug.
fn net_errors(err: &moq_mux::Error) -> impl Iterator<Item = &moq_net::Error> {
	std::iter::successors(Some(err as &(dyn std::error::Error + 'static)), |err| err.source())
		.filter_map(|err| err.downcast_ref::<moq_net::Error>())
}
#[cfg(test)]
mod test;

#[cfg(test)]
mod tests {
	use super::*;
	use moq_net::frame::Frame;

	/// Decode the code `local` would send on a moq-lite stream reset.
	fn over_lite(local: &moq_net::Error) -> moq_net::Error {
		moq_net::Error::from(moq_net::StreamError::from_code(
			moq_net::StreamError::from(local).to_code(),
		))
	}

	/// Decode INTERNAL_ERROR, which is what `ietf::error::to_stream_code` sends for a miss.
	fn over_ietf_miss() -> moq_net::Error {
		moq_net::Error::from(moq_net::StreamError::from_code(0))
	}

	fn produce_origin() -> moq_net::origin::Producer {
		let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		std::mem::forget(driver);
		producer
	}

	/// A one-second join interval.
	fn interval() -> Duration {
		Duration::from_secs(1)
	}

	#[tokio::test(start_paused = true)]
	async fn eviction_after_marker_fetch_acceptance_waits_for_a_successor() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
		let renditions = renditions::Producer::spawned(Duration::from_secs(30));
		let config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let rendition = Arc::new(
			Rendition::audio("audio".into(), &config, &source, interval(), None, renditions.fanout()).unwrap(),
		);
		let track = broadcast
			.create_track(
				"audio",
				moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		let finished = track
			.append_group(Frame::new(moq_net::Timestamp::ZERO, Bytes::from_static(&[0])))
			.unwrap()
			.finish()
			.unwrap();
		let mut reader = broadcast
			.consume()
			.meta("audio")
			.unwrap()
			.subscribe(feed(FEED_MAX_DELAY))
			.await
			.unwrap()
			.ordered();
		let mut group = reader.next_group().await.unwrap().unwrap();
		let header = group.next_header().await.unwrap().unwrap();
		let payload = track.consume().fetch_group(0, None).await.unwrap();
		track.evict(finished.start);

		let mut watch = WatchMedia::new(&rendition);
		watch.follow = Some(Follow::new(&rendition));
		watch.groups = Some(index::Reader::Headers(reader, track.consume(), index::Headers::Legacy));
		watch.step = Step::Marker(Probe::Read(payload), Box::new(group), index::Headers::Legacy, header);
		assert!(watch.poll_watch(&kio::Waiter::noop()).is_pending());
		assert!(watch.follow.unwrap().end.is_err());
	}

	// One request fetches a group per millisecond of the segment, within fixed bounds the catalog's
	// interval can't move.
	#[tokio::test]
	async fn a_segment_request_fetches_a_bounded_number_of_groups() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
		let renditions = renditions::Producer::spawned(Duration::from_secs(30));
		let config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
		let max_groups = |interval| {
			Rendition::video("video".into(), &config, &source, interval, None, renditions.fanout())
				.unwrap()
				.max_groups()
		};
		assert_eq!(
			max_groups(Duration::from_millis(20)),
			MIN_SEGMENT_GROUPS,
			"a 1 s segment"
		);
		assert_eq!(max_groups(Duration::from_secs(4)), 4_000);
		assert_eq!(
			max_groups(Duration::from_secs(3_600)),
			MAX_SEGMENT_GROUPS,
			"an hour declared"
		);
	}

	// A replacement skips the groups its predecessor read only on the same track: the same name in
	// another broadcast numbers its groups afresh.
	#[tokio::test]
	async fn a_replacement_continues_only_the_same_track() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
		let renditions = renditions::Producer::spawned(Duration::from_secs(30));
		let build = |config: &VideoConfig| {
			Rendition::video("video".into(), config, &source, interval(), None, renditions.fanout()).unwrap()
		};
		let config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
		let previous = build(&config);

		let mut reconfigured = config.clone();
		reconfigured.coded_width = Some(1280);
		assert!(build(&reconfigured).continues(&previous));

		let mut renamed = config.clone();
		renamed.track = Some("other".into());
		assert!(!build(&renamed).continues(&previous));

		let mut elsewhere = config.clone();
		elsewhere.broadcast = Some(moq_net::path::Relative::new("./sibling").unwrap());
		assert!(!build(&elsewhere).continues(&previous));
	}

	#[tokio::test]
	async fn changing_audio_language_preserves_media_identity() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let source = moq_mux::Source::new(produce_origin().consume(), broadcast.consume());
		let renditions = renditions::Producer::spawned(Duration::from_secs(30));
		let build = |config: &AudioConfig| {
			Rendition::audio("audio".into(), config, &source, interval(), None, renditions.fanout()).unwrap()
		};
		let mut config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		let original = build(&config);
		config.lang = Some("es-419".into());
		assert!(original.matches_audio(&config));
		assert_eq!(original.tag, build(&config).tag);
	}

	#[tokio::test]
	async fn pending_reads_preserve_a_later_authorization_refusal() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin
			.route("room/live", moq_net::origin::RouteOptions::hidden())
			.unwrap();
		let dynamic = origin
			.claim("room/secret", moq_net::origin::RouteOptions::default())
			.unwrap();
		let source = moq_mux::Source::new(origin.consume(), broadcast.broadcast().consume());
		let mut config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
		config.broadcast = Some(moq_net::path::Relative::new("./secret").unwrap());
		let renditions = renditions::Producer::spawned(Duration::from_secs(30));
		let rendition = Arc::new(
			Rendition::video("video".into(), &config, &source, interval(), None, renditions.fanout()).unwrap(),
		);
		let request = dynamic.requested().await.unwrap();
		let row = segments::Row {
			index: 0,
			segment: 0,
			tag: rendition.tag.clone(),
			groups: grid::Groups::one(0),
			duration: Duration::from_secs(1),
			pts: moq_net::Timestamp::ZERO,
			media: moq_net::Timestamp::ZERO,
			end: Duration::from_secs(1),
			discontinuity: 0,
			broken: false,
			stop: false,
			complete: true,
			content: None,
			original: None,
		};
		let segment = rendition.fetch(&row);
		tokio::pin!(segment);
		// The cursor waits on a window with no rows, which the refusal neither fills nor ends.
		let mut cursor = rendition.segments();
		let next = cursor.next();
		tokio::pin!(next);
		tokio::select! {
			biased;
			_ = &mut segment => panic!("the reference request has not been answered"),
			_ = &mut next => panic!("the reference request has not been answered"),
			_ = std::future::ready(()) => {}
		}
		request.reject(moq_net::Error::Stream(moq_net::StreamError::Unauthorized));
		for read in [segment.await, next.await.map(|_| None)] {
			assert!(matches!(
				read,
				Err(crate::Error::Mux(moq_mux::Error::Moq(moq_net::Error::Stream(
					moq_net::StreamError::Unauthorized
				))))
			));
		}
	}

	// End may land while capture's query installs a dynamically served track. The handle must
	// stay on that identity rather than repeat a lookup End refuses, or its retained media is lost.
	#[test]
	fn capture_keeps_the_queried_track_when_end_lands_during_the_query() {
		struct Serve {
			broadcast: moq_net::broadcast::Producer,
			dynamic: std::sync::Mutex<moq_net::broadcast::Requests>,
			track: std::sync::Mutex<Option<moq_net::track::Producer>>,
			// Kept alive here, since a list only holds it weakly.
			waiter: std::sync::OnceLock<kio::Waiter>,
		}
		impl Serve {
			fn poll(&self) -> Poll<moq_net::Result<moq_net::track::Request>> {
				let waiter = self.waiter.get().expect("waiter set");
				self.dynamic.lock().unwrap().poll_requested_track(waiter)
			}
		}
		impl std::task::Wake for Serve {
			fn wake(self: Arc<Self>) {
				self.wake_by_ref();
			}
			fn wake_by_ref(self: &Arc<Self>) {
				// The lookup before the query wakes us too, so poll until the request lands.
				let Poll::Ready(Ok(request)) = self.poll() else {
					return;
				};
				let track = request.accept(moq_net::track::Info::default());
				let group = track
					.append_group(Frame::new(
						moq_net::Timestamp::unscaled(0),
						Bytes::from_static(b"retained"),
					))
					.unwrap();
				group.finish().unwrap();
				self.broadcast.close();
				*self.track.lock().unwrap() = Some(track);
			}
		}

		let broadcast = moq_net::broadcast::Info::new().produce();
		let serve = Arc::new(Serve {
			dynamic: std::sync::Mutex::new(broadcast.requests()),
			broadcast,
			track: Default::default(),
			waiter: Default::default(),
		});
		let waiter = kio::Waiter::new(std::task::Waker::from(serve.clone()));
		assert!(serve.waiter.set(waiter).is_ok());
		assert!(serve.poll().is_pending());

		let consumer = serve.broadcast.consume();
		let mut handle = Handle {
			binding: Arc::new(moq_mux::Binding::new(consumer.clone())),
			capture: Capture::Idle,
		};
		assert!(handle.poll_capture("video", false, &kio::Waiter::noop()).is_ready());
		assert!(serve.track.lock().unwrap().is_some(), "the query was served");
		assert!(consumer.track("video").is_err(), "End refuses new lookups");

		let Capture::Ready { resolving: query, .. } = &handle.capture else {
			panic!("the queried track is kept");
		};
		let mut fetch = query.track().fetch_group(0, None).into_inner();
		let Poll::Ready(group) = kio::Task::poll(&mut fetch, &kio::Waiter::noop()) else {
			panic!("the retained group is cached");
		};
		group.expect("the retained group drains after End");
	}

	#[test]
	fn a_cache_miss_that_crossed_a_session_is_still_a_cache_miss() {
		for local in [
			moq_net::Error::Stream(moq_net::StreamError::NotFound),
			moq_net::Error::Stream(moq_net::StreamError::Old),
			moq_net::Error::Stream(moq_net::StreamError::Evicted),
		] {
			assert!(is_cache_miss(&local), "{local:?} locally");
			let lite = over_lite(&local);
			assert!(is_cache_miss(&lite), "{local:?} over lite ({lite:?})");
			// IETF has no stream-reset value for a miss, so one stays 500.
			assert!(!is_cache_miss(&over_ietf_miss()), "{local:?} over ietf must not 404");
		}
	}

	#[test]
	fn a_real_failure_is_not_a_cache_miss() {
		for err in [
			moq_net::Error::Stream(moq_net::StreamError::Unauthorized),
			moq_net::Error::ProtocolViolation,
			moq_net::Error::Timeout,
			moq_net::Error::from(moq_net::SessionError::Unauthorized),
			moq_net::Error::from(moq_net::StreamError::DeliveryTimeout),
		] {
			assert!(!is_cache_miss(&err), "{err:?} locally");
			assert!(!is_cache_miss(&over_lite(&err)), "{err:?} over lite");
		}
	}

	#[test]
	fn a_cache_miss_is_recognised_through_the_mux_error_layers() {
		let lite = over_lite(&moq_net::Error::Stream(moq_net::StreamError::NotFound));
		assert!(net_errors(&moq_mux::Error::Moq(lite.clone())).any(is_cache_miss));
		assert!(net_errors(&moq_mux::Error::Hang(hang::Error::Moq(lite.clone()))).any(is_cache_miss));
		assert!(net_errors(&moq_mux::Error::Cmaf(moq_mux::container::fmp4::Error::Moq(lite))).any(is_cache_miss));

		let denied = moq_net::Error::Stream(moq_net::StreamError::Unauthorized);
		assert!(!net_errors(&moq_mux::Error::Moq(denied.clone())).any(is_cache_miss));
		assert!(!net_errors(&moq_mux::Error::Hang(hang::Error::Moq(denied))).any(is_cache_miss));
		assert!(!net_errors(&moq_mux::Error::UnknownFormat("nope".to_string())).any(is_cache_miss));
	}

	// A group the row's subscription reports dropped, as a peer's SUBSCRIBE_DROP does, is a
	// missing row: the media is unavailable.
	#[tokio::test]
	async fn a_dropped_gap_is_a_missing_row() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("video", None).expect("a new track");
		track.requests().drop_groups(0..1).unwrap();
		let source = GroupTrack {
			broadcast: broadcast.consume(),
			track: track.consume(),
			timed: false,
		};
		let mut span = source.span(0, 0);
		let got =
			std::future::poll_fn(|cx| span.poll_group(&kio::Waiter::new(cx.waker().clone()), 0, &source.broadcast))
				.await;
		assert!(matches!(got, Ok(Err(_))), "a dropped group is a missing row");
	}

	// On a live timeline, a segment's span refuses a cached group once it is past the track's
	// max age, as a `fetch_group` of it does, rather than serving media no live reader may get:
	// whether it declared its end or only its successor past the span bounds it.
	#[tokio::test(start_paused = true)]
	async fn a_span_refuses_a_group_past_max_age_as_a_fetch_does() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(Duration::from_secs(1));
		let track = broadcast.create_track("video", info).expect("a new track");
		let at = |ms: u64| Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), Bytes::from_static(b"x"));
		track.append_group(at(0)).unwrap().finish_at(1_000).unwrap();
		kio::clock::sleep(Duration::from_secs(5)).await;
		track.append_group(at(5_000)).unwrap().finish_at(6_000).unwrap();
		let source = GroupTrack {
			broadcast: broadcast.consume(),
			track: track.consume(),
			timed: true,
		};
		let mut fetch = source.lookup(0);
		let fetched =
			std::future::poll_fn(|cx| fetch.poll_group(&kio::Waiter::new(cx.waker().clone()), 0, &source.broadcast))
				.await;
		let mut span = source.span(0, 0);
		let spanned =
			std::future::poll_fn(|cx| span.poll_group(&kio::Waiter::new(cx.waker().clone()), 0, &source.broadcast))
				.await;
		assert!(
			matches!(fetched, Ok(Err(moq_net::Error::Stream(moq_net::StreamError::Old)))),
			"{:?}",
			fetched.map(|got| got.map(|_| ()))
		);
		assert!(
			matches!(spanned, Ok(Err(moq_net::Error::Stream(moq_net::StreamError::Old)))),
			"{:?}",
			spanned.map(|got| got.map(|_| ()))
		);
		// The fresh group is still served either way.
		let mut fresh = source.span(5_000, 5_000);
		let fresh = std::future::poll_fn(|cx| {
			fresh.poll_group(&kio::Waiter::new(cx.waker().clone()), 5_000, &source.broadcast)
		})
		.await;
		assert!(matches!(fresh, Ok(Ok(_))), "{:?}", fresh.map(|got| got.map(|_| ())));

		// A segment's last group without a GROUP_END, as a lite-06 publisher's, ages by its
		// successor past the span's end: served within the max age, refused once past it.
		track.append_group(at(7_000)).unwrap().finish().unwrap();
		track.append_group(at(8_000)).unwrap().finish().unwrap();
		let spanned = async || {
			let mut span = source.span(7_000, 7_000);
			std::future::poll_fn(|cx| span.poll_group(&kio::Waiter::new(cx.waker().clone()), 7_000, &source.broadcast))
				.await
		};
		let got = spanned().await;
		assert!(matches!(got, Ok(Ok(_))), "{:?}", got.map(|got| got.map(|_| ())));
		kio::clock::sleep(Duration::from_secs(2)).await;
		let got = spanned().await;
		assert!(
			matches!(got, Ok(Err(moq_net::Error::Stream(moq_net::StreamError::Old)))),
			"{:?}",
			got.map(|got| got.map(|_| ()))
		);
	}

	#[test]
	fn a_gone_publisher_is_unservable_and_an_ietf_miss_is_not() {
		let origin = produce_origin();
		let producer = origin
			.route("live", moq_net::origin::RouteOptions::hidden())
			.expect("publish allowed");
		let live = producer.broadcast().consume();
		let ietf_miss = over_ietf_miss();
		assert!(
			!is_gone_publisher(&ietf_miss, &live),
			"an IETF stream-reset miss on a live publisher must stay 500"
		);
		let cancelled = moq_net::Error::Stream(moq_net::StreamError::Cancel);
		assert!(
			!is_unservable(&cancelled, &live),
			"a CANCELLED stream on a live publisher stays retryable"
		);
		assert!(!is_unservable(&ietf_miss, &live));

		drop(producer);
		let gone = live;
		assert!(is_gone_publisher(&ietf_miss, &gone));
		assert!(is_unservable(&ietf_miss, &gone));
		assert!(is_gone_publisher(&moq_net::Error::Dropped, &gone));
		assert!(is_gone_publisher(&cancelled, &gone));
		assert!(!is_cache_miss(&moq_net::Error::Dropped));
		assert!(!is_cache_miss(&moq_net::Error::Remote(0)));
	}

	// A wait on a rendition's refusal wakes when its media track fails mid-wait, so the manifest's
	// first-video wait drops a video that can no longer be listed.
	#[tokio::test(start_paused = true)]
	async fn a_refusal_wait_wakes_on_a_media_failure() {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", moq_net::origin::RouteOptions::hidden()).unwrap();
		let source = moq_mux::Source::new(origin.consume(), broadcast.broadcast().consume());
		let config = VideoConfig::new(hang::catalog::VideoCodec::VP8);
		let renditions = renditions::Producer::spawned(Duration::from_secs(30));
		let rendition = Arc::new(
			Rendition::video("video".into(), &config, &source, interval(), None, renditions.fanout()).unwrap(),
		);
		// On its own task, so only a registered wake polls it again.
		let refused = tokio::spawn({
			let rendition = rendition.clone();
			async move { kio::wait(|waiter| rendition.poll_refused(waiter)).await }
		});
		kio::clock::sleep(Duration::from_millis(10)).await;
		assert!(!refused.is_finished(), "the media has not failed yet");
		rendition.fail(crate::Error::Moq(moq_net::Error::Transport("connection lost".into())));
		kio::clock::timeout(Duration::from_secs(1), refused)
			.await
			.expect("the failure wakes the wait")
			.unwrap();
	}

	fn sample(ms: u64, duration_ms: Option<u64>, payload: &'static [u8]) -> moq_mux::container::Frame {
		moq_mux::container::Frame::new(
			moq_net::Timestamp::from_millis(ms).unwrap(),
			Bytes::from_static(payload),
		)
		.with_keyframe(ms == 0)
		.with_duration(duration_ms.map(|ms| moq_net::Timestamp::from_millis(ms).unwrap()))
	}

	fn millis(reach: (Option<moq_net::Timestamp>, Option<moq_net::Timestamp>)) -> (Option<u128>, Option<u128>) {
		(
			reach.0.map(|t| t.as_millis().unwrap()),
			reach.1.map(|t| t.as_millis().unwrap()),
		)
	}

	// A fragment carrying all its samples in one frame reaches as far as its samples say, however
	// far apart the groups before it were.
	#[test]
	fn a_whole_fragment_in_one_frame_reaches_its_last_sample() {
		let mut reach = Reach::default();
		reach.add([0, 40, 80].map(|ms| sample(ms, Some(40), b"x")).to_vec());
		assert_eq!(
			millis(reach.finish(Some(Duration::from_secs(2)), Duration::from_secs(2))),
			(Some(80), Some(120))
		);

		// Without durations, the spacing between its samples times the last.
		let mut reach = Reach::default();
		reach.add([0, 40, 80].map(|ms| sample(ms, None, b"x")).to_vec());
		assert_eq!(
			millis(reach.finish(Some(Duration::from_secs(2)), Duration::from_secs(2))),
			(Some(80), Some(120))
		);

		// A lone frame borrows the group spacing, capped at the interval; a marker says where it ends.
		let mut reach = Reach::default();
		reach.add(vec![sample(0, None, b"x")]);
		assert_eq!(
			millis(reach.finish(Some(Duration::from_secs(7)), Duration::from_secs(2))),
			(Some(0), Some(2000))
		);
		let mut reach = Reach::default();
		reach.add(vec![sample(0, None, b"x"), sample(500, None, b"")]);
		assert_eq!(
			millis(reach.finish(None, Duration::from_secs(2))),
			(Some(500), Some(500))
		);

		// A long group read as it arrives keeps a bounded tail, yet times its end as if whole,
		// however its samples are reordered or repeated.
		let mut reach = Reach::default();
		for ms in (0..10_000u64).step_by(40) {
			let reordered = if ms % 120 == 40 {
				ms + 40
			} else if ms % 120 == 80 {
				ms - 40
			} else {
				ms
			};
			reach.add(vec![sample(reordered, None, b"x"), sample(reordered, None, b"x")]);
			assert!(reach.stamps.len() <= 2 * Reach::KEEP + 2);
		}
		assert_eq!(reach.newest().map(|t| t.as_millis().unwrap()), Some(9_960));
		assert_eq!(
			millis(reach.finish(None, Duration::from_secs(2))),
			(Some(9_960), Some(10_000))
		);
	}

	// A jump in the numbering, from segments skipped across a hand-over, drops the inherited rows
	// before it, but never the rendition's own.
	#[test]
	fn a_numbering_jump_cuts_the_inherited_rows() {
		assert_eq!(super::broken(&[0, 1, 2, 3], 2), 0);
		assert_eq!(super::broken(&[0, 1, 5, 6], 2), 2, "between inherited and own");
		assert_eq!(super::broken(&[0, 3, 4, 5], 2), 1, "between two predecessors");
		assert_eq!(super::broken(&[0, 3, 7], 2), 2, "the last jump counts");
		assert_eq!(super::broken(&[0, 1, 2, 9], 2), 0, "own rows are never cut");
		assert_eq!(super::broken(&[0, 1], 2), 0);
		assert_eq!(super::broken(&[], 0), 0);
	}

	/// On a metadata-indexed (`Headers`) rendition where `meta` and `payload` carry separate skip
	/// tables, a pause proven skipped via `Step::Recover` on the payload track is retained across
	/// exit to `Step::Next` so `stop_before_skipped` places the pending off-grid group identically
	/// to a complete edge whose `meta` track saw the skip directly.
	#[tokio::test(start_paused = true)]
	async fn headers_recovery_retains_payload_skip_for_pending_off_grid_group() {
		let opus_frame = |ms: u64| {
			let mut buf = bytes::BytesMut::new();
			hang::container::Frame {
				timestamp: moq_net::Timestamp::from_millis(ms).unwrap(),
				payload: Bytes::from_static(&[0x78, 0x00, 0x00, 0x00]),
			}
			.encode(&mut buf)
			.unwrap();
			Frame::new(moq_net::Timestamp::from_millis(ms).unwrap(), buf.freeze())
		};
		let write_audio = |track: &moq_net::track::Producer, frames: &[u64], end: u64| {
			let mut group = track.append_group(opus_frame(frames[0])).unwrap();
			for &ms in &frames[1..] {
				group.write_frame(opus_frame(ms)).unwrap();
			}
			drop(group.finish_at(end).unwrap());
		};

		enum Pause {
			Complete,
			SingleDrop,
			InterleavedDrops,
		}

		let run_edge = |pause: Pause| async move {
			// Separate broadcasts give `meta` and `payload` independent `Drops` tables, matching
			// a `serve_meta()` / origin-front / lite-07 relay layout.
			let meta_broadcast = moq_net::broadcast::Info::new().produce();
			let payload_broadcast = moq_net::broadcast::Info::new().produce();
			let info = moq_net::track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(None);
			let meta_track = meta_broadcast.create_track("audio", info.clone()).unwrap();
			let payload_track = payload_broadcast.create_track("audio", info).unwrap();
			let meta_req = meta_track.requests();
			let payload_req = payload_track.requests();

			let source = moq_mux::Source::new(produce_origin().consume(), payload_broadcast.consume());
			let renditions = renditions::Producer::spawned(Duration::from_secs(30));
			let config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
			let rendition = Arc::new(
				Rendition::audio(
					"audio".into(),
					&config,
					&source,
					Duration::from_secs(2),
					None,
					renditions.fanout(),
				)
				.unwrap(),
			);

			let meta_reader = meta_broadcast
				.consume()
				.meta("audio")
				.unwrap()
				.subscribe(feed(FEED_MAX_DELAY))
				.await
				.unwrap()
				.ordered();

			let mut watch = WatchMedia::new(&rendition);
			watch.follow = Some(Follow::new(&rendition));
			watch.groups = Some(index::Reader::Headers(
				meta_reader,
				payload_track.consume(),
				index::Headers::Legacy,
			));
			watch.source = Some(GroupTrack {
				broadcast: payload_broadcast.consume(),
				track: payload_track.consume().unmetered(),
				timed: true,
			});
			watch.step = Step::Next;

			// Segment 0 (0..2.0 s) and pending off-grid group 2.5 s (GROUP_END = 3.0 s).
			for track in [&meta_track, &payload_track] {
				write_audio(track, &[0, 500, 1_000, 1_500], 2_000);
				write_audio(track, &[2_500, 2_750], 3_000);
			}
			// Pause 3.0..4.5 s: `payload` always proves `3000..4500` skipped while `meta` sees
			// either the skip directly, one unproven drop, or two drops bridged by a meta skip.
			payload_req.skip_groups(3_000..4_500);
			match pause {
				Pause::Complete => meta_req.skip_groups(3_000..4_500),
				Pause::SingleDrop => meta_req.drop_groups(3_000..4_500).unwrap(),
				Pause::InterleavedDrops => {
					meta_req.drop_groups(3_000..3_500).unwrap();
					meta_req.skip_groups(3_500..4_000);
					meta_req.drop_groups(4_000..4_500).unwrap();
				}
			}
			for track in [&meta_track, &payload_track] {
				write_audio(track, &[4_500, 5_000, 5_500], 6_000);
				write_audio(track, &[6_000, 6_500, 7_000, 7_500], 8_000);
			}
			drop(meta_req);
			drop(payload_req);
			drop(meta_track.finish().unwrap());
			drop(payload_track.finish().unwrap());

			kio::wait(|waiter| watch.poll_watch(waiter)).await.unwrap();
			let rows = rendition.rows();
			let mut bytes = Vec::new();
			for row in &rows {
				bytes.push((
					row.segment,
					row.groups.clone(),
					row.stop,
					rendition.fetch(row).await.unwrap(),
				));
			}
			bytes
		};

		let complete = run_edge(Pause::Complete).await;
		let recovered = run_edge(Pause::SingleDrop).await;
		let interleaved = run_edge(Pause::InterleavedDrops).await;

		assert_eq!(complete.len(), 4, "segments 0..=3 listed");
		assert!(complete.iter().all(|(_, _, stop, _)| !stop), "no gaps: {complete:?}");
		assert_eq!(
			recovered, complete,
			"Headers edge recovering skip from payload must match complete edge segment-for-segment and byte-for-byte"
		);
		assert_eq!(
			interleaved, complete,
			"Headers edge with interleaved meta skip bridging two payload recoveries must match complete edge"
		);
	}
}
