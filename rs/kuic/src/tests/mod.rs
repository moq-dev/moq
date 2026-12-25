use crate::cid_generator::HashedConnectionIdGenerator;
use std::{
	collections::{BTreeMap, BTreeSet},
	convert::TryInto,
	iter, mem,
	net::{Ipv4Addr, Ipv6Addr, SocketAddr},
	num::{NonZeroU32, NonZeroU64},
	sync::{
		Arc, Mutex,
		atomic::{AtomicU64, Ordering},
	},
	task::Poll,
};

use assert_matches::assert_matches;
use bytes::{Buf, Bytes, BytesMut};
use hex_literal::hex;
use rand::Rng;
use rind_rustls::default_provider;
use rustls::{
	AlertDescription, RootCertStore,
	pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
	server::WebPkiClientVerifier,
};
use tracing::info;

use super::*;
use crate::{
	Duration, Instant,
	cid_generator::{ConnectionIdGenerator, RandomConnectionIdGenerator},
	congestion::{self, Controller, Factory, Metrics},
	connection::{Connection, Error as ConnectionError, waits::Counter},
	datagram,
	endpoint::{Accepting, ConnectionHandle, DatagramEvent, Dial, Endpoint, Incoming, Received},
	frame::{Datagram, FrameStruct, FrameType},
	packet::{FixedLengthConnectionIdParser, Header, InitialHeader, PacketNumber, PartialDecode, SpaceId},
	range_set::ArrayRangeSet,
	transport_parameters::TransportParameters,
};
mod util;
use util::*;

mod ack_delay;
mod ack_frequency;
mod acked;
mod address_discovery;
mod admission;
pub(crate) mod allocation;
mod characterize;
mod endpoint_paths;
mod foreign;
mod initial_rtt;
mod keep_alive;
mod key_limits;
mod multipath;
mod outage;
mod path_lifecycle;
mod path_schedules;
mod probe;
mod provider;
mod quiesce;
mod rate;
mod realtime;
mod rebinding;
mod receive_ts;
mod recovery_model;
mod reset_stream_at;
mod retired_cids;
mod scream;
mod sent_history;
mod set_congestion;
mod sim;
mod token;
mod unacked;
mod unprotected;
mod waits;

#[test]
fn pending_incoming_survives_server_config_change() {
	let _guard = subscribe();
	let replacement = server::Config::new(Arc::new(server_crypto_with_alpn(vec!["replacement-only".into()])));
	for replacement in [None, Some(replacement)] {
		let mut pair = Pair::default();
		let client_ch = pair.begin_connect(client_config());
		pair.drive_client();
		let (received, ecn, data) = pair.server.inbound.pop_front().unwrap();
		let mut response = Vec::new();
		let Some(DatagramEvent::NewConnection(incoming)) = pair.server.handle(
			received,
			Received {
				remote: pair.client.addr,
				local_ip: None,
				ecn,
				data: data.clone(),
				arrival: None,
			},
			&mut response,
		) else {
			panic!("expected an incoming connection");
		};

		pair.server.set_server_config(replacement);
		// Retransmitted Initials must still be buffered after the configuration changes.
		assert!(
			pair.server
				.handle(
					received,
					Received {
						remote: pair.client.addr,
						local_ip: None,
						ecn,
						data,
						arrival: None,
					},
					&mut response
				)
				.is_none()
		);
		let server_ch = pair.server.try_accept(incoming, pair.time).unwrap();
		pair.drive();
		for (endpoint, ch) in [(&mut pair.client, client_ch), (&mut pair.server, server_ch)] {
			assert!(is_connected(endpoint.connections.get_mut(&ch).unwrap()));
		}
	}
}

#[test]
fn pending_incoming_can_retry_after_disabling_server() {
	let _guard = subscribe();
	let config = server_config();
	let mut pair = Pair::new(Default::default(), config.clone());
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.server.drive_incoming(pair.time, pair.client.addr);
	let incoming = pair.server.waiting_incoming.pop().unwrap();

	pair.server.set_server_config(None);
	pair.server.retry(incoming, pair.time);
	pair.server.set_server_config(Some(config));
	pair.server.handle_incoming = Box::new(|incoming| {
		assert!(incoming.remote_address_validated());
		IncomingConnectionBehavior::Accept
	});
	pair.drive();
	pair.server.assert_accept();
	assert!(is_connected(pair.client_conn_mut(client_ch)));
}

#[test]
fn version_negotiate_server() {
	let _guard = subscribe();
	let client_addr = "[::2]:7890".parse().unwrap();
	let mut server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let now = Instant::now();
	let mut buf = Vec::with_capacity(server.max_udp_payload_size() as usize);
	// Long-header packet with reserved version number
	let header = hex!("80 0a1a2a3a 04 00000000 04 00000000 00");

	// RFC 9000 §5.2.2: packets too small to initiate a connection are dropped
	let event = server.handle(
		now,
		Received {
			remote: client_addr,
			local_ip: None,
			ecn: None,
			data: header[..].into(),
			arrival: None,
		},
		&mut buf,
	);
	assert!(event.is_none());
	assert!(buf.is_empty());

	let mut packet = header.to_vec();
	packet.resize(MIN_INITIAL_SIZE as usize, 0);
	let event = server.handle(
		now,
		Received {
			remote: client_addr,
			local_ip: None,
			ecn: None,
			data: packet[..].into(),
			arrival: None,
		},
		&mut buf,
	);
	let Some(DatagramEvent::Response(Transmit { .. })) = event else {
		panic!("expected a response");
	};

	assert_ne!(buf[0] & 0x80, 0);
	assert_eq!(&buf[1..15], hex!("00000000 04 00000000 04 00000000"));
	assert!(
		buf[15..]
			.chunks(4)
			.any(|x| { Version::from_wire(u32::from_be_bytes(x.try_into().unwrap())).is_some() })
	);
}

#[test]
fn version_negotiate_client() {
	let _guard = subscribe();
	let server_addr = "[::2]:7890".parse().unwrap();
	// Configure client to use empty CIDs so we can easily hardcode a server version negotiation
	// packet, which multipath refuses
	let cid_generator_factory: fn() -> Box<dyn ConnectionIdGenerator> =
		|| Box::new(RandomConnectionIdGenerator::new(0));
	let mut client = Endpoint::new(
		endpoint::Config {
			cid_generator: Some(Arc::new(cid_generator_factory)),
			..Default::default()
		},
		true,
	)
	.unwrap();
	// The server echoes the first Initial's destination connection ID as its source
	let config = client::Config {
		initial_dst_cid_provider: Arc::new(|| ConnectionId::new(&[0; 8])),
		..one_path_client_config()
	};
	let (_, mut client_ch) = client
		.connect(
			Instant::now(),
			Dial {
				config: &config,
				remote: server_addr,
				server_name: "localhost",
			},
		)
		.unwrap();
	let now = Instant::now();
	let mut buf = Vec::with_capacity(client.max_udp_payload_size() as usize);
	let opt_event = client.handle(
		now,
		Received {
			remote: server_addr,
			local_ip: None,
			ecn: None,
			// Version negotiation packet for reserved version, with empty DCID
			data: hex!(
				"80 00000000 00 08 0000000000000000
                 0a1a2a3a"
			)[..]
				.into(),
			arrival: None,
		},
		&mut buf,
	);
	if let Some(DatagramEvent::ConnectionEvent(_, event)) = opt_event {
		client_ch.handle_event(event);
	}
	assert_matches!(client_ch.error(), Some(ConnectionError::VersionMismatch));
}

#[test]
fn lifecycle() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	assert_matches!(pair.client_conn_mut(client_ch).error(), None);
	assert!(pair.client_conn_mut(client_ch).using_ecn());
	assert!(pair.server_conn_mut(server_ch).using_ecn());

	const REASON: &str = "whee";
	let (server_closed, client_closed) = (Counter::new(), Counter::new());
	assert!(pair.server_conn_mut(server_ch).poll_closed(&server_closed).is_pending());
	assert!(pair.client_conn_mut(client_ch).poll_closed(&client_closed).is_pending());
	info!("closing");
	pair.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.close(pair.time, VarInt(42), REASON.into());
	pair.drive();
	assert_eq!((server_closed.wakes(), client_closed.wakes()), (1, 1));
	assert_matches!(pair.server_conn_mut(server_ch).error(),
                    Some(ConnectionError::ApplicationClosed(
                        ApplicationClose { error_code: VarInt(42), reason }
                    )) if reason == REASON);
	assert_matches!(pair.client_conn_mut(client_ch).error(),
                    Some(ConnectionError::LocallyClosed {
                        code: VarInt(42), reason }
                    ) if reason == REASON);
	assert_eq!(pair.client.known_connections(), 0);
	assert_eq!(pair.client.known_cids(), 0);
	assert_eq!(pair.server.known_connections(), 0);
	assert_eq!(pair.server.known_cids(), 0);
}

/// A datagram sent once the connection is lost, even while its close is still to be written,
/// fails with the loss instead of being queued for a packet that never goes out.
#[test]
fn datagrams_fail_once_lost() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.client_datagrams(client_ch)
		.send(Bytes::from_static(b"live"), Default::default())
		.unwrap();

	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(42), String::new());
	assert_eq!(
		pair.client_datagrams(client_ch)
			.send(Bytes::from_static(b"late"), Default::default()),
		Err(datagram::Error::ConnectionLost)
	);
}

/// Which client datagram a `close_before_the_server_has_the_finished` run loses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LostFlight {
	None,
	/// The one carrying the Finished, sent before the close.
	Finished,
	/// The first close, which the client resends for the server's retransmitted handshake.
	Close,
}

/// A client that closes as soon as it is `Connected`, before its Finished has left, still lets
/// the server complete the handshake and read the application close.
#[test]
fn close_before_the_client_finished_leaves() {
	close_before_the_server_has_the_finished(LostFlight::None);
}

#[test]
fn close_after_the_client_finished_is_lost() {
	close_before_the_server_has_the_finished(LostFlight::Finished);
}

#[test]
fn close_before_the_client_finished_leaves_survives_a_lost_flight() {
	close_before_the_server_has_the_finished(LostFlight::Close);
}

/// Hands the client the server's flight without letting it transmit, as a pacer would.
fn connect_before_the_finished_leaves(pair: &mut Pair, config: client::Config) -> ConnectionHandle {
	let client_ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();

	let mut buf = Vec::new();
	while let Some((recv_time, ecn, packet)) = pair.client.inbound.pop_front() {
		let server = pair.server.addr;
		let Some(DatagramEvent::ConnectionEvent(_, event)) = pair.client.endpoint.handle(
			recv_time,
			Received {
				remote: server,
				local_ip: None,
				ecn,
				data: packet,
				arrival: None,
			},
			&mut buf,
		) else {
			panic!("expected a connection event");
		};
		pair.client_conn_mut(client_ch).handle_event(event);
	}

	let client = pair.client_conn_mut(client_ch);
	assert!(has_handshake_data(client));
	assert!(is_connected(client));
	client_ch
}

/// A client certificate flight that fits the close packet but crowds out the coalesced 1-RTT close
/// falls back to the plain close, instead of resending the flight on every poll of a one-datagram
/// budget and never reaching the close.
#[test]
fn close_before_a_client_certificate_leaves_ends() {
	let _guard = subscribe();
	// Keep the server flight in the packet layout this close-packet sweep measures.
	let provider = client_provider();
	let mut roots = RootCertStore::empty();
	roots.add(CERTIFIED_KEY.cert.der().clone()).unwrap();

	let (mut carried, mut fell_back) = (0, 0);
	// Grow the client certificate by names, sweeping its flight past the room in the close packet.
	for len in (0..1400).step_by(16) {
		let mut names = vec!["localhost".to_string()];
		names.extend((0..len / 50).map(|i| format!("{i:03}{}.test", "a".repeat(42))));
		names.push(format!("{}.test", "b".repeat(len % 50 + 1)));
		let identity = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(names)?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap();

		let mut store = RootCertStore::empty();
		store.add(identity.cert.der().clone()).unwrap();
		let server = rustls::ServerConfig::builder_with_provider(provider.clone())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_client_cert_verifier(
				WebPkiClientVerifier::builder_with_provider(Arc::new(store), provider.clone())
					.build()
					.unwrap(),
			)
			.with_single_cert(
				vec![CERTIFIED_KEY.cert.der().clone()],
				PrivatePkcs8KeyDer::from(CERTIFIED_KEY.signing_key.serialize_der()).into(),
			)
			.unwrap();
		let client = rustls::ClientConfig::builder_with_provider(provider.clone())
			.with_protocol_versions(&[&rustls::version::TLS13])
			.unwrap()
			.with_root_certificates(roots.clone())
			.with_client_auth_cert(
				vec![identity.cert.der().clone()],
				PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der()).into(),
			)
			.unwrap();
		let mut client = client::Config::new(Arc::new(client));
		client.transport = cubic_transport();

		let mut pair = Pair::new(Default::default(), server::Config::new(Arc::new(server)));
		let client_ch = connect_before_the_finished_leaves(&mut pair, client);

		let now = pair.time;
		let client = pair.client_conn_mut(client_ch);
		client.close(now, VarInt(42), String::new());
		let mut transmits = Vec::new();
		let mut buf = Vec::new();
		while transmits.len() <= 2
			&& let Some((transmit, _)) = client.transmit(now, 1, &mut buf)
		{
			let datagram = Bytes::copy_from_slice(&buf[..transmit.size]);
			transmits.push((transmit, datagram));
			buf.clear();
		}
		assert_eq!(transmits.len(), 1, "{len} bytes of names");
		pair.client.outbound.extend(transmits);
		pair.drive();

		let server_ch = pair.server.assert_accept();
		let server = pair.server_conn_mut(server_ch);
		let connected = is_connected(server);
		if connected && let Some(reason) = server.error() {
			assert_matches!(
				reason,
				ConnectionError::ApplicationClosed(ApplicationClose {
					error_code: VarInt(42),
					..
				})
			);
		}
		if connected {
			carried += 1;
		} else {
			fell_back += 1;
		}
	}
	// The sweep covers a flight carried with the close and one too big for it.
	assert!(carried > 0 && fell_back > 0, "{carried} carried, {fell_back} fell back");
}

fn close_before_the_server_has_the_finished(lost: LostFlight) {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = connect_before_the_finished_leaves(&mut pair, client_config());

	const REASON: &str = "whee";
	let now = pair.time;
	let server = pair.server.addr;
	if lost == LostFlight::Finished {
		pair.client.drive(now, server);
		assert!(!pair.client.outbound.is_empty());
		pair.client.outbound.clear();
	}
	pair.client_conn_mut(client_ch).close(now, VarInt(42), REASON.into());
	if lost == LostFlight::Close {
		pair.client.drive(now, server);
		assert!(!pair.client.outbound.is_empty());
		pair.client.outbound.clear();
	}
	pair.drive();

	let server_ch = pair.server.assert_accept();
	let server = pair.server_conn_mut(server_ch);
	assert!(has_handshake_data(server));
	assert!(is_confirmed(server));
	assert!(is_connected(server));
	assert_matches!(server.error(),
                    Some(ConnectionError::ApplicationClosed(
                        ApplicationClose { error_code: VarInt(42), reason }
                    )) if reason == REASON);
}

#[test]
fn stats_include_congestion_controller_bandwidth_estimate() {
	const WINDOW: u64 = 12_000;
	const BANDWIDTH_ESTIMATE: u64 = 4_000_000;

	#[derive(Clone)]
	struct TestController;

	impl Controller for TestController {
		fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

		fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

		fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

		fn on_ce(&mut self, _ce: congestion::Ce) {}

		fn on_mtu_update(&mut self, _new_mtu: u16) {}

		fn window(&self) -> u64 {
			WINDOW
		}

		fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
			None
		}

		fn metrics(&self) -> Metrics {
			let mut metrics = Metrics::new(WINDOW);
			metrics.bandwidth_estimate = Some(BANDWIDTH_ESTIMATE);
			metrics
		}

		fn clone_box(&self) -> Box<dyn Controller> {
			Box::new(self.clone())
		}
	}

	struct TestFactory;

	impl Factory for TestFactory {
		fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
			Box::new(TestController)
		}
	}

	let transport = transport::Config {
		congestion: Arc::new(TestFactory),
		..transport::Config::default()
	};
	let mut config = client_config();
	config.transport = transport;

	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect_with(config);
	let stats = pair.client_conn_mut(client_ch).stats();

	assert_eq!(stats.path.cwnd, WINDOW);
	assert_eq!(stats.path.bandwidth_estimate, Some(BANDWIDTH_ESTIMATE));
}

#[test]
fn server_stateless_reset() {
	let _guard = subscribe();
	let mut secret = [0; 32];
	rand::rng().fill_bytes(&mut secret);
	let endpoint_config = endpoint::Config {
		reset_secret: Some(secret),
		cid_generator: Some(Arc::new(move || Box::new(HashedConnectionIdGenerator::from_key(0)))),
		..endpoint::Config::default()
	};

	let mut pair = Pair::new(endpoint_config.clone(), server_config());
	let (client_ch, _) = pair.connect();
	pair.drive(); // Flush any post-handshake frames
	pair.server.endpoint = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..endpoint_config
		},
		true,
	)
	.unwrap();
	// Force the server to generate the smallest possible stateless reset
	pair.client.connections.get_mut(&client_ch).unwrap().ping();
	info!("resetting");
	pair.drive_client();
	pair.drive_server();
	// The client recognizes the reset before handling it, and not just any short header.
	let (_, _, reset) = pair.client.inbound.back().unwrap();
	assert!(pair.client.endpoint.is_stateless_reset(pair.server.addr, reset));
	assert!(!pair.client.endpoint.is_stateless_reset(pair.server.addr, &[0x40; 64]));
	assert!(!pair.client.endpoint.is_stateless_reset(pair.client.addr, reset));
	pair.drive();
	assert_matches!(pair.client_conn_mut(client_ch).error(), Some(ConnectionError::Reset));
}

/// A reset answering a locally closed connection drains it without reporting a loss beyond the
/// local close's own
#[test]
fn client_stateless_reset() {
	let _guard = subscribe();
	let mut secret = [0; 32];
	rand::rng().fill_bytes(&mut secret);
	let endpoint_config = endpoint::Config {
		reset_secret: Some(secret),
		cid_generator: Some(Arc::new(move || Box::new(HashedConnectionIdGenerator::from_key(0)))),
		..endpoint::Config::default()
	};

	let mut pair = Pair::new(endpoint_config.clone(), server_config());
	let (_, server_ch) = pair.connect();
	pair.client.endpoint = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..endpoint_config
		},
		true,
	)
	.unwrap();
	// Send something big enough to allow room for a smaller stateless reset.
	pair.server
		.connections
		.get_mut(&server_ch)
		.unwrap()
		.close(pair.time, VarInt(42), "x".repeat(128));
	info!("resetting");
	// Step without advancing time, so the reset rather than the close timer drains the server
	pair.drive_server();
	pair.drive_client();
	pair.drive_server();
	let conn = pair.server_conn_mut(server_ch);
	assert!(conn.is_drained());
	assert_matches!(
		conn.error(),
		Some(ConnectionError::LocallyClosed { code: VarInt(42), .. })
	);
}

/// Restart the server from a fresh config built from `restart`, and report whether the client's
/// next packet for the old connection drew a stateless reset
fn restarted_server_resets(restart: &[u8; 32]) -> bool {
	let _guard = subscribe();
	let config = |secret: &[u8; 32]| endpoint::Config {
		reset_secret: Some(*secret),
		..endpoint::Config::default()
	};

	let mut pair = Pair::new(config(&[1; 32]), server_config());
	let (client_ch, _) = pair.connect();
	pair.drive(); // Flush any post-handshake frames
	pair.server.endpoint = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..config(restart)
		},
		true,
	)
	.unwrap();
	pair.client.connections.get_mut(&client_ch).unwrap().ping();
	pair.drive();
	matches!(pair.client_conn_mut(client_ch).error(), Some(ConnectionError::Reset))
}

#[test]
fn reset_secret_survives_a_restart() {
	assert!(restarted_server_resets(&[1; 32]));
}

#[test]
fn reset_secret_must_match() {
	assert!(!restarted_server_resets(&[2; 32]));
}

/// The token a secret gives a connection ID, computed outside this crate: changing it would leave
/// the connections open across an upgrade unanswered.
#[test]
fn reset_secret_derives_a_fixed_token() {
	let config = endpoint::Config {
		reset_secret: Some([0x5a; 32]),
		..endpoint::Config::default()
	};
	let (resolved, _) = config.resolve().unwrap();
	let token = crate::ResetToken::new(&*resolved.reset_key, ConnectionId::new(&[0, 1, 2, 3, 4, 5, 6, 7]));
	assert_eq!(token.to_string(), "942c003a0720ea8021ff8f90ba10ba4e");
}

/// After a restart every peer's next packet draws a reset at once, so a reset secret answers
/// 1000 connections a second, still dropping a packet that arrives within 1ms of the last reset
#[test]
fn reset_secret_resets_connections_each_millisecond() {
	let _guard = subscribe();
	let config = endpoint::Config {
		reset_secret: Some([1; 32]),
		..endpoint::Config::default()
	};
	let (_, mut cids) = config.resolve().unwrap();
	let mut endpoint = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..config
		},
		true,
	)
	.unwrap();

	let interval = Duration::from_millis(1);
	let start = Instant::now();
	let mut buf = Vec::new();
	for i in 0..2_000u16 {
		let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1024 + i);
		let mut packet = vec![0x40];
		packet.extend_from_slice(&cids.generate_cid());
		packet.resize(100, 0);

		let now = start.saturating_add(interval * u32::from(i));
		let event = endpoint.handle(
			now,
			Received {
				remote,
				local_ip: None,
				ecn: None,
				data: packet[..].into(),
				arrival: None,
			},
			&mut buf,
		);
		assert!(
			matches!(event, Some(DatagramEvent::Response(_))),
			"connection {i} was not reset"
		);
		let event = endpoint.handle(
			now.saturating_add(interval / 2),
			Received {
				remote,
				local_ip: None,
				ecn: None,
				data: packet[..].into(),
				arrival: None,
			},
			&mut buf,
		);
		assert!(event.is_none(), "connection {i} was reset twice within 1ms");
	}
}

/// The client reads CONNECTION_CLOSE after the server forgets the connection.
/// The client's reply triggers a reset before the application polls.
#[test]
fn stateless_reset_while_draining_keeps_close_reason() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	const REASON: &str = "not accepted";
	server_closes_and_forgets(&mut pair, server_ch, REASON);

	pair.drive_client();
	assert!(!pair.server.inbound.is_empty(), "client should have answered the close");
	pair.drive_server();
	assert!(
		!pair.client.inbound.is_empty(),
		"server should have sent a stateless reset"
	);
	pair.drive_client();

	assert!(pair.client_conn_mut(client_ch).is_drained());
	assert_eq!(pair.client_conn_mut(client_ch).poll_timeout(), None);
	assert_eq!(pair.client.known_connections(), 0);
	assert_matches!(pair.client_conn_mut(client_ch).error(),
                    Some(ConnectionError::ApplicationClosed(
                        ApplicationClose { error_code: VarInt(42), reason }
                    )) if reason == REASON);
}

/// The application consumes the peer's close reason before the reset is processed.
#[test]
fn stateless_reset_while_draining_is_not_a_second_loss() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	const REASON: &str = "not accepted";
	server_closes_and_forgets(&mut pair, server_ch, REASON);

	let closed = Counter::new();
	assert!(pair.client_conn_mut(client_ch).poll_closed(&closed).is_pending());
	pair.drive_client();
	assert_eq!(closed.wakes(), 1);
	assert_matches!(pair.client_conn_mut(client_ch).error(),
                    Some(ConnectionError::ApplicationClosed(
                        ApplicationClose { error_code: VarInt(42), reason }
                    )) if reason == REASON);

	pair.drive_server();
	assert!(
		!pair.client.inbound.is_empty(),
		"server should have sent a stateless reset"
	);
	pair.drive_client();

	assert!(pair.client_conn_mut(client_ch).is_drained());
	assert_eq!(pair.client_conn_mut(client_ch).poll_timeout(), None);
	assert_eq!(pair.client.known_connections(), 0);
	// The reset neither wakes the closed wait again nor replaces the reason.
	assert_eq!(closed.wakes(), 1);
	assert_matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::ApplicationClosed(ApplicationClose {
			error_code: VarInt(42),
			..
		}))
	);
}

/// Process CONNECTION_CLOSE followed by two resets in one batch. The first reset ends draining;
/// the second reaches the Drained state.
#[test]
fn stateless_reset_after_draining_keeps_close_reason() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	const REASON: &str = "not accepted";
	server_closes_and_forgets(&mut pair, server_ch, REASON);
	let mut unread = mem::take(&mut pair.client.inbound);
	assert_eq!(unread.len(), 1, "the close should be a single datagram");

	for _ in 0..2 {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_client();
		pair.drive_server();
		unread.append(&mut pair.client.inbound);
		// The server sends at most one stateless reset per interval.
		pair.time = pair.time.saturating_add(pair.server.min_reset_interval());
	}
	assert_eq!(unread.len(), 3, "server should have sent two stateless resets");

	// Model the client reading all three datagrams at the current time.
	for (_, ecn, packet) in unread {
		pair.client.inbound.push_back((pair.time, ecn, packet));
	}
	pair.drive_client();

	assert!(pair.client_conn_mut(client_ch).is_drained());
	assert_eq!(pair.client.known_connections(), 0);
	assert_matches!(pair.client_conn_mut(client_ch).error(),
                    Some(ConnectionError::ApplicationClosed(
                        ApplicationClose { error_code: VarInt(42), reason }
                    )) if reason == REASON);
}

/// Leave the server's CONNECTION_CLOSE unread until the server discards its connection state.
fn server_closes_and_forgets(pair: &mut Pair, server_ch: ConnectionHandle, reason: &'static str) {
	pair.drive(); // Flush post-handshake traffic so the close is the only unread datagram.
	let now = pair.time;
	pair.server_conn_mut(server_ch).close(now, VarInt(42), reason.into());
	pair.drive_server();
	assert!(
		!pair.client.inbound.is_empty(),
		"server should have sent its CONNECTION_CLOSE"
	);

	while pair.server.known_connections() > 0 {
		pair.time = pair
			.server
			.next_wakeup()
			.expect("server should have its close timer armed");
		pair.drive_server();
	}

	// Use the client's read time so the reset reaches Draining. With the original timestamp,
	// the draining deadline would expire before the reset is processed.
	for (recv_time, _, _) in &mut pair.client.inbound {
		*recv_time = pair.time;
	}
}

/// Verify that stateless resets are rate-limited
#[test]
fn stateless_reset_limit() {
	let _guard = subscribe();
	let remote = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 42);
	let endpoint_config = endpoint::Config {
		cid_generator: Some(Arc::new(move || Box::new(RandomConnectionIdGenerator::new(8)))),
		..endpoint::Config::default()
	};
	let mut endpoint = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..endpoint_config.clone()
		},
		true,
	)
	.unwrap();
	let time = Instant::now();
	let mut buf = Vec::new();
	let event = endpoint.handle(
		time,
		Received {
			remote,
			local_ip: None,
			ecn: None,
			data: [0u8; 1024][..].into(),
			arrival: None,
		},
		&mut buf,
	);
	assert!(matches!(event, Some(DatagramEvent::Response(_))));
	let event = endpoint.handle(
		time,
		Received {
			remote,
			local_ip: None,
			ecn: None,
			data: [0u8; 1024][..].into(),
			arrival: None,
		},
		&mut buf,
	);
	assert!(event.is_none());
	let event = endpoint.handle(
		time.saturating_add(endpoint.min_reset_interval())
			.saturating_sub(Duration::from_nanos(1)),
		Received {
			remote,
			local_ip: None,
			ecn: None,
			data: [0u8; 1024][..].into(),
			arrival: None,
		},
		&mut buf,
	);
	assert!(event.is_none());
	let event = endpoint.handle(
		time.saturating_add(endpoint.min_reset_interval()),
		Received {
			remote,
			local_ip: None,
			ecn: None,
			data: [0u8; 1024][..].into(),
			arrival: None,
		},
		&mut buf,
	);
	assert!(matches!(event, Some(DatagramEvent::Response(_))));
}

#[test]
fn finish_stream_simple() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	assert_eq!(pair.client_streams(client_ch).send_streams(), 1);
	pair.client_send(client_ch, s).finish().unwrap();
	let (end, accept) = (Counter::new(), Counter::new());
	assert!(pair.client_send(client_ch, s).poll_end(&end).is_pending());
	assert!(
		pair.server_streams(server_ch)
			.poll_accept(&accept, Dir::Uni)
			.is_pending()
	);
	pair.drive();

	assert_eq!(end.wakes(), 1);
	assert_eq!(
		pair.client_send(client_ch, s).poll_end(&end),
		Poll::Ready(Ok(send::End::Finished))
	);
	assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
	assert_eq!(accept.wakes(), 1);
	// Receive-only streams hold no send state
	assert_eq!(pair.server_conn_mut(client_ch).streams().send_streams(), 0);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(
		chunks.next(usize::MAX),
		Ok(Some(chunk)) if chunk == MSG
	);
	assert_matches!(chunks.next(usize::MAX), Ok(None));
}

#[test]
fn reset_stream() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive();

	info!("resetting stream");
	const ERROR: VarInt = VarInt(42);
	pair.client_send(client_ch, s).reset(ERROR).unwrap();
	pair.drive();

	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_eq!(chunks.next(usize::MAX), Err(recv::Error::Reset(ERROR)));
	assert_eq!(recv.received_reset(), Err(recv::Error::Closed));
	// The reset stream ends reset, never finished.
	assert_eq!(
		peek(|waiter| pair.client_send(client_ch, s).poll_end(waiter)),
		Poll::Ready(Ok(send::End::Reset(ERROR)))
	);
}

#[test]
fn stop_stream() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive();

	info!("stopping stream");
	const ERROR: VarInt = VarInt(42);
	pair.server_recv(server_ch, s).stop(ERROR).unwrap();
	pair.drive();

	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);

	assert_matches!(
		pair.client_send(client_ch, s).write(&mut &b"foo"[..]),
		Err(send::Error::Stopped(ERROR))
	);
	assert_matches!(
		pair.client_send(client_ch, s).finish(),
		Err(send::Error::Stopped(ERROR))
	);
}

#[test]
fn reject_self_signed_server_cert() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	info!("connecting");

	// Create a self-signed certificate with a different distinguished name than the default one,
	// such that path building cannot confuse the default root the server is using and the one
	// the client is trusting (in which case we'd get a different error).
	let mut cert = rcgen::CertificateParams::new(["localhost".into()])
		.map(|mut params| {
			params.serial_number = Some(1u64.into());
			params
		})
		.unwrap();
	let mut issuer = rcgen::DistinguishedName::new();
	issuer.push(rcgen::DnType::OrganizationName, "Crazy Quinn's House of Certificates");
	cert.distinguished_name = issuer;
	let cert = cert
		.self_signed(&rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap())
		.unwrap();
	let client_ch = pair.begin_connect(client_config_with_certs(vec![cert.into()]));

	pair.drive();

	assert_matches!(pair.client_conn_mut(client_ch).error(),
                    Some(ConnectionError::TransportError(error))
                    if error.code == TransportErrorCode::crypto(AlertDescription::UnknownCA.into()));
}

#[test]
fn reject_missing_client_cert() {
	let _guard = subscribe();

	let mut store = RootCertStore::empty();
	// `WebPkiClientVerifier` requires a non-empty store, so we stick our own certificate into it
	// because it's convenient.
	store.add(CERTIFIED_KEY.cert.der().clone()).unwrap();

	let key = PrivatePkcs8KeyDer::from(CERTIFIED_KEY.signing_key.serialize_der());
	let cert = CERTIFIED_KEY.cert.der().clone();

	let provider = Arc::new(default_provider());
	let config = rustls::ServerConfig::builder_with_provider(provider.clone())
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_client_cert_verifier(
			WebPkiClientVerifier::builder_with_provider(Arc::new(store), provider)
				.build()
				.unwrap(),
		)
		.with_single_cert(vec![cert], PrivateKeyDer::from(key))
		.unwrap();

	let mut pair = Pair::new(Default::default(), server::Config::new(Arc::new(config)));

	info!("connecting");
	let client_ch = pair.begin_connect(client_config());
	pair.drive();

	// The client completes the connection, but finds it immediately closed
	let client = pair.client_conn_mut(client_ch);
	assert!(has_handshake_data(client));
	assert!(is_connected(client));
	assert_matches!(client.error(),
                    Some(ConnectionError::ConnectionClosed(close))
                    if close.error_code == TransportErrorCode::crypto(AlertDescription::CertificateRequired.into()));

	// The server never completes the connection
	let server_ch = pair.server.assert_accept();
	let server = pair.server_conn_mut(server_ch);
	assert!(has_handshake_data(server));
	assert!(!is_connected(server));
	assert_matches!(server.error(),
                    Some(ConnectionError::TransportError(error))
                    if error.code == TransportErrorCode::crypto(AlertDescription::CertificateRequired.into()));
}

#[test]
fn congestion() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();

	const TARGET: u64 = 2048;
	assert!(pair.client_conn_mut(client_ch).congestion_window() > TARGET);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	// Send data without receiving ACKs until the congestion state falls below target
	while pair.client_conn_mut(client_ch).congestion_window() > TARGET {
		let n = pair.client_send(client_ch, s).write(&mut &[42; 1024][..]).unwrap();
		assert_eq!(n, 1024);
		pair.drive_client();
	}
	// Ensure that the congestion state recovers after receiving the ACKs
	pair.drive();
	assert!(pair.client_conn_mut(client_ch).congestion_window() >= TARGET);
	pair.client_send(client_ch, s).write(&mut &[42; 1024][..]).unwrap();
}

#[test]
fn full_initial_window() {
	let _guard = subscribe();

	// Keep `current_mtu` pinned to `INITIAL_MTU`, which Cubic's initial window of 12000 bytes
	// is an exact multiple of, so that the window can be filled precisely.
	let mut transport = cubic_transport();
	transport.mtu_discovery = false;
	let mut config = client_config();
	config.transport = transport.clone();
	// A BBR3 server paces its handshake, so the client measures a nonzero RTT that its pacer
	// then spreads the window over.
	let mut server_config = server_config();
	server_config.transport = transport;

	let mut pair = Pair::new(Default::default(), server_config);
	let (client_ch, _) = pair.connect_with(config);
	assert_eq!(pair.client_conn_mut(client_ch).bytes_in_flight(), 0);
	let window = pair.client_conn_mut(client_ch).congestion_window();
	let mtu = u64::from(INITIAL_MTU);
	assert_eq!(window % mtu, 0, "window must be exactly fillable");

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let data = vec![42; 2 * window as usize];
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &data[..]),
		Ok(data.len()),
		"the test must be limited by congestion control, not by flow control"
	);

	let span = tracing::info_span!("client");
	let _guard = span.enter();
	pair.client.drive(pair.time, pair.server.addr);
	assert_eq!(pair.client_conn_mut(client_ch).bytes_in_flight(), window);
	assert_eq!(pair.client.outbound.len() as u64, window / mtu);
}

#[test]
fn high_latency_handshake() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_micros(200 * 1000);
	let (client_ch, server_ch) = pair.connect();
	assert_eq!(pair.client_conn_mut(client_ch).bytes_in_flight(), 0);
	assert_eq!(pair.server_conn_mut(server_ch).bytes_in_flight(), 0);
	assert!(pair.client_conn_mut(client_ch).using_ecn());
	assert!(pair.server_conn_mut(server_ch).using_ecn());
}

/// A server that defers accepting an Initial has the handshake idle timeout to do so, not the
/// shorter idle timeout.
#[test]
fn deferred_accept_uses_handshake_idle_timeout() {
	let _guard = subscribe();
	let transport = transport::Config {
		idle_timeout: Some(Duration::from_secs(2)),
		..transport::Config::default()
	};
	let mut server = server_config();
	server.transport = transport;
	let mut pair = Pair::new(Default::default(), server);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	pair.begin_connect(client_config());
	pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let start = pair.time;
	let late = pair.server.waiting_incoming.pop().unwrap();
	let delayed = pair.server.waiting_incoming.pop().unwrap();

	// Past the idle timeout, but within the handshake idle timeout.
	pair.time = start.saturating_add(Duration::from_secs(3));
	assert!(pair.server.try_accept(delayed, pair.time).is_ok());

	pair.time = start.saturating_add(transport::Config::default().handshake_timeout);
	assert_matches!(pair.server.try_accept(late, pair.time), Err(ConnectionError::TimedOut));
}

