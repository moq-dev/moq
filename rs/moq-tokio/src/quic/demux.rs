//! One UDP port shared by QUIC, the WebRTC media path, and SRT.
//!
//! A QUIC listener's socket classifies every datagram it reads with
//! [`kuic_sock::demux`]: QUIC stays on the endpoint, ICE, DTLS, and RTP
//! are diverted to a [`WebRtc`] feed that an embedder hands to its WebRTC stack,
//! and SRT handshakes and pinned SRT sessions to an [`Srt`] feed for its SRT listener.
//! Anything else is dropped and counted. The split runs inline in the endpoint's
//! receive, so a QUIC datagram is never copied or handed across tasks.

use std::{
	io::{self, IoSliceMut},
	net::{IpAddr, SocketAddr},
	sync::{Arc, Mutex, Weak},
	task::{Context, Poll},
};

use bytes::Bytes;
use kuic_sock::{
	demux::{Flows, Queue, Route, SrtOwner},
	udp::RecvMeta,
};

pub use kuic_sock::{
	demux::{Counters, Discard, Pin},
	udp::Transmit,
};

use super::driver::{
	Payload, Slot,
	endpoint::{AsyncUdpSocket, Endpoint},
};

/// The bytes a [`WebRtc`] or [`Srt`] feed may hold before it drops, shared by every source.
const CAPACITY: usize = 4 << 20;

/// A QUIC listener's demux: what its socket diverts, pins, and drops.
///
/// Clones share one state, so every shard of a worker group feeds one [`WebRtc`]
/// and one [`Srt`], and counts into one [`Counters`]. Set it as
/// [`server::Config::demux`](crate::server::Config::demux) and keep a clone.
#[derive(Clone, Debug, Default)]
pub struct Demux {
	/// Liveness: a [`WebRtc`] consumes it, and closes once every clone and every
	/// listening socket's [`Divert`] is gone.
	webrtc: kio::Producer<()>,
	shared: Arc<Shared>,
	/// The listening sockets a [`WebRtc`] answers through, whichever binding they belong to.
	sockets: Arc<Mutex<Vec<Answer>>>,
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
/// Every listening socket's [`Divert`] holds it, and nothing else does outside the
/// [`Shared::bound`] lock, so it ends when the last one drops, retiring every pin its [`Srt`]
/// took. Each binding has its own queue, sockets, and [`SrtOwner`], so an [`Srt`] taken on
/// sockets since released never reads, answers through, or routes for the ones bound after.
#[derive(Debug)]
struct Binding {
	queue: kio::Shared<Queue<Datagram>>,
	/// The sockets its [`Srt`] answers through.
	sockets: Arc<Mutex<Vec<Answer>>>,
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
		let local = {
			let sockets = binding.sockets.lock().unwrap();
			sockets.iter().find(|socket| !socket.slot.is_released())?.local
		};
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

	/// The receive half a listening socket runs, which keeps the feeds open until the
	/// endpoint releases the socket, so they end with the listener even when no clone
	/// of this is kept. It joins the sockets listening now, or starts a new binding.
	pub(crate) fn divert(&self) -> Divert {
		let mut current = self.shared.bound.lock().unwrap();
		let srt = current.upgrade().unwrap_or_else(|| {
			let binding = Arc::new(Binding::new(&self.shared.flows));
			*current = Arc::downgrade(&binding);
			binding
		});
		Divert {
			webrtc: self.webrtc.clone(),
			srt,
			shared: self.shared.clone(),
		}
	}

	/// Run the split on `socket`, leaving only QUIC for the endpoint that reads it.
	pub(crate) fn wrap(&self, socket: Box<dyn AsyncUdpSocket>) -> Box<dyn AsyncUdpSocket> {
		Box::new(Split {
			inner: socket,
			divert: self.divert(),
		})
	}

	/// Answer through `endpoint`'s socket, one this demux [`wrap`](Self::wrap)ped.
	///
	/// Only its slot is kept, which the endpoint empties when it releases the port.
	pub(crate) fn attach(&self, endpoint: &Endpoint) {
		self.answer(endpoint.inner.slot.clone(), endpoint.local_addr());
	}

