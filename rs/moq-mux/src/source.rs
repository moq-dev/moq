//! Export input: an origin plus the catalog broadcast that drives the export.
//!
//! A hang catalog rendition may reference a track published in *another*
//! broadcast via its `broadcast` field (a path relative to the catalog's
//! broadcast, e.g. `./source`). Resolving that reference needs the catalog
//! broadcast's own path and an [`moq_net::origin::Consumer`] to fetch the
//! referenced broadcast from. [`Source`] bundles the two, and resolves every
//! referenced broadcast through the same origin so
//! [`request`](moq_net::origin::Consumer::request) deduplicates
//! shared subscriptions.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::task::{Poll, ready};

use crate::follow::Reference;

/// The broadcast held for each path, shared by a source's clones and its requests.
type Pins = Arc<Mutex<Table>>;

/// Each path's pin, and who waits on one moving.
#[derive(Default)]
struct Table {
	pins: HashMap<moq_net::Path, Pin>,
	/// Waiters woken when a pin moves off the broadcast they wait on.
	moved: kio::WaiterList,
}

impl Table {
	fn new(pins: HashMap<moq_net::Path, Pin>) -> Self {
		Self {
			pins,
			moved: kio::WaiterList::new(),
		}
	}
}

impl std::ops::Deref for Table {
	type Target = HashMap<moq_net::Path, Pin>;

	fn deref(&self) -> &Self::Target {
		&self.pins
	}
}

impl std::ops::DerefMut for Table {
	fn deref_mut(&mut self) -> &mut Self::Target {
		&mut self.pins
	}
}

/// The broadcast held for a path.
enum Pin {
	/// Nothing has read from it yet, so a track failing on it, or it closing, may move it onto
	/// another identity serving the path (see [`Binding::open`]).
	Provisional(moq_net::broadcast::Consumer),
	/// Held for good: a track answered on it, a provisional pin moved onto it, or its holder
	/// follows the path's identities itself.
	Settled(moq_net::broadcast::Consumer),
}

impl Pin {
	fn broadcast(&self) -> &moq_net::broadcast::Consumer {
		match self {
			Self::Provisional(broadcast) | Self::Settled(broadcast) => broadcast,
		}
	}

	/// Hold the broadcast for good.
	fn settle(&mut self) {
		if let Self::Provisional(broadcast) = self {
			*self = Self::Settled(broadcast.clone());
		}
	}
}

#[derive(Default)]
struct Priorities {
	value: i8,
	controls: HashMap<usize, std::sync::Weak<moq_net::track::Control>>,
}

/// A program's control registration, removed with the subscription that owns it.
pub(crate) struct Priority {
	control: Arc<moq_net::track::Control>,
	shared: Arc<Mutex<Priorities>>,
}

impl Drop for Priority {
	fn drop(&mut self) {
		self.shared
			.lock()
			.expect("priorities poisoned")
			.controls
			.remove(&(Arc::as_ptr(&self.control) as usize));
	}
}

/// The subscription side of an export: an origin and the catalog broadcast that drives it.
///
/// Every rendition (including ones whose catalog `broadcast` field references a sibling
/// broadcast) resolves against `origin`, so a source can always follow a cross-broadcast
/// reference. Build one with [`Source::new`].
///
/// A source serves its own path from the broadcast it was built from, and keeps the first
/// broadcast it resolves for each sibling, waiting for the sibling's first announcement if
/// nothing serves it yet. Every later request for a path is served from that handle
/// ([`broadcast`](Self::broadcast), [`catalog`](Self::catalog), [`resolve`](Self::resolve),
/// [`bind`](Self::bind), [`subscribe_track`](Self::subscribe_track), and an export's track
/// requests). A route replaced after that is never resolved, one identity or not, so two publishers
/// never splice into one export; a request on a held broadcast that has ended fails instead of
/// waiting for the next one. Clones share the held broadcasts.
///
/// One exception: a broadcast resolved by request, rather than handed out by a follower, is held
/// provisionally until a track answers on it. Until then, a track failing on it, or it closing,
/// asks the origin for its path again and moves onto another identity that took the path over, as
/// an on-demand job does from the claim a reader first resolved through a session (see
/// [`Binding::open`]). Nothing was read from the broadcast it leaves, so nothing splices. A
/// holder that follows its own path's identities builds its source with [`pinned`](Self::pinned),
/// which never moves that path.
///
/// A reader that follows a sibling's announcements instead, restarting on each new identity,
/// uses [`follow`](Self::follow), which holds nothing.
#[derive(Clone)]
pub struct Source {
	origin: moq_net::origin::Consumer,
	path: moq_net::Path,
	pins: Pins,
	priority: Arc<Mutex<Priorities>>,
	/// What each rendition an export reads through this source has received. See
	/// [`stats`](Self::stats).
	received: Arc<crate::stats::Registry<crate::stats::Received>>,
	/// Whether the export reading through this source counts each frame's payload toward the
	/// origin's stats as it emits the frame, rather than as it reads it. See [`Self::bill`].
	billed: bool,
}

impl Source {
	/// A source driven by the catalog of `broadcast`, resolving its references through `origin`.
	///
	/// `broadcast` is the catalog broadcast as resolved through `origin`: a rendition's relative
	/// `broadcast` reference resolves against its [path](moq_net::broadcast::Info::path), and the
	/// referenced broadcast is fetched via
	/// [`origin.request`](moq_net::origin::Consumer::request), so it must be
	/// reachable through `origin` (by exact path, or served by a dynamic handler). A standalone
	/// broadcast has an empty path, so it is its own root and any `..` reference escapes.
	///
	/// `broadcast` is held provisionally: until a track answers on it, the source may move onto
	/// another identity that took its path over, as a cold on-demand claim's job does. A holder
	/// already following the path's identities uses [`pinned`](Self::pinned) instead.
	pub fn new(origin: moq_net::origin::Consumer, broadcast: moq_net::broadcast::Consumer) -> Self {
		Self::with_pin(origin, Pin::Provisional(broadcast))
	}

	/// [`new`](Self::new), but holding `broadcast` at its own path for good, for a holder that
	/// follows the path's identities itself and starts a new source on each. Siblings its catalog
	/// names are still held provisionally.
	pub fn pinned(origin: moq_net::origin::Consumer, broadcast: moq_net::broadcast::Consumer) -> Self {
		Self::with_pin(origin, Pin::Settled(broadcast))
	}

	fn with_pin(origin: moq_net::origin::Consumer, pin: Pin) -> Self {
		let path = pin.broadcast().info().path.clone();
		let pins = HashMap::from([(path.clone(), pin)]);
		Self {
			origin,
			path,
			pins: Arc::new(Mutex::new(Table::new(pins))),
			priority: Arc::default(),
			received: Default::default(),
			billed: false,
		}
	}

	/// This source holding nothing but `broadcast` at its own path: an export switching to
	/// another identity starts over from the broadcast it switched to. Its counters carry on.
	pub(crate) fn switched(&self, broadcast: &moq_net::broadcast::Consumer) -> Self {
		let pins = HashMap::from([(self.path.clone(), Pin::Settled(broadcast.clone()))]);
		Self {
			origin: self.origin.clone(),
			path: self.path.clone(),
			pins: Arc::new(Mutex::new(Table::new(pins))),
			priority: Arc::default(),
			received: self.received.clone(),
			billed: self.billed,
		}
	}

	/// Count each frame's payload as the export emits it, rather than as it reads it: for an
	/// export that drops some of what it reads, such as a jitter buffer trimming a join.
	pub(crate) fn bill(&mut self) {
		self.billed = true;
	}

	/// Whether exports reading through this source count payload as they emit it.
	pub(crate) fn billed(&self) -> bool {
		self.billed
	}

	/// Give one export its own delivery preferences while sharing bindings and counters.
	pub(crate) fn isolate(&mut self) {
		self.priority = Arc::default();
	}

	/// Set the subscriber priority of this program's current and future tracks.
	pub(crate) fn priority(&self, value: i8) -> moq_net::Result<()> {
		let mut priority = self.priority.lock().expect("priorities poisoned");
		priority.value = value;
		for control in priority.controls.values().filter_map(std::sync::Weak::upgrade) {
			match control.update(prioritized(control.subscription(), value)) {
				Ok(()) | Err(moq_net::Error::Closed) => {}
				Err(err) => return Err(err),
			}
		}
		Ok(())
	}

	/// Start a new track at the program's current priority.
	pub(crate) fn subscription(&self, subscription: moq_net::track::Subscription) -> moq_net::track::Subscription {
		prioritized(subscription, self.priority.lock().expect("priorities poisoned").value)
	}

	/// Keep a track at its program's priority until the returned registration drops.
	pub(crate) fn control(&self, control: moq_net::track::Control) -> moq_net::Result<Priority> {
		let mut priority = self.priority.lock().expect("priorities poisoned");
		match control.update(prioritized(control.subscription(), priority.value)) {
			Ok(()) | Err(moq_net::Error::Closed) => {}
			Err(err) => return Err(err),
		}
		let control = Arc::new(control);
		priority
			.controls
			.insert(Arc::as_ptr(&control) as usize, Arc::downgrade(&control));
		Ok(Priority {
			control,
			shared: self.priority.clone(),
		})
	}

	/// The counters an export reading rendition `name` bumps.
	pub fn received(&self, name: &str) -> Arc<crate::report::Received> {
		self.received.track(name)
	}

	/// What each rendition exported through this source (and its clones) has received, keyed by
	/// rendition ID in the catalog that listed it, including renditions referenced from another
	/// broadcast.
	///
	/// Counters are cumulative for the life of the source, across resubscriptions and a
	/// [`Follower`](crate::container::ts::Follower) switching identities, so a rendition no export
	/// reads any more keeps its final counts, until 1,024 renditions are held: then those no export
	/// reads make way for new ones. Fold this into an
	/// [`echo::Snapshot`](hang::echo::Snapshot) on the feedback interval.
	pub fn stats(&self) -> std::collections::BTreeMap<String, hang::echo::Rendition> {
		self.received.received()
	}

