//! A GRO batch the event loop reads late: its lag stays out of the peer's RTT, and its one
//! kernel stamp reaches the peer as one receive timestamp.

use std::{
	collections::VecDeque,
	future::Future,
	io::{self, IoSliceMut},
	net::{IpAddr, Ipv4Addr, SocketAddr},
	num::NonZeroU32,
	pin::Pin,
	sync::{Arc, Mutex},
	task::{Context, Poll},
	time::Duration,
};

use kio::clock::{Instant, Sleep, Wall};
use kuic_sock::udp::{RecvMeta, Transmit};
use moq_tokio::quic::driver::{
	endpoint::{AsyncUdpSocket, Endpoint},
	send,
	sim::{self, Network},
};

const SERVER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 443);
const CLIENT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 4433);

const LATENCY: Duration = Duration::from_millis(20);
/// How long the server's event loop takes to read a batch, under the `max_ack_delay` that is the
/// most a peer subtracts from the RTT
const LAG: Duration = Duration::from_millis(20);
/// Same-size packets in each burst, which arrive as one GRO batch
const SEGMENTS: usize = 3;
const BURSTS: usize = 20;

/// A socket whose reader lags behind each arrival, by when the kernel coalesced
/// each run of one size into a single stamped GRO batch
#[derive(Debug)]
struct Lagging {
	socket: sim::Socket,
	/// How long the event loop takes to read an arrival
	lag: Arc<Mutex<Duration>>,
	held: Mutex<Held>,
}

#[derive(Debug, Default)]
struct Held {
	datagrams: VecDeque<(Instant, Wall, RecvMeta, Vec<u8>)>,
	/// Until when the batch being waited for is held, kept across polls: a new timer each time
	/// would look like progress nothing woke the reader for
	sleep: Option<(Instant, Pin<Box<Sleep>>)>,
}

impl AsyncUdpSocket for Lagging {
	fn poll_recv(
		&self,
		cx: &mut Context<'_>,
		bufs: &mut [IoSliceMut<'_>],
		meta: &mut [RecvMeta],
	) -> Poll<io::Result<usize>> {
		let held = &mut *self.held.lock().unwrap();
		let mut buf = [0; 2048];
		let mut one = [RecvMeta::default()];
		while let Poll::Ready(received) = self.socket.poll_recv(cx, &mut [IoSliceMut::new(&mut buf)], &mut one) {
			assert_eq!(received?, 1);
			let contents = buf[..one[0].len].to_vec();
			held.datagrams
				.push_back((kio::clock::now(), Wall::now(), one[0], contents));
		}
		let Some(&(arrived, stamp, first, _)) = held.datagrams.front() else {
			return Poll::Pending;
		};
		let read = arrived.saturating_add(*self.lag.lock().unwrap());
		if kio::clock::now() < read {
			if held.sleep.as_ref().is_none_or(|(until, _)| *until != read) {
				held.sleep = Some((read, Box::pin(kio::clock::sleep_until(read))));
			}
			let (_, sleep) = held.sleep.as_mut().expect("set above");
			if sleep.as_mut().poll(cx).is_pending() {
				return Poll::Pending;
			}
		}
		meta[0] = first;
		meta[0].timestamp = stamp.checked_duration_since(Wall::UNIX_EPOCH);
		meta[0].len = 0;
		while let Some((_, _, next, contents)) = held.datagrams.front()
			&& (next.addr, next.stride) == (first.addr, first.stride)
			&& meta[0].len + contents.len() <= bufs[0].len()
		{
			bufs[0][meta[0].len..][..contents.len()].copy_from_slice(contents);
			meta[0].len += contents.len();
			held.datagrams.pop_front();
		}
		Poll::Ready(Ok(1))
	}

	fn try_send(&self, transmit: &Transmit<'_>) -> io::Result<()> {
		self.socket.try_send(transmit)
	}

	fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		self.socket.poll_writable(cx)
	}

