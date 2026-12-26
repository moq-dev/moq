//! The `kixel-00-wip` link: one connection between two nodes, multiplexing services.
//!
//! A link carries byte streams, datagrams, and MoQ side by side over any
//! [`poll::Session`](crate::transport::poll::Session), each as a [`Service`] with its own streams
//! and its own claims, routed by its own [`route::Node`](crate::route::Node). The two ends
//! are peers: either presents a [`Credential`], grants the other what it earns, and opens
//! streams for any service at once, before hearing from the other.
//!
//! The dialing end calls [`connect`]. The accepting end reads the client's SETUP with an
//! [`Accept`], then answers its [`Request`]. Both get a [`Link`], which they hold to keep it
//! open, and a [`Driver`], which they poll to run it.
//!
//! Each end supplies its credential over a session whose handshake is done, so it can tie one
//! to the connection it is for: to the host, path, and server certificate its transport
//! exposes. What it signs is up to whoever makes and checks it. A browser exposes no
//! certificate, and a server on raw QUIC learns the path only from the client's SETUP
//! ([`Request::path`]), which nothing vouches for but the credential itself.

use std::{
	collections::{BTreeMap, BTreeSet},
	sync::Arc,
	task::{Poll, ready},
	time::Duration,
};

use bytes::Bytes;

use crate::{
	NodeId, Rate,
	auth::Grant,
	clock::Instant,
	goaway::{self, Goaway},
	route::Metric,
	transport::{Address, poll::Session},
	wire,
};

mod answer;
mod auth;
mod dispatch;
mod driver;
mod error;
mod heard;
mod plane;
mod probe;
mod rooted;
mod service;
mod stream;
mod transport;
mod work;

pub use crate::wire::ProbeLevel;
pub use auth::{Auth, Issued, Presented};
pub use driver::Driver;
pub use error::{CloseCode, Error, Refusal, ResetCode, Verdict};
pub use probe::Report;
pub use service::{Attach, Attached, Keeper, Mount, OpenBi, OpenUni, Service, Takes};
pub use transport::{Transport, TransportError};
pub use work::{Work, Working};

pub(crate) use service::Weak;
pub(crate) use stream::{Ended, Recv};

use error::violation;
use service::Lane;

/// The services a link runs.
type Lanes<S> = BTreeMap<Service, Arc<Lane<S>>>;

/// Opaque bytes that say who an end is: a token, a signed certificate, or anything else its
/// peer knows how to check.
///
/// Its `Debug` shows only the length, so a dumped config never leaks it.
#[derive(Clone, PartialEq, Eq)]
pub struct Credential(Bytes);

impl Credential {
	/// The most bytes one holds, which leaves room for the rest of the SETUP carrying it.
	pub const MAX_LEN: usize = 48 * 1024;

	/// Wrap `bytes`, which must not be empty or longer than [`Self::MAX_LEN`].
	pub fn new(bytes: impl Into<Bytes>) -> Result<Self, Error> {
		let bytes = bytes.into();
		match bytes.len() {
			0 => Err(Error::Invalid("an empty credential")),
			len if len > Self::MAX_LEN => Err(Error::Invalid("a credential past 48 KiB")),
			_ => Ok(Self(bytes)),
		}
	}

	/// The bytes themselves.
	pub fn as_bytes(&self) -> &Bytes {
		&self.0
	}
}

impl std::fmt::Debug for Credential {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Credential(<{} bytes>)", self.0.len())
	}
}

/// What of `path` a log may show: its query may carry a token.
fn without_query(path: &str) -> &str {
	path.split('?').next().unwrap_or_default()
}

/// Bounds on what one peer can make a link hold, where the transport does not already.
///
/// A peer past one loses the link. Streams are bounded by the transport's own credit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// Routes and claims the peer may have live, across every service. A claim this end tells the
	/// peer above several of the prefixes it asks for counts once for each.
	pub claims: usize,
	/// Bytes of path and Identity those claims may name in all.
	pub claim_bytes: usize,
	/// Credentials the peer may have presented at once, beyond the one in its SETUP.
	pub credentials: usize,
	/// How long the peer has to send its SETUP, and to read what a Route Stream holds for it.
	pub patience: Duration,
}

