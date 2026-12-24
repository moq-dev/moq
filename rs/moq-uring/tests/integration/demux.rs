//! One port shared by QUIC, WebRTC and SRT on the ring: what is not QUIC's reaches its feed on
//! another thread, answers leave from the same port through the worker that receives the flow,
//! and neither side starves the other.
//!
//! Everything runs over real loopback sockets. Unsupported local kernels skip loudly; CI_STRICT
//! makes CI refuse them.

#![cfg(feature = "quic")]

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::support::{EchoGroup, echo, echo_client, echoed, worker};
use moq_uring::quic::demux::{Datagram, Demux, Discard, Port, Transmit};
use moq_uring::{quic, udp};

const TIMEOUT: Duration = Duration::from_secs(20);

/// An ICE connectivity check: a STUN Binding request with a USERNAME.
const CHECK: &[u8] = &[
	0x00, 0x01, 0x00, 0x08, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, // header
	0x00, 0x06, 0x00, 0x03, b'a', b':', b'b', 0, // USERNAME
];
/// A public Binding query, which nothing here answers.
const QUERY: &[u8] = &[
	0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12,
];
const RTP: &[u8] = &[0x80, 96, 0, 1, 0, 0, 0, 1, 0x12, 0x34, 0x56, 0x78];
const DTLS: &[u8] = &[22, 0xfe, 0xfd, 0, 0, 0, 0, 0, 0, 0, 0, 0];

/// An SRT caller's induction, as libsrt lays it out.
fn induction() -> Vec<u8> {
	let mut packet = vec![0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x55, 0, 0, 0, 0];
	packet.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
	packet.resize(64, 0);
	packet
}

/// A peer connected to `addr`, so it hears only from there.
async fn peer(addr: SocketAddr) -> tokio::net::UdpSocket {
	let peer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind peer");
	peer.connect(addr).await.expect("connect peer");
	peer
}

/// Answer `datagram` with `contents`, from the address it reached.
fn answer<'a>(datagram: &Datagram, contents: &'a [u8]) -> Transmit<'a> {
	Transmit {
		destination: datagram.remote,
		ecn: Some(kuic_sock::udp::EcnCodepoint::Ect0),
		contents,
		segment_size: None,
		src_ip: datagram.local,
	}
}

/// Run `test` on a tokio runtime, the feeds' side, or skip where the ring cannot run.
fn tokio_side<F: Future<Output = ()>>(name: &str, test: impl FnOnce() -> F) {
	if worker(name).is_none() {
		return;
	}
	let _ = rind_rustls::default_provider().install_default();
	let runtime = tokio::runtime::Builder::new_multi_thread()
		.worker_threads(2)
		.enable_all()
		.build()
		.expect("runtime");
	runtime.block_on(async {
		kio::clock::host_time();
		kio::clock::timeout(TIMEOUT, test()).await.expect("timed out");
	});
}