/// Verify that datagrams arriving while a connection is in the `Accepting` state (between
/// `start_accept` and `finish_accept`) are buffered in `incoming_buffers` and replayed into the
/// connection after `finish_accept`. Drives through the full handshake and clean shutdown to
/// confirm no endpoint state is leaked.
#[test]
fn accepting_state_buffers_retransmitted_initials() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();

	let incoming = pair.server.pop_waiting_incoming();

	let accepting = pair.server.start_split_accept(incoming, pair.time);
	// Until `finish_accept`, the attempt holds its first datagram.
	let first_datagram = pair.server.incoming_buffer_bytes();
	assert!(first_datagram >= 1200);
	assert_eq!(pair.server.open_connections(), 0);

	// With no server response, the client's next wakeup is its loss timer. Advancing to it and
	// driving the client emits a retransmitted Initial for the same connection attempt.
	pair.time = pair.client.next_wakeup().unwrap();
	pair.drive_client();
	assert!(!pair.server.inbound.is_empty());
	let buffered_datagrams = pair.server.inbound.len() as u64;
	pair.drive_server();

	assert!(pair.server.waiting_incoming.is_empty());
	assert!(pair.server.incoming_buffer_bytes() > first_datagram);

	let server_ch = pair.server.finish_split_accept(accepting);
	assert_eq!(pair.server.incoming_buffer_bytes(), 0);
	assert_eq!(pair.server.open_connections(), 1);
	// Check delivery before driving either endpoint again: completing the handshake alone
	// would also succeed if finish_accept silently discarded the retransmissions.
	assert_eq!(
		pair.server_conn_mut(server_ch).stats().udp_rx.datagrams,
		buffered_datagrams
	);

	pair.drive();
	pair.finish_connect(client_ch, server_ch);

	pair.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.close(pair.time, VarInt(42), String::new());
	pair.drive();
	assert_eq!(pair.client.known_connections(), 0);
	assert_eq!(pair.client.known_cids(), 0);
	assert_eq!(pair.server.known_connections(), 0);
	assert_eq!(pair.server.known_cids(), 0);
}

/// Verify that attempts in the `Accepting` state count toward `max_incoming`, so a second
/// connection attempt is refused while the first attempt is still between `start_accept`
/// and `finish_accept`.
#[test]
fn max_incoming_counts_accepts_in_progress() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.max_incoming = 1;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	let _client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();

	let incoming = pair.server.pop_waiting_incoming();

	let accepting = pair.server.start_split_accept(incoming, pair.time);
	assert_eq!(pair.server.open_connections(), 0);

	let _refused_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	assert!(pair.server.waiting_incoming.is_empty());
	assert_eq!(pair.server.open_connections(), 0);

	pair.server.finish_split_accept(accepting);
	assert_eq!(pair.server.open_connections(), 1);
}

/// The shared byte budget bounds what pending attempts hold, first datagram included, so Initials
/// stop being taken once it is spent however many slots remain.
#[test]
fn first_datagrams_count_toward_the_incoming_byte_budget() {
	let _guard = subscribe();
	let mut server_config = server_config();
	// Room for one 1200-byte Initial, not two
	server_config.incoming_buffer_size_total = 2000;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	let _first = pair.begin_connect(client_config());
	let _second = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	assert_eq!(pair.server.waiting_incoming.len(), 1);
	assert!(pair.server.incoming_buffer_bytes() > 1200);

	// Disposing of the attempt frees its bytes for the next Initial, which the client retransmits.
	let incoming = pair.server.pop_waiting_incoming();
	pair.server.reject(incoming);
	assert_eq!(pair.server.incoming_buffer_bytes(), 0);
	pair.time = pair.client.next_wakeup().unwrap();
	pair.drive_client();
	pair.drive_server();
	assert_eq!(pair.server.waiting_incoming.len(), 1);
}

/// An Initial larger than one attempt may hold is dropped, though the shared budget has room.
#[test]
fn an_initial_past_the_per_attempt_limit_is_dropped() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.incoming_buffer_size = 1000;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	assert!(pair.server.waiting_incoming.is_empty());
	assert_eq!(pair.server.incoming_buffer_bytes(), 0);
}

/// A retried Initial with a zero-length destination CID has nothing but its four-tuple to match a
/// retransmit on, which must reach the pending attempt rather than start a second one.
#[test]
fn retransmitted_zero_length_cid_initial_joins_its_attempt() {
	let _guard = subscribe();
	// Multipath refuses zero-length CIDs
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(one_path_server_config()),
			cid_generator: Some(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0)))),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(Endpoint::new(endpoint::Config::default(), true).unwrap(), server);
	pair.server.handle_incoming = Box::new(|incoming| match incoming.remote_address_validated() {
		true => IncomingConnectionBehavior::Wait,
		false => IncomingConnectionBehavior::Retry,
	});

	pair.begin_connect(client_config());
	// Driving to idle has the client resend its Initial, with the same token and empty destination
	// CID, until its handshake gives up. Each lands in the one attempt.
	pair.drive();
	let incoming = pair.server.pop_waiting_incoming();
	assert!(pair.server.incoming_buffer_bytes() >= 2 * 1200);

	pair.server.try_accept(incoming, pair.time).unwrap();
	assert_eq!(pair.server.incoming_buffer_bytes(), 0);
	assert_eq!(pair.server.open_connections(), 1);
}

/// With zero-length CIDs a single `0x40` byte routes by four-tuple to a pending attempt, so a flood
/// of them must be bounded by what each buffered datagram holds, not by its few wire bytes.
#[test]
fn tiny_datagrams_to_a_pending_attempt_are_bounded_by_what_they_hold() {
	let _guard = subscribe();
	let limit = 64 << 10;
	// Multipath refuses zero-length CIDs
	let mut server_config = one_path_server_config();
	server_config.incoming_buffer_size = limit;
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config),
			cid_generator: Some(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(0)))),
			..Default::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(Endpoint::new(endpoint::Config::default(), true).unwrap(), server);
	pair.server.handle_incoming = Box::new(|incoming| match incoming.remote_address_validated() {
		true => IncomingConnectionBehavior::Wait,
		false => IncomingConnectionBehavior::Retry,
	});
	pair.begin_connect(client_config());
	// Initial, Retry, then the retried Initial with an empty destination CID
	pair.drive();
	assert_eq!(pair.server.waiting_incoming.len(), 1);
	let before = pair.server.incoming_buffered_datagrams();

	let mut buf = Vec::new();
	for _ in 0..limit {
		let received = Received {
			remote: pair.client.addr,
			local_ip: None,
			ecn: None,
			data: [0x40][..].into(),
			arrival: None,
		};
		assert!(pair.server.handle(pair.time, received, &mut buf).is_none());
	}
	let tiny = pair.server.incoming_buffered_datagrams() - before;
	assert!(tiny > 0, "datagrams under the limit are still buffered");
	let held = tiny * (1 + mem::size_of::<crate::shared::DatagramConnectionEvent>());
	assert!(held as u64 <= limit, "{tiny} datagrams hold {held} bytes, past {limit}");
}

/// Verify that when the handshake fails (here via ALPN mismatch) after `start_accept` has
/// reserved endpoint state, `finish_accept` releases the reserved CIDs and buffer, leaving no
/// endpoint state behind.
#[test]
fn accepting_state_cleaned_up_on_handshake_failure() {
	let _guard = subscribe();
	let mut server_config = server::Config::new(Arc::new(server_crypto_with_alpn(vec!["foo".into()])));
	server_config.max_incoming = 1;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);

	let _client_ch = pair.begin_connect(client::Config::new(Arc::new(client_crypto_with_alpn(vec![
		"bar".into(),
	]))));
	pair.drive_client();
	pair.drive_server();

	let incoming = pair.server.pop_waiting_incoming();
	let accepting = pair.server.start_split_accept(incoming, pair.time);

	pair.time = pair.client.next_wakeup().unwrap();
	pair.drive_client();
	pair.drive_server();
	assert!(pair.server.incoming_buffer_bytes() > 0);

	// The TLS handshake runs in Accepting::accept and fails on the ALPN mismatch.
	let cause = pair.server.finish_split_accept_error(accepting);
	assert_matches!(
		cause,
		ConnectionError::TransportError(e) if e.code == TransportErrorCode::crypto(0x78)
	);

	// The failed accept must leave no reserved endpoint state behind.
	assert_eq!(pair.server.open_connections(), 0);
	assert_eq!(pair.server.incoming_buffer_bytes(), 0);
	assert_eq!(pair.server.known_connections(), 0);
	assert_eq!(pair.server.known_cids(), 0);

	// Releasing the byte accounting is not sufficient: the incoming buffer slot must also
	// be freed so the next attempt can be admitted under max_incoming(1).
	pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let incoming = pair.server.pop_waiting_incoming();
	pair.server.ignore(incoming);
}

#[test]
fn alpn_success() {
	let _guard = subscribe();
	let server_config = server::Config::new(Arc::new(server_crypto_with_alpn(vec![
		"foo".into(),
		"bar".into(),
		"baz".into(),
	])));

	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	let client_config = client::Config::new(Arc::new(client_crypto_with_alpn(vec![
		"bar".into(),
		"quux".into(),
		"corge".into(),
	])));

	// Establish normal connection
	let client_ch = pair.begin_connect(client_config);
	pair.drive();
	let server_ch = pair.server.assert_accept();
	assert_established(pair.server_conn_mut(server_ch));

	let client = pair.client_conn_mut(client_ch).handshake_data().unwrap();
	assert_eq!(client.alpn.as_deref(), Some(&b"bar"[..]));
	assert_eq!(client.server_name, None);
	let server = pair.server_conn_mut(server_ch).handshake_data().unwrap();
	assert_eq!(server.alpn.as_deref(), Some(&b"bar"[..]));
	assert_eq!(server.server_name.as_deref(), Some("localhost"));
}

/// A server that asks for a second ClientHello (HelloRetryRequest) knows the name from the first,
/// but its handshake data waits for the protocol, which only the second one settles.
#[test]
fn alpn_after_hello_retry() {
	let _guard = subscribe();
	const ALPN: &[u8] = b"foo";

	// The client's key share is X25519, which the server lacks, so it asks for P-256 instead.
	let mut acceptor = default_provider();
	acceptor.kx_groups = vec![rind_rustls::kx_group::SECP256R1];
	let mut server_tls = rustls::ServerConfig::builder_with_provider(Arc::new(acceptor))
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_no_client_auth()
		.with_single_cert(
			vec![CERTIFIED_KEY.cert.der().clone()],
			PrivateKeyDer::Pkcs8(CERTIFIED_KEY.signing_key.serialize_der().into()),
		)
		.unwrap();
	server_tls.alpn_protocols = vec![ALPN.into()];

	let mut dialer = default_provider();
	dialer.kx_groups = vec![rind_rustls::kx_group::X25519, rind_rustls::kx_group::SECP256R1];
	let dialer = Arc::new(dialer);
	let mut roots = RootCertStore::empty();
	roots.add(CERTIFIED_KEY.cert.der().clone()).unwrap();
	let mut client_tls = rustls::ClientConfig::builder_with_provider(dialer.clone())
		.with_protocol_versions(&[&rustls::version::TLS13])
		.unwrap()
		.with_root_certificates(roots)
		.with_no_client_auth();
	client_tls.alpn_protocols = vec![ALPN.into()];

	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server::Config::new(Arc::new(server_tls))),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let client = Endpoint::new(
		endpoint::Config {
			provider: Some(dialer),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	let client_ch = pair.begin_connect(client::Config::new(Arc::new(client_tls)));

	let mut ready = false;
	while pair.step() {
		for conn in pair.server.connections.values_mut() {
			if !ready && has_handshake_data(conn) {
				assert_eq!(conn.handshake_data().unwrap().alpn.as_deref(), Some(ALPN));
				ready = true;
			}
		}
	}
	assert!(ready);
	assert_established(pair.client_conn_mut(client_ch));
}

#[test]
fn alpn_negotiation_refuses_without_a_shared_protocol() {
	let _guard = subscribe();
	for (server, client) in [
		(&[][..], &["foo"][..]),
		(&["foo", "bar", "baz"][..], &[][..]),
		(&["foo", "bar", "baz"][..], &["quux", "corge"][..]),
	] {
		let server_config = server::Config::new(Arc::new(server_crypto_with_alpn(
			server.iter().map(|name| (*name).into()).collect(),
		)));
		let client_config = client::Config::new(Arc::new(client_crypto_with_alpn(
			client.iter().map(|name| (*name).into()).collect(),
		)));
		let mut pair = Pair::new(endpoint::Config::default(), server_config);
		let client_ch = pair.begin_connect(client_config);
		pair.drive();
		assert_matches!(
			pair.client_conn_mut(client_ch).error(),
			Some(ConnectionError::ConnectionClosed(err)) if err.error_code == TransportErrorCode::crypto(0x78)
		);
	}
}

/// A server accepted before the rest of a multi-packet ClientHello arrives learns the client's
/// stream limits later, and must wake a core caller whose earlier open found none.
#[test]
fn late_peer_params_make_streams_available() {
	let _guard = subscribe();
	// Long ALPN names push the ClientHello into a second Initial, as a post-quantum key share does.
	let alpn: Vec<Vec<u8>> = (0..4).map(|i| vec![b'a' + i; 255]).collect();
	let server_config = server::Config::new(Arc::new(server_crypto_with_alpn(alpn.clone())));
	let mut pair = Pair::new(Default::default(), server_config);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
	pair.begin_connect(client::Config::new(Arc::new(client_crypto_with_alpn(alpn))));
	pair.drive_client();
	pair.server.drive_incoming(pair.time, pair.client.addr);
	let incoming = pair.server.pop_waiting_incoming();
	let server_ch = pair.server.try_accept(incoming, pair.time).unwrap();
	let open = Counter::new();
	let poll = pair
		.server_streams(server_ch)
		.poll_open(&open, Dir::Uni, Default::default());
	assert!(poll.is_pending());

	pair.drive();
	assert_eq!(open.wakes(), 1);
	assert!(
		pair.server_streams(server_ch)
			.open(Dir::Uni, Default::default())
			.is_some()
	);
}

#[test]
fn stream_id_limit() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				max_streams: NonZeroU64::new(1),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.streams()
		.open(Dir::Uni, Default::default())
		.expect("couldn't open first stream");
	assert_eq!(
		pair.client_streams(client_ch).open(Dir::Uni, Default::default()),
		None,
		"only one stream is permitted at a time"
	);
	// Generate some activity to allow the server to see the stream
	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	let (end, accept) = (Counter::new(), Counter::new());
	assert!(pair.client_send(client_ch, s).poll_end(&end).is_pending());
	assert!(
		pair.server_streams(server_ch)
			.poll_accept(&accept, Dir::Uni)
			.is_pending()
	);
	pair.drive();
	assert_eq!(end.wakes(), 1);
	assert_eq!(
		pair.client_send(client_ch, s).poll_end(&end),
		Poll::Ready(Ok(send::End::Finished))
	);
	assert_eq!(
		pair.client_streams(client_ch).open(Dir::Uni, Default::default()),
		None,
		"server does not immediately grant additional credit"
	);
	assert_eq!(accept.wakes(), 1);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(
		chunks.next(usize::MAX),
		Ok(Some(chunk)) if chunk == MSG
	);
	assert_eq!(chunks.next(usize::MAX), Ok(None));

	// Lose the stream-credit grant itself, after proving the sender exhausted its budget.
	let grants = |pair: &mut Pair| pair.server_conn_mut(server_ch).stats().frame_tx.max_streams_uni;
	let before = grants(&mut pair);
	pair.to_client.loss = 1.0;
	drive_until(&mut pair, |pair| grants(pair) > before);
	let lost = grants(&mut pair);
	let open = Counter::new();
	let poll = pair
		.client_streams(client_ch)
		.poll_open(&open, Dir::Uni, Default::default());
	assert!(poll.is_pending(), "the dropped grant did not reach the sender");
	pair.to_client.loss = 0.0;
	pair.drive();
	assert!(grants(&mut pair) > lost, "stream credit was retransmitted");
	assert_eq!(open.wakes(), 1);

	// Try opening the second stream again, now that we've made room
	let s = pair
		.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.streams()
		.open(Dir::Uni, Default::default())
		.expect("didn't get stream id budget");
	pair.client_send(client_ch, s).finish().unwrap();
	let accept = Counter::new();
	assert!(
		pair.server_streams(server_ch)
			.poll_accept(&accept, Dir::Uni)
			.is_pending()
	);
	pair.drive();
	// Make sure the server actually processes data on the newly-available stream
	assert_eq!(accept.wakes(), 1);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(None));
}

#[test]
fn streams_blocked() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				max_streams: NonZeroU64::new(1),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();

	// Use up the only stream slot, then try to open another
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.expect("first uni stream");
	assert_eq!(pair.client_streams(client_ch).open(Dir::Uni, Default::default()), None);

	// Send data so the STREAMS_BLOCKED piggybacks on an outgoing packet
	pair.client_send(client_ch, s).write(&mut &b"hi"[..]).unwrap();
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.streams_blocked_uni, 1);
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_rx.streams_blocked_uni, 1);
}

#[test]
fn streams_blocked_not_sent_under_limit() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _server_ch) = pair.connect();

	// Default config allows many streams; opening one should not trigger STREAMS_BLOCKED
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.expect("open stream");
	pair.client_send(client_ch, s).write(&mut &b"hi"[..]).unwrap();
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.streams_blocked_uni, 0);
}

#[test]
fn data_blocked() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				receive_window: NonZeroU64::new(10),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();

	// Fill the connection-level window, then run into the limit
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789ab"[..]).unwrap(),
		10
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.data_blocked, 1);
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_rx.data_blocked, 1);

	// Being refused again at the same limit does not repeat the frame
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.data_blocked, 1);

	// Running into the raised limit is reported again
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.len() == 10);

	pair.drive();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789ab"[..]).unwrap(),
		10
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);
	pair.drive();
	let stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats.frame_tx.data_blocked, 2);
	assert_eq!(stats.frame_tx.stream_data_blocked, 0);
}

#[test]
fn stream_data_blocked() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				stream_receive_window: NonZeroU64::new(10),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();

	// Fill the stream-level window, then run into the limit
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789ab"[..]).unwrap(),
		10
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.stream_data_blocked, 1);
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_rx.stream_data_blocked, 1);

	// Being refused again at the same limit does not repeat the frame
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.stream_data_blocked, 1);

	// Running into the raised limit is reported again
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk.len() == 10);

	pair.drive();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789ab"[..]).unwrap(),
		10
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);
	pair.drive();
	let stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats.frame_tx.stream_data_blocked, 2);
	assert_eq!(stats.frame_tx.data_blocked, 0);
}

#[test]
fn data_blocked_not_sent_under_limit() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _server_ch) = pair.connect();

	// Default windows are far larger than this write, so nothing is blocked
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hi"[..]).unwrap();
	pair.drive();

	let stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats.frame_tx.data_blocked, 0);
	assert_eq!(stats.frame_tx.stream_data_blocked, 0);
}

#[test]
fn data_blocked_not_sent_for_local_send_window() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _server_ch) = pair.connect();

	// Running out of our own send window is not the peer's flow control limit
	pair.client_conn_mut(client_ch).set_send_window(5);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789"[..]).unwrap(),
		5
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"x"[..]), Poll::Pending);
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.data_blocked, 0);
}

#[test]
fn data_blocked_dropped_when_limit_raised() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				receive_window: NonZeroU64::new(10),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789ab"[..]).unwrap(),
		10
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);

	// The peer raises the limit before the queued frame gets transmitted
	pair.server_conn_mut(server_ch).set_receive_window(100u32.into());
	pair.drive_server();
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.data_blocked, 0);
}

#[test]
fn stream_data_blocked_not_sent_after_reset() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				stream_receive_window: NonZeroU64::new(10),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, _server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789ab"[..]).unwrap(),
		10
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);

	// Resetting the stream before the queued frame gets transmitted discards it
	pair.client_send(client_ch, s).reset(0u32.into()).unwrap();
	pair.drive();

	let stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats.frame_tx.stream_data_blocked, 0);
	assert_eq!(stats.frame_tx.reset_stream, 1);
}

#[test]
fn data_blocked_retransmit() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				receive_window: NonZeroU64::new(10),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_send(client_ch, s).write(&mut &b"0123456789ab"[..]).unwrap(),
		10
	);
	assert_matches!(pair.client_send(client_ch, s).try_write(&mut &b"c"[..]), Poll::Pending);
	pair.drive_client();
	pair.server.inbound.clear(); // Lose the packet carrying the frame
	pair.drive();

	// Still blocked at the same limit, so the frame is sent again. A PTO may send several probes,
	// each carrying the frame, so only check that it was repeated and got through.
	assert!(pair.client_conn_mut(client_ch).stats().frame_tx.data_blocked > 1);
	assert!(pair.server_conn_mut(server_ch).stats().frame_rx.data_blocked > 0);
}

#[test]
fn key_update_simple() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let s = pair
		.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.streams()
		.open(Dir::Bi, Default::default())
		.expect("couldn't open first stream");

	const MSG1: &[u8] = b"hello1";
	pair.client_send(client_ch, s).write(&mut &MSG1[..]).unwrap();
	let accept = Counter::new();
	assert!(
		pair.server_streams(server_ch)
			.poll_accept(&accept, Dir::Bi)
			.is_pending()
	);
	pair.drive();

	assert_eq!(accept.wakes(), 1);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Bi), Some(stream) if stream == s);
	let read = Counter::new();
	assert_matches!(poll_read(&mut pair, server_ch, s, &read), Poll::Ready(Ok(Some(data))) if data == MSG1);
	assert!(poll_read(&mut pair, server_ch, s, &read).is_pending());

	info!("initiating key update");
	pair.client_conn_mut(client_ch).force_key_update();

	const MSG2: &[u8] = b"hello2";
	pair.client_send(client_ch, s).write(&mut &MSG2[..]).unwrap();
	pair.drive();

	assert_eq!(read.wakes(), 1);
	assert_matches!(poll_read(&mut pair, server_ch, s, &read), Poll::Ready(Ok(Some(data))) if data == MSG2);

	assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 0);
	assert_eq!(pair.server_conn_mut(server_ch).stats().path.lost_packets, 0);
}

#[test]
fn key_update_reordered() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let s = pair
		.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.streams()
		.open(Dir::Bi, Default::default())
		.expect("couldn't open first stream");

	const MSG1: &[u8] = b"1";
	pair.client_send(client_ch, s).write(&mut &MSG1[..]).unwrap();
	pair.client.drive(pair.time, pair.server.addr);
	assert!(!pair.client.outbound.is_empty());
	pair.client.delay_outbound();

	pair.client_conn_mut(client_ch).force_key_update();
	info!("updated keys");

	const MSG2: &[u8] = b"two";
	pair.client_send(client_ch, s).write(&mut &MSG2[..]).unwrap();
	pair.client.drive(pair.time, pair.server.addr);
	pair.client.finish_delay();
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 0);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Bi), Some(stream) if stream == s);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	let buf1 = chunks.next(MSG1.len()).unwrap().unwrap();
	assert_matches!(&*buf1, MSG1);
	let buf2 = chunks.next(usize::MAX).unwrap().unwrap();
	assert_eq!(buf2, MSG2);

	assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 0);
	assert_eq!(pair.server_conn_mut(server_ch).stats().path.lost_packets, 0);
}

#[test]
fn initial_retransmit() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.client.drive(pair.time, pair.server.addr);
	pair.client.outbound.clear(); // Drop initial
	pair.drive();
	assert!(has_handshake_data(pair.client_conn_mut(client_ch)));
	assert!(is_connected(pair.client_conn_mut(client_ch)));
}

/// Each side tells its endpoint once that the connection stopped being active, before it drains,
/// so a shutdown waiting on every connection can stop at the first of these
#[test]
fn draining_is_reported_once_before_drained() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(0), String::new());
	pair.drive();

	let expected = [Lifecycle::Draining, Lifecycle::Drained];
	let client: Vec<_> = pair
		.client
		.lifecycle
		.iter()
		.filter(|(ch, _)| *ch == client_ch)
		.map(|(_, l)| *l)
		.collect();
	let server: Vec<_> = pair
		.server
		.lifecycle
		.iter()
		.filter(|(ch, _)| *ch == server_ch)
		.map(|(_, l)| *l)
		.collect();
	assert_eq!(client, expected);
	assert_eq!(server, expected);
}

/// A handshake the peer never answered stops being active as soon as it closes, so a shutdown
/// need not sit out the closing period for a close nobody will answer
#[test]
fn unanswered_handshake_drains_at_close() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.client.drive(pair.time, pair.server.addr);
	pair.client.outbound.clear(); // The server never hears the Initial

	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(0), String::new());
	pair.client.drive(now, pair.server.addr);

	assert!(!pair.client.outbound.is_empty(), "the close is still sent");
	// Drained waits for the close timer, which still answers a late reply
	assert_eq!(pair.client.lifecycle, [(client_ch, Lifecycle::Draining)]);
}

/// Once the peer has answered, a close stays active until the peer's close comes back
#[test]
fn answered_handshake_waits_for_peer_close() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	pair.client.drive(pair.time, pair.server.addr);

	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(0), String::new());
	pair.client.drive(now, pair.server.addr);
	assert!(pair.client.lifecycle.is_empty());

	pair.drive();
	assert_eq!(pair.client.lifecycle[0], (client_ch, Lifecycle::Draining));
}

#[test]
fn instant_close_1() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	info!("connecting");
	let client_ch = pair.begin_connect(client_config());
	pair.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.close(pair.time, VarInt(0), String::new());
	pair.drive();
	let server_ch = pair.server.assert_accept();
	assert_matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::LocallyClosed { code: VarInt(0), .. })
	);
	let server = pair.server_conn_mut(server_ch);
	assert!(!has_handshake_data(server));
	assert_matches!(
		server.error(),
		Some(ConnectionError::ConnectionClosed(ConnectionClose {
			error_code: TransportErrorCode::APPLICATION_ERROR,
			..
		}))
	);
}

/// A server whose very first Initial carries the client's CONNECTION_CLOSE is no longer active
/// the moment it accepts, so it tells its endpoint it is draining and arms its close timer. A
/// shutdown waiting on every connection would otherwise wait on it with nothing left to end it.
#[test]
fn first_packet_close_drains() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(0), String::new());
	pair.drive();
	let server_ch = pair.server.assert_accept();

	assert!(pair.server_conn_mut(server_ch).is_closed());
	assert_eq!(
		pair.server.lifecycle,
		[(server_ch, Lifecycle::Draining), (server_ch, Lifecycle::Drained)],
	);
}

#[test]
fn instant_close_2() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	info!("connecting");
	let client_ch = pair.begin_connect(client_config());
	// Unlike `instant_close`, the server sees a valid Initial packet first.
	pair.drive_client();
	pair.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.close(pair.time, VarInt(42), String::new());
	pair.drive();
	assert_matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::LocallyClosed { code: VarInt(42), .. })
	);
	let server_ch = pair.server.assert_accept();
	let server = pair.server_conn_mut(server_ch);
	assert!(has_handshake_data(server));
	assert!(!is_connected(server));
	assert_matches!(
		server.error(),
		Some(ConnectionError::ConnectionClosed(ConnectionClose {
			error_code: TransportErrorCode::APPLICATION_ERROR,
			..
		}))
	);
}

#[test]
fn instant_server_close() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	info!("connecting");
	pair.begin_connect(client_config());
	pair.drive_client();
	pair.server.drive_incoming(pair.time, pair.client.addr);
	let server_ch = pair.server.assert_accept();
	info!("closing");
	pair.server
		.connections
		.get_mut(&server_ch)
		.unwrap()
		.close(pair.time, VarInt(42), String::new());
	pair.drive();
	assert_matches!(
		pair.client_conn_mut(server_ch).error(),
		Some(ConnectionError::ConnectionClosed(ConnectionClose {
			error_code: TransportErrorCode::APPLICATION_ERROR,
			..
		}))
	);
}

#[test]
fn idle_timeout() {
	let _guard = subscribe();
	// Past three probe timeouts, each carrying the peer's 50 ms max_ack_delay, so the idle
	// timeout itself sets the deadline
	const IDLE_TIMEOUT: u64 = 200;
	let server = server::Config {
		transport: transport::Config {
			idle_timeout: Some(Duration::from_millis(IDLE_TIMEOUT)),
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();
	pair.client_conn_mut(client_ch).ping();
	let start = pair.time;
	let mut client_closed = None;
	let mut client_sent = (start, 0);

	while !pair.client_conn_mut(client_ch).is_closed() || !pair.server_conn_mut(server_ch).is_closed() {
		// A step handles its time, then advances to the next wakeup.
		let at = pair.time;
		if !pair.step()
			&& let Some(t) = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
		{
			pair.time = t;
		}
		pair.client.inbound.clear(); // Simulate total S->C packet loss
		if client_closed.is_none() && pair.client_conn_mut(client_ch).is_closed() {
			client_closed = Some(at - start);
		}
		let sent = pair.client_conn_mut(client_ch).stats().path.sent_packets;
		if sent != client_sent.1 {
			client_sent = (at, sent);
		}
	}

	// Each side idles out at its deadline, the idle timeout floored at three probe timeouts: the
	// client a deadline after the start, unheard since, and the server a deadline after the last
	// probe it heard, which the client may send as late as it closes.
	let deadline = Duration::from_millis(IDLE_TIMEOUT * 3 / 2);
	assert!(client_closed.unwrap() < deadline);
	assert!(pair.time - client_sent.0 < deadline);
	assert_matches!(pair.client_conn_mut(client_ch).error(), Some(ConnectionError::TimedOut));
	assert_matches!(pair.server_conn_mut(server_ch).error(), Some(ConnectionError::TimedOut));
}

/// A client stopped past its idle timeout, as by SIGSTOP or a VM pause, times out on resuming
/// rather than letting the datagrams buffered while it was stopped revive the connection.
#[test]
fn resumed_client_times_out() {
	let _guard = subscribe();
	const IDLE_TIMEOUT: Duration = Duration::from_millis(100);
	let server = server::Config {
		transport: transport::Config {
			idle_timeout: Some(IDLE_TIMEOUT),
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = Duration::from_millis(5);
	let (client_ch, server_ch) = pair.connect();

	// The client sends and stops: the server's ACKs and keep-alives queue at the client's
	// socket until the server times out.
	let stream = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, stream).write(&mut &b"hello"[..]).unwrap();
	pair.drive_client();
	let stopped = pair.time;
	loop {
		pair.drive_server();
		if pair.server_conn_mut(server_ch).is_drained() {
			break;
		}
		pair.time = pair.server.next_wakeup().expect("the server times out");
	}
	assert_matches!(pair.server_conn_mut(server_ch).error(), Some(ConnectionError::TimedOut));
	assert!(!pair.client.inbound.is_empty());

	// The client resumes and reads its socket before its overdue timer fires, as a driver that
	// handles received datagrams before timers does.
	let resumed = stopped.saturating_add(4 * IDLE_TIMEOUT);
	pair.time = resumed;
	let mut buf = Vec::new();
	for (arrival, ecn, data) in mem::take(&mut pair.client.inbound) {
		let received = Received {
			remote: pair.server.addr,
			local_ip: None,
			ecn,
			data,
			arrival: Some(arrival),
		};
		if let Some(DatagramEvent::ConnectionEvent(_, event)) = pair.client.endpoint.handle(resumed, received, &mut buf)
		{
			pair.client_conn_mut(client_ch).handle_event(event);
		}
	}

	let conn = pair.client_conn_mut(client_ch);
	assert!(conn.is_drained());
	assert_matches!(conn.error(), Some(ConnectionError::TimedOut));
}

#[test]
fn unreachable_handshake_fails_with_no_viable_path() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());

	pair.client_conn_mut(client_ch).handle_unreachable();

	let conn = pair.client_conn_mut(client_ch);
	assert!(conn.is_drained());
	assert_matches!(
		conn.error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::NO_VIABLE_PATH,
			..
		}))
	);
	// Not even a CONNECTION_CLOSE goes out.
	pair.drive();
	pair.server.assert_no_accept();
}

#[test]
fn unreachable_is_loss_once_established() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let closed = Counter::new();
	assert!(pair.client_conn_mut(client_ch).poll_closed(&closed).is_pending());
	pair.client_conn_mut(client_ch).handle_unreachable();

	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert_eq!(closed.wakes(), 0);
	assert_matches!(pair.client_conn_mut(client_ch).error(), None);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hello"[..]).unwrap();
	pair.drive();
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Uni), Some(s));
}

#[test]
fn connection_close_sends_acks() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _server_ch) = pair.connect();

	let client_acks = pair.client_conn_mut(client_ch).stats().frame_rx.acks;

	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	let time = pair.time;
	pair.server_conn_mut(client_ch).close(time, VarInt(42), String::new());

	pair.drive();

	let client_acks_2 = pair.client_conn_mut(client_ch).stats().frame_rx.acks;
	assert!(client_acks_2 > client_acks, "Connection close should send pending ACKs");
}

/// A connection closed while its congestion window is saturated must still deliver
/// CONNECTION_CLOSE to the peer promptly, rather than leaving the peer to discover the close via
/// its idle timeout (see https://github.com/quinn-rs/quinn/issues/2785)
#[test]
fn connection_close_while_congestion_blocked() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	// Saturate the congestion window with unacknowledged stream data by transmitting from the
	// client without driving the server, so no ACKs come back and in-flight bytes stay pinned at
	// the window
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s)
		.write(&mut &[42; 1024 * 1024][..])
		.unwrap();
	pair.drive_client();

	// Close while the window is full and stream data is still pending
	const REASON: &str = "whee";
	let close_time = pair.time;
	pair.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.close(pair.time, VarInt(42), REASON.into());

	// Step the simulation by hand so we can catch the exact moment the server hears about the
	// close: check for the loss after each packet exchange, before the clock jumps ahead
	let mut result = None;
	loop {
		pair.drive_client();
		pair.drive_server();
		if let Some(reason) = pair.server_conn_mut(server_ch).error() {
			result = Some((reason.clone(), pair.time));
		}
		if result.is_some() || !pair.step() {
			break;
		}
	}
	let (reason, delivered_at) = result.expect("server never learned of the close");
	assert_matches!(reason, ConnectionError::ApplicationClosed(
        ApplicationClose { error_code: VarInt(42), reason }
    ) if reason == REASON);
	// Close packets aren't congestion controlled and the test link has no latency, so the close
	// should arrive the moment it was issued - any delay means a timer had to rescue it
	assert_eq!(delivered_at, close_time);
}

#[test]
fn server_hs_retransmit() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.step();
	assert!(!pair.client.inbound.is_empty()); // Initial + Handshakes
	pair.client.inbound.clear();
	pair.drive();
	assert!(has_handshake_data(pair.client_conn_mut(client_ch)));
	assert!(is_connected(pair.client_conn_mut(client_ch)));
}

#[test]
fn migration() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	pair.drive();

	let client_stats_after_connect = pair.client_conn_mut(client_ch).stats();

	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();

	// Assert that just receiving the ping message is accounted into the servers
	// anti-amplification budget
	pair.drive_client();
	pair.drive_server();
	assert_ne!(pair.server_conn_mut(server_ch).total_recvd(), 0);

	pair.client.capture_inbound_packets = true;
	pair.drive();
	// The connection survives the client's own path change.
	assert_matches!(pair.client_conn_mut(client_ch).error(), None);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);

	// The lone PING left the server a budget far short of 1200 bytes, so its first PATH_CHALLENGE
	// went out short, and a full-size one followed once the address was validated (RFC 9000
	// §8.2.1). These are the payload sizes of the packets carrying one, in arrival order.
	let challenges: Vec<usize> = pair
		.client
		.captured_packets
		.iter()
		.filter(|payload| {
			frame::Iter::new(Bytes::copy_from_slice(payload), false)
				.unwrap()
				.any(|frame| matches!(frame, Ok(Frame::PathChallenge(_))))
		})
		.map(Vec::len)
		.collect();
	assert_eq!(challenges.len(), 2, "PATH_CHALLENGE payload sizes: {challenges:?}");
	assert!(
		challenges[0] < 1000,
		"the first challenge was not short: {challenges:?}"
	);
	// Header and AEAD tag take well under 60 bytes of the 1200
	assert!(
		challenges[1] + 60 >= usize::from(INITIAL_MTU),
		"the second challenge was short: {challenges:?}"
	);

	// Assert that the client answered each PATH_CHALLENGE on its active path with an
	// IMMEDIATE_ACK, instead of another ping
	let client_stats_after_migrate = pair.client_conn_mut(client_ch).stats();
	assert_eq!(
		client_stats_after_migrate.frame_tx.ping - client_stats_after_connect.frame_tx.ping,
		1
	);
	assert_eq!(
		client_stats_after_migrate.frame_tx.immediate_ack - client_stats_after_connect.frame_tx.immediate_ack,
		2
	);
}