impl Default for Limits {
	/// Enough for a relay mesh carrying a large network; lower them for untrusted peers.
	fn default() -> Self {
		Self {
			claims: 100_000,
			claim_bytes: 16 << 20,
			credentials: 16,
			patience: Duration::from_secs(10),
		}
	}
}

/// How one end runs a link.
#[derive(Clone)]
#[non_exhaustive]
pub struct Config {
	/// The node this end forwards as, which must be how the router of every attached service
	/// names itself. `None` for an end that never forwards, which exchanges claims alone.
	pub node: Option<NodeId>,
	/// The path to dial, and any query. Only a client may name one, over a transport with no
	/// request URI.
	pub path: Option<String>,
	/// What the peer adds to the cost of everything it learns over the link, at least 1.
	pub cost: Metric,
	/// The most anything learned over the link ranks at, before cost: the lower of the two ends'.
	pub priority: i8,
	/// Who this end is.
	pub credential: Option<Credential>,
	/// What the peer may do. `None` until [`Link::grant`] decides, from the credential in its
	/// SETUP: what it opens for a service waits until then.
	pub grant: Option<Grant>,
	/// The services to run.
	pub services: BTreeMap<Service, Attach>,
	/// Bounds on what the peer can make this end hold.
	pub limits: Limits,
	/// The software this end runs, as space-separated `name/version` product tokens, outermost
	/// first: at least one byte and at most 1,024. `None` says nothing of it.
	pub implementation: Option<String>,
}

impl std::fmt::Debug for Config {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Config")
			.field("node", &self.node)
			.field("path", &self.path.as_deref().map(without_query))
			.field("cost", &self.cost)
			.field("priority", &self.priority)
			.field("credential", &self.credential)
			.field("grant", &self.grant)
			.field("services", &self.services)
			.field("limits", &self.limits)
			.field("implementation", &self.implementation)
			.finish()
	}
}

impl Default for Config {
	fn default() -> Self {
		Self {
			node: None,
			path: None,
			cost: 1,
			priority: 0,
			credential: None,
			grant: None,
			services: BTreeMap::new(),
			limits: Limits::default(),
			implementation: None,
		}
	}
}

impl Config {
	/// No services, no credential, and nothing granted yet.
	pub fn new() -> Self {
		Self::default()
	}

	/// Forward as `node`.
	pub fn with_node(mut self, node: NodeId) -> Self {
		self.node = Some(node);
		self
	}

	/// Dial `path`.
	pub fn with_path(mut self, path: impl Into<String>) -> Self {
		self.path = Some(path.into());
		self
	}

	/// Have the peer add `cost` to everything it learns over the link.
	pub fn with_cost(mut self, cost: Metric) -> Self {
		self.cost = cost;
		self
	}

	/// Rank everything learned over the link at `priority` or lower.
	pub fn with_priority(mut self, priority: i8) -> Self {
		self.priority = priority;
		self
	}

	/// Present `credential` to the peer.
	pub fn with_credential(mut self, credential: Credential) -> Self {
		self.credential = Some(credential);
		self
	}

	/// Grant the peer `grant` from the start.
	pub fn with_grant(mut self, grant: Grant) -> Self {
		self.grant = Some(grant);
		self
	}

	/// Run `service` as `attach` says.
	pub fn with_service(mut self, service: Service, attach: Attach) -> Self {
		self.services.insert(service, attach);
		self
	}

	/// Hold no more than `limits` for the peer.
	pub fn with_limits(mut self, limits: Limits) -> Self {
		self.limits = limits;
		self
	}

	/// Tell the peer this end runs `implementation`, or nothing if it is empty.
	pub fn with_implementation(mut self, implementation: impl Into<String>) -> Self {
		self.implementation = Some(implementation.into()).filter(|implementation| !implementation.is_empty());
		self
	}

