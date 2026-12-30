//! The services a link multiplexes, each with its own streams, datagrams, and claims.

use std::{
	collections::BTreeSet,
	ops::RangeInclusive,
	sync::{Arc, Mutex, MutexGuard, PoisonError},
	task::{Poll, ready},
};

use bytes::{Buf, Bytes, BytesMut};

use super::{Alive, Error, dispatch::Incoming, rooted, stream::Reader};
use crate::{
	Path, Prefixes,
	auth::Grant,
	route::{
		self, Node,
		node::{self, Broadcast, Orphan, Output},
		relay::{Edit, NodeName},
	},
	transport::poll::{self, RecvStream as _, SendStream as _, Session},
	wire::{Decoder, Encoder, varint_size},
};

/// Datagrams a service may leave unread before new ones are dropped.
const DATAGRAMS: usize = 1024;

/// What a link carries for its application.
///
/// Each owns a range of the stream types and datagram contexts, and a routing plane of its own:
/// a claim for one service never serves another.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum Service {
	/// 1:1 byte streams, dialed by path.
	Stream,
	/// 1:1 datagram flows, dialed by path.
	Datagram,
	/// Hop-by-hop MoQ.
	Moq,
	/// MoQ Tracks pushed to one listener, by path.
	MoqPush,
}

impl Service {
	/// Every service this version of the protocol defines.
	pub const ALL: [Self; 4] = [Self::Stream, Self::Datagram, Self::Moq, Self::MoqPush];

	/// The number that names it on the wire: the first of its [`types`](Self::types).
	pub const fn id(self) -> u64 {
		*self.types().start()
	}

	/// The service `id` names.
	pub fn from_id(id: u64) -> Option<Self> {
		Self::ALL.into_iter().find(|service| service.id() == id)
	}

	/// The stream types and datagram contexts that belong to it.
	pub const fn types(self) -> RangeInclusive<u64> {
		match self {
			Self::Stream => 0x10..=0x10,
			Self::Datagram => 0x11..=0x11,
			Self::Moq => 0x20..=0x2f,
			Self::MoqPush => 0x30..=0x3f,
		}
	}

	/// The service a stream type or datagram context belongs to.
	pub(super) fn of(typ: u64) -> Option<Self> {
		Self::ALL.into_iter().find(|service| service.types().contains(&typ))
	}

	/// The paths `grant` lets its holder claim for this service.
	pub fn claims(self, grant: &Grant) -> &Prefixes {
		match self {
			Self::Stream | Self::Datagram => &grant.accept,
			Self::Moq => &grant.publish,
			Self::MoqPush => &grant.listen,
		}
	}

	/// Whether its requests name no node, so where one goes is each relay's to choose: two that
	/// exchange routes then tell each other of the claims that have no such way.
	pub(super) fn signals_reach(self) -> bool {
		match self {
			Self::Moq => true,
			Self::Stream | Self::Datagram | Self::MoqPush => false,
		}
	}

	/// The paths `grant` lets its holder request of this service.
	pub fn requests(self, grant: &Grant) -> &Prefixes {
		match self {
			Self::Stream | Self::Datagram => &grant.dial,
			Self::Moq => &grant.subscribe,
			Self::MoqPush => &grant.push,
		}
	}
}

