//! kuic: BBR3, its ablations, and CUBIC

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::task::Poll;
use std::time::{Duration, Instant};

use bytes::{Buf, BytesMut};
use kio::Waiter;
use kuic::{
	EcnCodepoint, Limits, client,
	connection::Connection,
	endpoint::{self, Arrival, ConnectionHandle, DatagramEvent, Dial, Endpoint, Received},
	send, server,
	stream::{Dir, Id as StreamId},
	transport,
};

use super::{Ablation, CLIENT, Lost, MAX_DATAGRAMS, Outgoing, Read, SERVER, SERVER_NAME, Seeds, Side, Stats, WINDOW};

/// The controller a kuic pair runs
#[derive(Debug, Clone, Copy)]
pub enum Congestion {
	/// KBR, MoQ's default, with the given extension turned off
	Kbr(Ablation),
	/// MoQ's BBR3 (`CongestionControl::Bbr`), without KBR's RTT step-down
	Bbr3,
	Cubic,
}

struct Peer {
	endpoint: Endpoint,
	conn: Option<(ConnectionHandle, Connection)>,
	/// The address its datagrams come from
	remote: std::net::SocketAddr,
}

pub struct Pair {
	epoch: Instant,
	client: Peer,
	server: Peer,
	streams: Vec<StreamId>,
	readers: Vec<StreamId>,
	totals: BTreeMap<u64, u64>,
	/// ProbeRTT entries, counted under kongest's `_ablation` feature, for BBR3
	probe_rtt_entries: Option<Arc<AtomicU64>>,
	buf: Vec<u8>,
}

impl Pair {
	pub fn connect(epoch: Instant, seeds: Seeds, congestion: Congestion) -> Box<dyn super::Pair> {
		moq_crypto::provider::install_default();
		let (cert, key) = super::certificate();

		let mut transport = transport::Config::default();
		let window = Some(WINDOW.try_into().unwrap());
		let mut limits = Limits::default();
		limits.receive_window = window;
		limits.stream_receive_window = window;
		limits.send_window = window;
		transport.limits = limits;
		transport.mtu_discovery = false;
		transport.segmentation_offload = false;
		let mut probe_rtt_entries = None;
		// The server runs the same controller, but only the client's is counted: the server's
		// sends only control frames.
		let mut server_transport = transport.clone();
		match congestion {
			Congestion::Kbr(_) | Congestion::Bbr3 => {
				let mut config = match congestion {
					Congestion::Kbr(Ablation::None) => kongest::bbr3::Config::kbr(),
					Congestion::Kbr(Ablation::NoSkip) => {
						let mut config = kongest::bbr3::Config::kbr();
						config.probe_rtt_skip(false);
						config
					}
					Congestion::Kbr(Ablation::NoAged) => {
						let mut config = kongest::bbr3::Config::kbr();
						config.aged_estimate(false);
						config
					}
					_ => kongest::bbr3::Config::default(),
				};
				server_transport.congestion = Arc::new(config.clone());
				let entries = Arc::new(AtomicU64::new(0));
				config.probe_rtt_entries(entries.clone());
				probe_rtt_entries = Some(entries);
				transport.congestion = Arc::new(config);
			}
			Congestion::Cubic => {
				transport.congestion = Arc::new(kongest::cubic::Config::default());
				server_transport.congestion = transport.congestion.clone();
			}
		}

		let mut server_config = server::Config::with_single_cert(vec![cert.clone()], key).unwrap();
		server_config.transport = server_transport;
		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert).unwrap();
		let mut client_config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();
		client_config.transport = transport;

		let mut config = endpoint::Config::default();
		config.rng_seed = Some(seeds.server);
		config.server = Some(server_config);
		let server = Endpoint::new(config, false).unwrap();
		let mut config = endpoint::Config::default();
		config.rng_seed = Some(seeds.client);
		let mut client = Endpoint::new(config, false).unwrap();
		let conn = client
			.connect(
				kio::clock::Instant::from_std(epoch),
				Dial {
					config: &client_config,
					remote: SERVER,
					server_name: SERVER_NAME,
				},
			)
			.unwrap();

		Box::new(Self {
			epoch,
			client: Peer {
				endpoint: client,
				conn: Some(conn),
				remote: SERVER,
			},
			server: Peer {
				endpoint: server,
				conn: None,
				remote: CLIENT,
			},
			streams: Vec::new(),
			readers: Vec::new(),
			totals: BTreeMap::new(),
			probe_rtt_entries,
			buf: Vec::new(),
		})
	}

	fn at(&self, now: Duration) -> kio::clock::Instant {
		kio::clock::Instant::from_std(self.epoch + now)
	}

	fn client(&mut self) -> &mut Connection {
		&mut self.client.conn.as_mut().expect("client connection").1
	}
}

