//! Export: serve a MoQ broadcast as HLS or DASH, fetching media on demand.
//!
//! A [`Broadcaster`] subscribes to one broadcast's catalog and each rendition's media track.
//! Timed legacy, raw and LOC tracks use frame headers and declared group ends for audio
//! and for avc1/hvc1 video with a complete catalog init. Other video needs keyframes
//! to detect in-band resizes before listing a segment. Untimed tracks and CMAF fragments
//! also use payload subscriptions. A hop without metadata support carries payloads.
//!
//! The index can fetch a group to distinguish a possible pause marker or time the
//! final sample without a declared end. A successor can bound an unavailable group,
//! but a failed final group fails the rendition instead of publishing an end list.
//! These probes and the live index are unmetered. A segment request fetches and transmuxes
//! its rendition's groups to CMAF. Live HTTP playlists drive the same cuts for recent segments. Playlists require the catalog's `sync.interval`, or
//! [`Config::fallback_interval`] while it declares none.
//!
//! Every rendition numbers its groups into segments on the grid the interval draws (see the
//! `grid` module), so every edge and every rendition agree on segment numbers without
//! coordinating, while each cuts its boundaries at its own keyframes.
//! An inline-parameter-set codec with no catalog `description` GETs one keyframe
//! group on the first playlist render (in the background on a manifest render) to build its
//! init, then caches it.
//!
//! That background work (the catalog and media watchers, and init builds) runs on the
//! [`Driver`] [`Broadcaster::new`] returns: poll it or spawn [`Driver::run`] wherever the
//! embedder runs tasks.
//!
//! The live playlists cover a sliding window. [`Rendition::vod`] renders one over a whole recording
//! or any range of it instead, reading that range when it renders, and any server answers its
//! segments and inits without having rendered it.
//!
//! The same machinery serves two kinds of consumer:
//!
//! * the HTTP serve path (pull): [`Route::parse`] names the resource a request path addresses,
//!   and [`Broadcaster::rendition`] / [`Broadcaster::master_playlist`] /
//!   [`Broadcaster::manifest`] and [`Rendition::playlist`] / [`Rendition::init`] /
//!   [`Rendition::segment`] render or fetch it per request, with or without the `server`
//!   feature's router; and
//! * a recorder (push): the [`renditions::Consumer`] and [`segments::Consumer`] cursors, which
//!   yield every rendition and every finalized segment in order, for mirroring a broadcast to
//!   storage.

#[cfg(test)]
mod archive_tests;
pub(crate) mod driver;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) mod fuzz;
mod grid;
pub(crate) mod include;
pub mod master;
mod mpd;
mod playlist;
mod rendition;
mod route;

pub mod renditions;
pub mod segments;

use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

use moq_mux::catalog::{self, Stream};
use rand::RngExt;

/// `pts` in nanoseconds. Every timestamp the export places is scaled: a group whose first frame
/// is [unscaled](moq_net::Timestamp::unscaled) is skipped before it reaches the grid.
pub(crate) fn nanos(pts: moq_net::Timestamp) -> u128 {
	pts.as_nanos().expect("the export places only scaled timestamps")
}

/// The timestamp `nanos` past the track's zero, rounded down to the finest scale it fits. A
/// [`moq_net::Timestamp`] counts at most 73 years of nanoseconds, and a publisher's clock may start
/// anywhere.
pub(crate) fn timestamp(nanos: u128) -> moq_net::Timestamp {
	const SECOND: u128 = 1_000_000_000;
	[SECOND, 1_000_000, 1_000]
		.into_iter()
		.find_map(|scale| {
			let value = u64::try_from(nanos / (SECOND / scale)).ok()?;
			moq_net::Timestamp::from_scale(value, scale as u64).ok()
		})
		.unwrap_or_else(|| {
			let seconds = (nanos / SECOND).min((1 << 61) - 1);
			moq_net::Timestamp::from_secs(seconds as u64).expect("clamped to the largest timestamp")
		})
}

/// `pts` as the time since the track's zero; see [`nanos`].
pub(crate) fn span(pts: moq_net::Timestamp) -> Duration {
	Duration::try_from(pts).expect("the export places only scaled timestamps")
}

pub use driver::Driver;
#[cfg(all(test, feature = "server"))]
pub(crate) use grid::RULES;
#[cfg(feature = "server")]
pub(crate) use playlist::LowLatency;
pub(crate) use playlist::render_media;
#[cfg(feature = "server")]
pub(crate) use rendition::Cutting;
#[cfg(feature = "server")]
pub(crate) use rendition::Demand;
pub use rendition::{Kind, Rendition, vod};
pub use route::{Include, Resource, Route};

/// Backoff bounds for the initial catalog subscription.
///
/// The usual failure is a publisher that has announced its broadcast but not yet written its
/// catalog track, so this waits for external state rather than repeating a failed request.
/// Escalating for that reason: a source that stays silent for an hour must not be polled four times
/// a second for an hour.
///
/// Deliberately no give-up budget, and no attempt to judge which failures are worth waiting on. The
/// broadcast closing is what ends the wait, and a relay-side broadcast outlives its publisher's
/// session, so any deadline here is a window in which a publisher outage leaves the broadcaster
/// permanently empty with nothing to recover it.
const CATALOG_RETRY_MIN: Duration = Duration::from_millis(250);
const CATALOG_RETRY_MAX: Duration = Duration::from_secs(5);

/// One bound broadcast, stable across route changes that continue the same stream.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
#[non_exhaustive]
pub struct Source {
	/// Path relative to the resolving origin.
	pub path: moq_net::Path,
	/// Stream identity, absent for a standalone broadcast. Do not share anonymous cache entries.
	pub identity: Option<moq_net::Identity>,
}