/// How a link runs one [`Service`].
#[derive(Clone)]
#[non_exhaustive]
pub struct Attach {
	/// The service's router, which every link running it shares, and no other service: it tells
	/// claims apart by path and Identity alone.
	///
	/// The link feeds it but never fires its timers: whoever owns it does
	/// ([`Node::poll_deadline`], [`Node::timeout`]).
	pub node: Node,
	/// Where in the router's tree the peer's paths start: it names every path from there down,
	/// and its grants do too.
	pub root: Path,
	/// The link's mark: what is learned here is never told to another marked link.
	pub upstream: bool,
	/// Exchange routes with a peer that would, rather than claims alone. Routes tell of the whole
	/// tree, so this does nothing on a link that is `local` or `view_local`, starts at a `root`
	/// below the top, or has anything `excluded` or in `mounts`.
	pub routes: bool,
	/// The peer enters the network here, a client rather than a cluster peer, so it is offered no
	/// routes and none of its own are taken.
	pub local: bool,
	/// Tell the peer only what `local` links claim.
	pub view_local: bool,
	/// The prefixes to ask the peer for claims within, none inside another. A peer that
	/// exchanges routes is asked for the whole tree instead.
	pub watch: BTreeSet<Path>,
	/// Ask for claims below a segment starting with `.` too.
	pub hidden: bool,
	/// Where the peer is told of nothing, in the router's own paths. What it claims there is taken
	/// as anywhere, unless [`takes`](Self::takes) says otherwise.
	pub excluded: BTreeSet<Path>,
	/// What the peer is told of elsewhere than the router holds it, none inside another.
	pub mounts: Vec<Mount>,
	/// Whether to take a claim the peer makes at a path, by the router's own name for it, always
	/// answering the same. One it refuses serves nobody and is told to nobody. A peer that exchanges
	/// routes is not asked about: its claims come whole.
	pub takes: Option<Arc<Takes>>,
	/// Counts what the route layer does for the peer, and refuses of it.
	pub stats: Option<Arc<dyn route::Stats>>,
}

/// Says whether to take a claim at a path. See [`Attach::takes`].
pub type Takes = dyn Fn(&Path) -> bool + Send + Sync;

/// A subtree whose claims a peer is told of somewhere else. See [`Attach::mounts`].
///
/// Both paths are the router's own. Whatever else the router holds at the mount is hidden from the
/// peer, and what serves the peer resolves the names it is told.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Mount {
	/// Where the peer is told of them.
	pub at: Path,
	/// Where the router holds them.
	pub target: Path,
	/// Tell only of claims at the target itself, not beneath it.
	pub exact: bool,
}

impl Mount {
	/// Tell of what the router holds at or beneath `target` as if it were at `at`.
	pub fn new(at: Path, target: Path) -> Self {
		Self {
			at,
			target,
			exact: false,
		}
	}

	/// Whether to tell only of claims at the target itself.
	pub fn with_exact(mut self, exact: bool) -> Self {
		self.exact = exact;
		self
	}
}

impl std::fmt::Debug for Attach {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Attach")
			.field("node", &self.node)
			.field("root", &self.root)
			.field("upstream", &self.upstream)
			.field("routes", &self.routes)
			.field("local", &self.local)
			.field("view_local", &self.view_local)
			.field("watch", &self.watch)
			.field("hidden", &self.hidden)
			.field("excluded", &self.excluded)
			.field("mounts", &self.mounts)
			.finish_non_exhaustive()
	}
}

impl Attach {
	/// Run the service over `node`, asking the peer for every claim but hidden ones.
	pub fn new(node: Node) -> Self {
		Self {
			node,
			root: Path::empty(),
			upstream: false,
			routes: true,
			local: false,
			view_local: false,
			watch: BTreeSet::from([Path::empty()]),
			hidden: false,
			excluded: BTreeSet::new(),
			mounts: Vec::new(),
			takes: None,
			stats: None,
		}
	}

	/// Start the peer's paths at `root`.
	pub fn with_root(mut self, root: Path) -> Self {
		self.root = root;
		self
	}

	/// Mark the link: what is learned here is never told to another marked link.
	pub fn with_upstream(mut self, upstream: bool) -> Self {
		self.upstream = upstream;
		self
	}

	/// Whether to exchange routes with a peer that would.
	pub fn with_routes(mut self, routes: bool) -> Self {
		self.routes = routes;
		self
	}

	/// Whether the peer enters the network here.
	pub fn with_local(mut self, local: bool) -> Self {
		self.local = local;
		self
	}

	/// Whether to tell the peer only what `local` links claim.
	pub fn with_view_local(mut self, view_local: bool) -> Self {
		self.view_local = view_local;
		self
	}

	/// Ask the peer for claims within `watch` alone.
	pub fn with_watch(mut self, watch: impl IntoIterator<Item = Path>) -> Self {
		self.watch = watch.into_iter().collect();
		self
	}

	/// Whether to ask for hidden claims too.
	pub fn with_hidden(mut self, hidden: bool) -> Self {
		self.hidden = hidden;
		self
	}

