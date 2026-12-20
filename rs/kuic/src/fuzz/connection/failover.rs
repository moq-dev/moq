//! The run whose links go down and come back while the client opens and abandons paths and both
//! ends set path statuses, behind a prefix of its own so no checked-in regression decodes to
//! different ops. It keeps to what correct peers and a network whose links fail do, with some path
//! live at both ends on a link that is up outside outages, which take every link down for one to
//! eight timers, and neither end times out idle, so data must fail over from every link that goes
//! down and resume after an outage: the run ends connected with every byte written read, but on a
//! stream the reader evicted, whichever links are still down.

use super::*;
use crate::path;

/// Gives the failover ops their own corpus without reinterpreting checked-in regressions.
pub(in crate::fuzz) const PREFIX: &[u8] = b"kuic-failover";

/// Prefix for regressions written before `Outage` was added to the operation enum.
pub(in crate::fuzz) const LEGACY_PREFIX: &[u8] = b"kuic-failover-legacy";

/// The path limits the mode byte picks from: at two, a replacement opens only once an abandoned
/// path is freed
const LIMITS: [u8; 3] = [2, 3, 4];

#[derive(Arbitrary, Debug)]
enum Op {
	/// One of the plain ops, as an honest run takes it
	Plain(super::Op),
	/// The client opens a path from the local end `local` wraps to
	Open { local: u8 },
	/// The client abandons the path `path` wraps to among those it holds, if another is live at
	/// the client on a link that is up: an application sees no further, so the connection itself
	/// must refuse while the peer may still be validating that other path
	Abandon { path: u8 },
	/// `who` calls the path `path` wraps to among those it holds a backup, or available
	Status { who: Who, path: u8, backup: bool },
	/// The link the path `path` wraps to runs on goes down both ways, if another path stays live
	/// at both ends on a link that is up
	Cut { path: u8 },
	/// The link `link` wraps to among those down comes back
	Heal { link: u8 },
	/// Time runs to the next timer, which fires the probe timeouts of a path whose link is down
	Tick,
	/// Deliver what is in flight both ways
	Flush,
	/// Every link goes down while time runs through one to eight timers, then those it took down
	/// come back
	Outage { ticks: u8 },
}

#[derive(Arbitrary, Debug)]
enum LegacyOp {
	Plain(super::Op),
	Open { local: u8 },
	Abandon { path: u8 },
	Status { who: Who, path: u8, backup: bool },
	Cut { path: u8 },
	Heal { link: u8 },
	Tick,
	Flush,
}

impl From<LegacyOp> for Op {
	fn from(op: LegacyOp) -> Self {
		match op {
			LegacyOp::Plain(op) => Self::Plain(op),
			LegacyOp::Open { local } => Self::Open { local },
			LegacyOp::Abandon { path } => Self::Abandon { path },
			LegacyOp::Status { who, path, backup } => Self::Status { who, path, backup },
			LegacyOp::Cut { path } => Self::Cut { path },
			LegacyOp::Heal { link } => Self::Heal { link },
			LegacyOp::Tick => Self::Tick,
			LegacyOp::Flush => Self::Flush,
		}
	}
}

/// Handshake, apply every op the input decodes to, checking both sides after each, then drain
/// until every byte arrived, the links down left down
pub(super) fn run(data: &[u8]) -> bool {
	drive::<Op>(data)
}

/// Replay an operation stream with the selected wire-compatible decoder.
fn drive<'a, O>(data: &'a [u8]) -> bool
where
	O: Arbitrary<'a> + Into<Op>,
{
	let mut u = Unstructured::new(data);
	let mode = u.arbitrary::<u8>().unwrap_or_default();
	let mut pair = Pair::with_variant(Variant {
		extensions: true,
		multipath: true,
		max_paths: LIMITS[usize::from(mode) % LIMITS.len()],
		cid_lifetime: None,
		honest: true,
	});
	assert!(pair.handshake(), "an honest handshake did not connect");
	while !u.is_empty() {
		let Ok(op) = O::arbitrary(&mut u) else {
			break;
		};
		apply(&mut pair, op.into());
		pair.check_leases();
		paths::check(&mut pair);
		pair.check_timers();
	}
	hostile::deliver_everything(&mut pair);
	pair.check_leases();
	paths::check(&mut pair);
	pair.check_timers();
	check_frame_counts(&pair);
	true
}

/// Replay the pre-Outage corpus with its original eight-operation encoding.
pub(super) fn legacy_run(data: &[u8]) -> bool {
	drive::<LegacyOp>(data)
}

/// Check neither end received more of any RFC 10069 frame than the other sent, as an honest run
/// forges none
fn check_frame_counts(pair: &Pair) {
	let (Some((_, client)), Some((_, server))) = (&pair.client.conn, &pair.server.conn) else {
		return;
	};
	let (Some((client_tx, client_rx)), Some((server_tx, server_rx))) =
		(client.path_frame_stats(), server.path_frame_stats())
	else {
		return;
	};
	for (tx, rx) in [(client_tx, server_rx), (server_tx, client_rx)] {
		let counts = |c: crate::connection::PathFrameStats| {
			[
				c.path_abandon,
				c.path_status,
				c.max_path_id,
				c.paths_blocked,
				c.path_cids_blocked,
			]
		};
		let within = counts(rx).into_iter().zip(counts(tx)).all(|(rx, tx)| rx <= tx);
		assert!(within, "received {rx:?} of {tx:?} sent");
	}
}