/// A QUIC session streams throughout while a WebRTC peer and an SRT caller, on IPv4 to a
/// secondary address of a dual-stack wildcard bind, each reach their own feed and hear its
/// answers from the address they sent to.
#[test]
fn one_port_serves_quic_webrtc_and_srt() {
	tokio_side("shared port", || async {
		let demux = Demux::default();
		let webrtc = demux.webrtc();
		let group = EchoGroup::new("[::]:0", 2, Some(&demux));
		let srt = demux.srt().expect("the port is bound");
		assert_eq!(webrtc.local_addr(), Some(group.addr));
		assert_eq!(srt.local_addr(), group.addr);

		let conn = echo_client((Ipv4Addr::LOCALHOST, group.addr.port()).into()).await;
		let payload: Vec<u8> = (0..256 * 1024).map(|i| (i * 31 % 251) as u8).collect();
		let reached = SocketAddr::from(([127, 0, 0, 2], group.addr.port()));

		let media = async {
			let peer = peer(reached).await;
			peer.send(QUERY).await.expect("send");
			for sent in [CHECK, DTLS, RTP] {
				peer.send(sent).await.expect("send");
				let datagram = webrtc.recv().await.expect("feed open");
				assert_eq!(datagram.data, sent);
				assert_eq!(datagram.remote, peer.local_addr().expect("addr"));
				assert_eq!(datagram.local, Some(reached.ip()));
				webrtc.send(&answer(&datagram, b"media")).await.expect("answer");
				let mut buf = [0; 16];
				let len = peer.recv(&mut buf).await.expect("an answer from the address reached");
				assert_eq!(&buf[..len], b"media");
			}
			// Once pinned, whatever it sends is its own, QUIC-shaped or not.
			let pin = webrtc.pin(peer.local_addr().expect("addr"));
			peer.send(&[0x40, 1, 2, 3]).await.expect("send");
			assert_eq!(webrtc.recv().await.expect("feed open").data[..], [0x40, 1, 2, 3]);
			drop(pin);
		};
		let contribution = async {
			let caller = peer(reached).await;
			caller.send(&induction()).await.expect("send");
			let datagram = srt.recv().await.expect("feed open");
			assert_eq!(datagram.data, induction());
			let _pin = srt.pin(datagram.remote);
			srt.send(&answer(&datagram, b"accepted")).await.expect("answer");
			let mut buf = [0; 16];
			let len = caller.recv(&mut buf).await.expect("an answer from the address reached");
			assert_eq!(&buf[..len], b"accepted");
			// SRT data, whose sequence number spans every first byte a data packet has.
			for first in [0x00, 0x16, 0x40, 0x7f] {
				let data = [first, 0, 0, 1, 0x10, 0, 0, 1, 0x12, 0x34, 0x56, 0x78];
				caller.send(&data).await.expect("send");
				assert_eq!(srt.recv().await.expect("feed open").data[..], data);
			}
		};
		let session = async {
			for _ in 0..8 {
				echoed(&conn, &payload).await;
			}
		};
		tokio::join!(media, contribution, session);
		assert_eq!(demux.counters().get(Discard::Stun), 1);
		assert_eq!(demux.counters().get(Discard::Unknown), 0);
		assert_eq!(demux.counters().get(Discard::Overflow), 0);

		// Stopping the workers ends both feeds, and an answer afterwards is lost, not stuck.
		let port = group.addr;
		drop(group);
		assert!(webrtc.local_addr().is_none());
		assert!(srt.recv().await.is_none(), "the SRT feed outlived its sockets");
		drop(demux);
		assert!(webrtc.recv().await.is_none(), "the WebRTC feed outlived its sockets");
		let transmit = Transmit {
			destination: port,
			ecn: None,
			contents: RTP,
			segment_size: None,
			src_ip: None,
		};
		webrtc.send(&transmit).await.expect("lost");
		srt.send(&transmit).await.expect("lost");
	});
}

