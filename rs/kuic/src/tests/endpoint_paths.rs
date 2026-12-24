//! An endpoint's records of the paths besides path 0: their connection IDs and reset tokens
//!
//! No connection opens another path yet, so these drive the endpoint through
//! [`Endpoint::handle_event`] as a connection that negotiated multipath would.

use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	net::SocketAddrV4,
	panic::{AssertUnwindSafe, catch_unwind},
};

use proptest::prelude::*;

use super::*;
use crate::{
	ResetToken,
	path::Id as PathId,
	shared::{
		ConnectionEvent, ConnectionEventInner, ConnectionId, EcnCodepoint, EndpointEvent, EndpointEventInner,
		OtherEvent, PathDatagram,
	},
};

/// The server a client endpoint dials
fn server() -> SocketAddr {
	SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4433)
}

/// Another address of the server, which a second path reaches
fn server_elsewhere() -> SocketAddr {
	SocketAddr::new(Ipv6Addr::LOCALHOST.into(), 4434)
}

/// A client endpoint issuing random connection IDs `len` bytes long
fn endpoint(len: usize) -> Endpoint {
	Endpoint::new(
		crate::endpoint::Config {
			cid_generator: Some(Arc::new(move || Box::new(RandomConnectionIdGenerator::new(len)))),
			..crate::endpoint::Config::default()
		},
		true,
	)
	.unwrap()
}

/// A connection `endpoint` dials to [`server`], whose path 0 holds one connection ID
fn dial(endpoint: &mut Endpoint) -> (ConnectionHandle, Connection) {
	let config = client_config();
	endpoint
		.connect(
			Instant::ZERO,
			Dial {
				config: &config,
				remote: server(),
				server_name: "localhost",
			},
		)
		.unwrap()
}

fn event(endpoint: &mut Endpoint, ch: ConnectionHandle, event: EndpointEventInner) -> Option<ConnectionEvent> {
	endpoint.handle_event(ch, EndpointEvent(event))
}

/// The connection IDs `endpoint` issues path `path` of `ch` when it asks for `n`
fn issue(endpoint: &mut Endpoint, ch: ConnectionHandle, path: PathId, n: u64) -> Vec<crate::shared::IssuedCid> {
	let issued = event(
		endpoint,
		ch,
		EndpointEventInner::NeedIdentifiers(path, Instant::ZERO, n),
	);
	identifiers(issued, path)
}