	/// Tell the peer of nothing at or beneath each of `excluded`.
	pub fn with_excluded(mut self, excluded: impl IntoIterator<Item = Path>) -> Self {
		self.excluded = excluded.into_iter().collect();
		self
	}

	/// Tell the peer of what one more `mount` shows.
	pub fn with_mount(mut self, mount: Mount) -> Self {
		self.mounts.push(mount);
		self
	}

	/// Take only the claims at paths `takes` says to.
	pub fn with_takes(mut self, takes: impl Fn(&Path) -> bool + Send + Sync + 'static) -> Self {
		self.takes = Some(Arc::new(takes));
		self
	}

	/// Whether to exchange routes with a peer that would and may.
	pub(super) fn exchanges(&self) -> bool {
		let whole = self.root.is_empty() && !self.view_local && self.excluded.is_empty() && self.mounts.is_empty();
		// A client carries for nobody else, whatever it says of itself or may claim.
		self.routes && !self.local && whole
	}

	/// Count what the route layer does for the peer, and refuses of it, on `stats`.
	pub fn with_stats(mut self, stats: Arc<dyn route::Stats>) -> Self {
		self.stats = Some(stats);
		self
	}
}

/// Where a service's routing plane stands on a link.
pub(super) enum Plane {
	/// Waiting for what decides whether the two ends exchange routes.
	Starting,
	Running(Arc<node::Stream>),
	/// The peer does not run the service, or stopped.
	Off,
}

/// Whether a [`Keeper`] holds what the service serves past the link's end.
enum Kept {
	No,
	Yes,
	/// The link ended, and the router holds what it served until the keeper drops.
	Ended(Arc<node::Stream>),
}

/// A service on a link, shared by its handles and the link's driver.
///
/// Every stream and datagram it holds still begins with its type.
pub(super) struct Lane<S: Session> {
	pub service: Service,
	pub attach: Attach,
	pub plane: kio::Shared<Plane>,
	/// The peer sent every claim it held when first asked.
	pub synced: kio::Shared<bool>,
	/// Counts the changes to [`node::Stream::unsynced`].
	pub asks: kio::Shared<u64>,
	kept: Mutex<Kept>,
	pub uni: kio::Queue<(u64, S::RecvStream)>,
	pub bi: kio::Queue<(u64, poll::BiStreams<S>)>,
	pub datagrams: kio::Queue<(u64, Bytes)>,
}

impl<S: Session> Lane<S> {
	pub fn new(service: Service, attach: Attach) -> Self {
		Self {
			service,
			attach,
			plane: kio::Shared::new(Plane::Starting),
			synced: kio::Shared::new(false),
			asks: kio::Shared::new(0),
			kept: Mutex::new(Kept::No),
			uni: kio::Queue::new(),
			bi: kio::Queue::new(),
			datagrams: kio::Queue::bounded(DATAGRAMS),
		}
	}

	fn kept(&self) -> MutexGuard<'_, Kept> {
		self.kept.lock().unwrap_or_else(PoisonError::into_inner)
	}

	/// The link is gone, or the peer no longer runs the service: its claims go, unless a
	/// [`Keeper`] leaves them behind first, and so does whatever nobody accepted.
	pub fn end(&self) {
		// Held across both, so a keeper finds the stream in one or the other.
		let mut kept = self.kept();
		let plane = std::mem::replace(&mut *self.plane.lock(), Plane::Off);
		if let Plane::Running(stream) = plane {
			match *kept {
				Kept::Yes => *kept = Kept::Ended(stream),
				Kept::No | Kept::Ended(_) => stream.finished(),
			}
		}
		drop(kept);
		// Closed first, so nothing joins what is refused.
		self.uni.close();
		self.bi.close();
		self.datagrams.close();
		while let Ok(Some((_, recv))) = self.uni.try_pop() {
			refuse::<S>(Incoming::Uni(recv));
		}
		while let Ok(Some((_, stream))) = self.bi.try_pop() {
			refuse::<S>(Incoming::Bi(stream));
		}
		while let Ok(Some(_)) = self.datagrams.try_pop() {}
	}
}

