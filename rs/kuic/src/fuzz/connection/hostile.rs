//! The run that mixes every op the other runs have with forged plain frames, ACK ranges a peer
//! piles up, rebinding bursts, and local closes, at a path limit and connection ID lifetime its
//! mode byte picks, behind a prefix of its own so no checked-in regression decodes to different
//! ops. Its ops decode from a byte or two each, weighted toward the ones that reach the path
//! lifecycle, and the client may open its extra paths before the first.
//!
//! Its honest mode keeps to what correct peers and a lossy network do: no forged, corrupted, or
//! injected packet, no reset, stop, close, or key update, only the client's own rebinding to a
//! fresh port, and only the client abandons a path, and only while another one is live at both
//! ends. Neither end times out idle, so the run must end connected with every byte written read,
//! except on a stream the reader evicted.

use super::*;
use crate::{ConnectionId, RESET_TOKEN_SIZE, path, range_set::ArrayRangeSet};

/// Gives the hostile ops their own corpus without reinterpreting checked-in regressions.
pub(in crate::fuzz) const PREFIX: &[u8] = b"kuic-hostile";

/// The mode bit that keeps a run honest
pub(in crate::fuzz) const HONEST: u8 = 1;

/// The mode bit that has both endpoints rotate their connection IDs
const ROTATE: u8 = 2;

/// The path limits two mode bits pick from
const LIMITS: [u8; 4] = [2, 3, 4, 6];

/// The connection ID lifetimes two mode bits pick from, when rotating
const LIFETIMES_MS: [u64; 4] = [50, 200, 1000, 5000];

/// The most rounds an honest run's final drain takes to deliver everything
const HONEST_ROUNDS: usize = 2048;

/// The smallest window an honest run sets, so its final drain stays short
const HONEST_WINDOW: u32 = MAX_WRITE as u32;

/// The smallest rate an honest run sets, so its final drain stays short
const HONEST_RATE: u32 = 16 << 20;

/// The most moves one rebinding burst makes
const MAX_MOVES: u8 = 8;

/// The most frames one forged packet carries
const MAX_FRAMES: u8 = 4;

/// The most ranges below its first a forged ACK carries
const MAX_GAPS: u8 = 32;

#[derive(Debug)]
enum Op {
	Plain(super::Op),
	Paths(paths::Op),
	Extensions(extensions::Op),
	/// `who` sends up to four copies of a 1-RTT packet of plain `frames` on the path `on` wraps
	/// to, as a correct peer never would, which reach the other side at once if `now`
	Forge {
		who: Who,
		on: u8,
		frames: Vec<Plain>,
		from: From,
		copies: u8,
		now: bool,
	},
	/// `who` forges up to 64 PINGs on the path `on` wraps to, the other getting every second one,
	/// which leaves it as many acknowledgement ranges
	Gaps {
		who: Who,
		on: u8,
		count: u8,
	},
	/// The client leaves the server up to 64 acknowledgement ranges if `gaps`, then moves up to
	/// eight times, to a fresh port or with `back` every second time to the one it left, each time
	/// sending the server one tiny PING and then, if `challenges`, a packet of that many
	/// PATH_CHALLENGEs, which gives the server a small anti-amplification budget there, while the
	/// server writes `len` bytes and `deliver` datagrams reach the client between moves; then
	/// `abandon` abandons a path
	Rebind {
		gaps: u8,
		moves: u8,
		challenges: u8,
		back: bool,
		len: u16,
		deliver: u8,
		abandon: Option<(Who, u8)>,
	},
	/// Deliver everything in flight both ways
	Flush,
	/// `who` closes the connection
	Close {
		who: Who,
		code: u8,
	},
}

impl<'a> Arbitrary<'a> for Op {
	fn arbitrary(u: &mut Unstructured<'a>) -> arbitrary::Result<Self> {
		Ok(match u.int_in_range(0u8..=31)? {
			0..=11 => Self::Plain(u.arbitrary()?),
			12..=15 => Self::Paths(u.arbitrary()?),
			16..=18 => Self::Extensions(u.arbitrary()?),
			19..=22 => Self::Forge {
				who: u.arbitrary()?,
				on: u.arbitrary()?,
				frames: (0..u.int_in_range(1..=MAX_FRAMES)?)
					.map(|_| u.arbitrary())
					.collect::<arbitrary::Result<_>>()?,
				from: u.arbitrary()?,
				copies: u.arbitrary()?,
				now: u.arbitrary()?,
			},
			23..=24 => Self::Gaps {
				who: u.arbitrary()?,
				on: u.arbitrary()?,
				count: u.arbitrary()?,
			},
			25..=27 => Self::Rebind {
				gaps: u.arbitrary()?,
				moves: u.arbitrary()?,
				challenges: u.arbitrary()?,
				back: u.arbitrary()?,
				len: u.arbitrary()?,
				deliver: u.arbitrary()?,
				abandon: u.arbitrary()?,
			},
			28..=30 => Self::Flush,
			_ => Self::Close {
				who: u.arbitrary()?,
				code: u.arbitrary()?,
			},
		})
	}
}