	fn check(&self, client: bool, session: &impl Session) -> Result<(), Error> {
		if self.cost == 0 || self.cost > crate::route::MAX_COST {
			return Err(Error::Invalid("a link cost of 0, or past 2^62-1"));
		}
		match &self.path {
			Some(_) if !client || session.address() != Address::Setup => {
				return Err(Error::Invalid("a path where the transport or the client names it"));
			}
			Some(path) if path.len() > MAX_PATH || !wire::valid_target(path) => {
				return Err(Error::Invalid("a path that is no request target"));
			}
			_ => {}
		}
		if (self.implementation.as_deref()).is_some_and(|implementation| !wire::valid_implementation(implementation)) {
			return Err(Error::Invalid("an implementation that is empty or past 1,024 bytes"));
		}
		if self.services.contains_key(&Service::Datagram) && session.max_datagram_size() == 0 {
			return Err(Error::Invalid(
				"the datagram service over a transport that carries none",
			));
		}
		for attach in self.services.values() {
			service::check_watch(&attach.watch)?;
			rooted::join(&attach.root, &attach.watch)?;
			if self
				.node
				.is_some_and(|node| attach.node.me() != crate::route::NodeName::new(node))
			{
				return Err(Error::Invalid("a service's router names itself as another node"));
			}
		}
		Ok(())
	}

	fn setup(&self, session: &impl Session) -> wire::Setup {
		wire::Setup {
			node: self.node,
			path: self.path.clone(),
			cost: self.cost,
			priority: self.priority,
			credential: self.credential.as_ref().map(|credential| credential.0.clone()),
			services: self.services.keys().copied().collect(),
			probe: match session.probe() {
				Some(_) => wire::ProbeLevel::Increase,
				None => wire::ProbeLevel::Report,
			},
			implementation: self.implementation.clone(),
		}
	}
}

/// The most bytes of path a client's SETUP carries.
const MAX_PATH: usize = 8192;

/// What the peer's SETUP said of it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Peer {
	/// The node it says it forwards as, which nothing proves. `None` for one that never does.
	pub node: Option<NodeId>,
	/// Who it says it is.
	pub credential: Option<Credential>,
	/// What this end adds to the cost of everything it learns over the link.
	pub cost: Metric,
	/// The most anything over the link ranks at, as far as the peer says.
	pub priority: i8,
	/// The services it runs.
	pub services: BTreeSet<Service>,
	/// How it answers a [`Link::probe`].
	pub probe: ProbeLevel,
	/// The software it says it runs, as space-separated `name/version` product tokens. `None` for
	/// one that says nothing of it.
	pub implementation: Option<String>,
}

impl Peer {
	fn new(setup: &wire::Setup) -> Self {
		Self {
			node: setup.node,
			credential: setup.credential.clone().map(Credential),
			cost: setup.cost,
			priority: setup.priority,
			services: setup.services.clone(),
			probe: setup.probe,
			implementation: setup.implementation.clone(),
		}
	}
}

/// Everything a link's handles and driver share that changes, behind one lock.
struct State {
	/// Bumped by whatever the driver has to act on.
	revision: u64,
	peer: Option<Peer>,
	auth: auth::State,
	probe: probe::State,
	/// What a handle asked the link to close with.
	closing: Option<(CloseCode, String)>,
	closed: Option<Error>,
}

impl State {
	/// Ask the driver to close the link, unless something already did.
	fn end(&mut self, code: CloseCode, reason: &str) {
		if self.closing.is_none() && self.closed.is_none() {
			self.closing = Some((code, reason.to_owned()));
			self.revision += 1;
		}
	}

	/// Decide what the peer's credential `id` earns.
	fn decide(&mut self, id: u64, verdict: Verdict) {
		if self.auth.decide(id, verdict) {
			self.revision += 1;
		}
	}

	/// Whether the link closed cleanly and no handle had asked for it, so the peer did.
	fn left(&self) -> bool {
		let clean = |err: &Error| matches!(err, Error::Closed { code, .. } if *code == CloseCode::NO_ERROR);
		self.closing.is_none() && self.closed.as_ref().is_some_and(clean)
	}
}