/// A [`Service`] running on one link: its streams, datagrams, and claims.
///
/// Clones share it, and each keeps the link open, unless it came from a link
/// [downgraded](super::Link::downgrade).
pub struct Attached<S: Session> {
	pub(super) alive: Arc<Alive<S>>,
	pub(super) held: Option<Arc<super::Held<S>>>,
	pub(super) lane: Arc<Lane<S>>,
}

impl<S: Session> Clone for Attached<S> {
	fn clone(&self) -> Self {
		Self {
			alive: self.alive.clone(),
			held: self.held.clone(),
			lane: self.lane.clone(),
		}
	}
}

impl<S: Session> std::fmt::Debug for Attached<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Attached")
			.field("service", &self.lane.service)
			.finish_non_exhaustive()
	}
}

impl<S: Session> Attached<S> {
	/// Which service this is.
	pub fn service(&self) -> Service {
		self.lane.service
	}

	/// The service's router.
	pub fn node(&self) -> &Node {
		&self.lane.attach.node
	}

	/// The link's tag on [`Self::node`], which [`Node::poll_forward`] takes for a request this
	/// peer sent.
	pub fn tag(&self) -> u64 {
		self.alive.tag
	}

	/// Where the peer's paths start, as [`Attach::root`] says.
	pub fn root(&self) -> &Path {
		&self.lane.attach.root
	}

	/// Ready once the peer sent every claim it held of the service when first asked, so a link this
	/// one replaces is no longer the only way to any, or once it sends no more: it does not run the
	/// service, or the link closed.
	#[kio::wrapper]
	pub fn poll_synced(&self, waiter: &kio::Waiter) -> Poll<()> {
		let synced = self.lane.synced.poll(waiter, |synced| match **synced {
			true => Poll::Ready(()),
			false => Poll::Pending,
		});
		match synced {
			Poll::Ready(_) => Poll::Ready(()),
			Poll::Pending => self.poll_off(waiter),
		}
	}

	/// What the link's services have under way. See [`Link::work`](super::Link::work).
	pub(crate) fn work(&self) -> super::Work {
		self.alive.work.clone()
	}

	/// What [`Self::poll_synced`] waits for, without the link.
	pub(crate) fn syncing(&self) -> kio::Shared<bool> {
		self.lane.synced.clone()
	}

	pub(crate) fn weak(&self) -> Weak<S> {
		Weak {
			session: self.alive.session.clone(),
			state: self.alive.control.state.clone(),
			lane: self.lane.clone(),
			lanes: self.alive.lanes.clone(),
			tag: self.alive.tag,
			dialed: self.alive.dialed,
		}
	}

	/// Why nothing more comes: the link's close, or else the peer not running the service.
	fn ended(&self) -> Error {
		self.alive.closed().unwrap_or(Error::NotSupported)
	}

	fn poll_queue<T>(&self, queue: &kio::Queue<T>, waiter: &kio::Waiter) -> Poll<Result<T, Error>> {
		queue.poll_pop(waiter).map(|item| item.map_err(|_| self.ended()))
	}

	/// The next bidirectional stream the peer opened for the service, and its type.
	///
	/// None arrives before the peer's SETUP, nor before a grant for the peer is decided. Check
	/// the stream against that grant ([`Link::issued`](super::Link::issued)): the link does not
	/// read it.
	#[kio::wrapper]
	pub fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(u64, poll::BiStreams<S>), Error>> {
		self.poll_queue(&self.lane.bi, waiter)
			.map_ok(|(typ, (send, recv))| (typ, (send, past_type(recv))))
	}

	/// The next unidirectional stream the peer opened for the service, and its type.
	///
	/// As [`Self::poll_accept_bi`].
	#[kio::wrapper]
	pub fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<(u64, S::RecvStream), Error>> {
		self.poll_queue(&self.lane.uni, waiter)
			.map_ok(|(typ, recv)| (typ, past_type(recv)))
	}

	/// The next datagram the peer sent the service, and its context.
	#[kio::wrapper]
	pub fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<(u64, Bytes), Error>> {
		self.poll_queue(&self.lane.datagrams, waiter)
			.map_ok(|(context, mut payload)| {
				payload.advance(leading(&payload));
				(context, payload)
			})
	}

