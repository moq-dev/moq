//! The services a link multiplexes, each with its own streams, datagrams, and claims.

use std::{
	collections::BTreeSet,
	ops::RangeInclusive,
	sync::Arc,
	task::{Poll, ready},
};

use bytes::{Buf, Bytes, BytesMut};

use super::{Alive, Error, dispatch::Incoming, rooted};
use crate::{
	Path, Prefixes,
	auth::Grant,
	route::{
		Node,
		node::{self, Broadcast, Output},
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
}

impl Service {
	/// Every service this version of the protocol defines.
	pub const ALL: [Self; 3] = [Self::Stream, Self::Datagram, Self::Moq];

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
		}
	}

	/// The paths `grant` lets its holder request of this service.
	pub fn requests(self, grant: &Grant) -> &Prefixes {
		match self {
			Self::Stream | Self::Datagram => &grant.dial,
			Self::Moq => &grant.subscribe,
		}
	}
}

/// How a link runs one [`Service`].
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Attach {
	/// The service's router, which every link running it shares.
	///
	/// The link feeds it but never fires its timers: whoever owns it does
	/// ([`Node::poll_deadline`], [`Node::timeout`]).
	pub node: Node,
	/// Where in the router's tree the peer's paths start: it names every path from there down,
	/// and its grants do too. Two ends exchange routes only where both start at the top, and
	/// neither is `local`.
	pub root: Path,
	/// The link's mark: what is learned here is never told to another marked link.
	pub upstream: bool,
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
}

impl Attach {
	/// Run the service over `node`, asking the peer for every claim but hidden ones.
	pub fn new(node: Node) -> Self {
		Self {
			node,
			root: Path::empty(),
			upstream: false,
			local: false,
			view_local: false,
			watch: BTreeSet::from([Path::empty()]),
			hidden: false,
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
}

/// Where a service's routing plane stands on a link.
pub(super) enum Plane {
	/// Waiting for what decides whether the two ends exchange routes.
	Starting,
	Running(Arc<node::Stream>),
	/// The peer does not run the service, or stopped.
	Off,
}

/// A service on a link, shared by its handles and the link's driver.
pub(super) struct Lane<S: Session> {
	pub service: Service,
	pub attach: Attach,
	pub plane: kio::Shared<Plane>,
	/// The peer sent every claim it held when first asked.
	pub synced: kio::Shared<bool>,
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
			uni: kio::Queue::new(),
			bi: kio::Queue::new(),
			datagrams: kio::Queue::bounded(DATAGRAMS),
		}
	}