	/// Answer through `slot`, from the binding listening now as well as for WebRTC.
	fn answer(&self, slot: Arc<Slot>, local: SocketAddr) {
		let answer = Answer { slot, local };
		if let Some(binding) = self.shared.bound.lock().unwrap().upgrade() {
			binding.sockets.lock().unwrap().push(answer.clone());
		}
		self.sockets.lock().unwrap().push(answer);
	}
}

/// A listening socket a feed answers through.
#[derive(Clone, Debug)]
struct Answer {
	slot: Arc<Slot>,
	/// Its bound address. An AF_INET6 socket needs an IPv4 destination's mapped form.
	local: SocketAddr,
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
	/// allows. Errors are those of the endpoint's own sends: an unreachable destination
	/// ([`kuic_sock::udp::is_unreachable_err`]) comes back, and anything else is logged.
	#[kio::wrapper]
	pub fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		self.feed.poll_send(waiter, transmit)
	}

	/// The address the shared port is bound to, or `None` before a listening socket is
	/// attached or once every one is released. Members of a reuseport group share it.
	pub fn local_addr(&self) -> Option<SocketAddr> {
		self.feed.local_addr()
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
	sockets: Arc<Mutex<Vec<Answer>>>,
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

	fn local_addr(&self) -> Option<SocketAddr> {
		let sockets = self.sockets.lock().unwrap();
		sockets
			.iter()
			.find(|socket| !socket.slot.is_released())
			.map(|socket| socket.local)
	}

	fn poll_send(&self, waiter: &kio::Waiter, transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		// Any member of a reuseport group answers from the same port.
		let sockets = self.sockets.lock().unwrap();
		let Some(socket) = sockets.iter().find(|socket| !socket.slot.is_released()) else {
			return Poll::Ready(Ok(()));
		};
		let destination = match (transmit.destination, socket.local.is_ipv6()) {
			(SocketAddr::V4(v4), true) => SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port()),
			(destination, _) => destination,
		};
		let transmit = Transmit {
			destination,
			..*transmit
		};
		socket.slot.poll_send(&transmit, Payload::Data, &mut waiter.context())
	}
}

/// A listening socket that runs its [`Divert`] on every receive.
#[derive(Debug)]
struct Split {
	inner: Box<dyn AsyncUdpSocket>,
	divert: Divert,
}

impl AsyncUdpSocket for Split {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		self.inner
			.poll_recv(cx, bufs, meta)
			.map_ok(|received| self.divert.split(bufs, meta, received))
	}

	fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
		self.inner.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.inner.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.inner.local_addr()
	}

	fn max_receive_segments(&self) -> usize {
		self.inner.max_receive_segments()
	}

	fn max_transmit_segments(&self) -> usize {
		self.inner.max_transmit_segments()
	}

	fn may_fragment(&self) -> bool {
		self.inner.may_fragment()
	}
}

/// The receive half of a [`Demux`], run by each listening socket.
#[derive(Clone, Debug)]
pub(crate) struct Divert {
	webrtc: kio::Producer<()>,
	/// The binding this socket listens in.
	srt: Arc<Binding>,
	shared: Arc<Shared>,
}

