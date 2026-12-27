//! HTTP server: serves HLS and DASH for MoQ broadcasts, fetching media on demand.
//!
//! Routes are path-based, so one server can expose many broadcasts:
//!
//! ```text
//! GET /{broadcast}/master.m3u8
//! GET /{broadcast}/manifest.mpd
//! GET /{broadcast}/@{token}/{kind}/{rendition}/media.m3u8
//! GET /{broadcast}/@{token}/{kind}/{rendition}/init.{hash}.mp4
//! GET /{broadcast}/@{token}/{kind}/{rendition}/seg/{tag}.{segment}.m4s
//! GET /{broadcast}/@{token}/{kind}/{rendition}/seg/{tag}.t{pts}.m4s
//! ```
//!
//! The master playlist and manifest list the stream serving the broadcast now, and every
//! URL they list is under that `@{token}`: a 64-bit hash of its identity, which a session
//! mints for a route whose wire carries none, together with whether it was minted, so a minted
//! identity and a named one with the same text never share URLs. A publisher that restarts gets
//! its own URLs, so a playlist URL never resets its media sequence. A replaced identity keeps
//! serving its URLs while its broadcast stays open, but its playlists end at the segments listed
//! before the replacement, even if its publisher keeps sending. Reload the master to reach the
//! replacement. A recording cursor on the old identity ends there too.
//!
//! When a remote publisher disconnects without a replacement, its last identity's URLs linger.
//! A playlist can list segments from metadata alone. Only cached media remains available,
//! so a listed segment missing from the cache answers 404 with `Cache-Control: no-store`.
//! The server follows a broadcast while requested or held by [`Server::broadcaster`]. Once no
//! request is served from it for the playlist window plus a grace period, its subscriptions end,
//! live or not, and the next request follows it afresh. A path that never delivered a
//! catalog is forgotten with its last request.
//! `?start=` and `?end=` on `media.m3u8`, media times in decimal seconds, ask for that range of the
//! recording as a VOD playlist, `start=0` for all of it. A master playlist carries both to its
//! media playlists, and `align`, where they start together, once the recording holds the range.
//!
//! A refused request answers a short plain-text reason, such as `publisher identity not live`
//! for a URL whose identity no longer serves, on which a player reloads the master.
//!
//! `{kind}` is `video` or `audio`, so a video and an audio rendition that share a
//! name address distinct resources. The two `seg/` forms name the same bytes: HLS
//! playlists address a segment by its number, the DASH manifest by its
//! `pts` in milliseconds (`$Time$`). `{hash}` is a hash of the init segment's bytes, so a
//! reconfigured rendition gets a new init URL. A broadcaster given a generation
//! ([`Broadcaster::set_generation`](crate::export::Broadcaster::set_generation))
//! prefixes every segment file with it (`seg/{generation}.{tag}.{segment}.m4s`), and
//! refuses segment URLs carrying any other.
//!
//! A request reaches only broadcasts on the origin given to [`Server::new`]. What a served
//! broadcast's catalog names in other broadcasts, as a rendition's `broadcast` reference or an
//! `include` entry, resolves through [`Config::references`] instead and is served under the
//! broadcast that names it. A reference it can't reach is left out, and its path
//! logged.
//!
//! Every request is served. To gate access, wrap [`Server::router`] in your own
//! [`axum`] middleware. It runs before routing, so a rejected request never reaches
//! the origin, but it also sees the raw request URI rather than the path segments
//! the server decodes. A broadcast occupies every segment before the `@{token}` (or the
//! master and manifest), still percent-encoded: `/project/li%76e/master.m3u8` serves the
//! broadcast `project/live`. Decode each segment before matching it against a policy, or a
//! name can be encoded past the check.
//!
//! An embedder that authorizes each request itself (a token scoping the broadcast, a
//! stats-metered origin per tenant) skips the router instead: parse the path with
//! [`Route::parse`](crate::export::Route::parse), check
//! [`Route::broadcast`](crate::export::Route::broadcast), rewrite it relative to the scope, and
//! answer with [`Server::respond`] on a `Server` built from that scope's origin, keeping one
//! per scope so its requests share one pool. The decoded broadcast is what a policy should
//! check. A [`Request`] carries the query its child URLs propagate and whether to serve only
//! an identity publishing now, and the embedder stamps whatever headers its cache needs onto
//! the response. A fleet of servers behind one name sets [`Config::named`], since only a named
//! identity lists the same URLs on every server.
//!
//! ```no_run
//! use axum::http::StatusCode;
//! use axum::middleware::{self, Next};
//! use axum::extract::Request;
//! use axum::response::Response;
//!
//! async fn gate(req: Request, next: Next) -> Result<Response, StatusCode> {
//!     match req.headers().get("authorization") {
//!         Some(token) if token == "secret" => Ok(next.run(req).await),
//!         _ => Err(StatusCode::UNAUTHORIZED),
//!     }
//! }
//!
//! # fn build(server: moq_hls::Server) -> axum::Router {
//! server.router().layer(middleware::from_fn(gate))
//! # }
//! ```

#[cfg(test)]
mod include_tests;
#[cfg(test)]
mod limit_tests;
#[cfg(test)]
mod pending_test;
mod range;
#[cfg(test)]
mod retention_test;
mod routes;

pub use range::Range;
pub use routes::{READY_TIMEOUT, Request};

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::Poll;
use std::time::Duration;

use axum::Router;
use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared};
use kio::clock::Instant;

use crate::export::driver::{Owner, Spawner};
use crate::export::{self, Broadcaster, Driver};

/// How long to wait for the route serving a requested broadcast to answer: a covering
/// dynamic route may never do so.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long past the playlist window a broadcast with no request stays followed. Every player
/// polls well inside the window, so one idle past this has no player left to serve: a live
/// broadcast stops costing its subscriptions, and an ended one's tail goes.
pub const IDLE_GRACE: Duration = Duration::from_secs(30);

/// How a [`Server`] serves.
#[derive(Clone, Default)]
#[non_exhaustive]
pub struct Config {
	/// The export each broadcaster runs.
	pub export: export::Config,
	/// Serve only an identity its publisher named, refusing a minted one with `409 Conflict`
	/// before subscribing to anything. A session mints an identity for one announcement on one
	/// hop, so each server behind one name would list different URLs for it.
	pub named: bool,
	/// Where a served catalog's `broadcast` references and `include` entries resolve, defaulting
	/// to the served origin. References are relative to the catalog's path, so this must have the
	/// served origin's [root](moq_net::origin::Consumer::root).
	///
	/// Set a wider scope to serve one broadcast that draws on others, such as a transcode
	/// pointing back at `../source`, without serving those by request. A catalog then reaches any
	/// broadcast in this scope, so grant no more than its viewers may see.
	pub references: Option<moq_net::origin::Consumer>,
	/// Serve live media playlists as Low-Latency HLS: parts, blocking reloads, delta updates and
	/// rendition reports. Off by default, which serves classic HLS and ignores a player's
	/// `_HLS_*` directives.
	///
	/// Requesting a playlist then fetches its recent segments to index their parts. A cache in
	/// front must key playlists by the full query, as every reload carries its own directives.
	pub low_latency: bool,
}

