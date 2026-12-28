//! The feeds a listening port's WebRTC and SRT traffic goes to, and how they answer.

use std::{
	io,
	net::{IpAddr, SocketAddr},
	sync::{Arc, Mutex, Weak},
	task::Poll,
};

use bytes::Bytes;

use super::{Counters, Discard, Flows, Pin, Queue, Route, SrtOwner, canonical};
use crate::{shard::Shard, udp::Transmit};

/// The bytes a [`WebRtc`] or [`Srt`] feed may hold before it drops, shared by every source.
const CAPACITY: usize = 4 << 20;

/// A QUIC listener's demux: what its socket diverts, pins, and drops.
///
/// Clones share one state, so every shard of a worker group feeds one [`WebRtc`]
/// and one [`Srt`], and counts into one [`Counters`]. Give it to the listener's
/// configuration and keep a clone.
#[derive(Clone, Debug, Default)]
pub struct Demux {
	/// Liveness: a [`WebRtc`] consumes it, and closes once every clone and every
	/// listening socket's [`Listener`] is gone.
	webrtc: kio::Producer<()>,
	shared: Arc<Shared>,
	/// The listening sockets a [`WebRtc`] answers through, whichever binding they belong to.
	sockets: Arc<Sockets>,
}

#[derive(Debug)]
struct Shared {
	flows: Flows,
	counters: Counters,
	/// The [`WebRtc`] feeds' queue.
	queue: kio::Shared<Queue<Datagram>>,
	/// The binding whose sockets listen now, empty before the first and between bindings.
	/// Its lock also makes taking an [`Srt`] exclusive.
	bound: Mutex<Weak<Binding>>,
}

impl Default for Shared {
	fn default() -> Self {
		Self {
			flows: Flows::default(),
			counters: Counters::default(),
			queue: kio::Shared::new(Queue::new(CAPACITY)),
			bound: Mutex::default(),
		}
	}
}

/// One set of listening sockets, those alive at once, and the SRT feed they serve.
///
/// Every listening socket's [`Listener`] holds it, and nothing else does outside the
/// [`Shared::bound`] lock, so it ends when the last one drops, retiring every pin its [`Srt`]
/// took. Each binding has its own queue, sockets, and [`SrtOwner`], so an [`Srt`] taken on
/// sockets since released never reads, answers through, or routes for the ones bound after.
#[derive(Debug)]
struct Binding {
	queue: kio::Shared<Queue<Datagram>>,
	/// The sockets its [`Srt`] answers through.
	sockets: Arc<Sockets>,
	/// Its [`Srt`]'s right to pin, which releases every pin once retired.
	owner: SrtOwner,
	/// The [`Srt`]'s liveness, produced by the sockets alone, so a feed ends with them
	/// whatever [`Demux`] clones remain.
	live: kio::Producer<()>,
}

impl Binding {
	fn new(flows: &Flows) -> Self {
		Self {
			queue: kio::Shared::new(Queue::new(CAPACITY)),
			sockets: Arc::default(),
			owner: flows.srt_owner(),
			live: kio::Producer::default(),
		}
	}
}

impl Drop for Binding {
	fn drop(&mut self) {
		self.owner.retire();
	}
}

/// A stack the split diverts to.
#[derive(Clone, Copy, Debug)]
enum Lane {
	WebRtc,
	Srt,
}

impl Demux {
	/// The datagrams this listener dropped, per reason.
	pub fn counters(&self) -> &Counters {
		&self.shared.counters
	}

	/// Start diverting the WebRTC media path to a feed.
	///
	/// Until a feed exists, and again once every feed is dropped, that traffic is
	/// dropped as [`Discard::Unclaimed`]. Feeds share one queue.
	pub fn webrtc(&self) -> WebRtc {
		// The first feed starts clean rather than reading what a previous one left.
		if !self.webrtc.wanted() {
			self.shared.queue.lock().clear();
		}
		WebRtc {
			feed: Feed {
				live: self.webrtc.consume(),
				queue: self.shared.queue.clone(),
				sockets: self.sockets.clone(),
			},
			shared: self.shared.clone(),
		}
	}