/// Which address a packet the client forges comes from
#[derive(Arbitrary, Debug, Clone, Copy)]
enum From {
	/// The one the server knows the path by
	Known,
	/// A fresh one of eight, as a rebinding or a spoofer would
	Moved(u8),
	/// The client's own, which a path that moved away returns to
	Home,
}

/// A frame RFC 9000 and its extensions define, which a forged packet carries
#[derive(Arbitrary, Debug)]
enum Plain {
	/// An ACK, or on `path` a PATH_ACK, of `largest` and `first` packets below it, then `gaps`
	/// times `gap` packets missing and a run of `run` more, with ECN counts if `ecn`
	Ack {
		path: Option<u8>,
		largest: u16,
		first: u8,
		gaps: u8,
		gap: u8,
		run: u8,
		delay: u16,
		ecn: Option<(u8, u8, u8)>,
	},
	AckFrequency {
		sequence: u8,
		threshold: u8,
		max_ack_delay: u16,
		reordering: u8,
	},
	ImmediateAck,
	NewCid {
		sequence: u8,
		retire_prior_to: u8,
	},
	RetireCid {
		sequence: u8,
	},
	HandshakeDone,
	Ping,
	/// RFC 10069's frames and path validation's
	Path(paths::Forged),
	Padding {
		len: u8,
	},
}

impl Plain {
	fn encode(&self, buf: &mut Vec<u8>) {
		match *self {
			Self::Ack {
				path,
				largest,
				first,
				gaps,
				gap,
				run,
				delay,
				ecn,
			} => {
				let mut ranges = ArrayRangeSet::new();
				let end = u64::from(largest) + 1;
				let mut start = end.saturating_sub(u64::from(first) + 1);
				ranges.insert(start..end);
				for _ in 0..gaps % (MAX_GAPS + 1) {
					let Some(end) = start.checked_sub(u64::from(gap) + 1).filter(|&end| end > 0) else {
						break;
					};
					start = end.saturating_sub(u64::from(run) + 1);
					ranges.insert(start..end);
				}
				let ecn = ecn.map(|(ect0, ect1, ce)| frame::EcnCounts {
					ect0: ect0.into(),
					ect1: ect1.into(),
					ce: ce.into(),
				});
				match path {
					Some(path) => {
						frame::PathAck::encode(path::Id(u32::from(path % 8)), delay.into(), &ranges, ecn.as_ref(), buf)
					}
					None => frame::Ack::encode(delay.into(), &ranges, ecn.as_ref(), false, buf),
				}
			}
			Self::AckFrequency {
				sequence,
				threshold,
				max_ack_delay,
				reordering,
			} => frame::AckFrequency {
				sequence: sequence.into(),
				ack_eliciting_threshold: threshold.into(),
				request_max_ack_delay: max_ack_delay.into(),
				reordering_threshold: reordering.into(),
			}
			.encode(buf),
			Self::ImmediateAck => buf.push(0x1f),
			Self::NewCid {
				sequence,
				retire_prior_to,
			} => frame::NewConnectionId {
				path: None,
				sequence: sequence.into(),
				retire_prior_to: retire_prior_to.into(),
				id: ConnectionId::new(&[sequence; CID_LEN]),
				reset_token: [sequence; RESET_TOKEN_SIZE].into(),
			}
			.encode(buf),
			Self::RetireCid { sequence } => frame::RetireConnectionId {
				path: None,
				sequence: sequence.into(),
			}
			.encode(buf),
			Self::HandshakeDone => buf.push(0x1e),
			Self::Ping => buf.push(0x01),
			Self::Path(ref forged) => forged.encode(buf),
			Self::Padding { len } => buf.resize(buf.len() + usize::from(len), 0),
		}
	}
}