impl std::fmt::Debug for Config {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		let references = self.references.as_ref().map(|origin| origin.allowed());
		f.debug_struct("Config")
			.field("export", &self.export)
			.field("named", &self.named)
			.field("references", &references)
			.field("low_latency", &self.low_latency)
			.finish()
	}
}

impl From<export::Config> for Config {
	fn from(export: export::Config) -> Self {
		Self {
			export,
			..Default::default()
		}
	}
}

/// HLS export HTTP server. Cheap to clone (shared inner).
#[derive(Clone)]
pub struct Server {
	inner: Arc<Inner>,
}

struct Inner {
	/// What requests may name.
	origin: moq_net::origin::Consumer,
	/// Where a served catalog's references resolve (see [`Config::references`]).
	references: moq_net::origin::Consumer,
	/// Watches the whole scope while the server lives, so a lazily discovering client
	/// session asks its peer once rather than once per requested path, which an HTTP
	/// client could otherwise name without bound.
	_watch: moq_net::announce::Consumer,
	config: Config,
	spawner: Spawner,
	/// Taken by the caller or started on Tokio at the first export, once across all clones.
	driver: Mutex<Option<Driver>>,
	broadcasts: Mutex<Broadcasts>,
}

/// Lookups, lease handoff and idle eviction all use this lock.
#[derive(Default)]
struct Broadcasts {
	/// Each requested broadcast, followed until it goes a linger without a request.
	followed: HashMap<String, Arc<Followed>>,
	/// Only the waiters own a resolution. The last cancellation drops its upstream work.
	pending: HashMap<Arc<str>, Weak<Pending>>,
}

/// Every waiter polls a clone of the same future. The pool holds only a weak reference,
/// so the owned server in the future cannot form a cycle.
struct Pending {
	inner: Arc<Inner>,
	name: Arc<str>,
	resolve: Shared<BoxFuture<'static, Resolution>>,
}

impl Pending {
	fn remove(&self, broadcasts: &mut Broadcasts) {
		// A late waiter or the last cancellation can race a new resolution of this name.
		if broadcasts
			.pending
			.get(&self.name)
			.is_some_and(|entry| std::ptr::eq(entry.as_ptr(), self))
		{
			broadcasts.pending.remove(&self.name);
		}
	}
}

impl Drop for Pending {
	fn drop(&mut self) {
		self.remove(&mut self.inner.broadcasts.lock().unwrap());
	}
}

#[derive(Clone)]
enum Resolution {
	Found(Arc<Handoff>),
	Offline,
	Minted,
}

/// Keep an installed path followed until every waiter has taken its own lease or dropped.
/// This is not a visit: even a newly read catalog must not start the linger clock here.
struct Handoff(Arc<Followed>);

impl Drop for Handoff {
	fn drop(&mut self) {
		self.0.unhold();
	}
}

/// Why no identity serves a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unserved {
	/// Nothing serves the path, and no ended identity's tail lingers there.
	NotLive,
	/// A minted identity serves the path, which [`Config::named`] refuses.
	Minted,
}

/// The publisher identities serving one broadcast path.
struct Followed {
	identities: Mutex<Identities>,
	/// How many handles [`Server::broadcaster`] gave out are alive; each holds the path followed.
	leases: kio::Producer<usize>,
	/// Follows the path. Aborted with the last handle, so a dropped server stops following.
	task: OnceLock<Owner>,
}

struct Identities {
	/// The identity the master playlist and manifest list: the latest to take over, which keeps
	/// serving cached media once nothing serves the path. A takeover no request has asked for
	/// is not listed here (see [`Serving::Pending`]).
	current: Broadcaster,
	/// Who serves the path now.
	serving: Serving,
	/// Every identity a listed URL still names, the current one included. A replaced
	/// identity stays until its broadcast closes so its listed URLs still address the same stream.
	by_id: HashMap<Arc<str>, Broadcaster>,
	/// When the path was last used: a lease dropped having served something, or for the first time
	/// with a catalog read, so a slow broadcast keeps warming up between refused requests. `None`
	/// before either, when the path is forgotten with its last lease rather than after a linger.
	used: Option<Instant>,
}

/// Who serves a followed path now, as its follower last saw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Serving {
	/// The current identity.
	Current,
	/// An identity no request has asked for since it took over: nothing is read from it, not
	/// even its catalog, so an unwatched takeover costs a metered origin nothing. The current
	/// identity is the one it replaced, whose tail lingers.
	Pending,
	/// Nothing: the current identity's tail lingers.
	Nothing,
	/// A minted identity, which [`Config::named`] refuses: the current identity is the named one it
	/// replaced, whose tail lingers.
	Minted,
}

/// Holds a path followed while a request is under way or a [`Broadcaster`] it handed out lives,
/// as a recording that sends no request needs its follower to end it at a takeover, and a lazy
/// playlist may wait longer than a linger for its first segment.
///
/// Taken under the pool lock, which eviction rechecks it under, so a path is never forgotten with
/// a lease on it.
struct Lease {
	followed: Weak<Followed>,
	/// Whether it served something: only then does dropping it count as a use of the path, so a
	/// refused request never keeps a tail lingering.
	served: AtomicBool,
}

impl Drop for Lease {
	fn drop(&mut self) {
		if let Some(followed) = self.followed.upgrade() {
			followed.released(self.served.load(Ordering::Relaxed));
			followed.unhold();
		}
	}
}

/// A followed path, held by a [`Lease`] until this drops or hands the lease to a broadcaster.
struct Leased {
	followed: Arc<Followed>,
	lease: Arc<Lease>,
}

impl Leased {
	/// A visit to `broadcaster`, which holds the path followed until it and its clones drop.
	fn visit(&self, broadcaster: Broadcaster) -> Visit {
		Visit {
			broadcaster: broadcaster.leased(self.lease.clone()),
			lease: self.lease.clone(),
		}
	}
}

/// One lookup of a followed path. Its broadcaster holds the path followed while it or a clone
/// lives, and the lookup counts as a use of the path only once [`used`](Self::used).
pub(crate) struct Visit {
	pub(crate) broadcaster: Broadcaster,
	lease: Arc<Lease>,
}

impl Visit {
	/// Count this lookup as a use of its path, which keeps the path followed for a linger after
	/// its lease drops.
	fn used(self) -> Broadcaster {
		self.lease.served.store(true, Ordering::Relaxed);
		self.broadcaster
	}

	/// `response`, counting this lookup as a use of its path only if it succeeded: a refusal, or a
	/// request abandoned before answering, never keeps a tail lingering.
	pub(crate) fn answer(&self, response: axum::response::Response) -> axum::response::Response {
		if response.status().is_success() {
			self.lease.served.store(true, Ordering::Relaxed);
		}
		response
	}
}