	/// Serve this source's own path from `broadcast` from now on, as when the same identity
	/// returns on a new route and the old broadcast's routes are gone.
	pub(crate) fn pin(&self, broadcast: &moq_net::broadcast::Consumer) {
		let mut pins = self.pins.lock().expect("pins poisoned");
		pins.insert(self.path.clone(), Pin::Settled(broadcast.clone()));
	}

	pub(crate) fn origin(&self) -> &moq_net::origin::Consumer {
		&self.origin
	}

	pub(crate) fn path(&self) -> &moq_net::Path {
		&self.path
	}

	/// The catalog broadcast, the one at this source's path.
	///
	/// Until a track answers on it, a later read may answer another identity that took the path
	/// over; [`settle`](Self::settle) holds the current one for good.
	pub fn broadcast(&self) -> moq_net::broadcast::Consumer {
		let pins = self.pins.lock().expect("pins poisoned");
		pins.get(&self.path)
			.expect("the own path is always held")
			.broadcast()
			.clone()
	}

	/// Hold the catalog broadcast for good and return it, for a reader that names its identity
	/// before reading from it, such as in a URL.
	pub fn settle(&self) -> moq_net::broadcast::Consumer {
		let mut pins = self.pins.lock().expect("pins poisoned");
		let pin = pins.get_mut(&self.path).expect("the own path is always held");
		pin.settle();
		pin.broadcast().clone()
	}

	/// Resolves once the catalog broadcast closes for good, following it onto another identity
	/// first while it is held provisionally (see [`Binding::poll_closed`]).
	#[cfg(feature = "async")]
	pub async fn closed(&self) {
		let binding = self.request_catalog();
		kio::wait(|waiter| binding.poll_closed(waiter)).await
	}

	/// Subscribe to this broadcast's catalog.
	///
	/// The stream rejects a catalog carrying a `broadcast` reference that walks above the root
	/// (see [`Error::EscapingBroadcast`](crate::Error::EscapingBroadcast)), so every snapshot a
	/// consumer sees is one whose references all name a broadcast it may reach.
	#[cfg(feature = "async")]
	pub async fn catalog<E: crate::catalog::hang::CatalogExt>(
		&self,
		format: crate::catalog::CatalogFormat,
	) -> crate::Result<crate::catalog::Consumer<E>> {
		// The catalog track answers through the binding, which settles the broadcast it reads.
		let (_, catalog) = self
			.request_catalog()
			.open(move |broadcast| Ok(crate::catalog::Subscribing::<E>::new(broadcast, format)))
			.await?;
		Ok(catalog)
	}

	/// The catalog broadcast, as a binding.
	pub(crate) fn request_catalog(&self) -> Binding {
		self.request_path(&self.path)
	}

	/// The broadcast `path` is pinned to, or a lookup that waits for the path's first
	/// announcement and pins its answer.
	pub(crate) fn request_path(&self, path: &moq_net::Path) -> Binding {
		let pinned = self.pins.lock().expect("pins poisoned").contains_key(path);
		let following = match pinned {
			true => None,
			false => {
				let mut following = Reference::new(&self.origin, path).inspect_err(|err| warn_refused(path, err));
				// Ask now if discovery has settled. Otherwise the first read resumes the wait.
				match poll_first(&mut following, path, &kio::Waiter::noop()) {
					// The follower hands an identity out once, so an answer on hand is pinned now.
					Poll::Ready(Ok(broadcast)) => {
						let mut pins = self.pins.lock().expect("pins poisoned");
						pins.entry(path.clone()).or_insert(Pin::Provisional(broadcast));
						None
					}
					_ => Some(following),
				}
			}
		};
		Binding {
			bound: Bound::Path(Arc::new(Pinned {
				origin: self.origin.clone(),
				pins: self.pins.clone(),
				path: path.clone(),
				following: Mutex::new(following),
				closing: Mutex::default(),
			})),
		}
	}

	/// Resolve a rendition's optional broadcast reference to an origin path.
	///
	/// A missing or empty reference returns the catalog broadcast path. A valid reference
	/// may return the empty root path, which still names a broadcast. `None` means the
	/// reference walked above the root and names nothing.
	pub fn resolve_reference(&self, rel: Option<&moq_net::path::Relative>) -> Option<moq_net::Path> {
		match rel.filter(|rel| !rel.is_empty()) {
			Some(rel) => self.path.try_resolve(rel),
			None => Some(self.path.clone()),
		}
	}

	/// The path of the broadcast a rendition's `broadcast` reference names.
	///
	/// The erroring counterpart to [`Self::resolve_reference`], for the consumer side, where
	/// an escaping reference is a fault to report rather than a rendition to drop.
	fn target(&self, rel: Option<&moq_net::path::Relative>) -> crate::Result<moq_net::Path> {
		self.resolve_reference(rel).ok_or_else(|| {
			let rel = rel.map_or("", |rel| rel.as_str());
			tracing::error!(rel, catalog = %self.path, "broadcast reference escapes the root");
			crate::Error::EscapingBroadcast(rel.to_string())
		})
	}

	/// Remove the renditions an export must not select: a disabled one (catalog
	/// `enabled: false`), or one whose broadcast reference escapes above the origin root.
	///
	/// Every export runs this on each catalog snapshot, so a disabled rendition reads as
	/// absent: one that is disabled later leaves the snapshot, and one that re-enables
	/// returns to it. Every section carrying renditions must be listed here; one left out
	/// silently exempts its renditions from the containment check, exactly as on the
	/// consumer side.
	pub(crate) fn retain_selectable<E: crate::catalog::hang::CatalogExt>(
		&self,
		catalog: &mut crate::catalog::hang::Catalog<E>,
	) {
		catalog.video.renditions.retain(|_, config| config.enabled);
		catalog.audio.renditions.retain(|_, config| config.enabled);
		self.retain_valid_references("video", &mut catalog.video.renditions);
		self.retain_valid_references("audio", &mut catalog.audio.renditions);
		self.retain_valid_references("text", &mut catalog.text.renditions);
		self.retain_valid_references("thumbnail", &mut catalog.thumbnail.renditions);
		self.retain_valid_references("json", &mut catalog.json.tracks);
		self.retain_valid_references("binary", &mut catalog.binary.tracks);
	}

	fn retain_valid_references<C: hang::catalog::Reference>(
		&self,
		kind: &'static str,
		renditions: &mut std::collections::BTreeMap<String, C>,
	) {
		renditions.retain(|name, config| {
			let valid = self.resolve_reference(config.broadcast()).is_some();
			if !valid {
				tracing::warn!(
					rendition = name,
					kind,
					"ignoring rendition whose broadcast escapes above the root"
				);
			}
			valid
		});
	}

	/// Resolve an optional cross-broadcast reference to its broadcast.
	///
	/// `rel` is a rendition's catalog `broadcast` field: `None` (or an empty reference)
	/// resolves the catalog broadcast itself; anything else fetches the referenced
	/// broadcast from the origin, waiting for its first announcement if nothing serves it yet.
	/// Use it when you need the broadcast handle itself (e.g. to FETCH individual groups) rather
	/// than a subscription; a reader opening a track on it uses [`Binding::subscribe`] or
	/// [`Binding::open`] instead, which follow a cold claim onto its job.
	///
	/// A reference that escapes above the origin root is
	/// [`Error::EscapingBroadcast`](crate::Error::EscapingBroadcast): the rendition names
	/// no broadcast, so there is nothing to resolve.
	#[cfg(feature = "async")]
	pub async fn resolve(&self, rel: Option<&moq_net::path::Relative>) -> crate::Result<moq_net::broadcast::Consumer> {
		let binding = self.bind(rel)?;
		kio::wait(|waiter| binding.poll_broadcast(waiter)).await
	}

	/// Start discovery now and retain the resolved broadcast for repeated reads.
	///
	/// If covering sessions are still announcing, poll the binding to issue the request after sync.
	/// A path nothing announces yet resolves once something does, and a remote or dynamic
	/// handler may answer later. A client session that only discovers what is watched is asked
	/// about the path while the binding waits. Until a track answers on the broadcast, a track
	/// failing there or the broadcast closing asks the path again, moving at most once onto
	/// another identity that took it over (see [`Binding::open`]). After that the binding never
	/// resolves the path again, even after its publisher is replaced or goes;
	/// [`follow`](Self::follow) does.
	///
	/// A path this source already resolved binds to that broadcast; otherwise the origin is
	/// asked, deduplicating repeat requests for one path so the catalog and every rendition share
	/// one upstream subscription, and its answer is pinned. Use [`Binding::new`] when the
	/// intended broadcast is already in hand.
	///
	/// Rejects an escaping reference exactly as [`resolve`](Self::resolve) does.
	pub fn bind(&self, rel: Option<&moq_net::path::Relative>) -> crate::Result<Binding> {
		Ok(self.request_path(&self.target(rel)?))
	}

	/// Resolve an optional cross-broadcast reference and subscribe to track `name`,
	/// awaiting SUBSCRIBE_OK.
	///
	/// `rel` is a rendition's catalog `broadcast` field: `None` (or an empty reference)
	/// subscribes on the catalog broadcast; anything else is resolved as in
	/// [`resolve`](Self::resolve), waiting for its first announcement. A reference that escapes
	/// above the origin root is [`Error::EscapingBroadcast`](crate::Error::EscapingBroadcast).
	///
	/// This is the async counterpart to the poll-driven container exporters: consumers
	/// that wrap a raw [`moq_net::track::Subscriber`] themselves
	/// use it to honor cross-broadcast renditions without reimplementing the path math.
	#[cfg(feature = "async")]
	pub async fn subscribe_track(
		&self,
		rel: Option<&moq_net::path::Relative>,
		name: &str,
	) -> crate::Result<moq_net::track::Subscriber> {
		let (_, subscriber) = self.bind(rel)?.subscribe(name, None).await?;
		Ok(subscriber)
	}

