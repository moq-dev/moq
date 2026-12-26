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
mod config;
pub(crate) mod driver;
#[cfg(any(test, feature = "_fuzz"))]
pub(crate) mod fuzz;
mod grid;
pub(crate) mod include;
pub(crate) mod limit;
mod listing;
pub mod master;
mod mpd;
mod playlist;
mod rendition;
mod route;
mod source;
mod watch;

pub mod renditions;
pub mod segments;

use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};
use std::time::Duration;

use moq_mux::catalog;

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

pub use config::Config;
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
pub use source::{Source, Sources};
pub(crate) use watch::InitialCatalog;
use watch::{Grid, Role, WatchCatalog};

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

#[cfg(test)]
mod tests;