	/// Start diverting SRT to the one feed the bound port has: every SRT caller's handshake
	/// request, and everything from an address its listener [pins](Srt::pin).
	///
	/// `None` until a QUIC listener running this demux has bound its port, once every
	/// listening socket is released, and while another [`Srt`] taken on the same sockets, from
	/// any clone, is alive. Without a feed, that traffic is dropped as [`Discard::Unclaimed`];
	/// a new feed starts clean.
	pub fn srt(&self) -> Option<Srt> {
		let current = self.shared.bound.lock().unwrap();
		let binding = current.upgrade()?;
		let local = binding.sockets.local_addr()?;
		// Each [`Srt`] runs its own SRT listener, so a datagram one read would be lost to the other.
		if binding.live.wanted() {
			return None;
		}
		binding.queue.lock().clear();
		Some(Srt {
			feed: Feed {
				live: binding.live.consume(),
				queue: binding.queue.clone(),
				sockets: binding.sockets.clone(),
			},
			owner: binding.owner.clone(),
			local,
		})
	}
}

/// How a feed sends from one listening socket, implemented by the runtime driving it.
pub trait Socket: std::fmt::Debug + Send + Sync {
	/// Send `transmit`, or register to be woken once there is room for it. Once the listener
	/// has released the socket, the datagram is lost.
	fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>>;

	/// Whether the listener has released the socket, so the feeds answer through another.
	fn is_released(&self) -> bool;
}

/// The listening sockets a feed answers through, in the order they were attached.
#[derive(Debug, Default)]
struct Sockets(Mutex<Vec<Answer>>);

/// A listening socket a feed answers through.
#[derive(Clone, Debug)]
struct Answer {
	socket: Arc<dyn Socket>,
	/// Its bound address. An AF_INET6 socket needs an IPv4 destination's mapped form.
	local: SocketAddr,
	/// Its slot in a steered group, when answers should leave through the member that
	/// receives the flow.
	shard: Option<Shard>,
}

impl Sockets {
	/// Add a socket, forgetting the released ones, so rebinding forever holds no more than
	/// what is bound.
	fn push(&self, answer: Answer) {
		let mut sockets = self.0.lock().unwrap();
		sockets.retain(|answer| !answer.socket.is_released());
		sockets.push(answer);
	}

	fn local_addr(&self) -> Option<SocketAddr> {
		let sockets = self.0.lock().unwrap();
		let live = sockets.iter().find(|answer| !answer.socket.is_released())?;
		Some(live.local)
	}

	/// The socket to answer `remote` through: the one its flow arrives on, computed from its
	/// address alone so no peer can grow or steer a table, else any, since every member of a
	/// group answers from the same port.
	///
	/// A clone, so a slow send never holds up the others.
	fn answer(&self, remote: SocketAddr) -> Option<Answer> {
		let sockets = self.0.lock().unwrap();
		let any = sockets.iter().find(|answer| !answer.socket.is_released())?;
		let owner = any.shard.as_ref().map(|shard| shard.owner(remote));
		let owned = owner.and_then(|owner| {
			sockets
				.iter()
				.find(|answer| answer.shard.as_ref() == Some(&owner) && !answer.socket.is_released())
		});
		Some(owned.unwrap_or(any).clone())
	}
}

/// One listening socket's half of a [`Demux`]: it diverts what is not QUIC's from each receive
/// and gives the feeds a socket to answer through. Clones serve the same socket.
#[derive(Clone, Debug)]
pub struct Listener {
	demux: Demux,
	/// The binding this socket listens in.
	binding: Arc<Binding>,
}