	/// The link is gone, or the peer no longer runs the service: its claims go, and so does
	/// whatever nobody accepted.
	pub fn end(&self) {
		let plane = std::mem::replace(&mut *self.plane.lock(), Plane::Off);
		if let Plane::Running(stream) = plane {
			stream.finished();
		}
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
/// Clones share it, and each keeps the link open.
pub struct Attached<S: Session> {
	pub(super) alive: Arc<Alive<S>>,
	pub(super) lane: Arc<Lane<S>>,
}

impl<S: Session> Clone for Attached<S> {
	fn clone(&self) -> Self {
		Self {
			alive: self.alive.clone(),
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

	/// Whether the peer sent every claim it held when first asked.
	pub(crate) fn synced(&self) -> kio::Shared<bool> {
		self.lane.synced.clone()
	}

	pub(crate) fn weak(&self) -> Weak<S> {
		Weak {
			session: self.alive.session.clone(),
			state: self.alive.control.state.clone(),
			lane: self.lane.clone(),
			tag: self.alive.tag,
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
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Result<(u64, poll::BiStreams<S>), Error>> {
		self.poll_queue(&self.lane.bi, waiter)
	}

	/// The next unidirectional stream the peer opened for the service, and its type.
	///
	/// As [`Self::poll_accept_bi`].
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_accept_uni(&self, waiter: &kio::Waiter) -> Poll<Result<(u64, S::RecvStream), Error>> {
		self.poll_queue(&self.lane.uni, waiter)
	}

	/// The next datagram the peer sent the service, and its context.
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_recv_datagram(&self, waiter: &kio::Waiter) -> Poll<Result<(u64, Bytes), Error>> {
		self.poll_queue(&self.lane.datagrams, waiter)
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
		if matches!(*self.lane.plane.read(), Plane::Off) {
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
			.send_datagram(out.into_inner().into(), Default::default())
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
	#[cfg_attr(feature = "async", kio::wrapper)]
	pub fn poll_serve(&self, waiter: &kio::Waiter) -> Poll<Result<Output, Error>> {
		let stream = ready!(self.poll_plane(waiter))?;
		if let Poll::Ready(output) = stream.poll_serve(waiter) {
			return Poll::Ready(Ok(output));
		}
		// The plane may end with nothing left to serve.
		let off = self.lane.plane.poll(waiter, |plane| match **plane {
			Plane::Off => Poll::Ready(()),
			Plane::Starting | Plane::Running(_) => Poll::Pending,
		});
		off.map(|plane| {
			drop(plane);
			Err(self.ended())
		})
	}

	/// Whether this side serves `origin`'s claim of `broadcast` through the link as it was last
	/// handed it, or may not. Returns whether that newly refuses it.
	pub fn serving(&self, origin: NodeName, broadcast: &Broadcast, ok: bool) -> bool {
		self.plane().is_some_and(|stream| stream.serving(origin, broadcast, ok))
	}

	/// Edit what this side asks the peer for claims within.
	///
	/// Fails on a peer that exchanges routes, which is asked for the whole tree, and before the
	/// plane starts, which the first [`Self::poll_serve`] waits for.
	pub fn watch(&self, edit: Edit) -> Result<(), Error> {
		let stream = self.plane().ok_or(Error::Invalid("the service has yet to start"))?;
		let root = &self.lane.attach.root;
		let edit = Edit {
			remove: rooted::join(root, &edit.remove)?,
			add: rooted::join(root, &edit.add)?,
		};
		// The peer is sent them from the root down.
		stream.ask_if(edit, |watch| {
			check_watch(&watch.iter().filter_map(|path| path.strip_prefix(root)).collect())
		})
	}
}

/// A service on a link, for whoever runs it without keeping the link open.
pub(crate) struct Weak<S: Session> {
	session: Arc<S>,
	state: kio::Shared<super::State>,
	lane: Arc<Lane<S>>,
	tag: u64,
}

impl<S: Session> Weak<S> {
	pub fn session(&self) -> &S {
		&self.session
	}

	/// See [`Attached::tag`].
	pub fn tag(&self) -> u64 {
		self.tag
	}

	/// The next stream the peer opened, or `None` once the service is over.
	pub fn poll_accept_bi(&self, waiter: &kio::Waiter) -> Poll<Option<poll::BiStreams<S>>> {
		(self.lane.bi.poll_pop(waiter)).map(|stream| stream.ok().map(|(_, stream)| stream))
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
			#[cfg_attr(feature = "async", kio::wrapper)]
			pub fn poll_open(&mut self, waiter: &kio::Waiter) -> Poll<Result<$out, Error>> {
				let off = self.service.lane.plane.poll(waiter, |plane| match **plane {
					Plane::Off => Poll::Ready(()),
					Plane::Starting | Plane::Running(_) => Poll::Pending,
				});
				if let Poll::Ready(plane) = off {
					drop(plane);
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

/// Hand a datagram to the service its context names. One for no service here is lost, as any
/// datagram may be.
pub(super) fn datagram<S: Session>(lanes: &super::Lanes<S>, payload: Bytes) {
	let mut buf = Decoder::new(&payload);
	let Ok(context) = buf.varint() else { return };
	let rest = payload.slice(payload.len() - buf.remaining()..);
	if let Some(lane) = Service::of(context).and_then(|service| lanes.get(&service)) {
		let _ = lane.datagrams.try_push((context, rest));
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