impl Divert {
	/// Route the `received` batches in `bufs` and `metas`, keeping only QUIC.
	///
	/// QUIC segments are compacted to the front of each batch and the batches
	/// emptied by the split are removed, so the endpoint reads the first
	/// returned-count entries as usual. That count may be zero.
	pub(crate) fn split(&self, bufs: &mut [IoSliceMut<'_>], metas: &mut [RecvMeta], received: usize) -> usize {
		let mut kept = 0;
		for i in 0..received {
			let mut meta = metas[i];
			meta.len = self.split_batch(&mut bufs[i][..meta.len], &meta);
			if meta.len == 0 {
				continue;
			}
			if kept != i {
				let (head, tail) = bufs.split_at_mut(i);
				head[kept][..meta.len].copy_from_slice(&tail[0][..meta.len]);
			}
			metas[kept] = meta;
			kept += 1;
		}
		kept
	}

	/// Route each `meta.stride` segment of one batch, returning the length of the
	/// QUIC segments left at its front.
	///
	/// Only the last segment of a batch may be short, and the QUIC ones keep their
	/// order, so the compacted batch keeps the same stride.
	fn split_batch(&self, buf: &mut [u8], meta: &RecvMeta) -> usize {
		let mut kept = 0;
		let mut start = 0;
		while start < buf.len() {
			let end = buf.len().min(start + meta.stride.max(1));
			match self.shared.flows.route(meta.addr, &buf[start..end]) {
				Route::Quic => {
					buf.copy_within(start..end, kept);
					kept += end - start;
				}
				Route::WebRtc => self.push(Lane::WebRtc, meta, &buf[start..end]),
				Route::Srt => self.push(Lane::Srt, meta, &buf[start..end]),
				Route::Discard(reason) => self.shared.counters.discard(reason),
				// A stack this listener does not serve yet.
				_ => self.shared.counters.discard(Discard::Unknown),
			}
			start = end;
		}
		kept
	}

	fn push(&self, lane: Lane, meta: &RecvMeta, data: &[u8]) {
		let (wanted, queue) = match lane {
			Lane::WebRtc => (self.webrtc.wanted(), &self.shared.queue),
			Lane::Srt => (self.srt.live.wanted(), &self.srt.queue),
		};
		if !wanted {
			self.shared.counters.discard(Discard::Unclaimed);
			return;
		}
		let remote = match meta.addr.ip().to_canonical() {
			IpAddr::V4(ip) => (ip, meta.addr.port()).into(),
			// A link-local sender is unreachable without its scope.
			IpAddr::V6(_) => meta.addr,
		};
		let datagram = Datagram {
			remote,
			local: meta.dst_ip.map(|ip| ip.to_canonical()),
			data: Bytes::copy_from_slice(data),
		};
		let cost = data.len() + size_of::<Datagram>();
		if queue.lock().push(remote, cost, datagram).is_err() {
			self.shared.counters.discard(Discard::Overflow);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const CHECK: &[u8] = &[
		0x00, 0x01, 0x00, 0x08, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, // header
		0x00, 0x06, 0x00, 0x03, b'a', b':', b'b', 0, // USERNAME
	];
	const QUERY: &[u8] = &[
		0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
	];

	fn remote(port: u16) -> SocketAddr {
		SocketAddr::from(([192, 0, 2, 1], port))
	}

	/// Split `batches`, each one GRO batch of equal-stride segments from one source,
	/// and return what the endpoint would read.
	fn split(divert: &Divert, batches: &[(SocketAddr, &[&[u8]])]) -> Vec<(SocketAddr, usize, Vec<u8>)> {
		let mut storage = vec![[0u8; 1024]; batches.len()];
		let mut metas = vec![RecvMeta::default(); batches.len()];
		for ((buf, meta), (addr, segments)) in storage.iter_mut().zip(&mut metas).zip(batches) {
			let stride = segments[0].len();
			let mut len = 0;
			for segment in *segments {
				buf[len..len + segment.len()].copy_from_slice(segment);
				len += stride;
			}
			len -= stride - segments.last().unwrap().len();
			meta.addr = *addr;
			meta.len = len;
			meta.stride = stride;
		}
		let mut bufs: Vec<_> = storage.iter_mut().map(|buf| IoSliceMut::new(buf)).collect();
		let kept = divert.split(&mut bufs, &mut metas, batches.len());
		metas[..kept]
			.iter()
			.zip(&bufs)
			.map(|(meta, buf)| (meta.addr, meta.stride, buf[..meta.len].to_vec()))
			.collect()
	}

	fn drain(feed: &WebRtc) -> Vec<(SocketAddr, Vec<u8>)> {
		std::iter::from_fn(|| match feed.poll_recv(&kio::Waiter::noop()) {
			Poll::Ready(Some(datagram)) => Some((datagram.remote, datagram.data.to_vec())),
			_ => None,
		})
		.collect()
	}

	#[test]
	fn each_class_reaches_its_stack() {
		let demux = Demux::default();
		let feed = demux.webrtc();
		let kept = split(
			&demux.divert(),
			&[
				(remote(1), &[&[0x40, 1]]),
				(remote(2), &[CHECK]),
				(remote(3), &[&[0x16, 0xfe, 0xfd]]),
				(remote(4), &[&[0x80, 0x00]]),
				(remote(5), &[&[0xc0, 5]]),
				(remote(6), &[QUERY]),
				(remote(7), &[&[5]]),
			],
		);

		// QUIC compacts to the front; the diverted batches leave no gap.
		assert_eq!(kept, [(remote(1), 2, vec![0x40, 1]), (remote(5), 2, vec![0xc0, 5])]);
		assert_eq!(
			drain(&feed),
			[
				(remote(2), CHECK.to_vec()),
				(remote(3), vec![0x16, 0xfe, 0xfd]),
				(remote(4), vec![0x80, 0x00]),
			]
		);
		assert_eq!(demux.counters().get(Discard::Stun), 1);
		assert_eq!(demux.counters().get(Discard::Unknown), 1);
	}

	#[test]
	fn a_mixed_batch_keeps_its_stride() {
		let demux = Demux::default();
		let feed = demux.webrtc();
		let kept = split(
			&demux.divert(),
			&[(remote(1), &[&[0x40, 1, 1], &[0x80, 2, 2], &[0x41, 3, 3], &[0x42, 4]])],
		);

		assert_eq!(kept, [(remote(1), 3, vec![0x40, 1, 1, 0x41, 3, 3, 0x42, 4])]);
		assert_eq!(drain(&feed), [(remote(1), vec![0x80, 2, 2])]);
	}

	#[test]
	fn a_pinned_remote_reaches_webrtc_whatever_it_sends() {
		let demux = Demux::default();
		let feed = demux.webrtc();
		let pin = feed.pin(remote(1));
		let kept = split(
			&demux.divert(),
			&[(remote(1), &[&[0x40, 1]]), (remote(2), &[&[0x40, 2]])],
		);
		assert_eq!(kept, [(remote(2), 2, vec![0x40, 2])]);
		assert_eq!(drain(&feed), [(remote(1), vec![0x40, 1])]);

		drop(pin);
		let kept = split(&demux.divert(), &[(remote(1), &[&[0x40, 1]])]);
		assert_eq!(kept.len(), 1);
	}

	#[test]
	fn webrtc_traffic_waits_for_a_feed() {
		let demux = Demux::default();
		let divert = demux.divert();
		let rtp: &[(SocketAddr, &[&[u8]])] = &[(remote(1), &[&[0x80, 0]])];

		// Nobody reads it yet, so nothing is held for later.
		assert!(split(&divert, rtp).is_empty());
		assert_eq!(demux.counters().get(Discard::Unclaimed), 1);

		let feed = demux.webrtc();
		split(&divert, rtp);
		drop(feed);
		split(&divert, rtp);
		assert_eq!(demux.counters().get(Discard::Unclaimed), 2);

		// A new feed starts clean, without the datagram the dropped one left.
		let feed = demux.webrtc();
		assert!(drain(&feed).is_empty());
	}

	#[test]
	fn a_flooding_source_overflows_alone() {
		let demux = Demux::default();
		let feed = demux.webrtc();
		let divert = demux.divert();
		let big = [0x80; 1024];
		// Flood from one source until it is refused, which must happen before the queue fills.
		for _ in 0..CAPACITY / big.len() {
			split(&divert, &[(remote(1), &[&big])]);
			if demux.counters().get(Discard::Overflow) > 0 {
				break;
			}
		}
		let overflow = demux.counters().get(Discard::Overflow);
		assert!(overflow > 0);

		split(&divert, &[(remote(2), &[&big])]);
		assert_eq!(demux.counters().get(Discard::Overflow), overflow);
		assert_eq!(drain(&feed).last().map(|(remote, _)| *remote), Some(remote(2)));
	}

	/// The start of an SRT caller's induction: the handshake header, HSv4, a datagram socket,
	/// and handshake type 1, padded to a handshake's length.
	fn induction() -> Vec<u8> {
		let mut packet = vec![0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x55, 0, 0, 0, 0];
		packet.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
		packet.resize(64, 0);
		packet
	}

	/// A listening socket that never receives and counts what it sends.
	#[derive(Debug)]
	struct Stub {
		local: SocketAddr,
		sent: Arc<std::sync::atomic::AtomicUsize>,
	}

	impl AsyncUdpSocket for Stub {
		fn poll_recv(
			&self,
			_cx: &mut Context<'_>,
			_bufs: &mut [IoSliceMut<'_>],
			_meta: &mut [RecvMeta],
		) -> Poll<io::Result<usize>> {
			Poll::Pending
		}

		fn try_send(&self, _transmit: &Transmit<'_>) -> io::Result<()> {
			self.sent.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			Ok(())
		}

		fn poll_writable(&self, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
			Poll::Ready(Ok(()))
		}

		fn local_addr(&self) -> io::Result<SocketAddr> {
			Ok(self.local)
		}
	}

	fn local(port: u16) -> SocketAddr {
		SocketAddr::from(([127, 0, 0, 1], port))
	}

	/// A listening socket of `demux`'s on `port`: its receive half, the slot its endpoint
	/// releases, and how many datagrams it sent.
	fn bind(demux: &Demux, port: u16) -> (Divert, Arc<Slot>, Arc<std::sync::atomic::AtomicUsize>) {
		let divert = demux.divert();
		let sent = Arc::default();
		let stub = Stub {
			local: local(port),
			sent: Arc::clone(&sent),
		};
		let slot = Arc::new(Slot::new(Box::new(stub)));
		demux.answer(slot.clone(), local(port));
		(divert, slot, sent)
	}

	fn answer(srt: &Srt) {
		let transmit = Transmit {
			destination: remote(1),
			ecn: None,
			contents: &[0x80, 0],
			segment_size: None,
			src_ip: None,
		};
		assert!(matches!(
			srt.poll_send(&kio::Waiter::noop(), &transmit),
			Poll::Ready(Ok(()))
		));
	}

	fn drain_srt(feed: &Srt) -> Vec<(SocketAddr, Vec<u8>)> {
		std::iter::from_fn(|| match feed.poll_recv(&kio::Waiter::noop()) {
			Poll::Ready(Some(datagram)) => Some((datagram.remote, datagram.data.to_vec())),
			_ => None,
		})
		.collect()
	}

	/// An SRT handshake reaches the SRT feed, then its pin carries the session's data packets,
	/// which look like QUIC, while a new address's QUIC still reaches the endpoint.
	#[test]
	fn an_srt_session_reaches_its_feed_beside_quic() {
		let demux = Demux::default();
		let webrtc = demux.webrtc();
		let (divert, _slot, _sent) = bind(&demux, 443);
		let srt = demux.srt().unwrap();
		assert_eq!(srt.local_addr(), local(443));
		let induction = induction();
		let kept = split(&divert, &[(remote(1), &[&induction])]);
		assert!(kept.is_empty());
		assert_eq!(drain_srt(&srt), [(remote(1), induction.clone())]);

		let pin = srt.pin(remote(1));
		let kept = split(
			&divert,
			&[(remote(1), &[&[0x40, 1], &[0x80, 2]]), (remote(2), &[&[0x40, 3]])],
		);
		assert_eq!(kept, [(remote(2), 2, vec![0x40, 3])]);
		assert_eq!(
			drain_srt(&srt),
			[(remote(1), vec![0x40, 1]), (remote(1), vec![0x80, 2])]
		);
		assert!(drain(&webrtc).is_empty());

		drop(pin);
		let kept = split(&divert, &[(remote(1), &[&[0x40, 1]])]);
		assert_eq!(kept.len(), 1);
	}

	/// A link-local caller is answered through its interface, so its scope survives the split,
	/// while an IPv4-mapped one folds to IPv4.
	#[test]
	fn a_link_local_sender_keeps_its_scope() {
		let demux = Demux::default();
		let (divert, _slot, _sent) = bind(&demux, 443);
		let srt = demux.srt().unwrap();
		let scoped = SocketAddr::V6(std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 9, 0, 3));
		let mapped = "[::ffff:192.0.2.1]:9".parse().unwrap();
		let induction = induction();
		for (from, want) in [(scoped, scoped), (mapped, remote(9))] {
			split(&divert, &[(from, &[&induction])]);
			assert_eq!(drain_srt(&srt), [(want, induction.clone())]);
		}
	}

	#[test]
	fn srt_traffic_waits_for_a_feed() {
		let demux = Demux::default();
		let _webrtc = demux.webrtc();
		let (divert, _slot, _sent) = bind(&demux, 443);
		let induction = induction();
		split(&divert, &[(remote(1), &[&induction])]);
		assert_eq!(demux.counters().get(Discard::Unclaimed), 1);

		// The WebRTC feed's queue is not the SRT feed's.
		let srt = demux.srt().unwrap();
		split(&divert, &[(remote(1), &[&[0x16, 0xfe, 0xfd]])]);
		assert!(drain_srt(&srt).is_empty());
		split(&divert, &[(remote(1), &[&induction])]);
		assert_eq!(drain_srt(&srt).len(), 1);
	}

	/// One SRT listener reads a port at a time, whichever clone asked, and another may take
	/// over once it drops, starting clean.
	#[test]
	fn the_srt_feed_is_exclusive() {
		let demux = Demux::default();
		assert!(demux.srt().is_none(), "no socket is bound yet");
		let (divert, _slot, _sent) = bind(&demux, 443);
		let first = demux.srt().unwrap();
		assert!(demux.clone().srt().is_none());

		split(&divert, &[(remote(1), &[&induction()])]);
		drop(first);
		let second = demux.srt().unwrap();
		assert!(drain_srt(&second).is_empty());
		split(&divert, &[(remote(1), &[&induction()])]);
		assert_eq!(drain_srt(&second).len(), 1);
	}

	/// The SRT feed ends with the listening sockets, even while a demux clone is kept, as an
	/// embedded relay keeps one, and none can be taken once they are released.
	#[test]
	fn the_srt_feed_ends_with_the_sockets_despite_a_clone() {
		let demux = Demux::default();
		let (divert, slot, _sent) = bind(&demux, 443);
		let srt = demux.srt().unwrap();
		let _pin = srt.pin(remote(1));
		let waiter = kio::Waiter::noop();
		assert!(srt.poll_recv(&waiter).is_pending());

		slot.release();
		drop(divert);
		assert!(matches!(srt.poll_recv(&waiter), Poll::Ready(None)));
		assert!(demux.srt().is_none());
		// Its pins went with the sockets.
		assert_eq!(demux.shared.flows.route(remote(1), &[0x40]), Route::Quic);
	}

	/// Sockets bound after a feed's are released get their own feed, which the old one, still
	/// held with its pin, neither blocks, reads from, answers through, nor routes for.
	#[test]
	fn a_rebind_leaves_the_old_srt_feed_behind() {
		let demux = Demux::default();
		let (divert, slot, _sent) = bind(&demux, 443);
		let old = demux.srt().unwrap();
		let pin = old.pin(remote(1));
		slot.release();
		drop(divert);

		let (divert, _slot, sent) = bind(&demux, 444);
		let new = demux.srt().unwrap();
		assert_eq!(new.local_addr(), local(444));
		assert!(demux.srt().is_none(), "the new sockets' feed is taken");

		// The old pin no longer routes, so the address's QUIC reaches the new endpoint.
		assert_eq!(split(&divert, &[(remote(1), &[&[0x40, 1]])]).len(), 1);
		// A pin taken on the old feed now is inert too.
		let late = old.pin(remote(2));
		assert_eq!(split(&divert, &[(remote(2), &[&[0x40, 2]])]).len(), 1);

		split(&divert, &[(remote(3), &[&induction()])]);
		assert!(matches!(old.poll_recv(&waiter()), Poll::Ready(None)));
		assert_eq!(drain_srt(&new).len(), 1);

		answer(&old);
		assert_eq!(
			sent.load(std::sync::atomic::Ordering::Relaxed),
			0,
			"the old feed answered through the new socket"
		);
		answer(&new);
		assert_eq!(sent.load(std::sync::atomic::Ordering::Relaxed), 1);

		// The new feed pins the same address, and the old guards dropping later leave it pinned.
		let _pin = new.pin(remote(1));
		drop((pin, late));
		assert!(split(&divert, &[(remote(1), &[&[0x40, 1]])]).is_empty());
		assert_eq!(drain_srt(&new).len(), 1);
	}

	fn waiter() -> kio::Waiter {
		kio::Waiter::noop()
	}

	#[test]
	fn the_feed_ends_with_the_listener() {
		let demux = Demux::default();
		let feed = demux.webrtc();
		let divert = demux.divert();
		split(&divert, &[(remote(1), &[&[0x80, 0]])]);
		drop(demux);

		// The listening socket still diverts, so the feed stays open.
		let waiter = kio::Waiter::noop();
		assert!(matches!(feed.poll_recv(&waiter), Poll::Ready(Some(_))));
		assert!(feed.poll_recv(&waiter).is_pending());

		// What was queued still arrives, then the end.
		split(&divert, &[(remote(1), &[&[0x80, 0]])]);
		drop(divert);
		assert!(matches!(feed.poll_recv(&waiter), Poll::Ready(Some(_))));
		assert!(matches!(feed.poll_recv(&waiter), Poll::Ready(None)));
	}
}