impl Source {
	fn new(info: &moq_net::broadcast::Info) -> Self {
		Self {
			path: info.path.clone(),
			identity: info.identity.clone(),
		}
	}
}

/// Distinct broadcasts supplying a resource, ordered by path and stream identity.
///
/// Masters and DASH manifests name the root catalog and the sources of visible variants.
/// A media playlist names the owners of its listed segments and any reported sibling renditions,
/// or its binding when ended without segments. Included resources also name the included catalog. A catalog-only
/// init can name the catalog before its media resolves.
///
/// Share a cache entry only when [`is_shareable`](Self::is_shareable) and after authorizing
/// the route and every source. Key playlists and manifests on the query too, since child
/// URLs carry it. Omitted variants leave no trace here. Never serve a restricted viewer's
/// filtered master or manifest to a viewer with broader grants.
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct Sources(std::collections::BTreeSet<Source>);

impl Sources {
	/// Number of distinct bindings.
	pub fn len(&self) -> usize {
		self.0.len()
	}

	/// Whether the resource has no known bindings.
	pub fn is_empty(&self) -> bool {
		self.0.is_empty()
	}

	/// Whether at least one source is known and all have stream identities.
	/// Callers must still check authorization and variant visibility.
	pub fn is_shareable(&self) -> bool {
		!self.is_empty() && self.iter().all(|source| source.identity.is_some())
	}

	/// Distinct sources in path and identity order.
	pub fn iter(&self) -> impl ExactSizeIterator<Item = &Source> {
		self.0.iter()
	}
}

impl IntoIterator for Sources {
	type Item = Source;
	type IntoIter = std::collections::btree_set::IntoIter<Source>;

	fn into_iter(self) -> Self::IntoIter {
		self.0.into_iter()
	}
}

impl<'a> IntoIterator for &'a Sources {
	type Item = &'a Source;
	type IntoIter = std::collections::btree_set::Iter<'a, Source>;

	fn into_iter(self) -> Self::IntoIter {
		self.0.iter()
	}
}

/// Export tuning shared across renditions.
///
/// Construct via [`Config::default`] and set the fields you need, so new options
/// stay additive.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Config {
	/// Minimum duration of media listed in each rendition's playlist window. Older segments are
	/// evicted once the remaining ones still cover this span. Past 256 segments they are evicted
	/// however short they are. A track whose max age can't serve that much lists less, so no listed
	/// segment expires, while a recording still keeps this much. Keep it within the publisher's own
	/// cache retention, since a segment is fetched from there when it is first requested. It also
	/// caps segment `Cache-Control: max-age`.
	///
	/// A durable archive gets the same window: a live playlist stays bounded however much its store
	/// retains.
	pub window: Duration,

	/// The catalog to read for every broadcast, its includes too. `None` (the default) picks it
	/// from each broadcast's name: MSF for a `.msf` suffix, else Hang. Only that catalog is ever
	/// subscribed to.
	pub catalog_format: Option<catalog::CatalogFormat>,

	/// Number segments on the fallback interval while the catalog declares no `sync.interval`.
	///
	/// `None` (the default) lists no rendition until the catalog declares one, so every edge
	/// serving a broadcast numbers its segments alike. Set it only for a single-writer or VOD export,
	/// where no other edge has to agree. Declared or fallback, the first interval a broadcaster
	/// numbers any rendition on, its own or an include's, is kept for its life. A zero interval
	/// numbers no grid and is treated as unset.
	pub fallback_interval: Option<Duration>,
}

impl Default for Config {
	fn default() -> Self {
		Self {
			window: Duration::from_secs(16),
			catalog_format: None,
			fallback_interval: None,
		}
	}
}

/// The catalog to read for `broadcast`: `format` when set, else the one its name's suffix names,
/// else Hang.
pub(crate) fn catalog_format(
	format: Option<catalog::CatalogFormat>,
	broadcast: &moq_net::broadcast::Consumer,
) -> catalog::CatalogFormat {
	format
		.or_else(|| catalog::CatalogFormat::detect(broadcast.info().path.as_str()))
		.unwrap_or(catalog::CatalogFormat::Hang)
}

/// The token naming `identity` in an `@{token}` URL or key segment: a hash of whether a session
/// minted it together with its text, so a minted identity never shares URLs with a named one of
/// the same text, and an identity up to 256 bytes, such as a public key, keeps URLs short.
/// `moq export archive` keys recordings by it too, so a recording's key matches its HLS URLs.
pub fn token(identity: &moq_net::Identity) -> Arc<str> {
	let mut hash = rind::digest::Context::new(&rind::digest::SHA256);
	hash.update(&[u8::from(identity.is_minted())]);
	hash.update(identity.as_str().as_bytes());
	// 64 bits: the token only has to tell apart the identities one path ever serves.
	hash.finish().as_ref()[..8]
		.iter()
		.map(|b| format!("{b:02x}"))
		.collect::<String>()
		.into()
}

/// All renditions of one broadcast, kept in sync with its catalog.
///
/// A cheap handle: clones share the one broadcaster, which stops watching the catalog once the
/// last clone drops.
#[derive(Clone)]
pub struct Broadcaster {
	broadcast: moq_net::broadcast::Consumer,
	/// The [`token`] of the stream served, which every URL the master playlist and manifest list
	/// starts with: of its identity, or of one minted for a broadcast that came through no route.
	token: Arc<str>,
	/// The current rendition set, reconciled from the catalog by the watcher task.
	renditions: renditions::Producer,
	include: Option<include::Producer>,
	/// The clock it was started on, so a manifest rendered on any thread stamps its publish time
	/// on that clock rather than on whichever one the rendering thread reads.
	clock: kio::clock::Clock,
	/// Shared by every clone; its drop with the last one ends the catalog watcher.
	_guard: Arc<Guard>,
	/// Direct callers watch for takeover here. The server already follows the path for routing.
	_takeover: Option<Arc<driver::Owner>>,
	/// Held while this handle or a clone of it lives, for whoever handed it out.
	_lease: Option<Arc<dyn std::any::Any + Send + Sync>>,
}