/// Each peer's answers leave through the worker its datagrams arrive on, beside a QUIC session
/// streaming throughout, so no worker carries another's flows.
#[test]
fn a_worker_answers_the_flows_it_receives() {
	const WORKERS: u16 = 4;
	const PEERS: usize = 32;

	tokio_side("owning worker", || async {
		let demux = Demux::default();
		let webrtc = demux.webrtc();
		let group = EchoGroup::new("127.0.0.1:0", WORKERS, Some(&demux));
		let conn = echo_client(group.addr).await;
		let payload = [7; 4096];
		echoed(&conn, &payload).await;

		// The counters mix the protocols, and the session sends whenever it likes. Its connection
		// IDs keep it on one worker, though, so the others count the peers' traffic alone.
		let traffic = || -> Vec<_> {
			(group.metrics.iter())
				.map(|metrics| metrics.snapshot())
				.map(|counted| (counted.rx_datagrams, counted.tx_datagrams))
				.collect()
		};
		let session = traffic().iter().position(|&counted| counted != (0, 0));
		let session = session.expect("a worker serves the session");

		let peers = async {
			let mut owners = [0; WORKERS as usize];
			let mut expected = traffic();
			for _ in 0..PEERS {
				let peer = peer(group.addr).await;
				let mut buf = [0; 16];
				for _ in 0..4 {
					peer.send(RTP).await.expect("send");
					let datagram = webrtc.recv().await.expect("feed open");
					webrtc.send(&answer(&datagram, b"media")).await.expect("answer");
					peer.recv(&mut buf).await.expect("answered");
				}
				let mut counted = traffic();
				counted[session] = expected[session];
				// A peer no other worker received is the session's worker's, and the others having
				// sent nothing either, so are its answers.
				let owner = (0..counted.len())
					.find(|&at| counted[at].0 != expected[at].0)
					.unwrap_or(session);
				if owner != session {
					expected[owner].0 += 4;
					expected[owner].1 += 4;
				}
				assert_eq!(counted, expected, "worker {owner} received, beside QUIC on {session}");
				owners[owner] += 1;
			}
			owners
		};
		let streaming = async {
			loop {
				echoed(&conn, &payload).await;
			}
		};
		let owners = tokio::select! {
			owners = peers => owners,
			() = streaming => unreachable!("the session streams until the peers finish"),
		};
		assert!(
			owners.iter().filter(|&&peers| peers > 0).count() > 1,
			"one worker took every peer: {owners:?}"
		);
		echoed(&conn, &payload).await;
	});
}

/// One source floods both classes and garbage while nothing reads the feed: it overflows
/// alone, another source still gets in, and a QUIC session on the same worker loses nothing.
#[test]
fn a_flood_overflows_alone() {
	const FLOOD: usize = 20_000;
	/// Far below the receive pool's 256 buffers, with room for the session's own datagrams.
	const BURST: usize = 64;

	tokio_side("flood", || async {
		let demux = Demux::default();
		let webrtc = demux.webrtc();
		let group = EchoGroup::new("127.0.0.1:0", 1, Some(&demux));
		let conn = echo_client(group.addr).await;
		let payload = vec![7; 64 * 1024];

		let flooding = peer(group.addr).await;
		let flooder = flooding.local_addr().expect("addr");
		let mut media = [0; 1200];
		media[..RTP.len()].copy_from_slice(RTP);
		let kinds: [&[u8]; 4] = [&media, QUERY, &[5; 1200], &[0x80]];
		for sent in (0..FLOOD).step_by(BURST) {
			for i in sent..FLOOD.min(sent + BURST) {
				flooding.send(kinds[i % kinds.len()]).await.expect("send");
			}
			// The echo queues behind the burst on the worker's one socket, so its return means the
			// worker took the burst: a sender outrunning the worker cannot fill the pool.
			echoed(&conn, &payload).await;
		}

		let counters = demux.counters();
		assert!(counters.get(Discard::Overflow) > 0, "the flood fit");
		assert!(counters.get(Discard::Stun) > 0);
		assert!(counters.get(Discard::Unknown) > 0);

		let other = peer(group.addr).await;
		let other_addr = other.local_addr().expect("addr");
		other.send(CHECK).await.expect("send");
		let mut held = 0;
		loop {
			let datagram = webrtc.recv().await.expect("feed open");
			if datagram.remote == other_addr {
				assert_eq!(datagram.data, CHECK);
				break;
			}
			assert_eq!(datagram.remote, flooder);
			held += datagram.data.len();
		}
		assert!(held <= 1 << 20, "the flood held {held} bytes");
		// No burst fills the pool, so only a datagram keeping its receive buffer could exhaust it.
		assert_eq!(group.metrics[0].snapshot().rx_exhausted, 0);
	});
}