	fn owns(&self, typ: u64) -> Result<(), Error> {
		match self.lane.service.types().contains(&typ) {
			true => Ok(()),
			false => Err(Error::Invalid("the type belongs to another service")),
		}
	}

	/// Open a bidirectional stream of type `typ`, at once: the peer holds it if its SETUP or
	/// its grant is still on the way.
	pub fn open_bi(&self, typ: u64) -> Result<OpenBi<S>, Error> {
		self.owns(typ)?;
		Ok(OpenBi {
			service: self.clone(),
			opening: Opening::new(typ),
		})
	}

	/// Open a unidirectional stream of type `typ`. As [`Self::open_bi`].
	pub fn open_uni(&self, typ: u64) -> Result<OpenUni<S>, Error> {
		self.owns(typ)?;
		Ok(OpenUni {
			service: self.clone(),
			opening: Opening::new(typ),
		})
	}

	/// Send a datagram under `context`, best-effort. One larger than
	/// [`Self::max_datagram_size`] is dropped.
	pub fn send_datagram(&self, context: u64, payload: &[u8]) -> Result<(), Error> {
		self.owns(context)?;
		if self.off() {
			return Err(self.ended());
		}
		let size = varint_size(context).saturating_add(payload.len());
		if size > self.alive.session.max_datagram_size() {
			return Ok(());
		}
		let mut out = Encoder::default();
		out.varint(context);
		out.bytes(payload);
		(self.alive.session)
			.send_datagram_buf(&mut bytes::Bytes::from(out.into_inner()), Default::default())
			.map_err(|err| Error::transport(&err))
	}

	/// The largest payload [`Self::send_datagram`] sends.
	pub fn max_datagram_size(&self) -> usize {
		// A context takes one byte.
		self.alive.session.max_datagram_size().saturating_sub(1)
	}

	/// The service's plane, once both ends know whether they exchange routes.
	fn poll_plane(&self, waiter: &kio::Waiter) -> Poll<Result<Arc<node::Stream>, Error>> {
		let plane = ready!(self.lane.plane.poll(waiter, |plane| match **plane {
			Plane::Starting => Poll::Pending,
			Plane::Running(_) | Plane::Off => Poll::Ready(()),
		}));
		Poll::Ready(match &*plane {
			Plane::Running(stream) => Ok(stream.clone()),
			Plane::Starting | Plane::Off => {
				drop(plane);
				Err(self.ended())
			}
		})
	}

	fn plane(&self) -> Option<Arc<node::Stream>> {
		match &*self.lane.plane.read() {
			Plane::Running(stream) => Some(stream.clone()),
			Plane::Starting | Plane::Off => None,
		}
	}

	/// The next change to the claims this side serves through the link, in the router's own
	/// paths. Answer each
	/// [`Output::Serve`] with [`Self::serving`].
	#[kio::wrapper]
	pub fn poll_serve(&self, waiter: &kio::Waiter) -> Poll<Result<Output, Error>> {
		let stream = ready!(self.poll_plane(waiter))?;
		if let Poll::Ready(output) = stream.poll_serve(waiter) {
			return Poll::Ready(Ok(output));
		}
		// The plane may end with nothing left to serve.
		self.poll_off(waiter).map(|()| Err(self.ended()))
	}

	/// Whether this side serves `origin`'s claim of `broadcast` through the link as it was last
	/// handed it, or may not. Returns whether that newly refuses it.
	pub fn serving(&self, origin: NodeName, broadcast: &Broadcast, ok: bool) -> bool {
		self.plane().is_some_and(|stream| stream.serving(origin, broadcast, ok))
	}

	/// Edit what this side asks the peer for claims within. A peer that exchanges routes is asked
	/// for the whole tree whatever this says.
	///
	/// Fails before the plane starts, which the first [`Self::poll_serve`] waits for.
	pub fn watch(&self, edit: Edit) -> Result<(), Error> {
		let stream = self.plane().ok_or(Error::Invalid("the service has yet to start"))?;
		if stream.exchanges() {
			return Ok(());
		}
		let root = &self.lane.attach.root;
		let edit = Edit {
			remove: rooted::join(root, &edit.remove)?,
			add: rooted::join(root, &edit.add)?,
		};
		// The peer is sent them from the root down.
		stream.ask_if(edit, |watch| {
			check_watch(&watch.iter().filter_map(|path| path.strip_prefix(root)).collect())
		})?;
		*self.lane.asks.lock() += 1;
		Ok(())
	}