/// A link, as its handles share it.
struct Alive<S: Session> {
	session: Arc<S>,
	tag: u64,
	/// This end dialed it.
	dialed: bool,
	node: Option<NodeId>,
	control: Control,
	lanes: Lanes<S>,
	work: Work,
}

impl<S: Session> Alive<S> {
	/// Why the link closed, once it has.
	fn closed(&self) -> Option<Error> {
		self.control.state.read().closed.clone()
	}

	/// Ready once the connection closed, whose reason the link then knows: a service may hear of it
	/// before the link's driver does, and whatever lets go of the link in answer decides nothing.
	fn poll_gone(&self, waiter: &kio::Waiter) -> Poll<()> {
		let err = ready!(self.session.poll_closed(waiter));
		let mut state = self.control.state.lock();
		if state.closed.is_none() {
			state.closed = Some(Error::transport(&err));
		}
		Poll::Ready(())
	}

	/// Close the link for a service of it, or as its last handle drops, unless something already did.
	fn close(&self, code: CloseCode, reason: &str) {
		if self.poll_gone(&kio::Waiter::noop()).is_pending() {
			self.control.close(code, reason);
		}
	}

	/// Whether what the peer sends reaches the services: it sent its SETUP, and the grant that
	/// earns it is decided.
	fn open(&self) -> bool {
		let state = self.control.state.read();
		state.peer.is_some() && state.auth.decided()
	}
}

/// Keeps a link open. The last to drop closes it.
struct Held<S: Session>(Arc<Alive<S>>);

impl<S: Session> Drop for Held<S> {
	fn drop(&mut self) {
		self.0.close(CloseCode::NO_ERROR, "");
	}
}

/// Decides on a link without its transport, and without keeping it open.
///
/// It is `Send` whatever the transport is, so a link pinned to one thread can be authorized and
/// closed from another. Clones share the link.
#[derive(Clone)]
pub struct Control {
	state: kio::Shared<State>,
	goaway: Arc<goaway::Handle>,
	requests: kio::Queue<Auth>,
}

impl std::fmt::Debug for Control {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Control").finish_non_exhaustive()
	}
}

impl Control {
	/// Poll the shared state, failing once the link closed.
	fn poll_state<T>(&self, waiter: &kio::Waiter, mut read: impl FnMut(&State) -> Option<T>) -> Poll<Result<T, Error>> {
		let mut found = None;
		let state = ready!(self.state.poll(waiter, |state| {
			found = read(state);
			match found.is_some() || state.closed.is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		}));
		let closed = state.closed.clone();
		drop(state);
		Poll::Ready(found.ok_or_else(|| closed.unwrap_or(Error::Cancelled)))
	}

	fn decide(&self, verdict: Verdict) {
		self.state.lock().decide(auth::CONNECTION, verdict);
	}

	/// See [`Link::grant`].
	pub fn grant(&self, grant: Grant) {
		self.decide(Verdict::Granted(grant));
	}

	/// See [`Link::refuse`].
	pub fn refuse(&self, refusal: Refusal) {
		self.decide(Verdict::Refused(refusal));
	}

	/// See [`Link::present`].
	pub fn present(&self, credential: Credential) -> Presented {
		let mut state = self.state.lock();
		let id = state.auth.present(Some(credential));
		state.revision += 1;
		drop(state);
		Presented::new(self.state.clone(), id)
	}

	/// See [`Link::poll_auth`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_auth(&self, waiter: &kio::Waiter) -> Poll<Result<Auth, Error>> {
		(self.requests.poll_pop(waiter))
			.map(|auth| auth.map_err(|_| self.state.read().closed.clone().unwrap_or(Error::Cancelled)))
	}

	/// See [`Link::goaway`].
	pub fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
		Ok(self.goaway.send(goaway)?)
	}

	/// See [`Link::leave`].
	pub fn leave(&self) {
		self.goaway.leave();
	}

	/// See [`Link::draining`].
	pub fn draining(&self) -> goaway::Consumer {
		self.goaway.consumer()
	}

	/// Close the link at once, unless something already did.
	pub fn close(&self, code: CloseCode, reason: &str) {
		self.state.lock().end(code, reason);
	}

	/// See [`Link::poll_closed`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Error> {
		self.poll_state(waiter, |_| None::<std::convert::Infallible>)
			.map(|closed| match closed {
				Err(err) => err,
				Ok(never) => match never {},
			})
	}
}

