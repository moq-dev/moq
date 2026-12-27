use std::net::{TcpListener, TcpStream, UdpSocket};

use super::*;

fn socket() -> (UdpSocket, SocketAddr) {
	let socket = UdpSocket::bind("127.0.0.1:0").expect("bind");
	let addr = socket.local_addr().expect("local addr");
	(socket, addr)
}

#[test]
fn a_retained_handle_is_still_open() {
	let (socket, addr) = socket();
	let owned = udp(addr);
	assert_eq!(owned.len(), 1);

	let retained = socket.try_clone().expect("clone");
	drop(socket);
	assert_eq!(still_open(&owned), owned, "a leaked handle went unnoticed");

	drop(retained);
	assert_eq!(still_open(&owned), HashSet::new());
}

/// Bound beside the owner rather than after it, so nothing else can take the port in between.
#[test]
fn an_unrelated_occupant_is_not_the_owner() {
	let (socket, addr) = socket();
	let owned = udp(addr);

	socket2::SockRef::from(&socket).set_reuse_port(true).expect("reuseport");
	let occupant = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None).expect("socket");
	occupant.set_reuse_port(true).expect("reuseport");
	occupant.bind(&addr.into()).expect("bind the same address");
	drop(socket);

	assert_eq!(
		still_open(&owned),
		HashSet::new(),
		"the occupant was taken for the owner"
	);
	let occupied = udp(addr);
	assert_eq!(occupied.len(), 1, "the occupant holds the address");
	assert!(occupied.is_disjoint(&owned));
}

/// A scan must not hold open what another thread closes under it, or it fails that thread's
/// check for a socket its owner did close.
#[test]
fn a_scan_does_not_retain_what_it_inspects() {
	let (socket, addr) = socket();
	let owned = udp(addr);

	let mut socket = Some(socket);
	let found = bound(libc::SOCK_DGRAM, addr, |_| {
		drop(socket.take().expect("one descriptor on the address"));
		assert_eq!(still_open(&owned), HashSet::new(), "the scan kept the socket open");
	});
	assert!(socket.is_none(), "the scan never reached the socket");
	assert_eq!(found, HashSet::new(), "a socket closed during the scan is not held");
}

#[test]
fn only_listeners_count_for_tcp() {
	let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
	let addr = listener.local_addr().expect("local addr");
	let _client = TcpStream::connect(addr).expect("connect");
	let (_accepted, _) = listener.accept().expect("accept");

	let owned = tcp_listeners(addr);
	assert_eq!(owned.len(), 1);
	assert_eq!(udp(addr), HashSet::new());
	drop(listener);
	assert_eq!(still_open(&owned), HashSet::new());
	assert_eq!(tcp_listeners(addr), HashSet::new());
}