fn test_flow_control(config: transport::Config, window_size: usize) {
	let _guard = subscribe();
	let stream_limited = config.stream_receive_window().into_inner() == window_size as u64;
	let mut pair = Pair::new(
		Default::default(),
		server::Config {
			transport: config,
			..server_config()
		},
	);
	let (client_ch, server_ch) = pair.connect();
	let msg = vec![0xAB; window_size + 10];

	// Stream reset before read
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	info!("writing");
	assert_eq!(pair.client_send(client_ch, s).write(&mut &msg[..]), Ok(window_size));
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[window_size..]),
		Poll::Pending
	);
	pair.drive();
	info!("resetting");
	pair.client_send(client_ch, s).reset(VarInt(42)).unwrap();
	pair.drive();

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_eq!(chunks.next(usize::MAX).err(), Some(recv::Error::Reset(VarInt(42))));

	// Happy path
	info!("writing");
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	assert_eq!(pair.client_send(client_ch, s).write(&mut &msg[..]), Ok(window_size));
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[window_size..]),
		Poll::Pending
	);

	pair.drive();
	let mut cursor = 0;
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	loop {
		match chunks.try_next(usize::MAX) {
			Poll::Ready(Ok(Some(chunk))) => {
				cursor += chunk.len();
			}
			Poll::Ready(Ok(None)) => {
				panic!("end of stream");
			}
			Poll::Pending => {
				break;
			}
			Poll::Ready(Err(e)) => {
				panic!("{}", e);
			}
		}
	}

	info!("finished reading");
	assert_eq!(cursor, window_size);
	// Lose the grant that releases the exhausted window. Count the frame, so a data loss or
	// an unrelated ACK cannot satisfy the activation proof.
	let grants = |pair: &mut Pair| {
		let stats = pair.server_conn_mut(server_ch).stats().frame_tx;
		if stream_limited {
			stats.max_stream_data
		} else {
			stats.max_data
		}
	};
	let before = grants(&mut pair);
	pair.to_client.loss = 1.0;
	drive_until(&mut pair, |pair| grants(pair) > before);
	let lost = grants(&mut pair);
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[..]),
		Poll::Pending,
		"the dropped grant did not reach the sender"
	);
	pair.to_client.loss = 0.0;
	pair.drive();
	assert!(grants(&mut pair) > lost, "flow-control credit was retransmitted");
	info!("writing");
	assert_eq!(pair.client_send(client_ch, s).write(&mut &msg[..]), Ok(window_size));
	assert_eq!(
		pair.client_send(client_ch, s).try_write(&mut &msg[window_size..]),
		Poll::Pending
	);

	pair.drive();
	let mut cursor = 0;
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	loop {
		match chunks.try_next(usize::MAX) {
			Poll::Ready(Ok(Some(chunk))) => {
				cursor += chunk.len();
			}
			Poll::Ready(Ok(None)) => {
				panic!("end of stream");
			}
			Poll::Pending => {
				break;
			}
			Poll::Ready(Err(e)) => {
				panic!("{}", e);
			}
		}
	}
	assert_eq!(cursor, window_size);

	info!("finished reading");
}

#[test]
fn stream_flow_control() {
	test_flow_control(
		transport::Config {
			limits: Limits {
				stream_receive_window: NonZeroU64::new(2000),
				..Limits::default()
			},
			..transport::Config::default()
		},
		2000,
	);
}

#[test]
fn conn_flow_control() {
	test_flow_control(
		transport::Config {
			limits: Limits {
				receive_window: NonZeroU64::new(2000),
				..Limits::default()
			},
			..transport::Config::default()
		},
		2000,
	);
}

/// With no `receive_window` set, one peer can make the other buffer at most 4 MiB across all of its
/// streams, however many it opens.
#[test]
fn default_conn_window_is_bounded() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	let stream_window = transport::Config::default().stream_receive_window().into_inner() as usize;
	let msg = vec![0xAB; stream_window];

	let mut written = 0;
	for _ in 0..8 {
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		if let Poll::Ready(result) = pair.client_send(client_ch, s).try_write(&mut &msg[..]) {
			written += result.unwrap();
		}
	}
	assert_eq!(written, 4 << 20);
}

#[test]
fn stop_opens_bidi() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	assert_eq!(pair.client_streams(client_ch).send_streams(), 0);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Bi, Default::default())
		.unwrap();
	assert_eq!(pair.client_streams(client_ch).send_streams(), 1);
	const ERROR: VarInt = VarInt(42);
	pair.client
		.connections
		.get_mut(&server_ch)
		.unwrap()
		.recv_stream(s)
		.stop(ERROR)
		.unwrap();
	let accept = Counter::new();
	assert!(
		pair.server_streams(server_ch)
			.poll_accept(&accept, Dir::Bi)
			.is_pending()
	);
	pair.drive();

	assert_eq!(accept.wakes(), 1);
	assert_eq!(pair.server_conn_mut(client_ch).streams().send_streams(), 0);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Bi), Some(stream) if stream == s);
	assert_eq!(pair.server_conn_mut(client_ch).streams().send_streams(), 1);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.try_next(usize::MAX), Poll::Pending);

	assert_matches!(
		pair.server_send(server_ch, s).write(&mut &b"foo"[..]),
		Err(send::Error::Stopped(ERROR))
	);
	assert_eq!(
		peek(|waiter| pair.server_send(server_ch, s).poll_end(waiter)),
		Poll::Ready(Ok(send::End::Stopped(ERROR)))
	);
}

#[test]
fn implicit_open() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let s1 = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let s2 = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s2).write(&mut &b"hello"[..]).unwrap();
	let accept = Counter::new();
	assert!(
		pair.server_streams(server_ch)
			.poll_accept(&accept, Dir::Uni)
			.is_pending()
	);
	pair.drive();
	assert_eq!(accept.wakes(), 1);
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Uni), Some(s1));
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Uni), Some(s2));
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Uni), None);
}

#[test]
fn zero_length_cid() {
	let _guard = subscribe();
	let cid_generator_factory: fn() -> Box<dyn ConnectionIdGenerator> =
		|| Box::new(RandomConnectionIdGenerator::new(0));
	// Multipath refuses zero-length CIDs
	let mut pair = Pair::new(
		endpoint::Config {
			cid_generator: Some(Arc::new(cid_generator_factory)),
			..endpoint::Config::default()
		},
		one_path_server_config(),
	);
	let (client_ch, server_ch) = pair.connect_with(one_path_client_config());
	// Ensure we can reconnect after a previous connection is cleaned up
	info!("closing");
	pair.client
		.connections
		.get_mut(&client_ch)
		.unwrap()
		.close(pair.time, VarInt(42), String::new());
	pair.drive();
	pair.server
		.connections
		.get_mut(&server_ch)
		.unwrap()
		.close(pair.time, VarInt(42), String::new());
	pair.connect_with(one_path_client_config());
}

#[test]
fn keep_alive() {
	let _guard = subscribe();
	const IDLE_TIMEOUT: u64 = 10;
	let server = server::Config {
		transport: transport::Config {
			limits: crate::Limits {
				ping_interval: Some(Duration::from_millis(IDLE_TIMEOUT / 2)),
				..crate::Limits::default()
			},
			idle_timeout: Some(Duration::from_millis(IDLE_TIMEOUT)),
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();
	// Run a good while longer than the idle timeout
	let end = pair.time.saturating_add(Duration::from_millis(20 * IDLE_TIMEOUT));
	while pair.time < end {
		if !pair.step()
			&& let Some(time) = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
		{
			pair.time = time;
		}
		assert!(!pair.client_conn_mut(client_ch).is_closed());
		assert!(!pair.server_conn_mut(server_ch).is_closed());
	}
}

/// Runs `pair` idle well past `idle_timeout`, asserting neither side closes or turns stale, and
/// returns the gaps between the instants either side sends: each probes once the other has been
/// unheard for its interval, so whichever side probes first sets the cadence.
fn idle_keep_alive_gaps(
	pair: &mut Pair,
	client_ch: ConnectionHandle,
	server_ch: ConnectionHandle,
	idle_timeout: Duration,
) -> Vec<Duration> {
	let end = pair.time.saturating_add(20 * idle_timeout);
	let sent = |pair: &mut Pair| {
		pair.client_conn_mut(client_ch).stats().path.sent_packets
			+ pair.server_conn_mut(server_ch).stats().path.sent_packets
	};
	let mut last_sent = sent(pair);
	let mut last = pair.time;
	let mut gaps = Vec::new();
	while pair.time < end {
		if !pair.step()
			&& let Some(time) = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
		{
			pair.time = time;
		}
		assert!(!pair.client_conn_mut(client_ch).is_closed());
		assert!(!pair.server_conn_mut(server_ch).is_closed());
		assert!(
			!pair.client_conn_mut(client_ch).is_stale(),
			"client stale at {:?}",
			pair.time
		);
		assert!(
			!pair.server_conn_mut(server_ch).is_stale(),
			"server stale at {:?}",
			pair.time
		);
		// Packets both sides send at one instant, a probe and its answer, are one exchange.
		let now = sent(pair);
		if now != last_sent && pair.time > last {
			gaps.push(pair.time - last);
			last = pair.time;
		}
		last_sent = now;
	}
	gaps
}

/// A peer advertising the smallest idle timeout the wire carries still idles on three probe
/// timeouts, so it draws PINGs no faster than those allow, and the connection stays up.
#[test]
fn keep_alive_floors_a_tiny_peer_idle_timeout_at_three_ptos() {
	let _guard = subscribe();
	let mut server = server_config();
	server.transport.idle_timeout = Some(Duration::from_millis(1));
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect_with(client_config());
	const IDLE: Duration = Duration::from_millis(50);
	let gaps = idle_keep_alive_gaps(&mut pair, client_ch, server_ch, IDLE);
	assert!(gaps.len() >= 10, "{gaps:?}");
	// A probe timeout is at least the RTT, the timer granularity, and the peer's max_ack_delay,
	// and a connection's jitter probes up to an eighth of the interval early.
	let rtt = pair.client_conn_mut(client_ch).stats().path.rtt;
	let max_ack_delay = transport::Config::default().max_ack_delay;
	let floor = 3 * (rtt + TIMER_GRANULARITY + max_ack_delay) * 3 / 10 * 7 / 8;
	assert!(
		gaps.len() as f64 <= (20 * IDLE).div_duration_f64(floor) + 1.0,
		"{floor:?}: {gaps:?}"
	);
}

/// The derived interval follows the local idle timeout whenever it is the smaller one.
#[test]
fn keep_alive_follows_the_local_idle_timeout() {
	let _guard = subscribe();
	let mut last = None;
	for local in [Duration::from_secs(10), Duration::from_secs(5)] {
		let mut server = server_config();
		server.transport.idle_timeout = Some(Duration::from_secs(30));
		let mut client = client_config();
		client.transport.idle_timeout = Some(local);
		let mut pair = Pair::new(Default::default(), server);
		let (client_ch, server_ch) = pair.connect_with(client);
		let gaps = idle_keep_alive_gaps(&mut pair, client_ch, server_ch, local);
		let longest = gaps.iter().copied().max().unwrap();
		assert!(longest * 3 < local, "{local:?}: {gaps:?}");
		assert!(last.is_none_or(|last| longest < last), "{local:?}: {gaps:?}");
		last = Some(longest);
	}
}

/// An explicit PING interval no shorter than the negotiated idle timeout falls back to the derived
/// interval. An unset interval also derives from the peer's shorter idle timeout.
#[test]
fn keep_alive_explicit_cap_and_default() {
	let _guard = subscribe();
	const IDLE: Duration = Duration::from_secs(2);
	let connect = |keep_alive, local_idle| {
		let mut server = server_config();
		server.transport.idle_timeout = Some(IDLE);
		let mut client = client_config();
		client.transport.limits.ping_interval = keep_alive;
		if let Some(local_idle) = local_idle {
			client.transport.idle_timeout = Some(local_idle);
		}
		let mut pair = Pair::new(Default::default(), server);
		let (client_ch, server_ch) = pair.connect_with(client);
		(pair, client_ch, server_ch)
	};

	let (mut pair, client_ch, server_ch) = connect(Some(Duration::from_secs(60)), None);
	let gaps = idle_keep_alive_gaps(&mut pair, client_ch, server_ch, IDLE);
	assert!(gaps.iter().all(|&gap| gap * 3 < IDLE), "{gaps:?}");

	let (mut pair, client_ch, server_ch) = connect(None, Some(Duration::from_secs(10)));
	let gaps = idle_keep_alive_gaps(&mut pair, client_ch, server_ch, IDLE);
	assert!(gaps.len() >= 10, "{gaps:?}");
	assert!(gaps.iter().all(|&gap| gap * 3 < IDLE), "{gaps:?}");
}

/// The largest idle timeout the wire carries derives a keep-alive too far out to schedule for the
/// end that sets it, which must not panic it or a peer without one.
#[test]
fn keep_alive_derived_from_a_huge_peer_idle_timeout() {
	let _guard = subscribe();
	let mut server = server_config();
	server.transport.idle_timeout = Some(Duration::from_millis(VarInt::MAX.into_inner()));
	let mut client = client_config();
	client.transport.idle_timeout = None;
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, _) = pair.connect_with(client);
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	assert!(!pair.client_conn_mut(client_ch).is_closed());
}

#[test]
fn ping_interval_derivation() {
	use transport::ping_interval as interval;
	let secs = Duration::from_secs;
	assert_eq!(interval(None, Some(secs(10))), secs(3));
	assert_eq!(interval(None, None), secs(9));
	assert_eq!(interval(None, Some(Duration::from_nanos(1))), Duration::from_nanos(1));
	assert_eq!(interval(Some(secs(5)), Some(secs(10))), secs(5));
	assert_eq!(interval(Some(secs(10)), Some(secs(10))), secs(3));
	assert_eq!(interval(Some(secs(60)), None), secs(60));
}

#[test]
fn cid_rotation() {
	let _guard = subscribe();
	const CID_TIMEOUT: Duration = Duration::from_secs(2);

	let cid_generator_factory: fn() -> Box<dyn ConnectionIdGenerator> =
		|| Box::new(*RandomConnectionIdGenerator::new(8).set_lifetime(CID_TIMEOUT));

	// Only test cid rotation on server side to have a clear output trace
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..endpoint::Config {
				cid_generator: Some(Arc::new(cid_generator_factory)),
				..endpoint::Config::default()
			}
		},
		true,
	)
	.unwrap();
	let client = Endpoint::new(endpoint::Config::default(), true).unwrap();

	let mut pair = Pair::new_from_endpoint(client, server);
	let (_, server_ch) = pair.connect();

	let mut round: u64 = 1;
	let mut stop = pair.time;
	let end = pair.time.saturating_add(5 * CID_TIMEOUT);

	use crate::LOC_CID_COUNT;
	use crate::cid_queue::CidQueue;
	let mut active_cid_num = CidQueue::LEN as u64 + 1;
	active_cid_num = active_cid_num.min(LOC_CID_COUNT);
	let mut left_bound = 0;
	let mut right_bound = active_cid_num - 1;

	while pair.time < end {
		stop = stop.saturating_add(CID_TIMEOUT);
		// Run a while until PushNewCID timer fires
		while pair.time < stop {
			if !pair.step()
				&& let Some(time) = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
			{
				pair.time = time;
			}
		}
		info!(
			"Checking active cid sequence range before {:?} seconds",
			round * CID_TIMEOUT.as_secs()
		);
		let _bound = (left_bound, right_bound);
		assert_matches!(pair.server_conn_mut(server_ch).active_local_cid_seq(), _bound);
		round += 1;
		left_bound += active_cid_num;
		right_bound += active_cid_num;
		pair.drive_server();
	}
}

#[test]
fn cid_retirement() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	// Server retires current active remote CIDs
	pair.server_conn_mut(server_ch).rotate_local_cid(1, Instant::now());
	pair.drive();
	// Any unexpected behavior may trigger TransportError::CONNECTION_ID_LIMIT_ERROR
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert!(!pair.server_conn_mut(server_ch).is_closed());
	assert_matches!(pair.client_conn_mut(client_ch).active_rem_cid_seq(), 1);

	use crate::LOC_CID_COUNT;
	use crate::cid_queue::CidQueue;
	let mut active_cid_num = CidQueue::LEN as u64;
	active_cid_num = active_cid_num.min(LOC_CID_COUNT);

	let next_retire_prior_to = active_cid_num + 1;
	pair.client_conn_mut(client_ch).ping();
	// Server retires all valid remote CIDs
	pair.server_conn_mut(server_ch)
		.rotate_local_cid(next_retire_prior_to, Instant::now());
	pair.drive();
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert!(!pair.server_conn_mut(server_ch).is_closed());

	assert_eq!(
		pair.client_conn_mut(client_ch).active_rem_cid_seq(),
		next_retire_prior_to,
	);
}

#[test]
fn finish_stream_flow_control_reordered() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive_client(); // Send stream data
	pair.server.drive(pair.time, pair.client.addr); // Receive

	// Issue flow control credit
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(
		chunks.next(usize::MAX),
		Ok(Some(chunk)) if chunk == MSG
	);

	pair.server.drive(pair.time, pair.client.addr);
	pair.server.delay_outbound(); // Delay it

	pair.client_send(client_ch, s).finish().unwrap();
	let end = Counter::new();
	assert!(pair.client_send(client_ch, s).poll_end(&end).is_pending());
	pair.drive_client(); // Send FIN
	pair.server.drive(pair.time, pair.client.addr); // Acknowledge
	pair.server.finish_delay(); // Add flow control packets after
	pair.drive();

	assert_eq!(end.wakes(), 1);
	assert_eq!(
		pair.client_send(client_ch, s).poll_end(&end),
		Poll::Ready(Ok(send::End::Finished))
	);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(None));
}

/// A server writing as soon as it accepts, before the client's Finished, sends that 0.5-RTT data
/// in its first flight: the client reads it the moment its own handshake completes, having sent
/// the server nothing more.
#[test]
fn server_half_rtt_data() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	// The server takes the client's Initial but transmits nothing yet.
	pair.server.receive_only(pair.time, pair.client.addr);
	let server_ch = pair.server.assert_accept();
	assert!(pair.server_conn_mut(server_ch).is_handshaking());

	const MSG: &[u8] = b"settings";
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive_server();

	// The client handles the server's first flight; its Finished stays with it.
	pair.client.drive(pair.time, pair.server.addr);
	assert!(is_connected(pair.client_conn_mut(client_ch)));
	assert!(pair.server_conn_mut(server_ch).is_handshaking());
	assert_matches!(pair.client_streams(client_ch).accept(Dir::Uni), Some(stream) if stream == s);
	let mut recv = pair.client_recv(client_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(Some(chunk)) if chunk == MSG);
}

/// Make `datagram` a slice of a larger receive batch, and return the rest of the batch
fn batched(datagram: &mut BytesMut) -> Bytes {
	let mut batch = BytesMut::from(&datagram[..]);
	batch.resize(64 * 1024, 0);
	*datagram = batch.split_to(datagram.len());
	batch.freeze()
}

/// Stream data waits for its reader without holding the receive batches it arrived in
#[test]
fn unread_stream_data_does_not_hold_its_batch() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let msg: Vec<u8> = (0..8 * 1024).map(|at| (at % 251) as u8).collect();
	assert_eq!(pair.client_send(client_ch, s).write(&mut &msg[..]).unwrap(), msg.len());
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive_client();

	let batches: Vec<_> = pair.server.inbound.iter_mut().map(|x| batched(&mut x.2)).collect();
	assert!(!batches.is_empty());
	assert!(!batches.iter().any(Bytes::is_unique));
	pair.drive();
	assert!(batches.iter().all(Bytes::is_unique), "unread data holds its batch");

	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(id) if id == s);
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	let mut read = Vec::new();
	while let Some(chunk) = chunks.next(usize::MAX).unwrap() {
		read.extend_from_slice(&chunk);
	}
	assert_eq!(read, msg);
}

#[test]
fn handshake_1rtt_handling() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();
	// Server now has 1-RTT keys, but remains in Handshake state until the TLS CFIN has
	// authenticated the client. Delay the final client handshake flight so that doesn't happen yet.
	pair.client.drive(pair.time, pair.server.addr);
	pair.client.delay_outbound();

	// Send some 1-RTT data which will be received first.
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	// The pacer holds it back at the instant the handshake flight left
	pair.time = pair.time.saturating_add(Duration::from_micros(1));
	pair.client.drive(pair.time, pair.server.addr);
	let early = pair.client.outbound.len();
	assert!(early > 0);

	// Add the handshake flight back on, and deliver only the 1-RTT data first.
	pair.client.finish_delay();
	pair.drive_client();
	let rest = pair.server.inbound.split_off(early);
	let batches: Vec<_> = pair.server.inbound.iter_mut().map(|x| batched(&mut x.2)).collect();
	assert!(!batches.iter().any(Bytes::is_unique));
	let received = pair.server_conn_mut(server_ch).stats().udp_rx.datagrams;
	pair.drive_server();
	// The 1-RTT data arrived ahead of the client's Finished, so the server has not processed it.
	let server = pair.server_conn_mut(server_ch);
	assert_eq!(server.stats().udp_rx.datagrams, received + early as u64);
	assert!(server.is_handshaking());
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), None);
	assert!(batches.iter().all(Bytes::is_unique), "an early packet holds its batch");

	pair.server.inbound.extend(rest);
	pair.drive();

	// The server buffered the early 1-RTT packet and processed it once the handshake completed,
	// so nothing had to be retransmitted.
	assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 0);
	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(
		chunks.next(usize::MAX),
		Ok(Some(chunk)) if chunk == MSG
	);
}

#[test]
fn handshake_packet_before_initial() {
	let _guard = subscribe();
	let mut server = server_config();
	let mut client = client_config();
	server.transport.max_paths = Some(std::num::NonZeroU8::MIN);
	client.transport.max_paths = server.transport.max_paths;
	let mut pair = Pair::new(Default::default(), server);
	let client_ch = pair.begin_connect(client);
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();

	// Split the server's first flight and deliver its Handshake packet before its Initial.
	let (time, ecn, mut initial) = pair.client.inbound.pop_front().unwrap();
	let (first, _) = PartialDecode::new(initial.clone(), &FixedLengthConnectionIdParser::new(0), true).unwrap();
	assert_eq!(first.space(), Some(SpaceId::Initial));
	let handshake = initial.split_off(first.len());
	// A 1-RTT PING arrives even earlier. Replaying the Handshake promotes the route
	// before the PING can be read.
	let ping = pair
		.server_conn_mut(server_ch)
		.forge_packet(time, SpaceId::Data, &[0x01]);
	pair.client.inbound.push_front((time, ecn, handshake));
	pair.client.inbound.push_front((time, ecn, ping.as_slice().into()));
	let rest = pair.client.inbound.split_off(2);
	let batches: Vec<_> = pair.client.inbound.iter_mut().map(|x| batched(&mut x.2)).collect();
	assert!(!batches.iter().any(Bytes::is_unique));
	pair.drive_client();
	assert!(batches.iter().all(Bytes::is_unique), "an early packet holds its batch");

	pair.client.inbound.push_back((time, ecn, initial));
	pair.client.inbound.extend(rest);
	pair.drive_client();
	assert!(is_connected(pair.client_conn_mut(client_ch)));
	assert!(pair.client_conn_mut(client_ch).is_many());
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_rx.ping, 1);
	pair.drive();

	assert_eq!(pair.server_conn_mut(server_ch).stats().path.lost_packets, 0);
}

#[test]
fn stop_before_finish() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive();

	info!("stopping stream");
	const ERROR: VarInt = VarInt(42);
	pair.server_recv(server_ch, s).stop(ERROR).unwrap();
	pair.drive();

	assert_matches!(
		pair.client_send(client_ch, s).finish(),
		Err(send::Error::Stopped(ERROR))
	);
}

#[test]
fn stop_during_finish() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive();

	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);
	info!("stopping and finishing stream");
	const ERROR: VarInt = VarInt(42);
	pair.server_recv(server_ch, s).stop(ERROR).unwrap();
	pair.drive_server();
	pair.client_send(client_ch, s).finish().unwrap();
	let end = Counter::new();
	assert!(pair.client_send(client_ch, s).poll_end(&end).is_pending());
	pair.drive_client();
	assert_eq!(end.wakes(), 1);
	assert_eq!(
		pair.client_send(client_ch, s).poll_end(&end),
		Poll::Ready(Ok(send::End::Stopped(ERROR)))
	);
}

// Ensure we can recover from loss of tail packets when the congestion window is full
#[test]
fn congested_tail_loss() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();

	const TARGET: u64 = 2048;
	assert!(pair.client_conn_mut(client_ch).congestion_window() > TARGET);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	// Send data without receiving ACKs until the congestion state falls below target
	while pair.client_conn_mut(client_ch).congestion_window() > TARGET {
		let n = pair.client_send(client_ch, s).write(&mut &[42; 1024][..]).unwrap();
		assert_eq!(n, 1024);
		pair.drive_client();
	}
	assert!(!pair.server.inbound.is_empty());
	pair.server.inbound.clear();
	// Ensure that the congestion state recovers after retransmits occur and are ACKed
	info!("recovering");
	pair.drive();
	assert!(pair.client_conn_mut(client_ch).congestion_window() > TARGET);
	pair.client_send(client_ch, s).write(&mut &[42; 1024][..]).unwrap();
}

// Send a tail-loss probe when GSO segment_size is less than INITIAL_MTU
#[test]
fn tail_loss_small_segment_size() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	// Keep IMMEDIATE_ACK out of the probe so the test isolates whether the available
	// DATAGRAM suppresses the fallback PING.
	pair.client_conn_mut(client_ch).disable_peer_ack_frequency();

	// No datagrams frames received in the handshake.
	let server_stats = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats.frame_rx.datagram, 0);

	const DGRAM_LEN: usize = 1000; // Below INITIAL_MTU after packet overhead.
	const DGRAM_NUM: u64 = 5; // Enough to build a GSO batch.

	info!("Sending an ack-eliciting datagram");
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Drop these packets on the server side.
	assert!(!pair.server.inbound.is_empty());
	pair.server.inbound.clear();

	// Doing one step makes the client advance time to the PTO fire time.
	info!("stepping forward to PTO");
	pair.step();
	let ping_count = pair.client_conn_mut(client_ch).stats().frame_tx.ping;

	// Still no datagrams frames received by the server.
	let server_stats = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats.frame_rx.datagram, 0);

	// Now we can send another batch of datagrams, so the PTO can send them instead of
	// sending a ping.  These are small enough that the segment_size is less than the
	// INITIAL_MTU.
	info!("Sending datagram batch");
	for _ in 0..DGRAM_NUM {
		pair.client_datagrams(client_ch)
			.send(Bytes::from(vec![0; DGRAM_LEN]), Default::default())
			.unwrap();
	}

	// If this succeeds the datagrams are received by the server and the client did not
	// crash.
	pair.drive();

	// Finally the server should have received some datagrams.
	let server_stats = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats.frame_rx.datagram, DGRAM_NUM);

	// DATAGRAM frames are ack-eliciting, so the loss probe does not need an additional PING.
	let client_stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(client_stats.frame_tx.ping, ping_count);
}

#[test]
fn tail_loss_probe_keeps_ping_when_datagram_does_not_fit() {
	let _guard = subscribe();

	const PATH_MTU: u16 = 1452;

	let client_config = {
		let mut config = client_config();
		config.transport.initial_mtu = PATH_MTU;
		config.transport.mtu_discovery = false;
		config
	};

	let mut pair = Pair::default();
	pair.mtu = PATH_MTU as usize;
	let (client_ch, server_ch) = pair.connect_with(client_config);

	pair.client_conn_mut(client_ch).disable_peer_ack_frequency();
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), PATH_MTU);

	// Establish an outstanding ack-eliciting packet and discard it.
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	assert!(!pair.server.inbound.is_empty());
	pair.server.inbound.clear();

	// Advance to the PTO without transmitting the queued loss probe yet.
	pair.step();
	let ping_count = pair.client_conn_mut(client_ch).stats().frame_tx.ping;

	// This fits the normal path MTU, but not a loss probe capped to INITIAL_MTU.
	let datagram_len = pair.client_datagrams(client_ch).max_size().unwrap();
	assert!(datagram_len > INITIAL_MTU as usize);
	pair.client_datagrams(client_ch)
		.send(Bytes::from(vec![0; datagram_len]), Default::default())
		.unwrap();

	pair.drive();

	// The probe must retain its PING when the queued DATAGRAM cannot fit in that packet.
	let client_stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(client_stats.frame_tx.ping, ping_count + 2);

	let server_stats = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats.frame_rx.datagram, 1);
}

/// A loss probe ended short by a datagram that fills a whole probe, but not one behind a PING,
/// ends the GSO batch instead of repeating its tiny size for the stream data queued behind.
#[test]
fn tail_loss_probe_ended_short_ends_the_gso_batch() {
	let _guard = subscribe();

	const PATH_MTU: u16 = 1452;

	let client_config = {
		let mut config = client_config();
		config.transport.initial_mtu = PATH_MTU;
		config.transport.mtu_discovery = false;
		config
	};

	let mut pair = Pair::default();
	pair.mtu = PATH_MTU as usize;
	let (client_ch, server_ch) = pair.connect_with(client_config);
	pair.client_conn_mut(client_ch).disable_peer_ack_frequency();

	// Establish an outstanding ack-eliciting packet and discard it.
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	assert!(!pair.server.inbound.is_empty());
	pair.server.inbound.clear();

	// Advance to the PTO without transmitting the queued loss probe yet.
	pair.step();

	// Fills a probe capped to INITIAL_MTU exactly.
	// Overhead: flags + CID + PN + tag + frame type + frame length = 1 + 8 + 1 + 16 + 1 + 2 = 29
	const DATAGRAM_LEN: usize = INITIAL_MTU as usize - 29;
	pair.client_datagrams(client_ch)
		.send(Bytes::from(vec![0; DATAGRAM_LEN]), Default::default())
		.unwrap();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0; 4096][..]).unwrap();
	pair.client_conn_mut(client_ch).ping();

	pair.drive();

	let server_stats = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats.frame_rx.datagram, 1);
	assert!(server_stats.frame_rx.stream > 0);
}

/// The first probe carries the lost stream data and any STOP_SENDING,
/// whether the control frame rode with the data or in a later packet.
#[test]
fn tail_loss_probe_resends_lost_data_and_control() {
	for control in [None, Some(ControlFrame::SamePacket), Some(ControlFrame::LaterPacket)] {
		tail_loss_probe_resends(control);
	}
}

/// Where a lost STOP_SENDING goes relative to the lost stream data
#[derive(Clone, Copy, PartialEq)]
enum ControlFrame {
	SamePacket,
	LaterPacket,
}

fn tail_loss_probe_resends(control: Option<ControlFrame>) {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let stopped = control.map(|_| {
		let s = pair
			.server_streams(server_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.server_send(server_ch, s).write(&mut &b"hi"[..]).unwrap();
		pair.drive();
		assert_eq!(pair.client_streams(client_ch).accept(Dir::Uni), Some(s));
		s
	});
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hello"[..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	if control == Some(ControlFrame::LaterPacket) {
		pair.drive_client();
	}
	if let Some(stopped) = stopped {
		pair.client_recv(client_ch, stopped).stop(VarInt(42)).unwrap();
	}
	pair.drive_client();
	// It is all lost, and so is every ACK the server sends from here on
	let packets = if control == Some(ControlFrame::LaterPacket) {
		2
	} else {
		1
	};
	assert_eq!(pair.server.inbound.len(), packets);
	pair.server.inbound.clear();
	pair.to_client.loss = 1.0;
	let before = pair.server_conn_mut(server_ch).stats().frame_rx;

	// Only the first probe reaches the server
	let start = pair.time;
	loop {
		pair.drive_client();
		if !pair.server.inbound.is_empty() {
			break;
		}
		assert!(pair.step(), "the connection went idle");
		assert!(pair.time - start < Duration::from_secs(10), "the client never probed");
	}
	pair.server.inbound.truncate(1);
	pair.to_server.loss = 1.0;
	while !pair.server.inbound.is_empty() {
		assert!(pair.step(), "the connection went idle");
	}

	let after = pair.server_conn_mut(server_ch).stats().frame_rx;
	assert!(after.stream > before.stream, "the first probe left out the data");
	assert_eq!(
		after.stop_sending - before.stop_sending,
		u64::from(control.is_some()),
		"the first probe left out the control frame"
	);
	assert_eq!(after.ping, before.ping, "the probe carried data, so it needed no PING");
}

/// Each probe of a PTO re-sends the next lost packet's control frames, even when the lost STREAM
/// data is too large for one probe and spills into the next
#[test]
fn tail_loss_probes_resend_each_control_frame() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.mtu = 1500;
	let (client_ch, server_ch) = pair.connect();
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), 1452);
	let stopped: Vec<_> = (0..2)
		.map(|_| {
			let s = pair
				.server_streams(server_ch)
				.open(Dir::Uni, Default::default())
				.unwrap();
			pair.server_send(server_ch, s).write(&mut &b"hi"[..]).unwrap();
			s
		})
		.collect();
	pair.drive();
	for &s in &stopped {
		assert_eq!(pair.client_streams(client_ch).accept(Dir::Uni), Some(s));
	}

	// A STOP_SENDING in each of two packets, then more STREAM data than a probe holds
	for &s in &stopped {
		pair.client_recv(client_ch, s).stop(VarInt(42)).unwrap();
		pair.drive_client();
	}
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 2000][..]).unwrap();
	pair.drive_client();
	// All of it is lost, and so is every ACK the server sends from here on
	assert_eq!(pair.server.inbound.len(), 4);
	pair.server.inbound.clear();
	pair.to_client.loss = 1.0;
	let before = pair.server_conn_mut(server_ch).stats().frame_rx;

	// Only the first PTO's probes reach the server
	let start = pair.time;
	loop {
		pair.drive_client();
		if !pair.server.inbound.is_empty() {
			break;
		}
		assert!(pair.step(), "the connection went idle");
		assert!(pair.time - start < Duration::from_secs(10), "the client never probed");
	}
	pair.to_server.loss = 1.0;
	while !pair.server.inbound.is_empty() {
		assert!(pair.step(), "the connection went idle");
	}

	let after = pair.server_conn_mut(server_ch).stats().frame_rx;
	assert_eq!(
		after.stop_sending - before.stop_sending,
		2,
		"a probe left out a lost control frame"
	);
}

// Respect max_datagrams when TLP happens
#[test]
fn tail_loss_respect_max_datagrams() {
	let _guard = subscribe();
	let client_config = {
		let mut c_config = client_config();
		//Disabling GSO, so only a single segment should be sent per iops
		c_config.transport.segmentation_offload = false;
		c_config
	};
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect_with(client_config);

	const DGRAM_LEN: usize = 1000; // High enough so GSO batch could be built
	const DGRAM_NUM: u64 = 5; // Enough to build a GSO batch.

	info!("Sending an ack-eliciting datagram");
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Drop these packets on the server side.
	assert!(!pair.server.inbound.is_empty());
	pair.server.inbound.clear();

	// Doing one step makes the client advance time to the PTO fire time.
	info!("stepping forward to PTO");
	pair.step();

	// start sending datagram batches but the first should be a TLP
	info!("Sending datagram batch");
	for _ in 0..DGRAM_NUM {
		pair.client_datagrams(client_ch)
			.send(Bytes::from(vec![0; DGRAM_LEN]), Default::default())
			.unwrap();
	}

	pair.drive();

	// Finally checking the number of sent udp datagrams match the number of iops
	let client_stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(client_stats.udp_tx.ios, client_stats.udp_tx.datagrams);
}

/// Writes more than a congestion window to a stream in a group at `stream`, queues datagrams in
/// a group at `datagram`, and returns how many datagrams the first flight carried.
fn first_flight_datagrams(stream: i64, datagram: i64) -> usize {
	const DATAGRAMS: usize = 8;
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	let conn = pair.server_conn_mut(server_ch);
	let streams = conn.send_groups().open(stream);
	let datagrams = conn.send_groups().open(datagram);
	let s = conn
		.streams()
		.open(
			Dir::Uni,
			send::Options {
				group: Some(&streams),
				priority: 0,
			},
		)
		.unwrap();
	conn.send_stream(s).write(&mut &[0; 256 * 1024][..]).unwrap();
	for _ in 0..DATAGRAMS {
		let options = send::Options {
			group: Some(&datagrams),
			priority: 0,
		};
		conn.datagrams().send(Bytes::from(vec![1; 100]), options).unwrap();
	}

	// One congestion-limited flight.
	pair.drive_server();
	pair.drive_client();
	assert!(pair.client_streams(client_ch).accept(Dir::Uni).is_some());
	let mut first = 0;
	while pair.client_datagrams(client_ch).recv().is_some() {
		first += 1;
	}

	// Nothing is dropped, only ordered.
	pair.drive();
	let mut rest = 0;
	while pair.client_datagrams(client_ch).recv().is_some() {
		rest += 1;
	}
	assert_eq!(first + rest, DATAGRAMS);
	first
}

#[test]
fn low_priority_datagrams_wait_behind_streams() {
	assert_eq!(first_flight_datagrams(1, 0), 0);
}

#[test]
fn high_priority_datagrams_preempt_streams() {
	assert_eq!(first_flight_datagrams(0, 1), 8);
}