	fn local_addr(&self) -> io::Result<SocketAddr> {
		self.socket.local_addr()
	}

	fn max_receive_segments(&self) -> usize {
		SEGMENTS
	}

	fn may_fragment(&self) -> bool {
		self.socket.may_fragment()
	}
}

/// How many packets each ACK newly acknowledged, and how many of those it carried a receive
/// timestamp for
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<(usize, usize)>>>);

impl kongest::Factory for Recorder {
	fn build(self: Arc<Self>, _: kongest::Init) -> Box<dyn kongest::Controller> {
		Box::new((*self).clone())
	}
}

impl kongest::Controller for Recorder {
	fn on_sent(&mut self, _: kongest::Sent, _: &mut kongest::Packet) {}
	fn on_ack(&mut self, ack: kongest::Ack<'_>, _: &mut kongest::Delivery) {
		let stamped = ack.packets.iter().filter(|packet| packet.received.is_some()).count();
		self.0.lock().unwrap().push((ack.packets.len(), stamped));
	}
	fn on_loss(&mut self, _: kongest::Loss<'_>, _: &kongest::Delivery) {}
	fn on_ce(&mut self, _: kongest::Ce) {}
	fn on_mtu_update(&mut self, _: u16) {}
	/// Small enough to ask for an ACK of every third packet, so a burst's leaves at once
	fn window(&self) -> u64 {
		8 * 1200
	}
	fn pace(&mut self, _: kongest::Instant, _: u64) -> Option<kongest::Instant> {
		None
	}
	fn clone_box(&self) -> Box<dyn kongest::Controller> {
		Box::new(self.clone())
	}
}

#[test]
fn a_late_gro_batch_has_one_arrival() {
	kio::clock::sim::run(async {
		let network = Network::new(1);
		for (from, to) in [(CLIENT, SERVER), (SERVER, CLIENT)] {
			network.path(from, to, |path| path.latency = LATENCY);
		}
		let acks = Recorder::default();
		let (server_config, mut client_config) = super::sim::tls("gro");
		client_config.transport.receive_timestamps = NonZeroU32::new(32);
		client_config.transport.congestion = Arc::new(acks.clone());
		client_config.transport.mtu_discovery = false;

		// The handshake measures the path alone, so the RTT floor holds no lag
		let lag = Arc::new(Mutex::new(Duration::ZERO));
		let socket = Lagging {
			socket: network.bind(SERVER),
			lag: lag.clone(),
			held: Default::default(),
		};
		let socket: Box<dyn AsyncUdpSocket> = Box::new(socket);
		let server = Endpoint::new(super::sim::endpoint(1, 1).with_server(server_config), socket).unwrap();
		let client = Endpoint::new(super::sim::endpoint(1, 2), network.bind(CLIENT)).unwrap();
		let accept = async { server.accept().await.unwrap().accept().unwrap().await.unwrap() };
		let connect = async {
			client
				.connect(&client_config, SERVER, "localhost")
				.unwrap()
				.await
				.unwrap()
		};
		let (_server, conn) = futures_util::future::join(accept, connect).await;
		kio::clock::sleep(Duration::from_secs(1)).await;

		*lag.lock().unwrap() = LAG;
		acks.0.lock().unwrap().clear();
		for _ in 0..BURSTS {
			// The first packet also carries an ACK, whose size keeps it out of the others' batch
			for _ in 0..1 + SEGMENTS {
				conn.send_datagram(&[0; 1000][..], send::Options::default()).unwrap();
			}
			kio::clock::sleep(Duration::from_millis(200)).await;
		}
		assert_eq!(*acks.0.lock().unwrap(), [(1 + SEGMENTS, 2); BURSTS]);
		let rtt = conn.rtt();
		assert!(
			rtt < 2 * LATENCY + LAG / 10,
			"the RTT {rtt:?} holds the event loop's lag"
		);
	});
}