/// One end of a running link.
///
/// Clones share it, and the link closes once every clone and every [`Attached`] service of it
/// is gone, but for those [`Self::downgrade`] made.
pub struct Link<S: Session> {
	alive: Arc<Alive<S>>,
	/// `None` for a handle that does not keep the link open.
	held: Option<Arc<Held<S>>>,
}

impl<S: Session> Clone for Link<S> {
	fn clone(&self) -> Self {
		Self {
			alive: self.alive.clone(),
			held: self.held.clone(),
		}
	}
}

impl<S: Session> std::fmt::Debug for Link<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Link").finish_non_exhaustive()
	}
}

impl<S: Session> Link<S> {
	fn new(alive: Alive<S>) -> Self {
		let alive = Arc::new(alive);
		Self {
			held: Some(Arc::new(Held(alive.clone()))),
			alive,
		}
	}

	/// The same link through a handle that does not keep it open, nor do its clones and services:
	/// for whoever runs a service for as long as the link lasts.
	pub fn downgrade(&self) -> Self {
		Self {
			alive: self.alive.clone(),
			held: None,
		}
	}

	/// The transport beneath.
	pub fn session(&self) -> &S {
		&self.alive.session
	}

	/// Whether this end is the client, which dialed the link.
	pub fn dialed(&self) -> bool {
		self.alive.dialed
	}

	/// The node this end forwards as, as its SETUP says.
	pub fn node(&self) -> Option<NodeId> {
		self.alive.node
	}

	/// `service` on this link, if [`Config::services`] attached it.
	pub fn service(&self, service: Service) -> Option<Attached<S>> {
		Some(Attached {
			alive: self.alive.clone(),
			held: self.held.clone(),
			lane: self.alive.lanes.get(&service)?.clone(),
		})
	}

	/// What its services have under way, which closing the link would cut. Each counts its own here.
	pub fn work(&self) -> &Work {
		&self.alive.work
	}

	/// The link without its transport, for whoever decides on it elsewhere.
	pub fn control(&self) -> Control {
		self.alive.control.clone()
	}