impl Followed {
	fn new(current: Broadcaster) -> Self {
		let by_id = HashMap::from([(current.token().clone(), current.clone())]);
		Self {
			identities: Mutex::new(Identities {
				current,
				serving: Serving::Current,
				by_id,
				used: None,
			}),
			leases: kio::Producer::new(0),
			task: OnceLock::new(),
		}
	}

	fn current(&self) -> (Broadcaster, Serving) {
		let identities = self.identities.lock().unwrap();
		(identities.current.clone(), identities.serving)
	}

	/// Whether a request can use what the follower tracks, rather than resolve the path afresh.
	/// An identity that closed while still listed as serving may be one the follower has yet to
	/// see replaced. A pending one starts only through a fresh resolution, which probes its
	/// catalog as a cold path does, so a claim that took the path back starts and serves its job,
	/// and a minted one is refused unread.
	fn settled(&self) -> bool {
		let identities = self.identities.lock().unwrap();
		match identities.serving {
			Serving::Current => !identities.current.is_closed(),
			Serving::Pending => false,
			Serving::Nothing | Serving::Minted => true,
		}
	}

	/// Whether a fresh resolution should keep this follower rather than replace it.
	fn listing(&self) -> bool {
		let identities = self.identities.lock().unwrap();
		identities.serving != Serving::Pending && !identities.current.is_closed()
	}

	/// The identity `id`, and whether it serves the path now; `Minted` for one no URL of
	/// this path names while a minted identity serves it, as a fresh resolution answers.
	fn identity(&self, id: &str) -> Result<Option<(Broadcaster, bool)>, Unserved> {
		let identities = self.identities.lock().unwrap();
		let Some(identity) = identities.by_id.get(id) else {
			return match identities.serving {
				Serving::Minted => Err(Unserved::Minted),
				Serving::Current | Serving::Pending | Serving::Nothing => Ok(None),
			};
		};
		// The current identity is live only while it serves the path, or while a pending one has
		// replaced it; a replaced one until it closes.
		let serves = matches!(identities.serving, Serving::Current | Serving::Pending)
			|| !identity.is_clone(&identities.current);
		Ok(Some((identity.clone(), serves && !identity.is_closed())))
	}

	/// Note a lease dropping: one that `served` something, or the first after a catalog was read,
	/// keeps the path followed for another linger.
	fn released(&self, served: bool) {
		let mut identities = self.identities.lock().unwrap();
		if served || (identities.used.is_none() && identities.current.is_catalogued()) {
			identities.used = Some(kio::clock::now());
		}
	}

	/// When the path goes idle once no lease holds it: at once if it was never used.
	fn idle_deadline(&self, linger: Duration) -> Instant {
		match self.identities.lock().unwrap().used {
			Some(used) => used.saturating_add(linger),
			None => kio::clock::now(),
		}
	}

	/// Taken under the pool lock, which also guards eviction.
	fn hold(&self) {
		if let Ok(mut leases) = self.leases.write() {
			*leases += 1;
		}
	}

	fn unhold(&self) {
		if let Ok(mut leases) = self.leases.write() {
			*leases -= 1;
		}
	}

	fn handoff(self: &Arc<Self>) -> Resolution {
		self.hold();
		Resolution::Found(Arc::new(Handoff(self.clone())))
	}

	/// Hold the path followed until the returned lease drops. Taken under the pool lock.
	fn lease(self: &Arc<Self>) -> Leased {
		self.hold();
		Leased {
			followed: self.clone(),
			lease: Arc::new(Lease {
				followed: Arc::downgrade(self),
				served: AtomicBool::new(false),
			}),
		}
	}

	/// Whether no lease holds the path and it has gone `linger` unused, or was never used.
	fn idle(&self, linger: Duration) -> bool {
		*self.leases.read() == 0 && self.idle_deadline(linger) <= kio::clock::now()
	}

	/// Ready once no lease holds the path.
	fn poll_unleased(&self, waiter: &kio::Waiter) -> Poll<()> {
		match self.leases.poll_ref(waiter, |leases| match **leases {
			0 => Poll::Ready(()),
			_ => Poll::Pending,
		}) {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => Poll::Pending,
		}
	}

	/// Record who serves the path now.
	fn serve(&self, serving: Serving) {
		self.identities.lock().unwrap().serving = serving;
	}

	/// Note that another identity took over, which the next request resolves afresh and starts.
	///
	/// The current identity, if still open, is being replaced: its playlists and recordings end at what it listed
	/// so far, even while its publisher keeps sending, so no reader that sees the replacement
	/// finds the old playlists still growing. If that identity takes the path back, it is served
	/// afresh under the same id: it reads the same records, so its segment URLs name the same
	/// bytes, and playlists are never cached, so only a player that reloads its ended playlist
	/// sees it go on.
	fn take_over(&self) {
		let mut identities = self.identities.lock().unwrap();
		// A closed one finishes its tail on its own, which a cut would truncate.
		if !identities.current.is_closed() {
			identities.current.replaced();
		}
		identities.serving = Serving::Pending;
	}

	/// Keep serving every identity of `replaced` still open, unless this one lists its id. A path
	/// that was used lingers afresh, so its players keep those identities' URLs even if
	/// this one never serves.
	fn adopt(&self, replaced: &Followed) {
		let replaced = replaced.identities.lock().unwrap();
		let mut identities = self.identities.lock().unwrap();
		identities.used = replaced.used.map(|_| kio::clock::now());
		for (id, broadcaster) in &replaced.by_id {
			if !broadcaster.is_closed() {
				identities
					.by_id
					.entry(id.clone())
					.or_insert_with(|| broadcaster.clone());
			}
		}
	}

	/// Forget every replaced identity whose broadcast closed, registering `waiter` on the rest.
	/// The current identity stays, so its ended tail serves until the path goes idle.
	fn forget_closed(&self, waiter: &kio::Waiter) {
		let mut identities = self.identities.lock().unwrap();
		let Identities { current, by_id, .. } = &mut *identities;
		by_id.retain(|_, broadcaster| broadcaster.is_clone(current) || broadcaster.poll_closed(waiter).is_pending());
	}
}

/// Whether `broadcast` carries an identity its publisher named.
fn named(broadcast: &moq_net::broadcast::Consumer) -> bool {
	broadcast
		.info()
		.identity
		.as_ref()
		.is_some_and(|identity| !identity.is_minted())
}

impl Server {
	/// Build a server reading broadcasts from `origin`, which it watches whole while it
	/// lives. Every request is served; gate access by layering middleware onto
	/// [`router`](Self::router).
	///
	/// The first export starts the driver on Tokio unless you [`take_driver`](Self::take_driver)
	/// before serving requests.
	///
	/// # Panics
	///
	/// If [`Config::references`] has another root than `origin`.
	pub fn new(origin: moq_net::origin::Consumer, mut config: Config) -> Self {
		let references = config.references.take().unwrap_or_else(|| origin.clone());
		assert_eq!(
			references.root(),
			origin.root(),
			"references need the served origin's root"
		);
		let (spawner, driver) = Spawner::new();
		Self {
			inner: Arc::new(Inner {
				_watch: origin.clone().with_hidden(true).announced(),
				origin,
				references,
				config,
				spawner,
				driver: Mutex::new(Some(driver)),
				broadcasts: Mutex::default(),
			}),
		}
	}