	/// The prefixes this side asks for that the peer has yet to send every claim it holds
	/// within, in the router's own paths, once they differ from `last`.
	///
	/// Every such claim was handed to [`Self::poll_serve`] before its prefix left the set.
	#[kio::wrapper]
	pub fn poll_unsynced(
		&self,
		waiter: &kio::Waiter,
		last: Option<&BTreeSet<Path>>,
	) -> Poll<Result<BTreeSet<Path>, Error>> {
		let stream = ready!(self.poll_plane(waiter))?;
		// Watched before it is read, so no change between the two is lost.
		let _ = self.lane.asks.poll(waiter, |_| Poll::<()>::Pending);
		let unsynced = stream.unsynced();
		if last != Some(&unsynced) {
			return Poll::Ready(Ok(unsynced));
		}
		self.poll_off(waiter).map(|()| Err(self.ended()))
	}

	/// Keep what this side serves through the link in the router until the handle drops, however
	/// the link ends, so that its holder can leave each claim behind. The service has one at a
	/// time.
	pub fn keep(&self) -> Result<Keeper<S>, Error> {
		let mut kept = self.lane.kept();
		if !matches!(*kept, Kept::No) {
			return Err(Error::Invalid("another keeper holds the service"));
		}
		*kept = Kept::Yes;
		drop(kept);
		Ok(Keeper {
			lane: self.lane.clone(),
		})
	}

	/// The service as a session of its own, for a protocol that expects a whole connection.
	pub fn transport(&self) -> super::Transport<S> {
		super::Transport::new(self.clone())
	}

	/// Whether the service is over: the peer said it does not run it, or the link closed.
	pub(super) fn off(&self) -> bool {
		matches!(*self.lane.plane.read(), Plane::Off)
	}

	/// Ready once the peer said it does not run the service, or stopped, or the link closed.
	pub(super) fn poll_off(&self, waiter: &kio::Waiter) -> Poll<()> {
		let off = self.lane.plane.poll(waiter, |plane| match **plane {
			Plane::Off => Poll::Ready(()),
			Plane::Starting | Plane::Running(_) => Poll::Pending,
		});
		off.map(drop)
	}
}

/// Holds what a service serves through a link in its router past the link's end.
///
/// From [`Attached::keep`]. Whatever is not [left behind](Self::orphan) goes once it drops, or
/// with the link if that ends later.
#[must_use = "what the link serves goes with it once this drops"]
pub struct Keeper<S: Session> {
	lane: Arc<Lane<S>>,
}

impl<S: Session> std::fmt::Debug for Keeper<S> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Keeper").finish_non_exhaustive()
	}
}

impl<S: Session> Keeper<S> {
	/// Leave what this side serves of `origin`'s claim of `broadcast` through the link behind,
	/// for the router to [release](Orphan::release) once another link serves the claim or nothing
	/// shows it.
	pub fn orphan(&self, origin: NodeName, broadcast: &Broadcast, orphan: Box<dyn Orphan>) {
		let kept = self.lane.kept();
		let stream = match &*kept {
			Kept::Ended(stream) => Some(stream.clone()),
			Kept::No | Kept::Yes => match &*self.lane.plane.read() {
				Plane::Running(stream) => Some(stream.clone()),
				Plane::Starting | Plane::Off => None,
			},
		};
		drop(kept);
		match stream {
			Some(stream) => stream.orphan(origin, broadcast, orphan),
			None => orphan.release(node::Gone::Moved),
		}
	}
}

impl<S: Session> Drop for Keeper<S> {
	fn drop(&mut self) {
		let kept = std::mem::replace(&mut *self.lane.kept(), Kept::No);
		if let Kept::Ended(stream) = kept {
			stream.finished();
		}
	}
}

/// How many bytes the varint starting `payload` takes, once it is known to hold one.
fn leading(payload: &[u8]) -> usize {
	payload.first().map_or(0, |first| first.leading_ones() as usize + 1)
}