/// Handshake, open the extra paths a byte asks for, apply every op the input decodes to, checking
/// both sides after each, then drain and check, and in honest mode check every byte arrived.
pub(super) fn run(data: &[u8]) -> bool {
	let mut u = Unstructured::new(data);
	let mode = u.arbitrary::<u8>().unwrap_or_default();
	let honest = mode & HONEST != 0;
	let max_paths = LIMITS[usize::from(mode >> 2) % LIMITS.len()];
	let mut pair = Pair::with_variant(Variant {
		extensions: true,
		multipath: true,
		max_paths,
		cid_lifetime: (mode & ROTATE != 0)
			.then(|| Duration::from_millis(LIFETIMES_MS[usize::from(mode >> 4) % LIFETIMES_MS.len()])),
		honest,
	});
	if !pair.handshake() {
		// Nothing in an honest run's handshake can fail
		assert!(!honest, "an honest handshake did not connect");
		return false;
	}

	let opens = u.arbitrary::<u8>().unwrap_or_default() % max_paths;
	for local in 0..opens {
		pair.flush();
		paths::perform(&mut pair, paths::Op::OpenPath { local });
	}
	pair.flush();

	while !u.is_empty() {
		let Ok(op) = Op::arbitrary(&mut u) else {
			break;
		};
		if honest {
			let Some(op) = honest_op(&pair, op) else {
				continue;
			};
			apply(&mut pair, op);
		} else {
			apply(&mut pair, op);
		}
		pair.check_leases();
		paths::check(&mut pair);
		pair.check_timers();
	}

	if honest {
		deliver_everything(&mut pair);
	} else {
		pair.drain();
	}
	pair.check_leases();
	paths::check(&mut pair);
	pair.check_timers();
	true
}

fn apply(pair: &mut Pair, op: Op) {
	match op {
		Op::Plain(op) => pair.apply(op),
		Op::Paths(op) => paths::perform(pair, op),
		Op::Extensions(op) => extensions::perform(pair, op),
		Op::Forge {
			who,
			on,
			frames,
			from,
			copies,
			now,
		} => {
			let mut payload = Vec::new();
			for frame in &frames {
				frame.encode(&mut payload);
			}
			forge(pair, who, on, &payload, from, usize::from(copies % 4) + 1, now);
		}
		Op::Gaps { who, on, count } => {
			paths::perform(pair, paths::Op::Gaps { who, on, count });
		}
		Op::Rebind {
			gaps,
			moves,
			challenges,
			back,
			len,
			deliver,
			abandon,
		} => {
			if gaps % 2 == 1 {
				paths::perform(
					pair,
					paths::Op::Gaps {
						who: Who::Client,
						on: 0,
						count: gaps / 2,
					},
				);
				pair.deliver(Side::Server, usize::MAX);
			}
			rebind(pair, moves % MAX_MOVES + 1, challenges % 4, back, len, deliver);
			if let Some((who, path)) = abandon {
				paths::perform(pair, paths::Op::AbandonPath { who, path });
			}
		}
		Op::Flush => pair.flush(),
		Op::Close { who, code } => {
			let now = pair.now;
			if let Some(conn) = pair.peer(who).conn() {
				conn.close(now, code.into(), String::new());
			}
		}
	}
	pair.poll(Side::Client);
	pair.poll(Side::Server);
}

/// Forge `copies` 1-RTT packets of `payload` that `who` sends on the path `on` wraps to among
/// those it holds a connection ID of the other's for, the client's `from` the address it picks,
/// and hand them to the other side at once if `now`, ahead of what is in flight, or queue them
/// behind it
fn forge(pair: &mut Pair, who: Who, on: u8, payload: &[u8], from: From, copies: usize, now: bool) {
	if payload.is_empty() {
		return;
	}
	let at = pair.now;
	let home = pair.client.addr;
	let Some(conn) = pair.peer(who).conn().filter(|conn| !conn.is_closed()) else {
		return;
	};
	let paths: Vec<path::Id> = conn.paths().into_iter().filter(|&id| conn.has_remote_cid(id)).collect();
	let Some(&id) = paths.get(usize::from(on) % paths.len().max(1)) else {
		return;
	};
	let packets: Vec<Vec<u8>> = (0..copies).map(|_| conn.forge_packet_on(at, id, payload)).collect();
	let (to, remote) = match who {
		Who::Client => {
			let remote = match from {
				From::Known => pair.server.conn().and_then(|conn| conn.path_remote(id)).unwrap_or(home),
				From::Moved(moved) => paths::moved_addr(moved),
				From::Home => home,
			};
			(Who::Server, remote)
		}
		Who::Server => (Who::Client, pair.server.addr),
	};
	let peer = pair.peer(to);
	let side = peer.side;
	for packet in packets.into_iter().rev() {
		let inbound = Inbound {
			data: BytesMut::from(&packet[..]),
			remote,
			ecn: None,
			tampered: Some(0),
		};
		match now {
			true => peer.inbound.push_front(inbound),
			false => peer.inbound.push_back(inbound),
		}
	}
	if now {
		pair.deliver(side, copies);
	}
}