	/// Take responsibility for driving this server without spawning on Tokio.
	///
	/// Call before serving requests. Returns `None` if any clone already took the driver or
	/// started it on Tokio. Poll it or run [`Driver::run`] alongside requests and keep driving
	/// it while any broadcaster or rendition still serves, even after the server drops.
	#[must_use = "dropping the driver stops the server's background work"]
	pub fn take_driver(&self) -> Option<Driver> {
		self.inner.driver.lock().unwrap().take()
	}

	/// The axum router for the HLS endpoints, ready to nest or wrap in middleware.
	pub fn router(&self) -> Router {
		routes::router(self.clone())
	}

	/// The [`Broadcaster`] for the publisher identity serving `name` now, following each
	/// identity that takes over, or the last one to serve it while its ended tail lingers.
	/// Returns `None` if the broadcast is not announced once the origin has synced with the
	/// relay, or a minted identity serves it while [`Config::named`] refuses one.
	///
	/// Once another identity takes over, the one returned here ends: its playlists and its
	/// [`renditions`](Broadcaster::renditions) and [`segments`](crate::export::Rendition::segments)
	/// cursors finish cleanly after the segments it listed before the takeover, even if its
	/// publisher keeps sending. Ask again for the replacement, which starts on that ask.
	///
	/// The path stays followed while the returned handle or a clone of it lives.
	pub async fn broadcaster(&self, name: &str) -> Option<Broadcaster> {
		self.current(name, false).await.ok().map(|visit| {
			visit.broadcaster.start_watching();
			Visit::used(visit)
		})
	}

	/// The identity serving `name` now, or with `live` unset, the last one while its tail lingers.
	/// The path stays followed while the returned handle or a clone of it lives.
	pub(crate) async fn current(&self, name: &str, live: bool) -> Result<Visit, Unserved> {
		let leased = self.followed(name).await?;
		let (current, serving) = leased.followed.current();
		match serving {
			Serving::Minted => return Err(Unserved::Minted),
			// Still pending: resolving it afresh failed, so only the replaced identity's tail serves.
			Serving::Nothing | Serving::Pending if live => return Err(Unserved::NotLive),
			Serving::Current if live && current.is_closed() => return Err(Unserved::NotLive),
			Serving::Current | Serving::Pending | Serving::Nothing => {}
		}
		Ok(leased.visit(current))
	}

	/// The [`Broadcaster`] for the publisher identity `id` of `name`, while it serves, or with
	/// `live` unset, while its ended tail lingers. The path stays followed while the returned
	/// handle or a clone of it lives.
	pub(crate) async fn identity(&self, name: &str, id: &str, live: bool) -> Result<Option<Visit>, Unserved> {
		let leased = self.followed(name).await?;
		let identity = leased
			.followed
			.identity(id)?
			.filter(|(_, serves)| !live || *serves)
			.map(|(identity, _)| leased.visit(identity));
		Ok(identity)
	}

	/// Follow `name` from the identity serving it now, unless it is followed already, leased so
	/// it stays followed while the caller uses it.
	async fn followed(&self, name: &str) -> Result<Leased, Unserved> {
		loop {
			// Resolve whatever serves the path now unless the follower tracks it (see
			// `Followed::settled`), falling back to the ended tail.
			let (pending, lingering) = {
				let mut broadcasts = self.inner.broadcasts.lock().unwrap();
				let followed = broadcasts.followed.get(name);
				if let Some(followed) = followed
					&& followed.settled()
				{
					return Ok(followed.lease());
				}
				let lingering = followed.map(Followed::lease);
				let pending = broadcasts.pending.get(name).and_then(Weak::upgrade).unwrap_or_else(|| {
					let name: Arc<str> = name.into();
					let server = self.clone();
					let path = name.clone();
					let pending = Arc::new(Pending {
						inner: self.inner.clone(),
						name: name.clone(),
						resolve: async move { server.resolve(&path).await }.boxed().shared(),
					});
					broadcasts.pending.insert(name, Arc::downgrade(&pending));
					pending
				});
				(pending, lingering)
			};
			let resolved = pending.resolve.clone().await;
			let mut broadcasts = self.inner.broadcasts.lock().unwrap();
			pending.remove(&mut broadcasts);
			match resolved {
				Resolution::Found(hold) if hold.0.settled() => return Ok(hold.0.lease()),
				// The follower may observe a takeover before this waiter wakes. Do not hand
				// out the now-ended identity. Dropping the private hold here leaves the
				// replacement to a fresh shared resolution on the next loop.
				Resolution::Found(hold) => drop(hold),
				Resolution::Offline => return lingering.ok_or(Unserved::NotLive),
				Resolution::Minted => return Err(Unserved::Minted),
			}
		}
	}