	/// Follow the publisher identities serving the catalog path, independently of the held broadcast.
	///
	/// Unlike [`follow(None)`](Self::follow), the first result is whoever serves the path now,
	/// which may already be a replacement. Following does not move the source's pin.
	/// Fails if the origin cannot follow this path within its scope.
	pub fn identities(&self) -> crate::Result<crate::follow::Identities> {
		Ok(crate::follow::Identities::following(Reference::unnamed(
			&self.origin,
			&self.path,
		)?))
	}

	/// Follow the broadcast a rendition's reference names across its announcements.
	///
	/// Holds nothing: each identity serving a sibling is handed out as it comes online or takes
	/// over, and its end is reported, so a reader restarts the rendition on each one. A
	/// reference to the catalog broadcast itself hands out only the broadcast this source was
	/// built from and never reports its end, since a reader follows its catalog's own end and
	/// restarts by building a new source.
	///
	/// Rejects an escaping reference exactly as [`resolve`](Self::resolve) does.
	pub fn follow(&self, rel: Option<&moq_net::path::Relative>) -> crate::Result<crate::follow::Identities> {
		let path = self.target(rel)?;
		Ok(match path == self.path {
			true => crate::follow::Identities::fixed(self.broadcast()),
			false => crate::follow::Identities::following(Reference::new(&self.origin, &path)?),
		})
	}
}

/// A held broadcast or the retained result of one eagerly issued broadcast request.
///
/// A pending request waits for a path nothing announces yet and rides out route churn until it
/// resolves (see [`follow`](moq_net::origin::Consumer::follow)). Once the
/// path is pinned, reading the binding answers that pin and never looks the path up again, even
/// after its publisher is replaced or goes, except to follow a cold claim onto its job while the
/// pin is provisional (see [`open`](Self::open)). Issuing a request does not establish an
/// identity relationship with a separate catalog broadcast.
///
/// A binding holds no state of its own beyond the request: clones share it, and each opener it
/// hands out owns its own lookup, so dropping one releases what it asked for.
///
/// Build one with [`Source::bind`], or with [`Binding::new`] for a broadcast already in hand.
#[derive(Clone)]
pub struct Binding {
	bound: Bound,
}

/// How a [`Binding`]'s broadcast stands once discovery answers.
#[derive(Clone)]
#[non_exhaustive]
pub enum Status {
	/// Nothing serves the path, as when the session may not read it. An announcement can still
	/// resolve it.
	Unannounced,
	/// The bound broadcast.
	Resolved(moq_net::broadcast::Consumer),
	/// It could not be resolved, for good.
	Failed(crate::Error),
}

#[derive(Clone)]
enum Bound {
	/// A broadcast the caller already holds.
	Ready(moq_net::broadcast::Consumer),
	/// A path of a source, resolved through its origin and pinned there.
	Path(Arc<Pinned>),
}

/// A source's path, as a binding reads it.
struct Pinned {
	origin: moq_net::origin::Consumer,
	/// Where the answer is pinned, the first for its path winning.
	pins: Pins,
	path: moq_net::Path,
	/// The request issued when the binding was made, while nothing pinned the path, or the
	/// failure it ended with.
	following: Mutex<Option<Following>>,
	/// The provisional broadcast that closed, while [`Binding::poll_closed`] asks its path again.
	closing: Mutex<Option<(moq_net::broadcast::Consumer, Box<moq_net::origin::Requesting>)>>,
}

/// What an [`Open`] does next, `P` until its track answers.
pub(crate) enum Lookup<P> {
	/// Waiting for the track to answer on the broadcast it was opened on.
	Opening {
		broadcast: moq_net::broadcast::Consumer,
		pending: P,
	},
	/// The track failed on a provisional pin: asking the path again, in case another identity
	/// took it over, as a job does its claim.
	Asking {
		from: moq_net::broadcast::Consumer,
		error: crate::Error,
		requesting: Box<moq_net::origin::Requesting>,
	},
}

/// What a closed broadcast means for its binding.
enum Closing {
	/// The pin moved off it while it closed.
	Moved,
	/// It is held for good, so its close is final.
	Ended,
	/// It was held provisionally: asking the path again.
	Asking(Box<moq_net::origin::Requesting>),
}

impl Binding {
	/// Bind to a broadcast already in hand, for a reference that named it.
	pub fn new(broadcast: moq_net::broadcast::Consumer) -> Self {
		Self {
			bound: Bound::Ready(broadcast),
		}
	}