/// The client moves `moves` times, to a fresh port or with `back` every second time to the one it
/// left, each time sending the server one PING and then a packet of `challenges` PATH_CHALLENGEs,
/// while the server writes `len` bytes and up to `deliver` datagrams reach the client between
/// moves. The client never polls in between, so the server only hears the tiny packets and spends
/// their small anti-amplification budget on what it sends back.
fn rebind(pair: &mut Pair, moves: u8, challenges: u8, back: bool, len: u16, deliver: u8) {
	let left = pair.client.addr;
	let mut challenge = Vec::new();
	for i in 0..challenges {
		paths::Forged::Challenges { token: i, count: 0 }.encode(&mut challenge);
	}
	for i in 0..moves {
		let client = &mut pair.client;
		match back && i % 2 == 1 {
			true => client.addr = left,
			false => client.addr.set_port(client.addr.port().wrapping_add(2).max(1025)),
		}
		client.inbound.clear();
		match client.conn() {
			Some(conn) => conn.local_address_changed(),
			None => return,
		}
		forge(pair, Who::Client, 0, &[0x01], From::Home, 1, true);
		forge(pair, Who::Client, 0, &challenge, From::Home, 1, true);
		pair.write(Who::Server, 0, len);
		pair.poll(Side::Server);
		pair.deliver(Side::Client, usize::from(deliver % 4));
	}
}

/// The plain `op` as an honest run takes it, or `None` for one no correct peer or network does
pub(super) fn honest_plain(op: super::Op) -> Option<super::Op> {
	use super::Op as P;
	Some(match op {
		P::Reset { .. }
		| P::ResetAt { .. }
		| P::Stop { .. }
		| P::Corrupt { .. }
		| P::Inject { .. }
		| P::KeyUpdate { .. } => {
			return None;
		}
		P::ReceiveWindow { who, window } => P::ReceiveWindow {
			who,
			window: window.max(HONEST_WINDOW),
		},
		P::SendWindow { who, window } => P::SendWindow {
			who,
			window: window.max(HONEST_WINDOW),
		},
		op => op,
	})
}

/// `op` as an honest run takes it, or `None` for one no correct peer or network does
fn honest_op(pair: &Pair, op: Op) -> Option<Op> {
	use extensions::Op as E;
	use paths::Op as Q;
	Some(match op {
		Op::Plain(op) => Op::Plain(honest_plain(op)?),
		Op::Extensions(E::Quiesce { .. })
		| Op::Paths(Q::Forge { .. } | Q::Gaps { .. } | Q::NoAckFrequency { .. })
		| Op::Forge { .. }
		| Op::Gaps { .. }
		| Op::Rebind { .. }
		| Op::Close { .. } => return None,
		Op::Paths(Q::AbandonPath { who: Who::Client, path }) => Op::Paths(Q::AbandonPath {
			who: Who::Client,
			path: abandonable(pair, path)?,
		}),
		Op::Paths(Q::AbandonPath { who: Who::Server, .. }) => return None,
		Op::Extensions(E::Rate { who, send, rate }) => Op::Extensions(E::Rate {
			who,
			send,
			rate: rate.max(HONEST_RATE),
		}),
		op => op,
	})
}

/// The index among the client's paths of the one `path` wraps to, if the client has not abandoned
/// it and another path is live at both ends, so abandoning it leaves one the server validated
fn abandonable(pair: &Pair, path: u8) -> Option<u8> {
	let (_, client) = pair.client.conn.as_ref()?;
	let (_, server) = pair.server.conn.as_ref()?;
	let paths = client.paths();
	let index = usize::from(path) % paths.len();
	let live =
		|id| client.path_state(id) == Some(path::State::Live) && server.path_state(id) == Some(path::State::Live);
	let open = !matches!(client.path_state(paths[index]), Some(path::State::Abandoned(_)) | None);
	let other = paths.iter().enumerate().any(|(other, &id)| other != index && live(id));
	(open && other).then(|| u8::try_from(index).unwrap())
}