impl Listener {
	/// Join the sockets `demux` listens on now, or start a new binding. The feeds stay open until
	/// this drops, so they end with the socket even when no clone of `demux` is kept.
	pub fn new(demux: &Demux) -> Self {
		let mut current = demux.shared.bound.lock().unwrap();
		let binding = current.upgrade().unwrap_or_else(|| {
			let binding = Arc::new(Binding::new(&demux.shared.flows));
			*current = Arc::downgrade(&binding);
			binding
		});
		Self {
			demux: demux.clone(),
			binding,
		}
	}

	/// Answer through `socket`, bound to `local`, until it is released.
	///
	/// Name its `shard` when it is a member of a steered group whose runtime sends from the
	/// member's own thread: answers to a flow then leave through the member that receives it.
	/// Without one, they leave through whichever socket was attached first.
	pub fn attach(&self, socket: Arc<dyn Socket>, local: SocketAddr, shard: Option<Shard>) {
		let answer = Answer { socket, local, shard };
		self.binding.sockets.push(answer.clone());
		self.demux.sockets.push(answer);
	}

	/// Take `datagram` unless it is QUIC's, returning whether it was taken: copied to its feed,
	/// or dropped and counted. `local` is the address it arrived on, where known.
	pub fn divert(&self, remote: SocketAddr, local: Option<IpAddr>, datagram: &[u8]) -> bool {
		let shared = &self.demux.shared;
		match shared.flows.route(remote, datagram) {
			Route::Quic => return false,
			Route::WebRtc => self.push(Lane::WebRtc, remote, local, datagram),
			Route::Srt => self.push(Lane::Srt, remote, local, datagram),
			Route::Discard(reason) => shared.counters.discard(reason),
		}
		true
	}

	fn push(&self, lane: Lane, remote: SocketAddr, local: Option<IpAddr>, data: &[u8]) {
		let shared = &self.demux.shared;
		let (wanted, queue) = match lane {
			Lane::WebRtc => (self.demux.webrtc.wanted(), &shared.queue),
			Lane::Srt => (self.binding.live.wanted(), &self.binding.queue),
		};
		if !wanted {
			shared.counters.discard(Discard::Unclaimed);
			return;
		}
		let remote = match remote.ip().to_canonical() {
			IpAddr::V4(_) => canonical(remote),
			// A link-local sender is unreachable without its scope.
			IpAddr::V6(_) => remote,
		};
		let datagram = Datagram {
			remote,
			local: local.map(|ip| ip.to_canonical()),
			// Its own allocation: a slice of the receive would let a small datagram hold all of it.
			data: Bytes::copy_from_slice(data),
		};
		let cost = data.len() + size_of::<Datagram>();
		if queue.lock().push(remote, cost, datagram).is_err() {
			shared.counters.discard(Discard::Overflow);
		}
	}
}

/// A datagram diverted to the WebRTC media path or SRT.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct Datagram {
	/// The sender, with an IPv4-mapped address folded to IPv4.
	pub remote: SocketAddr,
	/// The local address it arrived on, where the platform reports it.
	pub local: Option<IpAddr>,
	/// The whole datagram.
	pub data: Bytes,
}

/// The WebRTC media path of a [`Demux`]: ICE, DTLS, and RTP from its
/// socket, and a way to answer through it.
///
/// Diverting runs while any feed is alive; drop it to stop.
#[derive(Debug)]
pub struct WebRtc {
	feed: Feed,
	shared: Arc<Shared>,
}

impl WebRtc {
	/// The next datagram, or `None` once every [`Demux`] clone is gone and every listening socket
	/// it split is released.
	#[kio::wrapper]
	pub fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<Datagram>> {
		self.feed.poll_recv(waiter)
	}