	/// Resolve whatever serves `name` now. Each waiter keeps its own fallback for an offline path.
	async fn resolve(&self, name: &str) -> Resolution {
		let identities = match self.inner.origin.follow(name, None) {
			Ok(identities) => identities,
			Err(err) => {
				tracing::warn!(%err, %name, "failed to follow broadcast");
				return Resolution::Offline;
			}
		};
		// A request answers once the origin has synced with the relay, so a path with no route
		// fails now rather than waiting out a publisher that has gone.
		let deadline = kio::clock::now().saturating_add(RESOLVE_TIMEOUT);
		let mut broadcast = match kio::clock::timeout_at(deadline, self.inner.origin.request(name, None)).await {
			Ok(Ok(broadcast)) => broadcast,
			Ok(Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))) => return Resolution::Offline,
			Ok(Err(err)) => {
				tracing::warn!(%err, %name, "failed to resolve broadcast");
				return Resolution::Offline;
			}
			Err(_) => {
				tracing::warn!(%name, "timed out resolving broadcast");
				return Resolution::Offline;
			}
		};
		// A cold on-demand path resolves through a peer's claim, whose broadcast the job it starts
		// supersedes: a catalog subscription failing on it asks the path again, and follows another
		// identity that answers. Each identity is checked before anything is asked of it, and each
		// turn needs a new one, all within the one deadline. A catalog that still fails is left to
		// the broadcaster, which retries it; one that succeeds is handed straight to the watcher so
		// it reads without a second round trip.
		let catalog = loop {
			// Refused before subscribing to anything (see `Config::named`).
			if self.inner.config.named && !named(&broadcast) {
				return Resolution::Minted;
			}
			let format = crate::export::catalog_format(self.inner.config.export.catalog_format, &broadcast);
			let mut subscribing = moq_mux::catalog::Subscribing::<()>::new(&broadcast, format);
			let answer = kio::clock::timeout_at(deadline, kio::wait(|waiter| subscribing.poll_ok(waiter))).await;
			match answer {
				Ok(Ok(catalog)) => break Some(crate::export::InitialCatalog::Ready(Box::new(catalog))),
				Ok(Err(_)) => {}
				// Keep the pending subscription alive so publisher demand is not withdrawn at the deadline.
				Err(_) => break Some(crate::export::InitialCatalog::Subscribing(subscribing)),
			}
			match kio::clock::timeout_at(deadline, self.inner.origin.request(name, None)).await {
				Ok(Ok(next)) if next.info().identity != broadcast.info().identity => broadcast = next,
				_ => break None,
			}
		};
		// A stream that ended as it resolved has nothing to serve but a tail.
		if broadcast.is_closed() {
			return Resolution::Offline;
		}
		if let Some(driver) = self.take_driver() {
			tokio::spawn(driver.run());
		}
		let followed = Arc::new(Followed::new(self.inner.serve(broadcast.clone(), catalog)));

		let handoff = {
			let mut broadcasts = self.inner.broadcasts.lock().unwrap();
			if let Some(existing) = broadcasts.followed.get(name) {
				if existing.listing() {
					return existing.handoff();
				}
				// A player may still be on a replaced identity of another identity, which the
				// fresh resolution does not list.
				followed.adopt(existing);
			}
			broadcasts.followed.insert(name.to_string(), followed.clone());
			followed.handoff()
		};

		let linger = self.inner.config.export.window + IDLE_GRACE;
		let follow = Follow {
			inner: Arc::downgrade(&self.inner),
			name: name.to_string(),
			followed: Arc::downgrade(&followed),
			identities: Some(identities),
			served: Some(broadcast),
			idle: Box::pin(kio::clock::sleep_until(followed.idle_deadline(linger))),
			linger,
			failed: false,
		};
		followed.task.get_or_init(|| self.inner.spawner.spawn(follow));
		handoff
	}
}

impl Inner {
	/// A broadcaster serving the identity `broadcast`.
	///
	/// The broadcaster owns its tasks independently of the follower, so a replaced identity
	/// keeps serving after the follower that started it moves on.
	fn serve(
		&self,
		broadcast: moq_net::broadcast::Consumer,
		catalog: Option<crate::export::InitialCatalog>,
	) -> Broadcaster {
		// The path's follower hands out each identity, so the source never moves off this one.
		let source = moq_mux::Source::pinned(self.references.clone(), broadcast);
		let includes = crate::export::include::Sources {
			origin: self.references.clone(),
			named: self.config.named,
		};
		Broadcaster::start(
			source,
			self.config.export.clone(),
			Some(includes),
			catalog,
			&self.spawner,
			false,
		)
	}

	/// Stop following `name` if `followed` still follows it and is [idle](Followed::idle),
	/// rechecked under the pool lock that every lease is taken under.
	fn forget_idle(&self, name: &str, followed: &Arc<Followed>, linger: Duration) -> bool {
		let mut broadcasts = self.broadcasts.lock().unwrap();
		if !followed.idle(linger) {
			return false;
		}
		if broadcasts
			.followed
			.get(name)
			.is_some_and(|current| Arc::ptr_eq(current, followed))
		{
			broadcasts.followed.remove(name);
		}
		true
	}
}

/// Follows `name`'s identities into `followed` until the path goes a linger without a request or
/// lease, or loses its last lease having never been used, then forgets it, so the next
/// request follows the path afresh. While nothing serves the path, the last identity's ended tail
/// lingers the same way, and the follower keeps watching for the next. Holds both weakly, so it
/// never keeps the server's state alive; dropping `followed` aborts it. `served` is the identity
/// `followed` starts on, which the follower hands out first unless another took over since, or
/// folds away if it closed first.
struct Follow {
	inner: Weak<Inner>,
	name: String,
	followed: Weak<Followed>,
	/// The path's identities, until following them fails for good.
	identities: Option<moq_net::origin::Following>,
	served: Option<moq_net::broadcast::Consumer>,
	/// Fires at once until the path is first used, then is re-armed for the latest use
	/// only once the previous deadline fires.
	idle: Pin<Box<kio::clock::Sleep>>,
	linger: Duration,
	/// The last poll failed, and none has waited since.
	failed: bool,
}

impl Follow {
	/// The next identity event, pending while there is none or following stopped.
	fn poll_next(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Result<Option<moq_net::broadcast::Consumer>, moq_net::Error>> {
		let Some(identities) = &mut self.identities else {
			return Poll::Pending;
		};
		if let Poll::Ready(next) = identities.poll_available(waiter) {
			return Poll::Ready(next);
		}
		// The follower folds away an identity that started and ended before its first poll,
		// so the served identity closing before it is handed out means nothing serves the path.
		match &self.served {
			Some(served) => served.poll_closed(waiter).map(|()| Ok(None)),
			None => Poll::Pending,
		}
	}
}

impl kio::Task for Follow {
	type Output = ();

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let (Some(inner), Some(followed)) = (self.inner.upgrade(), self.followed.upgrade()) else {
				return Poll::Ready(());
			};
			if waiter.poll_future(self.idle.as_mut()).is_ready() && followed.poll_unleased(waiter).is_ready() {
				if inner.forget_idle(&self.name, &followed, self.linger) {
					return Poll::Ready(());
				}
				// A later use or a racing lease kept the path alive. Resetting a still-parked
				// timer would wake this task on a spurious poll, so only re-arm here.
				self.idle.as_mut().reset(followed.idle_deadline(self.linger));
				continue;
			}
			followed.forget_closed(waiter);

