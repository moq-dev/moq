//! The ops of a run whose client opens and either end abandons extra paths, each leaving from a
//! client address of its own, behind a prefix of their own so no checked-in regression decodes to
//! different ops.

use super::*;
use crate::path;

/// Gives the path ops their own corpus without reinterpreting checked-in regressions.
pub(in crate::fuzz) const PREFIX: &[u8] = b"kuic-paths";

/// The first port of the client addresses its extra paths leave from, apart from every address
/// a peer or a rebinding client takes
const FIRST_PORT: u16 = 5000;

#[derive(Arbitrary, Debug)]
enum Op {
	/// The client opens a path from the local end `local` wraps to
	OpenPath { local: u8 },
	/// Abandon the path whose ID `path` wraps to, among those `who` still holds
	AbandonPath { who: Who, path: u8 },
}

/// The client address a path from `local` leaves from
pub(super) fn path_addr(local: path::Local) -> SocketAddr {
	SocketAddr::new(Ipv6Addr::LOCALHOST.into(), FIRST_PORT + local.0 as u16)
}

/// Whether `addr` is one an extra path of the client leaves from
pub(super) fn is_path_addr(addr: SocketAddr) -> bool {
	(FIRST_PORT + 1..=FIRST_PORT + u16::from(MAX_PATHS)).contains(&addr.port())
}

pub(super) fn apply(pair: &mut Pair, input: &mut Unstructured<'_>) -> arbitrary::Result<()> {
	let now = pair.now;
	match Op::arbitrary(input)? {
		Op::OpenPath { local } => {
			let open = path::Open::new(path::Local(u32::from(local % MAX_PATHS) + 1), pair.server.addr);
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
	}
	pair.poll(Side::Client);
	pair.poll(Side::Server);
	Ok(())
}

/// Check what a peer can make either side hold stays within the path limit, and that every
/// path event names a path as it stands
pub(super) fn check(pair: &mut Pair) {
	for peer in [&mut pair.client, &mut pair.server] {
		let Some(conn) = peer.conn() else {
			continue;
		};
		let paths = conn.paths();
		assert!(paths.len() <= usize::from(MAX_PATHS), "{} paths held", paths.len());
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
		let mut pair = Pair::with_variant(Variant {
			extensions: false,
			multipath: true,
		});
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
}