#[test]
fn datagram_recv_buffer_overflow() {
	let _guard = subscribe();
	const PAYLOAD_WINDOW: usize = 100;
	const METADATA_WINDOW: usize = 2 * size_of::<Datagram>();
	const WINDOW: usize = PAYLOAD_WINDOW + METADATA_WINDOW;
	let server = server::Config {
		transport: transport::Config {
			// Account for exactly two datagrams of metadata space
			datagram: transport::datagram::Config {
				receive_buffer: Some(WINDOW),
				..transport::Config::default().datagram
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();
	let recv = Counter::new();
	assert!(pair.server_datagrams(server_ch).poll_recv(&recv).is_pending());
	assert_eq!(
		pair.client_conn_mut(client_ch).datagrams().max_size(),
		Datagram::max_payload(WINDOW as u64).map(|n| n as usize)
	);

	const DATA1: &[u8] = &[0xAB; (PAYLOAD_WINDOW / 3) + 1];
	const DATA2: &[u8] = &[0xBC; (PAYLOAD_WINDOW / 3) + 1];
	const DATA3: &[u8] = &[0xCD; (PAYLOAD_WINDOW / 3) + 1];
	pair.client_datagrams(client_ch)
		.send(Bytes::from(DATA1), Default::default())
		.unwrap();
	pair.client_datagrams(client_ch)
		.send(Bytes::from(DATA2), Default::default())
		.unwrap();
	pair.client_datagrams(client_ch)
		.send(Bytes::from(DATA3), Default::default())
		.unwrap();
	pair.drive();
	assert_eq!(recv.wakes(), 1);
	assert_eq!(pair.server_datagrams(server_ch).recv().unwrap(), DATA2);
	assert_eq!(pair.server_datagrams(server_ch).recv().unwrap(), DATA3);
	assert_matches!(pair.server_datagrams(server_ch).recv(), None);

	pair.client_datagrams(client_ch)
		.send(Bytes::from(DATA1), Default::default())
		.unwrap();
	pair.drive();
	assert_eq!(pair.server_datagrams(server_ch).recv().unwrap(), DATA1);
	assert_matches!(pair.server_datagrams(server_ch).recv(), None);
}

/// A datagram of the advertised maximum size is a valid frame, so its queue metadata
/// overflowing the receive buffer drops it rather than closing the connection.
#[test]
fn datagram_of_max_size_keeps_connection() {
	let _guard = subscribe();
	const WINDOW: usize = 1000;
	let server = server::Config {
		transport: transport::Config {
			datagram: transport::datagram::Config {
				receive_buffer: Some(WINDOW),
				..transport::Config::default().datagram
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();
	let recv = Counter::new();
	assert!(pair.server_datagrams(server_ch).poll_recv(&recv).is_pending());
	let max_size = pair.client_conn_mut(client_ch).datagrams().max_size().unwrap();
	assert_eq!(max_size, Datagram::max_payload(WINDOW as u64).unwrap() as usize);

	pair.client_datagrams(client_ch)
		.send(Bytes::from(vec![0xAB; max_size]), Default::default())
		.unwrap();
	pair.drive();
	// Dropped, so no receiver hears of it.
	assert_eq!(recv.wakes(), 0);
	assert!(!pair.server_conn_mut(server_ch).is_closed());

	const DATA: &[u8] = &[0xCD; 100];
	pair.client_datagrams(client_ch)
		.send(Bytes::from(DATA), Default::default())
		.unwrap();
	pair.drive();
	assert_eq!(recv.wakes(), 1);
	assert_eq!(pair.server_datagrams(server_ch).recv().unwrap(), DATA);
}

/// RFC 9221's `max_datagram_frame_size` counts the frame type and length, so a 1200-byte limit
/// (quicly's) carries a 1197-byte payload behind a 2-byte length
#[test]
fn datagram_max_size_fills_peer_frame_limit() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			datagram: transport::datagram::Config {
				receive_buffer: Some(1200),
				..transport::Config::default().datagram
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let transport = transport::Config {
		initial_mtu: 1452,
		mtu_discovery: false,
		..transport::Config::default()
	};
	let mut client = client_config();
	client.transport = transport;
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, _) = pair.connect_with(client);
	assert_eq!(pair.client_conn_mut(client_ch).datagrams().max_size(), Some(1197));
}

#[test]
fn datagram_larger_than_send_buffer_is_too_large() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let mut client_config = client_config();
	let mut transport_config = transport::Config::default();
	transport_config.datagram.send_buffer = 1;
	client_config.transport = transport_config;
	let (client_ch, _) = pair.connect_with(client_config);

	assert_matches!(
		pair.client_datagrams(client_ch)
			.send(Bytes::from_static(&[0; 2]), Default::default()),
		Err(datagram::Error::TooLarge)
	);
	assert_matches!(
		pair.client_datagrams(client_ch)
			.send(Bytes::from_static(&[0; 2]), Default::default()),
		Err(datagram::Error::TooLarge)
	);
}

#[test]
fn datagrams_are_unsupported_when_disabled_locally_or_by_the_peer() {
	let _guard = subscribe();
	// RFC 9221 treats an advertised frame size of zero as no DATAGRAM support.
	let default_window = transport::Config::default().datagram.receive_buffer;
	for (peer_window, local_window) in [
		(None, default_window),
		(Some(0), default_window),
		(default_window, None),
	] {
		let mut server = server_config();
		server.transport.datagram.receive_buffer = peer_window;
		let mut client = client_config();
		client.transport.datagram.receive_buffer = local_window;
		let mut pair = Pair::new(Default::default(), server);
		let (client_ch, _) = pair.connect_with(client);
		assert_matches!(pair.client_datagrams(client_ch).max_size(), None);
		assert_matches!(
			pair.client_datagrams(client_ch).send(Bytes::new(), Default::default()),
			Err(datagram::Error::Unsupported)
		);
	}
}

#[test]
fn large_initial() {
	let _guard = subscribe();
	let server_config = server::Config::new(Arc::new(server_crypto_with_alpn(vec![vec![0, 0, 0, 42]])));

	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	let client_crypto = client_crypto_with_alpn((0..1000u32).map(|x| x.to_be_bytes().to_vec()).collect());
	let cfg = client::Config::new(Arc::new(client_crypto));
	let client_ch = pair.begin_connect(cfg);
	pair.drive();
	let server_ch = pair.server.assert_accept();
	let client = pair.client_conn_mut(client_ch);
	assert!(has_handshake_data(client));
	assert!(is_connected(client));
	assert_established(pair.server_conn_mut(server_ch));
}

#[test]
/// Ensure that the end wait does not wake before the actual FIN is acked so the peer isn't left
/// hanging
fn finish_acked() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	let accept = Counter::new();
	assert!(
		pair.server_streams(server_ch)
			.poll_accept(&accept, Dir::Uni)
			.is_pending()
	);
	info!("client sends data to server");
	pair.drive_client(); // send data to server
	info!("server acknowledges data");
	pair.drive_server(); // process data and send data ack

	// Receive data
	assert_eq!(accept.wakes(), 1);
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(
		chunks.next(usize::MAX),
		Ok(Some(chunk)) if chunk == MSG
	);
	assert_matches!(chunks.try_next(usize::MAX), Poll::Pending);

	// Finish before receiving data ack
	pair.client_send(client_ch, s).finish().unwrap();
	let end = Counter::new();
	assert!(pair.client_send(client_ch, s).poll_end(&end).is_pending());
	// Send FIN, receive data ack
	info!("client receives ACK, sends FIN");
	pair.drive_client();
	// Check for premature finish from data ack
	assert_eq!(end.wakes(), 0);
	assert!(peek(|waiter| pair.client_send(client_ch, s).poll_end(waiter)).is_pending());
	// Process FIN ack
	info!("server ACKs FIN");
	pair.drive();
	assert_eq!(end.wakes(), 1);
	assert_eq!(
		pair.client_send(client_ch, s).poll_end(&end),
		Poll::Ready(Ok(send::End::Finished))
	);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(chunks.next(usize::MAX), Ok(None));
}

#[test]
/// Ensure that the end wait does not wake while there's still unacknowledged data
fn finish_retransmit() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	const MSG: &[u8] = b"hello";
	pair.client_send(client_ch, s).write(&mut &MSG[..]).unwrap();
	pair.drive_client(); // send data to server
	pair.server.inbound.clear(); // Lose it

	// Send FIN
	pair.client_send(client_ch, s).finish().unwrap();
	let end = Counter::new();
	assert!(pair.client_send(client_ch, s).poll_end(&end).is_pending());
	pair.drive_client();
	// Process FIN
	pair.drive_server();
	// Receive FIN ack, but no data ack
	pair.drive_client();
	// Check for premature finish from FIN ack
	assert_eq!(end.wakes(), 0);
	assert!(peek(|waiter| pair.client_send(client_ch, s).poll_end(waiter)).is_pending());
	// Recover
	pair.drive();
	assert_eq!(end.wakes(), 1);
	assert_eq!(
		pair.client_send(client_ch, s).poll_end(&end),
		Poll::Ready(Ok(send::End::Finished))
	);

	assert_matches!(pair.server_streams(server_ch).accept(Dir::Uni), Some(stream) if stream == s);

	let mut recv = pair.server_recv(server_ch, s);
	let mut chunks = recv.test_reader();
	assert_matches!(
		chunks.next(usize::MAX),
		Ok(Some(chunk)) if chunk == MSG
	);
	assert_matches!(chunks.next(usize::MAX), Ok(None));
}

/// Ensures that exchanging data on a client-initiated bidirectional stream works past the initial
/// stream window.
#[test]
fn repeated_request_response() {
	let _guard = subscribe();
	let server = server::Config {
		transport: transport::Config {
			limits: Limits {
				max_streams: NonZeroU64::new(1),
				..Limits::default()
			},
			..transport::Config::default()
		},
		..server_config()
	};
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect();
	const REQUEST: &[u8] = b"hello";
	const RESPONSE: &[u8] = b"world";
	for _ in 0..3 {
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Bi, Default::default())
			.unwrap();

		pair.client_send(client_ch, s).write(&mut &REQUEST[..]).unwrap();
		pair.client_send(client_ch, s).finish().unwrap();

		pair.drive();

		assert_eq!(pair.server_streams(server_ch).accept(Dir::Bi), Some(s));
		let mut recv = pair.server_recv(server_ch, s);
		let mut chunks = recv.test_reader();
		assert_matches!(
			chunks.next(usize::MAX),
			Ok(Some(chunk)) if chunk == REQUEST
		);

		assert_matches!(chunks.next(usize::MAX), Ok(None));

		pair.server_send(server_ch, s).write(&mut &RESPONSE[..]).unwrap();
		pair.server_send(server_ch, s).finish().unwrap();

		pair.drive();

		let mut recv = pair.client_recv(client_ch, s);
		let mut chunks = recv.test_reader();
		assert_matches!(
			chunks.next(usize::MAX),
			Ok(Some(chunk)) if chunk == RESPONSE
		);
		assert_matches!(chunks.next(usize::MAX), Ok(None));
	}
}

/// A server counts the client's first datagram toward its anti-amplification budget as it crossed
/// the wire, AEAD tag included
#[test]
fn server_counts_first_datagram_whole() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	let sent = pair.client_conn_mut(client_ch).stats().udp_tx.bytes;
	pair.server.drive_incoming(pair.time, pair.client.addr);
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert_eq!(pair.server_conn_mut(server_ch).total_recvd(), sent);
}

/// A server left less anti-amplification budget than its worst-case packet still probes a lost
/// Handshake at its actual size, with a PING when its queued CRYPTO does not fit
#[test]
fn amplification_limited_server_probes_handshake() {
	// Room for a PING but not a CRYPTO frame, as in the Nightly capture that found this
	probe_within_budget(Pair::default(), true, 48, Probe::Ping);
}

/// As [`amplification_limited_server_probes_handshake`], with the client's Initial ACK lost too:
/// the server's Initial probe, padded to 1200 bytes, cannot fit, so the Handshake one stands in
#[test]
fn amplification_limited_server_probes_handshake_for_initial() {
	probe_within_budget(Pair::default(), false, 48, Probe::Ping);
}

/// As [`amplification_limited_server_probes_handshake_for_initial`], with a budget that holds a
/// Handshake packet at its worst-case size but not a padded Initial, and a congestion window too
/// full for either: the Handshake probe stands in all the same, which no window holds back
#[test]
fn amplification_limited_server_probes_handshake_past_window() {
	const BUDGET: u64 = 1100;
	let mut congestion = congestion::cubic::Config::default();
	// Raised to two datagrams, which the server's first flight all but fills
	congestion.initial_window(0);
	let mut server = server_config();
	server.transport = transport::Config {
		congestion: Arc::new(congestion),
		..transport::Config::default()
	};
	probe_within_budget(Pair::new(Default::default(), server), false, BUDGET, Probe::Crypto);
}

/// The ACK-eliciting frame a server's probe carries
enum Probe {
	Ping,
	Crypto,
}

/// Loses the client's Finished, and its Initial ACK unless `initial_ack_arrives`, then requires
/// the server's probes to fit an anti-amplification budget of `budget` bytes, carrying `probe`
fn probe_within_budget(mut pair: Pair, initial_ack_arrives: bool, budget: u64, probe: Probe) {
	let _guard = subscribe();
	pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let server_ch = *pair.server.connections.keys().next().unwrap();

	pair.client.drive(pair.time, pair.server.addr);
	for (_, datagram) in pair.client.outbound.drain(..) {
		if initial_ack_arrives && datagram[0] & 0x30 == 0 {
			let initial = &datagram[..initial_packet_len(&datagram)];
			pair.server.inbound.push_back((pair.time, None, initial.into()));
		}
	}
	pair.server.drive(pair.time, pair.client.addr);
	pair.server.outbound.clear();
	assert!(!is_connected(pair.server_conn_mut(server_ch)));
	// The server's first probes go out, and are lost, while the budget still carries them
	advance_until_sent(&mut pair);
	pair.server.outbound.clear();

	let conn = pair.server_conn_mut(server_ch);
	if let Probe::Crypto = probe {
		let room = conn.congestion_window();
		assert!(
			room < budget,
			"the window leaves {room} bytes, letting the probe through anyway"
		);
	}

	conn.set_anti_amplification_budget(budget);
	let before = conn.stats().frame_tx;
	advance_until_sent(&mut pair);

	let sent: Vec<_> = pair.server.outbound.drain(..).collect();
	let total: usize = sent.iter().map(|(_, datagram)| datagram.len()).sum();
	assert!(total as u64 <= budget, "the probes overran the budget");
	for (_, datagram) in &sent {
		assert_eq!(datagram[0] & 0x30, 0x20, "a probe is not a Handshake packet");
	}
	let after = pair.server_conn_mut(server_ch).stats().frame_tx;
	match probe {
		Probe::Ping => assert_eq!(after.ping, before.ping + 1, "the probe elicits no ACK"),
		Probe::Crypto => assert!(after.crypto > before.crypto, "the probe carries no CRYPTO"),
	}
}

/// Advances the server alone until it sends, which the pacer may wake it for before its probe
/// timer does
fn advance_until_sent(pair: &mut Pair) {
	while pair.server.outbound.is_empty() {
		pair.time = pair.server.next_wakeup().expect("the server never probed");
		pair.server.drive(pair.time, pair.client.addr);
	}
}

/// The length of the Initial packet that opens `datagram`, ahead of any coalesced behind it
fn initial_packet_len(datagram: &[u8]) -> usize {
	let varint = |at: usize| -> (u64, usize) {
		let len = 1 << (datagram[at] >> 6);
		let value = datagram[at + 1..at + len]
			.iter()
			.fold(u64::from(datagram[at] & 0x3f), |acc, b| (acc << 8) | u64::from(*b));
		(value, len)
	};
	// flags + version, then each connection ID behind its length
	let mut at = 1 + 4;
	at += 1 + usize::from(datagram[at]);
	at += 1 + usize::from(datagram[at]);
	let (token, len) = varint(at);
	at += len + token as usize;
	let (length, len) = varint(at);
	at + len + length as usize
}

/// Ensures that the client sends an anti-deadlock probe after an incomplete server's first flight
#[test]
fn handshake_anti_deadlock_probe() {
	let _guard = subscribe();

	let (cert, key) = big_cert_and_key();
	let server = server_config_with_cert(cert.clone(), key);
	let client = client_config_with_certs(vec![cert]);
	let mut pair = Pair::new(Default::default(), server);

	let client_ch = pair.begin_connect(client);
	// Client sends initial
	pair.drive_client();
	// Server sends first flight, gets blocked on anti-amplification
	pair.drive_server();
	// Client acks...
	pair.drive_client();
	// ...but it's lost, so the server doesn't get anti-amplification credit from it
	pair.server.inbound.clear();
	// Client sends an anti-deadlock probe, and the handshake completes as usual.
	pair.drive();
	assert!(has_handshake_data(pair.client_conn_mut(client_ch)));
	assert!(is_connected(pair.client_conn_mut(client_ch)));
}

/// A client that has heard only an ACK-only Initial, its ClientHello acknowledged and the server's
/// flight lost, acknowledges it in its probe, so the server can declare that flight lost
#[test]
fn client_probe_acknowledges_ack_only_initial() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	// The server's flight is lost, and so is everything the client sends from here on
	pair.client.inbound.clear();
	pair.to_server.loss = 1.0;
	let server_ch = *pair.server.connections.keys().next().unwrap();

	let mut ranges = crate::range_set::ArrayRangeSet::new();
	ranges.insert(0..1);
	let mut ack = Vec::new();
	frame::Ack::encode(0, &ranges, None, false, &mut ack);
	let now = pair.time;
	let packet = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Initial, &ack);
	pair.client.inbound.push_back((now, None, packet.as_slice().into()));
	pair.client.drive(now, pair.server.addr);
	pair.client.outbound.clear();

	let before = pair.client_conn_mut(client_ch).stats().frame_tx;
	let sent = |pair: &mut Pair| {
		let stats = pair.client_conn_mut(client_ch).stats().frame_tx;
		stats.ping + stats.crypto
	};
	let probes = sent(&mut pair);
	while sent(&mut pair) == probes {
		assert!(pair.step(), "the client never probed");
	}
	let after = pair.client_conn_mut(client_ch).stats().frame_tx;
	assert!(
		after.acks > before.acks,
		"the probe left the ACK-only Initial unacknowledged"
	);
}

/// A server that sends HANDSHAKE_DONE before the client sent its Handshake flight leaves the client
/// no Initial keys, which it would otherwise drop only on sending that flight
#[test]
fn early_handshake_done_drops_initial_keys() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	let server = pair.server.addr;
	// HANDSHAKE_DONE behind the server's flight, which the client takes without transmitting
	let now = pair.time;
	let done = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Data, &[0x1e]);
	pair.client.inbound.push_back((now, None, done.as_slice().into()));
	pair.client.receive_only(now, server);
	assert!(is_confirmed(pair.client_conn_mut(client_ch)));

	// An Initial PING the client still held keys for would be read, on either route
	let pings = pair.client_conn_mut(client_ch).stats().frame_rx.ping;
	let ping = pair
		.server_conn_mut(server_ch)
		.forge_packet(now, SpaceId::Initial, &[0x01]);
	pair.client.inbound.push_back((now, None, ping.as_slice().into()));
	pair.client.receive_only(now, server);
	let client = pair.client_conn_mut(client_ch);
	// A closed connection would leave it unread too
	assert!(client.error().is_none());
	assert_eq!(client.stats().frame_rx.ping, pings);
}

/// The ack-eliciting frames the client has sent, which its probes carry
fn client_probes(pair: &mut Pair, ch: ConnectionHandle) -> u64 {
	let stats = pair.client_conn_mut(ch).stats();
	stats.frame_tx.stream + stats.frame_tx.ping + stats.frame_tx.immediate_ack
}

/// Drive the pair for `outage` with the client's packets lost, and the server's too unless
/// `one_way`, the server pinging every `ping` if set. Returns when, from the outage's start, the
/// client sent ack-eliciting frames.
fn probe_through_outage(
	pair: &mut Pair,
	(client_ch, server_ch): (ConnectionHandle, ConnectionHandle),
	outage: Duration,
	one_way: bool,
	ping: Option<Duration>,
) -> Vec<Duration> {
	pair.to_server.loss = 1.0;
	pair.to_client.loss = if one_way { 0.0 } else { 1.0 };
	let start = pair.time;
	let end = start.saturating_add(outage);
	let mut next_ping = ping.map(|_| start);
	let mut sent = client_probes(pair, client_ch);
	let mut probes = Vec::new();
	loop {
		if let (Some(at), Some(every)) = (next_ping, ping)
			&& at <= pair.time
		{
			pair.server_conn_mut(server_ch).ping();
			next_ping = Some(at.saturating_add(every));
		}
		pair.drive_client();
		pair.drive_server();
		let now = client_probes(pair, client_ch);
		if now > sent {
			probes.push(pair.time - start);
			sent = now;
		}
		let next = [pair.client.next_wakeup(), pair.server.next_wakeup(), next_ping]
			.into_iter()
			.flatten()
			.min();
		match next {
			Some(t) if t < end => pair.time = pair.time.max(t),
			_ => break,
		}
	}
	pair.time = end;
	pair.to_server.loss = 0.0;
	pair.to_client.loss = 0.0;
	probes
}

/// Connect `pair` over a 20 ms RTT, the client's last packet a PING whose ACK it has, so no
/// packet the server sends after it acknowledges anything new
fn settled_pair(pair: Pair) -> (Pair, ConnectionHandle, ConnectionHandle) {
	settled_pair_with(pair, client_config())
}

/// [`settled_pair`], the client dialing with `config`
fn settled_pair_with(mut pair: Pair, config: client::Config) -> (Pair, ConnectionHandle, ConnectionHandle) {
	pair.latency = Duration::from_millis(10);
	let (client_ch, server_ch) = pair.connect_with(config);
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	(pair, client_ch, server_ch)
}

/// Drive the pair until `done` holds, returning when it first did
fn drive_until(pair: &mut Pair, mut done: impl FnMut(&mut Pair) -> bool) -> Instant {
	loop {
		pair.drive_client();
		pair.drive_server();
		if done(pair) {
			return pair.time;
		}
		let next = [pair.client.next_wakeup(), pair.server.next_wakeup()]
			.into_iter()
			.flatten()
			.min()
			.expect("the connection went idle");
		pair.time = pair.time.max(next);
	}
}

/// Assert that each gap between `probes` is about twice the one before for two backoffs, and then
/// holds: an established connection's probe timeout stops at four times its base
fn assert_backs_off(probes: &[Duration]) {
	let gaps: Vec<_> = probes.windows(2).map(|sends| sends[1] - sends[0]).collect();
	assert!(gaps.len() >= 5, "{probes:?}");
	for (backoffs, gaps) in gaps.windows(2).enumerate() {
		let (gap, next) = (gaps[0], gaps[1]);
		match backoffs < 2 {
			true => assert!(next >= gap.mul_f32(1.9), "the client backs off: {probes:?}"),
			false => assert!(
				next >= gap.mul_f32(0.9) && next <= gap.mul_f32(1.1),
				"the client's backoff holds at its cap: {probes:?}"
			),
		}
	}
}

/// A path that drops everything for 5 s with the client's data in flight: the client's probes
/// back off while it hears nothing, and once the server is heard again the next one goes out
/// then, not at the backed-off timer.
#[test]
fn a_peer_heard_after_an_outage_brings_the_probe_forward() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = settled_pair(Pair::default());
	let rtt = pair.latency * 2;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hello"[..]).unwrap();

	// Ends between backed-off probes, well short of the next
	let probes = probe_through_outage(&mut pair, (client_ch, server_ch), Duration::from_secs(4), false, None);
	assert_backs_off(&probes);
	// Dark until the next probe, so the one after it is a whole backed-off timeout away.
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	let sent = client_probes(&mut pair, client_ch);
	drive_until(&mut pair, |pair| client_probes(pair, client_ch) > sent);
	pair.to_server.loss = 0.0;
	pair.to_client.loss = 0.0;

	let end = pair.time;
	let due = pair.client.next_wakeup().unwrap() - end;
	assert!(due > 3 * rtt, "the backed-off probe is due {due:?} after the outage");
	pair.server_conn_mut(server_ch).ping();
	let sent = client_probes(&mut pair, client_ch);
	let probed = drive_until(&mut pair, |pair| client_probes(pair, client_ch) > sent) - end;
	assert!(
		probed <= rtt,
		"the client probed {probed:?} after the outage, not {due:?}"
	);
	// The probe is an IMMEDIATE_ACK, whose ACK declares the data lost.
	let received = pair.server_conn_mut(server_ch).stats().frame_rx.stream;
	let delivered = drive_until(&mut pair, |pair| {
		pair.server_conn_mut(server_ch).stats().frame_rx.stream > received
	}) - end;
	assert!(
		delivered <= 2 * rtt,
		"the client's data arrived {delivered:?} after the outage"
	);
}

/// While only the client's packets are lost, a server heard every 50 ms says nothing of the
/// path the client's probes take, so they back off as if it were silent.
#[test]
fn a_peer_heard_through_a_one_way_outage_leaves_the_backoff() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = settled_pair(Pair::default());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hello"[..]).unwrap();

	let probes = probe_through_outage(
		&mut pair,
		(client_ch, server_ch),
		Duration::from_secs(5),
		true,
		Some(Duration::from_millis(50)),
	);
	assert_backs_off(&probes);
}

/// A packet the client handles in the instant its data goes out came before the data, so a probe
/// timeout with nothing heard after it still brings the next probe forward.
#[test]
fn a_peer_heard_as_the_data_left_still_brings_the_probe_forward() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = settled_pair(Pair::default());
	let rtt = pair.latency * 2;
	pair.server_conn_mut(server_ch).ping();
	pair.drive_server();
	pair.time = pair.time.saturating_add(pair.latency);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hello"[..]).unwrap();

	// The PING arrives now and the data leaves in the same drive, into an outage that lasts until
	// the client's first probe.
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	for _ in 0..2 {
		let sent = client_probes(&mut pair, client_ch);
		drive_until(&mut pair, |pair| client_probes(pair, client_ch) > sent);
	}
	pair.to_server.loss = 0.0;
	pair.to_client.loss = 0.0;

	let end = pair.time;
	let due = pair.client.next_wakeup().unwrap() - end;
	assert!(due > 3 * rtt, "the backed-off probe is due {due:?} after the outage");
	pair.server_conn_mut(server_ch).ping();
	let sent = client_probes(&mut pair, client_ch);
	let probed = drive_until(&mut pair, |pair| client_probes(pair, client_ch) > sent) - end;
	assert!(
		probed <= rtt,
		"the client probed {probed:?} after the outage, not {due:?}"
	);
}

/// A peer heard from a new address moves the connection to a path with nothing in flight, so
/// there is no probe to bring forward, even when a timer runs before anything is sent on it.
#[test]
fn a_peer_heard_on_a_new_path_brings_no_probe_forward() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = settled_pair(Pair::default());
	// The server's last packet is a PING whose ACK it has, so the client acknowledges nothing new.
	pair.server_conn_mut(server_ch).ping();
	pair.drive();
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &b"hello"[..]).unwrap();

	// The server's data and two probes go unheard.
	pair.to_server.loss = 1.0;
	pair.to_client.loss = 1.0;
	let server_probes = |pair: &mut Pair| {
		let stats = pair.server_conn_mut(server_ch).stats();
		stats.frame_tx.stream + stats.frame_tx.ping + stats.frame_tx.immediate_ack
	};
	for _ in 0..3 {
		let sent = server_probes(&mut pair);
		drive_until(&mut pair, |pair| server_probes(pair) > sent);
	}
	pair.to_server.loss = 0.0;
	pair.to_client.loss = 0.0;

	let moved = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	pair.client.addr = moved;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let (arrival, ecn, datagram) = pair.server.inbound.pop_front().unwrap();
	pair.time = arrival;
	let mut buf = Vec::new();
	let Some(DatagramEvent::ConnectionEvent(ch, event)) = pair.server.endpoint.handle(
		arrival,
		Received {
			remote: moved,
			local_ip: None,
			ecn,
			data: datagram,
			arrival: None,
		},
		&mut buf,
	) else {
		panic!("the PING did not reach the connection");
	};
	// The timer runs before the PATH_CHALLENGE goes out, as when the socket is backpressured.
	let conn = pair.server_conn_mut(ch);
	conn.handle_event(event);
	assert_eq!(conn.remote_address(), moved);
	conn.handle_timeout(arrival);

	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), moved);
}

/// A packet from another address, as after a NAT rebinding, doesn't cancel the CONNECTION_CLOSE a
/// closed connection still owes the validated one (RFC 9000 section 10.2.1)
#[test]
fn a_packet_from_another_address_leaves_the_close_owed() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	pair.drive();

	let now = pair.time;
	pair.server_conn_mut(server_ch).close(now, VarInt(42), "why".to_owned());
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let (_, ecn, ping) = pair.server.inbound.pop_front().unwrap();
	let moved = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), pair.next_port());
	let accepted = pair.server_conn_mut(server_ch).stats().frame_rx.ping;
	pair.server.receive_from(now, ecn, &ping, moved);
	pair.server.receive_only(now, moved);
	assert_eq!(
		pair.server_conn_mut(server_ch).stats().frame_rx.ping,
		accepted + 1,
		"the closed connection read the PING"
	);

	pair.drive_server();
	pair.drive_client();
	assert_matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::ApplicationClosed(close))
			if close.error_code == VarInt(42) && close.reason == "why"
	);
}

/// A closing endpoint sends only CONNECTION_CLOSE (RFC 9000 §10.2.1), so the PATH_CHALLENGE a
/// migration queued for the previous path never goes out after a close, and the close is the
/// first transmit, as drivers that publish a local close once it is sent rely on.
#[test]
fn a_close_drops_a_pending_path_challenge() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	pair.drive();

	let moved = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	pair.client.addr = moved;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let (arrival, ecn, datagram) = pair.server.inbound.pop_front().unwrap();
	pair.time = arrival;
	let mut buf = Vec::new();
	let Some(DatagramEvent::ConnectionEvent(ch, event)) = pair.server.endpoint.handle(
		arrival,
		Received {
			remote: moved,
			local_ip: None,
			ecn,
			data: datagram,
			arrival: None,
		},
		&mut buf,
	) else {
		panic!("the PING did not reach the connection");
	};
	assert_eq!(ch, server_ch);
	let conn = pair.server_conn_mut(server_ch);
	conn.handle_event(event);
	assert_eq!(conn.remote_address(), moved);

	let challenges = conn.stats().frame_tx.path_challenge;
	conn.close(arrival, 7u32.into(), String::new());
	let mut buf = Vec::new();
	let (close, _) = conn.transmit(arrival, 1, &mut buf).expect("the close goes out");
	assert_eq!(close.remote, moved, "the challenge to the previous path went out");
	assert_eq!(conn.stats().frame_tx.path_challenge, challenges);
	buf.clear();
	assert!(
		conn.transmit(arrival, 1, &mut buf).is_none(),
		"more than the close went out"
	);
}

/// A Version Negotiation packet carries no packet protection, so anyone on the path can send
/// one: it is not the peer heard again, and brings no probe forward.
#[test]
fn an_unprotected_packet_does_not_bring_the_probe_forward() {
	let _guard = subscribe();
	// Without connection IDs, a forged packet reaches the connection by its address alone, which
	// multipath refuses.
	let cids: fn() -> Box<dyn ConnectionIdGenerator> = || Box::new(RandomConnectionIdGenerator::new(0));
	let (mut pair, client_ch, server_ch) = settled_pair_with(
		Pair::new(
			endpoint::Config {
				cid_generator: Some(Arc::new(cids)),
				..endpoint::Config::default()
			},
			one_path_server_config(),
		),
		one_path_client_config(),
	);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &b"hello"[..]).unwrap();
	let probes = probe_through_outage(&mut pair, (client_ch, server_ch), Duration::from_secs(5), false, None);
	assert_backs_off(&probes);

	// Version Negotiation for a reserved version, with empty connection IDs.
	let forged = hex!("80 00000000 00 00 0a1a2a3a");
	pair.client
		.inbound
		.push_back((pair.time, None, BytesMut::from(&forged[..])));
	let sent = client_probes(&mut pair, client_ch);
	pair.drive_client();
	pair.drive_client();
	assert_eq!(
		client_probes(&mut pair, client_ch),
		sent,
		"a forged packet brought the probe forward"
	);
}

/// A client's lost Finished is probed at the Handshake space's own PTO, not one
/// still backed off from Initials lost before it (RFC 9002 A.11).
#[test]
fn lost_finished_after_initial_backoff() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	// Without latency the RTT is zero and every PTO is the timer granularity.
	pair.latency = Duration::from_millis(50);

	let client_ch = pair.begin_connect(client_config());
	// The client's first Initial and two probes are lost, backing its PTO off three times.
	for _ in 0..3 {
		pair.drive_client();
		pair.server.inbound.clear();
		pair.time = pair.client.next_wakeup().unwrap();
	}

	// The next probe gets through, until the client's Finished, which is lost.
	loop {
		pair.drive_client();
		if !pair.client_conn_mut(client_ch).is_handshaking() {
			break;
		}
		pair.drive_server();
		pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).unwrap();
	}
	pair.server.inbound.clear();
	let lost = pair.time;

	let server_ch = pair.server.assert_accept();
	while pair.server_conn_mut(server_ch).is_handshaking() {
		assert!(pair.step());
	}
	// One RTT is 100ms, so a retransmitted Finished arrives within about 400ms;
	// still backed off, it takes 2.5s.
	let elapsed = pair.time - lost;
	assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
}

/// A lost ACK of a multi-datagram flight's head is repeated in the next packet the receiver
/// sends in that space, so the sender learns the head arrived without waiting on another ACK.
#[test]
fn lost_handshake_ack_repeats_in_next_packet() {
	let _guard = subscribe();
	let (cert, key) = big_cert_and_key();
	let mut pair = Pair::new(Default::default(), server_config_with_cert(cert.clone(), key));
	pair.latency = Duration::from_millis(50);

	pair.begin_connect(client_config_with_certs(vec![cert]));
	pair.drive_client();
	pair.time = pair.server.next_wakeup().unwrap();
	pair.server.drive(pair.time, pair.client.addr);
	// Only the head of the server's flight arrives. The rest, whether sent with it or paced
	// out behind it, is lost.
	let mut lost = pair.server.outbound.len() - 1;
	pair.server.outbound.truncate(1);
	pair.drive_server();
	while pair.server.next_wakeup() < pair.client.next_wakeup() {
		pair.time = pair.server.next_wakeup().unwrap();
		pair.server.drive(pair.time, pair.client.addr);
		lost += pair.server.outbound.len();
		pair.server.outbound.clear();
	}
	assert!(lost > 0);
	let server_ch = pair.server.assert_accept();

	// The client ACKs the head, and that ACK is lost.
	pair.time = pair.client.next_wakeup().unwrap();
	pair.drive_client();
	assert!(!pair.server.inbound.is_empty());
	pair.server.inbound.clear();
	let acks = pair.server_conn_mut(server_ch).stats().frame_rx.acks;

	// The client's next packet is its PTO probe, which carries the ACK again.
	while pair.server.inbound.is_empty() {
		pair.time = pair.client.next_wakeup().unwrap();
		pair.drive_client();
	}
	pair.time = pair.server.inbound.front().unwrap().0;
	pair.drive_server();
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_rx.acks, acks + 1);
}

/// A server whose flight was lost re-sends it when the client repeats its ClientHello, rather than
/// at its own PTO (RFC 9002 §6.2.3)
#[test]
fn server_resends_flight_when_client_probes() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	// The client probes long before the server's 300ms PTO, as a peer with a lower initial RTT does
	let mut client = client_config();
	client.transport.initial_rtt = Duration::from_millis(10);
	let client_ch = pair.begin_connect(client);
	let start = pair.time;

	// The server's flight is lost
	pair.drive_client();
	pair.drive_server();
	pair.client.inbound.clear();
	let sent = pair.client_conn_mut(client_ch).stats().frame_tx.crypto;
	while pair.client_conn_mut(client_ch).stats().frame_tx.crypto == sent {
		pair.time = pair.client.next_wakeup().unwrap();
		pair.drive_client();
	}

	while !has_handshake_data(pair.client_conn_mut(client_ch)) {
		assert!(pair.step());
	}
	// Before the server's own first PTO, three times its initial RTT
	let pto = 3 * transport::Config::default().initial_rtt;
	assert!(pair.time - start < pto, "{:?}", pair.time - start);
}

/// A client that gets the server's Handshake packets without the ServerHello before them asks
/// for it again at once, rather than at its PTO (RFC 9002 §6.2.3)
#[test]
fn client_requests_lost_server_hello() {
	let _guard = subscribe();
	let (cert, key) = big_cert_and_key();
	let mut pair = Pair::new(Default::default(), server_config_with_cert(cert.clone(), key));
	pair.latency = Duration::from_millis(10);
	let client_ch = pair.begin_connect(client_config_with_certs(vec![cert]));
	pair.drive_client();
	pair.time = pair.server.next_wakeup().unwrap();
	pair.server.drive(pair.time, pair.client.addr);
	let start = pair.time;

	// The datagram carrying the ServerHello is lost, and the Handshake ones paced out behind it
	// arrive
	pair.server.outbound.pop_front();
	pair.drive_server();

	// The client asks by repeating its ClientHello, whose ACK was in the lost datagram: a server
	// following RFC 9002 §6.2.3's text re-sends on duplicate CRYPTO but only ACKs a PING
	let tx = pair.client_conn_mut(client_ch).stats().frame_tx;
	while pair.client_conn_mut(client_ch).stats().frame_tx.crypto == tx.crypto {
		assert!(pair.step());
	}
	let asked = pair.client_conn_mut(client_ch).stats().frame_tx;
	assert_eq!((asked.crypto, asked.ping), (tx.crypto + 1, tx.ping));

	while !has_handshake_data(pair.client_conn_mut(client_ch)) {
		assert!(pair.step());
	}
	// Three round trips and the pacing between datagrams, against a 300ms PTO: one to hear the
	// ServerHello is missing, then two for the flight sent again, which the anti-amplification
	// limit splits around an ACK
	let rtt = 2 * pair.latency;
	assert!(pair.time - start < 4 * rtt, "{:?}", pair.time - start);
	pair.drive();
	assert!(is_confirmed(pair.client_conn_mut(client_ch)));
}