	/// What the peer says it is, once its SETUP arrives.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_peer(&self, waiter: &kio::Waiter) -> Poll<Result<Peer, Error>> {
		self.alive.control.poll_state(waiter, |state| state.peer.clone())
	}

	/// Grant the peer what the credential in its SETUP earns, replacing what it was granted
	/// for it before.
	///
	/// A grant that shrinks takes claims it no longer covers back at once. Two ends that
	/// exchange routes grant each other the whole tree, so shrinking such a grant closes the
	/// link.
	///
	/// Does nothing once the credential was [refused](Self::refuse) or its grant expired, which
	/// the peer takes as final: it [presents](Self::present) a fresh one instead.
	pub fn grant(&self, grant: Grant) {
		self.alive.control.grant(grant);
	}

	/// Grant the peer nothing for the credential in its SETUP, which leaves the link up for
	/// another it may [present](Self::present). [`Self::close`] turns it away instead.
	pub fn refuse(&self, refusal: Refusal) {
		self.alive.control.refuse(refusal);
	}

	/// Everything the peer may do now: the union of what each of its credentials earns.
	pub fn issued(&self) -> Grant {
		self.alive.control.state.read().auth.issued()
	}

	/// Ready once this end decided what the peer may do, whether it granted anything or not.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_decided(&self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		(self.alive.control).poll_state(waiter, |state| state.auth.decided().then_some(()))
	}

	/// What the peer may do, once that differs from `last`.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_issued_changed(&self, waiter: &kio::Waiter, last: &Grant) -> Poll<Result<Grant, Error>> {
		self.alive
			.control
			.poll_state(waiter, |state| Some(state.auth.issued()).filter(|grant| grant != last))
	}

	/// Everything this end may do now: the union of what each of its credentials earns.
	pub fn granted(&self) -> Grant {
		self.alive.control.state.read().auth.granted()
	}

	/// What this end may do, once that differs from `last`, or once the peer first answered with
	/// `last` as `None`.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_granted_changed(&self, waiter: &kio::Waiter, last: Option<&Grant>) -> Poll<Result<Grant, Error>> {
		self.alive.control.poll_state(waiter, |state| {
			let answered = state.auth.answered();
			Some(state.auth.granted()).filter(|grant| last.map_or(answered, |last| grant != last))
		})
	}

	/// Present another credential, whose grant adds to the rest until the handle drops.
	pub fn present(&self, credential: Credential) -> Presented {
		self.alive.control.present(credential)
	}

	/// The next credential the peer presents beyond the one in its SETUP.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_auth(&self, waiter: &kio::Waiter) -> Poll<Result<Auth, Error>> {
		self.alive.control.poll_auth(waiter)
	}

	/// Tell the peer to move elsewhere: both ends rank what goes over this link below everything
	/// else, as [`Self::leave`] does. Only a server may name where.
	pub fn goaway(&self, goaway: Goaway) -> Result<(), Error> {
		self.alive.control.goaway(goaway)
	}

	/// Leave the link for another to the same peer: both ends rank what goes over it below
	/// everything else, so it empties. Unlike [`Self::goaway`], it does not ask the peer to move.
	pub fn leave(&self) {
		self.alive.control.leave()
	}

	/// The peer's GOAWAY, once it sends one.
	pub fn draining(&self) -> goaway::Consumer {
		self.alive.control.draining()
	}

	/// Ask the peer to measure what it can send here, and to probe up to `target` if it can.
	/// `None` stops it, and forgets what it last measured.
	pub fn probe(&self, target: Option<Rate>) {
		let mut state = self.alive.control.state.lock();
		if state.probe.target != target {
			state.probe.target = target;
			if target.is_none() {
				state.probe.report = None;
			}
			state.revision += 1;
		}
	}

	/// What the peer measures, once that differs from `last`: nothing, once it refuses.
	/// Pending until [`Self::probe`] asks.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_report(&self, waiter: &kio::Waiter, last: Option<Report>) -> Poll<Result<Report, Error>> {
		self.alive.control.poll_state(waiter, |state| {
			state.probe.report.filter(|report| Some(*report) != last)
		})
	}

	/// Close the link at once.
	pub fn close(&self, code: CloseCode, reason: &str) {
		self.alive.control.close(code, reason);
	}

	/// Why the link closed, once it does.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Error> {
		self.alive.control.poll_closed(waiter)
	}
}

/// Run the client end of a link over `session`, whose handshake is done, from `now` on.
///
/// Returns at once: nothing here waits for the server, so streams opened on the link go out
/// with its SETUP.
pub fn connect<S: Session>(session: S, config: Config, now: Instant) -> Result<(Link<S>, Driver<S>), Error> {
	config.check(true, &session)?;
	let session = Arc::new(session);
	driver::start(session, config, None, dispatch::Dispatch::new(), now)
}

/// The server end of a link that has yet to hear from its client.
///
/// Dropping it closes the connection, so bound how long a client may take with a timeout.
pub struct Accept<S: Session> {
	session: Arc<S>,
	reader: Option<stream::Reader<S::RecvStream>>,
	dispatch: Option<dispatch::Dispatch<S>>,
}

impl<S: Session> Accept<S> {
	/// Run the server end of a link over `session`, whose handshake is done.
	pub fn new(session: S) -> Self {
		Self {
			session: Arc::new(session),
			reader: None,
			dispatch: Some(dispatch::Dispatch::new()),
		}
	}