	/// Send `transmit` from the shared port, with GSO and ECN as it asks.
	///
	/// Its `src_ip` is kept as given. On a wildcard bind with several local
	/// addresses, set it to the [`Datagram::local`] being answered; `None` lets the
	/// kernel pick the source address, which the peer may not accept.
	///
	/// A datagram sent once the listener has released its socket is lost, as UDP
	/// allows. On tokio, an unreachable destination ([`crate::udp::is_unreachable_err`])
	/// comes back, and any other failure is logged. An io_uring worker takes the datagram
	/// before the kernel sees it, so there every failed send is a loss, and the only error is
	/// a `transmit` no datagram could carry.
	#[kio::wrapper]
	pub fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		self.feed.poll_send(waiter, transmit)
	}

	/// The address the shared port is bound to, or `None` before a listening socket is
	/// attached or once every one is released. Members of a reuseport group share it.
	pub fn local_addr(&self) -> Option<SocketAddr> {
		self.feed.sockets.local_addr()
	}

	/// Route every datagram from `remote` to this feed, whatever its first byte,
	/// until the returned [`Pin`] drops.
	pub fn pin(&self, remote: SocketAddr) -> Pin {
		self.shared.flows.pin(remote)
	}
}

/// The SRT share of one binding of a [`Demux`]'s port: callers' handshake requests and pinned
/// sessions from the sockets listening when it was taken, and a way to answer through them.
///
/// Diverting runs while it is alive; drop it to stop, and to let [`Demux::srt`] hand out another.
#[derive(Debug)]
pub struct Srt {
	feed: Feed,
	owner: SrtOwner,
	local: SocketAddr,
}

impl Srt {
	/// The next datagram, or `None` once the listening sockets it was taken on are released,
	/// whatever clones of its [`Demux`] remain and whatever sockets are bound since.
	#[kio::wrapper]
	pub fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<Datagram>> {
		self.feed.poll_recv(waiter)
	}

	/// Send `transmit` from the shared port, as [`WebRtc::poll_send`] does, through the
	/// sockets it was taken on; once they are released, the datagram is lost.
	#[kio::wrapper]
	pub fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		self.feed.poll_send(waiter, transmit)
	}

	/// Route every datagram from `remote` to this feed, whatever it carries, until the
	/// returned [`Pin`] drops or the sockets it was taken on are released. An address WebRTC
	/// has pinned stays WebRTC's.
	///
	/// Take it once a caller's handshake completes and before answering it, so nothing the
	/// caller sends after the answer misses the feed. Pins key on the remote address alone, so
	/// on a wildcard bind one caller reaching two local addresses is one session.
	pub fn pin(&self, remote: SocketAddr) -> Pin {
		self.owner.pin(remote)
	}

	/// The address of the listening socket this feed was taken on.
	pub fn local_addr(&self) -> SocketAddr {
		self.local
	}
}

/// What a [`WebRtc`] or [`Srt`] reads and answers through.
#[derive(Debug)]
struct Feed {
	live: kio::Consumer<()>,
	queue: kio::Shared<Queue<Datagram>>,
	sockets: Arc<Sockets>,
}

impl Feed {
	fn poll_recv(&self, waiter: &kio::Waiter) -> Poll<Option<Datagram>> {
		if let Poll::Ready(mut queue) = self.queue.poll(waiter, |queue| match queue.is_empty() {
			true => Poll::Pending,
			false => Poll::Ready(()),
		}) {
			return Poll::Ready(queue.pop());
		}
		// Nothing queued; nothing more arrives once the listener is gone.
		match self.live.poll_closed(waiter) {
			Poll::Ready(()) => Poll::Ready(self.queue.lock().pop()),
			Poll::Pending => Poll::Pending,
		}
	}

	fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		let Some(answer) = self.sockets.answer(transmit.destination) else {
			return Poll::Ready(Ok(()));
		};
		let destination = match (transmit.destination, answer.local.is_ipv6()) {
			(SocketAddr::V4(v4), true) => SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port()),
			(destination, _) => destination,
		};
		let transmit = Transmit {
			destination,
			..*transmit
		};
		answer.socket.poll_send(waiter, &transmit)
	}
}

#[cfg(test)]
mod test;