/// What the last [`Broadcaster`] clone releases.
struct Guard {
	renditions: renditions::Producer,
	include: Option<include::Producer>,
	/// Ends the catalog watcher when dropped, or when [`replaced`](Self::replaced) takes it.
	watcher: Mutex<Option<driver::Owner>>,
}

impl Guard {
	/// End every playlist and recording cursor at the segments listed now, because another
	/// publisher run took the broadcast over, and stop following this one's catalog and media.
	/// The replaced publisher may keep sending, so nothing else would end them.
	fn replaced(&self) {
		let watcher = self.watcher.lock().unwrap().take();
		drop(watcher);
		self.renditions.cut();
		if let Some(include) = &self.include {
			include.clear();
		}
	}
}

impl Drop for Guard {
	fn drop(&mut self) {
		// Release the map: a surviving `renditions::Consumer` would otherwise pin every
		// `Rendition` forever. A recording cursor's own `Arc<Rendition>` keeps that rendition's
		// media flowing, so its final segments are not truncated. Each rendition stops
		// following its media once no recording cursor holds it.
		self.renditions.clear();
		if let Some(include) = &self.include {
			include.clear();
		}
	}
}

/// A catalog subscription handed from the server's cold-claim probe into [`WatchCatalog`], either
/// already accepted or still opening at the probe deadline so publisher demand is not dropped.
#[cfg_attr(
	not(feature = "server"),
	expect(dead_code, reason = "only `server` probes the catalog")
)]
pub(crate) enum InitialCatalog {
	Subscribing(catalog::Subscribing<()>),
	Ready(Box<catalog::Consumer<()>>),
}

impl Broadcaster {
	/// Start tracking the own renditions of `source`'s catalog broadcast, once the returned
	/// [`Driver`] runs.
	///
	/// It holds the broadcast `source` holds now for good, since its URLs name that identity.
	/// While this handle lives, a change of publisher identity on a path the origin can follow
	/// ends recordings after the listed segments drain. A standalone broadcast or a pin outside
	/// the origin's scope follows only its own catalog and media.
	/// On a cold on-demand path, resolve the job's broadcast first, as [`Server`](crate::Server)
	/// does, or follow the path and start one per identity, rather than hand it a claim's.
	pub fn new(source: moq_mux::Source, config: Config) -> (Self, Driver) {
		let (spawner, driver) = driver::Spawner::new();
		let mut broadcaster = Self::start(source.clone(), config, None, None, &spawner, true);
		// A local handle has no resolved identity to compare with the origin's front.
		if broadcaster.broadcast.info().identity.is_none() {
			return (broadcaster, driver);
		}
		let mut identities = match source.identities() {
			Ok(identities) => identities,
			Err(err) => {
				// The caller can hold a broadcast outside the origin's lookup scope.
				tracing::debug!(%err, "recording a pinned broadcast without takeover tracking");
				return (broadcaster, driver);
			}
		};
		// Keep watching even after a clean catalog end: media can still be flowing.
		let held = broadcaster.broadcast.clone();
		let guard = Arc::downgrade(&broadcaster._guard);
		broadcaster._takeover = Some(Arc::new(spawner.lead(move |waiter: &kio::Waiter| {
			if held.poll_closed(waiter).is_ready() {
				return Poll::Ready(());
			}
			let mut failed = false;
			loop {
				match ready!(identities.poll_next(waiter)) {
					Ok(Some(next)) if next.info().identity != held.info().identity => {
						if let Some(guard) = guard.upgrade() {
							guard.replaced();
						}
						return Poll::Ready(());
					}
					Ok(_) => failed = false,
					// A refusal waits for a route change on the next poll. A closed origin
					// keeps returning an error immediately.
					Err(_) if failed => return Poll::Ready(()),
					Err(_) => failed = true,
				}
			}
		})));
		(broadcaster, driver)
	}

	/// [`new`](Self::new), reading includes from `origin` when given and reusing an already-started
	/// catalog subscription when the caller probed with it.
	pub(crate) fn start(
		source: moq_mux::Source,
		config: Config,
		includes: Option<include::Sources>,
		catalog: Option<InitialCatalog>,
		spawner: &driver::Spawner,
		watching: bool,
	) -> Self {
		// Its URLs name this broadcast's identity, so the source holds it for good: a cold claim
		// it would otherwise follow onto its job is served by a broadcaster of the job's own.
		let broadcast = source.settle();
		// An identity names the stream on every edge, so each serves it under the same URLs.
		let token = broadcast
			.info()
			.identity
			.as_ref()
			.map_or_else(|| token(&moq_net::Identity::random()), token);
		let named = includes.as_ref().is_some_and(|sources| sources.named);
		let renditions = if watching {
			renditions::Producer::new(config.window, spawner.clone(), named)
		} else {
			renditions::Producer::deferred(config.window, spawner.clone(), named)
		};
		let grid = Grid::new(config.fallback_interval);
		let include = includes.map(|sources| {
			include::Producer::new(
				sources,
				config.window,
				grid.clone(),
				config.catalog_format,
				spawner.clone(),
			)
		});
		// The watcher owns its own producer clone; dropping the `Broadcaster` ends it so the
		// standing catalog subscription stops when nobody's serving from this broadcaster.
		let watcher = spawner.lead(WatchCatalog::new(
			source,
			broadcast.clone(),
			renditions.clone(),
			Role::Root {
				include: include.clone().map(Box::new),
				grid,
			},
			catalog_format(config.catalog_format, &broadcast),
			catalog,
		));
		Self {
			broadcast,
			token,
			_takeover: None,
			_guard: Arc::new(Guard {
				renditions: renditions.clone(),
				include: include.clone(),
				watcher: Mutex::new(Some(watcher)),
			}),
			renditions,
			include,
			clock: kio::clock::Clock::current(),
			_lease: None,
		}
	}

