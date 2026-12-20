//! The ops of a run whose client opens and either end abandons extra paths, each leaving from a
//! client address of its own, and either end forges RFC 10069 frames naming any path ID, behind a
//! prefix of their own so no checked-in regression decodes to different ops.

use super::*;
use crate::{ConnectionId, RESET_TOKEN_SIZE, VarInt, path, range_set::ArrayRangeSet};

/// Gives the path ops their own corpus without reinterpreting checked-in regressions.
pub(in crate::fuzz) const PREFIX: &[u8] = b"kuic-paths";

/// The first port of the client addresses its extra paths leave from, apart from every address
/// a peer or a rebinding client takes
const FIRST_PORT: u16 = 5000;

/// The most local ends a client's paths leave from, past the largest path limit a run sets
const MAX_LOCALS: u16 = 8;

#[derive(Arbitrary, Debug)]
pub(super) enum Op {
	/// The client opens a path from the local end `local` wraps to
	OpenPath { local: u8 },
	/// Abandon the path whose ID `path` wraps to, among those `who` still holds
	AbandonPath { who: Who, path: u8 },
	/// `who` sends up to four copies of a 1-RTT packet of `frames`, as a correct peer never would,
	/// on the path whose ID `on` wraps to among those it holds a connection ID of the other's for:
	/// from the address the other knows that path by, or for the client with `moved`, a fresh one,
	/// as a rebinding or a spoofer would, a burst of them as a migration
	Forge {
		who: Who,
		on: u8,
		frames: Vec<Forged>,
		moved: Option<u8>,
		copies: u8,
	},
	/// `who` forges up to 64 PINGs on the path `on` wraps to, the other getting every second one,
	/// which leaves it as many acknowledgement ranges, gaps a peer shapes
	Gaps { who: Who, on: u8, count: u8 },
	/// `who` hears its peer as not supporting ACK_FREQUENCY from now on, so its probes PING
	NoAckFrequency { who: Who },
}

/// The most forged frames one packet carries, so a packet stays small
const MAX_FORGED: usize = 16;

/// An RFC 10069 frame naming a path ID that wraps to one of the first eight, past the limit of
/// three and a few beyond: open, abandoned, freed, never opened, or never allowed; or path
/// validation's frames, several challenges to a packet
#[derive(Arbitrary, Debug)]
pub(super) enum Forged {
	/// Up to four PATH_CHALLENGEs in a row
	Challenges {
		token: u8,
		count: u8,
	},
	Response {
		token: u8,
	},
	/// PATH_ACK of the `len` packets below `largest` and `largest` itself
	Ack {
		path: u8,
		largest: u16,
		len: u8,
	},
	Abandon {
		path: u8,
		code: u16,
	},
	NewCid {
		path: u8,
		sequence: u8,
		retire_prior_to: u8,
	},
	RetireCid {
		path: u8,
		sequence: u8,
	},
	Status {
		path: u8,
		sequence: u8,
		backup: bool,
	},
	MaxPathId {
		max: u8,
	},
	PathsBlocked {
		max: u8,
	},
	CidsBlocked {
		path: u8,
		next: u8,
	},
}

impl Forged {
	pub(super) fn encode(&self, buf: &mut Vec<u8>) {
		let id = |path: u8| path::Id(u32::from(path % 8));
		match *self {
			Self::Challenges { token, count } => {
				for i in 0..count % 4 + 1 {
					buf.push(0x1a);
					buf.extend_from_slice(&[token, i, 0, 0, 0, 0, 0, 0]);
				}
			}
			Self::Response { token } => {
				buf.push(0x1b);
				buf.extend_from_slice(&[token; 8]);
			}
			Self::Ack { path, largest, len } => {
				let largest = u64::from(largest);
				let mut ranges = ArrayRangeSet::new();
				ranges.insert(largest.saturating_sub(len.into())..largest + 1);
				frame::PathAck::encode(id(path), 0, &ranges, None, buf);
			}
			Self::Abandon { path, code } => frame::PathAbandon {
				path: id(path).into(),
				error_code: code.into(),
			}
			.encode(buf),
			Self::NewCid {
				path,
				sequence,
				retire_prior_to,
			} => frame::NewConnectionId {
				path: Some(id(path).into()),
				sequence: sequence.into(),
				retire_prior_to: retire_prior_to.into(),
				id: ConnectionId::new(&[sequence; CID_LEN]),
				reset_token: [sequence; RESET_TOKEN_SIZE].into(),
			}
			.encode(buf),
			Self::RetireCid { path, sequence } => frame::RetireConnectionId {
				path: Some(id(path).into()),
				sequence: sequence.into(),
			}
			.encode(buf),
			Self::Status { path, sequence, backup } => frame::PathStatus {
				path: id(path).into(),
				sequence: sequence.into(),
				status: match backup {
					true => path::Status::Backup,
					false => path::Status::Available,
				},
			}
			.encode(buf),
			Self::MaxPathId { max } => frame::encode_max_path_id(id(max), buf),
			Self::PathsBlocked { max } => frame::encode_paths_blocked(id(max), buf),
			Self::CidsBlocked { path, next } => frame::encode_path_cids_blocked(id(path), VarInt::from(next), buf),
		}
	}
}

