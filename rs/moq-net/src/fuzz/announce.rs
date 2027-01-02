//! Announcement streams: the fuzz body, and the writers the benches drive.

use super::*;

/// The hop chain a session would decode from `ids`; panics on one it would refuse.
fn hop_chain(ids: impl IntoIterator<Item = u64>) -> Hops {
	Hops::try_from(ids.into_iter().map(crate::Hop::from_wire).collect::<Vec<_>>()).expect("a valid hop chain")
}

/// One announcement on an announce stream, resolved: what the application sees.
///
/// The hop ids are lite-06's hop chain, and the relays a lite-07 claim's chain names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Announced {
	/// ANNOUNCE_START: a route's suffix and wire hop ids, taking the next id.
	Start(Path, Vec<u64>),
	/// ANNOUNCE_UPDATE: a live id's new wire hop ids.
	Update(u64, Vec<u64>),
	/// ANNOUNCE_END: a live id retired.
	End(u64),
}

/// A lite-07 claim whose chain names the relays `chain`.
fn announce_claim(chain: &[u64]) -> crate::route::node::Claim {
	crate::route::relay::Claim {
		min_rtt: None,
		hops: None,
		item: crate::route::node::Attr::new(0),
		cost: 0,
		priority: i8::MAX,
		draining: false,
		unavailable: false,
		chain: chain.iter().map(|&id| crate::NodeId::new(id).unwrap()).collect(),
		marked: false,
	}
}

fn announce_version(compress: bool) -> lite::Version {
	match compress {
		true => lite::Version::Lite07,
		false => lite::Version::Lite06,
	}
}

/// One publisher's side of an announce stream: lite-07 with compression, or lite-06
/// literal framing.
pub struct AnnounceWriter {
	version: lite::Version,
	encoder: lite::AnnounceEncoder,
}

impl AnnounceWriter {
	/// A new stream, with nothing live.
	pub fn new(compress: bool) -> Self {
		let version = announce_version(compress);
		Self {
			version,
			encoder: lite::AnnounceEncoder::new(version),
		}
	}

	/// Append one announcement to `data`. An update or end must name a live id.
	pub fn write(&mut self, announced: &Announced, data: &mut Vec<u8>) {
		let routes = self.version.has_routes();
		let msg = match announced {
			Announced::Start(suffix, hops) => {
				let (_, suffix) = self.encoder.start(suffix.clone());
				match routes {
					// A fixed identity, so the bytes stay pinned and match what `js/net` writes.
					true => lite::AnnounceBroadcast::Start {
						suffix,
						identity: "a".parse().unwrap(),
						claim: announce_claim(hops),
					},
					false => lite::AnnounceBroadcast::Active {
						suffix,
						hops: hop_chain(hops.iter().copied()),
						cost: Default::default(),
					},
				}
			}
			Announced::Update(id, hops) if routes => lite::AnnounceBroadcast::Change {
				id: *id,
				claim: announce_claim(hops),
			},
			Announced::Update(id, hops) => lite::AnnounceBroadcast::Update {
				id: *id,
				hops: hop_chain(hops.iter().copied()),
				cost: Default::default(),
			},
			Announced::End(id) => {
				self.encoder.end(*id);
				match routes {
					true => lite::AnnounceBroadcast::End { id: *id, lost: false },
					false => lite::AnnounceBroadcast::EndedId { id: *id },
				}
			}
		};
		msg.encode(&mut Encoder::new(data, self.version.into()), self.version)
			.expect("could not encode an announcement");
	}
}

/// Mark `track` as a copy received from a remote publisher, as a subscriber session does, for
/// the tail bench.
pub fn received(track: &track::Producer) {
	track.received();
}

/// Declare the first group `track`'s live feed serves, as a subscriber session does on a
/// SUBSCRIBE_START, for the tail and ranges benches.
pub fn start_at(track: &mut track::Producer, key: u64) -> crate::Result<()> {
	track.start_at(key)
}

/// `origin` as a session connected to the peer with hop id `peer` serves it, for the
/// viewers bench.
pub fn excluding(origin: crate::origin::Consumer, peer: u64) -> crate::origin::Consumer {
	origin.excluding(crate::Hop::from_wire(peer))
}

/// A fresh identity as a session mints one for a route an older wire delivered, for tests
/// outside the crate that route one without an older session.
pub fn minted_identity() -> crate::Identity {
	crate::identity::minted()
}

/// A peer's wire route: its hop ids, cost, and identity at an epoch, as a session
/// decodes one, for benches and tests that land or update forwarded routes.
///
/// Panics on a chain no session would decode: longer than 32, or naming a non-zero id
/// twice.
pub fn route_info(
	hops: impl IntoIterator<Item = u64>,
	cost: u64,
	identity: Option<(crate::Identity, u64)>,
) -> crate::origin::RouteInfo {
	let info = crate::origin::RouteInfo::new()
		.with_hops(hop_chain(hops))
		.with_cost(cost);
	match identity {
		Some((identity, epoch)) => info.with_identity(identity, epoch),
		None => info,
	}
}