	/// The bound broadcast, once the origin answers.
	///
	/// Concurrent reads and cancelled waits retain the same request and result. Reading it holds
	/// nothing: while the pin is provisional, a later read may answer another identity that took
	/// the path over, so a reader opening tracks uses [`open`](Self::open) and its kin instead.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_broadcast(&self, waiter: &kio::Waiter) -> Poll<crate::Result<moq_net::broadcast::Consumer>> {
		match ready!(self.poll_status(waiter)) {
			Status::Resolved(broadcast) => Poll::Ready(Ok(broadcast)),
			Status::Failed(err) => Poll::Ready(Err(err)),
			Status::Unannounced => Poll::Pending,
		}
	}

	/// How the bound broadcast stands, pending while discovery has yet to answer.
	///
	/// [`Status::Unannounced`] also registers `waiter` for the announcement that ends it.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_status(&self, waiter: &kio::Waiter) -> Poll<Status> {
		match &self.bound {
			Bound::Ready(broadcast) => Poll::Ready(Status::Resolved(broadcast.clone())),
			Bound::Path(pinned) => pinned.poll_status(waiter),
		}
	}

	/// Open on the bound broadcast with `open`, answered with the broadcast it opened on once the
	/// returned [`kio::Task`] answers.
	///
	/// The first open to answer settles the broadcast: every later read of the binding, and of
	/// its source, answers that broadcast. Until then, an open failing on a broadcast resolved
	/// through a source asks the origin for the path again, and moves the source onto the answer
	/// when another identity serves it. A reader resolving a cold on-demand path through a
	/// session gets the claim's broadcast, whose tracks fail once the job the claim started
	/// announces its own route; this follows it onto the job. When the same identity answers
	/// again or nothing does, the open's own failure is reported and a provisional pin stays
	/// provisional for later opens. A broadcast already settled, or bound with [`Binding::new`],
	/// reports its failure at once.
	///
	/// `open` starts its request on the broadcast at once, so a track subscription, metadata
	/// subscription, fetch, or datagram read is pipelined with the broadcast's answer rather than
	/// waiting for track info. Dropping the returned handle drops whatever it has in flight.
	pub fn open<P, T, E>(
		&self,
		open: impl FnMut(&moq_net::broadcast::Consumer) -> crate::Result<P> + Send + 'static,
	) -> kio::Pending<Open<P>>
	where
		P: kio::Task<Output = Result<T, E>>,
		E: Into<crate::Error>,
	{
		kio::Pending::new(Open {
			binding: self.clone(),
			lookup: None,
			open: Box::new(open),
		})
	}

	/// Subscribe to track `name` of the bound broadcast, answered with the broadcast and the
	/// subscriber once SUBSCRIBE_OK arrives, as [`open`](Self::open) does.
	pub fn subscribe(
		&self,
		name: &str,
		subscription: impl Into<Option<moq_net::track::Subscription>>,
	) -> kio::Pending<Open<moq_net::track::Subscribing>> {
		let name = name.to_string();
		let subscription = subscription.into();
		self.open(move |broadcast| Ok(broadcast.track(&name)?.subscribe(subscription.clone()).into_inner()))
	}

	/// Subscribe to media track `name` of the bound broadcast and decode it as `format`, both at
	/// `delivery`, as [`container::Consumer::subscribe`](crate::container::Consumer::subscribe) does
	/// but opened through [`open`](Self::open).
	pub fn media<F: crate::container::Container + Clone + Send + 'static>(
		&self,
		name: &str,
		format: F,
		delivery: impl Into<crate::container::Delivery>,
	) -> kio::Pending<Open<crate::container::Subscribing<F>>> {
		let name = name.to_string();
		let delivery = delivery.into();
		self.open(move |broadcast| {
			let track = broadcast.track(&name)?;
			Ok(crate::container::Consumer::subscribe(&track, format.clone(), delivery.clone()).into_inner())
		})
	}

	/// Ready once the bound broadcast closes for good, or never resolved.
	///
	/// A provisional pin closing asks the origin for its path again, as a cold claim's broadcast
	/// does when its job announces: another identity serving it is followed and held for good, and
	/// the same one or none settles the closed broadcast. Clones share that request, and cancelled
	/// waits keep it. A pin another reader moves is followed too.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<()> {
		let pinned = match &self.bound {
			Bound::Ready(broadcast) => return broadcast.poll_closed(waiter),
			Bound::Path(pinned) => pinned,
		};
		let mut closing = pinned.closing.lock().expect("closing poisoned");
		loop {
			if let Some((from, requesting)) = closing.as_mut() {
				let next = ready!(requesting.poll_ok(waiter));
				let from = from.clone();
				*closing = None;
				if let Reasked::Same = self.reasked(&from, next, true) {
					return Poll::Ready(());
				}
				continue;
			}
			let Ok(broadcast) = ready!(self.poll_broadcast(waiter)) else {
				return Poll::Ready(());
			};
			if broadcast.poll_closed(waiter).is_pending() {
				// Another reader may move the pin off it while it stays open: wait on that too.
				if self.pin_moved(&broadcast, waiter) {
					continue;
				}
				return Poll::Pending;
			}
			match self.closing(&broadcast) {
				Closing::Moved => {}
				Closing::Ended => return Poll::Ready(()),
				Closing::Asking(requesting) => *closing = Some((broadcast, requesting)),
			}
		}
	}

	/// Register `waiter` for the pin moving off `broadcast`, returning `true` if it already moved.
	fn pin_moved(&self, broadcast: &moq_net::broadcast::Consumer, waiter: &kio::Waiter) -> bool {
		let Bound::Path(pinned) = &self.bound else {
			return false;
		};
		let mut pins = pinned.pins.lock().expect("pins poisoned");
		let held = pins
			.get(&pinned.path)
			.is_some_and(|pin| pin.broadcast().is_clone(broadcast));
		if !held && pins.contains_key(&pinned.path) {
			return true;
		}
		waiter.register(&mut pins.moved);
		false
	}

	/// Drive one open step on this binding, for [`Open::poll_ok`] and crate-internal tasks whose
	/// opener or output may not be `'static`.
	pub(crate) fn poll_open<P, T, E>(
		&self,
		lookup: &mut Option<Lookup<P>>,
		open: &mut (impl FnMut(&moq_net::broadcast::Consumer) -> crate::Result<P> + ?Sized),
		waiter: &kio::Waiter,
	) -> Poll<crate::Result<(moq_net::broadcast::Consumer, T)>>
	where
		P: kio::Task<Output = Result<T, E>>,
		E: Into<crate::Error>,
	{
		loop {
			let current = match lookup.take() {
				Some(current) => current,
				None => {
					let broadcast = ready!(self.poll_broadcast(waiter))?;
					match open(&broadcast) {
						Ok(pending) => Lookup::Opening { broadcast, pending },
						Err(error) => match self.failed(broadcast, error)? {
							Some(asking) => asking,
							None => continue,
						},
					}
				}
			};
			match current {
				Lookup::Opening { broadcast, mut pending } => match pending.poll(waiter) {
					Poll::Pending => {
						// Another reader may move the pin while this stays pending: wake and reopen.
						if self.pin_moved(&broadcast, waiter) {
							continue;
						}
						*lookup = Some(Lookup::Opening { broadcast, pending });
						return Poll::Pending;
					}
					Poll::Ready(Ok(value)) => {
						if self.settle(&broadcast) {
							return Poll::Ready(Ok((broadcast, value)));
						}
						// The pin moved while this answered: open on the identity it moved to.
					}
					// Poll what follows now, so it registers its wake-up.
					Poll::Ready(Err(error)) => *lookup = self.failed(broadcast, error.into())?,
				},
				Lookup::Asking {
					from,
					error,
					mut requesting,
				} => {
					let Poll::Ready(next) = requesting.poll_ok(waiter) else {
						if self.pin_moved(&from, waiter) {
							continue;
						}
						*lookup = Some(Lookup::Asking {
							from,
							error,
							requesting,
						});
						return Poll::Pending;
					};
					if let Reasked::Same = self.reasked(&from, next, false) {
						return Poll::Ready(Err(error));
					}
				}
			}
		}
	}

	/// Hold the pin to `broadcast` for good, as a track answered on it. False when the pin
	/// already moved off it.
	fn settle(&self, broadcast: &moq_net::broadcast::Consumer) -> bool {
		let Bound::Path(pinned) = &self.bound else {
			return true;
		};
		let mut pins = pinned.pins.lock().expect("pins poisoned");
		let pin = pins.get_mut(&pinned.path).expect("a resolved path is pinned");
		if !pin.broadcast().is_clone(broadcast) {
			return false;
		}
		pin.settle();
		true
	}

	/// Ask the path again on behalf of `broadcast`, unless it is settled, has no path another
	/// identity could take, or the pin moved off it (`Ok(None)`).
	fn reask(
		&self,
		broadcast: &moq_net::broadcast::Consumer,
	) -> Result<Option<Box<moq_net::origin::Requesting>>, Settled> {
		let Bound::Path(pinned) = &self.bound else {
			return Err(Settled);
		};
		let mut pins = pinned.pins.lock().expect("pins poisoned");
		let pin = pins.get_mut(&pinned.path).expect("a resolved path is pinned");
		if !pin.broadcast().is_clone(broadcast) {
			return Ok(None);
		}
		match pin {
			Pin::Settled(_) => Err(Settled),
			// A broadcast not resolved through an origin has no path for another identity to take.
			Pin::Provisional(_) if broadcast.info().identity.is_none() => {
				pin.settle();
				Err(Settled)
			}
			Pin::Provisional(_) => {
				drop(pins);
				Ok(Some(Box::new(
					pinned.origin.request(pinned.path.clone(), None).into_inner(),
				)))
			}
		}
	}

	/// What follows a track on `broadcast` failing with `error`: asking the path again while the
	/// pin is provisional, opening on the pin (`None`) once it moved, or the failure.
	fn failed<P>(
		&self,
		broadcast: moq_net::broadcast::Consumer,
		error: crate::Error,
	) -> crate::Result<Option<Lookup<P>>> {
		match self.reask(&broadcast) {
			Ok(None) => Ok(None),
			Ok(Some(requesting)) => Ok(Some(Lookup::Asking {
				from: broadcast,
				error,
				requesting,
			})),
			Err(Settled) => Err(error),
		}
	}

	/// What `broadcast` closing means for this binding.
	fn closing(&self, broadcast: &moq_net::broadcast::Consumer) -> Closing {
		match self.reask(broadcast) {
			Ok(None) => Closing::Moved,
			Ok(Some(requesting)) => Closing::Asking(requesting),
			Err(Settled) => Closing::Ended,
		}
	}

	/// Apply the answer to asking the path again for `from`: move the pin onto `next` when
	/// another identity serves the path, otherwise leave `from` in place (settling it only when
	/// `settle_same` is true, as when `from` itself closed). Returns [`Reasked::Moved`] when the
	/// pin moved off `from` meanwhile, so the caller reads the pin again.
	fn reasked(
		&self,
		from: &moq_net::broadcast::Consumer,
		next: Result<moq_net::broadcast::Consumer, moq_net::Error>,
		settle_same: bool,
	) -> Reasked {
		let Bound::Path(pinned) = &self.bound else {
			unreachable!("only a path is asked again");
		};
		let mut pins = pinned.pins.lock().expect("pins poisoned");
		let pin = pins.get_mut(&pinned.path).expect("a resolved path is pinned");
		if !pin.broadcast().is_clone(from) || matches!(pin, Pin::Settled(_)) {
			return Reasked::Moved;
		}
		match next {
			// Held for good, so a path hands off once: a cold claim to its job. Following again
			// would ask the claim for a new job each time the last one ended.
			Ok(next) if next.info().identity != from.info().identity => {
				tracing::debug!(path = %pinned.path, "following a superseded broadcast onto the identity serving its path");
				*pin = Pin::Settled(next);
				let mut moved = pins.moved.take();
				drop(pins);
				moved.wake();
				Reasked::Moved
			}
			// The path's own identity answered again, or nothing did. A closed broadcast settles;
			// a failed open leaves a provisional pin movable so a later open (after, say, an
			// unsupported feature error that never woke a cold claim) can still follow its job.
			_ => {
				if settle_same {
					pin.settle();
				}
				Reasked::Same
			}
		}
	}
}

/// The pin is held for good, so nothing asks its path again.
struct Settled;

/// What asking a provisional pin's path again produced.
enum Reasked {
	/// The pin moved, onto the answer or by another reader: read it again.
	Moved,
	/// No replacement identity answered for the path.
	Same,
}

/// Starts one request on a broadcast for [`Open`].
type OpenFn<P> = Box<dyn FnMut(&moq_net::broadcast::Consumer) -> crate::Result<P> + Send>;

/// Opens one request through a [`Binding`]: see [`Binding::open`]. Awaited through
/// [`kio::Pending`]; dropping it drops the request it has in flight.
pub struct Open<P> {
	binding: Binding,
	lookup: Option<Lookup<P>>,
	open: OpenFn<P>,
}

impl<P, T, E> Open<P>
where
	P: kio::Task<Output = Result<T, E>>,
	E: Into<crate::Error>,
{
	/// The broadcast and the opened value, once the request answers.
	pub fn poll_ok(&mut self, waiter: &kio::Waiter) -> Poll<crate::Result<(moq_net::broadcast::Consumer, T)>> {
		self.binding.poll_open(&mut self.lookup, &mut *self.open, waiter)
	}
}

impl<P, T, E> kio::Task for Open<P>
where
	P: kio::Task<Output = Result<T, E>>,
	E: Into<crate::Error>,
{
	type Output = crate::Result<(moq_net::broadcast::Consumer, T)>;

	fn poll(&mut self, waiter: &kio::Waiter) -> Poll<Self::Output> {
		self.poll_ok(waiter)
	}
}

impl Pinned {
	fn poll_status(&self, waiter: &kio::Waiter) -> Poll<Status> {
		// The follower stays locked until its answer is pinned: it hands each identity out once,
		// so a concurrent read that polled it in between would wait for the next.
		let mut following = self.following.lock().expect("following poisoned");
		// Once a path is pinned, its pin is the answer: a request that raced another for the path
		// takes the one pinned first, and the follower is never polled again, since it would wait
		// out the gap after the pinned identity goes.
		if let Some(pin) = self.pins.lock().expect("pins poisoned").get(&self.path) {
			return Poll::Ready(Status::Resolved(pin.broadcast().clone()));
		}
		let following = following.as_mut().expect("an unpinned path keeps its request");
		let broadcast = match (poll_first(following, &self.path, waiter), following) {
			(Poll::Ready(Ok(broadcast)), _) => broadcast,
			(Poll::Ready(Err(err)), _) => return Poll::Ready(Status::Failed(err.into())),
			(Poll::Pending, Ok(reference)) => {
				return reference.poll_unannounced(waiter).map(|()| Status::Unannounced);
			}
			(Poll::Pending, Err(_)) => unreachable!("a failed follower answers at once"),
		};
		// The path's first answer is pinned, so no later reference resolves the path independently.
		let mut pins = self.pins.lock().expect("pins poisoned");
		let pin = pins.entry(self.path.clone()).or_insert(Pin::Provisional(broadcast));
		Poll::Ready(Status::Resolved(pin.broadcast().clone()))
	}
}