/// A server's handshake PTO carries its whole lost flight, Initial and Handshake coalesced, so the
/// probe's first datagram alone completes the client's handshake
#[test]
fn handshake_pto_coalesces_lost_flight() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	// The server's whole flight is lost, up to its PTO's probe, a padded Initial
	pair.client.inbound.clear();
	loop {
		pair.time = pair.server.next_wakeup().unwrap();
		pair.server.drive(pair.time, pair.client.addr);
		if pair
			.server
			.outbound
			.front()
			.is_some_and(|(t, _)| t.size >= MIN_INITIAL_SIZE as usize)
		{
			break;
		}
		pair.server.outbound.clear();
	}
	pair.server.outbound.truncate(1);
	pair.drive_server();
	pair.drive_client();
	assert!(is_connected(pair.client_conn_mut(client_ch)));
}

/// CRYPTO recovered early goes ahead of a flight the anti-amplification limit still holds back,
/// since a client buffers only so far past the offset it is missing
#[test]
fn recovered_crypto_precedes_unsent_flight() {
	let _guard = subscribe();
	let (cert, key) = big_cert_and_key();
	let mut pair = Pair::new(Default::default(), server_config_with_cert(cert.clone(), key));
	pair.latency = Duration::from_millis(10);
	let mut client = client_config_with_certs(vec![cert]);
	// Less than the flight, more than the anti-amplification limit lets out at once
	client.transport.crypto_buffer_size = 4096;
	let client_ch = pair.begin_connect(client);
	pair.drive_client();
	pair.time = pair.server.next_wakeup().unwrap();
	pair.server.drive(pair.time, pair.client.addr);

	// The ServerHello and the flight's first bytes are lost
	pair.server.outbound.pop_front();
	pair.drive();
	assert!(is_confirmed(pair.client_conn_mut(client_ch)));
}

/// A requeued handshake flight goes out in offset order, behind none of its later bytes.
///
/// The client, with a 4 KiB crypto buffer, holds the flight up to the datagram lost at offset
/// 4420. Its retransmission is lost too, and the flight's tail never arrived, so a probe re-sends
/// both; a tail ahead of the retransmission lands past the client's buffer and closes it.
#[test]
fn requeued_crypto_keeps_offset_order() {
	let _guard = subscribe();
	let (cert, key) = big_cert_and_key();
	let mut pair = Pair::new(Default::default(), server_config_with_cert(cert.clone(), key));
	pair.latency = Duration::from_millis(10);
	let mut client = client_config_with_certs(vec![cert]);
	client.transport.crypto_buffer_size = 4096;
	let client_ch = pair.begin_connect(client);

	// The server's datagrams by index: 4 holds offset 4420, 6 to 8 the flight's tail, and 12 the
	// retransmission of 4420
	const LOST: [usize; 5] = [4, 6, 7, 8, 12];
	let mut sent = 0;
	while !is_confirmed(pair.client_conn_mut(client_ch)) {
		pair.drive_client();
		pair.server.drive(pair.time, pair.client.addr);
		let outbound = mem::take(&mut pair.server.outbound);
		let batch = outbound.len();
		for (index, datagram) in (sent..).zip(outbound) {
			if !LOST.contains(&index) {
				pair.server.outbound.push_back(datagram);
			}
		}
		sent += batch;
		pair.drive_server();
		// Nothing left to wake: a closed client fails the assertion below
		match min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()) {
			Some(t) => pair.time = pair.time.max(t),
			None => break,
		}
	}
	assert!(is_confirmed(pair.client_conn_mut(client_ch)));
}

/// A server lacking the client's Finished acknowledges the client's ACK-only Handshake packet in
/// an ack-eliciting one, once: a client that only ACKs the server's PING otherwise never learns
/// its Finished was lost, nor that its address is validated, so its PTO stays backed off (RFC 9002
/// §6.2.1)
#[test]
fn server_acks_client_ack_only_handshake_packet() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(10);
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	// The client's Finished is lost, with everything else it sends until the server's flight is in
	while !is_connected(pair.client_conn_mut(client_ch)) {
		pair.drive_server();
		let arrival = pair.client.inbound.front().map(|(at, ..)| *at);
		pair.time = min_opt(arrival, pair.server.next_wakeup()).unwrap();
		pair.client.drive(pair.time, pair.server.addr);
		pair.client.outbound.clear();
	}
	let server_ch = pair.server.assert_accept();

	// The ACKs and PINGs the server sends for a client Handshake packet acknowledging all the
	// client received and nothing else, as a client that does not re-send its Finished early sends
	let client_acks = |pair: &mut Pair| {
		let largest = pair
			.client_conn_mut(client_ch)
			.largest_received(SpaceId::Handshake)
			.expect("the client still holds the handshake");
		let mut ranges = crate::range_set::ArrayRangeSet::new();
		ranges.insert(0..largest + 1);
		let mut ack = Vec::new();
		frame::Ack::encode(0, &ranges, None, false, &mut ack);
		let now = pair.time;
		let packet = pair
			.client_conn_mut(client_ch)
			.forge_packet(now, SpaceId::Handshake, &ack);
		pair.server.inbound.push_back((now, None, packet.as_slice().into()));
		let before = pair.server_conn_mut(server_ch).stats().frame_tx;
		// Well inside a round trip, past the pacing between the server's packets
		let deadline = now.saturating_add(Duration::from_millis(5));
		loop {
			pair.drive_server();
			match pair.server.next_wakeup() {
				Some(wakeup) if wakeup <= deadline => pair.time = pair.time.max(wakeup),
				_ => break,
			}
		}
		// The client takes in the answer, but anything it sends back is lost
		pair.time = deadline.saturating_add(pair.latency);
		pair.client.drive(pair.time, pair.server.addr);
		pair.client.outbound.clear();
		let after = pair.server_conn_mut(server_ch).stats().frame_tx;
		(after.acks - before.acks, after.ping - before.ping)
	};

	// The server holds no other client packet to acknowledge, so its ACK is of the forged one
	assert_eq!(client_acks(&mut pair), (1, 1));
	let tokens = pair.server_conn_mut(server_ch).stats().frame_tx.new_token;
	assert!(tokens > 0);
	// Acknowledging that answer ends the exchange
	assert_eq!(client_acks(&mut pair), (0, 0));
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_tx.new_token, tokens);
}

/// An ACK buffered behind a lost Finished must not stretch the server's probe timeout past
/// the client's idle deadline. Until HANDSHAKE_DONE the client cannot probe its lost request.
#[test]
fn lost_handshake_done_after_late_finished() {
	const REQUEST: &[u8] = b"GET /file\r\n";
	let _guard = subscribe();
	let mut pair = Pair::default();
	let client = client_config();
	let idle = client.transport.idle_timeout.unwrap();
	let client_ch = pair.begin_connect(client);
	pair.drive_client();
	pair.drive_server();
	let server_ch = pair.server.assert_accept();
	pair.drive_client();
	let finished = mem::take(&mut pair.server.inbound);
	assert!(is_connected(pair.client_conn_mut(client_ch)));
	pair.server_conn_mut(server_ch).disable_peer_ack_frequency();
	pair.client_conn_mut(client_ch).disable_peer_ack_frequency();
	let request = pair
		.client_streams(client_ch)
		.open(Dir::Bi, Default::default())
		.unwrap();
	pair.client_send(client_ch, request).write(&mut &REQUEST[..]).unwrap();
	pair.client_send(client_ch, request).finish().unwrap();
	let rtt = Duration::from_millis(20);
	pair.time = pair.time.saturating_add(rtt);
	pair.drive_client();
	assert!(pair.client_conn_mut(client_ch).stats().frame_tx.stream > 0);
	pair.server.inbound.clear();

	// Only ACKs make it back. First acknowledge the server's Handshake flight, then
	// its 1-RTT NEW_TOKEN packet, both a round trip after they were sent.
	let ack = |pair: &mut Pair, space| {
		let now = pair.time;
		let client = pair.client_conn_mut(client_ch);
		let mut ranges = ArrayRangeSet::new();
		ranges.insert_one(client.largest_received(space).unwrap());
		let mut payload = Vec::new();
		frame::Ack::encode(0, &ranges, None, false, &mut payload);
		let packet = client.forge_packet(now, space, &payload);
		pair.server.inbound.push_back((now, None, packet.as_slice().into()));
		pair.drive_server();
	};
	ack(&mut pair, SpaceId::Handshake);
	pair.client.receive_only(pair.time, pair.server.addr);
	assert!(pair.client_conn_mut(client_ch).stats().frame_rx.new_token > 0);
	pair.time = pair.time.saturating_add(rtt);
	ack(&mut pair, SpaceId::Data);
	ack(&mut pair, SpaceId::Handshake);

	// Another Handshake packet keeps the handshake alive during the 31 s stall.
	pair.time = pair.time.saturating_add(Duration::from_secs(16));
	ack(&mut pair, SpaceId::Handshake);
	pair.client.receive_only(pair.time, pair.server.addr);
	let deadline = pair.time.saturating_add(idle);
	pair.time = pair.time.saturating_add(Duration::from_secs(15));
	for (_, ecn, packet) in finished {
		pair.server.inbound.push_back((pair.time, ecn, packet));
	}
	pair.drive_server();
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_tx.handshake_done, 1);
	assert_eq!(pair.server_conn_mut(server_ch).rtt(), rtt);

	// Lose the confirmation and the first two probe flights. At the backoff cap
	// let only the PING and its ACK through to expose the loss.
	while pair.server_conn_mut(server_ch).pto_count(path::Id::ZERO).unwrap() < 3 {
		pair.client.inbound.clear();
		pair.time = pair.server.next_wakeup().unwrap();
		assert!(pair.time < deadline, "no probe before client idle");
		pair.drive_server();
	}
	assert!(pair.server_conn_mut(server_ch).stats().frame_tx.handshake_done > 1);
	pair.client.receive_only(pair.time, pair.server.addr);
	assert!(!is_confirmed(pair.client_conn_mut(client_ch)));
	ack(&mut pair, SpaceId::Data);
	pair.drive();
	assert!(is_confirmed(pair.client_conn_mut(client_ch)));
	assert_eq!(pair.server_streams(server_ch).accept(Dir::Bi), Some(request));
	let mut recv = pair.server_recv(server_ch, request);
	assert_matches!(recv.test_reader().next(usize::MAX), Ok(Some(chunk)) if chunk == REQUEST);
}

/// With a 300ms initial PTO, the third probe is due after 2.1s, beyond the 2s idle timeout.
/// The handshake timeout governs until the handshake completes.
#[test]
fn handshake_outlasts_short_idle_timeout() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let transport = transport::Config {
		idle_timeout: Some(Duration::from_secs(2)),
		..transport::Config::default()
	};
	let mut client = client_config();
	client.transport = transport;

	let client_ch = pair.begin_connect(client);
	let start = pair.time;
	// Lose the first flight and the probes within the idle timeout. The first probe goes out 2ms late.
	pair.drive_client();
	pair.server.inbound.clear();
	pair.time = pair
		.client
		.next_wakeup()
		.unwrap()
		.saturating_add(Duration::from_millis(2));
	loop {
		pair.drive_client();
		pair.server.inbound.clear();
		pair.time = pair.client.next_wakeup().unwrap();
		if pair.time - start > Duration::from_secs(2) {
			break;
		}
	}

	pair.drive();
	assert!(has_handshake_data(pair.client_conn_mut(client_ch)));
	assert!(is_connected(pair.client_conn_mut(client_ch)));
}

/// A handshake idle timeout too long to add to an `Instant` never fires, instead of panicking.
#[test]
fn unbounded_handshake_idle_timeout() {
	let _guard = subscribe();
	let transport = transport::Config {
		handshake_timeout: Duration::MAX,
		..transport::Config::default()
	};
	let mut server = server_config();
	server.transport = transport.clone();
	let mut client = client_config();
	client.transport = transport;

	let mut pair = Pair::new(Default::default(), server);
	pair.connect_with(client);
}

/// Once established, a connection whose peer goes silent idles out at the negotiated idle
/// timeout, not the longer handshake idle timeout.
#[test]
fn established_idles_out_at_negotiated_timeout() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let transport = transport::Config {
		idle_timeout: Some(Duration::from_secs(2)),
		..transport::Config::default()
	};
	let mut client = client_config();
	client.transport = transport;

	let client_ch = pair.begin_connect(client);
	loop {
		pair.drive_client();
		if !pair.client_conn_mut(client_ch).is_handshaking() {
			break;
		}
		pair.drive_server();
		pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()).unwrap();
	}
	let established = pair.time;

	// Nothing reaches the client once it is established.
	while !pair.client_conn_mut(client_ch).is_closed() {
		pair.client.inbound.clear();
		if !pair.step() && !pair.client_conn_mut(client_ch).is_closed() {
			pair.time = pair.client.next_wakeup().expect("an open connection has an idle timer");
		}
	}
	let elapsed = pair.time - established;
	assert!(
		(Duration::from_secs(2)..Duration::from_secs(3)).contains(&elapsed),
		"{elapsed:?}"
	);
}

/// The server can send its full anti-amplification allowance across a shallow link.
#[test]
fn server_can_send_three_initial_datagrams() {
	let _guard = subscribe();
	let (cert, key) = big_cert_and_key();
	let server = server_config_with_cert(cert.clone(), key);
	let client = client_config_with_certs(vec![cert]);
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = Duration::from_millis(50);
	pair.to_client.bottleneck = Some(Bottleneck::timed(125_000, Duration::from_millis(5)));

	let client_ch = pair.begin_connect(client);
	pair.drive_client();
	// The Initial and two Handshake datagrams should cross the shallow queue
	// before the client can return any anti-amplification credit.
	pair.time = pair.server.next_wakeup().unwrap();
	pair.drive_server();
	while pair.server.next_wakeup() < pair.client.next_wakeup() {
		pair.time = pair.server.next_wakeup().unwrap();
		pair.drive_server();
	}
	assert_eq!(pair.client.inbound.len(), 3);
	assert_eq!(pair.to_client.bottleneck.as_ref().unwrap().stats.dropped, 0);

	pair.drive();
	assert!(has_handshake_data(pair.client_conn_mut(client_ch)));
	assert!(is_connected(pair.client_conn_mut(client_ch)));
}

/// Generate a big fat certificate that can't fit inside the initial anti-amplification limit
fn big_cert_and_key() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
	cert_with_names(1000)
}

/// Vary the certificate size to control how many datagrams carry the first flight.
fn cert_with_names(names: usize) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
	let cert = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let mut params = rcgen::CertificateParams::new(
			Some("localhost".into())
				.into_iter()
				.chain((0..names).map(|x| format!("foo_{x}")))
				.collect::<Vec<_>>(),
		)?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok(rcgen::CertifiedKey { cert, signing_key })
	})()
	.unwrap();

	(
		cert.cert.into(),
		PrivateKeyDer::Pkcs8(cert.signing_key.serialize_der().into()),
	)
}

#[test]
fn malformed_token_len() {
	let _guard = subscribe();
	let client_addr = "[::2]:7890".parse().unwrap();
	let mut server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let mut buf = Vec::with_capacity(server.max_udp_payload_size() as usize);
	server.handle(
		Instant::now(),
		Received {
			remote: client_addr,
			local_ip: None,
			ecn: None,
			data: hex!("8900 0000 0101 0000 1b1b 841b 0000 0000 3f00")[..].into(),
			arrival: None,
		},
		&mut buf,
	);
}

#[test]
fn loss_probe_requests_immediate_ack() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.drive();

	let stats_after_connect = pair.client_conn_mut(client_ch).stats();

	// Lose a ping
	let default_mtu = mem::replace(&mut pair.mtu, 0);
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	pair.mtu = default_mtu;

	// Drive the connection further so a loss probe is sent
	pair.drive();

	// Assert that two IMMEDIATE_ACKs were sent (two loss probes)
	let stats_after_recovery = pair.client_conn_mut(client_ch).stats();
	assert_eq!(
		stats_after_recovery.frame_tx.immediate_ack - stats_after_connect.frame_tx.immediate_ack,
		2
	);
}

#[test]
/// This is mostly a sanity check to ensure our testing code is correctly dropping packets above the
/// pmtu
fn connect_too_low_mtu() {
	let _guard = subscribe();
	let mut pair = Pair::default();

	// The maximum payload size is lower than 1200, so no packages will get through!
	pair.mtu = 1000;

	pair.begin_connect(client_config());
	pair.drive();
	pair.server.assert_no_accept();
}

#[test]
fn connect_lost_mtu_probes_do_not_trigger_congestion_control() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.mtu = 1200;

	let (client_ch, server_ch) = pair.connect();
	pair.drive();

	let client_stats = pair.client_conn_mut(client_ch).stats();
	let server_stats = pair.server_conn_mut(server_ch).stats();

	// Sanity check (all MTU probes should have been lost)
	assert_eq!(client_stats.path.sent_plpmtud_probes, 9);
	assert_eq!(client_stats.path.lost_plpmtud_probes, 9);
	assert_eq!(server_stats.path.sent_plpmtud_probes, 9);
	assert_eq!(server_stats.path.lost_plpmtud_probes, 9);

	// No congestion events
	assert_eq!(client_stats.path.congestion_events, 0);
	assert_eq!(server_stats.path.congestion_events, 0);
}

/// An MTU probe is ack-eliciting data like any other, so a congestion window too small for it
/// holds it back
#[test]
fn mtu_probes_respect_the_congestion_window() {
	let _guard = subscribe();
	// Room for a datagram at the initial MTU of 1200 bytes, short of the smallest probe
	let factory = Arc::new(PacketRecorderFactory {
		window: Some(1300),
		..Default::default()
	});
	let transport = transport::Config {
		congestion: factory,
		..transport::Config::default()
	};
	let mut server_cfg = server_config();
	server_cfg.transport = transport.clone();
	let mut pair = Pair::new(Default::default(), server_cfg);
	let mut client_cfg = client_config();
	client_cfg.transport = transport;
	pair.mtu = 1500;
	let (client_ch, server_ch) = pair.connect_with(client_cfg);
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().path.sent_plpmtud_probes, 0);
	assert_eq!(pair.server_conn_mut(server_ch).stats().path.sent_plpmtud_probes, 0);
}

/// A lost ACK-only packet reached no congestion response, so a late ACK of it proves none
/// spurious, and a real response stays in place
#[test]
fn late_ack_only_packet_is_no_spurious_loss() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	pair.drive();
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	// The server answers each burst with an ACK-only packet
	let burst = |pair: &mut Pair| {
		pair.client_send(client_ch, s).write(&mut &[42; 4000][..]).unwrap();
		while pair.client.inbound.is_empty() {
			assert!(pair.step(), "the server sent no ACK");
		}
	};

	burst(&mut pair);
	let late = mem::take(&mut pair.client.inbound);
	// Later ACKs, and the client's ACK of a PING, show it lost
	for _ in 0..3 {
		burst(&mut pair);
	}
	pair.server_conn_mut(server_ch).ping();
	pair.drive();
	let stats = pair.server_conn_mut(server_ch).stats().path;
	assert!(stats.lost_packets > 0, "the held ACK was never declared lost");
	assert_eq!(stats.congestion_events, 0, "a lost packet was ack-eliciting");

	// It arrives after all, and the client's ACK of the next PING covers it
	pair.client.inbound.extend(late);
	pair.server_conn_mut(server_ch).ping();
	pair.drive();
	assert_eq!(
		pair.server_conn_mut(server_ch).stats().path.spurious_congestion_events,
		0
	);
}

/// A pair whose client overtakes PINGs on demand with [`overtake`], 10 ms apart
///
/// Packet numbers are consecutive, so a skipped one never widens a gap.
fn reordering_pair() -> (Pair, ConnectionHandle) {
	let mut pair = Pair::default();
	// A PING arrives a millisecond or two late, inside the time threshold of 9/8 RTT, which with
	// no delay would bottom out at a millisecond
	pair.latency = Duration::from_millis(10);
	let (client_ch, _) = pair.connect_without_ack_frequency(client_config_with_deterministic_pns());
	pair.drive();
	(pair, client_ch)
}

/// Delivers a client PING behind the later ones `bursts` adds up to, which the server
/// acknowledges a burst at a time, then the late PING's ACK behind one more PING
fn overtake(pair: &mut Pair, client_ch: ConnectionHandle, bursts: &[usize]) {
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	let (_, ecn, held) = pair.server.inbound.pop_back().expect("the PING is in flight");
	for &burst in bursts {
		for _ in 0..burst {
			pair.client_conn_mut(client_ch).ping();
			pair.drive_client();
		}
		pair.time = pair.time.saturating_add(Duration::from_millis(1));
	}
	let (arrival, ..) = *pair.server.inbound.back().expect("the later PINGs are in flight");
	pair.server
		.inbound
		.push_back((arrival.saturating_add(Duration::from_millis(1)), ecn, held));
	// The pair idles once no timer runs, with the ACK of the late PING still in flight; one more
	// PING waits behind it
	pair.drive();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
}

/// A packet overtaken by more than the packet threshold is declared lost, until its late ACK
/// shows the path reorders that far: the same reordering again is no loss (RFC 9002 section
/// 6.1.1), so a path that reorders stops reading as a lossy one
#[test]
fn reordering_a_late_ack_showed_is_no_loss_again() {
	let _guard = subscribe();
	let (mut pair, client_ch) = reordering_pair();
	// Acknowledged three and then two at a time, so the farthest reordering shows only after the
	// loss is declared
	overtake(&mut pair, client_ch, &[3, 2]);
	let first = pair.client_conn_mut(client_ch).stats().path;
	assert_eq!(
		first.lost_packets, 1,
		"three later packets acknowledged first declare it lost"
	);
	assert_eq!(first.spurious_congestion_events, 1, "it arrived after all");

	overtake(&mut pair, client_ch, &[3, 2]);
	let second = pair.client_conn_mut(client_ch).stats().path;
	assert_eq!(
		second.lost_packets, first.lost_packets,
		"the same reordering was declared lost again"
	);
	assert_eq!(second.congestion_events, first.congestion_events);
}

/// Reordering deeper than the cap raises the packet threshold only to the cap, 20: a packet 19
/// later ones overtake is no loss, and one 20 overtake is lost again
#[test]
fn reordering_beyond_the_cap_raises_the_threshold_to_the_cap() {
	let _guard = subscribe();
	let (mut pair, client_ch) = reordering_pair();
	overtake(&mut pair, client_ch, &[3, 27]);
	let first = pair.client_conn_mut(client_ch).stats().path;
	assert_eq!(first.lost_packets, 1);
	assert_eq!(first.spurious_congestion_events, 1);

	overtake(&mut pair, client_ch, &[19]);
	let below = pair.client_conn_mut(client_ch).stats().path;
	assert_eq!(
		below.lost_packets, first.lost_packets,
		"the threshold stayed under the cap"
	);

	overtake(&mut pair, client_ch, &[20]);
	let at = pair.client_conn_mut(client_ch).stats().path;
	assert_eq!(
		at.lost_packets,
		below.lost_packets + 1,
		"the threshold rose past the cap"
	);
	assert_eq!(at.spurious_congestion_events, first.spurious_congestion_events + 1);
}

#[test]
fn connect_detects_mtu() {
	let _guard = subscribe();
	let max_udp_payload_and_expected_mtu = &[(1200, 1200), (1400, 1389), (1500, 1452)];

	for &(pair_max_udp, expected_mtu) in max_udp_payload_and_expected_mtu {
		let mut pair = Pair::default();
		pair.mtu = pair_max_udp;
		let (client_ch, server_ch) = pair.connect();
		pair.drive();

		assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), expected_mtu);
		assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), expected_mtu);
	}
}

/// A path MTU past a 2-byte Length field's 16,383 bytes still carries long-header packets: a
/// server Handshake flight bigger than that, and a client Initial padded to such a `min_mtu`.
#[test]
fn long_header_packets_fit_a_large_mtu() {
	let _guard = subscribe();
	const MTU: u16 = 20_000;

	// Two thousand names make a certificate past 16,383 bytes
	let (cert, key) = (|| -> std::result::Result<_, rcgen::Error> {
		let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
		let names = iter::once("localhost".into()).chain((0..2000).map(|x| format!("foo_{x}")));
		let mut params = rcgen::CertificateParams::new(names.collect::<Vec<_>>())?;
		params.serial_number = Some(1u64.into());
		let cert = params.self_signed(&signing_key)?;
		Ok((
			CertificateDer::from(cert),
			PrivateKeyDer::Pkcs8(signing_key.serialize_der().into()),
		))
	})()
	.unwrap();
	assert!(cert.len() > 16_383);

	for client_min_mtu in [INITIAL_MTU, MTU] {
		let transport = transport::Config {
			initial_mtu: MTU,
			mtu_discovery: false,
			..transport::Config::default()
		};
		let mut server = server_config_with_cert(cert.clone(), key.clone_key());
		server.transport = transport.clone();
		let mut client = client_config_with_certs(vec![cert.clone()]);
		client.transport = transport::Config {
			min_mtu: client_min_mtu,
			..transport
		};
		let endpoint = endpoint::Config {
			max_udp_payload_size: MTU,
			..endpoint::Config::default()
		};

		let mut pair = Pair::new(endpoint, server);
		pair.mtu = MTU.into();
		let (client_ch, server_ch) = pair.connect_with(client);

		assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), MTU);
		assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), MTU);
	}
}

#[test]
fn migrate_without_mtud_respects_peer_max_udp_payload_size() {
	let _guard = subscribe();
	const INITIAL_MTU: u16 = 16000;
	const PEER_MAX: u16 = 1200;
	let transport = || transport::Config {
		initial_mtu: INITIAL_MTU,
		mtu_discovery: false,
		..transport::Config::default()
	};
	let endpoint = endpoint::Config {
		max_udp_payload_size: PEER_MAX,
		..endpoint::Config::default()
	};
	let factory = Arc::new(MtuRecorderFactory::default());
	let mut server_config = server_config();
	server_config.transport = transport::Config {
		congestion: factory.clone(),
		..transport()
	};
	let mut client_config = client_config();
	client_config.transport = transport();
	let mut pair = Pair::new(endpoint, server_config);
	let (client_ch, server_ch) = pair.connect_with(client_config);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), PEER_MAX);

	// Moving to another IP, unlike a NAT rebinding, builds the server a fresh path.
	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), PEER_MAX);
	// The new path's controller starts at the peer's limit too, not at the initial MTU
	assert_eq!(
		*factory.0.lock().unwrap(),
		[
			MtuEvent::Build(INITIAL_MTU),
			MtuEvent::Update(PEER_MAX),
			MtuEvent::Build(PEER_MAX),
		]
	);
}

#[test]
fn migrate_detects_new_mtu_and_respects_original_peer_max_udp_payload_size() {
	let _guard = subscribe();

	let client_max_udp_payload_size: u16 = 1400;

	// Set up a client with a max payload size of 1400 (and use the defaults for the server)
	let server_endpoint_config = endpoint::Config::default();
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..server_endpoint_config
		},
		true,
	)
	.unwrap();
	let client_endpoint_config = endpoint::Config {
		max_udp_payload_size: client_max_udp_payload_size,
		..endpoint::Config::default()
	};
	let client = Endpoint::new(client_endpoint_config, true).unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	pair.mtu = 1300;

	// Connect
	let (client_ch, server_ch) = pair.connect();
	pair.drive();

	// Sanity check: MTUD ran to completion (the numbers differ because binary search stops when
	// changes are smaller than 20, otherwise both endpoints would converge at the same MTU of 1300)
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), 1293);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), 1300);

	// Migrate client to a different port (and simulate a higher path MTU)
	pair.mtu = 1500;
	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	pair.drive();

	// Sanity check: the server saw that the client address was updated
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);

	// MTU detection has successfully run after migrating
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), client_max_udp_payload_size);

	// Sanity check: the client keeps the old MTU, because migration is triggered by incoming
	// packets from a different address
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), 1293);
}

#[test]
fn migration_mtu_probes_respect_anti_amplification_limit() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	pair.drive();
	assert_eq!(usize::from(pair.server_conn_mut(server_ch).path_mtu()), DEFAULT_MTU);

	// The server's own counters. From here on everything it receives comes from the client's new
	// address, and everything it sends goes there too, bar the single padded PATH_CHALLENGE it
	// sends to the old address when it migrates.
	let server_stats = |pair: &mut Pair| pair.server_conn_mut(server_ch).stats();
	let before = server_stats(&mut pair);
	let path_responses = |pair: &mut Pair| pair.client_conn_mut(client_ch).stats().frame_tx.path_response;
	let path_responses_before = path_responses(&mut pair);

	// The client shows up at a new IP address, as after a NAT rebinding that changed its public
	// address. The server starts MTU discovery from scratch for the new path.
	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[0xab; 700][..]).unwrap();

	// Until the new path is validated, the server includes a PATH_CHALLENGE in every packet it
	// sends there, padded to `INITIAL_MTU`; only MTU probes are larger. Lose the datagrams of up to
	// `INITIAL_MTU` so the path stays unvalidated, and deliver the probes.
	let lose = |datagram: &[u8]| datagram.len() <= usize::from(INITIAL_MTU);

	// Delivering the client's data from its new address migrates the server onto the new path,
	// where MTU discovery starts over from `INITIAL_MTU`
	assert!(step_losing_server_datagrams(&mut pair, lose));
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), INITIAL_MTU);

	// Hold the path unvalidated for as long as the server keeps trying to validate it, which ends
	// when its path validation timer expires, because every PATH_CHALLENGE is lost
	while pair.server_conn_mut(server_ch).remote_address() == pair.client.addr {
		let now = server_stats(&mut pair);
		let sent = now.udp_tx.bytes - before.udp_tx.bytes;
		let received = now.udp_rx.bytes - before.udp_rx.bytes;
		info!(sent, received, "bytes exchanged with the unvalidated address");
		// The anti-amplification limit is three times the bytes received on the path.
		// `transmit` still starts a full-size datagram while any of that budget is left, and the
		// PATH_CHALLENGE to the old address is counted here too, so allow two more datagrams of
		// the unvalidated path's `INITIAL_MTU` on top.
		assert!(
			sent < 3 * received + 2 * u64::from(INITIAL_MTU),
			"server sent {sent} bytes to an unvalidated address it received {received} bytes from"
		);
		// MTU probes are not subject to the limit above, so they must wait for validation
		assert_eq!(
			now.path.sent_plpmtud_probes, before.path.sent_plpmtud_probes,
			"server sent an MTU probe to an unvalidated address"
		);
		assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), INITIAL_MTU);
		if !step_losing_server_datagrams(&mut pair, lose) {
			break;
		}
	}
	assert_eq!(
		path_responses(&mut pair),
		path_responses_before,
		"no PATH_CHALLENGE should have reached the client yet"
	);

	// More data from the client lifts the limit, a PATH_CHALLENGE gets through, the path is
	// validated, and MTU discovery runs on it, back up from `INITIAL_MTU`
	pair.client_send(client_ch, s).write(&mut &[0xab; 700][..]).unwrap();
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert!(path_responses(&mut pair) > path_responses_before);
	assert!(server_stats(&mut pair).path.sent_plpmtud_probes > before.path.sent_plpmtud_probes);
	assert_eq!(usize::from(pair.server_conn_mut(server_ch).path_mtu()), DEFAULT_MTU);
}

/// Like [`Pair::step`], but the server's datagrams that `lose` selects never leave it
///
/// Returns false once neither endpoint has anything scheduled.
fn step_losing_server_datagrams(pair: &mut Pair, lose: impl Fn(&[u8]) -> bool) -> bool {
	pair.drive_client();
	pair.server.drive(pair.time, pair.client.addr);
	pair.server.outbound.retain(|(_, datagram)| !lose(datagram));
	pair.drive_server();

	match min_opt(pair.client.next_wakeup(), pair.server.next_wakeup()) {
		Some(t) => {
			pair.time = pair.time.max(t);
			true
		}
		None => false,
	}
}

#[test]
fn connect_runs_mtud_again_after_600_seconds() {
	let _guard = subscribe();
	let mut server_config = server_config();
	let mut client_config = client_config();

	// Note: we use an infinite idle timeout to ensure we can wait 600 seconds without the
	// connection closing
	server_config.transport.idle_timeout = None;
	client_config.transport.idle_timeout = None;

	let mut pair = Pair::new(Default::default(), server_config);
	pair.mtu = 1400;
	let (client_ch, server_ch) = pair.connect_with(client_config);
	pair.drive();

	// Sanity check: the mtu has been discovered
	let client_conn = pair.client_conn_mut(client_ch);
	assert_eq!(client_conn.path_mtu(), 1389);
	assert_eq!(client_conn.stats().path.sent_plpmtud_probes, 5);
	assert_eq!(client_conn.stats().path.lost_plpmtud_probes, 3);
	let server_conn = pair.server_conn_mut(server_ch);
	assert_eq!(server_conn.path_mtu(), 1389);
	assert_eq!(server_conn.stats().path.sent_plpmtud_probes, 5);
	assert_eq!(server_conn.stats().path.lost_plpmtud_probes, 3);

	// Sanity check: the mtu does not change after the fact, even though the link now supports a
	// higher udp payload size
	pair.mtu = 1500;
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), 1389);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), 1389);

	// The MTU changes after 600 seconds, because now MTUD runs for the second time
	pair.time = pair.time.saturating_add(Duration::from_secs(600));
	pair.drive();
	assert!(!pair.client_conn_mut(client_ch).is_closed());
	assert!(!pair.server_conn_mut(client_ch).is_closed());
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), 1452);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), 1452);
}

#[test]
fn blackhole_after_mtu_change_repairs_itself() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.mtu = 1500;
	let (client_ch, server_ch) = pair.connect();
	pair.drive();

	// Sanity check
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), 1452);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), 1452);

	// Back to the base MTU
	pair.mtu = 1200;

	// The payload is sent in packets of the detected MTU, which the link now drops. A loss probe,
	// capped to the minimum MTU, gets one packet's data through, so it takes a payload of many
	// packets for their losses to reveal the black hole.
	let payload = vec![42; 13000];
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &payload[..]).unwrap();
	let out_of_bounds = pair.drive_bounded();

	if out_of_bounds {
		panic!("Connections never reached an idle state");
	}

	let recv = pair.server_recv(server_ch, s);
	let buf = stream_chunks(recv);

	// The whole payload arrived in the end
	assert_eq!(buf.len(), 13000);

	// Sanity checks (black hole detected after 3 lost packets)
	let client_stats = pair.client_conn_mut(client_ch).stats();
	assert!(client_stats.path.lost_packets >= 3);
	assert!(client_stats.path.congestion_events >= 3);
	assert_eq!(client_stats.path.black_holes_detected, 1);
}

#[test]
fn mtud_probes_include_immediate_ack() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.drive();

	let stats = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats.path.sent_plpmtud_probes, 4);

	// Each probe contains a ping and an immediate ack
	assert_eq!(stats.frame_tx.ping, 4);
	assert_eq!(stats.frame_tx.immediate_ack, 4);
}

#[test]
fn packet_splitting_with_default_mtu() {
	let _guard = subscribe();

	// The payload needs to be split in 2 in order to be sent, because it is higher than the max MTU
	let payload = vec![42; 1300];

	let mut pair = Pair::default();
	pair.mtu = 1200;
	let (client_ch, _) = pair.connect();
	pair.drive();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	pair.client_send(client_ch, s).write(&mut &payload[..]).unwrap();
	pair.client.drive(pair.time, pair.server.addr);
	assert_eq!(pair.client.outbound.len(), 2);

	pair.drive_client();
	assert_eq!(pair.server.inbound.len(), 2);
}

#[test]
fn packet_splitting_not_necessary_after_higher_mtu_discovered() {
	let _guard = subscribe();
	let payload = vec![42; 1300];

	let mut pair = Pair::default();
	pair.mtu = 1500;

	let (client_ch, _) = pair.connect();
	pair.drive();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	pair.client_send(client_ch, s).write(&mut &payload[..]).unwrap();
	pair.client.drive(pair.time, pair.server.addr);
	assert_eq!(pair.client.outbound.len(), 1);

	pair.drive_client();
	assert_eq!(pair.server.inbound.len(), 1);
}