	/// [`new`](Self::new), with its driver spawned on the ambient runtime.
	#[cfg(test)]
	pub(crate) fn spawned(source: moq_mux::Source, config: Config) -> Self {
		let (broadcaster, driver) = Self::new(source, config);
		tokio::spawn(driver.run());
		broadcaster
	}

	/// This handle, holding `lease` until it and every clone of it drop.
	#[cfg(feature = "server")]
	pub(crate) fn leased(mut self, lease: Arc<dyn std::any::Any + Send + Sync>) -> Self {
		self._lease = Some(lease);
		self
	}

	/// Return true if this is a clone of the same broadcaster.
	#[cfg(feature = "server")]
	pub(crate) fn is_clone(&self, other: &Self) -> bool {
		Arc::ptr_eq(&self._guard, &other._guard)
	}

	/// Whether the broadcast ever delivered a catalog.
	#[cfg(feature = "server")]
	pub(crate) fn is_catalogued(&self) -> bool {
		self.renditions.is_catalogued()
	}

	/// Start the root rendition watchers once, after a cold server receives a live request.
	#[cfg(feature = "server")]
	pub(crate) fn start_watching(&self) {
		self.renditions.start_watching();
	}

	/// Whether this server has started its root rendition watchers.
	#[cfg(feature = "server")]
	pub(crate) fn is_watching(&self) -> bool {
		self.renditions.is_watching()
	}

	/// Wait for a catalog and all root and included media bindings to settle, without waiting for
	/// live segments. Recorded masters use this so cold servers can list archived renditions.
	#[cfg(feature = "server")]
	#[kio::wrapper]
	pub(crate) fn poll_recorded(&self, waiter: &kio::Waiter) -> Poll<()> {
		ready!(self.renditions.poll_catalogued(waiter));
		self.renditions.start_holds();
		let snapshot = self.renditions.snapshot();
		if snapshot.is_empty() {
			let listable = self.renditions.listable(waiter);
			if let Some(include) = &self.include
				&& !listable && include.poll_advertised(waiter, listable) == Poll::Ready(true)
			{
				return Poll::Ready(());
			}
			ready!(self.renditions.poll_listed(waiter));
		}
		let mut listable = snapshot
			.iter()
			.filter(|rendition| rendition.poll_servable(waiter))
			.peekable();
		if listable.peek().is_some() {
			for rendition in listable {
				ready!(rendition.poll_resolved(waiter));
			}
		} else {
			for rendition in snapshot {
				ready!(rendition.poll_resolved(waiter));
			}
		}
		if let Some(include) = &self.include {
			ready!(include.poll_advertised(waiter, self.renditions.listable(waiter)));
		}
		Poll::Ready(())
	}

	/// How many clones of this broadcaster are alive.
	#[cfg(all(test, feature = "server"))]
	pub(crate) fn clones(&self) -> usize {
		Arc::strong_count(&self._guard)
	}

	/// A weak reference that reports, through its `strong_count`, whether any clone is alive.
	#[cfg(all(test, feature = "server"))]
	pub(crate) fn downgrade(&self) -> std::sync::Weak<impl Sized + use<>> {
		Arc::downgrade(&self._guard)
	}