impl super::Pair for Pair {
	fn receive(&mut self, to: Side, now: Duration, data: &[u8], ce: bool) {
		let now = self.at(now);
		let peer = match to {
			Side::Client => &mut self.client,
			Side::Server => &mut self.server,
		};
		let received = Received {
			remote: peer.remote,
			local_ip: None,
			ecn: Some(if ce { EcnCodepoint::Ce } else { EcnCodepoint::Ect0 }),
			data: BytesMut::from(data),
			arrival: Some(Arrival { at: now, report: true }),
		};
		let mut buf = Vec::new();
		match peer.endpoint.handle(now, received, &mut buf) {
			Some(DatagramEvent::ConnectionEvent(ch, event)) => {
				let (handle, conn) = peer.conn.as_mut().expect("connection event before accept");
				assert_eq!(*handle, ch);
				conn.handle_event(event);
			}
			Some(DatagramEvent::NewConnection(incoming)) => {
				assert!(peer.conn.is_none(), "a second connection");
				let accepted = peer
					.endpoint
					.accept(incoming, now, &mut buf)
					.map_err(|err| err.cause)
					.expect("accept");
				peer.conn = Some(accepted);
			}
			Some(DatagramEvent::Response(_)) => panic!("unexpected stateless response"),
			None => {}
		}
	}

	fn poll(&mut self, now: Duration, out: &mut Vec<Outgoing>, reads: &mut Vec<Read>) -> Result<(), Lost> {
		let at = now;
		let now = self.at(now);
		let waiter = Waiter::noop();
		for side in [Side::Client, Side::Server] {
			let peer = match side {
				Side::Client => &mut self.client,
				Side::Server => &mut self.server,
			};
			let Some((ch, conn)) = &mut peer.conn else { continue };
			if conn.poll_timeout().is_some_and(|t| t <= now) {
				conn.handle_timeout(now);
			}
			while let Some(event) = conn.poll_endpoint_events() {
				if let Some(event) = peer.endpoint.handle_event(*ch, event) {
					conn.handle_event(event);
				}
			}
			if let Some(error) = conn.error() {
				return Err(Lost(format!("{side:?}: {error}")));
			}
			if side == Side::Server {
				while let Poll::Ready(id) = conn.streams().poll_accept(&waiter, Dir::Uni) {
					self.readers.push(id.expect("accept stream"));
				}
				self.readers
					.retain(|&id| read(conn, &waiter, id, &mut self.totals, reads, at));
			}
			loop {
				self.buf.clear();
				let Poll::Ready(transmit) = conn.poll_transmit(&waiter, now, MAX_DATAGRAMS, &mut self.buf) else {
					break;
				};
				out.push(Outgoing {
					from: side,
					data: self.buf[..transmit.size].to_vec(),
					ect: transmit.ecn.is_some(),
				});
			}
		}
		Ok(())
	}

	fn timeout(&mut self) -> Option<Duration> {
		[&self.client, &self.server]
			.into_iter()
			.filter_map(|peer| peer.conn.as_ref()?.1.poll_timeout())
			.min()
			.map(|at| at.into_std().saturating_duration_since(self.epoch))
	}

	fn established(&mut self) -> bool {
		let waiter = Waiter::noop();
		[&mut self.client, &mut self.server].into_iter().all(|peer| {
			peer.conn
				.as_mut()
				.is_some_and(|(_, conn)| matches!(conn.poll_connected(&waiter), Poll::Ready(Ok(()))))
		})
	}

	fn open(&mut self) -> u64 {
		let waiter = Waiter::noop();
		let options = send::Options {
			group: None,
			priority: 0,
		};
		let Poll::Ready(id) = self.client().streams().poll_open(&waiter, Dir::Uni, options) else {
			panic!("out of stream credit");
		};
		self.streams.push(id.expect("open stream"));
		self.streams.len() as u64 - 1
	}

	fn write(&mut self, stream: u64, data: &[u8]) -> usize {
		let id = self.streams[stream as usize];
		let waiter = Waiter::noop();
		match self.client().send_stream(id).poll_write(&waiter, &mut &data[..]) {
			Poll::Ready(written) => written.expect("write"),
			Poll::Pending => 0,
		}
	}

	fn finish(&mut self, stream: u64) {
		let id = self.streams[stream as usize];
		self.client().send_stream(id).finish().expect("finish");
	}

	fn reset(&mut self, stream: u64) {
		let id = self.streams[stream as usize];
		// Fails only once the stream is fully acknowledged, with nothing left to abandon.
		let _ = self.client().send_stream(id).reset(kuic::VarInt::from_u32(0));
	}

	fn stats(&mut self) -> Stats {
		let path = self.client().stats().path;
		Stats {
			rtt: path.rtt,
			cwnd: path.cwnd,
			bandwidth: path.bandwidth_estimate,
			probe_rtt_entries: self.probe_rtt_entries.as_ref().map(|entries| super::load(entries)),
			probe_bytes: Some(path.sent_bandwidth_probe_bytes),
		}
	}

	fn set_probe_target(&mut self, bytes_per_second: u64) {
		self.client().set_probe_target(bytes_per_second);
	}
}

/// Reads what `id` holds in order, returning whether it may hold more
fn read(
	conn: &mut Connection,
	waiter: &Waiter,
	id: StreamId,
	totals: &mut BTreeMap<u64, u64>,
	reads: &mut Vec<Read>,
	at: Duration,
) -> bool {
	loop {
		let mut stream = conn.recv_stream(id);
		let Poll::Ready(lease) = stream.poll_lease(waiter, 1) else {
			return true;
		};
		// The sender reset it: what was read stays read, and the failed lease freed the stream.
		let Ok(mut lease) = lease else { return false };
		let fin = lease.is_fin();
		let len = lease.remaining();
		super::record(totals, reads, at, id.index(), len);
		lease.advance(len);
		stream.release(lease);
		if fin {
			return false;
		}
	}
}