/// An [`Update`](crate::origin::RouteKind::Update) of the route at `prefix` with `cost`, as a
/// consuming cursor yields it, for benches that replay route events.
pub fn route_update(prefix: &str, cost: u64) -> crate::origin::RouteEvent {
	crate::origin::RouteEvent {
		kind: crate::origin::RouteKind::Update,
		announce: announce(prefix, cost),
	}
}

/// The announces a session replays for a burst of route events: each prefix's last active
/// event, in event order. For benches of the replay.
pub fn replay(events: Vec<crate::origin::RouteEvent>) -> Vec<crate::announce::Announce> {
	crate::lite::replay::initial(events)
}

/// A route over `prefix` with `cost`, as an announcement listing reports it, for tests that
/// hand one to code that consumes announcements.
pub fn announce(prefix: &str, cost: u64) -> crate::announce::Announce {
	crate::announce::Announce {
		prefix: crate::Path::new(prefix).unwrap(),
		route: route_info([], cost, None),
	}
}

/// The hop ids a received route traversed, oldest first: crate-private chain state, for
/// tests that check which path a route took.
pub fn route_hops(route: &crate::origin::RouteInfo) -> Vec<u64> {
	route.hops.iter().map(|hop| hop.id()).collect()
}

/// Land a claim with a peer's wire route, as a session does, for the origin bench.
pub fn requests_route(
	origin: &crate::origin::Producer,
	prefix: impl Into<crate::Path>,
	route: crate::origin::RouteInfo,
) -> Result<crate::origin::Claim, crate::Error> {
	origin.forward(prefix, route)
}

/// Replace a peer claim's route in place, as a session does on a route update.
pub fn update_route(dynamic: &crate::origin::Claim, route: crate::origin::RouteInfo) -> Result<(), crate::Error> {
	dynamic.update(route)
}

/// A session's snapshot of its peer's initial announcements, for the synced bench.
/// Drop it to land the snapshot.
pub struct Snapshot(
	#[expect(dead_code, reason = "held for its drop, which lands the snapshot")] crate::model::Snapshot,
);

/// Start a snapshot under `prefix`, as a session requesting announcements there does.
pub fn snapshot(origin: &crate::origin::Producer, prefix: &str) -> Snapshot {
	Snapshot(origin.snapshot(prefix))
}

/// Encode `announced` as a fresh [`AnnounceWriter`] stream.
pub fn encode_announces(announced: &[Announced], compress: bool) -> Vec<u8> {
	let mut writer = AnnounceWriter::new(compress);
	let mut data = Vec::new();
	for announced in announced {
		writer.write(announced, &mut data);
	}
	data
}

/// Decode and resolve an announce stream, as [`encode_announces`] writes it, stopping
/// at the first message that fails to decode or resolve, where a subscriber closes the
/// session, or that it refuses.
pub fn decode_announces(data: &[u8], compress: bool) -> Vec<Announced> {
	let version = announce_version(compress);
	resolve_announces(data, version, false).0
}

/// Encode a moq-transport NAMESPACE message for each of `paths`.
pub fn encode_namespaces(paths: &[Path]) -> Vec<u8> {
	let mut data = Vec::new();
	let w = &mut Encoder::new(&mut data, BENCH_IETF.into());
	for path in paths {
		let msg = ietf::Namespace {
			suffix: path.clone(),
			params: None,
		};
		msg.encode(w, BENCH_IETF).expect("a namespace that fits");
	}
	data
}

/// Decode the NAMESPACE messages [`encode_namespaces`] wrote.
pub fn decode_namespaces(data: &[u8]) -> Vec<Path> {
	let r = &mut Decoder::new(data, BENCH_IETF.into());
	let mut paths = Vec::new();
	while !r.is_empty() {
		paths.push(ietf::Namespace::decode(r, BENCH_IETF).expect("our own encoding").suffix);
	}
	paths
}

/// Feed a lite-07 announce stream through the stateful decoder, then check that our
/// encoder's compression of what it resolved reads back as the same announcements.
///
/// Returns whether anything resolved.
pub fn announce_stream(data: &[u8]) -> bool {
	let resolved = decode_announces(data, true);
	for announced in &resolved {
		if let Announced::Start(suffix, _) = announced {
			assert_strict(suffix);
		}
	}
	let echo = decode_announces(&encode_announces(&resolved, true), true);
	assert_eq!(echo, resolved, "compression did not survive a round trip");
	!resolved.is_empty()
}
