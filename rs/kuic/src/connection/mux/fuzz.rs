use super::*;
use crate::fuzz::Seed;

/// How far the clock moves between records, so the idle, keep-alive, and RTT timers fire.
const STEP: Duration = Duration::from_millis(250);

/// A mode byte, then QMux bytes for a fresh connection of the version and side it picks.
///
/// Mode bit 0 picks the side under test, bit 1 decodes the rest as one transport parameter
/// block instead, and the bits above pick the version. Otherwise the rest is records (one frame
/// each on draft-00), each behind a two-byte big-endian length, handed to the connection in order
/// as a peer would send them. After each, the connection writes, runs its due timers, and has its
/// streams and datagrams read. Every frame decodes by consuming bytes, and transport parameters
/// that decode re-encode to the bytes they canonicalize to.
pub fn mux_wire(data: &[u8]) -> bool {
	let Some((&mode, data)) = data.split_first() else {
		return false;
	};
	let version = Version::ALL[usize::from(mode >> 2) % Version::ALL.len()];
	let side = if mode & 1 == 0 { Side::Client } else { Side::Server };
	if mode & 2 != 0 {
		return decode_params(!side, version, Bytes::copy_from_slice(data));
	}

	replay(version, side, data).parsed
}

/// A connection after [`mux_wire`]'s records, with the streams it accepted
struct Replay {
	conn: Connection,
	accepted: Vec<crate::StreamId>,
	/// Whether any record started with a frame
	parsed: bool,
}

fn replay(version: Version, side: Side, mut rest: &[u8]) -> Replay {
	let mut now = Instant::ZERO;
	let mut replay = Replay {
		conn: Connection::new(config(version), side, now),
		accepted: Vec::new(),
		parsed: false,
	};
	while let [high, low, tail @ ..] = rest {
		let len = usize::from(u16::from_be_bytes([*high, *low])).min(tail.len());
		let (record, tail) = tail.split_at(len);
		rest = tail;
		let record = Bytes::copy_from_slice(record);
		replay.parsed |= decode_frames(!side, version, record.clone());
		replay.conn.handle_record(record, now);
		now = now.saturating_add(STEP);
		drive(&mut replay.conn, now, &mut replay.accepted);
	}
	replay
}

/// Write everything due, run the timers, and read every stream and datagram that arrived.
fn drive(conn: &mut Connection, now: Instant, accepted: &mut Vec<crate::StreamId>) {
	let waiter = kio::Waiter::noop();
	if conn.poll_timeout().is_some_and(|timeout| timeout <= now) {
		conn.handle_timeout(now);
	}
	while conn.poll_transmit(&waiter, now).is_ready() {
		conn.transmitted();
	}
	for dir in [Dir::Uni, Dir::Bi] {
		while let Some(id) = conn.streams().accept(dir) {
			accepted.push(id);
		}
	}
	for &id in accepted.iter() {
		let mut recv = conn.recv_stream(id);
		if let Poll::Ready(Ok(mut lease)) = recv.try_lease(1) {
			lease.advance(lease.remaining());
			recv.release(lease);
		}
	}
	while let Poll::Ready(Ok(_)) = conn.datagrams().poll_recv(&waiter) {}
}

/// Whether `record` starts with a frame, checking each frame it holds and any parameters in them.
fn decode_frames(side: Side, version: Version, mut record: Bytes) -> bool {
	let mut parsed = false;
	while !record.is_empty() {
		let before = record.len();
		let Ok(Some(frame)) = wire::next_frame(&mut record) else {
			break;
		};
		assert!(record.len() < before, "a frame consumed nothing");
		parsed = true;
		if let wire::Frame::TransportParameters(params) = frame {
			decode_params(side, version, params);
		}
	}
	parsed
}