/// A stream past the type it begins with, which arrived whole.
fn past_type<R: poll::RecvStream>(recv: R) -> R {
	let mut reader = Reader::new(recv);
	reader.skip();
	reader.into_inner()
}

/// A service on a link, for whoever runs it without keeping the link open.
pub(crate) struct Weak<S: Session> {
	session: Arc<S>,
	state: kio::Shared<super::State>,
	lane: Arc<Lane<S>>,
	lanes: super::Lanes<S>,
	tag: u64,
	dialed: bool,
}

impl<S: Session> Weak<S> {
	pub fn session(&self) -> &S {
		&self.session
	}

	/// See [`Attached::tag`].
	pub fn tag(&self) -> u64 {
		self.tag
	}

	/// Whether this end is the client, which dialed the link.
	pub fn dialed(&self) -> bool {
		self.dialed
	}

	/// The next stream the peer opened, or `None` once the service is over.
	pub fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Option<poll::BiStreams<S>>> {
		(self.lane.bi.poll_pop(waiter)).map(|stream| stream.ok().map(|(_, (send, recv))| (send, past_type(recv))))
	}

	/// The next datagram the peer sent the service, past its context.
	pub fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Bytes> {
		match ready!(self.lane.datagrams.poll_pop(waiter)) {
			Ok((_, mut payload)) => {
				payload.advance(leading(&payload));
				Poll::Ready(payload)
			}
			// The streams say when the service is over.
			Err(_) => Poll::Pending,
		}
	}

	/// As [`Self::poll_recv_datagram`], counting those the link's driver has yet to hand on.
	pub fn poll_arrived_datagram(&self, waiter: &kio::Waiter) -> Poll<Bytes> {
		if let Poll::Ready(payload) = self.poll_recv_datagram(waiter) {
			return Poll::Ready(payload);
		}
		// The streams say when the session is over.
		let _ = datagrams(&*self.session, &self.lanes, waiter);
		self.poll_recv_datagram(waiter)
	}

	/// Whether the peer closed the link cleanly, so what it sent before is still worth reading.
	pub fn left(&self) -> bool {
		self.state.read().left()
	}

	/// Take every claim the router serves through the link, for a service that routes by the
	/// router alone.
	pub fn serve(&self, waiter: &kio::Waiter) {
		let running = self.lane.plane.poll(waiter, |plane| match **plane {
			Plane::Running(_) => Poll::Ready(()),
			Plane::Starting | Plane::Off => Poll::Pending,
		});
		let Poll::Ready(plane) = running else { return };
		let Plane::Running(stream) = &*plane else { return };
		let stream = stream.clone();
		drop(plane);
		while let Poll::Ready(output) = stream.poll_serve(waiter) {
			if let Output::Serve {
				origin, path, identity, ..
			} = output
			{
				stream.serving(origin, &(path, identity), true);
			}
		}
	}

	/// What the peer may do, once that is decided and differs from `last`.
	pub fn poll_issued(&self, waiter: &kio::Waiter, last: Option<&Grant>) -> Poll<Grant> {
		let mut issued = None;
		let changed = self.state.poll(waiter, |state| {
			let now = state.auth.decided().then(|| state.auth.issued());
			issued = now.filter(|now| last != Some(now));
			match issued.is_some() {
				true => Poll::Ready(()),
				false => Poll::Pending,
			}
		});
		match (changed.map(drop), issued) {
			(Poll::Ready(()), Some(issued)) => Poll::Ready(issued),
			_ => Poll::Pending,
		}
	}

	/// Close the link: the peer broke the protocol.
	pub fn violation(&self, reason: &str) {
		self.state.lock().end(super::CloseCode::PROTOCOL_VIOLATION, reason);
	}
}

/// Refuse a set of prefixes one CLAIM_REQUEST could not carry.
pub(super) fn check_watch(watch: &BTreeSet<Path>) -> Result<(), Error> {
	let bytes: usize = watch.iter().map(crate::wire::prefix_size).sum();
	match watch.len() <= crate::wire::MAX_PREFIXES && bytes <= crate::wire::MAX_PREFIX_BYTES {
		true => Ok(()),
		false => Err(Error::Invalid("too many watched prefixes")),
	}
}

