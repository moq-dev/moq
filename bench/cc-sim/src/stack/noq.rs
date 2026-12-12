//! moq-noq-proto 1.3.5, what moq 0.21 shipped: CUBIC, or its BBR3 seeded through the vendored copy

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use moq_noq_proto::{
	ClientConfig, Connection, ConnectionHandle, DatagramEvent, Dir, EcnCodepoint, Endpoint, EndpointConfig, FourTuple,
	PathId, ServerConfig, StreamId, TransportConfig, VarInt,
	congestion::{ControllerFactory, CubicConfig},
	crypto::rustls::{QuicClientConfig, QuicServerConfig},
};

use super::{CLIENT, Lost, MAX_DATAGRAMS, Outgoing, Read, SERVER, SERVER_NAME, Seeds, Side, Stats, WINDOW};
use crate::observe::Observed;
use crate::vendor::noq_bbr3::Bbr3Config;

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
	/// The client's streams, in open order
	streams: Vec<StreamId>,
	/// The server's streams not yet read to their end
	readers: Vec<StreamId>,
	/// Bytes the server read in order, per stream
	totals: BTreeMap<u64, u64>,
	/// Set for BBR, whose connection hides the controller
	observed: Option<Arc<Observed>>,
	buf: Vec<u8>,
}

impl Pair {
	pub fn connect(epoch: Instant, seeds: Seeds, bbr: bool) -> Box<dyn super::Pair> {
		let (cert, key) = super::certificate();
		let observed = bbr.then(super::observed);
		// The server runs the same controller, but reports to an observer nothing reads: the
		// sender's estimate picks the rung, and the server sends only control frames.
		let transport = |observed: Option<Arc<Observed>>| {
			let mut transport = TransportConfig::default();
			let window = VarInt::from_u64(WINDOW).unwrap();
			transport
				.stream_receive_window(window)
				.receive_window(window)
				.send_window(WINDOW)
				.mtu_discovery_config(None)
				.enable_segmentation_offload(false);
			let factory: Arc<dyn ControllerFactory + Send + Sync> = match observed {
				Some(observed) => {
					let mut config = Bbr3Config::default();
					config.seed = seeds.controller;
					config.observed = observed;
					Arc::new(config)
				}
				None => Arc::new(CubicConfig::default()),
			};
			transport.congestion_controller_factory(factory);
			Arc::new(transport)
		};

		let tls = rustls::ServerConfig::builder_with_provider(super::ring())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_no_client_auth()
			.with_single_cert(vec![cert.clone()], key)
			.unwrap();
		let mut server_config = ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
		server_config.transport_config(transport(bbr.then(super::observed)));

		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert).unwrap();
		let tls = rustls::ClientConfig::builder_with_provider(super::ring())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_root_certificates(roots)
			.with_no_client_auth();
		let mut client_config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(tls).unwrap()));
		client_config.transport_config(transport(observed.clone()));

		let mut endpoint = EndpointConfig::default();
		endpoint.rng_seed(Some(seeds.server));
		let server = Endpoint::new(Arc::new(endpoint.clone()), Some(Arc::new(server_config)), false);
		endpoint.rng_seed(Some(seeds.client));
		let mut client = Endpoint::new(Arc::new(endpoint), None, false);
		let conn = client.connect(epoch, client_config, SERVER, SERVER_NAME).unwrap();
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
			observed,
			buf: Vec::new(),
		})
	}

	fn client(&mut self) -> &mut Connection {
		&mut self.client.conn.as_mut().expect("client connection").1
	}
}

