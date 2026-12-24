use std::sync::Arc;

use bytes::Bytes;

use super::*;
use crate::{
	Duration, Instant, TransportError, client,
	connection::{Conn, EndpointEventInner, Error, route::One, route::OnlyPath},
	endpoint::{self, Dial, Endpoint},
	frame::ApplicationClose,
	packet::SpaceId,
	transport,
};

fn handshake() -> State {
	State::new(Handshake {
		rem_cid_set: false,
		expected_token: Bytes::new(),
		client_hello: None,
		ack_heard: false,
	})
}

fn rank(state: &State) -> u8 {
	match state.phase() {
		Phase::Handshake(_) => 0,
		Phase::Established => 1,
		Phase::Closed { .. } => 2,
		Phase::Draining { .. } => 3,
		Phase::Drained => 4,
	}
}

/// Every sequence of transitions moves forward or stays, and reports finishing once
#[test]
fn phases_only_move_forward() {
	const DEPTH: u32 = 5;
	for sequence in 0..4usize.pow(DEPTH) {
		let mut state = handshake();
		let mut finished = 0;
		for step in 0..DEPTH {
			let before = rank(&state);
			match sequence / 4usize.pow(step) % 4 {
				0 => state.establish(),
				1 => state.close(TransportError::NO_ERROR(""), true),
				2 => state.start_draining(false),
				_ => finished += u32::from(state.drain()),
			}
			assert!(rank(&state) >= before, "step {step} of {sequence} moved back");
		}
		assert_eq!(finished, u32::from(state.is_drained()));
	}
}

fn with_connection(test: impl FnOnce(&mut Conn<One>)) {
	let key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
	let mut params = rcgen::CertificateParams::new(vec!["localhost".into()]).unwrap();
	params.serial_number = Some(1u64.into());
	let cert = params.self_signed(&key).unwrap();
	let mut roots = rustls::RootCertStore::empty();
	roots.add(cert.der().clone()).unwrap();
	let config = client::Config::with_root_certificates(Arc::new(roots)).unwrap();
	let mut endpoint = Endpoint::new(endpoint::Config::default(), true).unwrap();
	let dial = Dial {
		config: &config,
		remote: "[::1]:4433".parse().unwrap(),
		server_name: "localhost",
	};
	let (_, mut conn) = endpoint.connect(Instant::ZERO, dial).unwrap();
	test(conn.one());
}

fn finish(conn: &mut Conn<One>, err: Error) {
	let remote = conn.remote_address();
	let was_closed = conn.state.is_closed();
	conn.finish_packet(Instant::ZERO, OnlyPath, remote, Err(err), was_closed);
}

/// However a connection ends, and whatever happens to it afterwards, its endpoint hears so once
/// and the first reason stands
#[test]
fn drained_is_reported_once() {
	const ENDS: [fn(&mut Conn<One>); 5] = [
		|conn| conn.kill(Error::TimedOut),
		|conn| finish(conn, Error::Reset),
		|conn| finish(conn, TransportError::PROTOCOL_VIOLATION("").into()),
		|conn| finish(conn, Error::VersionMismatch),
		|conn| {
			conn.close(Instant::ZERO, 42u32.into(), "done".into());
			conn.handle_timeout(Instant::ZERO.saturating_add(Duration::from_secs(3600)));
		},
	];
	for first in ENDS {
		with_connection(|conn| {
			first(conn);
			let reason = conn.error().cloned();
			assert!(reason.is_some());
			conn.kill(Error::HandshakeTimeout);
			for end in ENDS {
				end(conn);
				assert!(conn.is_drained());
			}
			assert_eq!(conn.error().cloned(), reason);
			let drained = conn
				.endpoint_events
				.iter()
				.filter(|event| matches!(event, EndpointEventInner::Drained))
				.count();
			assert_eq!(drained, 1);
		});
	}
}

/// A closed connection repeats the close it began with, whatever goes wrong later
#[test]
fn closed_keeps_its_reason() {
	with_connection(|conn| {
		conn.close(Instant::ZERO, 42u32.into(), "done".into());
		finish(conn, TransportError::PROTOCOL_VIOLATION("").into());
		assert!(matches!(
			conn.state.phase(),
			Phase::Closed {
				reason: Close::Application(ApplicationClose { error_code, .. }),
				..
			} if *error_code == 42u32.into()
		));
	});
}

/// The handshake and the closing period end by this end's own timeouts
#[test]
fn local_timeouts_bound_the_handshake_and_the_close() {
	let handshake = Duration::from_secs(7);
	let idle = Duration::from_secs(5);
	let slow = |conn: &mut Conn<One>| {
		conn.config = Arc::new(transport::Config {
			handshake_timeout: handshake,
			idle_timeout: Some(idle),
			..transport::Config::default()
		});
		conn.paths[OnlyPath]
			.data
			.rtt
			.update(Duration::ZERO, Duration::from_secs(60));
	};

	with_connection(|conn| {
		slow(conn);
		conn.reset_idle_timeout(Instant::ZERO, SpaceId::Initial);
		assert_eq!(conn.poll_timeout(), Some(Instant::ZERO.saturating_add(handshake)));
		conn.close(Instant::ZERO, 0u32.into(), String::new());
		assert_eq!(conn.poll_timeout(), Some(Instant::ZERO.saturating_add(handshake)));
	});

	let established = |conn: &mut Conn<One>| {
		slow(conn);
		conn.streams.waits.connected();
		conn.state.establish();
	};
	with_connection(|conn| {
		established(conn);
		conn.close(Instant::ZERO, 0u32.into(), String::new());
		assert_eq!(conn.poll_timeout(), Some(Instant::ZERO.saturating_add(idle)));
	});
	with_connection(|conn| {
		established(conn);
		finish(
			conn,
			Error::ApplicationClosed(ApplicationClose {
				error_code: 0u32.into(),
				reason: String::new(),
			}),
		);
		assert_eq!(conn.poll_timeout(), Some(Instant::ZERO.saturating_add(idle)));
	});
}