fn apply(pair: &mut Pair, op: Op) {
	match op {
		Op::Plain(op) => {
			if let Some(op) = hostile::honest_plain(op) {
				pair.apply(op);
			}
		}
		Op::Open { local } => paths::perform(pair, paths::Op::OpenPath { local }),
		Op::Abandon { path } => {
			let Some(id) = held(pair, Who::Client, path) else {
				return;
			};
			if live_here_without(pair, id) {
				let path = index(pair, id);
				paths::perform(pair, paths::Op::AbandonPath { who: Who::Client, path });
			}
		}
		Op::Status { who, path, backup } => {
			let status = match backup {
				true => path::Status::Backup,
				false => path::Status::Available,
			};
			if let Some(id) = held(pair, who, path)
				&& let Some(conn) = pair.peer(who).conn()
			{
				let _ = conn.set_path_status(id, status);
			}
		}
		Op::Cut { path } => {
			let Some(link) = held(pair, Who::Client, path).and_then(|id| link(pair, id)) else {
				return;
			};
			if !pair.wire.cut.contains(&link) && carried_without(pair, |_, on| on == link) {
				pair.wire.cut.push(link);
			}
		}
		Op::Heal { link } => {
			let cut = &mut pair.wire.cut;
			if !cut.is_empty() {
				cut.swap_remove(usize::from(link) % cut.len());
			}
		}
		Op::Tick => pair.tick(),
		Op::Flush => pair.flush(),
		Op::Outage { ticks } => {
			let before = pair.wire.cut.clone();
			let mut links: Vec<SocketAddr> = std::iter::once(pair.client.addr).chain(paths::path_addrs()).collect();
			if let Some((_, server)) = &pair.server.conn {
				links.extend(server.paths().into_iter().filter_map(|id| server.path_remote(id)));
			}
			for link in links {
				if !pair.wire.cut.contains(&link) {
					pair.wire.cut.push(link);
				}
			}
			for _ in 0..ticks % 8 + 1 {
				pair.tick();
			}
			pair.wire.cut = before;
		}
	}
	pair.poll(Side::Client);
	pair.poll(Side::Server);
}

/// The path `path` wraps to among those `who` holds
fn held(pair: &mut Pair, who: Who, path: u8) -> Option<path::Id> {
	let paths = pair.peer(who).conn()?.paths();
	paths.get(usize::from(path) % paths.len().max(1)).copied()
}

/// Where `id` sits among the client's paths, which [`paths::Op::AbandonPath`] wraps to it
fn index(pair: &mut Pair, id: path::Id) -> u8 {
	let paths = pair.client.conn().map(|conn| conn.paths()).unwrap_or_default();
	let index = paths.iter().position(|&held| held == id).unwrap_or_default();
	u8::try_from(index).expect("fewer paths than a byte counts")
}

/// The client address path `id` runs on, which the server knows it by
fn link(pair: &Pair, id: path::Id) -> Option<SocketAddr> {
	pair.server.conn.as_ref()?.1.path_remote(id)
}

/// Whether some path of the client's but `id` is live there on a link that is up, whatever the
/// server makes of it
fn live_here_without(pair: &Pair, id: path::Id) -> bool {
	let Some((_, client)) = &pair.client.conn else {
		return false;
	};
	client.paths().into_iter().any(|other| {
		other != id
			&& client.path_state(other) == Some(path::State::Live)
			&& link(pair, other).is_some_and(|on| !pair.wire.cut.contains(&on))
	})
}

/// Whether some path, but those `except` picks by ID and link, is live at both ends on a link
/// that is up, so the connection keeps one both ends carry it on
fn carried_without(pair: &Pair, except: impl Fn(path::Id, SocketAddr) -> bool) -> bool {
	let (Some((_, client)), Some((_, server))) = (&pair.client.conn, &pair.server.conn) else {
		return false;
	};
	client.paths().into_iter().any(|id| {
		let Some(on) = server.path_remote(id) else {
			return false;
		};
		!except(id, on)
			&& !pair.wire.cut.contains(&on)
			&& client.path_state(id) == Some(path::State::Live)
			&& server.path_state(id) == Some(path::State::Live)
	})
}

#[cfg(test)]
mod tests {
	use rand::{RngExt, SeedableRng, rngs::StdRng};

	use super::*;

	/// Data written while the link of the path carrying it is down arrives over another, the link
	/// left down, so the run's final check has failover to check
	#[test]
	fn data_fails_over_from_a_link_left_down() {
		let mut pair = Pair::with_variant(Variant {
			extensions: true,
			multipath: true,
			max_paths: 3,
			cid_lifetime: None,
			honest: true,
		});
		assert!(pair.handshake());
		apply(&mut pair, Op::Open { local: 0 });
		pair.drain();
		for op in [
			Op::Plain(super::super::Op::Open {
				who: Who::Client,
				uni: false,
			}),
			Op::Cut { path: 0 },
		] {
			apply(&mut pair, op);
		}
		assert_eq!(pair.wire.cut, [pair.client.addr], "path 0's link stayed up");
		apply(
			&mut pair,
			Op::Plain(super::super::Op::Write {
				who: Who::Client,
				stream: 0,
				len: 5000,
			}),
		);
		hostile::deliver_everything(&mut pair);
		assert_eq!(pair.server.read[&StreamId(0)], 5000);
		assert_ne!(pair.client.conn().unwrap().data_path_id(), path::Id::ZERO);
	}

	/// Random runs from several seeds at every path limit end connected with every byte read, so
	/// the ops are ones correct peers survive
	#[test]
	fn runs_deliver() {
		for seed in 0..4 {
			let mut rng = StdRng::seed_from_u64(seed);
			for limit in 0..LIMITS.len() as u8 {
				for _ in 0..8 {
					let mut data = vec![limit];
					data.extend((0..2048).map(|_| rng.random::<u8>()));
					run(&data);
				}
			}
		}
	}
}