/// The client address a path from `local` leaves from
pub(super) fn path_addr(local: path::Local) -> SocketAddr {
	SocketAddr::new(Ipv6Addr::LOCALHOST.into(), FIRST_PORT + local.0 as u16)
}

/// Every client address an extra path can leave from
pub(super) fn path_addrs() -> impl Iterator<Item = SocketAddr> {
	(1..=u32::from(MAX_LOCALS)).map(|local| path_addr(path::Local(local)))
}

/// Whether `addr` is one an extra path of the client leaves from
pub(super) fn is_path_addr(addr: SocketAddr) -> bool {
	(FIRST_PORT + 1..=FIRST_PORT + MAX_LOCALS).contains(&addr.port())
}

pub(super) fn apply(pair: &mut Pair, input: &mut Unstructured<'_>) -> arbitrary::Result<()> {
	perform(pair, Op::arbitrary(input)?);
	Ok(())
}

/// Apply one op, then let both sides react
pub(super) fn perform(pair: &mut Pair, op: Op) {
	let now = pair.now;
	match op {
		Op::OpenPath { local } => {
			let open = path::Open::new(path::Local(u32::from(local % pair.max_paths) + 1), pair.server.addr);
			if let Some(conn) = pair.client.conn() {
				let _ = conn.open_path(now, open);
			}
		}
		Op::AbandonPath { who, path } => {
			if let Some(conn) = pair.peer(who).conn() {
				let paths = conn.paths();
				let id = paths[usize::from(path) % paths.len()];
				let _ = conn.abandon_path(now, id);
			}
		}
		Op::Forge {
			who,
			on,
			frames,
			moved,
			copies,
		} => {
			let mut payload = Vec::new();
			for frame in frames.iter().take(MAX_FORGED) {
				frame.encode(&mut payload);
			}
			forge_packets(pair, who, on, &payload, moved, usize::from(copies % 4) + 1, |_| true);
		}
		Op::Gaps { who, on, count } => {
			forge_packets(pair, who, on, &[0x01], None, usize::from(count % 64) + 1, |i| {
				i % 2 == 0
			});
		}
		Op::NoAckFrequency { who } => {
			if let Some(conn) = pair.peer(who).conn() {
				conn.disable_peer_ack_frequency();
			}
		}
	}
	pair.poll(Side::Client);
	pair.poll(Side::Server);
}

/// The client address a forged packet that `moved` comes from, apart from every address the
/// client's own paths leave from
pub(super) fn moved_addr(moved: u8) -> SocketAddr {
	SocketAddr::new(Ipv6Addr::LOCALHOST.into(), FIRST_PORT + 64 + u16::from(moved % 8))
}

/// Queue toward the other side a 1-RTT packet of `frames` that `who` forges on a path it holds,
/// from the address the other knows that path by
#[cfg(test)]
fn forge(pair: &mut Pair, who: Who, on: u8, frames: &[Forged]) {
	let mut payload = Vec::new();
	for frame in frames.iter().take(MAX_FORGED) {
		frame.encode(&mut payload);
	}
	forge_packets(pair, who, on, &payload, None, 1, |_| true);
}