	/// The identity token every listed URL is under (`@{token}/{kind}/{rendition}/...`).
	#[cfg_attr(
		not(feature = "server"),
		expect(dead_code, reason = "only the `server` feature routes by identity")
	)]
	pub(crate) fn token(&self) -> &Arc<str> {
		&self.token
	}

	/// Whether the source broadcast has closed (ended or dropped).
	pub fn is_closed(&self) -> bool {
		self.broadcast.is_closed()
	}

	/// Ready once the source broadcast closes, so a pool can evict a dead broadcaster.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.broadcast.poll_closed(waiter)
	}

	/// Look up a rendition by kind and name. Video and audio are separate axes, so a
	/// video and an audio rendition may share a name without colliding. A rendition is found
	/// only once the catalog declares its join interval, or [`Config::fallback_interval`] numbers
	/// it while the catalog declares none.
	pub fn rendition(&self, kind: Kind, name: &str) -> Option<Arc<Rendition>> {
		self.renditions.get(kind, name)
	}

	/// The same visible renditions as the master, with URIs relative to the requesting
	/// media playlist. An include nests three more directories below the master.
	#[cfg(feature = "server")]
	pub(crate) fn playlists(&self, query: Option<&str>, included: bool) -> Vec<(Arc<Rendition>, String)> {
		let mut listed: Vec<_> = self
			.renditions
			.snapshot()
			.into_iter()
			.filter(|r| r.is_enabled() && r.is_advertised())
			.map(|r| {
				let uri = master::rendition_uri(&self.token, r.kind, &r.name, query);
				(r, uri)
			})
			.collect();
		if let Some(include) = &self.include {
			listed.extend(
				include
					.playlists(&self.token, query, false)
					.into_iter()
					.map(|(r, uri, _)| (r, uri)),
			);
		}
		let prefix = if included { "../../../../../../" } else { "../../../" };
		for (_, uri) in &mut listed {
			*uri = format!("{prefix}{}", master::quoted_string(uri));
		}
		listed
	}

	/// A cursor over rendition add/remove events, for a consumer that mirrors or records the
	/// whole broadcast. It replays the current renditions, then yields changes, and returns
	/// `Ok(None)` when the catalog finishes cleanly or another publisher takes over.
	/// A rendition is added once the catalog declares its join interval, which an unhinted
	/// publisher measures over its first second or group, or right away on
	/// [`Config::fallback_interval`] while the catalog declares none.
	pub fn renditions(&self) -> renditions::Consumer {
		self.renditions.subscribe()
	}

	/// The rendition `kind` and `name` name, once the catalog lists it, or `None` once a catalog
	/// declaring its join interval lacks it, or the catalog closed without it. One an emptied
	/// catalog dropped waits for the ended tail to serve it. Bounding the wait is the caller's
	/// policy.
	#[cfg(feature = "server")]
	#[kio::wrapper]
	pub(crate) fn poll_found(&self, waiter: &kio::Waiter, kind: Kind, name: &str) -> Poll<Option<Arc<Rendition>>> {
		self.renditions.poll_found(waiter, kind, name)
	}

	/// Ready once at least one rendition has a playable media playlist or a settled failure.
	/// How long to wait is the caller's policy: wrap this in a timeout as needed.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_ready(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.renditions.poll_ready(waiter)
	}

	/// Ready once the [master playlist](Self::master_playlist) can list the enabled, non-refused
	/// renditions and every include has settled its catalog and broadcast bindings. An offline
	/// include or referenced broadcast waits for an announcement only if nothing else can be listed. Players keep their
	/// first master, so serve it once ready or after a bounded wait chosen by the caller.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_advertised(&self, waiter: &kio::Waiter) -> Poll<()> {
		let own = self.renditions.poll_advertised(waiter);
		let Some(include) = &self.include else { return own };
		// The root watcher installs its includes before publishing the first rendition set.
		ready!(self.renditions.poll_catalogued(waiter));
		let listable = self.renditions.listable(waiter);
		if ready!(include.poll_advertised(waiter, listable)) && !listable {
			return Poll::Ready(());
		}
		own
	}

	/// Version every segment URL with `generation`, a label for the publisher run the
	/// broadcast carries now, or stop versioning with `None` (the default).
	///
	/// A restarted publisher is spliced into the same broadcast and restarts its segment
	/// numbers, so `seg/{tag}.0.m4s` would name different bytes on each run. Supply a new generation
	/// before the new run's media flows. Replacing one drops every listed segment and every
	/// init built from the old run's media, while the first only labels the run already flowing. A segment URL carrying any other generation
	/// is refused. Init URLs need none: they carry a hash of their bytes.
	///
	/// Fails unless `generation` is non-empty ASCII letters, digits, `-`, and `_`.
	pub fn set_generation(&self, generation: Option<&str>) -> crate::Result<()> {
		if let Some(generation) = generation
			&& (generation.is_empty()
				|| !generation
					.bytes()
					.all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
		{
			return Err(crate::Error::InvalidGeneration(generation.to_string()));
		}
		self.renditions.fanout().set_generation(generation.map(Arc::from));
		Ok(())
	}

	/// Where the media playlists of `range` of the recording start together, for
	/// [`vod::Playlist::with_align`]: where the earliest segment of it any rendition recorded starts,
	/// included ones too. `None` when none of them holds any of it, or one may still record more, so
	/// players reload its playlist.
	///
	/// It reads the frame headers of each rendition around the first segment and the last, and no
	/// media unless the rendition recorded a single group that declares no end. Bounding the wait is
	/// the caller's policy.
	pub async fn vod_start(&self, range: impl std::ops::RangeBounds<Duration>) -> Option<Duration> {
		let mut listed: Vec<_> = self.listed(true).collect();
		if let Some(include) = &self.include {
			let included = include.playlists(&self.token, None, true).into_iter();
			listed.extend(included.map(|(rendition, ..)| rendition));
		}
		let mut start = vod::Start::new(&listed, range);
		kio::wait(|waiter| start.poll(waiter)).await
	}

	/// The own renditions the master lists, or those a range of the recording may hold.
	fn listed(&self, recorded: bool) -> impl Iterator<Item = Arc<Rendition>> {
		self.renditions.snapshot().into_iter().filter(move |rendition| {
			// One disabled by now may have been enabled when it was recorded.
			(rendition.is_enabled() || recorded) && (rendition.is_advertised() || recorded && rendition.is_recorded())
		})
	}

	/// Render the multivariant (master) playlist from the current renditions.
	///
	/// `query` is an optional query string (without the leading `?`, e.g. `jwt=<token>`)
	/// appended to every child media-playlist URL, so a credential the master was fetched
	/// with propagates to the rendition playlists a stock player loads next. It is an
	/// argument rather than a [`Config`] field because one broadcaster fans out to viewers
	/// holding different tokens; a credential in `Config` would embed one viewer's in
	/// another's playlist.
	///
	/// A broadcaster obtained from `Server` also lists include renditions from their
	/// catalogs, starting their media only on request. `Broadcaster::new` exports the own
	/// renditions only, so a recorder never demands includes.
	///
	/// Lists only enabled own renditions a player can start, i.e. ones listing at least one segment,
	/// so an early render may list audio alone, or nothing at all. A disabled rendition (catalog `enabled: false`) is left out until
	/// it re-enables, while its media playlist keeps serving.
	pub fn master_playlist(&self, query: Option<&str>) -> String {
		self.master_playlist_with_sources(query).0
	}

	/// [`master_playlist`](Self::master_playlist) with the catalogs and media its variants use.
	pub(crate) fn master_playlist_with_sources(&self, query: Option<&str>) -> (String, Sources) {
		let (video, audio, sources) = self.variants(query, false);
		(master::render_live(&video, &audio), sources)
	}

	/// The variants [`master_playlist`](Self::master_playlist) lists and their sources, or those a
	/// range of the recording may hold.
	pub(crate) fn variants(
		&self,
		query: Option<&str>,
		recorded: bool,
	) -> (Vec<master::VideoVariant>, Vec<master::LiveAudio>, Sources) {
		let mut sources = Sources([Source::new(self.broadcast.info())].into());
		let mut video = Vec::new();
		let mut audio = Vec::new();
		for rendition in self.listed(recorded) {
			rendition.add_sources(&mut sources);
			match rendition.kind {
				Kind::Video => video.push(master::VideoVariant {
					uri: master::rendition_uri(&self.token, Kind::Video, &rendition.name, query),
					bandwidth: rendition.bandwidth(),
					width: rendition.width,
					height: rendition.height,
					codec: rendition.codec.clone(),
				}),
				Kind::Audio => audio.push(rendition.audio_variant(
					master::rendition_uri(&self.token, Kind::Audio, &rendition.name, query),
					None,
				)),
			}
		}
		if let Some(include) = &self.include {
			let (extra_video, extra_audio) = include.variants(&self.token, query, recorded, &mut sources);
			video.extend(extra_video);
			audio.extend(extra_audio);
		}
		(video, audio, sources)
	}

	/// The include rendition `at` names, once the catalog is read.
	#[cfg(feature = "server")]
	#[kio::wrapper]
	pub(crate) fn poll_include(
		&self,
		waiter: &kio::Waiter,
		at: &Include,
		kind: Kind,
		name: &str,
	) -> Poll<crate::Result<include::Lookup>> {
		ready!(self.renditions.poll_catalogued(waiter));
		match &self.include {
			Some(include) => include.poll_rendition(waiter, at, kind, name),
			None => Poll::Ready(Ok(include::Lookup::Unknown)),
		}
	}

	/// Render the DASH manifest (MPD) from the current renditions' segments, or `None` while nothing is listable yet (every `SegmentTimeline`
	/// would be empty, which players reject).
	///
	/// Live broadcasts render a `dynamic` presentation anchored at the catalog's declared
	/// wall clock (or, absent one, at an anchor estimated from the first segment's arrival); a
	/// finished broadcast renders `static`. `query` propagates to every child URL exactly as
	/// in [`master_playlist`](Self::master_playlist).
	///
	/// A disabled rendition is left out, as in the master playlist. Each representation names
	/// its init by a hash of the bytes, so a rendition is left out until its init is known. An
	/// inline-parameter-set codec only learns it from media, so rendering starts building each
	/// missing init in the background and a later render lists that rendition; no render waits
	/// on one.
	///
	/// Fails with [`CatalogFailed`](crate::Error::CatalogFailed) once the catalog failed, rather
	/// than turning a truncated presentation `static`. A rendition whose own media track failed is
	/// left out instead, and its [`Rendition`] listings fail.
	pub fn manifest(&self, query: Option<&str>) -> crate::Result<Option<String>> {
		Ok(self.manifest_with_sources(query)?.map(|(body, _)| body))
	}

	/// The manifest and the bindings of representations with a rendered timeline.
	pub(crate) fn manifest_with_sources(&self, query: Option<&str>) -> crate::Result<Option<(String, Sources)>> {
		let mut sources = Sources([Source::new(self.broadcast.info())].into());
		if let Some(err) = self.renditions.failure() {
			return Err(err);
		}
		let mut video = Vec::new();
		let mut audio = Vec::new();
		let mut availability_start = None;
		// A failure left out of the listing, answered if no other rendition lists, now or once
		// its init is built.
		let mut skipped = None;
		let mut listable = false;
		// An enabled rendition whose init is still building, which a later render lists.
		let mut pending = false;
		for rendition in self.renditions.snapshot() {
			// Every rendition shares the catalog's one root clock, so any of them can
			// supply the declared wall anchor.
			if availability_start.is_none() {
				availability_start = rendition.wall_clock(moq_net::Timestamp::ZERO);
			}
			if !rendition.is_enabled() || rendition.is_minted() {
				continue;
			}
			// Without its init there is nothing to name in `initialization`, so it is left out
			// of this render.
			rendition.start_init();
			pending |= rendition.init_pending();
			let representation = match rendition.representation() {
				Ok(representation) => {
					listable = true;
					representation
				}
				// Its own playlist answers the error, while its siblings stay listed.
				Err(err) if rendition.failed_alone() => {
					skipped.get_or_insert(err);
					continue;
				}
				Err(err) => return Err(err),
			};
			// The MPD renderer omits empty timelines, even when their init is ready.
			if representation.as_ref().is_some_and(|rep| !rep.segments.is_empty()) {
				rendition.add_sources(&mut sources);
			}
			match rendition.kind {
				Kind::Video => video.extend(representation),
				Kind::Audio => audio.extend(representation),
			}
		}

		if let (false, Some(err)) = (listable, skipped) {
			return Err(err);
		}
		let representations = || video.iter().chain(&audio);
		if representations().all(|rep| rep.segments.is_empty()) {
			return Ok(None);
		}
		// Static only once every representation is final and no init is still building, so
		// neither a listed nor a pending rendition stops being refreshed early.
		let finished = !pending && representations().all(|rep| rep.ended);
		if !finished {
			// A dynamic presentation needs pts 0 anchored to the wall clock. The fallback is
			// set whenever a segment has been listed.
			availability_start = availability_start.or_else(|| self.renditions.anchor());
			if availability_start.is_none() {
				return Ok(None);
			}
		}

		// Every representation shares one depth, so advertise what the shortest live one still lists.
		let window = representations()
			.filter(|rep| !rep.ended && !rep.segments.is_empty())
			.map(|rep| rep.depth)
			.min()
			.unwrap_or_else(|| self.renditions.window());
		let body = mpd::render_manifest(
			&mpd::Manifest {
				identity: self.token.clone(),
				availability_start,
				publish: self.clock.wall(),
				window,
				finished,
				video,
				audio,
			},
			query,
		);
		Ok(Some((body, sources)))
	}

	/// Build video inits until one enabled video rendition is listable, or none is left that
	/// could be. A DASH player picks its adaptation sets from the first manifest it loads, so that
	/// one must not lack video only because no init was built yet, while any one built init is
	/// enough to render at once. Bounding the wait is the caller's policy.
	#[cfg_attr(
		not(feature = "server"),
		expect(dead_code, reason = "only the `server` feature uses it")
	)]
	#[cfg_attr(any(test, feature = "server"), kio::wrapper)]
	pub(crate) fn poll_video_init(&self, waiter: &kio::Waiter) -> Poll<()> {
		self.renditions.poll_video_init(waiter)
	}

	/// Resolve once the broadcast has something the DASH manifest lists (its first complete
	/// segment, or an already-ended track); a reconfigured rendition's predecessor's segments
	/// don't count. Renditions start their segments together, so the readiness of the first
	/// rendition that can be served stands in for the broadcast's. Bounding the wait is the caller's policy.
	#[cfg_attr(
		not(feature = "server"),
		expect(dead_code, reason = "only the `server` feature uses it")
	)]
	pub(crate) async fn represented(&self) {
		let renditions = self.renditions.snapshot();
		kio::wait(
			|waiter| match renditions.iter().find(|rendition| rendition.poll_servable(waiter)) {
				Some(rendition) => rendition.poll_represented(waiter),
				None => Poll::Ready(()),
			},
		)
		.await;
	}

	#[cfg(any(feature = "server", test))]
	pub(crate) fn replaced(&self) {
		self._guard.replaced();
	}

	/// Whether the current catalog contains no servable renditions (serve path).
	#[cfg_attr(
		not(feature = "server"),
		expect(dead_code, reason = "only the `server` feature uses it")
	)]
	pub(crate) fn is_empty(&self) -> bool {
		self.renditions.is_empty()
	}
}