			let next = match self.poll_next(waiter) {
				Poll::Ready(next) => next,
				Poll::Pending => {
					self.failed = false;
					return Poll::Pending;
				}
			};
			match next {
				Ok(Some(broadcast)) => {
					self.failed = false;
					if self.served.take().is_some_and(|served| served.is_clone(&broadcast)) {
						continue;
					}
					if inner.config.named && !named(&broadcast) {
						// A minted identity took over: end the named one's playlists, which serve
						// their tail, and refuse the path until a named one returns.
						followed.current().0.replaced();
						followed.serve(Serving::Minted);
						continue;
					}
					followed.take_over();
				}
				Ok(None) => {
					self.failed = false;
					self.served = None;
					followed.serve(Serving::Nothing);
				}
				Err(err) => {
					self.served = None;
					followed.serve(Serving::Nothing);
					// A failure, such as a handler refusing the path, makes the next poll wait for the
					// route to change. One repeated without waiting, as once the origin closes, is
					// final.
					if std::mem::replace(&mut self.failed, true) {
						tracing::warn!(%err, name = %self.name, "stopped following broadcast");
						self.identities = None;
					} else {
						tracing::debug!(%err, name = %self.name, "broadcast unresolvable");
					}
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	/// Build an origin producer, spawning its driver on the ambient runtime.
	fn produce_origin() -> moq_net::origin::Producer {
		let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		if tokio::runtime::Handle::try_current().is_ok() {
			tokio::spawn(moq_net::clock::run(driver));
		} else {
			// A sync test: nothing polls the driver, and dropping it would tear
			// the origin down, so leak it and rely on the synchronous half.
			std::mem::forget(driver);
		}
		producer
	}

	use super::*;

	/// Let the origin's spawned attach/detach tasks run: a created broadcast
	/// becomes routable (and a finished one unroutable) asynchronously.
	async fn settle() {
		for _ in 0..10 {
			tokio::task::yield_now().await;
		}
	}

	/// Mirrors the middleware example in this module's docs, which `doctest = false`
	/// keeps out of the compiler's reach.
	#[tokio::test]
	async fn router_middleware_gates_requests() {
		use axum::body::Body;
		use axum::extract::Request;
		use axum::http::{StatusCode, header};
		use axum::middleware::{self, Next};
		use axum::response::Response;
		use tower::ServiceExt;

		async fn gate(req: Request, next: Next) -> Result<Response, StatusCode> {
			match req.headers().get(header::AUTHORIZATION) {
				Some(token) if token == "secret" => Ok(next.run(req).await),
				_ => Err(StatusCode::UNAUTHORIZED),
			}
		}

		// An origin with no broadcasts: a request that reaches the handlers 404s, so a 401
		// proves the middleware rejected it first.
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let app = server.router().layer(middleware::from_fn(gate));

		let denied = app
			.clone()
			.oneshot(Request::builder().uri("/live/master.m3u8").body(Body::empty()).unwrap())
			.await
			.unwrap();
		assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);

		let allowed = app
			.oneshot(
				Request::builder()
					.uri("/live/master.m3u8")
					.header(header::AUTHORIZATION, "secret")
					.body(Body::empty())
					.unwrap(),
			)
			.await
			.unwrap();
		assert_eq!(allowed.status(), StatusCode::NOT_FOUND);
		// Pin the 404 to our handler: an unmatched route would also 404, but without
		// the no-store that not_found() sets, so a broken URI can't fake this pass.
		assert_eq!(allowed.headers()[header::CACHE_CONTROL], "no-store");
	}

	#[tokio::test]
	async fn router_matches_multisegment_broadcast_when_nested() {
		use axum::body::Body;
		use axum::extract::Request;
		use axum::http::{StatusCode, header};
		use tower::ServiceExt;

		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let app = Router::new().nest("/hls", server.router());

		let response = app
			.oneshot(
				Request::builder()
					.uri("/hls/project/live/master.m3u8")
					.body(Body::empty())
					.unwrap(),
			)
			.await
			.unwrap();

		assert_eq!(response.status(), StatusCode::NOT_FOUND);
		// The handler adds no-store. Axum's unmatched-route 404 does not.
		assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
	}

	/// A synced origin with no route for the path answers at once, rather than waiting out
	/// RESOLVE_TIMEOUT for a publisher that is not there. Paused time would skip that wait,
	/// so any elapsed time means it happened.
	#[tokio::test(start_paused = true)]
	async fn unannounced_broadcast_answers_without_waiting() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());

		let start = kio::clock::now();
		assert!(server.broadcaster("live").await.is_none());
		assert_eq!(start.elapsed(), Duration::ZERO);
	}