/// `subscription` with every range at the program's `priority`.
fn prioritized(mut subscription: moq_net::track::Subscription, priority: i8) -> moq_net::track::Subscription {
	for range in &mut subscription.ranges {
		range.priority = priority;
	}
	subscription
}

/// A binding's follower, or the failure it ended with.
type Following = Result<Reference, moq_net::Error>;

/// Poll a binding's follower of `path` for its first identity, keeping the failure it ends with
/// so every later read answers the same.
fn poll_first(
	following: &mut Following,
	path: &moq_net::Path,
	waiter: &kio::Waiter,
) -> Poll<Result<moq_net::broadcast::Consumer, moq_net::Error>> {
	let result = match following {
		// The first change is always an identity: an end follows only one handed out.
		Ok(following) => loop {
			match ready!(following.poll_available(waiter)) {
				Ok(Some(broadcast)) => break Ok(broadcast),
				Ok(None) => continue,
				Err(err) => break Err(err),
			}
		},
		Err(err) => return Poll::Ready(Err(err.clone())),
	};
	if let Err(err) = &result {
		warn_refused(path, err);
		*following = Err(err.clone());
	}
	Poll::Ready(result)
}

/// Name a referenced broadcast the reader may not have, which otherwise only goes missing. Called
/// once per binding, as its refusal is final.
fn warn_refused(path: &moq_net::Path, err: &moq_net::Error) {
	if matches!(err, moq_net::Error::Stream(moq_net::StreamError::Unauthorized)) {
		tracing::warn!(%err, %path, "broadcast reference refused");
	}
}