/// What a catalog watcher reconciles besides its own rendition set.
enum Role {
	/// A root broadcast, following its catalog's includes when an HTTP server serves it, and
	/// choosing the grid its renditions and includes segment on.
	Root {
		include: Option<Box<include::Producer>>,
		grid: Grid,
	},
	/// A broadcast included in a root broadcast. Its renditions take the root catalog's
	/// `sync`, so they share the root's timeline and grid whatever the include declares.
	Include {
		root: kio::Consumer<hang::catalog::Timeline>,
		grid: Grid,
	},
}

/// The join interval a root broadcast and its includes number segments on (see
/// [`Config::fallback_interval`]), shared by their catalog watchers so whichever numbers a
/// rendition first pins it for all.
#[derive(Clone)]
struct Grid(Arc<Mutex<Interval>>);

enum Interval {
	/// Until a rendition is numbered: the root catalog's declared `sync.interval`, or the
	/// fallback, if any, while it declares none.
	Unpinned { fallback: Option<Duration> },
	/// The interval a rendition was numbered on, for good. `warned` once a catalog declared
	/// another, so a republish does not repeat the warning.
	Pinned { interval: Duration, warned: bool },
}

impl Grid {
	fn new(fallback: Option<Duration>) -> Self {
		Self(Arc::new(Mutex::new(Interval::Unpinned {
			fallback: fallback.filter(|interval| !interval.is_zero()),
		})))
	}