	async fn closed_broadcaster() -> Broadcaster {
		let origin = produce_origin();
		let producer = origin
			.route("gone", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;
		let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "gone").await, Default::default());
		// Close the publisher so the resolved broadcast (and the broadcaster) reports closed.
		producer.broadcast().close();
		settle().await;
		broadcaster
	}

	#[tokio::test(start_paused = true)]
	async fn broadcaster_replaces_finished_cached_identity() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let stale = closed_broadcaster().await;

		server
			.inner
			.broadcasts
			.lock()
			.unwrap()
			.followed
			.insert("live".to_string(), Arc::new(Followed::new(stale.clone())));
		let _producer = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;

		let fresh = server.broadcaster("live").await.expect("broadcast announced");

		assert!(!stale.is_clone(&fresh));
		assert!(server.inner.broadcasts.lock().unwrap().followed.contains_key("live"));
	}

	/// Dropping the last server clone releases its broadcasters while their publisher stays
	/// live, every time a server is replaced, but a broadcaster a response still holds keeps
	/// serving.
	#[tokio::test(start_paused = true)]
	async fn dropping_the_server_releases_its_broadcasters() {
		let origin = produce_origin();
		let producer = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;

		for _ in 0..4 {
			let server = Server::new(origin.consume(), Default::default());
			let broadcaster = server.broadcaster("live").await.expect("broadcast announced");
			let released = broadcaster.downgrade();
			drop(broadcaster);
			drop(server);
			settle().await;
			assert_eq!(released.strong_count(), 0, "the dropped server kept its broadcaster");
		}

		let server = Server::new(origin.consume(), Default::default());
		let held = server.broadcaster("live").await.expect("broadcast announced");
		drop(server);
		settle().await;
		assert_eq!(held.clones(), 1, "only the response holds it now");
		assert!(!held.is_closed(), "a held broadcaster keeps serving");
		producer.broadcast().close();
	}

	/// Wait out the origin's update hold until `ready` holds.
	async fn eventually(mut ready: impl AsyncFnMut() -> bool) {
		for _ in 0..100 {
			if ready().await {
				return;
			}
			kio::clock::sleep(Duration::from_millis(100)).await;
		}
		panic!("never happened");
	}

	/// A replacement becomes the identity the entry points list, under its own id, while the old
	/// identity keeps serving its URLs until its broadcast closes. Once nothing serves the path,
	/// the last identity's tail lingers, except to a live request, until the path goes idle.
	#[tokio::test(start_paused = true)]
	async fn a_replaced_identity_serves_until_it_closes() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let old = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let old_token = crate::export::token(&old.identity());
		settle().await;
		let first = server.broadcaster("live").await.expect("broadcast announced");
		assert_eq!(first.token(), &old_token);

		let new = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let new_token = crate::export::token(&new.identity());
		eventually(async || {
			let current = server.broadcaster("live").await.expect("broadcast announced");
			*current.token() == new_token
		})
		.await;
		let kept = server.identity("live", &old_token, false).await.unwrap();
		assert!(
			kept.is_some_and(|kept| kept.broadcaster.is_clone(&first)),
			"the old identity serves"
		);

		drop(old);
		eventually(async || server.identity("live", &old_token, false).await.unwrap().is_none()).await;
		assert!(server.identity("live", &new_token, false).await.unwrap().is_some());

		drop(new);
		eventually(async || server.current("live", true).await.is_err()).await;
		assert_eq!(server.current("live", true).await.err(), Some(Unserved::NotLive));
		let tail = server.broadcaster("live").await.expect("the tail lingers");
		assert!(tail.is_closed());
		assert!(server.identity("live", &new_token, false).await.unwrap().is_some());
		assert!(server.identity("live", &new_token, true).await.unwrap().is_none());
		drop((tail, first));

		// A refused live request is no use of the tail, so it still goes.
		for _ in 0..3 {
			kio::clock::sleep(linger() / 2).await;
			assert_eq!(server.current("live", true).await.err(), Some(Unserved::NotLive));
		}
		settle().await;
		assert!(
			server.inner.broadcasts.lock().unwrap().followed.is_empty(),
			"the idle tail stayed"
		);
	}

	/// Record the name of each track asked of `route`, answering each.
	fn asked_of(route: &moq_net::origin::Route) -> Arc<Mutex<Vec<String>>> {
		let asked = Arc::new(Mutex::new(Vec::new()));
		let mut requests = route.broadcast().requests();
		let asking = asked.clone();
		tokio::spawn(async move {
			let mut answered = Vec::new();
			while let Ok(track) = requests.requested_track().await {
				asking.lock().unwrap().push(track.name().to_string());
				answered.push(track.accept(None));
			}
		});
		asked
	}

	/// Wait until the follower cuts `broadcaster` at a takeover, then a little longer, so anything
	/// the takeover would ask of the origin has been asked.
	async fn replaced(broadcaster: &Broadcaster) {
		let mut renditions = broadcaster.renditions();
		kio::clock::timeout(Duration::from_secs(5), async {
			while renditions.next().await.expect("cut cleanly").is_some() {}
		})
		.await
		.expect("the replaced identity ends");
		kio::clock::sleep(Duration::from_secs(1)).await;
		settle().await;
	}

	/// A named identity displaced by a minted one before any request asked for it is never read:
	/// the path refuses every request, and its URLs are refused as unlisted.
	#[tokio::test(start_paused = true)]
	async fn a_pending_identity_a_minted_one_displaces_is_never_read() {
		let origin = produce_origin();
		let config = Config {
			named: true,
			..Default::default()
		};
		let server = Server::new(origin.consume(), config);
		let _first = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;
		let first = server.broadcaster("live").await.expect("broadcast announced");

		let pending = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let asked = asked_of(&pending);
		replaced(&first).await;
		let _minted = origin
			.route(
				"live",
				moq_net::origin::RouteOptions::default().with_identity(moq_net::fuzz::minted_identity(), 0),
			)
			.expect("publish allowed");
		eventually(async || server.current("live", false).await.err() == Some(Unserved::Minted)).await;
		let token = crate::export::token(&pending.identity());
		assert_eq!(
			server.identity("live", &token, false).await.err(),
			Some(Unserved::Minted)
		);
		settle().await;
		assert!(
			asked.lock().unwrap().is_empty(),
			"asked for {:?}",
			asked.lock().unwrap()
		);
	}

	/// A takeover nobody requests reads nothing through the origin, not even its catalog, while
	/// the replaced identity's playlists still end at the takeover; the first request after it
	/// starts reading the replacement.
	#[tokio::test(start_paused = true)]
	async fn an_unrequested_takeover_reads_nothing() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let _old = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;
		let first = server.broadcaster("live").await.expect("broadcast announced");

		let new = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let asked = asked_of(&new);
		replaced(&first).await;
		assert!(
			asked.lock().unwrap().is_empty(),
			"an unrequested takeover asked for {:?}",
			asked.lock().unwrap()
		);

		let current = server.broadcaster("live").await.expect("broadcast announced");
		assert_eq!(current.token(), &crate::export::token(&new.identity()));
		eventually(async || {
			asked
				.lock()
				.unwrap()
				.iter()
				.any(|name| name == hang::Catalog::DEFAULT_NAME)
		})
		.await;
	}

	/// A worker claims `live` over a session carrying named identities into a proxying viewer
	/// origin. Each request starts a job routed with `job`, which records the name of each
	/// track requested and answers its catalog.
	struct Cold {
		viewer: moq_net::origin::Producer,
		jobs: Arc<Mutex<Vec<moq_net::origin::Route>>>,
		asked: Arc<Mutex<Vec<String>>>,
		_sessions: (moq_net::Session, moq_net::Session),
	}

	impl Cold {
		async fn new(job: fn() -> moq_net::origin::RouteOptions) -> Self {
			use moq_net::transport::memory;

			let worker = produce_origin();
			let claim = worker.claim("live", Default::default()).unwrap();
			let jobs = Arc::new(Mutex::new(Vec::new()));
			let asked = Arc::new(Mutex::new(Vec::new()));
			let (served, asking) = (jobs.clone(), asked.clone());
			tokio::spawn(async move {
				while let Some(request) = claim.requested().await {
					let route = request.route(job()).unwrap();
					let mut requests = route.broadcast().requests();
					let asking = asking.clone();
					tokio::spawn(async move {
						let mut answered = Vec::new();
						while let Ok(track) = requests.requested_track().await {
							asking.lock().unwrap().push(track.name().to_string());
							if track.name() == hang::Catalog::DEFAULT_NAME {
								answered.push(track.accept(None));
							}
						}
					});
					route.announce().unwrap();
					served.lock().unwrap().push(route);
				}
			});
			let mut config = moq_net::origin::Config::default();
			config.proxy = true;
			let (viewer, driver) = moq_net::origin::Producer::new(config);
			tokio::spawn(moq_net::clock::run(driver));

			let versions = moq_net::Versions::default()
				.supporting(moq_net::Version::has_identity)
				.expect("a version carrying named identities");
			let (client, server) = memory::pair(Default::default());
			let publisher = moq_net::Client::new()
				.with_versions(versions.clone())
				.with_publisher(worker.consume());
			let subscriber = moq_net::Server::new()
				.with_versions(versions)
				.with_subscriber(viewer.clone());
			// Each driver runs as soon as its handshake resolves: the accept waits on the client's SETUP.
			let sessions = tokio::join!(
				async {
					let (session, driver) = publisher.connect(moq_net::clock::Instant::now(), client).await.unwrap();
					tokio::spawn(moq_net::clock::run(driver));
					session
				},
				async {
					let (session, driver) = subscriber.accept(moq_net::clock::Instant::now(), server).await.unwrap();
					tokio::spawn(moq_net::clock::run(driver));
					session
				}
			);
			Self {
				viewer,
				jobs,
				asked,
				_sessions: sessions,
			}
		}
	}

	/// The first request for a cold path serves the job that supersedes the peer's claim.
	#[tokio::test(start_paused = true)]
	async fn a_cold_claims_first_request_serves_its_job() {
		let cold = Cold::new(moq_net::origin::RouteOptions::hidden).await;
		let server = Server::new(cold.viewer.consume(), Default::default());
		let broadcaster = kio::clock::timeout(Duration::from_secs(5), server.broadcaster("live"))
			.await
			.expect("the path resolves")
			.expect("the job serves");
		let job = cold.jobs.lock().unwrap()[0].identity();
		assert_eq!(broadcaster.token(), &crate::export::token(&job), "the job is served");
		assert_eq!(cold.jobs.lock().unwrap().len(), 1, "one job serves the path");
	}

	/// A named server refuses a cold claim's job published under a session-minted identity before
	/// asking it for anything, though the claim it resolved through is named.
	#[tokio::test(start_paused = true)]
	async fn a_named_server_refuses_a_cold_claims_minted_job_unasked() {
		let cold =
			Cold::new(|| moq_net::origin::RouteOptions::hidden().with_identity(moq_net::fuzz::minted_identity(), 0))
				.await;
		let config = Config {
			named: true,
			..Default::default()
		};
		let server = Server::new(cold.viewer.consume(), config);
		let refused = kio::clock::timeout(Duration::from_secs(5), server.current("live", false))
			.await
			.expect("the path resolves");
		assert_eq!(refused.err(), Some(Unserved::Minted));
		assert_eq!(cold.jobs.lock().unwrap().len(), 1, "the claim started its job");
		settle().await;
		assert!(
			cold.asked.lock().unwrap().is_empty(),
			"the minted job was asked for a track"
		);
	}

	/// How long a path stays followed without a request, and a little more.
	fn linger() -> Duration {
		crate::export::Config::default().window + IDLE_GRACE + Duration::from_secs(1)
	}

	/// A live broadcast nobody requests stops being followed after a linger, releasing its
	/// broadcaster, while one requested inside every linger stays.
	#[tokio::test(start_paused = true)]
	async fn an_unrequested_live_broadcast_is_released() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let _watched = origin
			.route("watched", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let _once = origin
			.route("once", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;

		let released = server.broadcaster("once").await.expect("announced").downgrade();
		let watched = server.broadcaster("watched").await.expect("announced").downgrade();
		for _ in 0..4 {
			kio::clock::sleep(linger() / 2).await;
			server.broadcaster("watched").await.expect("announced");
		}
		settle().await;
		assert_eq!(released.strong_count(), 0, "the unrequested broadcast was kept");
		assert_ne!(watched.strong_count(), 0, "the requested broadcast was released");
		let followed: Vec<_> = server
			.inner
			.broadcasts
			.lock()
			.unwrap()
			.followed
			.keys()
			.cloned()
			.collect();
		assert_eq!(followed, ["watched"]);
	}

	/// A server for a fleet refuses a minted identity before following anything, and a minted
	/// takeover ends the named identity's playlists and forgets the path.
	#[tokio::test(start_paused = true)]
	async fn a_named_server_refuses_minted_identities() {
		let origin = produce_origin();
		let config = Config {
			named: true,
			..Default::default()
		};
		let server = Server::new(origin.consume(), config);
		let minted = || moq_net::origin::RouteOptions::default().with_identity(moq_net::fuzz::minted_identity(), 0);

		let first = origin.route("live", minted()).expect("publish allowed");
		settle().await;
		assert_eq!(server.current("live", false).await.err(), Some(Unserved::Minted));
		assert!(server.inner.broadcasts.lock().unwrap().followed.is_empty());
		drop(first);

		let named = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let token = crate::export::token(&named.identity());
		eventually(async || server.broadcaster("live").await.is_some()).await;
		let _takeover = origin.route("live", minted()).expect("publish allowed");
		eventually(async || server.current("live", false).await.err() == Some(Unserved::Minted)).await;
		// The named identity's URLs keep serving its ended playlists, though not as live.
		assert!(server.identity("live", &token, false).await.unwrap().is_some());
		assert!(server.identity("live", &token, true).await.unwrap().is_none());
		// Any other identity's URL is refused as a cold path refuses it.
		assert_eq!(
			server.identity("live", "unknown", false).await.err(),
			Some(Unserved::Minted)
		);
	}

	/// A route withdrawn while its broadcast stays open no longer serves a live request, and the
	/// follower keeps watching, so the publisher taking the path next is listed.
	#[tokio::test(start_paused = true)]
	async fn a_withdrawn_route_hands_over_to_its_successor() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let first = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;
		let token = server.broadcaster("live").await.expect("announced").token().clone();

		first.withdraw();
		eventually(async || server.current("live", true).await.err() == Some(Unserved::NotLive)).await;
		assert_eq!(server.current("live", false).await.unwrap().broadcaster.token(), &token);

		let next = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		let next_token = crate::export::token(&next.identity());
		eventually(async || {
			server
				.current("live", true)
				.await
				.is_ok_and(|current| *current.broadcaster.token() == next_token)
		})
		.await;
		drop(first);
	}

	/// An identity that goes before the follower first runs is folded away by it, so the served
	/// identity closing is what tells the server that nothing serves the path, which it forgets
	/// once idle and no handle it gave out holds the path.
	#[tokio::test(start_paused = true)]
	async fn an_identity_gone_before_the_follower_runs_is_forgotten() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let publication = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;

		// Nothing yields between spawning the follower and returning, so it has not run yet.
		let broadcaster = server.broadcaster("live").await.expect("broadcast announced");
		// A request still under way holds the path the same way.
		let request = server
			.identity("live", &broadcaster.token().clone(), false)
			.await
			.unwrap()
			.expect("serving");
		drop(publication);
		kio::clock::sleep(linger() * 2).await;
		settle().await;
		assert!(broadcaster.is_closed());
		assert!(
			!server.inner.broadcasts.lock().unwrap().followed.is_empty(),
			"a held handle's path was forgotten"
		);

		drop(broadcaster);
		kio::clock::sleep(linger()).await;
		settle().await;
		assert!(
			!server.inner.broadcasts.lock().unwrap().followed.is_empty(),
			"a request under way lost its path"
		);

		drop(request);
		kio::clock::sleep(linger()).await;
		settle().await;
		assert!(server.inner.broadcasts.lock().unwrap().followed.is_empty());
	}

	/// A request that finds the listed identity closed before the follower does resolves the path
	/// afresh, yet a replaced identity still open keeps its URLs: its identity names them, so the
	/// fresh resolution of that same stream serves them on.
	#[tokio::test(start_paused = true)]
	async fn a_closed_current_identity_keeps_the_open_ones() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let _old = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;
		let open = Broadcaster::spawned(crate::resolved(&origin, "live").await, Default::default());

		// The follower has not yet seen the takeover identity close.
		let followed = Followed::new(closed_broadcaster().await);
		followed
			.identities
			.lock()
			.unwrap()
			.by_id
			.insert(open.token().clone(), open.clone());
		server
			.inner
			.broadcasts
			.lock()
			.unwrap()
			.followed
			.insert("live".to_string(), Arc::new(followed));

		let current = server.broadcaster("live").await.expect("broadcast announced");
		assert!(!current.is_closed());
		let kept = server.identity("live", open.token(), false).await.unwrap();
		assert!(
			kept.is_some_and(|kept| kept.broadcaster.token() == open.token() && !kept.broadcaster.is_closed()),
			"the open identity lost its URLs"
		);
	}
}