/// Drain until every byte written arrived, checking neither end closed
#[expect(clippy::panic, reason = "fuzzing must report invariant violations as crashes")]
pub(super) fn deliver_everything(pair: &mut Pair) {
	for _ in 0..HONEST_ROUNDS {
		pair.drain_round();
		if undelivered(pair).is_none() {
			break;
		}
	}
	for peer in [&pair.client, &pair.server] {
		let (_, conn) = peer.conn.as_ref().expect("an honest run lost its connection");
		assert!(conn.error().is_none(), "{:?} closed: {:?}", peer.side, conn.error());
	}
	if let Some((writer, id, read, written)) = undelivered(pair) {
		panic!("{writer:?}'s {id:?} delivered {read} of {written} bytes");
	}
}

/// A stream whose reader has not read all its writer wrote, unless the reader evicted it
fn undelivered(pair: &Pair) -> Option<(Side, StreamId, u64, u64)> {
	pair.sent.iter().find_map(|(&(writer, id), sent)| {
		let reader = match writer {
			Side::Client => &pair.server,
			Side::Server => &pair.client,
		};
		let read = reader.read.get(&id).copied().unwrap_or_default();
		(!reader.evicted.contains(&id) && read < sent.len).then_some((writer, id, read, sent.len))
	})
}

#[cfg(test)]
mod tests {
	use rand::{RngExt, SeedableRng, rngs::StdRng};

	use super::*;

	fn variant(honest: bool) -> Variant {
		Variant {
			extensions: true,
			multipath: true,
			max_paths: 3,
			cid_lifetime: None,
			honest,
		}
	}

	/// An honest run that writes, opens a second path, abandons the first, and writes again
	/// delivers every byte, so the honest checks have something to check
	#[test]
	fn honest_run_delivers() {
		let mut pair = Pair::with_variant(variant(true));
		assert!(pair.handshake());
		let write = || {
			Op::Plain(super::super::Op::Write {
				who: Who::Client,
				stream: 0,
				len: 5000,
			})
		};
		for op in [
			Op::Plain(super::super::Op::Open {
				who: Who::Client,
				uni: false,
			}),
			write(),
			Op::Paths(paths::Op::OpenPath { local: 0 }),
		] {
			apply(&mut pair, op);
		}
		pair.drain();
		let first = abandonable(&pair, 0).expect("the second path is not live at both ends");
		for op in [
			Op::Paths(paths::Op::AbandonPath {
				who: Who::Client,
				path: first,
			}),
			write(),
		] {
			apply(&mut pair, op);
		}
		deliver_everything(&mut pair);
		assert_eq!(pair.server.read[&StreamId(0)], 10_000);
		// The abandoned path is freed once it drained
		pair.drain();
		assert_eq!(pair.server.conn().unwrap().paths().len(), 1);
	}

	/// Forged plain frames reach the peer: ACK_FREQUENCY and IMMEDIATE_ACK leave it open, and a
	/// PATH_ACK with gaps and ECN counts of packets never sent closes it
	#[test]
	fn forged_plain_frames_reach_the_peer() {
		let mut pair = Pair::with_variant(variant(false));
		assert!(pair.handshake());
		pair.drain();
		let forge = |frames| Op::Forge {
			who: Who::Client,
			on: 0,
			frames,
			from: From::Known,
			copies: 0,
			now: true,
		};
		apply(
			&mut pair,
			forge(vec![
				Plain::ImmediateAck,
				Plain::AckFrequency {
					sequence: 9,
					threshold: 3,
					max_ack_delay: 25_000,
					reordering: 2,
				},
				Plain::Ping,
			]),
		);
		pair.drain();
		assert!(!pair.server.conn().unwrap().is_closed());

		apply(
			&mut pair,
			forge(vec![Plain::Ack {
				path: Some(0),
				largest: u16::MAX,
				first: 0,
				gaps: 2,
				gap: 3,
				run: 1,
				delay: 0,
				ecn: Some((1, 0, 1)),
			}]),
		);
		pair.drain();
		assert!(pair.server.conn().unwrap().is_closed());
	}

	/// Random honest runs at every path limit, with and without rotating connection IDs at each
	/// lifetime, end connected with every byte read, so the honest mode's ops are ones correct
	/// peers survive
	#[test]
	fn honest_runs_deliver() {
		let mut rng = StdRng::seed_from_u64(0);
		for limit in 0..LIMITS.len() as u8 {
			for run_index in 0..8u8 {
				let rotate = match run_index % 2 {
					0 => 0,
					_ => ROTATE | (run_index / 2 % LIFETIMES_MS.len() as u8) << 4,
				};
				let mut data = vec![HONEST | rotate | limit << 2];
				data.extend((0..2048).map(|_| rng.random::<u8>()));
				run(&data);
			}
		}
	}
}
