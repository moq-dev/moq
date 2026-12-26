use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use super::*;

fn remote(port: u16) -> SocketAddr {
	SocketAddr::from(([192, 0, 2, 1], port))
}

fn local(port: u16) -> SocketAddr {
	SocketAddr::from(([127, 0, 0, 1], port))
}

fn waiter() -> kio::Waiter {
	kio::Waiter::noop()
}

/// The start of an SRT caller's induction: the handshake header, HSv4, a datagram socket,
/// and handshake type 1, padded to a handshake's length.
fn induction() -> Vec<u8> {
	let mut packet = vec![0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x55, 0, 0, 0, 0];
	packet.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
	packet.resize(64, 0);
	packet
}

/// A listening socket that counts what it sends.
#[derive(Debug, Default)]
struct Stub {
	sent: AtomicUsize,
	released: AtomicBool,
	full: AtomicBool,
}

impl Stub {
	fn sent(&self) -> usize {
		self.sent.load(Ordering::Relaxed)
	}

	fn release(&self) {
		self.released.store(true, Ordering::Relaxed);
	}
}

impl Socket for Stub {
	fn poll_send(&self, _waiter: &kio::Waiter, _transmit: &Transmit<'_>) -> Poll<io::Result<()>> {
		if self.full.load(Ordering::Relaxed) {
			return Poll::Pending;
		}
		self.sent.fetch_add(1, Ordering::Relaxed);
		Poll::Ready(Ok(()))
	}

	fn is_released(&self) -> bool {
		self.released.load(Ordering::Relaxed)
	}
}

/// A listening socket of `demux`'s on `port`, and what its runtime sends through.
fn bind(demux: &Demux, port: u16) -> (Listener, Arc<Stub>) {
	let listener = Listener::new(demux);
	let stub = Arc::<Stub>::default();
	listener.attach(stub.clone(), local(port), None);
	(listener, stub)
}

fn transmit(destination: SocketAddr) -> Transmit<'static> {
	Transmit {
		destination,
		ecn: None,
		contents: &[0x80, 0],
		segment_size: None,
		src_ip: None,
	}
}

fn answer(srt: &Srt) {
	assert!(matches!(
		srt.poll_send(&waiter(), &transmit(remote(1))),
		Poll::Ready(Ok(()))
	));
}

fn drain(recv: impl Fn(&kio::Waiter) -> Poll<Option<Datagram>>) -> Vec<(SocketAddr, Vec<u8>)> {
	std::iter::from_fn(|| match recv(&waiter()) {
		Poll::Ready(Some(datagram)) => Some((datagram.remote, datagram.data.to_vec())),
		_ => None,
	})
	.collect()
}

#[test]
fn a_pinned_remote_reaches_webrtc_whatever_it_sends() {
	let demux = Demux::default();
	let feed = demux.webrtc();
	let listener = Listener::new(&demux);
	let pin = feed.pin(remote(1));
	assert!(listener.divert(remote(1), None, &[0x40, 1]));
	assert!(!listener.divert(remote(2), None, &[0x40, 2]));
	assert_eq!(drain(|w| feed.poll_recv(w)), [(remote(1), vec![0x40, 1])]);

	drop(pin);
	assert!(!listener.divert(remote(1), None, &[0x40, 1]));
}

#[test]
fn webrtc_traffic_waits_for_a_feed() {
	let demux = Demux::default();
	let listener = Listener::new(&demux);
	let rtp = || assert!(listener.divert(remote(1), None, &[0x80, 0]));

	// Nobody reads it yet, so nothing is held for later.
	rtp();
	assert_eq!(demux.counters().get(Discard::Unclaimed), 1);

	let feed = demux.webrtc();
	rtp();
	drop(feed);
	rtp();
	assert_eq!(demux.counters().get(Discard::Unclaimed), 2);

	// A new feed starts clean, without the datagram the dropped one left.
	let feed = demux.webrtc();
	assert!(drain(|w| feed.poll_recv(w)).is_empty());
}

#[test]
fn a_flooding_source_overflows_alone() {
	let demux = Demux::default();
	let feed = demux.webrtc();
	let listener = Listener::new(&demux);
	let big = [0x80; 1024];
	// Flood from one source until it is refused, which must happen before the queue fills.
	for _ in 0..CAPACITY / big.len() {
		listener.divert(remote(1), None, &big);
		if demux.counters().get(Discard::Overflow) > 0 {
			break;
		}
	}
	let overflow = demux.counters().get(Discard::Overflow);
	assert!(overflow > 0);

	listener.divert(remote(2), None, &big);
	assert_eq!(demux.counters().get(Discard::Overflow), overflow);
	assert_eq!(
		drain(|w| feed.poll_recv(w)).last().map(|(remote, _)| *remote),
		Some(remote(2))
	);
}