/// A stack answering as fast as it can, from several tasks, leaves the QUIC session on its
/// worker room to stream, and every answer the port took is sent.
#[test]
fn answers_leave_room_for_quic() {
	tokio_side("answers", || async {
		let demux = Demux::default();
		let webrtc = Arc::new(demux.webrtc());
		let group = EchoGroup::new("127.0.0.1:0", 1, Some(&demux));
		let conn = echo_client(group.addr).await;

		// Sinks nobody reads, so only the port's own backpressure paces the answers.
		let sinks: Vec<_> = (0..4).map(|_| UdpSocket::bind("127.0.0.1:0").expect("bind")).collect();
		let answers = Arc::new(AtomicU64::new(0));
		let answering: Vec<_> = (sinks.iter())
			.map(|sink| {
				let (webrtc, answers) = (webrtc.clone(), answers.clone());
				let destination = sink.local_addr().expect("addr");
				tokio::spawn(async move {
					let mut sent = 0u64;
					loop {
						let transmit = Transmit {
							destination,
							ecn: None,
							contents: &[0x80; 1200],
							segment_size: None,
							src_ip: None,
						};
						webrtc.send(&transmit).await.expect("answer");
						sent += 1;
						answers.fetch_add(1, Ordering::Relaxed);
						if sent.is_multiple_of(64) {
							tokio::task::yield_now().await;
						}
					}
				})
			})
			.collect::<Vec<tokio::task::JoinHandle<()>>>();
		// Neither side stops before both have moved their share, so starving either hangs.
		let mut echoes = 0;
		while echoes < 8 || answers.load(Ordering::Relaxed) <= 10_000 {
			echoed(&conn, &vec![7; 1 << 20]).await;
			echoes += 1;
		}
		for task in answering {
			task.abort();
			let _ = task.await;
		}

		// Answers leave in order, so once this one is out they all are.
		let peer = peer(group.addr).await;
		peer.send(RTP).await.expect("send");
		let datagram = webrtc.recv().await.expect("feed open");
		webrtc.send(&answer(&datagram, b"last")).await.expect("answer");
		let answers = answers.load(Ordering::Relaxed) + 1;
		let mut buf = [0; 16];
		let len = peer.recv(&mut buf).await.expect("answered");
		assert_eq!(&buf[..len], b"last");

		// The worker counts QUIC's datagrams too, of which it sent at least those that arrived.
		let quic = conn.stats().udp_rx.datagrams;
		let sent = group.metrics[0].snapshot().tx_datagrams;
		assert!(
			sent >= quic + answers,
			"sent {sent} of {quic} QUIC datagrams and {answers} answers"
		);
	});
}

/// A lone socket's endpoint would invite peers to grease the QUIC bit, whose packets the
/// split takes for another protocol. On a shared port it must not.
#[test]
fn a_shared_port_never_invites_greasing() {
	let Some(mut worker) = worker("grease") else { return };
	let handle = worker.handle();
	let certs = crate::support::certs().expect("certificates");
	let demux = Demux::default();
	let _webrtc = demux.webrtc();
	let socket = udp::Bound::from(UdpSocket::bind("127.0.0.1:0").expect("bind"));
	let mut config =
		quic::endpoint::Config::default().with_server(quic::server::Config::new(certs.server(&[crate::support::ECHO])));
	config.demux = Some(Port::new(&demux, &socket).expect("port"));
	let socket = handle.udp(socket, Default::default()).expect("socket");
	let server = quic::Endpoint::new(config, socket).expect("endpoint");
	let addr = server.local_addr();
	handle.spawn(echo(handle.clone(), server));

	let dial = quic::client::Config::new(crate::support::client_tls(&[crate::support::ECHO]));
	let socket = handle
		.udp(UdpSocket::bind("127.0.0.1:0").expect("bind"), Default::default())
		.expect("socket");
	worker
		.block_on(crate::support::within(&handle, "the echoes", async {
			let conn = quic::client::connect(socket, &dial, addr, "localhost")
				.await
				.expect("connect");
			for _ in 0..64 {
				let (mut send, mut recv) = conn.open_bi(Default::default()).await.expect("open");
				send.write_all(&b"echo"[..]).await.expect("write");
				drop(send.finish());
				assert_eq!(recv.read_to_end(16).await.expect("read"), b"echo");
			}
		}))
		.expect("worker");
	for &reason in Discard::ALL {
		assert_eq!(demux.counters().get(reason), 0, "{reason:?}");
	}
}

