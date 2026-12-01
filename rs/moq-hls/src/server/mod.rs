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
//! before the replacement, even if its publisher keeps sending, so a player already on it plays
//! those out and then reloads the master to reach the replacement. A recording cursor on it
//! ends there too.
//!
//! A broadcast that ends with nothing taking it over keeps serving its last identity's URLs, its
//! playlists ended, so a player trailing the live edge plays out the tail. The server follows a
//! broadcast only while it is requested: once no request names it for the playlist window plus a
//! grace period, its subscriptions end, live or not, and the next request follows it afresh.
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
mod routes;

pub use routes::{READY_TIMEOUT, Request};

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::{Arc, Mutex, Weak};
use std::task::Poll;
use std::time::Duration;

use axum::Router;
use kio::clock::Instant;

use crate::export::{self, Broadcaster};

/// How long to wait for the route serving a requested broadcast to answer: a covering
/// dynamic route may never do so.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);

/// How long past the playlist window a broadcast with no request stays followed. Every player
/// polls well inside the window, so one idle past this has no player left to serve: a live
/// broadcast stops costing its subscriptions, and an ended one's tail goes.
const IDLE_GRACE: Duration = Duration::from_secs(30);

/// How a [`Server`] serves.
#[derive(Clone, Debug, Default)]
#[non_exhaustive]
pub struct Config {
	/// The export each broadcaster runs.
	pub export: export::Config,
	/// Serve only an identity its publisher named, refusing a minted one with `409 Conflict`
	/// before subscribing to anything. A session mints an identity for one announcement on one
	/// hop, so each server behind one name would list different URLs for it.
	pub named: bool,
}

impl From<export::Config> for Config {
	fn from(export: export::Config) -> Self {
		Self { export, named: false }
	}
}

/// HLS export HTTP server. Cheap to clone (shared inner).
#[derive(Clone)]
pub struct Server {
	inner: Arc<Inner>,
}

struct Inner {
	origin: moq_net::origin::Consumer,
	/// Watches the whole scope while the server lives, so a lazily discovering client
	/// session asks its peer once rather than once per requested path, which an HTTP
	/// client could otherwise name without bound.
	_watch: moq_net::announce::Consumer,
	config: Config,
	/// Each requested broadcast, followed until it goes a linger without a request.
	broadcasts: Mutex<HashMap<String, Arc<Followed>>>,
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
	/// Follows the path. Aborted with the last handle, so a dropped server stops following.
	task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

struct Identities {
	/// The identity the master playlist and manifest list: the latest to take over, which keeps
	/// serving its ended tail once its broadcast closes with nothing taking over.
	current: Broadcaster,
	/// Every identity a listed URL still names, the current one included. A replaced identity
	/// stays until its broadcast closes, so a player already on it plays out what it listed.
	by_id: HashMap<Arc<str>, Broadcaster>,
	/// When a request last named the path.
	used: Instant,
}

impl Followed {
	fn new(current: Broadcaster) -> Self {
		let by_id = HashMap::from([(current.token().clone(), current.clone())]);
		Self {
			identities: Mutex::new(Identities {
				current,
				by_id,
				used: kio::clock::now(),
			}),
			task: Mutex::new(None),
		}
	}

	fn current(&self) -> Broadcaster {
		self.identities.lock().unwrap().current.clone()
	}

	fn identity(&self, id: &str) -> Option<Broadcaster> {
		self.identities.lock().unwrap().by_id.get(id).cloned()
	}

	/// Note a request naming the path, which keeps it followed for another linger.
	fn touch(&self) {
		self.identities.lock().unwrap().used = kio::clock::now();
	}

	fn used(&self) -> Instant {
		self.identities.lock().unwrap().used
	}