fn decode_params(side: Side, version: Version, data: Bytes) -> bool {
	let Ok(params) = Params::decode(side, version, data) else {
		return false;
	};
	let mut encoded = Vec::new();
	params.encode(&mut encoded);
	let decoded = Params::decode(side, version, Bytes::copy_from_slice(&encoded)).expect("re-encoded QMux parameters");
	let mut canonical = Vec::new();
	decoded.encode(&mut canonical);
	assert_eq!(encoded, canonical, "parameter encoding did not stabilize");
	true
}

fn config(version: Version) -> Config {
	Config {
		version,
		..Config::default()
	}
}

/// Per version and side: the peer's parameters alone, and the records a peer sends while it
/// opens, writes, finishes, and resets streams, sends a datagram, and closes.
pub(crate) fn seeds() -> Vec<Seed> {
	let mut seeds = Vec::new();
	for (index, &version) in Version::ALL.iter().enumerate() {
		for side in [Side::Client, Side::Server] {
			let mode = (index as u8) << 2 | (side == Side::Server) as u8;

			let mut data = vec![mode | 2];
			Connection::new(config(version), !side, Instant::ZERO)
				.local_params()
				.encode(&mut data);
			seeds.push(Seed {
				target: "mux_wire",
				data,
			});

			let mut data = vec![mode];
			for record in traffic(version, side) {
				let len = u16::try_from(record.len()).expect("a seed record fits a two-byte length");
				data.extend_from_slice(&len.to_be_bytes());
				data.extend_from_slice(&record);
			}
			seeds.push(Seed {
				target: "mux_wire",
				data,
			});
		}
	}
	seeds
}

/// The records a peer of the connection on `side` sends it through a short scripted exchange.
fn traffic(version: Version, side: Side) -> Vec<Bytes> {
	let now = Instant::ZERO;
	let mut conn = Connection::new(config(version), side, now);
	let mut peer = Connection::new(config(version), !side, now);
	let mut records = Vec::new();
	let mut exchange = |conn: &mut Connection, peer: &mut Connection| {
		loop {
			let mut idle = true;
			while let Some(record) = peer.transmit(now) {
				records.push(record.clone());
				conn.handle_record(record, now);
				idle = false;
			}
			while let Some(record) = conn.transmit(now) {
				peer.handle_record(record, now);
				idle = false;
			}
			if idle {
				return;
			}
		}
	};
	exchange(&mut conn, &mut peer);

	let uni = peer.streams().open(Dir::Uni, send::Options::default()).unwrap();
	assert_eq!(
		peer.send_stream(uni).try_write(&mut &[0x75; 3000][..]),
		Poll::Ready(Ok(3000))
	);
	peer.send_stream(uni).finish().unwrap();
	let bi = peer.streams().open(Dir::Bi, send::Options::default()).unwrap();
	assert_eq!(
		peer.send_stream(bi).try_write(&mut &[0x62; 100][..]),
		Poll::Ready(Ok(100))
	);
	exchange(&mut conn, &mut peer);
	peer.send_stream(bi).reset(VarInt::from_u32(7)).unwrap();
	if version.uses_records() {
		peer.datagrams()
			.send(&[0x64; 200][..], send::Options::default())
			.unwrap();
	}
	exchange(&mut conn, &mut peer);
	peer.close(VarInt::from_u32(1), "done".into());
	exchange(&mut conn, &mut peer);
	records
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Each traffic seed delivers both streams and the peer's close, so the corpus starts past
	/// the handshake on every version and side.
	#[test]
	fn traffic_reaches_streams_and_close() {
		for &version in Version::ALL {
			for side in [Side::Client, Side::Server] {
				let mut data = Vec::new();
				for record in traffic(version, side) {
					data.extend_from_slice(&(record.len() as u16).to_be_bytes());
					data.extend_from_slice(&record);
				}
				let replay = replay(version, side, &data);
				assert_eq!(replay.accepted.len(), 2, "{version:?} {side:?}");
				assert!(
					matches!(replay.conn.error(), Some(ConnectionError::ApplicationClosed(_))),
					"{version:?} {side:?}: {:?}",
					replay.conn.error()
				);
			}
		}
	}
}