#[test]
fn single_ack_eliciting_packet_triggers_ack_after_delay() {
	let _guard = subscribe();
	let mut pair = Pair::default_with_deterministic_pns();
	let (client_ch, _) = pair.connect_with(client_config_with_deterministic_pns());
	pair.drive();

	let stats_after_connect = pair.client_conn_mut(client_ch).stats();

	let start = pair.time;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client(); // Send ping
	pair.drive_server(); // Process ping
	pair.drive_client(); // Give the client a chance to process an ack, so our assertion can fail

	// Sanity check: the time hasn't advanced in the meantime)
	assert_eq!(pair.time, start);

	let stats_after_ping = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats_after_ping.frame_tx.ping - stats_after_connect.frame_tx.ping, 1);
	assert_eq!(stats_after_ping.frame_rx.acks - stats_after_connect.frame_rx.acks, 0);

	pair.client.capture_inbound_packets = true;
	pair.drive();
	let stats_after_drive = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats_after_drive.frame_rx.acks - stats_after_ping.frame_rx.acks, 1);

	// The time is start + max_ack_delay
	let max_ack_delay = transport::Config::default().max_ack_delay;
	assert_eq!(pair.time, start.saturating_add(max_ack_delay));

	// The ACK delay is properly calculated
	assert_eq!(pair.client.captured_packets.len(), 1);
	let mut frames = frame::Iter::new(pair.client.captured_packets.remove(0).into(), false)
		.unwrap()
		.collect::<Result<Vec<_>, _>>()
		.unwrap();
	assert_eq!(frames.len(), 1);
	if let Frame::Ack(ack) = frames.remove(0) {
		let ack_delay_exp = TransportParameters::default().ack_delay_exponent;
		let delay = ack.delay << ack_delay_exp.into_inner();
		assert_eq!(delay, max_ack_delay.as_micros() as u64);
	} else {
		panic!("Expected ACK frame");
	}

	// Sanity check: no loss probe was sent, because the delayed ACK was received on time
	assert_eq!(stats_after_drive.frame_tx.ping - stats_after_connect.frame_tx.ping, 1);
}

#[test]
fn immediate_ack_triggers_ack() {
	let _guard = subscribe();
	let mut pair = Pair::default_with_deterministic_pns();
	let (client_ch, _) = pair.connect_with(client_config_with_deterministic_pns());
	pair.drive();

	let acks_after_connect = pair.client_conn_mut(client_ch).stats().frame_rx.acks;

	pair.client_conn_mut(client_ch).immediate_ack();
	pair.drive_client(); // Send immediate ack
	pair.drive_server(); // Process immediate ack
	pair.drive_client(); // Give the client a chance to process the ack

	let acks_after_ping = pair.client_conn_mut(client_ch).stats().frame_rx.acks;

	assert_eq!(acks_after_ping - acks_after_connect, 1);
}

#[test]
fn out_of_order_ack_eliciting_packet_triggers_ack() {
	let _guard = subscribe();
	let mut pair = Pair::default_with_deterministic_pns();
	let (client_ch, server_ch) = pair.connect_without_ack_frequency(client_config_with_deterministic_pns());
	pair.drive();

	let default_mtu = pair.mtu;

	let client_stats_after_connect = pair.client_conn_mut(client_ch).stats();
	let server_stats_after_connect = pair.server_conn_mut(server_ch).stats();

	// Send a packet that won't arrive right away (it will be dropped and be re-sent later)
	pair.mtu = 0;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Sanity check (ping sent, no ACK received)
	let client_stats_after_first_ping = pair.client_conn_mut(client_ch).stats();
	assert_eq!(
		client_stats_after_first_ping.frame_tx.ping - client_stats_after_connect.frame_tx.ping,
		1
	);
	assert_eq!(
		client_stats_after_first_ping.frame_rx.acks - client_stats_after_connect.frame_rx.acks,
		0
	);

	// Restore the default MTU and send another ping, which will arrive earlier than the dropped one
	pair.mtu = default_mtu;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	pair.drive_server();
	pair.drive_client();

	// Client sanity check (ping sent, one ACK received)
	let client_stats_after_second_ping = pair.client_conn_mut(client_ch).stats();
	assert_eq!(
		client_stats_after_second_ping.frame_tx.ping - client_stats_after_connect.frame_tx.ping,
		2
	);
	assert_eq!(
		client_stats_after_second_ping.frame_rx.acks - client_stats_after_connect.frame_rx.acks,
		1
	);

	// Server checks (single ping received, ACK sent)
	let server_stats_after_second_ping = pair.server_conn_mut(server_ch).stats();
	assert_eq!(
		server_stats_after_second_ping.frame_rx.ping - server_stats_after_connect.frame_rx.ping,
		1
	);
	assert_eq!(
		server_stats_after_second_ping.frame_tx.acks - server_stats_after_connect.frame_tx.acks,
		1
	);
}

/// A packet that asks for no ACK draws none, marked CE or not (RFC 9000 section 13.2.1), so an
/// exchange over a path that marks both directions ends with the ACK of its last PING
#[test]
fn ack_only_packet_with_ce_bit_draws_no_ack() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = settled_pair(Pair::default());
	pair.congestion_experienced = true;
	pair.sent = Some(Vec::new());
	let received = pair.client_conn_mut(client_ch).ecn_counters(SpaceId::Data).ce;

	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	assert!(!pair.drive_bounded(), "the ends never went idle");

	assert_eq!(pair.sent.as_ref().unwrap().len(), 2, "the PING and its ACK");
	// The mark still counts, for the next ACK to report
	assert_eq!(
		pair.client_conn_mut(client_ch).ecn_counters(SpaceId::Data).ce,
		received + 1
	);
	assert_eq!(pair.server_conn_mut(server_ch).error(), None);
}

#[test]
fn single_ack_eliciting_packet_with_ce_bit_triggers_immediate_ack() {
	let _guard = subscribe();
	let mut pair = Pair::default_with_deterministic_pns();
	let (client_ch, _) = pair.connect_with(client_config_with_deterministic_pns());
	pair.drive();

	let stats_after_connect = pair.client_conn_mut(client_ch).stats();

	let start = pair.time;

	pair.client_conn_mut(client_ch).ping();

	pair.congestion_experienced = true;
	pair.drive_client(); // Send ping
	pair.congestion_experienced = false;

	pair.drive_server(); // Process ping, send ACK in response to congestion
	pair.drive_client(); // Process ACK

	// Sanity check: the time hasn't advanced in the meantime)
	assert_eq!(pair.time, start);

	let stats_after_ping = pair.client_conn_mut(client_ch).stats();
	assert_eq!(stats_after_ping.frame_tx.ping - stats_after_connect.frame_tx.ping, 1);
	assert_eq!(stats_after_ping.frame_rx.acks - stats_after_connect.frame_rx.acks, 1);
	assert_eq!(
		stats_after_ping.path.congestion_events - stats_after_connect.path.congestion_events,
		1
	);
}

fn setup_ack_frequency_test(max_ack_delay: Duration) -> (Pair, ConnectionHandle, ConnectionHandle) {
	let mut client_config = client_config_with_deterministic_pns();
	let ack_freq_config = transport::ack_frequency::Config {
		ack_eliciting_threshold: 10u32.into(),
		max_ack_delay: Some(max_ack_delay),
		..transport::ack_frequency::Config::default()
	};
	client_config.transport.ack_frequency = Some(ack_freq_config);
	client_config.transport.mtu_discovery = false; // To keep traffic cleaner
	client_config.transport.initial_rtt = Duration::from_millis(10); // To avoid delays from pacing

	let mut pair = Pair::default_with_deterministic_pns();
	pair.latency = Duration::from_millis(10); // Need latency to avoid an RTT = 0
	let (client_ch, server_ch) = pair.connect_with(client_config);
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.ack_frequency, 1);
	assert_eq!(pair.client_conn_mut(client_ch).stats().frame_tx.ping, 0);
	(pair, client_ch, server_ch)
}

/// Verify that max ACK delay is counted from the first ACK-eliciting packet
#[test]
fn ack_frequency_ack_delayed_from_first_of_flight() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = setup_ack_frequency_test(Duration::from_millis(30));

	// The client sends the following frames:
	//
	// * 0 ms: ping
	// * 5 ms: ping x2
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	for _ in 0..2 {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_client();
	}

	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	// Server: receive the first ping and send no ACK
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 1);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 0);

	// Server: receive the second and third pings and send no ACK
	pair.time = pair.time.saturating_add(Duration::from_millis(10));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 2);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 0);

	// Server: Send an ACK after ACK delay expires
	pair.time = pair.time.saturating_add(Duration::from_millis(20));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 1);
}

#[test]
fn ack_frequency_ack_sent_after_max_ack_delay() {
	let _guard = subscribe();
	let max_ack_delay = Duration::from_millis(30);
	let (mut pair, client_ch, server_ch) = setup_ack_frequency_test(max_ack_delay);

	// Client sends a ping
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Server: receive the ping, send no ACK
	pair.time = pair.time.saturating_add(pair.latency);
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 1);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 0);

	// Server: send an ack after max_ack_delay has elapsed
	pair.time = pair.time.saturating_add(max_ack_delay);
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 0);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 1);
}

#[test]
fn ack_frequency_ack_sent_after_packets_above_threshold() {
	let _guard = subscribe();
	let max_ack_delay = Duration::from_millis(30);
	let (mut pair, client_ch, server_ch) = setup_ack_frequency_test(max_ack_delay);

	// The client sends the following frames:
	//
	// * 0 ms: ping
	// * 5 ms: ping (11x)
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	for _ in 0..11 {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_client();
	}

	// Server: receive the first ping, send no ACK
	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 1);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 0);

	// Server: receive the remaining pings, send ACK
	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 11);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 1);
}

#[test]
fn ack_frequency_ack_sent_after_reordered_packets_below_threshold() {
	let _guard = subscribe();
	let max_ack_delay = Duration::from_millis(30);
	let (mut pair, client_ch, server_ch) = setup_ack_frequency_test(max_ack_delay);

	// The client sends the following frames:
	//
	// * 0 ms: ping
	// * 5 ms: ping (lost)
	// * 5 ms: ping
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	pair.time = pair.time.saturating_add(Duration::from_millis(5));

	// Send and lose an ack-eliciting packet
	pair.mtu = 0;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Restore the default MTU and send another ping, which will arrive earlier than the dropped one
	pair.mtu = DEFAULT_MTU;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Server: receive first ping, send no ACK
	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 1);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 0);

	// Server: receive second ping, send no ACK
	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 1);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 0);
}

#[test]
fn ack_frequency_ack_sent_after_reordered_packets_above_threshold() {
	let _guard = subscribe();
	let max_ack_delay = Duration::from_millis(30);
	let (mut pair, client_ch, server_ch) = setup_ack_frequency_test(max_ack_delay);

	// Send a ping
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Send and lose as many ack-eliciting packets as the default reordering threshold
	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	pair.mtu = 0;
	for _ in 0..3 {
		pair.client_conn_mut(client_ch).ping();
		pair.drive_client();
	}

	// Restore the default MTU and send another ping, which will arrive earlier than the dropped ones
	pair.mtu = DEFAULT_MTU;
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();

	// Server: receive first ping, send no ACK
	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 1);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 0);

	// Server: receive remaining ping, send ACK
	pair.time = pair.time.saturating_add(Duration::from_millis(5));
	let server_stats_before = pair.server_conn_mut(server_ch).stats();
	pair.drive_server();
	let server_stats_after = pair.server_conn_mut(server_ch).stats();
	assert_eq!(server_stats_after.frame_rx.ping - server_stats_before.frame_rx.ping, 1);
	assert_eq!(server_stats_after.frame_tx.acks - server_stats_before.frame_tx.acks, 1);
}

#[test]
fn ack_frequency_update_max_delay() {
	let _guard = subscribe();
	let (mut pair, client_ch, server_ch) = setup_ack_frequency_test(Duration::from_millis(200));

	// Ack frequency was sent initially
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_rx.ack_frequency, 1);

	// Client sends a PING
	info!("first ping");
	pair.client_conn_mut(client_ch).ping();
	pair.drive();

	// No change in ACK frequency
	assert_eq!(pair.server_conn_mut(server_ch).stats().frame_rx.ack_frequency, 1);

	// RTT jumps, client sends another ping
	info!("delayed ping");
	pair.latency *= 10;
	pair.client_conn_mut(client_ch).ping();
	pair.drive();

	// ACK frequency updated
	assert!(pair.server_conn_mut(server_ch).stats().frame_rx.ack_frequency >= 2);
}

/// A lost ACK_FREQUENCY frame is sent again, though the delay it asked for has not changed
#[test]
fn lost_ack_frequency_is_resent() {
	let _guard = subscribe();
	let mut config = client_config();
	config.transport.ack_frequency = Some(transport::ack_frequency::Config {
		max_ack_delay: Some(Duration::from_millis(200)),
		..transport::ack_frequency::Config::default()
	});
	let mut pair = Pair::default();
	// An RTT past the configured delay holds the request at it, so only a loss sends another
	pair.latency = Duration::from_millis(150);
	let client_ch = pair.begin_connect(config);
	let sent = |pair: &mut Pair| pair.client_conn_mut(client_ch).stats().frame_tx.ack_frequency;
	while sent(&mut pair) == 0 {
		assert!(pair.step(), "the client never asked");
	}
	// Lose the request on its way
	pair.server.inbound.clear();
	pair.drive();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	assert!(pair.server_conn_mut(server_ch).stats().frame_rx.ack_frequency > 0);
	assert!(sent(&mut pair) > 1);
}

/// A Handshake ACK leaves the timer that sends a pending 1-RTT ACK running
#[test]
fn handshake_ack_leaves_the_max_ack_delay() {
	let _guard = subscribe();
	// Packet numbers without gaps, so no PING below arrives out of order
	let mut pair = Pair::default_with_deterministic_pns();
	// A PTO well past the max ACK delay, so no probe stands in for the timer
	pair.latency = Duration::from_millis(50);
	let client_ch = pair.begin_connect(client_config_with_deterministic_pns());
	while !is_connected(pair.client_conn_mut(client_ch)) {
		assert!(pair.step(), "the handshake stalled");
	}
	// Losing everything the client sends keeps the server from confirming the handshake, so the
	// client keeps its Handshake keys. The client takes what the server already sent, and
	// acknowledges it once its max ACK delay runs out.
	let max_ack_delay = transport::Config::default().max_ack_delay;
	for wait in [pair.latency, max_ack_delay] {
		pair.server.inbound.clear();
		pair.time = pair.time.saturating_add(wait);
		pair.drive_client();
	}
	pair.server.inbound.clear();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	let ping = |pair: &mut Pair, space| {
		let now = pair.time;
		let packet = pair.server_conn_mut(server_ch).forge_packet(now, space, &[0x01]);
		pair.client.inbound.push_back((now, None, packet.as_slice().into()));
		pair.drive_client();
	};
	let acks = |pair: &mut Pair| pair.client_conn_mut(client_ch).stats().frame_tx.acks;

	// A lone 1-RTT PING waits for the max ACK delay
	let before = acks(&mut pair);
	ping(&mut pair, SpaceId::Data);
	assert_eq!(acks(&mut pair), before);
	// A Handshake PING is acknowledged at once
	ping(&mut pair, SpaceId::Handshake);
	assert_eq!(acks(&mut pair), before + 1);
	pair.time = pair.time.saturating_add(max_ack_delay);
	pair.drive_client();
	assert_eq!(acks(&mut pair), before + 2, "the 1-RTT ACK never went out");
}

fn stream_chunks(mut recv: recv::Stream<'_>) -> Vec<u8> {
	let mut buf = Vec::new();

	let mut chunks = recv.test_reader();
	while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
		buf.extend(chunk);
	}

	buf
}

/// Verify that an endpoint which receives but does not send ACK-eliciting data still receives ACKs
/// occasionally. This is not required for conformance, but makes loss detection more responsive and
/// reduces receiver memory use.
#[test]
fn pure_sender_voluntarily_acks() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let receiver_acks_initial = pair.server_conn_mut(server_ch).stats().frame_rx.acks;

	for _ in 0..100 {
		const MSG: &[u8] = b"hello";
		pair.client_datagrams(client_ch)
			.send(Bytes::from_static(MSG), Default::default())
			.unwrap();
		pair.drive();
		assert_eq!(pair.server_datagrams(server_ch).recv().unwrap(), MSG);
	}

	let receiver_acks_final = pair.server_conn_mut(server_ch).stats().frame_rx.acks;
	assert!(receiver_acks_final > receiver_acks_initial);
}

/// Initials rejected under saturation (here via `max_incoming(0)`) are dropped without
/// sending a response: the client times out rather than receiving a CONNECTION_REFUSED.
#[test]
fn silently_drop_rejected_initials() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.max_incoming = 0;
	let mut pair = Pair::new(endpoint::Config::default(), server_config);

	let client_ch = pair.begin_connect(client_config());
	pair.drive();
	pair.server.assert_no_accept();
	// `drive()` stops once the client's only remaining timer is its idle timeout; advance
	// past it so the unanswered attempt gives up.
	pair.time = pair.time.saturating_add(Duration::from_secs(60));
	pair.drive();
	assert_matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::HandshakeTimeout)
	);
}

#[test]
fn reject_manually() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Reject);

	// The server should now reject incoming connections.
	let client_ch = pair.begin_connect(client_config());
	pair.drive();
	pair.server.assert_no_accept();
	let client = pair.client.connections.get_mut(&client_ch).unwrap();
	assert!(client.is_closed());
	assert!(matches!(
		client.error(),
		Some(ConnectionError::ConnectionClosed(close))
			if close.error_code == TransportErrorCode::CONNECTION_REFUSED
	));
}

#[test]
fn validate_then_reject_manually() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.server.handle_incoming = Box::new({
		let mut i = 0;
		move |incoming| {
			if incoming.remote_address_validated() {
				assert_eq!(i, 1);
				i += 1;
				IncomingConnectionBehavior::Reject
			} else {
				assert_eq!(i, 0);
				i += 1;
				IncomingConnectionBehavior::Retry
			}
		}
	});

	// The server should now retry and reject incoming connections.
	let client_ch = pair.begin_connect(client_config());
	pair.drive();
	pair.server.assert_no_accept();
	let client = pair.client.connections.get_mut(&client_ch).unwrap();
	assert!(client.is_closed());
	assert!(matches!(
		client.error(),
		Some(ConnectionError::ConnectionClosed(close))
			if close.error_code == TransportErrorCode::CONNECTION_REFUSED
	));
	pair.drive();
	// Draining keeps the refusal as the reason.
	assert!(matches!(
		pair.client_conn_mut(client_ch).error(),
		Some(ConnectionError::ConnectionClosed(close))
			if close.error_code == TransportErrorCode::CONNECTION_REFUSED
	));
	assert_eq!(pair.client.known_connections(), 0);
	assert_eq!(pair.client.known_cids(), 0);
	assert_eq!(pair.server.known_connections(), 0);
	assert_eq!(pair.server.known_cids(), 0);
}

#[test]
fn endpoint_and_connection_impl_send_sync() {
	const fn is_send_sync<T: Send + Sync>() {}
	is_send_sync::<Endpoint>();
	is_send_sync::<Connection>();
}

#[test]
fn stream_gso() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	// Cubic, whose window-derived pacer releases the batches back to back at zero RTT
	let mut config = client_config();
	config.transport = cubic_transport();
	let (client_ch, _) = pair.connect_with(config);

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();

	let initial_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;

	// Send 20KiB of stream data, which comfortably fits inside two `tests::util::MAX_DATAGRAMS`
	// datagram batches
	info!("sending");
	for _ in 0..20 {
		pair.client_send(client_ch, s).write(&mut &[0; 1024][..]).unwrap();
	}
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive();
	let final_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;
	assert_eq!(final_ios - initial_ios, 2);
}

#[test]
fn datagram_gso() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect_without_ack_frequency(client_config());

	// Sending ack-eliciting packet from server let client send ACK, which prevents
	// sending bundled ACK for a while.
	pair.server_datagrams(server_ch)
		.send(Bytes::new(), Default::default())
		.unwrap();
	pair.drive();

	let initial_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;
	let initial_bytes = pair.client_conn_mut(client_ch).stats().udp_tx.bytes;

	// Send 10 datagrams above half the MTU, which fits inside a `tests::util::MAX_DATAGRAMS`
	// datagram batch
	info!("sending");
	const DATAGRAM_LEN: usize = 1024;
	const DATAGRAMS: usize = 10;
	for _ in 0..DATAGRAMS {
		pair.client_datagrams(client_ch)
			.send(Bytes::from_static(&[0; DATAGRAM_LEN]), Default::default())
			.unwrap();
	}
	pair.drive();
	let final_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;
	let final_bytes = pair.client_conn_mut(client_ch).stats().udp_tx.bytes;
	assert_eq!(final_ios - initial_ios, 1);
	// Expected overhead: flags + CID + PN + tag + frame type + frame length = 1 + 8 + 1 + 16 + 1 + 2 = 29
	assert_eq!(final_bytes - initial_bytes, ((29 + DATAGRAM_LEN) * DATAGRAMS) as u64);
}

#[test]
fn gso_truncation() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	let initial_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;

	// Send three application datagrams such that each is large to be combined with another in a
	// single MTU, and the second datagram would require an unreasonably large amount of padding to
	// produce a QUIC packet of the same length as the first.
	info!("sending");
	const SIZES: [usize; 3] = [1024, 768, 768];
	for len in SIZES {
		pair.client_datagrams(client_ch)
			.send(Bytes::from(vec![0; len]), Default::default())
			.unwrap();
	}
	pair.drive();
	let final_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;
	assert_eq!(final_ios - initial_ios, 2);
	for len in SIZES {
		assert_eq!(
			pair.server_datagrams(server_ch).recv().expect("datagram lost").len(),
			len
		);
	}
}

#[test]
fn pad_initial_to_min_mtu() {
	let _guard = subscribe();
	for min_mtu in [INITIAL_MTU, 1280, 1333] {
		let transport = transport::Config {
			initial_mtu: 1452,
			min_mtu,
			mtu_discovery: false,
			..transport::Config::default()
		};
		let mut config = client_config();
		config.transport = transport;
		let mut pair = Pair::default();
		let client_ch = pair.begin_connect(config);
		let expected_size = usize::from(min_mtu);

		// Check the first Initial and two PTO retransmissions after dropping it.
		for attempt in 0..3 {
			pair.client.drive(pair.time, pair.server.addr);
			assert!(!pair.client.outbound.is_empty());
			for (transmit, data) in &pair.client.outbound {
				assert_eq!(transmit.size, expected_size);
				assert_eq!(data.len(), expected_size);
			}
			if attempt < 2 {
				pair.client.outbound.clear();
				pair.time = pair.client.next_wakeup().unwrap();
			}
		}

		pair.drive();
		let server_ch = pair.server.assert_accept();
		pair.finish_connect(client_ch, server_ch);
	}
}

#[test]
fn min_mtu_does_not_pad_application_data() {
	let _guard = subscribe();
	const MTU: u16 = 1333;
	let transport = transport::Config {
		min_mtu: MTU,
		mtu_discovery: false,
		..transport::Config::default()
	};
	let mut config = client_config();
	config.transport = transport;
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect_with(config);

	let message = Bytes::from_static(b"hello");
	pair.client_datagrams(client_ch)
		.send(message.clone(), Default::default())
		.unwrap();
	pair.client.drive(pair.time, pair.server.addr);
	assert_eq!(pair.client.outbound.len(), 1);
	assert!(pair.client.outbound[0].0.size < usize::from(MTU));
	assert!(pair.client.outbound[0].1.len() < usize::from(MTU));
	pair.drive();
	assert_eq!(pair.server_datagrams(server_ch).recv().unwrap(), message);
}

#[test]
fn min_mtu_limits_application_loss_probes() {
	let _guard = subscribe();
	const MIN_MTU: u16 = 1280;
	const MTU: u16 = 1452;
	let transport = transport::Config {
		initial_mtu: MTU,
		min_mtu: MIN_MTU,
		mtu_discovery: false,
		pad_to_mtu: true,
		..transport::Config::default()
	};
	let mut config = client_config();
	config.transport = transport;
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect_with(config);

	pair.client_conn_mut(client_ch).ping();
	pair.client.drive(pair.time, pair.server.addr);
	assert_eq!(pair.client.outbound.len(), 1);
	assert_eq!(pair.client.outbound[0].0.size, usize::from(MTU));
	pair.client.outbound.clear();

	// Fill the loss probe with stream data to check the configured minimum MTU is the limit.
	pair.time = pair.client.next_wakeup().unwrap();
	let now = pair.time;
	let client = pair.client_conn_mut(client_ch);
	client.handle_timeout(now);
	let stream = client.streams().open(Dir::Uni, Default::default()).unwrap();
	client.send_stream(stream).write(&mut &[42; 3000][..]).unwrap();
	let mut buf = Vec::new();
	let (transmit, _) = client.transmit(now, 1, &mut buf).unwrap();
	assert_eq!(transmit.size, usize::from(MIN_MTU));
	assert_eq!(buf.len(), usize::from(MIN_MTU));
	pair.drive();
}

#[test]
fn pad_server_initial_to_min_mtu() {
	let _guard = subscribe();
	const MIN_MTU: u16 = 1333;
	let transport = transport::Config {
		initial_mtu: 1452,
		min_mtu: MIN_MTU,
		mtu_discovery: false,
		..transport::Config::default()
	};
	let mut config = server_config();
	config.transport = transport;
	let mut pair = Pair::new(Default::default(), config);
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.server.drive(pair.time, pair.client.addr);
	let (transmit, data) = pair.server.outbound.front().unwrap();
	assert_eq!(transmit.size, usize::from(MIN_MTU));
	assert_eq!(data.len(), usize::from(MIN_MTU));

	pair.drive();
	let server_ch = pair.server.assert_accept();
	pair.finish_connect(client_ch, server_ch);
}

#[test]
fn min_mtu_respects_peer_max_udp_payload_size() {
	let _guard = subscribe();
	const PEER_MAX: u16 = 1280;
	let transport = transport::Config {
		min_mtu: 1452,
		mtu_discovery: false,
		..transport::Config::default()
	};
	let mut config = server_config();
	config.transport = transport;
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(config),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let endpoint_config = endpoint::Config {
		max_udp_payload_size: PEER_MAX,
		..endpoint::Config::default()
	};
	let client = Endpoint::new(endpoint_config, true).unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.server.drive(pair.time, pair.client.addr);
	let (transmit, data) = pair.server.outbound.front().unwrap();
	assert_eq!(transmit.size, usize::from(PEER_MAX));
	assert_eq!(data.len(), usize::from(PEER_MAX));

	pair.drive();
	let server_ch = pair.server.assert_accept();
	pair.finish_connect(client_ch, server_ch);
}

/// A path MTU above the default controller's 1200-based initial window still lets the first
/// Initial leave: a window smaller than one datagram would block it, and no ACK would ever come.
#[test]
fn handshake_with_initial_mtu_above_initial_window() {
	let _guard = subscribe();
	const MTU: u16 = 16000;
	let transport = || transport::Config {
		initial_mtu: MTU,
		mtu_discovery: false,
		..transport::Config::default()
	};
	let endpoint = endpoint::Config {
		max_udp_payload_size: MTU,
		..endpoint::Config::default()
	};
	let mut server_config = server_config();
	server_config.transport = transport();
	let mut client_config = client_config();
	client_config.transport = transport();
	let mut pair = Pair::new(endpoint, server_config);
	pair.mtu = MTU.into();
	let (client_ch, server_ch) = pair.connect_with(client_config);
	assert_eq!(pair.client_conn_mut(client_ch).path_mtu(), MTU);
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), MTU);
}

/// The MTU a congestion controller learned, as the transport reported it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MtuEvent {
	/// A controller was built for a path at this MTU
	Build(u16),
	/// A controller was told the path MTU changed
	Update(u16),
}

type MtuLog = Arc<Mutex<Vec<MtuEvent>>>;

/// Records the MTU its controller starts at and every update after.
#[derive(Clone)]
struct MtuRecorder(MtuLog);

impl Controller for MtuRecorder {
	fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, new_mtu: u16) {
		self.0.lock().unwrap().push(MtuEvent::Update(new_mtu));
	}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn metrics(&self) -> Metrics {
		Metrics::default()
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

/// Shares one log among every controller it builds, one per path.
#[derive(Default)]
struct MtuRecorderFactory(MtuLog);

impl Factory for MtuRecorderFactory {
	fn build(self: Arc<Self>, init: congestion::Init) -> Box<dyn Controller> {
		self.0.lock().unwrap().push(MtuEvent::Build(init.mtu));
		Box::new(MtuRecorder(self.0.clone()))
	}
}

/// A peer `max_udp_payload_size` below the initial MTU reaches the congestion controller, which
/// sizes its minimum window and pacing burst by the path MTU.
#[test]
fn peer_max_udp_payload_size_reaches_controller() {
	let _guard = subscribe();
	const INITIAL_MTU: u16 = 1452;
	const PEER_MAX: u16 = 1280;

	let factory = Arc::new(MtuRecorderFactory::default());
	let mut config = server_config();
	config.transport = transport::Config {
		min_mtu: INITIAL_MTU,
		mtu_discovery: false,
		congestion: factory.clone(),
		..transport::Config::default()
	};
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(config),
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let client = Endpoint::new(
		endpoint::Config {
			max_udp_payload_size: PEER_MAX,
			..endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	let (_, server_ch) = pair.connect_with(client_config());
	assert_eq!(pair.server_conn_mut(server_ch).path_mtu(), PEER_MAX);
	assert_eq!(
		*factory.0.lock().unwrap(),
		[MtuEvent::Build(INITIAL_MTU), MtuEvent::Update(PEER_MAX)]
	);
}

/// Verify that UDP datagrams are padded to MTU if specified in the transport config.
#[test]
fn pad_to_mtu() {
	let _guard = subscribe();
	const MTU: u16 = 1333;
	let client_config = {
		let mut c_config = client_config();
		let t_config = transport::Config {
			initial_mtu: MTU,
			mtu_discovery: false,
			pad_to_mtu: true,
			..transport::Config::default()
		};
		c_config.transport = t_config;
		c_config
	};
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect_with(client_config);

	let initial_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;
	pair.server.capture_inbound_packets = true;

	info!("sending");
	// Send two datagrams significantly smaller than MTU, but large enough to require two UDP datagrams.
	const LEN_1: usize = 800;
	const LEN_2: usize = 600;
	pair.client_datagrams(client_ch)
		.send(Bytes::from(vec![0; LEN_1]), Default::default())
		.unwrap();
	pair.client_datagrams(client_ch)
		.send(Bytes::from(vec![0; LEN_2]), Default::default())
		.unwrap();
	pair.client.drive(pair.time, pair.server.addr);

	// Check padding
	assert_eq!(pair.client.outbound.len(), 2);
	assert_eq!(pair.client.outbound[0].0.size, usize::from(MTU));
	assert_eq!(pair.client.outbound[0].1.len(), usize::from(MTU));
	assert_eq!(pair.client.outbound[1].0.size, usize::from(MTU));
	assert_eq!(pair.client.outbound[1].1.len(), usize::from(MTU));
	pair.drive_client();
	assert_eq!(pair.server.inbound.len(), 2);
	assert_eq!(pair.server.inbound[0].2.len(), usize::from(MTU));
	assert_eq!(pair.server.inbound[1].2.len(), usize::from(MTU));
	pair.drive();

	// Check that both datagrams ended up in the same GSO batch
	let final_ios = pair.client_conn_mut(client_ch).stats().udp_tx.ios;
	assert_eq!(final_ios - initial_ios, 1);

	assert_eq!(
		pair.server_datagrams(server_ch).recv().expect("datagram lost").len(),
		LEN_1
	);
	assert_eq!(
		pair.server_datagrams(server_ch).recv().expect("datagram lost").len(),
		LEN_2
	);
}

/// Verify that a large application datagram is sent successfully when an ACK frame too large to fit
/// alongside it is also queued, in exactly 2 UDP datagrams.
#[test]
fn large_datagram_with_acks() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();

	// Force the client to generate a large ACK frame by dropping several packets
	for _ in 0..10 {
		pair.server_conn_mut(server_ch).ping();
		pair.drive_server();
		pair.client.inbound.pop_back();
		pair.server_conn_mut(server_ch).ping();
		pair.drive_server();
	}

	let max_size = pair.client_datagrams(client_ch).max_size().unwrap();
	let msg = Bytes::from(vec![0; max_size]);
	pair.client_datagrams(client_ch)
		.send(msg.clone(), Default::default())
		.unwrap();
	let initial_datagrams = pair.client_conn_mut(client_ch).stats().udp_tx.datagrams;
	pair.drive();
	let final_datagrams = pair.client_conn_mut(client_ch).stats().udp_tx.datagrams;
	assert_eq!(pair.server_datagrams(server_ch).recv().unwrap(), msg);
	assert_eq!(final_datagrams - initial_datagrams, 2);
}

#[test]
fn ack_bundled_with_datagrams() {
	let _guard = subscribe();
	let mut pair = Pair::default_with_deterministic_pns();
	let (client_ch, server_ch) = pair.connect_with(client_config_with_deterministic_pns());

	// Send packet from client and then send from server. the packet from server should include ACKs
	pair.client_datagrams(client_ch)
		.send(Bytes::from(vec![0; 1]), Default::default())
		.unwrap();
	pair.drive_client();
	pair.drive_server();

	let server_tx_acks_before_datagram = pair.server_conn_mut(server_ch).stats().frame_tx.acks;
	let server_tx_packets_before_datagram = pair.server_conn_mut(server_ch).stats().udp_tx.datagrams;

	pair.server_datagrams(server_ch)
		.send(Bytes::from(vec![0; 1]), Default::default())
		.unwrap();
	pair.drive_server();

	let server_tx_acks_after_datagram = pair.server_conn_mut(server_ch).stats().frame_tx.acks;

	assert_eq!(
		server_tx_acks_before_datagram + 1,
		server_tx_acks_after_datagram,
		"server should have sent ACK frame along with DATAGRAM frame"
	);
	assert_eq!(
		server_tx_packets_before_datagram + 1,
		pair.server_conn_mut(server_ch).stats().udp_tx.datagrams,
		"server should not have sent two or more QUIC packets"
	);

	pair.drive();

	// No more acks should be sent from server since ACK to the first packet has been sent with the datagram
	assert_eq!(
		server_tx_acks_after_datagram,
		pair.server_conn_mut(server_ch).stats().frame_tx.acks,
		"server should not sent ACK frames"
	);
}

#[test]
fn path_changes_unblock_oversized_datagrams() {
	let _guard = subscribe();
	for migrate in [false, true] {
		let mut pair = Pair::default();
		let (client_ch, server_ch) = pair.connect();
		pair.drive();
		let old_max = pair.server_datagrams(server_ch).max_size().unwrap();
		assert!(old_max > 1200);
		let empty_space = pair.server_datagrams(server_ch).send_buffer_space();
		let data = Bytes::from(vec![42; old_max]);
		while pair.server_datagrams(server_ch).send_buffer_space() >= old_max {
			pair.server_datagrams(server_ch)
				.send(data.clone(), Default::default())
				.unwrap();
		}

		pair.mtu = 1200;
		if migrate {
			// Another address, since a port change alone keeps the path's MTU
			pair.client.addr = SocketAddr::new(Ipv4Addr::LOCALHOST.into(), pair.next_port());
			pair.client_conn_mut(client_ch).ping();
			pair.drive_client();
			// Process migration without transmitting, so sends cannot free the buffer first.
			let mut buf = Vec::new();
			while let Some((received, ecn, packet)) = pair.server.inbound.pop_front() {
				let Some(DatagramEvent::ConnectionEvent(ch, event)) = pair.server.handle(
					received,
					Received {
						remote: pair.client.addr,
						local_ip: None,
						ecn,
						data: packet,
						arrival: None,
					},
					&mut buf,
				) else {
					panic!("expected a connection event");
				};
				assert_eq!(ch, server_ch);
				pair.server_conn_mut(ch).handle_event(event);
			}
			assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
		} else {
			let now = pair.time;
			pair.server_conn_mut(server_ch).path_changed(now);
		}

		assert!(pair.server_datagrams(server_ch).max_size().unwrap() < old_max);
		assert_eq!(pair.server_datagrams(server_ch).send_buffer_space(), empty_space);

		let small = Bytes::from_static(b"small");
		pair.server_datagrams(server_ch)
			.send(small.clone(), Default::default())
			.unwrap();
		pair.drive();
		assert_eq!(pair.client_datagrams(client_ch).recv(), Some(small));
		assert_eq!(pair.client_datagrams(client_ch).recv(), None);
	}
}

/// Verify that datagrams that no longer fit the path MTU are dropped from the send buffer.
#[test]
fn oversized_datagrams_are_dropped() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	// Start the connection with a large MTU.
	const INITIAL_MTU: usize = 1300;
	pair.mtu = INITIAL_MTU;

	let mut client_config = client_config();
	let mut transport_config = transport::Config::default();
	let send_buffer_size = transport_config.datagram.send_buffer;
	transport_config.initial_mtu = INITIAL_MTU as u16;
	client_config.transport = transport_config;

	let (client_ch, _) = pair.connect_with(client_config);

	// Send datagrams until the send buffer is full.
	let max_size = pair.client_datagrams(client_ch).max_size().unwrap();
	let data = vec![0; max_size];
	while pair.client_datagrams(client_ch).send_buffer_space() >= max_size {
		pair.client_datagrams(client_ch)
			.send(Bytes::from(data.clone()), Default::default())
			.unwrap();
	}
	// Set the MTU to a smaller value so the queued datagrams cannot be sent.
	pair.mtu = 1200;

	// Drive the pair until black hole detection kicks in and the path MTU is adjusted.
	while pair.step() {
		// Keep the buffer full until the MTU is adjusted and the datagram no longer fits.
		let mut sent = Ok(());
		while sent.is_ok() && pair.client_datagrams(client_ch).send_buffer_space() >= max_size {
			sent = pair
				.client_datagrams(client_ch)
				.send(Bytes::from(data.clone()), Default::default());
		}
		match sent {
			Ok(()) => {}
			Err(datagram::Error::TooLarge) => break,
			Err(err) => panic!("unexpected error: {err}"),
		}
	}

	assert_eq!(
		pair.client_conn_mut(client_ch).stats().path.black_holes_detected,
		1,
		"expected a black hole to have been detected",
	);

	assert_eq!(
		pair.client_datagrams(client_ch).send_buffer_space(),
		send_buffer_size - Datagram::SIZE_BOUND,
		"expected the send buffer to be empty after too large datagrams were dropped",
	);
}

/// Ensure that a connection can be made when a preferred address is advertised by the server,
/// regardless of whether the address is actually used.
#[test]
fn preferred_address() {
	let _guard = subscribe();
	let mut server_config = server_config();
	server_config.preferred_address_v6 = Some("[::1]:65535".parse().unwrap());

	let mut pair = Pair::new(endpoint::Config::default(), server_config);
	pair.connect();
}

#[test]
fn preferred_address_probe_and_rollback() {
	let _guard = subscribe();
	for rebind in [false, true] {
		let mut config = server_config();
		config.preferred_address_v4 = Some("127.0.0.2:4434".parse().unwrap());
		let mut pair = Pair::new(Default::default(), config);
		let original = Some(Ipv4Addr::LOCALHOST.into());
		let preferred = Some(Ipv4Addr::new(127, 0, 0, 2).into());
		pair.server.local_ip = original;
		let (client, server) = pair.connect();
		let old = pair.client.addr;
		let mut remote = old;
		if rebind {
			remote.set_port(pair.next_port());
		}
		pair.server.local_ip = preferred;
		let now = pair.time;
		let probe = pair
			.client_conn_mut(client)
			.forge_packet(now, SpaceId::Data, &[0x1a, 1, 2, 3, 4, 5, 6, 7, 8]);
		pair.server.inbound.push_back((now, None, probe.as_slice().into()));
		pair.server.drive(now, remote);
		assert_eq!(pair.server_conn_mut(server).stats().frame_tx.path_response, 1);
		assert!(!pair.server_conn_mut(server).has_prev_path());
		assert_eq!(pair.server_conn_mut(server).remote_address(), old);
		assert!(
			pair.server
				.outbound
				.drain(..)
				.any(|(tx, _)| (tx.remote, tx.local_ip) == (remote, preferred))
		);

		// Only a non-probing packet moves the path. Challenge both pairs from their own IPs.
		let ping = pair.client_conn_mut(client).forge_packet(now, SpaceId::Data, &[1]);
		pair.server.inbound.push_back((now, None, ping.as_slice().into()));
		pair.server.drive(now, remote);
		assert!(pair.server_conn_mut(server).has_prev_path());
		let (challenge, _) = pair.server.outbound.pop_front().unwrap();
		assert_eq!((challenge.remote, challenge.local_ip), (old, original));
		assert!(
			pair.server
				.outbound
				.drain(..)
				.any(|(tx, _)| (tx.remote, tx.local_ip) == (remote, preferred))
		);

		// Rebind again before validation. Only the original pair is a valid fallback.
		remote.set_port(pair.next_port());
		let ping = pair.client_conn_mut(client).forge_packet(now, SpaceId::Data, &[1]);
		pair.server.inbound.push_back((now, None, ping.as_slice().into()));
		pair.server.drive(now, remote);
		assert_eq!(pair.server_conn_mut(server).remote_address(), remote);
		while pair.server_conn_mut(server).has_prev_path() {
			pair.server.outbound.clear();
			pair.time = pair.server_conn_mut(server).poll_timeout().unwrap();
			pair.server.drive(pair.time, remote);
		}
		assert_eq!(pair.server_conn_mut(server).remote_address(), old);
		pair.server_conn_mut(server).ping();
		pair.server.drive(pair.time, old);
		assert!(!pair.server.outbound.is_empty());
		assert!(
			pair.server
				.outbound
				.iter()
				.all(|(tx, _)| (tx.remote, tx.local_ip) == (old, original))
		);
	}
}

#[test]
fn preferred_address_ignores_disabled_migration_and_mapped_aliases() {
	let _guard = subscribe();
	for migration in [false, true] {
		let mut config = server_config();
		config.migration = migration;
		let mut pair = Pair::new(Default::default(), config);
		pair.server.local_ip = Some(Ipv4Addr::LOCALHOST.into());
		let (client, server) = pair.connect();
		pair.server.local_ip = Some(if migration {
			Ipv4Addr::LOCALHOST.to_ipv6_mapped().into()
		} else {
			Ipv4Addr::new(127, 0, 0, 2).into()
		});
		pair.client_conn_mut(client).ping();
		pair.drive_client();
		pair.server.drive(pair.time, pair.client.addr);
		assert!(!pair.server_conn_mut(server).has_prev_path());
	}
}

#[test]
fn handshake_sequence() {
	let _guard = subscribe();

	// Cubic, whose window-derived pacer sends HANDSHAKE_DONE in the same step at zero RTT
	let mut server_config = server_config();
	server_config.transport = cubic_transport();
	let mut pair = Pair::new(Default::default(), server_config);
	let ch = pair.begin_connect(client_config());

	// Each step checks how far either side got, so the order shows across steps, though not
	// within one.
	pair.step();
	assert_eq!(handshake_progress(pair.client_conn_mut(ch)), (false, false, false));
	let sh = pair.server.assert_accept();
	assert_eq!(handshake_progress(pair.server_conn_mut(sh)), (true, false, false));

	pair.step();
	assert_eq!(handshake_progress(pair.client_conn_mut(ch)), (true, true, false));
	assert_eq!(handshake_progress(pair.server_conn_mut(sh)), (true, true, true));

	pair.drive_client();
	assert_eq!(handshake_progress(pair.client_conn_mut(ch)), (true, true, true));
}

/// A connection frees the handshake's spaces once the handshake is confirmed, on whichever route
/// it runs, and a handshake packet arriving after that finds no keys and is dropped
#[test]
fn confirmed_handshake_frees_its_spaces() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.sent = Some(Vec::new());
	let ch = pair.begin_connect(client_config());
	assert!(pair.client_conn_mut(ch).holds_handshake_spaces());

	// Keep the client's Initial and Handshake flights to deliver again once the server freed its
	// spaces
	let flights = |pair: &mut Pair| pair.sent.as_ref().unwrap().len();
	pair.drive_client();
	let client_initial = flights(&mut pair);
	pair.drive_server();
	let server_flight = flights(&mut pair);
	pair.drive_client();
	let client_handshake = flights(&mut pair);
	let sent = pair.sent.take().unwrap();
	let to_server = [&sent[..client_initial], &sent[server_flight..client_handshake]].concat();
	assert!(client_initial > 0 && client_handshake > server_flight);

	pair.drive();
	let sh = pair.server.assert_accept();
	pair.drive();
	assert!(!pair.client_conn_mut(ch).holds_handshake_spaces());
	assert!(!pair.server_conn_mut(sh).holds_handshake_spaces());

	let now = pair.time;
	pair.server
		.inbound
		.extend(to_server.iter().map(|d| (now, None, d[..].into())));
	let pings = pair.server_conn_mut(sh).stats().frame_rx.ping;
	pair.client_conn_mut(ch).ping();
	pair.drive();
	assert!(!pair.client_conn_mut(ch).is_closed());
	assert!(!pair.server_conn_mut(sh).is_closed());
	assert_eq!(pair.server_conn_mut(sh).stats().frame_rx.ping, pings + 1);
}