/// An endpoint that ends releases its port, even while a clone of its configuration is kept: the
/// feeds end rather than queue answers for a socket nothing drives, the next socket on the demux
/// gets its own, and the kept port serves nothing again.
#[test]
fn an_ended_endpoint_releases_a_kept_port() {
	let Some(mut worker) = worker("port") else { return };
	let handle = worker.handle();
	let demux = Demux::default();
	let webrtc = demux.webrtc();
	let socket = UdpSocket::bind("127.0.0.1:0").expect("bind");
	let again = udp::Bound::from(socket.try_clone().expect("clone"));
	let socket = udp::Bound::from(socket);
	let mut config = quic::endpoint::Config::default();
	config.demux = Some(Port::new(&demux, &socket).expect("port"));
	let local = socket.local_addr().expect("addr");
	let endpoint =
		quic::Endpoint::new(config.clone(), handle.udp(socket, Default::default()).expect("socket")).expect("endpoint");
	assert_eq!(webrtc.local_addr(), Some(local));
	let srt = demux.srt().expect("the port is bound");
	drop(endpoint);
	worker
		.block_on(crate::support::within(&handle, "the release", async {
			assert!(srt.recv().await.is_none());
		}))
		.expect("worker");
	assert_eq!(webrtc.local_addr(), None);

	let next = udp::Bound::from(UdpSocket::bind("127.0.0.1:0").expect("bind"));
	let port = Port::new(&demux, &next).expect("port");
	let srt = demux.srt().expect("the next socket has a feed of its own");
	assert_eq!(srt.local_addr(), next.local_addr().expect("addr"));
	drop(port);

	drop(demux);
	worker
		.block_on(crate::support::within(&handle, "the WebRTC feed's end", async {
			assert!(webrtc.recv().await.is_none());
		}))
		.expect("worker");

	let again = handle.udp(again, Default::default()).expect("socket");
	quic::Endpoint::new(config, again).expect_err("a port that has served");
}

/// A port names the socket it was made from; an endpoint on another refuses it, since the
/// feeds would answer from an address no peer sent to.
#[test]
fn a_port_serves_only_its_own_socket() {
	let Some(worker) = worker("port") else { return };
	let handle = worker.handle();
	let demux = Demux::default();
	let bound = || udp::Bound::from(UdpSocket::bind("127.0.0.1:0").expect("bind"));
	// Held, or the kernel may give the other its port.
	let own = bound();
	let port = Port::new(&demux, &own).expect("port");
	let mut config = quic::endpoint::Config::default();
	config.demux = Some(port);
	let other = handle.udp(bound(), Default::default()).expect("socket");
	quic::Endpoint::new(config, other).expect_err("a port for another socket");
	assert!(demux.srt().is_none(), "a refused port is released");
}

/// A send pool the answers could drain, or whose buffers a whole answer does not fit, is refused
/// rather than starving QUIC or losing answers.
#[test]
fn a_shared_port_needs_room_for_answers() {
	let Some(worker) = worker("port") else { return };
	let handle = worker.handle();
	let mut shallow = udp::Config::default();
	shallow.tx_buffers_max = 32;
	let mut small = udp::Config::default();
	small.tx_buffer_len = 2048;
	for pool in [shallow, small] {
		let demux = Demux::default();
		let socket = udp::Bound::from(UdpSocket::bind("127.0.0.1:0").expect("bind"));
		let mut config = quic::endpoint::Config::default();
		config.demux = Some(Port::new(&demux, &socket).expect("port"));
		let socket = handle.udp(socket, pool).expect("socket");
		quic::Endpoint::new(config, socket).expect_err("a pool too small to share");
	}
}