	/// The interval to number segments on for a root catalog declaring `declared`.
	fn resolve(&self, declared: Option<Duration>) -> Option<Duration> {
		match &mut *self.0.lock().unwrap() {
			Interval::Unpinned { fallback } => declared.or(*fallback),
			Interval::Pinned { interval, warned } => {
				if !*warned && declared.is_some_and(|declared| declared != *interval) {
					*warned = true;
					tracing::warn!(
						?declared,
						kept = ?interval,
						"keeping the sync interval segments were numbered on"
					);
				}
				Some(*interval)
			}
		}
	}

	/// Keep `interval` for good, since a rendition was numbered on it.
	fn numbered(&self, interval: Option<Duration>) {
		let mut state = self.0.lock().unwrap();
		if let (Interval::Unpinned { .. }, Some(interval)) = (&*state, interval) {
			*state = Interval::Pinned {
				interval,
				warned: false,
			};
		}
	}
}

/// Follows a broadcast's catalog into its rendition set, as a driver task.
struct WatchCatalog {
	source: moq_mux::Source,
	renditions: renditions::Producer,
	role: Role,
	/// The source's catalog broadcast, the one its token names and its source holds for good, so
	/// the catalog, the media subscriptions, and the closed check all refer to it.
	broadcast: moq_net::broadcast::Consumer,
	/// The one catalog track it reads.
	format: catalog::CatalogFormat,
	/// The next retry's backoff, before jitter.
	delay: Duration,
	state: Watch,
}

enum Watch {
	/// Waiting for the catalog subscription, or the failure it started with.
	Subscribing(catalog::Subscribing<()>),
	/// Waiting out a failed subscription's backoff, unless the broadcast closes first.
	Backoff(kio::clock::Sleep),
	Reading {
		consumer: Box<catalog::Consumer<()>>,
		/// An include's latest catalog, re-synced when the root's media changes.
		latest: Option<catalog::hang::Catalog>,
	},
	/// The catalog ended having listed nothing here, as a publisher that drops its tracks before its
	/// broadcast leaves a recording: looking for the last update that listed something.
	Recalling {
		history: Box<catalog::History>,
		last: Option<catalog::hang::Catalog>,
		budget: kio::coop::Budget,
	},
}