/// However small the datagrams, what a flood makes the queue hold is bounded by what it
/// costs to hold, not by the payload bytes alone.
#[test]
fn tiny_datagrams_are_charged_for_their_bookkeeping() {
	let demux = Demux::default();
	let feed = demux.webrtc();
	let listener = Listener::new(&demux);
	for port in 0..u16::MAX {
		for _ in 0..4 {
			listener.divert(remote(port), None, &[0x80]);
		}
	}
	assert!(demux.counters().get(Discard::Overflow) > 0);
	assert!(drain(|w| feed.poll_recv(w)).len() <= CAPACITY / size_of::<Datagram>());
}

/// An SRT handshake reaches the SRT feed, then its pin carries the session's data packets,
/// which look like QUIC, while a new address's QUIC still reaches the endpoint.
#[test]
fn an_srt_session_reaches_its_feed_beside_quic() {
	let demux = Demux::default();
	let webrtc = demux.webrtc();
	let (listener, _socket) = bind(&demux, 443);
	let srt = demux.srt().unwrap();
	assert_eq!(srt.local_addr(), local(443));
	let induction = induction();
	assert!(listener.divert(remote(1), None, &induction));
	assert_eq!(drain(|w| srt.poll_recv(w)), [(remote(1), induction.clone())]);

	let pin = srt.pin(remote(1));
	assert!(listener.divert(remote(1), None, &[0x40, 1]));
	assert!(listener.divert(remote(1), None, &[0x80, 2]));
	assert!(!listener.divert(remote(2), None, &[0x40, 3]));
	assert_eq!(
		drain(|w| srt.poll_recv(w)),
		[(remote(1), vec![0x40, 1]), (remote(1), vec![0x80, 2])]
	);
	assert!(drain(|w| webrtc.poll_recv(w)).is_empty());

	drop(pin);
	assert!(!listener.divert(remote(1), None, &[0x40, 1]));
}

/// A link-local caller is answered through its interface, so its scope survives the split,
/// while an IPv4-mapped one folds to IPv4, as does the local address it reached.
#[test]
fn a_link_local_sender_keeps_its_scope() {
	let demux = Demux::default();
	let (listener, _socket) = bind(&demux, 443);
	let srt = demux.srt().unwrap();
	let scoped = SocketAddr::V6(std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 9, 0, 3));
	let mapped = "[::ffff:192.0.2.1]:9".parse().unwrap();
	let induction = induction();
	for (from, want) in [(scoped, scoped), (mapped, remote(9))] {
		listener.divert(from, Some("::ffff:127.0.0.1".parse().unwrap()), &induction);
		let Poll::Ready(Some(datagram)) = srt.poll_recv(&waiter()) else {
			panic!("the feed holds the induction");
		};
		assert_eq!(datagram.remote, want);
		assert_eq!(datagram.local, Some(local(0).ip()));
		assert_eq!(datagram.data, induction);
	}
}

#[test]
fn srt_traffic_waits_for_a_feed() {
	let demux = Demux::default();
	let _webrtc = demux.webrtc();
	let (listener, _socket) = bind(&demux, 443);
	let induction = induction();
	listener.divert(remote(1), None, &induction);
	assert_eq!(demux.counters().get(Discard::Unclaimed), 1);

	// The WebRTC feed's queue is not the SRT feed's.
	let srt = demux.srt().unwrap();
	listener.divert(remote(1), None, &[0x16, 0xfe, 0xfd]);
	assert!(drain(|w| srt.poll_recv(w)).is_empty());
	listener.divert(remote(1), None, &induction);
	assert_eq!(drain(|w| srt.poll_recv(w)).len(), 1);
}

/// One SRT listener reads a port at a time, whichever clone asked, and another may take
/// over once it drops, starting clean.
#[test]
fn the_srt_feed_is_exclusive() {
	let demux = Demux::default();
	assert!(demux.srt().is_none(), "no socket is bound yet");
	let (listener, _socket) = bind(&demux, 443);
	let first = demux.srt().unwrap();
	assert!(demux.clone().srt().is_none());

	listener.divert(remote(1), None, &induction());
	drop(first);
	let second = demux.srt().unwrap();
	assert!(drain(|w| second.poll_recv(w)).is_empty());
	listener.divert(remote(1), None, &induction());
	assert_eq!(drain(|w| second.poll_recv(w)).len(), 1);
}

/// The SRT feed ends with the listening sockets, even while a demux clone is kept, as an
/// embedded relay keeps one, and none can be taken once they are released.
#[test]
fn the_srt_feed_ends_with_the_sockets_despite_a_clone() {
	let demux = Demux::default();
	let (listener, socket) = bind(&demux, 443);
	let srt = demux.srt().unwrap();
	let _pin = srt.pin(remote(1));
	assert!(srt.poll_recv(&waiter()).is_pending());

	socket.release();
	drop(listener);
	assert!(matches!(srt.poll_recv(&waiter()), Poll::Ready(None)));
	assert!(demux.srt().is_none());
	// Its pins went with the sockets.
	assert_eq!(demux.shared.flows.route(remote(1), &[0x40]), Route::Quic);
}