/// A stream on its way to carrying its type.
struct Opening<T> {
	typ: Bytes,
	priority: i64,
	stream: Option<T>,
	header: BytesMut,
}

impl<T> Opening<T> {
	fn new(typ: u64) -> Self {
		let mut out = Encoder::default();
		out.varint(typ);
		Self {
			typ: out.into_inner().into(),
			priority: 0,
			stream: None,
			header: BytesMut::new(),
		}
	}
}

/// A pending [`Attached::open_bi`].
pub struct OpenBi<S: Session> {
	service: Attached<S>,
	opening: Opening<poll::BiStreams<S>>,
}

/// A pending [`Attached::open_uni`].
pub struct OpenUni<S: Session> {
	service: Attached<S>,
	opening: Opening<S::SendStream>,
}

macro_rules! opening {
	($name:ident, $open:ident, $out:ty, $send:path) => {
		impl<S: Session> $name<S> {
			/// Schedule the stream at `priority` within the link: higher goes first.
			pub fn with_priority(mut self, priority: i64) -> Self {
				self.opening.priority = priority;
				self
			}

			/// The stream, once the peer grants one and the transport takes its type.
			///
			/// Ready once: a later poll opens another.
			#[kio::wrapper]
			pub fn poll_open(&mut self, waiter: &kio::Waiter) -> Poll<Result<$out, Error>> {
				if self.service.poll_off(waiter).is_ready() {
					// One waiting to write its type gives its credit back.
					self.opening.stream = None;
					return Poll::Ready(Err(self.service.ended()));
				}
				let opening = &mut self.opening;
				if opening.stream.is_none() {
					let options = poll::SendOptions {
						group: None,
						priority: opening.priority,
					};
					let stream = ready!(self.service.alive.session.$open(waiter, options));
					opening.stream = Some(stream.map_err(|err| Error::transport(&err))?);
					opening.header = BytesMut::from(&opening.typ[..]);
				}
				let Some(stream) = &mut opening.stream else {
					return Poll::Pending;
				};
				let send: &mut S::SendStream = $send(stream);
				while opening.header.has_remaining() {
					let wrote = ready!(send.poll_write_buf(waiter, &mut opening.header));
					if let Err(err) = wrote {
						opening.stream = None;
						return Poll::Ready(Err(Error::transport(&err)));
					}
				}
				match opening.stream.take() {
					Some(stream) => Poll::Ready(Ok(stream)),
					None => Poll::Pending,
				}
			}
		}
	};
}

fn first<A, B>((send, _): &mut (A, B)) -> &mut A {
	send
}

opening!(OpenBi, poll_open_bi, poll::BiStreams<S>, first);
opening!(OpenUni, poll_open_uni, S::SendStream, std::convert::identity);

/// Hand each datagram that arrived to its service.
pub(super) fn datagrams<S: Session>(
	session: &S,
	lanes: &super::Lanes<S>,
	waiter: &kio::Waiter,
) -> Result<(), S::Error> {
	let mut budget = kio::coop::Budget::new(64);
	while budget.poll_yield(waiter).is_ready() {
		let Poll::Ready(payload) = session.poll_recv_datagram(waiter) else {
			break;
		};
		datagram(lanes, payload?);
	}
	Ok(())
}

/// Hand a datagram to the service its context names. One for no service here is lost, as any
/// datagram may be.
fn datagram<S: Session>(lanes: &super::Lanes<S>, payload: Bytes) {
	let Ok(context) = Decoder::new(&payload).varint() else {
		return;
	};
	if let Some(lane) = Service::of(context).and_then(|service| lanes.get(&service)) {
		let _ = lane.datagrams.try_push((context, payload));
	}
}

/// Refuse a stream of no known type, or for a service this side does not run, alone.
pub(super) fn refuse<S: Session>(stream: Incoming<S>) {
	let code = super::ResetCode::NOT_SUPPORTED.0;
	match stream {
		Incoming::Uni(mut recv) => recv.stop(code),
		Incoming::Bi((mut send, mut recv)) => {
			send.reset(code);
			recv.stop(code);
		}
	}
}