	/// The client's SETUP, to answer. Ready once.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_request(&mut self, waiter: &kio::Waiter) -> Poll<Result<Request<S>, Error>> {
		let res = waiter.batch(|| self.poll_setup(waiter));
		if let Poll::Ready(Err(err)) = &res {
			self.session.close(err.code().0, &err.to_string());
		}
		res
	}

	fn poll_setup(&mut self, waiter: &kio::Waiter) -> Poll<Result<Request<S>, Error>> {
		if let Poll::Ready(err) = self.session.poll_closed(waiter) {
			return Poll::Ready(Err(Error::transport(&err)));
		}
		let Some(dispatch) = &mut self.dispatch else {
			return Poll::Pending;
		};
		// Everything else is held, for the link to sort once it knows what it runs.
		let known = |typ: u64| service::Service::of(typ).is_some() || driver::control(typ);
		while self.reader.is_none() {
			let (_, stream) = ready!(dispatch.poll(&self.session, dispatch::Gate::Setup, known, waiter))?;
			match stream {
				dispatch::Incoming::Uni(recv) => self.reader = Some(stream::Reader::new(recv)),
				stream @ dispatch::Incoming::Bi(_) => service::refuse(stream),
			}
		}
		let Some(reader) = &mut self.reader else {
			return Poll::Pending;
		};
		let setup = ready!(driver::poll_setup(reader, waiter))?;
		driver::check_setup(&setup, true, self.session.address())?;
		let Some(dispatch) = self.dispatch.take() else {
			return Poll::Pending;
		};
		Poll::Ready(Ok(Request {
			peer: Peer::new(&setup),
			parts: Some(Parts {
				session: self.session.clone(),
				setup,
				dispatch,
			}),
		}))
	}
}

impl<S: Session> Drop for Accept<S> {
	fn drop(&mut self) {
		if self.dispatch.is_some() {
			self.session.close(CloseCode::NO_ERROR.0, "");
		}
	}
}

/// What a [`Request`] hands the link it becomes.
struct Parts<S: Session> {
	session: Arc<S>,
	setup: wire::Setup,
	dispatch: dispatch::Dispatch<S>,
}

/// A client's SETUP, waiting for the server's answer. Dropping it closes the connection.
pub struct Request<S: Session> {
	peer: Peer,
	parts: Option<Parts<S>>,
}

impl<S: Session> std::fmt::Debug for Request<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Request")
			.field("peer", &self.peer)
			.field("path", &self.path().map(without_query))
			.finish_non_exhaustive()
	}
}

impl<S: Session> Request<S> {
	/// What the client says it is.
	pub fn peer(&self) -> &Peer {
		&self.peer
	}

	/// The path the client's SETUP asks for, and any query.
	///
	/// `None` when it names none: `/` over a transport with no request URI, and otherwise the
	/// URI's own, which the transport knows.
	pub fn path(&self) -> Option<&str> {
		let path = self.parts.as_ref()?.setup.path.as_deref();
		path.filter(|path| !path.is_empty())
	}

	/// Run the link as `config` says, from `now` on.
	pub fn ok(mut self, config: Config, now: Instant) -> Result<(Link<S>, Driver<S>), Error> {
		let Some(parts) = &self.parts else {
			return Err(Error::Cancelled);
		};
		// A config the caller got wrong still closes the connection, as this drops.
		config.check(false, &*parts.session)?;
		let Some(parts) = self.parts.take() else {
			return Err(Error::Cancelled);
		};
		driver::start(parts.session, config, Some(parts.setup), parts.dispatch, now)
	}

	/// Turn the client away.
	pub fn refuse(mut self, refusal: Refusal) {
		if let Some(parts) = self.parts.take() {
			parts.session.close(refusal.code.0, &refusal.reason);
		}
	}
}

impl<S: Session> Drop for Request<S> {
	fn drop(&mut self) {
		if let Some(parts) = &self.parts {
			parts.session.close(CloseCode::NO_ERROR.0, "");
		}
	}
}

/// The streams of a session, as this module names them.
pub(crate) type Reader<S> = stream::Reader<<S as Session>::RecvStream>;
type Writer<S> = stream::Writer<<S as Session>::SendStream>;

#[cfg(test)]
mod tests;