/// Test helper: build an origin producer, spawning its driver on the ambient runtime.
#[cfg(test)]
pub(crate) fn produce_origin() -> moq_net::origin::Producer {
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

/// Test helper: a [`Source`] for the broadcast at `path`, resolved through `origin`.
#[cfg(test)]
pub(crate) async fn resolved(origin: &moq_net::origin::Producer, path: &str) -> Source {
	let consumer = origin.consume();
	let broadcast = consumer.request(path, None).await.expect("the broadcast resolves");
	Source::new(consumer, broadcast)
}

/// Test helper: a [`Source`] for a standalone `broadcast`, resolving its references through
/// a throwaway origin that serves nothing. The origin is leaked so its driver runs for the
/// source's lifetime (harmless in a test binary).
#[cfg(test)]
pub(crate) async fn announced(broadcast: &moq_net::broadcast::Consumer) -> Source {
	let origin = produce_origin();
	let source = Source::new(origin.consume(), broadcast.clone());
	Box::leak(Box::new(origin));
	source
}

#[cfg(test)]
mod tests {
	use super::*;
	use hang::catalog::{H264, VideoConfig};
	use moq_net::path::Relative;

	/// Priorities belong to one export, follow late tracks, preserve delivery bounds, and
	/// retain no subscription once its owning reader drops.
	#[tokio::test(start_paused = true)]
	async fn export_priorities_follow_subscription_ownership() {
		let origin = produce_origin();
		let source = created(&origin);
		let mut independent = source.clone();
		independent.isolate();
		let broadcast = moq_net::broadcast::Info::new().produce();
		let track = broadcast.create_track("audio", None).unwrap();
		let preferences = moq_net::track::Subscription::default()
			.with_ranges([moq_net::track::Range::from(moq_net::track::Start::Time(5)).with_end(10)]);
		let first = track.subscribe(preferences.clone());
		let held = source.control(first.control()).unwrap();
		let other = track.subscribe(preferences.clone());
		let _other = independent.control(other.control()).unwrap();

		source.priority(-1).unwrap();
		assert_eq!(first.subscription(), prioritized(preferences.clone(), -1));
		assert_eq!(other.subscription(), preferences);
		let late = track.subscribe(source.subscription(preferences.clone()));
		let late_held = source.control(late.control()).unwrap();
		assert_eq!(late.subscription(), first.subscription());
		source.priority(0).unwrap();
		assert_eq!(first.subscription(), preferences);
		assert_eq!(late.subscription(), preferences);
		drop(track.clone().finish().unwrap());
		source.priority(-1).unwrap(); // A closed track has no priority left to change.
		drop((held, late_held));
		assert!(source.priority.lock().unwrap().controls.is_empty());
		drop((first, late, other, _other));
		assert!(track.subscription().is_none());
	}

	/// Let the origin's driver run the fronts that requests and announcements
	/// started: they serve asynchronously, shortly after the call returns.
	async fn settle() {
		for _ in 0..10 {
			tokio::task::yield_now().await;
		}
	}

	#[tokio::test]
	async fn binding_retains_a_pending_request_across_cancelled_and_repeated_reads() {
		let origin = produce_origin();
		let _catalog = origin.route("pub", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "pub").await;
		let dynamic = origin.claim("media", moq_net::origin::RouteOptions::default()).unwrap();
		let binding = source.bind(Some(&Relative::new("media").unwrap())).unwrap();
		let request = dynamic.requested().await.unwrap();

		assert!(
			binding.poll_broadcast(&kio::Waiter::noop()).is_pending(),
			"the handler has not answered"
		);

		tokio::select! {
			biased;
			_ = binding.broadcast() => panic!("the handler has not answered"),
			_ = std::future::ready(()) => {}
		}

		let route = request.route(moq_net::origin::RouteOptions::hidden()).unwrap();
		let (first, second, ()) = tokio::join!(binding.broadcast(), binding.broadcast(), async {
			route.announce().unwrap()
		});
		let first = first.unwrap();
		assert!(!first.is_closed());
		assert!(first.is_clone(&second.unwrap()));
		drop((route, dynamic));
		first.closed().await;
		assert!(first.is_clone(&binding.broadcast().await.unwrap()));
	}

	/// A binding made before anything announces its sibling resolves on the first announcement
	/// and keeps that identity: past its replacement, and once it goes, answering the ended
	/// identity at once rather than waiting for the next one.
	#[tokio::test(start_paused = true)]
	async fn a_binding_waits_for_the_first_announcement_and_keeps_it() {
		let origin = produce_origin();
		let _catalog = origin.route("pub", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "pub").await;
		let media = Relative::new("media").unwrap();
		let binding = source.bind(Some(&media)).unwrap();
		settle().await;
		assert!(binding.poll_broadcast(&kio::Waiter::noop()).is_pending());

		let first_publisher = origin.route("media", Default::default()).unwrap();
		let first = binding.broadcast().await.unwrap();
		assert!(!first.is_closed());

		let _second = origin.route("media", Default::default()).unwrap();
		settle().await;
		assert!(binding.broadcast().await.unwrap().is_clone(&first));
		assert!(source.resolve(Some(&media)).await.unwrap().is_clone(&first));

		drop(first_publisher);
		first.closed().await;
		assert!(binding.broadcast().await.unwrap().is_clone(&first));
		let late = source.bind(Some(&media)).unwrap();
		assert!(
			late.broadcast().await.unwrap().is_clone(&first),
			"a later binding reads the pin"
		);

		// A new catalog identity starts fresh pins, which resolve the replacement.
		let fresh = source.switched(&source.broadcast());
		assert!(!fresh.resolve(Some(&media)).await.unwrap().is_closed());
	}

	/// A source serves its path from the broadcast it was built from once a track answered on
	/// it, even when a replacement already won the path: a track only the replacement carries
	/// is not read from it.
	#[tokio::test(start_paused = true)]
	async fn a_source_keeps_the_broadcast_it_was_built_from() {
		let origin = produce_origin();
		let old = origin.route("live", Default::default()).unwrap();
		let _video = old.broadcast().create_track("video", None).unwrap();
		settle().await;
		let consumer = origin.consume();
		let first = consumer.request("live", None).await.unwrap();

		let new = origin.route("live", Default::default()).unwrap();
		let _late = new.broadcast().create_track("late", None).unwrap();
		settle().await;
		let source = Source::new(consumer, first.clone());
		assert!(source.broadcast().is_clone(&first));
		assert!(source.resolve(None).await.unwrap().is_clone(&first));
		source
			.subscribe_track(None, "video")
			.await
			.expect("the held broadcast's track answers");
		assert!(
			source.subscribe_track(None, "late").await.is_err(),
			"the replacement's track is never read"
		);
		assert!(source.broadcast().is_clone(&first));
	}

	/// Until a track answers on a held broadcast, a track failing on it follows the identity that
	/// took its path over, and the source holds that one from then on. Nothing was read from the
	/// broadcast it leaves.
	#[tokio::test(start_paused = true)]
	async fn a_source_follows_a_replacement_before_any_track_answers() {
		let origin = produce_origin();
		let _old = origin.route("live", Default::default()).unwrap();
		settle().await;
		let consumer = origin.consume();
		let first = consumer.request("live", None).await.unwrap();

		let new = origin.route("live", Default::default()).unwrap();
		let _late = new.broadcast().create_track("late", None).unwrap();
		settle().await;
		let source = Source::new(consumer, first.clone());
		let (broadcast, track) = source
			.request_catalog()
			.subscribe("late", None)
			.await
			.expect("the replacement answers");
		assert_ne!(
			broadcast.info().identity,
			first.info().identity,
			"another identity answers"
		);
		assert_eq!(track.name(), "late");
		assert!(
			source.broadcast().is_clone(&broadcast),
			"the source holds the replacement"
		);

		// The replacement is settled, so a track it lacks fails rather than moving again.
		let _third = origin.route("live", Default::default()).unwrap();
		settle().await;
		assert!(source.subscribe_track(None, "missing").await.is_err());
		assert!(source.broadcast().is_clone(&broadcast));
	}

	/// A track failing on the identity still serving its path reports its own failure, with no
	/// wait and nothing moved.
	#[tokio::test(start_paused = true)]
	async fn a_missing_track_on_the_serving_identity_fails() {
		let origin = produce_origin();
		let _live = origin.route("live", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "live").await;
		let first = source.broadcast();
		assert!(
			source.subscribe_track(None, "missing").await.is_err(),
			"nothing carries it"
		);
		assert!(source.broadcast().is_clone(&first));
	}

	/// A pin can use the healthy session immediately. A sibling's first lookup ranks all
	/// covering routes, so it waits until the stalled session disconnects.
	#[tokio::test(start_paused = true)]
	async fn a_sibling_waits_for_covering_sessions() {
		use crate::container::test_util::Link;

		let healthy = produce_origin();
		let catalog_route = healthy.route("a/pub", Default::default()).unwrap();
		let _sibling = healthy.route("a/source", Default::default()).unwrap();
		let stalled = produce_origin();
		let subscriber = produce_origin();
		let _healthy = Link::lazy(&healthy, &subscriber, true).await;
		let stalled_link = Link::lazy(&stalled, &subscriber, false).await;

		let timeout = std::time::Duration::from_secs(5);
		let consumer = subscriber.consume();
		let catalog = kio::clock::timeout(
			timeout,
			consumer.follow("a/pub", catalog_route.identity()).unwrap().available(),
		)
		.await
		.expect("the catalog resolves")
		.unwrap()
		.unwrap();
		let source = Source::new(consumer, catalog);
		let sibling = source.bind(Some(&Relative::new("./source").unwrap())).unwrap();
		assert!(kio::clock::timeout(timeout, sibling.broadcast()).await.is_err());
		drop(stalled_link);
		let sibling = kio::clock::timeout(timeout, sibling.broadcast())
			.await
			.expect("the sibling resolves once the stalled session leaves")
			.unwrap();
		assert!(!sibling.is_closed());

		// A sibling absent at sync still resolves once it is published.
		let binding = source.bind(Some(&Relative::new("./late").unwrap())).unwrap();
		settle().await;
		assert!(binding.poll_broadcast(&kio::Waiter::noop()).is_pending());
		let _late = healthy.route("a/late", Default::default()).unwrap();
		let late = kio::clock::timeout(timeout, binding.broadcast())
			.await
			.expect("the later sibling resolves")
			.unwrap();
		assert!(!late.is_closed());
	}

	/// The payload of the first frame `subscriber` delivers.
	async fn first_frame(subscriber: &mut moq_net::track::Subscriber) -> String {
		let mut group = subscriber.recv_group().await.unwrap().expect("a group");
		let frame = group.read_frame().await.unwrap().expect("a frame");
		String::from_utf8(frame.payload.to_vec()).unwrap()
	}

	/// A reader resolving a cold on-demand path through a peer's claim gets the claim's
	/// broadcast, which the job's own announcement supersedes before any track opens. The
	/// source follows past it onto the job, then holds the job.
	#[tokio::test(start_paused = true)]
	async fn a_cold_claims_first_job_is_read_through_a_session() {
		use crate::container::test_util::{ColdWorker, Link};

		let timeout = std::time::Duration::from_secs(5);
		let worker = ColdWorker::new();
		let _catalog = worker.origin.route("room/pub", Default::default()).unwrap();
		let viewer = crate::container::test_util::origin();
		let _link = Link::new(&worker.origin, &viewer).await;
		let consumer = viewer.consume();
		let catalog = kio::clock::timeout(timeout, consumer.request("room/pub", None))
			.await
			.expect("the catalog resolves")
			.unwrap();
		let source = Source::new(consumer.clone(), catalog);

		// A sibling under the cold claim.
		let sibling = Relative::new("../job/cam").unwrap();
		let mut subscriber = kio::clock::timeout(timeout, source.subscribe_track(Some(&sibling), "video"))
			.await
			.expect("the sibling's track opens")
			.expect("the sibling follows onto the job");
		assert_eq!(first_frame(&mut subscriber).await, "job0");
		assert_eq!(worker.served(), 1, "one job serves the path");

		// The catalog broadcast itself under the cold claim.
		let cold = kio::clock::timeout(timeout, consumer.request("job/own", None))
			.await
			.expect("the path resolves")
			.unwrap();
		let source = Source::new(consumer, cold);
		let mut subscriber = kio::clock::timeout(timeout, source.subscribe_track(None, "video"))
			.await
			.expect("the track opens")
			.expect("the source follows onto the job");
		assert_eq!(first_frame(&mut subscriber).await, "job1");
		assert_eq!(worker.served(), 2, "one job serves each path");
	}

	/// Every way a source opens a track on a cold claim's broadcast follows it onto the job: its
	/// catalog, and a binding's track, for its own path and for a sibling.
	#[tokio::test(start_paused = true)]
	async fn a_cold_claims_catalog_and_tracks_follow_the_job() {
		use crate::container::test_util::{ColdWorker, Link};

		let timeout = std::time::Duration::from_secs(5);
		let worker = ColdWorker::new();
		let viewer = crate::container::test_util::origin();
		let _link = Link::new(&worker.origin, &viewer).await;
		let consumer = viewer.consume();
		let cold = kio::clock::timeout(timeout, consumer.request("job/own", None))
			.await
			.expect("the path resolves")
			.unwrap();
		let claim = cold.info().identity.clone();
		let source = Source::new(consumer, cold);

		kio::clock::timeout(timeout, source.catalog::<()>(Default::default()))
			.await
			.expect("the catalog opens")
			.expect("the catalog follows onto the job");
		assert_ne!(source.broadcast().info().identity, claim, "the source holds the job");
		let (broadcast, mut subscriber) = source.bind(None).unwrap().subscribe("video", None).await.unwrap();
		assert!(broadcast.is_clone(&source.broadcast()));
		assert_eq!(first_frame(&mut subscriber).await, "job0");

		let sibling = Relative::new("cam").unwrap();
		let binding = source.bind(Some(&sibling)).unwrap();
		let (broadcast, mut subscriber) = kio::clock::timeout(timeout, binding.subscribe("video", None))
			.await
			.expect("the sibling's track opens")
			.expect("the sibling follows onto its job");
		assert_eq!(first_frame(&mut subscriber).await, "job1");
		assert!(
			binding.broadcast().await.unwrap().is_clone(&broadcast),
			"the binding holds the job"
		);
		assert_eq!(worker.served(), 2, "one job serves each path");
	}

	/// Dropping an opener releases the demand it made upstream, though its binding lives on:
	/// nothing is left asking on a cancelled reader's behalf.
	#[tokio::test(start_paused = true)]
	async fn a_dropped_opener_releases_its_demand() {
		use crate::container::test_util::Link;

		/// Wait for `demand` to read `want`.
		async fn wanted(demand: &mut moq_net::track::Demand, want: bool) {
			let changed = async { while demand.wanted_changed().await.unwrap() != want {} };
			kio::clock::timeout(std::time::Duration::from_secs(5), changed)
				.await
				.unwrap_or_else(|_| panic!("the demand never read {want}"));
		}

		let publisher = crate::container::test_util::origin();
		let route = publisher.route("live", Default::default()).unwrap();
		let mut requests = route.broadcast().requests();
		let viewer = crate::container::test_util::origin();
		let _link = Link::new(&publisher, &viewer).await;
		let source = resolved(&viewer, "live").await;
		let binding = source.bind(None).unwrap();
		let timeout = std::time::Duration::from_secs(5);

		// Each opener is polled once, as by a reader cancelled while it waits, and the publisher
		// answers what it asked for.
		let mut subscribing = binding.subscribe("video", None);
		assert!(subscribing.poll_ok(&kio::Waiter::noop()).is_pending());
		let video = kio::clock::timeout(timeout, requests.requested_track())
			.await
			.unwrap()
			.unwrap();
		let video = video.accept(None);
		let mut demand = video.demand();
		wanted(&mut demand, true).await;
		drop(subscribing);
		wanted(&mut demand, false).await;

		let mut querying = binding.open(|broadcast| Ok(broadcast.track("audio")?.info().into_inner()));
		assert!(querying.poll_ok(&kio::Waiter::noop()).is_pending());
		let audio = kio::clock::timeout(timeout, requests.requested_track())
			.await
			.unwrap()
			.unwrap();
		let audio = audio.accept(None);
		let mut demand = audio.demand();
		wanted(&mut demand, true).await;
		drop(querying);
		wanted(&mut demand, false).await;
	}

	/// A custom opener can answer with the track instance that answered, which keeps serving what
	/// it reached after its broadcast closes and refuses any later lookup.
	#[tokio::test(start_paused = true)]
	async fn a_track_answers_with_its_instance_after_the_broadcast_closes() {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let mut requests = broadcast.requests();
		let source = announced(&broadcast.consume()).await;
		let mut querying = source.bind(None).unwrap().open(|broadcast| {
			let resolving = broadcast.track("video")?.info().into_inner();
			Ok(move |waiter: &kio::Waiter| {
				ready!(resolving.poll_ok(waiter))?;
				Poll::Ready(moq_net::Result::Ok(resolving.track()))
			})
		});
		assert!(querying.poll_ok(&kio::Waiter::noop()).is_pending());

		let track = requests.requested_track().await.unwrap().accept(None);
		let frame = moq_net::frame::Frame::new(moq_net::Timestamp::unscaled(0), b"kept".to_vec());
		track.append_group(frame).unwrap().finish().unwrap();
		broadcast.close();
		assert!(
			broadcast.consume().track("video").is_err(),
			"the closed broadcast refuses lookups"
		);

		let (_, video) = querying.await.expect("the track answered");
		let mut group = video
			.fetch_group(0, None)
			.await
			.expect("the answering instance serves it");
		let frame = group.read_frame().await.unwrap().expect("a frame");
		assert_eq!(frame.payload.as_ref(), b"kept");
	}

	/// A source holding its broadcast provisionally follows it closing onto the identity that
	/// took its path over, as a cold claim's broadcast closes once its job announces, then holds
	/// that one: it ends with it, even while yet another serves the path, as the claim's next job
	/// would. One pinned to it reports the close.
	#[tokio::test(start_paused = true)]
	async fn a_provisional_source_follows_its_broadcast_closing() {
		let timeout = std::time::Duration::from_secs(5);
		let origin = produce_origin();
		let old = origin.route("live", Default::default()).unwrap();
		settle().await;
		let consumer = origin.consume();
		let first = consumer.request("live", None).await.unwrap();
		let new = origin.route("live", Default::default()).unwrap();
		settle().await;
		let pinned = Source::pinned(consumer.clone(), first.clone());
		let source = Source::new(consumer, first.clone());

		drop(old);
		kio::clock::timeout(timeout, pinned.closed())
			.await
			.expect("a pinned source reports its broadcast closing");
		assert!(
			kio::clock::timeout(timeout, source.closed()).await.is_err(),
			"the identity that took the path over still serves"
		);
		let next = source.broadcast();
		assert_eq!(next.info().identity.as_ref(), Some(&new.identity()));

		let _third = origin.route("live", Default::default()).unwrap();
		settle().await;
		drop(new);
		kio::clock::timeout(timeout, source.closed())
			.await
			.expect("the identity it followed onto ended");
		assert!(
			source.broadcast().is_clone(&next),
			"the identity it followed onto is held"
		);
	}

	/// A close wait follows the pin another reader moves, so it ends with the identity the
	/// source moved onto rather than the one it left, which may stay open.
	#[tokio::test(start_paused = true)]
	async fn a_close_wait_follows_a_pin_another_reader_moves() {
		let timeout = std::time::Duration::from_secs(5);
		let origin = produce_origin();
		let _old = origin.route("live", Default::default()).unwrap();
		settle().await;
		let consumer = origin.consume();
		let first = consumer.request("live", None).await.unwrap();
		let new = origin.route("live", Default::default()).unwrap();
		let late = new.broadcast().create_track("late", None).unwrap();
		settle().await;

		let source = Source::new(consumer, first.clone());
		// The read's lookup on the broadcast it leaves starts before the wait, so only the move
		// can wake it.
		let mut read = source.request_catalog().subscribe("late", None);
		assert!(futures::poll!(&mut read).is_pending());
		let closed = tokio::spawn({
			let source = source.clone();
			async move { source.closed().await }
		});
		settle().await;
		assert!(!closed.is_finished());
		let (broadcast, _track) = read.await.unwrap();
		assert!(!broadcast.is_clone(&first), "the read moved the pin");

		drop(late);
		drop(new);
		kio::clock::timeout(timeout, closed)
			.await
			.expect("the wait ends with the identity the pin moved onto")
			.unwrap();
		assert!(!first.is_closed(), "the identity it left still serves");
	}

	/// Settling holds the catalog broadcast for good, so a track failing on it no longer moves it
	/// onto the identity that took its path over.
	#[tokio::test(start_paused = true)]
	async fn a_settled_source_keeps_its_broadcast() {
		let origin = produce_origin();
		let _old = origin.route("live", Default::default()).unwrap();
		settle().await;
		let consumer = origin.consume();
		let first = consumer.request("live", None).await.unwrap();
		let new = origin.route("live", Default::default()).unwrap();
		let _late = new.broadcast().create_track("late", None).unwrap();
		settle().await;

		let source = Source::new(consumer, first.clone());
		assert!(source.settle().is_clone(&first));
		assert!(source.subscribe_track(None, "late").await.is_err());
		assert!(source.broadcast().is_clone(&first));
	}

	/// A sibling reference stays on the broadcast it first resolved too.
	#[tokio::test(start_paused = true)]
	async fn a_source_keeps_the_sibling_it_resolved() {
		let origin = produce_origin();
		let _catalog = origin.route("a/pub", Default::default()).unwrap();
		let old = origin.route("a/source", Default::default()).unwrap();
		let _video = old.broadcast().create_track("video", None).unwrap();
		settle().await;
		let source = resolved(&origin, "a/pub").await;
		let sibling = Relative::new("./source").unwrap();
		let first = source.resolve(Some(&sibling)).await.expect("the sibling resolves");
		source
			.subscribe_track(Some(&sibling), "video")
			.await
			.expect("the sibling's track answers");

		let new = origin.route("a/source", Default::default()).unwrap();
		let _late = new.broadcast().create_track("late", None).unwrap();
		settle().await;
		assert!(source.resolve(Some(&sibling)).await.unwrap().is_clone(&first));
		assert!(
			source.subscribe_track(Some(&sibling), "late").await.is_err(),
			"the replacement's track is never read"
		);
		let bound = source.bind(Some(&sibling)).unwrap().broadcast().await.unwrap();
		assert!(bound.is_clone(&first), "a binding honors the pin too");
	}

	/// Every self-reference serves the broadcast the source was built from, even once it
	/// ended and a replacement took the path.
	#[tokio::test(start_paused = true)]
	async fn self_references_keep_the_catalog_broadcast_after_replacement() {
		let origin = produce_origin();
		let old = origin.route("a/live", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "a/live").await;
		drop(old);
		let _replacement = origin.route("a/live", Default::default()).unwrap();
		settle().await;

		for reference in [None, Some(""), Some("live"), Some("./live"), Some("../a/live")] {
			let rel = reference.map(|rel| Relative::new(rel).unwrap());
			let bound = source.bind(rel.as_ref()).unwrap().broadcast().await.unwrap();
			assert!(
				bound.is_closed(),
				"{reference:?} must keep the original catalog broadcast"
			);
		}
	}

	#[tokio::test]
	async fn no_override_targets_catalog_broadcast() {
		let origin = produce_origin();
		let _producer = origin.route("a/pub", moq_net::origin::RouteOptions::default()).unwrap();
		settle().await;

		let source = resolved(&origin, "a/pub").await;

		// No reference and an empty reference both resolve to the catalog broadcast.
		source
			.bind(None)
			.expect("no reference is always resolvable")
			.broadcast()
			.await
			.expect("catalog broadcast should resolve");
		let empty = Relative::empty();
		source
			.bind(Some(&empty))
			.expect("empty reference is always resolvable")
			.broadcast()
			.await
			.expect("empty reference should resolve to the catalog broadcast");
	}

	#[tokio::test]
	async fn subscribe_track_resolves_catalog_broadcast() {
		let origin = produce_origin();
		let producer = origin.route("a/pub", moq_net::origin::RouteOptions::default()).unwrap();
		// The track must exist for the subscription to resolve (SUBSCRIBE_OK).
		let _video = producer.broadcast().create_track("video", None).unwrap();
		settle().await;

		let source = resolved(&origin, "a/pub").await;
		source
			.subscribe_track(None, "video")
			.await
			.expect("catalog track should resolve");
	}

	#[tokio::test]
	async fn self_reference_targets_catalog_broadcast() {
		let origin = produce_origin();
		let producer = origin.route("a/pub", moq_net::origin::RouteOptions::default()).unwrap();
		let _video = producer.broadcast().create_track("video", None).unwrap();
		settle().await;

		let source = resolved(&origin, "a/pub").await;

		// Names the catalog within its own parent.
		let rel = Relative::new("./pub").unwrap();
		source
			.subscribe_track(Some(&rel), "video")
			.await
			.expect("self-reference should resolve to the catalog broadcast");
	}

	#[tokio::test]
	async fn escaping_reference_is_rejected() {
		let origin = produce_origin();

		let catalog = origin.route("a/pub", moq_net::origin::RouteOptions::default()).unwrap();
		let _catalog_video = catalog.broadcast().create_track("video", None).unwrap();

		// The broadcast an escaping reference would land on if it clamped at the root.
		let clamped = origin
			.route("elsewhere", moq_net::origin::RouteOptions::default())
			.unwrap();
		let _clamped_video = clamped.broadcast().create_track("video", None).unwrap();
		settle().await;

		let source = resolved(&origin, "a/pub").await;

		// A reference resolves against the catalog's parent (`a`), so a second `..` walks
		// above the root. A lone `..` stops at the root, which still names a broadcast, so
		// it is not in this set.
		for reference in ["../../elsewhere", "../..", "../../.."] {
			let rel = Relative::new(reference).unwrap();
			assert!(
				source.resolve_reference(Some(&rel)).is_none(),
				"{reference} should escape"
			);
			assert!(source.bind(Some(&rel)).is_err(), "{reference} should be rejected");

			// Neither `elsewhere` nor the catalog broadcast answers it: the rendition names
			// no broadcast at all.
			match source.resolve(Some(&rel)).await {
				Err(crate::Error::EscapingBroadcast(_)) => {}
				Err(err) => panic!("{reference} failed with the wrong error: {err:?}"),
				Ok(_) => panic!("{reference} should not resolve to any broadcast"),
			}
			match source.subscribe_track(Some(&rel), "video").await {
				Err(crate::Error::EscapingBroadcast(_)) => {}
				Err(err) => panic!("{reference} failed with the wrong error: {err:?}"),
				Ok(_) => panic!("{reference} should not resolve to any broadcast"),
			}
		}
	}

	/// A source over a broadcast created at `a/pub`, built without awaiting the origin.
	fn created(origin: &moq_net::origin::Producer) -> Source {
		let broadcast = origin
			.route("a/pub", moq_net::origin::RouteOptions::hidden())
			.unwrap()
			.broadcast()
			.consume();
		Source::new(origin.consume(), broadcast)
	}

	#[test]
	fn escaping_rendition_is_removed_while_valid_sibling_remains() {
		let origin = produce_origin();
		let source = created(&origin);
		let mut escaped = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1e,
			in_band: false,
		});
		escaped.broadcast = Some(Relative::new("../../source").unwrap());
		let mut sibling = escaped.clone();
		sibling.broadcast = Some(Relative::new("./source").unwrap());

		let mut catalog = hang::Catalog::<()>::default();
		catalog.video.renditions.insert("escaped".to_string(), escaped);
		catalog.video.renditions.insert("sibling".to_string(), sibling);
		source.retain_selectable(&mut catalog);

		assert!(!catalog.video.renditions.contains_key("escaped"));
		assert!(catalog.video.renditions.contains_key("sibling"));
	}

	/// A disabled rendition is never selected, while its enabled sibling is.
	#[test]
	fn disabled_rendition_is_removed_while_enabled_sibling_remains() {
		let origin = produce_origin();
		let source = created(&origin);
		let enabled = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0,
			level: 0x1e,
			in_band: false,
		});
		let mut disabled = enabled.clone();
		disabled.enabled = false;
		let mut muted = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
		muted.enabled = false;

		let mut catalog = hang::Catalog::<()>::default();
		catalog.video.renditions.insert("disabled".to_string(), disabled);
		catalog.video.renditions.insert("enabled".to_string(), enabled);
		catalog.audio.renditions.insert("muted".to_string(), muted);
		source.retain_selectable(&mut catalog);

		assert_eq!(catalog.video.renditions.keys().collect::<Vec<_>>(), vec!["enabled"]);
		assert!(catalog.audio.renditions.is_empty());
	}

	/// The filter covers every section carrying renditions, not just the media ones. Text
	/// is the section that only exists on one side of the containment check by default, so
	/// it is the one that silently goes unchecked when the two sides drift.
	#[test]
	fn escaping_text_rendition_is_removed() {
		let origin = produce_origin();
		let source = created(&origin);

		let mut escaped = hang::catalog::TextConfig::new(hang::catalog::TextFormat::Vtt);
		escaped.broadcast = Some(Relative::new("../../source").unwrap());
		let mut sibling = escaped.clone();
		sibling.broadcast = Some(Relative::new("./source").unwrap());

		let mut catalog = hang::Catalog::<()>::default();
		catalog.text.renditions.insert("escaped".to_string(), escaped);
		catalog.text.renditions.insert("sibling".to_string(), sibling);
		source.retain_selectable(&mut catalog);

		assert!(!catalog.text.renditions.contains_key("escaped"));
		assert!(catalog.text.renditions.contains_key("sibling"));
	}

	#[tokio::test]
	async fn subscribe_track_resolves_referenced_broadcast() {
		let origin = produce_origin();

		let _catalog = origin.route("a/pub", moq_net::origin::RouteOptions::default()).unwrap();

		let referenced = origin
			.route("a/source", moq_net::origin::RouteOptions::default())
			.unwrap();
		let _video = referenced.broadcast().create_track("video", None).unwrap();
		settle().await;

		let source = resolved(&origin, "a/pub").await;

		// The reference resolves to `a/source`, whose "video" track answers the subscribe.
		let rel = Relative::new("./source").unwrap();
		source
			.subscribe_track(Some(&rel), "video")
			.await
			.expect("referenced track should resolve");
	}

	/// A reference outside the origin's scope names its path once, however often it is read.
	#[tokio::test]
	#[tracing_test::traced_test]
	async fn a_refused_reference_logs_its_path() {
		let origin = produce_origin();
		let _live = origin.route("room/live", Default::default()).unwrap();
		let _source = origin.route("source", Default::default()).unwrap();
		let live = resolved(&origin, "room/live").await.broadcast();
		let scope = moq_net::Prefixes::from("room".parse::<moq_net::Prefix>().unwrap());
		let source = Source::new(origin.consume().scope("", &scope).unwrap(), live);

		let binding = source.bind(Some(&Relative::new("../source").unwrap())).unwrap();
		for _ in 0..2 {
			assert!(matches!(
				binding.broadcast().await,
				Err(crate::Error::Moq(moq_net::Error::Stream(
					moq_net::StreamError::Unauthorized
				)))
			));
			assert!(matches!(binding.status().await, Status::Failed(_)));
		}
		logs_assert(|lines| {
			match lines
				.iter()
				.filter(|line| line.contains("reference refused"))
				.collect::<Vec<_>>()[..]
			{
				[line] if line.contains("WARN") && line.contains("path=source") => Ok(()),
				ref lines => Err(format!("{lines:?}")),
			}
		});
	}

	/// A relay leaves a path outside the session's grant unannounced rather than refusing it, so a
	/// reference nothing serves names its path once, and resolves if it is announced after all.
	#[tokio::test]
	#[tracing_test::traced_test]
	async fn an_unannounced_reference_logs_its_path() {
		let origin = produce_origin();
		let _live = origin.route("room/live", Default::default()).unwrap();
		let live = resolved(&origin, "room/live").await;
		let rel = Relative::new("../source").unwrap();

		let binding = live.bind(Some(&rel)).unwrap();
		let mut follow = live.follow(Some(&rel)).unwrap();
		for _ in 0..3 {
			assert!(binding.poll_broadcast(&kio::Waiter::noop()).is_pending());
			assert!(follow.poll_next(&kio::Waiter::noop()).is_pending());
			settle().await;
		}
		assert!(matches!(binding.status().await, Status::Unannounced));
		logs_assert(|lines| {
			let named =
				|line: &&&str| line.contains("WARN") && line.contains("not announced") && line.contains("path=source");
			match lines.iter().filter(named).count() {
				2 => Ok(()),
				count => Err(format!("{count} lines for one binding and one follower")),
			}
		});

		let _source = origin.route("source", Default::default()).unwrap();
		binding.broadcast().await.unwrap();
		assert!(follow.next().await.unwrap().is_some());
		assert!(matches!(binding.status().await, Status::Resolved(_)));
	}

	#[tokio::test]
	async fn dot_resolves_output_parent() {
		let origin = produce_origin();

		let _catalog = origin
			.route("a/source/transcode", moq_net::origin::RouteOptions::default())
			.unwrap();

		let referenced = origin
			.route("a/source", moq_net::origin::RouteOptions::default())
			.unwrap();
		let _video = referenced.broadcast().create_track("video", None).unwrap();
		settle().await;

		let source = resolved(&origin, "a/source/transcode").await;
		let rel = Relative::new(".").unwrap();
		source
			.subscribe_track(Some(&rel), "video")
			.await
			.expect("dot should resolve to the catalog broadcast's parent");
	}

	#[tokio::test]
	async fn dot_resolves_one_segment_catalog_to_root() {
		let origin = produce_origin();

		let _catalog = origin.route("top", moq_net::origin::RouteOptions::default()).unwrap();

		let root = origin.route("", moq_net::origin::RouteOptions::default()).unwrap();
		let _video = root.broadcast().create_track("video", None).unwrap();
		settle().await;

		let source = resolved(&origin, "top").await;
		let rel = Relative::new(".").unwrap();
		source
			.subscribe_track(Some(&rel), "video")
			.await
			.expect("dot should resolve to the empty root broadcast");
	}

	/// A pending open whose old broadcast stays online without answering wakes and reopens on the
	/// replacement as soon as a concurrent reader moves the shared pin.
	#[tokio::test(start_paused = true)]
	async fn a_pending_open_wakes_when_another_reader_moves_the_pin() {
		let timeout = std::time::Duration::from_secs(5);
		let origin = produce_origin();
		let old = origin.route("live", Default::default()).unwrap();
		let mut requests = old.broadcast().requests();
		settle().await;
		let consumer = origin.consume();
		let first = consumer.request("live", None).await.unwrap();
		let new = origin.route("live", Default::default()).unwrap();
		let _slow_new = new.broadcast().create_track("slow", None).unwrap();
		let _fast_new = new.broadcast().create_track("fast", None).unwrap();
		settle().await;

		let source = Source::new(consumer, first);
		let binding = source.bind(None).unwrap();

		// Reader 1 opens "slow" on `old`, whose handler stays online and never answers it.
		let slow_task = {
			let binding = binding.clone();
			tokio::spawn(async move { binding.subscribe("slow", None).await })
		};
		let _unanswered_slow = kio::clock::timeout(timeout, requests.requested_track())
			.await
			.expect("old receives slow request")
			.unwrap();

		// Reader 2 opens "fast"; `old`'s handler rejects it, moving the shared pin onto `new`.
		let fast_task = {
			let binding = binding.clone();
			tokio::spawn(async move { binding.subscribe("fast", None).await })
		};
		let fast_req = kio::clock::timeout(timeout, requests.requested_track())
			.await
			.expect("old receives fast request")
			.unwrap();
		fast_req.reject(moq_net::Error::Stream(moq_net::StreamError::Unroutable));

		let (fast_broadcast, _) = kio::clock::timeout(timeout, fast_task)
			.await
			.expect("fast resolves")
			.unwrap()
			.expect("fast succeeds on replacement");
		assert_eq!(fast_broadcast.info().identity, Some(new.identity().clone()));

		// Reader 1 wakes from `old` even though `_unanswered_slow` is still open and unanswered.
		let (slow_broadcast, _) = kio::clock::timeout(timeout, slow_task)
			.await
			.expect("slow wakes when the pin moves")
			.unwrap()
			.expect("slow succeeds on replacement");
		assert_eq!(slow_broadcast.info().identity, Some(new.identity().clone()));
	}

	/// A failed open whose re-ask finds no replacement reports its error without settling a
	/// provisional pin, so a later open can still follow when a replacement identity takes over
	/// (for example after an unsupported feature error that never woke a cold claim).
	#[tokio::test(start_paused = true)]
	async fn a_failed_open_without_a_replacement_leaves_the_pin_provisional() {
		let origin = produce_origin();
		let _old = origin.route("live", Default::default()).unwrap();
		settle().await;
		let source = resolved(&origin, "live").await;
		let first = source.broadcast();

		assert!(
			source.subscribe_track(None, "missing").await.is_err(),
			"missing track fails immediately on the current identity"
		);
		assert!(source.broadcast().is_clone(&first));

		let new = origin.route("live", Default::default()).unwrap();
		let _video = new.broadcast().create_track("video", None).unwrap();
		settle().await;

		let (broadcast, _) = source
			.bind(None)
			.unwrap()
			.subscribe("video", None)
			.await
			.expect("pin remained provisional and followed the replacement");
		assert_eq!(broadcast.info().identity, Some(new.identity().clone()));
	}
}
