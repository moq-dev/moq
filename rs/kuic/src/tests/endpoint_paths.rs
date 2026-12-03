//! An endpoint's records of the paths besides path 0: their connection IDs and reset tokens
//!
//! No connection opens another path yet, so these drive the endpoint through
//! [`Endpoint::handle_event`] as a connection that negotiated multipath would.

use std::collections::{BTreeMap, HashMap};

use proptest::prelude::*;

use super::*;
use crate::{
	ResetToken,
	path::Id as PathId,
	shared::{ConnectionEvent, ConnectionEventInner, ConnectionId, EndpointEvent, EndpointEventInner, OtherEvent},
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

/// The identifiers in `event`, which must be for `path`
fn identifiers(event: Option<ConnectionEvent>, path: PathId) -> Vec<crate::shared::IssuedCid> {
	let Some(ConnectionEvent(ConnectionEventInner::Other(event))) = event else {
		panic!("expected identifiers, got {event:?}");
	};
	let OtherEvent::NewIdentifiers(issued_for, ids, _) = *event else {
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
			assert_eq!(datagram.local_ip, local_ip);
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

/// Where `endpoint` routes a stateless reset from `remote` ending in `token`, checking that
/// [`Endpoint::is_stateless_reset`] agrees
fn reset(endpoint: &mut Endpoint, remote: SocketAddr, token: ResetToken) -> Option<(ConnectionHandle, PathId)> {
	// Random-looking, as a reset's is: no connection ID of the endpoint's, which would route first
	let found = route_datagram(endpoint, remote, &[0x5a; 8], &token);
	let mut data = vec![0x40; 64];
	data.extend_from_slice(&token);
	assert_eq!(endpoint.is_stateless_reset(remote, &data), found.is_some());
	found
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
		for id in issue(&mut endpoint, ch, PathId(1), 1) {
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

/// Retiring a connection ID or a path stops its routes, and late events for a retired path
/// bring back nothing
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
	/// Each connection ID ever issued: a retired one must route nowhere
	issued: Vec<ConnectionId>,
	/// The path that last registered each reset token from each address
	last: HashMap<(SocketAddr, ResetToken), (ConnectionHandle, PathId)>,
}

impl Model {
	fn apply(&mut self, endpoint: &mut Endpoint, op: Op) {
		let conn = match op {
			Op::Dial => {
				let (ch, conn) = dial(endpoint);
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
					self.issued.push(id.id);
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
							self.issued.push(id.id);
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
		for remote in [server(), server_elsewhere()] {
			for n in 0..3 {
				let found = reset(endpoint, remote, token(n));
				let holders = tokens.get(&(remote, token(n)));
				// Only a path that still holds a token matches it
				if let Some(found) = found {
					assert!(
						holders.is_some_and(|holders| holders.contains(&found)),
						"stale match {found:?}"
					);
				}
				// and the one that registered it last does, while it holds it
				if let Some(last) = self.last.get(&(remote, token(n)))
					&& holders.is_some_and(|holders| holders.contains(last))
				{
					assert_eq!(found, Some(*last));
				}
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
	/// draining them leaves none
	#[test]
	fn routes_follow_records(ops in proptest::collection::vec(op(), 1..80)) {
		let _guard = subscribe();
		let mut endpoint = endpoint(8);
		let mut model = Model::default();
		for op in ops {
			model.apply(&mut endpoint, op);
			model.check(&mut endpoint);
		}
		model.drain(&mut endpoint);
	}
}