impl super::Pair for Pair {
	fn receive(&mut self, to: Side, now: Duration, data: &[u8], ce: bool) {
		let now = self.epoch + now;
		let peer = match to {
			Side::Client => &mut self.client,
			Side::Server => &mut self.server,
		};
		let ecn = Some(if ce { EcnCodepoint::Ce } else { EcnCodepoint::Ect0 });
		let mut buf = Vec::new();
		match peer.endpoint.handle(
			now,
			FourTuple::from_remote(peer.remote),
			ecn,
			BytesMut::from(data),
			&mut buf,
		) {
			Some(DatagramEvent::ConnectionEvent(ch, event)) => {
				let (handle, conn) = peer.conn.as_mut().expect("connection event before accept");
				assert_eq!(*handle, ch);
				conn.handle_event(event);
			}
			Some(DatagramEvent::NewConnection(incoming)) => {
				assert!(peer.conn.is_none(), "a second connection");
				let accepted = peer.endpoint.accept(incoming, now, &mut buf, None).expect("accept");
				peer.conn = Some(accepted);
			}
			Some(DatagramEvent::Response(_)) => panic!("unexpected stateless response"),
			None => {}
		}
	}

	fn poll(&mut self, now: Duration, out: &mut Vec<Outgoing>, reads: &mut Vec<Read>) -> Result<(), Lost> {
		let at = now;
		let now = self.epoch + now;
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
			while let Some(event) = conn.poll() {
				if let moq_noq_proto::Event::ConnectionLost { reason } = event {
					return Err(Lost(format!("{side:?}: {reason}")));
				}
			}
			if side == Side::Server {
				while let Some(id) = conn.streams().accept(Dir::Uni) {
					self.readers.push(id);
				}
				self.readers.retain(|&id| read(conn, id, &mut self.totals, reads, at));
			}
			loop {
				self.buf.clear();
				let Some(transmit) = conn.poll_transmit(now, MAX_DATAGRAMS.try_into().unwrap(), &mut self.buf) else {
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
		[&mut self.client, &mut self.server]
			.into_iter()
			.filter_map(|peer| peer.conn.as_mut()?.1.poll_timeout())
			.min()
			.map(|at| at.saturating_duration_since(self.epoch))
	}

	fn established(&mut self) -> bool {
		[&self.client, &self.server]
			.iter()
			.all(|peer| peer.conn.as_ref().is_some_and(|(_, conn)| !conn.is_handshaking()))
	}

	fn open(&mut self) -> u64 {
		let id = self.client().streams().open(Dir::Uni).expect("stream credit");
		self.streams.push(id);
		self.streams.len() as u64 - 1
	}

	fn write(&mut self, stream: u64, data: &[u8]) -> usize {
		let id = self.streams[stream as usize];
		self.client().send_stream(id).write(data).unwrap_or(0)
	}

	fn finish(&mut self, stream: u64) {
		let id = self.streams[stream as usize];
		self.client().send_stream(id).finish().expect("finish");
	}

	fn reset(&mut self, stream: u64) {
		let id = self.streams[stream as usize];
		// Fails only once the stream is fully acknowledged, with nothing left to abandon.
		let _ = self.client().send_stream(id).reset(VarInt::from_u32(0));
	}

	fn stats(&mut self) -> Stats {
		let path = self.client().path_stats(PathId::ZERO).expect("the first path");
		Stats {
			rtt: path.rtt,
			cwnd: path.cwnd,
			bandwidth: self.observed.as_ref().map(|o| super::load(&o.bandwidth)),
			probe_rtt_entries: self.observed.as_ref().map(|o| super::load(&o.probe_rtt_entries)),
			probe_bytes: None,
		}
	}

	fn set_probe_target(&mut self, _bytes_per_second: u64) {}
}

/// Reads what `id` holds in order, returning whether it may hold more
fn read(
	conn: &mut Connection,
	id: StreamId,
	totals: &mut BTreeMap<u64, u64>,
	reads: &mut Vec<Read>,
	at: Duration,
) -> bool {
	let mut stream = conn.recv_stream(id);
	// A stream the sender reset and the server already read to the reset is gone.
	let Ok(mut chunks) = stream.read(true) else {
		return false;
	};
	let mut open = true;
	loop {
		match chunks.next(usize::MAX) {
			Ok(Some(chunk)) => super::record(totals, reads, at, id.index(), chunk.bytes.len()),
			Ok(None) => {
				open = false;
				break;
			}
			Err(moq_noq_proto::ReadError::Blocked) => break,
			// The sender reset it: what was read stays read.
			Err(_) => {
				open = false;
				break;
			}
		}
	}
	let _ = chunks.finalize();
	open
}