#[test]
fn handshake_confirmation_no_resumption_shortcut() {
	let _guard = subscribe();

	// Initial connection
	// Cubic, whose window-derived pacer sends HANDSHAKE_DONE in the same step at zero RTT
	let mut server_config = server_config();
	server_config.transport = cubic_transport();
	let mut pair = Pair::new(Default::default(), server_config);
	let config = client_config();
	let (ch, _) = pair.connect_with(config.clone());
	pair.client
		.connections
		.get_mut(&ch)
		.unwrap()
		.close(pair.time, VarInt(0), String::new());
	pair.drive();

	// Resumed connection
	info!("resuming session");
	let ch = pair.begin_connect(config);

	// Each step checks how far either side got, so the order shows across steps, though not
	// within one.
	pair.step();
	assert_eq!(handshake_progress(pair.client_conn_mut(ch)), (false, false, false));
	let sh = pair.server.assert_accept();
	assert_eq!(handshake_progress(pair.server_conn_mut(sh)), (true, false, false));

	pair.step();
	assert_eq!(handshake_progress(pair.client_conn_mut(ch)), (true, true, false));
	assert_eq!(handshake_progress(pair.server_conn_mut(sh)), (true, true, true));

	pair.drive_client();
	assert_eq!(handshake_progress(pair.client_conn_mut(ch)), (true, true, true));
}

/// A CONNECTION_CLOSE frame of type 0x1d must be rejected in an Initial packet
///
/// RFC 9000 §12.4 Table 3 lists CONNECTION_CLOSE with the packet-type marker `ih01`, defined as
/// "Only a CONNECTION_CLOSE frame of type 0x1c can appear in Initial or Handshake packets", and
/// §12.4 requires that "An endpoint MUST treat receipt of a frame in a packet type that is not
/// permitted as a connection error of type PROTOCOL_VIOLATION". §12.5 repeats the rule:
/// "CONNECTION_CLOSE frames signaling application errors (type 0x1d) MUST only appear in the
/// application data packet number space."
#[test]
fn application_close_in_initial_is_rejected() {
	let _guard = subscribe();
	let server_addr = SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4433);
	let mut client = Endpoint::new(endpoint::Config::default(), true).unwrap();
	let now = Instant::now();
	let (_, mut conn) = client
		.connect(
			now,
			Dial {
				config: &client_config(),
				remote: server_addr,
				server_name: "localhost",
			},
		)
		.unwrap();

	// Grab the client's Initial packet so we can learn the connection IDs and version it chose.
	let mut buf = Vec::new();
	let (transmit, _) = conn
		.transmit(now, 1, &mut buf)
		.expect("client should send an Initial packet");
	let initial = &buf[..transmit.size];
	// Long header: flags(1) version(4) dcid_len(1) dcid scid_len(1) scid ...
	let version = u32::from_be_bytes(initial[1..5].try_into().unwrap());
	let dcid_len = initial[5] as usize;
	let orig_dst_cid = ConnectionId::new(&initial[6..6 + dcid_len]);
	let scid_len = initial[6 + dcid_len] as usize;
	let client_cid = ConnectionId::new(&initial[7 + dcid_len..7 + dcid_len + scid_len]);

	// Forge a server Initial packet whose payload is a single APPLICATION_CLOSE (0x1d) frame.
	let header = InitialHeader {
		dst_cid: client_cid,
		src_cid: ConnectionId::new(&[]),
		token: Bytes::new(),
		number: PacketNumber::U8(0),
		version,
	};
	// APPLICATION_CLOSE: type 0x1d, Error Code (varint) = 42, Reason Phrase Length (varint) = 0
	let packet = seal_initial(Side::Server, orig_dst_cid, header, 0, &[0x1d, 0x2a, 0x00]);

	let event = client.handle(
		now,
		Received {
			remote: server_addr,
			local_ip: None,
			ecn: None,
			data: packet,
			arrival: None,
		},
		&mut buf,
	);
	let Some(DatagramEvent::ConnectionEvent(_, event)) = event else {
		panic!("forged Initial packet was not routed to the connection");
	};
	conn.handle_event(event);

	assert_matches!(
		conn.error(),
		Some(ConnectionError::TransportError(TransportError {
			code: TransportErrorCode::PROTOCOL_VIOLATION,
			..
		}))
	);
}

#[test]
fn qlog_packet_lost_trigger() {
	use qlog::events::{EventData, quic::PacketLostTrigger};
	use qlog::reader::{Event as QlogEvent, QlogSeqReader};

	let _guard = subscribe();
	let qlog = SharedBuffer::default();
	let qlog_config = transport::qlog::Config {
		writer: Some(Box::new(qlog.clone())),
		..transport::qlog::Config::default()
	};
	let transport = transport::Config {
		deterministic_packet_numbers: true,
		qlog: qlog_config.into_stream(),
		..transport::Config::default()
	};
	let mut config = client_config();
	config.transport = transport;
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect_with(config);
	pair.drive();

	// Drop a packet, then deliver fewer later packets than the packet threshold, so that only the
	// time threshold can declare it lost
	pair.client_conn_mut(client_ch).ping();
	pair.client.drive(pair.time, pair.server.addr);
	assert_eq!(pair.client.outbound.len(), 1);
	pair.client.outbound.clear();
	pair.client_conn_mut(client_ch).ping();
	pair.drive();

	// Drop a packet, then deliver as many later packets as the packet threshold without advancing
	// time, so that only the packet threshold can declare it lost
	pair.client_conn_mut(client_ch).ping();
	pair.client.drive(pair.time, pair.server.addr);
	assert_eq!(pair.client.outbound.len(), 1);
	pair.client.outbound.clear();
	for _ in 0..3 {
		pair.client_conn_mut(client_ch).ping();
		pair.client.drive(pair.time, pair.server.addr);
	}
	assert_eq!(pair.client.outbound.len(), 3);
	pair.drive();

	assert_eq!(pair.client_conn_mut(client_ch).stats().path.lost_packets, 2);
	let triggers = QlogSeqReader::new(Box::new(&qlog.0.lock().unwrap()[..]))
		.unwrap()
		.filter_map(|event| match event {
			QlogEvent::Qlog(event) => match event.data {
				EventData::QuicPacketLost(lost) => lost.trigger,
				_ => None,
			},
			QlogEvent::Json(_) => None,
		})
		.collect::<Vec<_>>();
	assert_eq!(
		triggers,
		[PacketLostTrigger::TimeThreshold, PacketLostTrigger::ReorderingThreshold]
	);
}

#[test]
fn qlog_pacing_rate_is_bits_per_second() {
	use qlog::events::EventData;
	use qlog::reader::{Event as QlogEvent, QlogSeqReader};

	const BYTES_PER_SECOND: u64 = 125_000;
	let qlog = SharedBuffer::default();
	let qlog_config = transport::qlog::Config {
		writer: Some(Box::new(qlog.clone())),
		..transport::qlog::Config::default()
	};
	let mut config = client_config();
	config.transport.congestion = Arc::new(PacketRecorderFactory {
		pacing_rate: Some(BYTES_PER_SECOND),
		..Default::default()
	});
	config.transport.qlog = qlog_config.into_stream();
	let mut pair = Pair::default();
	pair.connect_with(config);

	let rates = QlogSeqReader::new(Box::new(&qlog.0.lock().unwrap()[..]))
		.unwrap()
		.filter_map(|event| match event {
			QlogEvent::Qlog(event) => match event.data {
				EventData::QuicMetricsUpdated(metrics) => metrics.pacing_rate,
				_ => None,
			},
			QlogEvent::Json(_) => None,
		})
		.collect::<Vec<_>>();
	assert!(!rates.is_empty(), "no qlog pacing rate emitted");
	assert!(rates.iter().all(|rate| *rate == BYTES_PER_SECOND * 8));
}

/// Releases packets at `rate` bytes per second, one at a time, for test controllers.
#[derive(Debug, Clone, Default)]
struct TestPacer {
	/// When the next packet may leave.
	next: Option<Instant>,
}

impl TestPacer {
	fn on_sent(&mut self, now: Instant, bytes: u16, rate: u64) {
		let start = self.next.map_or(now, |next| next.max(now));
		self.next = Some(start.saturating_add(Duration::from_secs_f64(f64::from(bytes) / rate as f64)));
	}

	fn pace(&self, now: Instant) -> Option<Instant> {
		self.next.filter(|&next| next > now)
	}
}

/// A controller whose window is effectively unbounded but which always paces at a low rate, so
/// the only thing that can ever block a send is the pacer. Counts how many times the connection
/// reports the spec's `C.is_cwnd_limited` signal.
#[derive(Debug)]
struct PacingOnlyController {
	cwnd_limited_reports: Arc<AtomicU64>,
	pacer: TestPacer,
}

impl PacingOnlyController {
	/// 1 Mbit/s in bytes/sec: low enough that a bulk transfer is pacing-blocked almost
	/// continuously.
	const RATE: u64 = 125_000;
}

impl Controller for PacingOnlyController {
	fn on_sent(&mut self, sent: congestion::Sent, _packet: &mut congestion::Packet) {
		self.pacer.on_sent(sent.now, sent.bytes, Self::RATE);
	}

	fn on_cwnd_limited(&mut self) {
		self.cwnd_limited_reports.fetch_add(1, Ordering::Relaxed);
	}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, now: Instant, _bytes: u64) -> Option<Instant> {
		self.pacer.pace(now)
	}

	fn metrics(&self) -> Metrics {
		let mut metrics = Metrics::new(self.window());
		metrics.pacing_rate = Some(Self::RATE);
		metrics
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(Self {
			cwnd_limited_reports: self.cwnd_limited_reports.clone(),
			pacer: self.pacer.clone(),
		})
	}
}

struct PacingOnlyConfig {
	cwnd_limited_reports: Arc<AtomicU64>,
}

impl Factory for PacingOnlyConfig {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		Box::new(PacingOnlyController {
			cwnd_limited_reports: self.cwnd_limited_reports.clone(),
			pacer: TestPacer::default(),
		})
	}
}

/// `C.is_cwnd_limited` means the sender filled the congestion window. A flow held back by
/// pacing is not cwnd-limited and a paced controller such as BBR3 is pacing-limited by
/// design, so conflating the two pins the signal true and breaks the decisions built on it.
#[test]
fn cwnd_limited_is_not_reported_when_only_pacing_blocks() {
	let _guard = subscribe();
	let reports = Arc::new(AtomicU64::new(0));

	let mut client_cfg = client_config();
	client_cfg.transport.congestion = Arc::new(PacingOnlyConfig {
		cwnd_limited_reports: reports.clone(),
	});

	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect_with(client_cfg);

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.drive();

	assert_eq!(
		reports.load(Ordering::Relaxed),
		0,
		"connection reported cwnd-limited while only pacing was holding sends back"
	);
}

/// A controller that never limits the window or the rate, but reports a small burst, so the
/// burst is the only thing that can bound an aggregate handed to the NIC.
#[derive(Debug, Clone)]
struct FixedQuantumController {
	send_quantum: u64,
}

impl Controller for FixedQuantumController {
	fn on_sent(&mut self, _sent: congestion::Sent, _packet: &mut congestion::Packet) {}

	fn on_ack(&mut self, _ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {}

	fn on_loss(&mut self, _loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {}

	fn on_ce(&mut self, _ce: congestion::Ce) {}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		u64::MAX / 2
	}

	fn pace(&mut self, _now: Instant, _bytes: u64) -> Option<Instant> {
		None
	}

	fn burst(&self) -> Option<u64> {
		Some(self.send_quantum)
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

impl Factory for FixedQuantumController {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		Box::new((*self).clone())
	}
}

/// `C.send_quantum` bounds the size of one aggregate scheduled and transmitted together, which
/// for a GSO batch means the number of datagrams written in a single call.
#[test]
fn send_quantum_bounds_the_gso_batch() {
	/// Datagrams the reported quantum should permit per batch.
	const QUANTUM_DATAGRAMS: usize = 3;
	/// Datagrams the caller is willing to accept, well above the quantum.
	const MAX_DATAGRAMS: usize = 10;

	let _guard = subscribe();

	let mut client_cfg = client_config();
	client_cfg.transport.congestion = Arc::new(FixedQuantumController {
		send_quantum: QUANTUM_DATAGRAMS as u64 * DEFAULT_MTU as u64,
	});

	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect_with(client_cfg);

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();

	let now = pair.time;
	let mut buf = Vec::new();
	let (transmit, _) = pair
		.client_conn_mut(client_ch)
		.transmit(now, MAX_DATAGRAMS, &mut buf)
		.expect("a stream write must produce a transmit");

	let datagrams = match transmit.segment_size {
		Some(segment_size) => buf.len().div_ceil(segment_size),
		None => 1,
	};
	assert!(
		datagrams <= QUANTUM_DATAGRAMS,
		"batched {datagrams} datagrams, over the {QUANTUM_DATAGRAMS} the send quantum allows"
	);
}

/// A jumbo-frame MTU must not let a GSO train outgrow what one IPv4 UDP send can carry, however
/// many datagrams the caller offers.
#[test]
fn gso_train_fits_one_udp_send() {
	const MTU: u16 = 9000;

	let _guard = subscribe();
	let endpoint_config = || endpoint::Config {
		max_udp_payload_size: MTU,
		..endpoint::Config::default()
	};
	let server = Endpoint::new(
		endpoint::Config {
			server: Some(server_config()),
			..endpoint_config()
		},
		true,
	)
	.unwrap();
	let client = Endpoint::new(endpoint_config(), true).unwrap();
	let mut pair = Pair::new_from_endpoint(client, server);
	pair.mtu = usize::from(MTU);

	let mut client_cfg = client_config();
	client_cfg.transport = transport::Config {
		initial_mtu: MTU,
		mtu_discovery: false,
		// Neither window, pacer, nor send quantum bounds the train, so only the byte cap bounds it.
		congestion: Arc::new(FixedQuantumController { send_quantum: u64::MAX }),
		..transport::Config::default()
	};
	let (client_ch, _) = pair.connect_with(client_cfg);

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s)
		.write(&mut &[42; 256 * 1024][..])
		.unwrap();

	let now = pair.time;
	let conn = pair.client_conn_mut(client_ch);
	assert_eq!(conn.path_mtu(), MTU);
	let mut buf = Vec::new();
	let mut full = false;
	while let Poll::Ready(transmit) = conn.poll_transmit(&kio::Waiter::noop(), now, 64, &mut buf) {
		assert!(
			transmit.size <= MAX_TRANSMIT_SIZE,
			"a {} byte train exceeds one IPv4 UDP send",
			transmit.size
		);
		full |= transmit.size > MAX_TRANSMIT_SIZE - usize::from(MTU);
		buf.clear();
	}
	assert!(full, "no train came close to the limit, so the test proves nothing");
}

/// A congestion callback, as the transport reported it. Packets are named by send time, which
/// several packets can share. `LossDone` and `AckDone` end each loss and ACK callback, with its
/// `now`.
#[derive(Debug, Clone, Copy)]
enum PacketEvent {
	Sent { at: Instant },
	Acked { sent: Instant },
	Lost { sent: Instant },
	Congestion { sent: Instant, ecn: bool },
	AppLimited { in_flight: u64 },
	LossDone { now: Instant },
	AckDone { now: Instant },
}

type PacketLog = Arc<Mutex<Vec<PacketEvent>>>;

/// Records the per-packet and starvation callbacks.
#[derive(Clone)]
struct PacketRecorder {
	log: PacketLog,
	window: u64,
	pacing_rate: Option<u64>,
	pacer: TestPacer,
}

impl PacketRecorder {
	fn push(&self, event: PacketEvent) {
		self.log.lock().unwrap().push(event);
	}
}

impl Controller for PacketRecorder {
	fn on_sent(&mut self, sent: congestion::Sent, _packet: &mut congestion::Packet) {
		if let Some(rate) = self.pacing_rate {
			self.pacer.on_sent(sent.now, sent.bytes, rate);
		}
		self.push(PacketEvent::Sent { at: sent.now });
	}

	fn on_ack(&mut self, ack: congestion::Ack<'_>, _delivery: &mut congestion::Delivery) {
		for acked in ack.packets {
			self.push(PacketEvent::Acked { sent: acked.sent });
		}
		self.push(PacketEvent::AckDone { now: ack.now });
	}

	fn on_loss(&mut self, loss: congestion::Loss<'_>, _delivery: &congestion::Delivery) {
		for lost in loss.packets {
			self.push(PacketEvent::Lost { sent: lost.sent });
		}
		let newest = loss.packets.last().expect("a loss names its packets");
		self.push(PacketEvent::Congestion {
			sent: newest.sent,
			ecn: false,
		});
		self.push(PacketEvent::LossDone { now: loss.now });
	}

	fn on_ce(&mut self, ce: congestion::Ce) {
		self.push(PacketEvent::Congestion {
			sent: ce.sent,
			ecn: true,
		});
	}

	fn on_app_limited(&mut self, in_flight: u64, _delivery: &mut congestion::Delivery) {
		self.push(PacketEvent::AppLimited { in_flight });
	}

	fn on_mtu_update(&mut self, _new_mtu: u16) {}

	fn window(&self) -> u64 {
		self.window
	}

	fn pace(&mut self, now: Instant, _bytes: u64) -> Option<Instant> {
		self.pacer.pace(now)
	}

	fn metrics(&self) -> Metrics {
		let mut metrics = Metrics::new(self.window);
		metrics.pacing_rate = self.pacing_rate;
		metrics
	}

	fn clone_box(&self) -> Box<dyn Controller> {
		Box::new(self.clone())
	}
}

/// Gives every controller it builds, one per path per side, a log of its own.
#[derive(Default)]
struct PacketRecorderFactory {
	logs: Mutex<Vec<PacketLog>>,
	/// The congestion window every controller reports; effectively unlimited if unset
	window: Option<u64>,
	/// The rate in bytes/sec every controller paces at; unpaced if unset
	pacing_rate: Option<u64>,
}

impl Factory for PacketRecorderFactory {
	fn build(self: Arc<Self>, _init: congestion::Init) -> Box<dyn Controller> {
		let log = PacketLog::default();
		self.logs.lock().unwrap().push(log.clone());
		Box::new(PacketRecorder {
			log,
			window: self.window.unwrap_or(u64::MAX / 2),
			pacing_rate: self.pacing_rate,
			pacer: TestPacer::default(),
		})
	}
}

/// Asserts no packet is resolved twice: every ACK and loss in one controller's log names the send
/// time of a packet sent and not yet resolved, a loss-driven congestion event names the newest
/// packet just reported lost, and a CE event names a packet sent. Returns the log for
/// scenario-specific checks.
fn check_packet_resolution(log: &PacketLog) -> Vec<PacketEvent> {
	let events = log.lock().unwrap().clone();
	let mut outstanding = BTreeMap::<Instant, usize>::new();
	let mut sent = BTreeSet::new();
	let mut last_lost = None;
	let resolve = |outstanding: &mut BTreeMap<Instant, usize>, at: Instant| {
		let count = outstanding
			.get_mut(&at)
			.unwrap_or_else(|| panic!("packet sent at {at:?} resolved but never outstanding"));
		*count -= 1;
		if *count == 0 {
			outstanding.remove(&at);
		}
	};
	for event in &events {
		match *event {
			PacketEvent::Sent { at } => {
				*outstanding.entry(at).or_default() += 1;
				sent.insert(at);
			}
			PacketEvent::Acked { sent: at } => resolve(&mut outstanding, at),
			PacketEvent::Lost { sent: at } => {
				resolve(&mut outstanding, at);
				last_lost = Some(at);
			}
			PacketEvent::Congestion { sent: at, ecn } => {
				assert!(sent.contains(&at), "congestion names a packet never sent");
				if !ecn {
					assert_eq!(Some(at), last_lost, "loss congestion names another packet");
				}
			}
			PacketEvent::AppLimited { .. } | PacketEvent::LossDone { .. } | PacketEvent::AckDone { .. } => {}
		}
	}
	events
}

/// The handshake loses a server flight and sees ECN marks, and every packet the transport
/// resolves through the controller is one it sent and had not resolved yet.
#[test]
fn congestion_callbacks_resolve_each_packet_once() {
	let _guard = subscribe();
	let factory = Arc::new(PacketRecorderFactory::default());
	let transport = transport::Config {
		deterministic_packet_numbers: true,
		congestion: factory.clone(),
		..transport::Config::default()
	};

	let mut server_cfg = server_config();
	server_cfg.transport = transport.clone();
	let mut pair = Pair::new(Default::default(), server_cfg);
	let mut client_cfg = client_config();
	client_cfg.transport = transport;

	let client_ch = pair.begin_connect(client_cfg);
	// Mark the ClientHello and the server's first flight, then drop that flight so the server
	// retransmits and declares the originals lost.
	pair.congestion_experienced = true;
	pair.drive_client();
	pair.drive_server();
	pair.congestion_experienced = false;
	pair.client.inbound.clear();
	pair.drive();
	assert!(!pair.client_conn_mut(client_ch).is_handshaking());

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 16 * 1024][..]).unwrap();
	pair.drive();

	let logs = factory.logs.lock().unwrap().clone();
	assert_eq!(logs.len(), 2, "one controller per side");
	let events: Vec<_> = logs.iter().flat_map(check_packet_resolution).collect();
	assert!(
		events.iter().any(|e| matches!(e, PacketEvent::Lost { .. })),
		"no handshake loss reported"
	);
	assert!(
		events
			.iter()
			.any(|e| matches!(e, PacketEvent::Congestion { ecn: true, .. })),
		"no handshake ECN congestion reported"
	);
}

/// Connects a pair whose controllers record their callbacks, returning the client's log.
fn recorded_pair(factory: PacketRecorderFactory) -> (Pair, ConnectionHandle, PacketLog) {
	let factory = Arc::new(factory);
	let transport = transport::Config {
		// The callback ordering tests need several distinct ACKs from a single flight.
		ack_frequency: Some(Default::default()),
		congestion: factory.clone(),
		..transport::Config::default()
	};

	let mut server_cfg = server_config();
	server_cfg.transport = transport.clone();
	let mut pair = Pair::new(Default::default(), server_cfg);
	let mut client_cfg = client_config();
	client_cfg.transport = transport;
	let (client_ch, _) = pair.connect_with(client_cfg);

	// The client builds its controller before the server hears of it.
	let log = factory.logs.lock().unwrap()[0].clone();
	(pair, client_ch, log)
}

/// An ACK that reveals losses reports them to the controller before itself, as RFC 9002's
/// OnAckReceived orders them, so the loss response shapes that ACK's processing.
#[test]
fn ack_reports_its_losses_first() {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(Default::default());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 16 * 1024][..]).unwrap();
	pair.drive_client();
	// Drop the first of the flight, so the ACK of the rest declares it lost by packet threshold.
	assert!(
		pair.server.inbound.len() > 4,
		"too few packets for a packet-threshold loss"
	);
	pair.server.inbound.pop_front();
	// The server takes the rest a microsecond apart, so each ACK it sends arrives at its own
	// instant, which then names the ACK a loss was found by.
	for (i, (arrival, ..)) in pair.server.inbound.iter_mut().enumerate() {
		*arrival = arrival.saturating_add(Duration::from_micros(i as u64));
	}
	while let Some(&(arrival, ..)) = pair.server.inbound.front() {
		pair.time = pair.time.max(arrival);
		pair.drive_server();
	}
	assert!(pair.client.inbound.len() > 1, "too few ACKs to tell apart");
	pair.drive();

	let events = check_packet_resolution(&log);
	let losses: Vec<_> = events
		.iter()
		.enumerate()
		.filter_map(|(i, e)| match e {
			PacketEvent::LossDone { now } => Some((i, *now)),
			_ => None,
		})
		.collect();
	assert!(!losses.is_empty(), "no loss reported");
	for (i, now) in losses {
		assert!(
			!events[..i]
				.iter()
				.any(|e| matches!(e, PacketEvent::AckDone { now: at } if *at == now)),
			"the ACK that revealed a loss was reported before it"
		);
		assert!(
			events[i..]
				.iter()
				.any(|e| matches!(e, PacketEvent::AckDone { now: at } if *at == now)),
			"the ACK that revealed a loss was never reported"
		);
	}
}

/// Counts the congestion events one controller's log reports for CE marks.
fn ce_events(log: &PacketLog) -> usize {
	log.lock()
		.unwrap()
		.iter()
		.filter(|e| matches!(e, PacketEvent::Congestion { ecn: true, .. }))
		.count()
}

/// ACKs keep carrying the CE count after the marks stop, but only an increase is a congestion
/// event, so a controller never answers the same marks twice.
#[test]
fn old_ce_marks_report_no_new_congestion() {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(Default::default());
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 8 * 1024][..]).unwrap();
	pair.congestion_experienced = true;
	pair.drive_client();
	pair.congestion_experienced = false;
	pair.drive();
	let marked = ce_events(&log);
	assert!(marked > 0);

	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.drive();
	assert_eq!(ce_events(&log), marked);
	assert!(pair.client_conn_mut(client_ch).using_ecn());
}

/// A path that starts bleaching the ECN field or re-marking it ECT(1) reports no CE, though the
/// bottleneck marks every packet, and either fails validation, so the sender stops using ECN:
/// bleaching once an ACK's count increase falls short of the marked packets it acknowledges.
#[test]
fn invalid_ecn_feedback_reports_no_congestion() {
	let _guard = subscribe();
	for rewrite in [None, Some(EcnCodepoint::Ect1)] {
		let (mut pair, client_ch, log) = recorded_pair(Default::default());
		assert!(pair.client_conn_mut(client_ch).using_ecn());
		pair.congestion_experienced = true;
		pair.rewrite_ecn = Some(rewrite);
		let s = pair
			.client_streams(client_ch)
			.open(Dir::Uni, Default::default())
			.unwrap();
		pair.client_send(client_ch, s).write(&mut &[42; 16 * 1024][..]).unwrap();
		pair.drive();
		assert_eq!(ce_events(&log), 0, "{rewrite:?}");
		assert!(!pair.client_conn_mut(client_ch).using_ecn(), "{rewrite:?}");
	}
}

/// A PATH_RESPONSE sent off the path goes unmarked, so an ACK of it that raises no ECN count is
/// not taken for bleaching
#[test]
fn off_path_response_keeps_ecn() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	pair.drive();
	assert!(pair.server_conn_mut(server_ch).using_ecn());
	let responses = pair.server_conn_mut(server_ch).stats().frame_tx.path_response;

	// A PATH_CHALLENGE from another address of the client, which the server answers there
	// without migrating
	let probe = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	let mut payload = vec![0x1a, 1, 2, 3, 4, 5, 6, 7, 8];
	payload.resize(1100, 0);
	let now = pair.time;
	let packet = pair
		.client_conn_mut(client_ch)
		.forge_packet(now, SpaceId::Data, &payload);
	pair.server
		.inbound
		.push_back((now, Some(EcnCodepoint::Ect0), packet.as_slice().into()));
	pair.server.drive(now, probe);
	assert_eq!(
		pair.server_conn_mut(server_ch).stats().frame_tx.path_response,
		responses + 1
	);

	// The response reaches the client as sent
	let (off_path, on_path): (std::collections::VecDeque<_>, _) = mem::take(&mut pair.server.outbound)
		.into_iter()
		.partition(|(transmit, _)| transmit.remote == probe);
	pair.server.outbound = on_path;
	assert_eq!(off_path.len(), 1);
	for (transmit, datagram) in off_path {
		assert_eq!(transmit.ecn, None);
		pair.client.inbound.push_back((now, transmit.ecn, datagram[..].into()));
	}
	pair.drive();
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert!(pair.server_conn_mut(server_ch).using_ecn());
}

/// A late packet from the path the client left, acknowledged without raising the largest
/// acknowledged, bounds where its ECN mark can show up, whether or not the server declared it lost
/// first: a CE mark the new path reports afterwards is congestion.
#[test]
fn late_prior_path_ack_keeps_later_ce() {
	let _guard = subscribe();
	for declared_lost in [false, true] {
		let mut server_cfg = server_config();
		server_cfg.transport = transport::Config {
			deterministic_packet_numbers: true,
			..transport::Config::default()
		};
		if !declared_lost {
			server_cfg.transport.packet_threshold = u32::MAX;
			server_cfg.transport.time_threshold = 1000.0;
		}
		let (mut pair, client_ch, server_ch) = settled_pair(Pair::new(Default::default(), server_cfg));
		assert!(pair.server_conn_mut(server_ch).using_ecn());

		// The server's ACK-only answer to a PING, which no PTO chases, is held on the old path.
		let (late, _) = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data);
		pair.client_conn_mut(client_ch).ping();
		drive_until(&mut pair, |pair| !pair.client.inbound.is_empty());
		assert_eq!(
			pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data).0,
			late + 1
		);
		let (_, ecn, datagram) = pair.client.inbound.pop_front().unwrap();
		assert_eq!(ecn, Some(EcnCodepoint::Ect0));
		assert!(pair.client.inbound.is_empty());

		// The client moves at once, and the server validates the new path.
		let moved = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
		pair.client.addr = moved;
		pair.client_conn_mut(client_ch).ping();
		drive_until(&mut pair, |pair| {
			let conn = pair.server_conn_mut(server_ch);
			conn.remote_address() == moved && !conn.has_prev_path()
		});

		// The late packet arrives, and the client's ACK of it names a largest the server already
		// holds, as one sent before the server's own ACK of that largest reached the client would.
		let now = pair.time;
		pair.client.inbound.push_back((now, ecn, datagram));
		pair.client.receive_only(now, pair.server.addr);
		let largest = pair.server_conn_mut(server_ch).packet_numbers(SpaceId::Data).1.unwrap();
		assert!(late + 1 < largest);
		let mut ranges = ArrayRangeSet::new();
		ranges.insert_one(late);
		ranges.insert_one(largest);
		let counts = pair.client_conn_mut(client_ch).ecn_counters(SpaceId::Data);
		let mut payload = Vec::new();
		frame::Ack::encode(0, &ranges, Some(&counts), false, &mut payload);
		let packet = pair
			.client_conn_mut(client_ch)
			.forge_packet(now, SpaceId::Data, &payload);
		pair.server
			.inbound
			.push_back((now, Some(EcnCodepoint::Ect0), packet.as_slice().into()));
		pair.drive_server();

		let before = pair.server_conn_mut(server_ch).stats().path.congestion_events;
		pair.congestion_experienced = true;
		pair.server_conn_mut(server_ch).ping();
		pair.drive_server();
		pair.congestion_experienced = false;
		pair.drive();
		let conn = pair.server_conn_mut(server_ch);
		assert!(conn.using_ecn(), "declared lost: {declared_lost}");
		assert_eq!(
			conn.stats().path.congestion_events,
			before + 1,
			"declared lost: {declared_lost}"
		);
	}
}