/// Connection IDs the endpoint issues a connection that closed meanwhile go unused and arm no
/// timer to retire them, which would wake the closing connection for nothing
#[test]
fn identifiers_for_a_closed_connection_arm_nothing() {
	let mut endpoint = Endpoint::new(
		crate::endpoint::Config {
			cid_generator: Some(Arc::new(|| {
				Box::new(*RandomConnectionIdGenerator::new(8).set_lifetime(Duration::from_millis(10)))
			})),
			..crate::endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let (ch, mut conn) = dial(&mut endpoint);
	conn.close(Instant::ZERO, 0u32.into(), String::new());
	let closing = conn.poll_timeout();
	let issued = event(
		&mut endpoint,
		ch,
		EndpointEventInner::NeedIdentifiers(PathId::ZERO, Instant::ZERO, 1),
	)
	.expect("the endpoint issued nothing");
	conn.handle_event(issued);
	assert_eq!(conn.poll_timeout(), closing);
}

/// The identifiers in `event`, which must be for `path`
fn identifiers(event: Option<ConnectionEvent>, path: PathId) -> Vec<crate::shared::IssuedCid> {
	let Some(ConnectionEvent(ConnectionEventInner::Other(event))) = event else {
		panic!("expected identifiers, got {event:?}");
	};
	let OtherEvent::NewIdentifiers(issued_for, ids, ..) = *event else {
		panic!("expected identifiers");
	};
	assert_eq!(issued_for, path);
	assert!(ids.iter().all(|id| id.path == path), "{ids:?} not all for {path:?}");
	ids
}

/// Which path of which connection `endpoint` hands a datagram from `remote` ending in `tail`,
/// whose first packet is a short header to `dst_cid`
fn route_datagram(
	endpoint: &mut Endpoint,
	remote: SocketAddr,
	dst_cid: &[u8],
	tail: &[u8],
) -> Option<(ConnectionHandle, PathId)> {
	let mut data = vec![0x40];
	data.extend_from_slice(dst_cid);
	data.resize(64, 0xaa);
	data.extend_from_slice(tail);
	let local_ip = Some(Ipv6Addr::LOCALHOST.into());
	let received = Received {
		remote,
		local_ip,
		ecn: None,
		data: data.as_slice().into(),
		arrival: None,
	};
	match endpoint.handle(Instant::ZERO, received, &mut Vec::new())? {
		DatagramEvent::ConnectionEvent(ch, ConnectionEvent(ConnectionEventInner::Datagram(datagram))) => {
			assert_eq!(datagram.first_decode.len(), data.len());
			Some((ch, PathId::ZERO))
		}
		DatagramEvent::ConnectionEvent(ch, ConnectionEvent(ConnectionEventInner::Other(event))) => {
			let OtherEvent::PathDatagram(datagram) = *event else {
				panic!("expected a datagram");
			};
			assert_ne!(datagram.path, PathId::ZERO, "path 0's datagram boxed");
			assert_eq!(datagram.datagram.local_ip, local_ip);
			assert_eq!(datagram.datagram.first_decode.len(), data.len());
			Some((ch, datagram.path))
		}
		// A stateless reset for a connection ID nothing holds
		DatagramEvent::Response(_) => None,
		DatagramEvent::NewConnection(_) => panic!("a client endpoint accepts nothing"),
	}
}

/// Where `endpoint` routes a datagram to `cid` from the server
fn route(endpoint: &mut Endpoint, cid: ConnectionId) -> Option<(ConnectionHandle, PathId)> {
	route_datagram(endpoint, server(), &cid, &[])
}

/// A destination no 8-byte connection ID in these tests is: random-looking, as a reset's is
const UNHELD: [u8; 8] = [0x5a; 8];

/// Where `endpoint` routes a stateless reset from `remote` to `dst_cid` ending in `token`, checking
/// that [`Endpoint::is_stateless_reset`] agrees
///
/// `dst_cid` must be no connection ID of the endpoint's, which would route first.
fn reset_to(
	endpoint: &mut Endpoint,
	remote: SocketAddr,
	dst_cid: &[u8],
	token: ResetToken,
) -> Option<(ConnectionHandle, PathId)> {
	let found = route_datagram(endpoint, remote, dst_cid, &token);
	let mut data = vec![0x40; 64];
	data.extend_from_slice(&token);
	assert_eq!(endpoint.is_stateless_reset(remote, &data), found.is_some());
	found
}

/// [`reset_to`] an 8-byte destination no connection holds
fn reset(endpoint: &mut Endpoint, remote: SocketAddr, token: ResetToken) -> Option<(ConnectionHandle, PathId)> {
	reset_to(endpoint, remote, &UNHELD, token)
}

fn token(n: u8) -> ResetToken {
	[n; crate::RESET_TOKEN_SIZE].into()
}

/// A path's connection IDs route its datagrams to it, boxed beside path 0's, and a flood of them
/// leaves nothing behind
#[test]
fn path_cids_route_to_their_path() {
	let _guard = subscribe();
	let mut endpoint = endpoint(8);
	let (ch, _conn) = dial(&mut endpoint);
	let zero = endpoint.path_cids(ch, PathId::ZERO);
	assert_eq!(zero.len(), 1);

	let ids = issue(&mut endpoint, ch, PathId(1), 3);
	assert_eq!(ids.iter().map(|id| id.sequence).collect::<Vec<_>>(), [0, 1, 2]);
	for id in &ids {
		assert_eq!(id.reset_token, ResetToken::new(endpoint.reset_key(), id.id));
		assert!(!zero.values().any(|&cid| cid == id.id));
	}
	assert_eq!(endpoint.known_cids(), 4);
	assert_eq!(endpoint.known_other_paths(), 1);

	// Path 0's sequence numbers are its own
	let more = issue(&mut endpoint, ch, PathId::ZERO, 1);
	assert_eq!(more[0].sequence, 1);

	for _ in 0..100 {
		for id in &ids {
			assert_eq!(route(&mut endpoint, id.id), Some((ch, PathId(1))));
		}
		assert_eq!(route(&mut endpoint, zero[&0]), Some((ch, PathId::ZERO)));
	}
	assert_eq!(endpoint.known_cids(), 5);
	assert_eq!(endpoint.incoming_buffer_bytes(), 0);
	endpoint.assert_routes();
}

/// A datagram is handled up to the `max_udp_payload_size` the endpoint advertises, on any path
#[test]
fn datagrams_over_the_advertised_size_are_dropped() {
	let _guard = subscribe();
	for max in [1200, crate::endpoint::Config::default().max_udp_payload_size, 9000] {
		let config = crate::endpoint::Config {
			max_udp_payload_size: max,
			..crate::endpoint::Config::default()
		};
		let mut endpoint = Endpoint::new(config, true).unwrap();
		let (ch, _conn) = dial(&mut endpoint);
		for path in [PathId::ZERO, PathId(1)] {
			let id = issue(&mut endpoint, ch, path, 1)[0].id;
			// `route_datagram` starts with 64 bytes
			let mut tail = vec![0; usize::from(max) - 64];
			assert_eq!(route_datagram(&mut endpoint, server(), &id, &tail), Some((ch, path)));
			tail.push(0);
			assert_eq!(route_datagram(&mut endpoint, server(), &id, &tail), None);
		}
	}
}

/// Connection IDs come from one space whichever path holds them: never one twice, and the space
/// fills, refusing new connections and then issuing no more, counting every path's
#[test]
fn cids_share_one_space_across_paths() {
	let _guard = subscribe();
	// One random byte: 256 IDs, so a fresh one often collides
	let mut endpoint = endpoint(1);
	let conns: Vec<_> = (0..4).map(|_| dial(&mut endpoint)).collect();
	let mut held: BTreeMap<ConnectionId, (ConnectionHandle, PathId)> = BTreeMap::new();
	for (ch, _) in &conns {
		held.insert(endpoint.path_cids(*ch, PathId::ZERO)[&0], (*ch, PathId::ZERO));
	}

	// Past three quarters held, by other paths' IDs, no connection starts
	let ch = conns[0].0;
	while endpoint.known_cids() <= 192 {
		let ids = issue(&mut endpoint, ch, PathId(1), 1);
		assert!(!ids.is_empty(), "issuance stopped at {} IDs", endpoint.known_cids());
		for id in ids {
			assert!(held.insert(id.id, (ch, PathId(1))).is_none(), "{} issued twice", id.id);
		}
	}
	let config = client_config();
	let dial = Dial {
		config: &config,
		remote: server(),
		server_name: "localhost",
	};
	assert_matches!(
		endpoint.connect(Instant::ZERO, dial),
		Err(crate::endpoint::ConnectError::CidsExhausted)
	);

	// Every path draws on the rest until seven eighths are held
	let mut path = 0;
	loop {
		let (ch, _) = conns[path % conns.len()];
		let id = PathId((path % 3) as u32);
		path += 1;
		let ids = issue(&mut endpoint, ch, id, 2);
		if ids.is_empty() {
			break;
		}
		for issued in ids {
			assert!(held.insert(issued.id, (ch, id)).is_none(), "{} issued twice", issued.id);
		}
	}
	assert_eq!(held.len(), 225);
	assert_eq!(endpoint.known_cids(), 225);
	for (&cid, &owner) in &held {
		assert_eq!(route(&mut endpoint, cid), Some(owner));
	}
	endpoint.assert_routes();
}

/// Each path's reset token matches resets to that path alone, from its address alone, until it
/// is replaced or its path retires
#[test]
fn reset_tokens_match_their_path() {
	let _guard = subscribe();
	let mut endpoint = endpoint(8);
	let (ch, _conn) = dial(&mut endpoint);
	let token_event = |path, remote, token| EndpointEventInner::ResetToken(path, remote, token);

	event(&mut endpoint, ch, token_event(PathId::ZERO, server(), token(0)));
	event(&mut endpoint, ch, token_event(PathId(1), server(), token(1)));
	event(&mut endpoint, ch, token_event(PathId(2), server_elsewhere(), token(2)));
	assert_eq!(reset(&mut endpoint, server(), token(0)), Some((ch, PathId::ZERO)));
	assert_eq!(reset(&mut endpoint, server(), token(1)), Some((ch, PathId(1))));
	assert_eq!(
		reset(&mut endpoint, server_elsewhere(), token(2)),
		Some((ch, PathId(2)))
	);
	assert_eq!(reset(&mut endpoint, server(), token(2)), None);
	assert_eq!(endpoint.known_reset_tokens(), 3);
	assert_eq!(endpoint.known_other_paths(), 2);

	// Replaced, the old token no longer matches
	event(&mut endpoint, ch, token_event(PathId(1), server_elsewhere(), token(3)));
	assert_eq!(reset(&mut endpoint, server(), token(1)), None);
	assert_eq!(
		reset(&mut endpoint, server_elsewhere(), token(3)),
		Some((ch, PathId(1)))
	);
	assert_eq!(endpoint.known_reset_tokens(), 3);

	// Retired, neither does the path's
	event(&mut endpoint, ch, EndpointEventInner::RetirePath(PathId(1)));
	assert_eq!(reset(&mut endpoint, server_elsewhere(), token(3)), None);
	assert_eq!(
		reset(&mut endpoint, server_elsewhere(), token(2)),
		Some((ch, PathId(2)))
	);
	assert_eq!(endpoint.known_reset_tokens(), 2);
	assert_eq!(endpoint.known_other_paths(), 1);
	endpoint.assert_routes();
}

/// A token two paths share from one address matches the one that registered it last, and the
/// other replacing or dropping its own leaves it matched
#[test]
fn duplicate_reset_token_keeps_its_last_owner() {
	let _guard = subscribe();
	let mut endpoint = endpoint(8);
	let (a, _a) = dial(&mut endpoint);
	let (b, _b) = dial(&mut endpoint);
	let token_event = |path, token| EndpointEventInner::ResetToken(path, server(), token);

	// Two paths of one connection
	event(&mut endpoint, a, token_event(PathId::ZERO, token(0)));
	event(&mut endpoint, a, token_event(PathId(1), token(0)));
	assert_eq!(reset(&mut endpoint, server(), token(0)), Some((a, PathId(1))));
	event(&mut endpoint, a, token_event(PathId::ZERO, token(1)));
	assert_eq!(reset(&mut endpoint, server(), token(0)), Some((a, PathId(1))));
	assert_eq!(reset(&mut endpoint, server(), token(1)), Some((a, PathId::ZERO)));
	endpoint.assert_routes();

	// Two connections
	event(&mut endpoint, b, token_event(PathId::ZERO, token(1)));
	assert_eq!(reset(&mut endpoint, server(), token(1)), Some((b, PathId::ZERO)));
	event(&mut endpoint, a, EndpointEventInner::Drained);
	assert_eq!(reset(&mut endpoint, server(), token(0)), None);
	assert_eq!(reset(&mut endpoint, server(), token(1)), Some((b, PathId::ZERO)));
	endpoint.assert_routes();
	event(&mut endpoint, b, EndpointEventInner::Drained);
	assert_eq!(endpoint.known_reset_tokens(), 0);
}

/// Retiring a connection ID or a path stops its routes, and a late retirement for a retired path
/// brings back nothing
#[test]
fn retiring_stops_routes() {
	let _guard = subscribe();
	let mut endpoint = endpoint(8);
	let (ch, _conn) = dial(&mut endpoint);
	let zero = endpoint.path_cids(ch, PathId::ZERO)[&0];
	let one = issue(&mut endpoint, ch, PathId(1), 3);
	let two = issue(&mut endpoint, ch, PathId(2), 2);
	let retire = |path, sequence, more| EndpointEventInner::RetireConnectionId(path, Instant::ZERO, sequence, more);

	// One ID, replaced with the next sequence number
	let more = identifiers(event(&mut endpoint, ch, retire(PathId(1), 0, true)), PathId(1));
	assert_eq!(more.len(), 1);
	assert_eq!(more[0].sequence, 3);
	assert_eq!(route(&mut endpoint, one[0].id), None);
	assert_eq!(route(&mut endpoint, more[0].id), Some((ch, PathId(1))));
	// Retired already, or never issued: nothing to do
	assert!(event(&mut endpoint, ch, retire(PathId(1), 0, true)).is_none());
	assert!(event(&mut endpoint, ch, retire(PathId(5), 0, true)).is_none());
	assert_eq!(endpoint.known_other_paths(), 2);
	assert_eq!(endpoint.known_cids(), 6);

	// A whole path
	event(&mut endpoint, ch, EndpointEventInner::RetirePath(PathId(1)));
	for id in one.iter().chain(&more) {
		assert_eq!(route(&mut endpoint, id.id), None);
	}
	assert!(event(&mut endpoint, ch, retire(PathId(1), 1, true)).is_none());
	event(&mut endpoint, ch, EndpointEventInner::RetirePath(PathId(1)));
	assert_eq!(endpoint.known_other_paths(), 1);
	assert_eq!(endpoint.known_cids(), 3);
	assert_eq!(route(&mut endpoint, two[1].id), Some((ch, PathId(2))));
	event(&mut endpoint, ch, EndpointEventInner::RetirePath(PathId(2)));
	assert_eq!(endpoint.known_other_paths(), 0);

	// Path 0 too, which leaves the connection known until it drains
	assert_eq!(route(&mut endpoint, zero), Some((ch, PathId::ZERO)));
	event(&mut endpoint, ch, EndpointEventInner::RetirePath(PathId::ZERO));
	assert_eq!(route(&mut endpoint, zero), None);
	assert_eq!(endpoint.known_cids(), 0);
	assert_eq!(endpoint.open_connections(), 1);
	endpoint.assert_routes();
}

/// A drained connection leaves no route on any path, so the next connection given its handle
/// inherits none
#[test]
fn drained_connection_leaves_no_records() {
	let _guard = subscribe();
	let mut endpoint = endpoint(8);
	let mut owned = HashMap::new();
	let conns: Vec<_> = (0..2).map(|_| dial(&mut endpoint)).collect();
	for (i, (ch, _)) in conns.iter().enumerate() {
		owned.insert(endpoint.path_cids(*ch, PathId::ZERO)[&0], *ch);
		for path in [PathId::ZERO, PathId(1), PathId(2)] {
			for id in issue(&mut endpoint, *ch, path, 2) {
				owned.insert(id.id, *ch);
			}
			let tail = token(10 * i as u8 + path.0 as u8);
			event(&mut endpoint, *ch, EndpointEventInner::ResetToken(path, server(), tail));
		}
	}
	assert_eq!(endpoint.known_reset_tokens(), 6);

	let (gone, _) = conns[0];
	event(&mut endpoint, gone, EndpointEventInner::Drained);
	let (again, _again) = dial(&mut endpoint);
	assert_eq!(again, gone, "the slab reuses the drained handle");
	for (&cid, &ch) in &owned {
		let found = route(&mut endpoint, cid);
		match ch == gone {
			true => assert_eq!(found, None),
			false => assert_eq!(found.map(|(ch, _)| ch), Some(ch)),
		}
	}
	for path in 0..3 {
		assert_eq!(reset(&mut endpoint, server(), token(path)), None);
	}
	assert_eq!(endpoint.known_reset_tokens(), 3);
	endpoint.assert_routes();

	event(&mut endpoint, again, EndpointEventInner::Drained);
	event(&mut endpoint, conns[1].0, EndpointEventInner::Drained);
	assert_eq!(endpoint.known_cids(), 0);
	assert_eq!(endpoint.known_reset_tokens(), 0);
	assert_eq!(endpoint.known_other_paths(), 0);
	assert_eq!(endpoint.open_connections(), 0);
}

/// An event for a drained handle fails before it changes anything, on every path, so the next
/// connection given that handle inherits nothing
#[test]
fn drained_handle_fails_before_any_change() {
	let _guard = subscribe();
	let mut endpoint = endpoint(8);
	let (live, _live) = dial(&mut endpoint);
	issue(&mut endpoint, live, PathId(1), 2);
	let (gone, _gone) = dial(&mut endpoint);
	event(&mut endpoint, gone, EndpointEventInner::Drained);
	let held = |endpoint: &Endpoint| {
		(
			endpoint.known_cids(),
			endpoint.known_reset_tokens(),
			endpoint.known_other_paths(),
		)
	};
	let before = held(&endpoint);
	for path in [PathId::ZERO, PathId(1)] {
		for late in [
			EndpointEventInner::NeedIdentifiers(path, Instant::ZERO, 0),
			EndpointEventInner::NeedIdentifiers(path, Instant::ZERO, 1),
			EndpointEventInner::ResetToken(path, server(), token(9)),
			EndpointEventInner::ForgetResetToken(path),
			EndpointEventInner::RetireConnectionId(path, Instant::ZERO, 0, true),
			EndpointEventInner::RetirePath(path),
		] {
			let result = catch_unwind(AssertUnwindSafe(|| {
				endpoint.handle_event(gone, EndpointEvent(late.clone()))
			}));
			assert!(result.is_err(), "{late:?} for a drained handle");
			assert_eq!(held(&endpoint), before, "{late:?} left a record");
			endpoint.assert_routes();
		}
	}
	let (again, _again) = dial(&mut endpoint);
	assert_eq!(again, gone, "the slab reuses the drained handle");
	assert!(endpoint.path_cids(again, PathId(1)).is_empty());
	endpoint.assert_routes();
}

/// A client and a server whose connection IDs are `len` random bytes, the server advertising a
/// preferred address when `preferred`
fn server_pair(len: usize, preferred: bool) -> Pair {
	let mut config = server_config();
	if preferred {
		config.preferred_address_v4 = Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4434));
	}
	let server = Endpoint::new(
		crate::endpoint::Config {
			server: Some(config),
			cid_generator: Some(Arc::new(move || Box::new(RandomConnectionIdGenerator::new(len)))),
			..crate::endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let client = Endpoint::new(crate::endpoint::Config::default(), true).unwrap();
	Pair::new_from_endpoint(client, server)
}

/// Another path's IDs count toward a server's exhaustion: past three quarters held, an attempt
/// already waiting is refused, and a new one's Initial is dropped unanswered
#[test]
fn other_paths_exhaust_the_server() {
	let _guard = subscribe();
	let mut pair = server_pair(1, false);
	let (_, server_ch) = pair.connect();
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
	pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let incoming = pair.server.pop_waiting_incoming();

	while pair.server.known_cids() <= 192 {
		assert!(!issue(&mut pair.server.endpoint, server_ch, PathId(1), 1).is_empty());
	}
	let now = pair.time;
	assert_matches!(
		pair.server.try_accept(incoming, now),
		Err(ConnectionError::CidsExhausted)
	);
	assert_matches!(pair.server.assert_accept_error(), ConnectionError::CidsExhausted);
	pair.drive();

	let late = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	pair.server.assert_no_accept();
	assert!(pair.client.inbound.is_empty());
	assert!(pair.client_conn_mut(late).is_handshaking());
	pair.server.assert_routes();
}

/// An attempt's IDs, its preferred address's among them, and another path's IDs drawn before and
/// while it is accepted never coincide, in a space where fresh IDs often collide
#[test]
fn accepts_and_other_paths_never_share_an_id() {
	let _guard = subscribe();
	let mut pair = server_pair(1, true);
	let (_, server_ch) = pair.connect();
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
	let client_ch = pair.begin_connect(client_config());
	pair.drive_client();
	pair.drive_server();
	let incoming = pair.server.pop_waiting_incoming();

	let mut other = BTreeSet::new();
	let mut fill = |pair: &mut Pair, until: usize| {
		while pair.server.known_cids() < until {
			let ids = issue(&mut pair.server.endpoint, server_ch, PathId(1), 1);
			assert!(!ids.is_empty(), "issuance stopped at {} IDs", pair.server.known_cids());
			for id in ids {
				assert!(other.insert(id.id), "{} issued twice", id.id);
			}
		}
	};
	fill(&mut pair, 140);
	let now = pair.time;
	let accepting = pair.server.start_split_accept(incoming, now);
	pair.server.assert_routes();
	fill(&mut pair, 190);
	pair.server.assert_routes();
	let accepted = pair.server.finish_split_accept(accepting);
	pair.server.assert_routes();
	let own = pair.server.path_cids(accepted, PathId::ZERO);
	assert_eq!(own.len(), 2, "its own and its preferred address's");
	assert!(own.values().all(|cid| !other.contains(cid)));
	for &cid in &other {
		assert_eq!(route(&mut pair.server.endpoint, cid), Some((server_ch, PathId(1))));
	}

	// The handshake completes, path 0 drawing on what is left
	pair.drive();
	pair.finish_connect(client_ch, accepted);
	pair.server.assert_routes();
}

/// Eight-byte IDs counting through the first byte's `2^bits` values, so every one is drawn in
/// turn and a peer can pick one as its Initial ID
struct Counting {
	next: u8,
	bits: u32,
}

impl ConnectionIdGenerator for Counting {
	fn generate_cid(&mut self) -> ConnectionId {
		let cid = ConnectionId::new(&[self.next, 0, 0, 0, 0, 0, 0, 0]);
		self.next = self.next.wrapping_add(1) & ((1u16 << self.bits) - 1) as u8;
		cid
	}
	fn cid_len(&self) -> usize {
		8
	}
	fn cid_lifetime(&self) -> Option<Duration> {
		None
	}
	fn entropy_bits(&self) -> u32 {
		self.bits
	}
}

/// A pair whose server draws IDs from [`Counting`] over `bits` bits
fn counting_pair(bits: u32) -> Pair {
	let server = Endpoint::new(
		crate::endpoint::Config {
			server: Some(server_config()),
			cid_generator: Some(Arc::new(move || Box::new(Counting { next: 0, bits }))),
			..crate::endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let client = Endpoint::new(crate::endpoint::Config::default(), true).unwrap();
	Pair::new_from_endpoint(client, server)
}

/// Starts a connection whose Initial ID is `initial`, which the server leaves waiting
fn wait_with_initial_id(pair: &mut Pair, initial: ConnectionId) -> ConnectionHandle {
	let mut config = client_config();
	config.initial_dst_cid_provider = Arc::new(move || initial);
	pair.server.handle_incoming = Box::new(|_| IncomingConnectionBehavior::Wait);
	let ch = pair.begin_connect(config);
	pair.drive_client();
	pair.drive_server();
	ch
}

/// A peer's Initial ID is its own pick, not this end's: attempts whose Initial IDs cover a 2-bit
/// generator's whole space neither exhaust it nor block an accept, and an ID the accepted
/// connection then draws that equals one of them routes to that connection and drains cleanly
#[test]
fn peer_initial_ids_take_none_of_the_space() {
	let _guard = subscribe();
	let mut pair = counting_pair(2);
	for b in 0..4 {
		wait_with_initial_id(&mut pair, ConnectionId::new(&[b, 0, 0, 0, 0, 0, 0, 0]));
	}
	let mut waiting = mem::take(&mut pair.server.waiting_incoming);
	assert_eq!(waiting.len(), 4);
	let now = pair.time;
	let accepted = pair.server.try_accept(waiting.pop().unwrap(), now).unwrap();
	pair.server.assert_accept();

	// The first ID counted, which the first attempt's Initials are routed by too
	let collided = ConnectionId::new(&[0, 0, 0, 0, 0, 0, 0, 0]);
	assert!(
		pair.server
			.path_cids(accepted, PathId::ZERO)
			.values()
			.any(|&cid| cid == collided)
	);
	assert_eq!(
		route(&mut pair.server.endpoint, collided),
		Some((accepted, PathId::ZERO))
	);
	for incoming in waiting {
		pair.server.endpoint.ignore(incoming);
	}
	assert_eq!(
		route(&mut pair.server.endpoint, collided),
		Some((accepted, PathId::ZERO))
	);
	assert_eq!(pair.server.known_connections(), 1);

	event(&mut pair.server.endpoint, accepted, EndpointEventInner::Drained);
	assert_eq!(pair.server.known_connections(), 0);
	assert_eq!(pair.server.known_cids(), 0);
}

/// A server connection retiring path 0 keeps its other paths, and its drain leaves nothing,
/// its handshake's Initial ID included
#[test]
fn server_retires_path_zero_then_drains() {
	let _guard = subscribe();
	let mut pair = server_pair(8, false);
	let (_, ch) = pair.connect();
	let server = &mut pair.server.endpoint;
	let one = issue(server, ch, PathId(1), 2);
	let client = pair.client.addr;
	event(server, ch, EndpointEventInner::ResetToken(PathId(1), client, token(1)));
	let zero = server.path_cids(ch, PathId::ZERO);
	assert!(!zero.is_empty());

	event(server, ch, EndpointEventInner::RetirePath(PathId::ZERO));
	for &cid in zero.values() {
		assert_eq!(route(server, cid), None);
	}
	for id in &one {
		assert_eq!(route(server, id.id), Some((ch, PathId(1))));
	}
	assert_eq!(server.known_reset_tokens(), 1);
	assert_eq!(server.known_connections(), 1);

	event(server, ch, EndpointEventInner::Drained);
	assert_eq!(server.known_connections(), 0);
	assert_eq!(server.known_cids(), 0);
	assert_eq!(server.known_reset_tokens(), 0);
	assert_eq!(server.known_other_paths(), 0);
}

/// A long-header packet of type `ty` (0 Initial, 2 Handshake) to `dst_cid`, `len` bytes long
fn long_header(ty: u8, dst_cid: &[u8], len: usize) -> Vec<u8> {
	let mut packet = vec![0xc0 | (ty << 4)];
	packet.extend_from_slice(&Version::V1.wire().to_be_bytes());
	packet.push(dst_cid.len() as u8);
	packet.extend_from_slice(dst_cid);
	packet.extend_from_slice(&[4, 1, 2, 3, 4]);
	if ty == 0 {
		// An empty token
		packet.push(0);
	}
	let remaining = len - packet.len() - 2;
	packet.extend_from_slice(&(0x4000 | remaining as u16).to_be_bytes());
	packet.resize(len, 0xaa);
	packet
}

/// A datagram to another path's ID reaches that path whole, coalesced packets and the socket's
/// metadata included, and an Initial to it starts no connection
#[test]
fn path_datagram_keeps_every_packet_and_its_metadata() {
	let _guard = subscribe();
	let mut endpoint = Endpoint::new(
		crate::endpoint::Config {
			server: Some(dialing_server_config()),
			cid_generator: Some(Arc::new(|| Box::new(RandomConnectionIdGenerator::new(8)))),
			..crate::endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let (ch, _conn) = dial(&mut endpoint);
	let cid = issue(&mut endpoint, ch, PathId(2), 1)[0].id;
	let remote = server_elsewhere();
	let local_ip = Some(Ipv4Addr::LOCALHOST.into());
	let now = Instant::ZERO.saturating_add(Duration::from_millis(7));
	let arrival = Some(Instant::ZERO.saturating_add(Duration::from_millis(5)));

	let mut coalesced = long_header(2, &cid, 121);
	let mut short = vec![0x40];
	short.extend_from_slice(&cid);
	short.resize(59, 0xbb);
	coalesced.extend_from_slice(&short);
	for (data, first) in [(coalesced, 121), (long_header(0, &cid, 1200), 1200)] {
		let received = Received {
			remote,
			local_ip,
			ecn: Some(EcnCodepoint::Ce),
			data: data.as_slice().into(),
			arrival,
		};
		let Some(DatagramEvent::ConnectionEvent(got, ConnectionEvent(ConnectionEventInner::Other(event)))) =
			endpoint.handle(now, received, &mut Vec::new())
		else {
			panic!("expected a path's datagram");
		};
		let OtherEvent::PathDatagram(PathDatagram { path, datagram }) = *event else {
			panic!("expected a path's datagram");
		};
		assert_eq!((got, path, datagram.local_ip), (ch, PathId(2), local_ip));
		assert_eq!((datagram.now, datagram.arrival), (now, arrival));
		assert_eq!((datagram.remote, datagram.ecn), (remote, Some(EcnCodepoint::Ce)));
		assert_eq!(datagram.first_decode.len(), first);
		assert_eq!(
			datagram.remaining.as_deref(),
			(first < data.len()).then(|| &data[first..])
		);
	}
	assert_eq!(endpoint.incoming_buffer_bytes(), 0);
	endpoint.assert_routes();
}

/// A generator whose IDs differ in two random bits stops issuing once its space is held, rather
/// than searching forever for a free ID
#[test]
fn tiny_cid_space_stops_issuing() {
	struct TwoBits(RandomConnectionIdGenerator);
	impl ConnectionIdGenerator for TwoBits {
		fn generate_cid(&mut self) -> ConnectionId {
			let mut bytes = [0u8; 8];
			bytes[0] = self.0.generate_cid()[0] & 0b11;
			ConnectionId::new(&bytes)
		}
		fn cid_len(&self) -> usize {
			8
		}
		fn cid_lifetime(&self) -> Option<Duration> {
			None
		}
		fn entropy_bits(&self) -> u32 {
			2
		}
	}

	let _guard = subscribe();
	let mut endpoint = Endpoint::new(
		crate::endpoint::Config {
			cid_generator: Some(Arc::new(|| Box::new(TwoBits(RandomConnectionIdGenerator::new(1))))),
			..crate::endpoint::Config::default()
		},
		true,
	)
	.unwrap();
	let config = client_config();
	let mut conns = Vec::new();
	loop {
		let dial = Dial {
			config: &config,
			remote: server(),
			server_name: "localhost",
		};
		match endpoint.connect(Instant::ZERO, dial) {
			Ok(dialed) => conns.push(dialed),
			Err(crate::endpoint::ConnectError::CidsExhausted) => break,
			Err(e) => panic!("{e}"),
		}
	}
	assert_eq!(conns.len(), 4);
	let ch = conns[0].0;
	for path in [PathId::ZERO, PathId(1)] {
		assert!(issue(&mut endpoint, ch, path, 1).is_empty());
	}
	endpoint.assert_routes();
}

/// What a connection that negotiated multipath could ask of its endpoint
#[derive(Debug, Clone)]
enum Op {
	Dial,
	Issue {
		conn: usize,
		path: u32,
		n: u64,
	},
	RetireCid {
		conn: usize,
		path: u32,
		sequence: u64,
		more: bool,
	},
	Token {
		conn: usize,
		path: u32,
		remote: bool,
		token: u8,
	},
	/// The path lets go of its reset token, as abandoning it does, keeping its connection IDs
	ForgetToken {
		conn: usize,
		path: u32,
	},
	RetirePath {
		conn: usize,
		path: u32,
	},
	Drain {
		conn: usize,
	},
}

fn op() -> impl Strategy<Value = Op> {
	// Few connections, paths, and tokens, so ops collide on them
	let conn = 0usize..3;
	let path = 0u32..4;
	prop_oneof![
		1 => Just(Op::Dial),
		4 => (conn.clone(), path.clone(), 0u64..4).prop_map(|(conn, path, n)| Op::Issue { conn, path, n }),
		3 => (conn.clone(), path.clone(), 0u64..8, any::<bool>())
			.prop_map(|(conn, path, sequence, more)| Op::RetireCid { conn, path, sequence, more }),
		3 => (conn.clone(), path.clone(), any::<bool>(), 0u8..3)
			.prop_map(|(conn, path, remote, token)| Op::Token { conn, path, remote, token }),
		1 => (conn.clone(), path.clone()).prop_map(|(conn, path)| Op::ForgetToken { conn, path }),
		1 => (conn.clone(), path).prop_map(|(conn, path)| Op::RetirePath { conn, path }),
		1 => conn.prop_map(|conn| Op::Drain { conn }),
	]
}

/// What the endpoint should hold for one path of a live connection
#[derive(Debug, Default)]
struct PathModel {
	cids: BTreeMap<u64, ConnectionId>,
	next: u64,
	token: Option<(SocketAddr, ResetToken)>,
	/// Whether the endpoint keeps a record of it: from its first ID or token until it retires
	recorded: bool,
	retired: bool,
}

/// The connections an [`Op`] sequence leaves live, and what each path of them holds
#[derive(Default)]
struct Model {
	conns: Vec<(ConnectionHandle, Connection, HashMap<u32, PathModel>)>,
	/// Each connection ID ever issued, which routes to the path holding it now, if any
	issued: BTreeSet<ConnectionId>,
	/// The path that last registered each reset token from each address
	last: HashMap<(SocketAddr, ResetToken), (ConnectionHandle, PathId)>,
}

impl Model {
	fn apply(&mut self, endpoint: &mut Endpoint, op: Op) {
		let conn = match op {
			Op::Dial => {
				let config = client_config();
				let dial = Dial {
					config: &config,
					remote: server(),
					server_name: "localhost",
				};
				let (ch, conn) = match endpoint.connect(Instant::ZERO, dial) {
					Ok(dialed) => dialed,
					// Three quarters of a one-byte space are held
					Err(crate::endpoint::ConnectError::CidsExhausted) => return,
					Err(e) => panic!("{e}"),
				};
				let mut paths = HashMap::new();
				let zero = PathModel {
					cids: endpoint.path_cids(ch, PathId::ZERO).into_iter().collect(),
					next: 1,
					..PathModel::default()
				};
				self.issued.extend(zero.cids.values());
				paths.insert(0, zero);
				self.conns.push((ch, conn, paths));
				return;
			}
			Op::Issue { conn, .. }
			| Op::RetireCid { conn, .. }
			| Op::Token { conn, .. }
			| Op::ForgetToken { conn, .. }
			| Op::RetirePath { conn, .. }
			| Op::Drain { conn } => conn,
		};
		if self.conns.is_empty() {
			return;
		}
		let index = conn % self.conns.len();
		let (ch, _, paths) = &mut self.conns[index];
		let ch = *ch;
		match op {
			Op::Dial => unreachable!(),
			Op::Issue { path, n, .. } => {
				let model = paths.entry(path).or_default();
				// A connection names a path in no event after retiring it
				if model.retired {
					return;
				}
				for id in issue(endpoint, ch, PathId(path), n) {
					assert_eq!(id.sequence, model.next);
					model.next += 1;
					model.cids.insert(id.sequence, id.id);
					model.recorded = true;
					self.issued.insert(id.id);
				}
			}
			Op::RetireCid {
				path, sequence, more, ..
			} => {
				let model = paths.entry(path).or_default();
				let answer = event(
					endpoint,
					ch,
					EndpointEventInner::RetireConnectionId(PathId(path), Instant::ZERO, sequence, more),
				);
				match model.cids.remove(&sequence) {
					Some(_) if more => {
						for id in identifiers(answer, PathId(path)) {
							assert_eq!(id.sequence, model.next);
							model.next += 1;
							model.cids.insert(id.sequence, id.id);
							self.issued.insert(id.id);
						}
					}
					_ => assert!(answer.is_none(), "{answer:?}"),
				}
			}
			Op::Token {
				path, remote, token: n, ..
			} => {
				let model = paths.entry(path).or_default();
				if model.retired {
					return;
				}
				let remote = match remote {
					true => server_elsewhere(),
					false => server(),
				};
				event(
					endpoint,
					ch,
					EndpointEventInner::ResetToken(PathId(path), remote, token(n)),
				);
				model.token = Some((remote, token(n)));
				model.recorded = true;
				self.last.insert((remote, token(n)), (ch, PathId(path)));
			}
			Op::ForgetToken { path, .. } => {
				let model = paths.entry(path).or_default();
				if model.retired {
					return;
				}
				event(endpoint, ch, EndpointEventInner::ForgetResetToken(PathId(path)));
				model.token = None;
			}
			Op::RetirePath { path, .. } => {
				let model = paths.entry(path).or_default();
				event(endpoint, ch, EndpointEventInner::RetirePath(PathId(path)));
				model.cids.clear();
				model.token = None;
				model.recorded = false;
				model.retired = true;
			}
			Op::Drain { .. } => {
				event(endpoint, ch, EndpointEventInner::Drained);
				self.conns.swap_remove(index);
			}
		}
	}

	/// Check every route `endpoint` holds against the model
	fn check(&self, endpoint: &mut Endpoint) {
		endpoint.assert_routes();
		let mut live = HashMap::new();
		let mut tokens: HashMap<_, Vec<_>> = HashMap::new();
		let mut other_paths = 0;
		for (ch, _, paths) in &self.conns {
			for (&path, model) in paths {
				let path = PathId(path);
				other_paths += usize::from(path != PathId::ZERO && model.recorded);
				for &cid in model.cids.values() {
					live.insert(cid, (*ch, path));
				}
				if let Some(token) = model.token {
					tokens.entry(token).or_default().push((*ch, path));
				}
			}
		}
		assert_eq!(endpoint.known_cids(), live.len());
		assert_eq!(endpoint.known_other_paths(), other_paths);
		for &cid in &self.issued {
			assert_eq!(route(endpoint, cid), live.get(&cid).copied(), "{cid}");
		}
		// With one-byte IDs, a destination none holds; at most seven eighths are held
		let unheld = match self.issued.first().map(|cid| cid.len()) {
			Some(1) => (0..=u8::MAX)
				.map(|b| ConnectionId::new(&[b]))
				.find(|cid| !live.contains_key(cid))
				.unwrap(),
			_ => ConnectionId::new(&UNHELD),
		};
		for remote in [server(), server_elsewhere()] {
			for n in 0..3 {
				let found = reset_to(endpoint, remote, &unheld, token(n));
				let holders = tokens.get(&(remote, token(n)));
				// The path that registered it last, while it holds it, and no other: once it lets
				// go, an earlier holder does not get it back
				let expected = self
					.last
					.get(&(remote, token(n)))
					.filter(|last| holders.is_some_and(|holders| holders.contains(last)))
					.copied();
				assert_eq!(found, expected, "{remote} token {n}");
			}
		}
	}

	fn drain(mut self, endpoint: &mut Endpoint) {
		for (ch, _, _) in self.conns.drain(..) {
			event(endpoint, ch, EndpointEventInner::Drained);
		}
		self.check(endpoint);
		assert_eq!(endpoint.known_cids(), 0);
		assert_eq!(endpoint.known_reset_tokens(), 0);
		assert_eq!(endpoint.known_other_paths(), 0);
		assert_eq!(endpoint.open_connections(), 0);
	}
}

proptest! {
	#![proptest_config(ProptestConfig::with_cases(256))]

	/// Any sequence of what connections ask leaves the routes exactly what their paths hold, and
	/// draining them leaves none: with one-byte IDs, while fresh ones collide and the space fills
	#[test]
	fn routes_follow_records(len in prop_oneof![Just(1usize), Just(8)], ops in proptest::collection::vec(op(), 1..80)) {
		let _guard = subscribe();
		let mut endpoint = endpoint(len);
		let mut model = Model::default();
		for op in ops {
			model.apply(&mut endpoint, op);
			model.check(&mut endpoint);
		}
		model.drain(&mut endpoint);
	}
}