/// Sockets bound after a feed's are released get their own feed, which the old one, still
/// held with its pin, neither blocks, reads from, answers through, nor routes for.
#[test]
fn a_rebind_leaves_the_old_srt_feed_behind() {
	let demux = Demux::default();
	let (listener, socket) = bind(&demux, 443);
	let old = demux.srt().unwrap();
	let pin = old.pin(remote(1));
	socket.release();
	drop(listener);

	let (listener, socket) = bind(&demux, 444);
	let new = demux.srt().unwrap();
	assert_eq!(new.local_addr(), local(444));
	assert!(demux.srt().is_none(), "the new sockets' feed is taken");

	// The old pin no longer routes, so the address's QUIC reaches the new endpoint.
	assert!(!listener.divert(remote(1), None, &[0x40, 1]));
	// A pin taken on the old feed now is inert too.
	let late = old.pin(remote(2));
	assert!(!listener.divert(remote(2), None, &[0x40, 2]));

	listener.divert(remote(3), None, &induction());
	assert!(matches!(old.poll_recv(&waiter()), Poll::Ready(None)));
	assert_eq!(drain(|w| new.poll_recv(w)).len(), 1);

	answer(&old);
	assert_eq!(socket.sent(), 0, "the old feed answered through the new socket");
	answer(&new);
	assert_eq!(socket.sent(), 1);

	// The new feed pins the same address, and the old guards dropping later leave it pinned.
	let _pin = new.pin(remote(1));
	drop((pin, late));
	assert!(listener.divert(remote(1), None, &[0x40, 1]));
	assert_eq!(drain(|w| new.poll_recv(w)).len(), 1);
}

#[test]
fn the_feed_ends_with_the_listener() {
	let demux = Demux::default();
	let feed = demux.webrtc();
	let listener = Listener::new(&demux);
	listener.divert(remote(1), None, &[0x80, 0]);
	drop(demux);

	// The listening socket still diverts, so the feed stays open.
	assert!(matches!(feed.poll_recv(&waiter()), Poll::Ready(Some(_))));
	assert!(feed.poll_recv(&waiter()).is_pending());

	// What was queued still arrives, then the end.
	listener.divert(remote(1), None, &[0x80, 0]);
	drop(listener);
	assert!(matches!(feed.poll_recv(&waiter()), Poll::Ready(Some(_))));
	assert!(matches!(feed.poll_recv(&waiter()), Poll::Ready(None)));
}

/// A demux kept across any number of rebinds holds only the sockets still bound.
#[test]
fn a_released_socket_is_forgotten() {
	let demux = Demux::default();
	let feed = demux.webrtc();
	for port in 1..100 {
		let (_listener, socket) = bind(&demux, port);
		assert_eq!(feed.local_addr(), Some(local(port)));
		assert_eq!(demux.sockets.0.lock().unwrap().len(), 1);
		socket.release();
		assert_eq!(feed.local_addr(), None);
	}
}

/// Answers leave through the member the kernel gives the peer's datagrams, so one member's
/// thread owns each flow both ways, until that member goes and the rest carry them all.
#[cfg(target_os = "linux")]
#[test]
fn a_member_answers_the_flows_it_receives() {
	let mut group = crate::shard::bind(local(0), 4.try_into().unwrap()).unwrap();
	let members: Vec<_> = std::iter::from_fn(|| group.member().unwrap()).collect();
	let shards: Vec<_> = members.iter().map(|member| member.shard()).collect();

	let demux = Demux::default();
	let feed = demux.webrtc();
	let listener = Listener::new(&demux);
	let sockets: Vec<_> = shards.iter().map(|_| Arc::<Stub>::default()).collect();
	// Attached out of order, so the slot decides rather than the position.
	for at in [2, 0, 3, 1] {
		listener.attach(sockets[at].clone(), group.addr(), Some(shards[at]));
	}
	let sent = || sockets.iter().map(|socket| socket.sent()).collect::<Vec<_>>();

	let mut expected = [0; 4];
	for port in 1..200 {
		let owner = shards[0].owner(remote(port));
		// A mapped address is the same flow.
		let mapped = SocketAddr::new(std::net::Ipv4Addr::new(192, 0, 2, 1).to_ipv6_mapped().into(), port);
		assert_eq!(shards[3].owner(mapped), owner);
		assert!(feed.poll_send(&waiter(), &transmit(remote(port))).is_ready());
		expected[usize::from(owner.index())] += 1;
		assert_eq!(sent(), expected);
	}
	assert!(expected.iter().all(|&sent| sent > 0), "{expected:?}");

	// A full member holds up only its own flows.
	sockets[1].full.store(true, Ordering::Relaxed);
	for port in 1..200 {
		let owned = shards[0].owner(remote(port)) == shards[1];
		assert_eq!(
			feed.poll_send(&waiter(), &transmit(remote(port))).is_pending(),
			owned,
			"port {port}"
		);
	}

	let before = sockets[1].sent();
	sockets[1].release();
	for port in 1..200 {
		assert!(feed.poll_send(&waiter(), &transmit(remote(port))).is_ready());
	}
	assert_eq!(sockets[1].sent(), before);
}