/// A receiver that pads its ACK-only packets counts them in flight. ACKs and losses of them,
/// before and after the peer migrates to a path with a fresh controller, resolve each through
/// its own controller once and leave nothing in flight.
#[test]
fn padded_ack_only_packets_resolve_exactly() {
	let _guard = subscribe();
	let factory = Arc::new(PacketRecorderFactory::default());
	let transport = transport::Config {
		congestion: factory.clone(),
		pad_to_mtu: true,
		..transport::Config::default()
	};
	let mut server_cfg = server_config();
	server_cfg.transport = transport.clone();
	let mut pair = Pair::new(Default::default(), server_cfg);
	let mut client_cfg = client_config();
	client_cfg.transport = transport;
	let (client_ch, server_ch) = pair.connect_with(client_cfg);

	// The server mostly answers with padded ACK-only packets, some lost. The client acknowledges
	// them only alongside the ack-eliciting packet each round ends with.
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let round = |pair: &mut Pair, loss| {
		pair.to_client.loss = loss;
		for _ in 0..8 {
			pair.client_send(client_ch, s).write(&mut &[42; 8 * 1024][..]).unwrap();
			pair.drive();
			pair.server_conn_mut(server_ch).ping();
			pair.drive();
		}
		pair.server_conn_mut(server_ch).stats().path.lost_packets
	};
	let lost = round(&mut pair, 0.2);
	assert!(lost > 0, "no ACK-only packet lost");

	// A new address that is not a NAT rebinding gets a new controller.
	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 2).into(), pair.next_port());
	assert!(round(&mut pair, 0.2) > lost, "no ACK-only packet lost after migrating");
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	round(&mut pair, 0.0);
	assert_eq!(pair.server_conn_mut(server_ch).bytes_in_flight(), 0);
	let logs = factory.logs.lock().unwrap().clone();
	assert_eq!(logs.len(), 3, "a controller per side, and one for the new path");
	for log in &logs {
		check_packet_resolution(log);
	}
}

/// An ACK whose largest packet is no longer tracked yields no RTT sample, even when it newly
/// acknowledges an ack-eliciting packet, rather than one timed from an older packet's send.
#[test]
fn untracked_largest_acked_skips_rtt_sample() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, _) = pair.connect();
	pair.drive();
	let rtt = pair.client_conn_mut(client_ch).rtt();

	// Long after the last sample, so timing from that packet's send would stand out.
	pair.time = pair.time.saturating_add(Duration::from_secs(1));
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	pair.client_conn_mut(client_ch).forget_newest_sent_packet();
	pair.drive();
	assert_eq!(pair.client_conn_mut(client_ch).rtt(), rtt);
}

/// Packets sent to the address a peer left yield no RTT sample for its new one, whose first comes
/// from a packet sent there (RFC 9000 section 9.4).
#[test]
fn old_address_ack_skips_rtt_sample() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	pair.latency = Duration::from_millis(200);
	let (client_ch, server_ch) = pair.connect();
	pair.drive();
	let old_rtt = pair.server_conn_mut(server_ch).rtt();
	assert!(old_rtt >= 2 * pair.latency, "{old_rtt:?}");

	// In flight to the old address
	pair.server_conn_mut(server_ch).ping();
	pair.drive_server();

	// The client moves to another IP on a faster network before it arrives. The server hears of
	// the move first, and the client's delayed ACK leaves before the server's first packet to the
	// new address reaches it.
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.latency = Duration::from_millis(90);
	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 2).into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	pair.drive();

	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	assert_eq!(pair.server_conn_mut(server_ch).rtt(), 2 * pair.latency);
}

/// Sends with `send`, lets it deliver, then sends again after an idle gap. With nothing in
/// flight no ACK arrives during the gap, so the empty poll that follows the last ACK must tell
/// the controller of starvation before the resumed send.
fn check_starvation_reported_before_resumed_send(send: impl Fn(&mut Pair, ConnectionHandle)) {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(Default::default());
	send(&mut pair, client_ch);
	pair.drive();

	pair.time = pair.time.saturating_add(Duration::from_millis(20));
	let resumed_at = pair.time;
	send(&mut pair, client_ch);
	pair.drive_client();

	let events = check_packet_resolution(&log);
	let resumed = events
		.iter()
		.position(|e| matches!(e, PacketEvent::Sent { at, .. } if *at >= resumed_at))
		.expect("resumed send");
	let last_signal = events[..resumed]
		.iter()
		.rfind(|e| matches!(e, PacketEvent::Acked { .. } | PacketEvent::AppLimited { .. }));
	assert_matches!(last_signal, Some(PacketEvent::AppLimited { in_flight: 0 }));
}

#[test]
fn stream_starvation_reported_before_resumed_send() {
	check_starvation_reported_before_resumed_send(|pair, ch| {
		let s = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
		pair.client_send(ch, s).write(&mut &[42; 1000][..]).unwrap();
	});
}

#[test]
fn datagram_starvation_reported_before_resumed_send() {
	check_starvation_reported_before_resumed_send(|pair, ch| {
		pair.client_datagrams(ch)
			.send(Bytes::from_static(&[42; 1000]), Default::default())
			.unwrap();
	});
}

/// Writes a backlog that `factory`'s controllers hold back, and checks it never reports
/// starvation.
fn check_blocked_backlog_is_not_app_limited(factory: PacketRecorderFactory) {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(factory);
	// The handshake can drain the pacer, and how far depends on its random sizes. Refill it so
	// the backlog always starts sending before it is held back.
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();
	let before = log.lock().unwrap().len();

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.drive_client();

	let events = log.lock().unwrap()[before..].to_vec();
	assert!(events.iter().any(|e| matches!(e, PacketEvent::Sent { .. })));
	assert!(
		!events.iter().any(|e| matches!(e, PacketEvent::AppLimited { .. })),
		"a blocked backlog reported starvation"
	);
}

#[test]
fn window_blocked_backlog_is_not_app_limited() {
	check_blocked_backlog_is_not_app_limited(PacketRecorderFactory {
		window: Some(12_000),
		..Default::default()
	});
}

#[test]
fn pacing_blocked_backlog_is_not_app_limited() {
	// 1 Mbit/s holds the backlog back long before the unlimited window fills.
	check_blocked_backlog_is_not_app_limited(PacketRecorderFactory {
		pacing_rate: Some(125_000),
		..Default::default()
	});
}

/// ACKs due now go out alone while the client's `factory` controller holds back the data they
/// would ride with, since an ACK-only packet is not congestion controlled (RFC 9002 §7) and
/// holding it stalls the peer
fn check_acks_go_alone(factory: PacketRecorderFactory) {
	let _guard = subscribe();
	let mut config = client_config();
	config.transport.congestion = Arc::new(factory);
	let mut server = server_config();
	server.transport.ack_frequency = Some(Default::default());
	let mut pair = Pair::new(Default::default(), server);
	let (client_ch, server_ch) = pair.connect_with(config);
	// Refill a pacer the handshake drained, as `check_blocked_backlog_is_not_app_limited` does.
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();

	// A backlog the limit holds back, none of it acknowledged
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.drive_client();
	pair.server.inbound.clear();

	// Two PINGs are due an ACK at once
	let before = pair.client_conn_mut(client_ch).stats().frame_tx;
	for _ in 0..2 {
		pair.server_conn_mut(server_ch).ping();
		pair.drive_server();
	}
	pair.drive_client();
	let after = pair.client_conn_mut(client_ch).stats().frame_tx;
	assert!(after.acks > before.acks, "the held data held its ACKs back");
	assert_eq!(after.stream, before.stream, "data went past the limit");
}

#[test]
fn acks_go_alone_when_the_window_is_full() {
	check_acks_go_alone(PacketRecorderFactory {
		window: Some(12_000),
		..Default::default()
	});
}

#[test]
fn acks_go_alone_while_the_pacer_holds_data() {
	check_acks_go_alone(PacketRecorderFactory {
		pacing_rate: Some(125_000),
		..Default::default()
	});
}

/// Drains a backlog that `factory`'s controllers hold back, and returns the client's
/// `(cwnd_blocked, pacing_blocked)` with the span from its first send of the backlog to its last.
///
/// The backlog waits on the controller from its first send to its last, and the simulated
/// clock sends in no time, so the limit that held it must account for that whole span.
fn congestion_waits(factory: PacketRecorderFactory) -> (Duration, Duration, Duration) {
	let _guard = subscribe();
	let (mut pair, client_ch, log) = recorded_pair(factory);
	pair.latency = Duration::from_millis(20);
	// Refill a pacer the handshake drained, as `check_blocked_backlog_is_not_app_limited` does.
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();
	let before = log.lock().unwrap().len();
	// The handshake may have waited on the pacer already.
	let start = pair.client_conn_mut(client_ch).stats().path;

	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.client_send(client_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.client_send(client_ch, s).finish().unwrap();
	pair.drive();

	let sent: Vec<Instant> = log.lock().unwrap()[before..]
		.iter()
		.filter_map(|e| match e {
			PacketEvent::Sent { at } => Some(*at),
			_ => None,
		})
		.collect();
	let span = *sent.last().unwrap() - sent[0];
	let end = pair.client_conn_mut(client_ch).stats().path;
	(
		end.cwnd_blocked - start.cwnd_blocked,
		end.pacing_blocked - start.pacing_blocked,
		span,
	)
}

#[test]
fn congestion_waits_time_a_full_window() {
	let (window, pacing, span) = congestion_waits(PacketRecorderFactory {
		window: Some(12_000),
		..Default::default()
	});
	// 64 KiB through a 12 kB window takes several 40 ms round trips.
	assert!(span >= Duration::from_millis(160), "{span:?}");
	assert_eq!((window, pacing), (span, Duration::ZERO));
}

#[test]
fn congestion_waits_time_the_pacer() {
	let (window, pacing, span) = congestion_waits(PacketRecorderFactory {
		pacing_rate: Some(125_000),
		..Default::default()
	});
	// 64 KiB at 125 kB/s takes about half a second.
	assert!(span >= Duration::from_millis(400), "{span:?}");
	assert_eq!((window, pacing), (Duration::ZERO, span));
}

/// A wait ends when its limit clears, though the driver holds transmits back past it, as while
/// its send buffers are full: an ACK that opens the window, the pacer's deadline passing, or the
/// path that imposed it being replaced.
#[test]
fn congestion_waits_end_when_the_limit_clears() {
	let backlog = |factory| {
		let _guard = subscribe();
		let (mut pair, ch, _log) = recorded_pair(factory);
		pair.latency = Duration::from_millis(20);
		pair.time = pair.time.saturating_add(Duration::from_millis(100));
		pair.drive();
		let start = pair.client_conn_mut(ch).stats().path;
		let s = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
		pair.client_send(ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
		pair.drive_client();
		(pair, ch, start)
	};
	let held = Duration::from_millis(100);

	// A full window clears when the server's ACK arrives, a round trip after the client blocked.
	let (mut pair, ch, start) = backlog(PacketRecorderFactory {
		window: Some(12_000),
		..Default::default()
	});
	let blocked = pair.time;
	pair.time = pair.time.saturating_add(Duration::from_millis(20));
	pair.drive_server();
	pair.time = pair.time.saturating_add(Duration::from_millis(20));
	let acked = pair.time;
	pair.client.receive_only(acked, pair.server.addr);
	pair.time = pair.time.saturating_add(held);
	let now = pair.time;
	pair.client_conn_mut(ch).handle_timeout(now);
	let stats = pair.client_conn_mut(ch).stats().path;
	assert_eq!(stats.cwnd_blocked - start.cwnd_blocked, acked - blocked);

	// The pacer clears at its deadline, the connection's next timer.
	let (mut pair, ch, start) = backlog(PacketRecorderFactory {
		pacing_rate: Some(125_000),
		..Default::default()
	});
	let blocked = pair.time;
	let until = pair.client_conn_mut(ch).poll_timeout().unwrap();
	assert!(until > blocked);
	pair.time = until.saturating_add(held);
	let now = pair.time;
	pair.client_conn_mut(ch).handle_timeout(now);
	let stats = pair.client_conn_mut(ch).stats().path;
	assert_eq!(stats.pacing_blocked - start.pacing_blocked, until - blocked);

	// A path change ends the wait the old path imposed: the server, held by its pacer, hears the
	// client from a new address before the pacer's deadline.
	let _guard = subscribe();
	let (mut pair, client_ch, _log) = recorded_pair(PacketRecorderFactory {
		pacing_rate: Some(125_000),
		..Default::default()
	});
	pair.time = pair.time.saturating_add(Duration::from_millis(100));
	pair.drive();
	let server_ch = *pair.server.connections.keys().next().unwrap();
	let start = pair.server_conn_mut(server_ch).stats().path;
	let s = pair
		.server_streams(server_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	pair.server_send(server_ch, s).write(&mut &[42; 64 * 1024][..]).unwrap();
	pair.drive_server();
	let blocked = pair.time;
	let until = pair.server_conn_mut(server_ch).poll_timeout().unwrap();
	pair.time = blocked.saturating_add((until - blocked) / 2);
	let moved = pair.time;
	pair.client.addr = SocketAddr::new(Ipv4Addr::new(127, 0, 0, 1).into(), pair.next_port());
	pair.client_conn_mut(client_ch).ping();
	pair.drive_client();
	pair.server.receive_only(moved, pair.client.addr);
	assert_eq!(pair.server_conn_mut(server_ch).remote_address(), pair.client.addr);
	pair.time = until.saturating_add(held);
	let now = pair.time;
	pair.server_conn_mut(server_ch).handle_timeout(now);
	let stats = pair.server_conn_mut(server_ch).stats().path;
	assert_eq!(stats.pacing_blocked - start.pacing_blocked, moved - blocked);
}

/// The last packet in a poll can drain the application while bytes remain in flight.
#[test]
fn partial_poll_reports_starvation() {
	let _guard = subscribe();
	let (mut pair, ch, log) = recorded_pair(Default::default());
	let stream = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
	pair.client_send(ch, stream).write(&mut &[42; 1000][..]).unwrap();
	log.lock().unwrap().clear();
	let now = pair.time;
	let mut buf = Vec::new();
	assert!(pair.client_conn_mut(ch).transmit(now, 10, &mut buf).is_some());
	assert!(matches!(log.lock().unwrap().last(), Some(PacketEvent::AppLimited { in_flight }) if *in_flight > 0));
}

/// The bytes the server holds leased, none of them read yet.
fn leased(pair: &mut Pair, server_ch: ConnectionHandle) -> usize {
	pair.server_conn_mut(server_ch).stats().credit.leased as usize
}

/// Write what the client can of `msg` up to `until`, finishing at its end, and lease what the
/// server can, without consuming, until neither makes progress. Returns the bytes newly leased.
fn pump_leased(
	pair: &mut Pair,
	(client_ch, server_ch): (ConnectionHandle, ConnectionHandle),
	s: StreamId,
	(msg, until): (&[u8], usize),
	sent: &mut usize,
) -> usize {
	let mut total = 0;
	loop {
		// Deliver whatever credit the server queued since the last round.
		pair.drive();
		let mut wrote = 0;
		if *sent < until
			&& let Poll::Ready(Ok(n)) = pair.client_send(client_ch, s).try_write(&mut &msg[*sent..until])
		{
			wrote = n;
			*sent += n;
			if *sent == msg.len() {
				pair.client_send(client_ch, s).finish().unwrap();
			}
		}
		pair.drive();

		let before = leased(pair, server_ch);
		let mut recv = pair.server_recv(server_ch, s);
		if let Ok(lease) = recv.lease(0) {
			recv.restore(lease);
		}
		let read = leased(pair, server_ch) - before;
		if read == 0 && wrote == 0 {
			return total;
		}
		total += read;
	}
}

/// A reader that leases without taking holds one stream window, however large the
/// connection's: stream credit returns as bytes are taken, and connection credit once they are
/// released. So a reader that stops taking, as moq-net's ingest does to pace a slow reader,
/// never spends the connection window, which would get its stream evicted.
#[test]
fn leases_hold_one_stream_window() {
	const WINDOW: usize = 4000;
	const STREAM: usize = 1000;
	let _guard = subscribe();
	let mut transport = transport::Config::default();
	transport.limits.receive_window = NonZeroU64::new(WINDOW as u64);
	transport.limits.stream_receive_window = NonZeroU64::new(STREAM as u64);
	let mut pair = Pair::new(
		Default::default(),
		server::Config {
			transport,
			..server_config()
		},
	);
	let chs = pair.connect();
	let (client_ch, server_ch) = chs;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let msg = vec![0xAB; WINDOW + 50];
	let all = msg.len();
	let mut sent = 0;

	// Leased and never taken: one stream window.
	assert_eq!(pump_leased(&mut pair, chs, s, (&msg, all), &mut sent), STREAM);
	let stats = pair.server_conn_mut(server_ch).stats().credit;
	assert_eq!(
		(stats.leased, stats.available),
		(STREAM as u64, (WINDOW - STREAM) as u64)
	);

	// Taken but restored, as the start of a message is, keeps the connection credit and
	// returns the stream credit.
	let mut recv = pair.server_recv(server_ch, s);
	let mut lease = recv.lease(0).unwrap();
	lease.advance(500);
	recv.restore(lease);
	assert_eq!(pump_leased(&mut pair, chs, s, (&msg, all), &mut sent), 500);
	let stats = pair.server_conn_mut(server_ch).stats().credit;
	assert_eq!((stats.leased, stats.available), (1500, (WINDOW - 1500) as u64));

	// Taking and releasing everything delivers the rest of the message.
	let mut read = 500;
	for _ in 0..all {
		let mut recv = pair.server_recv(server_ch, s);
		let mut lease = recv.lease(0).unwrap();
		let (len, fin) = (lease.remaining(), lease.is_fin());
		lease.advance(len);
		recv.release(lease);
		read += len;
		if fin {
			break;
		}
		pump_leased(&mut pair, chs, s, (&msg, all), &mut sent);
	}
	assert_eq!((sent, read), (all, all));
	assert_eq!(leased(&mut pair, server_ch), 0);
	assert_eq!(pair.server_recv(server_ch, s).lease(0).err(), Some(recv::Error::Closed));
}

/// A reader can let the peer send less than the stream window past what it took, so a
/// reader about to stop holds less: credit already granted stays granted, a smaller window
/// limits what is granted next, and a larger one grants at once. Each change reports the
/// connection credit the stream may hold.
#[test]
fn a_smaller_window_limits_the_next_grant() {
	const WINDOW: usize = 4000;
	const STREAM: usize = 1000;
	let _guard = subscribe();
	let mut transport = transport::Config::default();
	transport.limits.receive_window = NonZeroU64::new(WINDOW as u64);
	transport.limits.stream_receive_window = NonZeroU64::new(STREAM as u64);
	let mut pair = Pair::new(
		Default::default(),
		server::Config {
			transport,
			..server_config()
		},
	);
	let chs = pair.connect();
	let (client_ch, server_ch) = chs;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let msg = vec![0xAB; WINDOW];
	let all = msg.len();
	let mut sent = 0;
	let take_all = |pair: &mut Pair| {
		let mut recv = pair.server_recv(server_ch, s);
		let mut lease = recv.lease(0).unwrap();
		lease.advance(lease.remaining());
		recv.release(lease);
	};

	assert_eq!(pump_leased(&mut pair, chs, s, (&msg, 100), &mut sent), 100);
	take_all(&mut pair);
	assert_eq!(
		pair.server_recv(server_ch, s).set_window(200),
		(STREAM - 100) as u64,
		"the first stream window stays granted"
	);
	assert_eq!(pump_leased(&mut pair, chs, s, (&msg, all), &mut sent), STREAM - 100);

	take_all(&mut pair);
	assert_eq!(
		pump_leased(&mut pair, chs, s, (&msg, all), &mut sent),
		200,
		"only the smaller window"
	);
	assert_eq!(pair.server_recv(server_ch, s).set_window(200), 200, "all of it arrived");

	assert_eq!(pair.server_recv(server_ch, s).set_window(STREAM as u64), STREAM as u64);
	assert_eq!(
		pump_leased(&mut pair, chs, s, (&msg, all), &mut sent),
		STREAM - 200,
		"a larger window grants at once"
	);
}

/// A window set on a lease applies as the lease is handed back, before the grant that the
/// credit it returns queues: a reader shrinking its window after the hand back could lose the
/// race to a driver sending the old one, and credit granted cannot be taken back.
#[test]
fn a_window_set_on_a_lease_applies_before_its_grant() {
	const WINDOW: usize = 4000;
	const STREAM: usize = 1000;
	let _guard = subscribe();
	let mut transport = transport::Config::default();
	transport.limits.receive_window = NonZeroU64::new(WINDOW as u64);
	transport.limits.stream_receive_window = NonZeroU64::new(STREAM as u64);
	let mut pair = Pair::new(
		Default::default(),
		server::Config {
			transport,
			..server_config()
		},
	);
	let chs = pair.connect();
	let (client_ch, server_ch) = chs;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let msg = vec![0xAB; WINDOW];
	let all = msg.len();
	let mut sent = 0;

	assert_eq!(pump_leased(&mut pair, chs, s, (&msg, all), &mut sent), STREAM);
	let mut recv = pair.server_recv(server_ch, s);
	let mut lease = recv.lease(0).unwrap();
	lease.advance(lease.remaining());
	lease.set_window(200);
	recv.release(lease);

	assert_eq!(
		pump_leased(&mut pair, chs, s, (&msg, all), &mut sent),
		200,
		"granted from the smaller window"
	);
}

/// A window set on a bidirectional stream this side opened, before anything arrived on it,
/// holds once the first grant is spent.
#[test]
fn a_window_holds_on_a_stream_opened_locally() {
	const STREAM: usize = 1000;
	let _guard = subscribe();
	let mut client = client_config();
	client.transport.limits.stream_receive_window = NonZeroU64::new(STREAM as u64);
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect_with(client);
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Bi, Default::default())
		.unwrap();
	assert_eq!(
		pair.client_recv(client_ch, s).set_window(200),
		STREAM as u64,
		"the first stream window stays granted"
	);

	pair.client_send(client_ch, s).write(&mut &b"x"[..]).unwrap();
	pair.drive();
	assert_matches!(pair.server_streams(server_ch).accept(Dir::Bi), Some(stream) if stream == s);
	let msg = vec![0xAB; 2 * STREAM];
	let mut sent = 0;
	let mut send = |pair: &mut Pair| {
		let before = sent;
		while let Poll::Ready(Ok(n)) = pair.server_send(server_ch, s).try_write(&mut &msg[sent..]) {
			sent += n;
		}
		pair.drive();
		sent - before
	};
	assert_eq!(send(&mut pair), STREAM);

	let mut recv = pair.client_recv(client_ch, s);
	let mut lease = recv.lease(0).unwrap();
	lease.advance(lease.remaining());
	recv.release(lease);
	pair.drive();
	assert_eq!(send(&mut pair), 200, "only the smaller window");
}

/// Lease `want` bytes of `s` once they arrive, driving the pair until they do, and hand them
/// back unread.
fn await_unit(
	pair: &mut Pair,
	(client_ch, server_ch): (ConnectionHandle, ConnectionHandle),
	s: StreamId,
	msg: &[u8],
	sent: &mut usize,
	want: usize,
) {
	for _ in 0..msg.len() {
		if let Poll::Ready(Ok(n)) = pair.client_send(client_ch, s).try_write(&mut &msg[*sent..]) {
			*sent += n;
		}
		pair.drive();
		let mut recv = pair.server_recv(server_ch, s);
		match recv.try_lease(want) {
			Poll::Ready(Ok(lease)) => {
				assert!(lease.remaining() >= want);
				recv.restore(lease);
				return;
			}
			Poll::Ready(Err(err)) => panic!("lease failed: {err}"),
			Poll::Pending => {}
		}
	}
	panic!("{want} bytes never arrived: {sent} sent");
}

/// A reader waiting for a unit larger than its stream window gets room for the unit, and after
/// taking a few bytes, room for the few more its next unit needs, however far below the usual
/// update threshold.
#[test]
fn a_waiting_reader_gets_room_for_its_unit() {
	const STREAM: usize = 1000;
	const UNIT: usize = 3000;
	let _guard = subscribe();
	let mut transport = transport::Config::default();
	transport.limits.receive_window = NonZeroU64::new(4000);
	transport.limits.stream_receive_window = NonZeroU64::new(STREAM as u64);
	let mut pair = Pair::new(
		Default::default(),
		server::Config {
			transport,
			..server_config()
		},
	);
	let chs = pair.connect();
	let s = pair.client_streams(chs.0).open(Dir::Uni, Default::default()).unwrap();
	let msg = vec![0xAB; UNIT + 10];
	let mut sent = 0;

	await_unit(&mut pair, chs, s, &msg, &mut sent, UNIT);

	let mut recv = pair.server_recv(chs.1, s);
	let mut lease = recv.lease(0).unwrap();
	lease.advance(10);
	recv.release(lease);
	await_unit(&mut pair, chs, s, &msg, &mut sent, UNIT);
	assert_eq!(sent, msg.len());
}

#[test]
fn sender_window_is_not_starvation() {
	let _guard = subscribe();
	let (mut pair, ch, log) = recorded_pair(Default::default());
	pair.client_conn_mut(ch).set_send_window(1000);
	let stream = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
	assert_eq!(pair.client_send(ch, stream).write(&mut &[42; 2000][..]), Ok(1000));
	log.lock().unwrap().clear();
	pair.drive_client();
	assert!(
		log.lock()
			.unwrap()
			.iter()
			.any(|e| matches!(e, PacketEvent::Sent { .. }))
	);
	assert!(
		!log.lock()
			.unwrap()
			.iter()
			.any(|e| matches!(e, PacketEvent::AppLimited { .. }))
	);
}

#[test]
fn receiver_credit_is_starvation() {
	let _guard = subscribe();
	let factory = Arc::new(PacketRecorderFactory::default());
	let mut server_transport = transport::Config::default();
	server_transport.limits.receive_window = NonZeroU64::new(1000);
	let mut server_cfg = server_config();
	server_cfg.transport = server_transport;
	let mut pair = Pair::new(Default::default(), server_cfg);
	let client_transport = transport::Config {
		congestion: factory.clone(),
		..transport::Config::default()
	};
	let mut client_cfg = client_config();
	client_cfg.transport = client_transport;
	let (ch, _) = pair.connect_with(client_cfg);
	let log = factory.logs.lock().unwrap()[0].clone();
	let stream = pair.client_streams(ch).open(Dir::Uni, Default::default()).unwrap();
	assert_eq!(pair.client_send(ch, stream).write(&mut &[42; 2000][..]), Ok(1000));
	log.lock().unwrap().clear();
	pair.drive_client();
	assert!(
		log.lock()
			.unwrap()
			.iter()
			.any(|e| matches!(e, PacketEvent::Sent { .. }))
	);
	assert!(
		log.lock()
			.unwrap()
			.iter()
			.any(|e| matches!(e, PacketEvent::AppLimited { .. }))
	);
}

/// A Retry acknowledges the client's first Initial packet without an ACK frame, and the
/// controller hears of it.
#[test]
fn congestion_callbacks_identify_the_initial_a_retry_acks() {
	let _guard = subscribe();
	let factory = Arc::new(PacketRecorderFactory::default());
	let transport = transport::Config {
		congestion: factory.clone(),
		..transport::Config::default()
	};
	let mut client_cfg = client_config();
	client_cfg.transport = transport;

	let mut pair = Pair::default();
	pair.server.handle_incoming = Box::new(validate_incoming);
	pair.connect_with(client_cfg);

	let logs = factory.logs.lock().unwrap().clone();
	assert_eq!(logs.len(), 1, "only the client records");
	let events = check_packet_resolution(&logs[0]);
	let Some(PacketEvent::Sent { at: first }) = events.first().copied() else {
		panic!("the client sent nothing first");
	};
	assert!(
		events
			.iter()
			.any(|e| matches!(e, PacketEvent::Acked { sent } if *sent == first)),
		"the Retry did not ack the first Initial"
	);
}

/// A 1 MB/s bottleneck with a 20ms RTT and a one-BDP buffer carries a BBR upload, once marking
/// CE at half full and once only tail-dropping when full. BBR answers the marks, so the marking
/// run holds a shorter queue at the dropping run's goodput, and drops at most the one packet its
/// first bandwidth probe can overshoot before that probe's marks come back.
#[test]
fn bbr_marking_versus_dropping() {
	const TOTAL_BYTES: usize = 4_000_000;
	const BPS_LIMIT: u64 = 1_000_000;
	// Replays the whole run: packet numbers, keys, and BBR's probe schedule. This seed's first
	// probe overshoots by one packet.
	const SEED: u64 = 66;

	let _guard = subscribe();
	// Both runs replay the same inputs, so they differ only in how the bottleneck signals.
	let run = |marks_ce| {
		entropy::reseed(SEED);
		let mut pair = Pair::new(Default::default(), server_config());
		pair.latency = Duration::from_millis(10);
		let (client_ch, server_ch) = pair.connect_with(client_config());
		pair.to_server.bottleneck = Some(Bottleneck::new(BPS_LIMIT, 20_000, marks_ce));
		let time = upload(&mut pair, client_ch, server_ch, TOTAL_BYTES, |_| {});
		let goodput = TOTAL_BYTES as f64 / time.as_secs_f64();
		let ecn = pair.client_conn_mut(client_ch).using_ecn();
		let queue = pair.to_server.bottleneck.take().unwrap().stats;
		info!(
			marks_ce,
			ecn,
			goodput,
			mean_delay = ?queue.mean_delay(),
			max_delay = ?queue.max_delay,
			dropped = queue.dropped,
			marked = queue.marked,
			congested = ?queue.congested,
		);
		assert!(ecn);
		(goodput, queue)
	};

	let (marking_goodput, marking) = run(true);
	let (dropping_goodput, dropping) = run(false);
	// Over seeds 0-6999: 3.6-5.3ms mean delay for marking and 6.9-8.4ms for dropping, 0.68-1.13s
	// and 1.46-1.80s past the marking threshold, and 24-38 drops when dropping. Without a CE
	// response this seed's marking run drops 35 packets, at 7.4ms and 1.59s.
	//
	// The marking run drops one packet on 1% of those seeds, never more. The first probe after
	// Startup grows inflight exponentially, and its first mark comes back 1.5 RTTs after the
	// queue crosses half full: a full RTT plus the marked packet's own queueing. BBR answers that
	// first marked ACK, but the queue can reach the buffer's edge just before it.
	assert!(marking.marked > 0, "seed {SEED}");
	assert!(marking.dropped <= 1, "seed {SEED}");
	assert!(dropping.dropped > 0, "seed {SEED}");
	assert!(marking.mean_delay() * 4 < dropping.mean_delay() * 3, "seed {SEED}");
	assert!(marking.congested * 4 < dropping.congested * 3, "seed {SEED}");
	assert!(marking_goodput > 0.9 * dropping_goodput, "seed {SEED}");
}

/// A BBR upload learns a 2 MB/s bottleneck at a 50ms RTT, then the connection idles on
/// keep-alives for five minutes. The next 250 KB must be paced near the bandwidth learned before
/// the idle, not at the rate of the keep-alives (#4219).
#[test]
fn bbr_burst_after_long_idle_keeps_learned_bandwidth() {
	const BPS_LIMIT: u64 = 2_000_000;
	const BURST: usize = 250_000;
	const SEED: u64 = 1;

	let _guard = subscribe();
	entropy::reseed(SEED);
	// The receiver's interval is longer than the idle measurement, so its pings cannot
	// reset the sender's keep-alive timer and leave its controller nothing to sample.
	let mut server = server_config();
	server.transport.idle_timeout = None;
	server.transport.limits.ping_interval = Some(Duration::from_secs(3600));
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = Duration::from_millis(25);
	let mut client_cfg = client_config();
	client_cfg.transport.idle_timeout = None;
	client_cfg.transport.limits.ping_interval = Some(Duration::from_secs(10));
	let (client_ch, server_ch) = pair.connect_with(client_cfg);
	pair.to_server.bottleneck = Some(Bottleneck::new(BPS_LIMIT, 100_000, false));

	let metrics = |pair: &mut Pair| pair.client_conn_mut(client_ch).congestion_state().metrics();
	upload(&mut pair, client_ch, server_ch, 4_000_000, |_| {});
	let learned = metrics(&mut pair).bandwidth_estimate.unwrap();

	let idle_end = pair.time.saturating_add(Duration::from_secs(300));
	while pair.time < idle_end {
		if !pair.step() {
			pair.time = min_opt(pair.client.next_wakeup(), pair.server.next_wakeup())
				.expect("keep-alive timer stopped during the idle");
		}
	}
	assert!(!pair.client_conn_mut(client_ch).is_closed());

	let mut min_pacing = u64::MAX;
	let time = upload(&mut pair, client_ch, server_ch, BURST, |pair| {
		min_pacing = min_pacing.min(metrics(pair).pacing_rate.unwrap());
	});
	info!(learned, min_pacing, ?time);
	// Measured at 0.99x the learned 2 MB/s and 154ms. Without the starvation callback,
	// non-app-limited keep-alive samples age the max-bw filter down to about 530 B/s, and the
	// burst takes 720ms.
	assert!(
		min_pacing * 10 >= learned * 9,
		"paced at {min_pacing} B/s after learning {learned} B/s, seed {SEED}"
	);
}

/// Uploads `total` bytes on a fresh stream from client to server, calling `on_step` after every
/// step, and returns how long it took.
fn upload(
	pair: &mut Pair,
	client_ch: ConnectionHandle,
	server_ch: ConnectionHandle,
	total: usize,
	mut on_step: impl FnMut(&mut Pair),
) -> Duration {
	const CHUNK: [u8; 10_000] = [0; 10_000];

	let start = pair.time;
	let s = pair
		.client_streams(client_ch)
		.open(Dir::Uni, Default::default())
		.unwrap();
	let mut unsent = total;
	let mut received = 0;
	let mut server_stream = None;
	loop {
		while unsent > 0 {
			match pair
				.client_send(client_ch, s)
				.try_write(&mut &CHUNK[..unsent.min(CHUNK.len())])
			{
				Poll::Ready(Ok(n)) => unsent -= n,
				Poll::Pending => break,
				Poll::Ready(Err(e)) => panic!("{e}"),
			}
			if unsent == 0 {
				pair.client_send(client_ch, s).finish().unwrap();
			}
		}

		if server_stream.is_none() {
			server_stream = pair.server_streams(server_ch).accept(Dir::Uni);
		}
		if let Some(stream) = server_stream {
			let mut recv = pair.server_recv(server_ch, stream);
			let mut chunks = recv.test_reader();
			while let Poll::Ready(Ok(Some(chunk))) = chunks.try_next(usize::MAX) {
				received += chunk.len();
			}
		}

		if received == total || !pair.step() {
			break;
		}
		on_step(pair);
	}
	assert_eq!(received, total);
	pair.time.saturating_duration_since(start)
}

#[test]
fn default_controller_supports_bandwidth_probing() {
	let factory = transport::Config::default().congestion;
	let controller = factory.build(congestion::Init::new(
		Instant::now(),
		INITIAL_MTU,
		Duration::from_millis(333),
	));
	assert!(controller.probes());
	assert!(controller.metrics().pacing_rate.is_some());
}

/// A local close owes the peer a CONNECTION_CLOSE until a transmit hands it over, and the peer it
/// reaches owes none back
#[test]
fn close_owed_until_transmitted() {
	let _guard = subscribe();
	let mut pair = Pair::default();
	let (client_ch, server_ch) = pair.connect();
	assert!(!pair.client_conn_mut(client_ch).owes_close());

	let now = pair.time;
	pair.client_conn_mut(client_ch).close(now, VarInt(42), String::new());
	assert!(pair.client_conn_mut(client_ch).owes_close());

	pair.drive_client();
	assert!(!pair.client_conn_mut(client_ch).owes_close());
	assert!(pair.client_conn_mut(client_ch).error().is_some());

	pair.drive();
	let server = pair.server_conn_mut(server_ch);
	assert!(server.is_closed());
	assert!(!server.owes_close());
}