	/// List `broadcaster` from now on. An identity returning after a gap keeps its identity, and
	/// so its id, which then names the new broadcaster.
	///
	/// One still open is being replaced: its playlists and recordings end at what it listed so
	/// far, even while its publisher keeps sending. It is cut before the replacement is listed,
	/// so no reader that sees the replacement finds the old playlists still growing. The
	/// replacement never waits on that drain.
	/// If that identity takes the path back, it is served afresh under the same id: it reads the
	/// same records, so its segment URLs name the same bytes, and playlists are never cached, so
	/// only a player that reloads its ended playlist sees it go on.
	fn start(&self, broadcaster: Broadcaster) {
		let mut identities = self.identities.lock().unwrap();
		if !identities.current.is_clone(&broadcaster) && !identities.current.is_closed() {
			identities.current.replaced();
		}
		identities
			.by_id
			.insert(broadcaster.token().clone(), broadcaster.clone());
		identities.current = broadcaster;
	}

	/// Keep serving every identity of `replaced` still open, unless this one lists its id.
	fn adopt(&self, replaced: &Followed) {
		let replaced = replaced.identities.lock().unwrap();
		let mut identities = self.identities.lock().unwrap();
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

impl Drop for Followed {
	fn drop(&mut self) {
		if let Some(task) = self.task.lock().unwrap().take() {
			task.abort();
		}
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
	pub fn new(origin: moq_net::origin::Consumer, config: Config) -> Self {
		Self {
			inner: Arc::new(Inner {
				_watch: origin.clone().with_hidden(true).announced(),
				origin,
				config,
				broadcasts: Mutex::new(HashMap::new()),
			}),
		}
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
	/// publisher keeps sending. Ask again for the replacement, which starts at once.
	///
	/// Spawns the path's follower and each identity's driver on the tokio runtime, since the
	/// server is an axum edge. The follower ends once the path goes a linger without a request
	/// or the server drops; a driver lasts while its [`Broadcaster`] or renditions are held.
	pub async fn broadcaster(&self, name: &str) -> Option<Broadcaster> {
		self.current(name, false).await.ok()
	}

	/// The identity serving `name` now, or with `live` unset, the last one while its tail lingers.
	pub(crate) async fn current(&self, name: &str, live: bool) -> Result<Broadcaster, Unserved> {
		let current = self.followed(name).await?.current();
		match live && current.is_closed() {
			true => Err(Unserved::NotLive),
			false => Ok(current),
		}
	}

	/// The [`Broadcaster`] for the publisher identity `id` of `name`, until its broadcast
	/// closes, or with `live` unset, while its ended tail lingers.
	pub(crate) async fn identity(&self, name: &str, id: &str, live: bool) -> Result<Option<Broadcaster>, Unserved> {
		let identity = self.followed(name).await?.identity(id);
		Ok(identity.filter(|identity| !live || !identity.is_closed()))
	}

	/// Follow `name` from the identity serving it now, unless it is followed already, noting the
	/// request so the path stays followed.
	async fn followed(&self, name: &str) -> Result<Arc<Followed>, Unserved> {
		// Once the listed identity closes, its follower may be about to move on, so resolve
		// whatever serves the path now, falling back to the ended tail.
		let lingering = match self.inner.broadcasts.lock().unwrap().get(name) {
			Some(followed) => {
				followed.touch();
				if !followed.current().is_closed() {
					return Ok(followed.clone());
				}
				Some(followed.clone())
			}
			None => None,
		};
		let unserved = |unserved| lingering.clone().ok_or(unserved);

		let identities = match self.inner.origin.follow(name, None) {
			Ok(identities) => identities,
			Err(err) => {
				tracing::warn!(%err, %name, "failed to follow broadcast");
				return unserved(Unserved::NotLive);
			}
		};
		// A request answers once the origin has synced with the relay, so a path with no route
		// fails now rather than waiting out a publisher that has gone. The source resolves a
		// rendition's sibling `broadcast` reference through the same origin.
		let broadcast = match kio::clock::timeout(RESOLVE_TIMEOUT, self.inner.origin.request(name, None)).await {
			Ok(Ok(broadcast)) => broadcast,
			Ok(Err(moq_net::Error::Unroutable)) => return unserved(Unserved::NotLive),
			Ok(Err(err)) => {
				tracing::warn!(%err, %name, "failed to resolve broadcast");
				return unserved(Unserved::NotLive);
			}
			Err(_) => {
				tracing::warn!(%name, "timed out resolving broadcast");
				return unserved(Unserved::NotLive);
			}
		};
		// A stream that ended as it resolved has nothing to serve but a tail.
		if broadcast.is_closed() {
			return unserved(Unserved::NotLive);
		}
		// Refused before subscribing to anything (see `Config::named`).
		if self.inner.config.named && !named(&broadcast) {
			return Err(Unserved::Minted);
		}
		let followed = Arc::new(Followed::new(self.inner.serve(broadcast.clone())));

		{
			let mut broadcasts = self.inner.broadcasts.lock().unwrap();
			if let Some(existing) = broadcasts.get(name) {
				if !existing.current().is_closed() {
					return Ok(existing.clone());
				}
				// A player may still be on a replaced identity of another identity, which the
				// fresh resolution does not list.
				followed.adopt(existing);
			}
			broadcasts.insert(name.to_string(), followed.clone());
		}

		let linger = self.inner.config.export.window + IDLE_GRACE;
		let mut follow = Follow {
			inner: Arc::downgrade(&self.inner),
			name: name.to_string(),
			followed: Arc::downgrade(&followed),
			identities: Some(identities),
			served: Some(broadcast),
			idle: Box::pin(kio::clock::sleep(linger)),
			linger,
		};
		let task = tokio::spawn(kio::wait(move |waiter| follow.poll(waiter)));
		*followed.task.lock().unwrap() = Some(task);
		Ok(followed)
	}
}

impl Inner {
	/// A broadcaster serving the identity `broadcast`.
	///
	/// Its driver runs on its own task rather than the path's follower: a replaced identity
	/// keeps serving after the follower that started it moves on, and the driver ends with the
	/// broadcaster.
	fn serve(&self, broadcast: moq_net::broadcast::Consumer) -> Broadcaster {
		let source = moq_mux::Source::new(self.origin.consume(), broadcast);
		let (broadcaster, driver) = Broadcaster::start(source, self.config.export.clone(), Some(self.origin.clone()));
		tokio::spawn(driver.run());
		broadcaster
	}

	/// Stop following `name` if `followed` still follows it.
	fn forget(&self, name: &str, followed: &Arc<Followed>) {
		let mut broadcasts = self.broadcasts.lock().unwrap();
		if broadcasts
			.get(name)
			.is_some_and(|current| Arc::ptr_eq(current, followed))
		{
			broadcasts.remove(name);
		}
	}
}

/// Follows `name`'s identities into `followed` until the path goes a linger without a request,
/// then forgets it, so the next request follows the path afresh. Once nothing serves the path,
/// the last identity's ended tail lingers the same way. Holds both weakly, so it never keeps the
/// server's state alive; dropping `followed` aborts it. `served` is the identity `followed`
/// starts on, which the follower hands out first unless another took over since, or folds away if
/// it closed first.
struct Follow {
	inner: Weak<Inner>,
	name: String,
	followed: Weak<Followed>,
	/// The path's identities, until nothing serves it.
	identities: Option<moq_net::origin::Following>,
	served: Option<moq_net::broadcast::Consumer>,
	/// Fires a linger after the last request, re-armed as requests arrive.
	idle: Pin<Box<kio::clock::Sleep>>,
	linger: Duration,
}

impl Follow {
	/// The next identity event, or `None` while nothing serves the path.
	fn poll_next(
		&mut self,
		waiter: &kio::Waiter,
	) -> Poll<Option<Result<Option<moq_net::broadcast::Consumer>, moq_net::Error>>> {
		let Some(identities) = &mut self.identities else {
			return Poll::Ready(None);
		};
		if let Poll::Ready(next) = identities.poll_available(waiter) {
			return Poll::Ready(Some(next));
		}
		// The follower folds away an identity that started and ended before its first poll,
		// so the served identity closing before it is handed out means nothing serves the path.
		match &self.served {
			Some(served) => served.poll_closed(waiter).map(|()| Some(Ok(None))),
			None => Poll::Pending,
		}
	}

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<()> {
		loop {
			let (Some(inner), Some(followed)) = (self.inner.upgrade(), self.followed.upgrade()) else {
				return Poll::Ready(());
			};
			// A request re-arms the timer lazily: the old deadline wakes this, which re-arms it
			// for the request's linger.
			let idle = followed.used().saturating_add(self.linger);
			if self.idle.deadline() != idle {
				self.idle.as_mut().reset(idle);
			}
			if waiter.poll_future(self.idle.as_mut()).is_ready() {
				inner.forget(&self.name, &followed);
				return Poll::Ready(());
			}
			followed.forget_closed(waiter);

			let next = match self.poll_next(waiter) {
				Poll::Ready(Some(next)) => next,
				// Nothing serves the path: the ended tail lingers until the timer.
				Poll::Ready(None) | Poll::Pending => return Poll::Pending,
			};
			match next {
				Ok(Some(broadcast)) => {
					if self.served.take().is_some_and(|served| served.is_clone(&broadcast)) {
						continue;
					}
					if inner.config.named && !named(&broadcast) {
						// A minted identity took over: end the named one's playlists and forget the
						// path, so the next request refuses the minted one.
						followed.current().replaced();
						inner.forget(&self.name, &followed);
						return Poll::Ready(());
					}
					followed.start(inner.serve(broadcast));
				}
				Ok(None) => {
					self.identities = None;
					self.served = None;
				}
				Err(err) => {
					tracing::warn!(%err, name = %self.name, "stopped following broadcast");
					self.identities = None;
					self.served = None;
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

	#[tokio::test]
	async fn broadcaster_replaces_finished_cached_identity() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let stale = closed_broadcaster().await;

		server
			.inner
			.broadcasts
			.lock()
			.unwrap()
			.insert("live".to_string(), Arc::new(Followed::new(stale.clone())));
		let _producer = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;

		let fresh = server.broadcaster("live").await.expect("broadcast announced");

		assert!(!stale.is_clone(&fresh));
		assert!(server.inner.broadcasts.lock().unwrap().contains_key("live"));
	}

	/// Dropping the last server clone releases its broadcasters while their publisher stays
	/// live, every time a server is replaced, but a broadcaster a response still holds keeps
	/// serving.
	#[tokio::test]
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
			kept.is_some_and(|kept| kept.is_clone(&first)),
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
		drop(tail);

		kio::clock::sleep(linger()).await;
		settle().await;
		assert!(
			server.inner.broadcasts.lock().unwrap().is_empty(),
			"the idle tail stayed"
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
		let followed: Vec<_> = server.inner.broadcasts.lock().unwrap().keys().cloned().collect();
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
		assert!(server.inner.broadcasts.lock().unwrap().is_empty());
		drop(first);

		let _named = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		eventually(async || server.current("live", false).await.is_ok()).await;
		let _takeover = origin.route("live", minted()).expect("publish allowed");
		eventually(async || server.current("live", false).await.err() == Some(Unserved::Minted)).await;
	}

	/// An identity that goes before the follower first runs is folded away by it, so the served
	/// identity closing is what tells the server that nothing serves the path, which it forgets
	/// once idle.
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
		drop(publication);
		kio::clock::sleep(linger()).await;
		settle().await;
		assert!(server.inner.broadcasts.lock().unwrap().is_empty());
		assert!(broadcaster.is_closed());
	}

	/// A request that finds the listed identity closed before the follower does resolves the path
	/// afresh, yet a replaced identity still open keeps its URLs: its identity names them, so the
	/// fresh resolution of that same stream serves them on.
	#[tokio::test]
	async fn a_closed_current_identity_keeps_the_open_ones() {
		let origin = produce_origin();
		let server = Server::new(origin.consume(), Default::default());
		let _old = origin
			.route("live", moq_net::origin::RouteOptions::default())
			.expect("publish allowed");
		settle().await;
		let open = Broadcaster::spawned(crate::resolved(&origin, "live").await, Default::default());

		// The follower has not yet seen the takeover identity close.
		let followed = Followed::new(open.clone());
		followed.start(closed_broadcaster().await);
		server
			.inner
			.broadcasts
			.lock()
			.unwrap()
			.insert("live".to_string(), Arc::new(followed));

		let current = server.broadcaster("live").await.expect("broadcast announced");
		assert!(!current.is_closed());
		let kept = server.identity("live", open.token(), false).await.unwrap();
		assert!(
			kept.is_some_and(|kept| kept.token() == open.token() && !kept.is_closed()),
			"the open identity lost its URLs"
		);
	}
}