impl WatchCatalog {
	fn new(
		source: moq_mux::Source,
		broadcast: moq_net::broadcast::Consumer,
		renditions: renditions::Producer,
		role: Role,
		format: catalog::CatalogFormat,
		catalog: Option<InitialCatalog>,
	) -> Self {
		let _ = renditions.fanout().format.set(format);
		let state = match catalog {
			Some(InitialCatalog::Ready(consumer)) => Watch::Reading { consumer, latest: None },
			Some(InitialCatalog::Subscribing(subscribing)) => Watch::Subscribing(subscribing),
			None => Watch::Subscribing(catalog::Subscribing::new(&broadcast, format)),
		};
		Self {
			source,
			renditions,
			role,
			broadcast,
			format,
			delay: CATALOG_RETRY_MIN,
			state,
		}
	}

	/// The next catalog to sync, `Ok(None)` once the stream ends cleanly.
	fn poll_catalog(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<Option<catalog::hang::Catalog>>> {
		let Watch::Reading { consumer, latest } = &mut self.state else {
			unreachable!("reading the catalog");
		};
		if let Poll::Ready(next) = consumer.poll_next(waiter) {
			return Poll::Ready(next.map(|next| next.map(|timed| timed.value)).map_err(|err| {
				tracing::warn!(%err, "broadcast catalog stream ended with error");
				err.into()
			}));
		}
		if let (Role::Include { root, .. }, Some(catalog)) = (&self.role, &latest)
			&& let Poll::Ready(Ok(())) = root.poll(waiter, |sync| match **sync != catalog.sync {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}) {
			return Poll::Ready(Ok(latest.take()));
		}
		Poll::Pending
	}

	/// Reconcile the renditions with `catalog`.
	fn sync(&mut self, mut catalog: catalog::hang::Catalog) {
		let grid = match &self.role {
			Role::Root { include, grid } => {
				catalog.sync.interval = grid.resolve(catalog.sync.interval);
				if let Some(include) = include {
					include.sync(&self.source, &catalog);
				}
				grid
			}
			Role::Include { root, grid } => {
				catalog.sync = *root.read();
				grid
			}
		};
		// A catalog that numbers nothing, such as one listing no media yet, leaves a later
		// declaration free to take over.
		if self.renditions.sync(&self.source, &catalog) {
			grid.numbered(catalog.sync.interval);
		}
		if let (Role::Include { .. }, Watch::Reading { latest, .. }) = (&self.role, &mut self.state) {
			*latest = Some(catalog);
		}
	}

	/// Record the catalog's end in the renditions.
	fn finish(&self, result: crate::Result<()>) {
		let failed = result.is_err();
		self.renditions.finish(result);
		// The root catalog lists the includes: once it fails, stop following and advertising
		// them too. A clean end freezes the final catalog, which keeps its entries, as the own
		// renditions keep their final set.
		if failed
			&& let Role::Root {
				include: Some(include), ..
			} = &self.role
		{
			include.clear();
		}
	}
}

impl kio::Task for WatchCatalog {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			match &mut self.state {
				Watch::Subscribing(subscribing) => {
					self.state = match ready!(subscribing.poll_ok(waiter)) {
						Ok(consumer) => Watch::Reading {
							consumer: Box::new(consumer),
							latest: None,
						},
						Err(err) => {
							tracing::warn!(%err, "failed to subscribe to broadcast catalog, retrying");
							let wait = self.delay.mul_f64(0.5 + kio::clock::rng().random::<f64>() / 2.0);
							self.delay = (self.delay * 2).min(CATALOG_RETRY_MAX);
							Watch::Backoff(kio::clock::sleep(wait))
						}
					};
				}
				Watch::Backoff(sleep) => {
					if self.broadcast.poll_closed(waiter).is_ready() {
						self.renditions.close();
						return Poll::Ready(());
					}
					ready!(waiter.poll_future(std::pin::Pin::new(sleep)));
					self.state = Watch::Subscribing(catalog::Subscribing::new(&self.broadcast, self.format));
				}
				Watch::Reading { .. } => match ready!(self.poll_catalog(waiter)) {
					Ok(Some(catalog)) => self.sync(catalog),
					Ok(None) if self.renditions.recall() => {
						self.state = Watch::Recalling {
							history: Box::new(catalog::History::new(&self.broadcast, self.format, None..None)),
							last: None,
							budget: kio::coop::Budget::new(32),
						};
					}
					Ok(None) => {
						self.finish(Ok(()));
						return Poll::Ready(());
					}
					Err(err) => {
						self.finish(Err(err));
						return Poll::Ready(());
					}
				},
				Watch::Recalling { history, last, budget } => {
					ready!(budget.poll_yield(waiter));
					match ready!(history.poll_next(waiter)) {
						Ok(Some(update)) => {
							let catalog = update.value;
							// One naming includes this broadcast serves lists what they do.
							let includes =
								matches!(self.role, Role::Root { include: Some(_), .. }) && !catalog.include.is_empty();
							if includes || !catalog.video.renditions.is_empty() || !catalog.audio.renditions.is_empty()
							{
								*last = Some(catalog);
							}
							continue;
						}
						Ok(None) => {}
						Err(err) => tracing::debug!(%err, "an ended catalog's history can't be read"),
					}
					if let Some(catalog) = last.take() {
						self.sync(catalog);
					}
					self.finish(Ok(()));
					return Poll::Ready(());
				}
			}
		}
	}
}

#[cfg(test)]
mod tests;