/// Forge `copies` 1-RTT packets of `payload` that `who` sends on the path `on` wraps to among
/// those it holds a connection ID of the other's for, and queue toward the other side those
/// `delivered` picks by index: from the address the other knows that path by, or for the client
/// with `moved`, a fresh one
pub(super) fn forge_packets(
	pair: &mut Pair,
	who: Who,
	on: u8,
	payload: &[u8],
	moved: Option<u8>,
	copies: usize,
	delivered: impl Fn(usize) -> bool,
) {
	// A packet of no frames is refused as a whole, which reaches none of them
	if payload.is_empty() {
		return;
	}
	let now = pair.now;
	let Some(conn) = pair.peer(who).conn().filter(|conn| !conn.is_closed()) else {
		return;
	};
	let paths: Vec<path::Id> = conn.paths().into_iter().filter(|&id| conn.has_remote_cid(id)).collect();
	let Some(&id) = paths.get(usize::from(on) % paths.len().max(1)) else {
		return;
	};
	// Each takes the sender's next packet number, delivered or not
	let packets: Vec<Vec<u8>> = (0..copies).map(|_| conn.forge_packet_on(now, id, payload)).collect();
	let (to, remote) = match who {
		Who::Client => {
			let known = pair.server.conn().and_then(|conn| conn.path_remote(id));
			let remote = moved.map(moved_addr).or(known).unwrap_or(pair.client.addr);
			(Who::Server, remote)
		}
		Who::Server => (Who::Client, pair.server.addr),
	};
	for (i, packet) in packets.into_iter().enumerate() {
		if delivered(i) {
			pair.peer(to).inbound.push_back(Inbound {
				data: BytesMut::from(&packet[..]),
				remote,
				ecn: None,
				tampered: Some(0),
			});
		}
	}
}

/// Check what a peer can make either side hold stays within the path limit, and that every
/// path event names a path as it stands
pub(super) fn check(pair: &mut Pair) {
	for peer in [&mut pair.client, &mut pair.server] {
		let Some(conn) = peer.conn() else {
			continue;
		};
		let paths = conn.paths();
		assert!(paths.len() <= usize::from(pair.max_paths), "{} paths held", paths.len());
		for &id in &paths {
			assert!(conn.path_state(id).is_some(), "{id} held without a state");
			assert!(conn.path_stats(id).is_some(), "{id} held without stats");
		}
		let waiter = kio::Waiter::noop();
		while let Poll::Ready(Ok(event)) = conn.poll_path_event(&waiter) {
			match event.state {
				// A freed path reports its abandonment once it is gone
				path::State::Abandoned(_) => {}
				state => assert_eq!(conn.path_state(event.id), Some(state), "{event:?} misreports its path"),
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A path the client opens validates at both ends over its own address, and abandoning it
	/// frees it at both, so the ops reach the path lifecycle rather than a refusal
	#[test]
	fn second_path_opens_and_frees() {
		let mut pair = Pair::with_variant(Variant::PLAIN);
		assert!(pair.handshake());
		pair.drain();

		let open = path::Open::new(path::Local(1), pair.server.addr);
		let now = pair.now;
		let id = pair.client.conn().unwrap().open_path(now, open).unwrap();
		pair.drain();
		for peer in [&mut pair.client, &mut pair.server] {
			let side = peer.side;
			let conn = peer.conn().unwrap();
			assert_eq!(conn.path_state(id), Some(path::State::Live), "{side:?}");
		}

		let now = pair.now;
		pair.client.conn().unwrap().abandon_path(now, id).unwrap();
		pair.drain();
		for peer in [&mut pair.client, &mut pair.server] {
			let side = peer.side;
			let conn = peer.conn().unwrap();
			assert_eq!(conn.paths(), [path::Id::ZERO], "{side:?}");
		}
		check(&mut pair);
	}

	/// Forged frames reach the peer's handlers: those naming a freed or never opened path ID go
	/// unremarked, and a PATH_ACK of a packet path 0 never sent closes the connection
	#[test]
	fn forged_frames_reach_the_peer() {
		let mut pair = Pair::with_variant(Variant::PLAIN);
		assert!(pair.handshake());
		pair.drain();
		let open = path::Open::new(path::Local(1), pair.server.addr);
		let now = pair.now;
		let id = pair.client.conn().unwrap().open_path(now, open).unwrap();
		pair.drain();
		let now = pair.now;
		pair.client.conn().unwrap().abandon_path(now, id).unwrap();
		pair.drain();
		assert_eq!(pair.server.conn().unwrap().paths(), [path::Id::ZERO]);

		let freed = u8::try_from(id.0).unwrap();
		forge(
			&mut pair,
			Who::Client,
			0,
			&[
				Forged::Abandon { path: freed, code: 0 },
				Forged::Status {
					path: freed,
					sequence: 1,
					backup: true,
				},
				Forged::RetireCid {
					path: freed,
					sequence: 0,
				},
				Forged::NewCid {
					path: 2,
					sequence: 1,
					retire_prior_to: 0,
				},
			],
		);
		pair.drain();
		check(&mut pair);
		assert!(!pair.server.conn().unwrap().is_closed());

		forge(
			&mut pair,
			Who::Client,
			0,
			&[Forged::Ack {
				path: 0,
				largest: u16::MAX,
				len: 0,
			}],
		);
		pair.drain();
		check(&mut pair);
		assert!(pair.server.conn().unwrap().is_closed());
	}
}
