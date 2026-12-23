//! Test support, enabled by the `_fuzz` feature: fuzz target bodies and their seeds, plus the
//! plaintext crypto and sent-packet storage the benches run on.
//!
//! Each `pub fn` here is one target: it takes raw fuzzer bytes and drives a parser or
//! a state machine with them. The bodies live in the crate rather than in
//! the root `fuzz/` package's shims because the frame decoder and the stream state are private,
//! and because the tests below replay them on stable, which is what turns a crash the
//! fuzzer found into a regression `just check` runs.
//!
//! `packet`, `params`, `streamid`, and `streams` are ported from upstream quinn's
//! `fuzz/fuzz_targets/`. It tracks the crate's internals, so it can change in any release. See `fuzz/README.md`
//! for the workflow.
//!
//! [`Plaintext`] is the crypto the `connection` target and the benchmarks run on, and
//! [`SentPackets`] is the sent-packet storage its benchmark drives.

mod bench;
mod connection;
mod endpoint;
mod plaintext;

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use arbitrary::{Arbitrary, Unstructured};
use bytes::{Bytes, BytesMut};
use rand::{Rng, SeedableRng, rngs::StdRng};

use crate::{
	ConnectionId, Dir, MAX_CID_SIZE, RESET_TOKEN_SIZE, Side, StreamId, VarInt,
	coding::BufMutExt,
	connection::{Retransmits, Streams, StreamsState},
	frame::{self, Frame, FrameType},
	packet::{FixedLengthConnectionIdParser, PartialDecode},
	transport_parameters::{PreferredAddress, TransportParameters},
};

#[cfg(feature = "_fuzz")]
pub use crate::connection::BenchSentPackets as SentPackets;
pub use crate::connection::mux::fuzz::mux_wire;
pub use bench::{Protection, TokenLog, ack_receive_timestamps, decode_frames, stream_frames};
pub use connection::connection;
pub use endpoint::endpoint;
pub use plaintext::Plaintext;

/// Whether `conn` is still handshaking, for the benches to wait out.
pub fn is_handshaking(conn: &crate::connection::Connection) -> bool {
	conn.is_handshaking()
}

/// Sets the most paths each of `transport`'s connections keeps (RFC 10069 multipath), or `None` to
/// refuse it, for the benches to count connections that negotiate it.
///
/// Behind the private `_multipath` feature: the path limit is otherwise crate-private until
/// kuic's public path API replaces this.
#[cfg(feature = "_multipath")]
pub fn set_max_paths(transport: &mut crate::transport::Config, paths: Option<std::num::NonZeroU8>) {
	transport.max_paths = paths;
}

/// The path limit `conn` negotiated multipath with, once it moved to the many-path route, or `None`
/// on one path, for the benches to check what a row counts.
///
/// Behind the private `_multipath` feature, like [`set_max_paths`].
#[cfg(feature = "_multipath")]
pub fn max_paths(conn: &crate::connection::Connection) -> Option<std::num::NonZeroU8> {
	conn.max_paths()
}

/// Opens a path on `conn` from local end `local` to `remote`, a backup when `backup`, returning
/// whether it opened, for the benches to count a connection holding a second path.
///
/// Behind the private `_multipath` feature, like [`set_max_paths`].
#[cfg(feature = "_multipath")]
pub fn open_path(
	conn: &mut crate::connection::Connection,
	now: crate::Instant,
	local: u32,
	remote: std::net::SocketAddr,
	backup: bool,
) -> bool {
	let mut open = crate::path::Open::new(crate::path::Local(local), remote);
	if backup {
		open.status = crate::path::Status::Backup;
	}
	conn.open_path(now, open).is_ok()
}

/// How many of `conn`'s paths are live, for the benches to wait out a path's validation.
///
/// Behind the private `_multipath` feature, like [`set_max_paths`].
#[cfg(feature = "_multipath")]
pub fn live_paths(conn: &crate::connection::Connection) -> usize {
	conn.paths()
		.into_iter()
		.filter(|&id| conn.path_state(id) == Some(crate::path::State::Live))
		.count()
}

/// Counts send streams whose frames may still be unacknowledged.
pub fn send_streams(conn: &mut crate::connection::Connection) -> usize {
	conn.streams().send_streams()
}

/// Counts remote streams still occupying receive state in the given direction.
pub fn remote_open_streams(conn: &mut crate::connection::Connection, dir: Dir) -> u64 {
	conn.streams().remote_open_streams(dir)
}

/// Pins every packet to `mtu`, so black hole detection cannot shrink them.
///
/// # Panics
/// When `mtu` is outside the valid UDP payload range for QUIC.
pub fn pin_mtu(transport: &mut crate::transport::Config, mtu: u16) {
	assert!((crate::INITIAL_MTU..=crate::MAX_UDP_PAYLOAD).contains(&mtu));
	transport.initial_mtu = mtu;
	transport.min_mtu = mtu;
}

/// One fuzz target body: it returns whether the input got past the first parse, which
/// is what [`seeds`] is checked against.
pub type Target = fn(&[u8]) -> bool;

/// Every target, by the name its `fuzz/fuzz_targets/kuic/` shim and corpus directory use.
pub const TARGETS: &[(&str, Target)] = &[
	("packet", packet),
	("params", params),
	("streamid", streamid),
	("streams", streams),
	("frame", frame),
	("connection", connection),
	("endpoint", endpoint),
	("mux_wire", mux_wire),
];

/// A cid length byte, a grease byte, and a datagram: the unprotected packet header.
///
/// The decoded packet is the bytes just before the coalesced remainder, and any bytes before
/// it start with a 0-RTT packet, which the decode skips.
pub fn packet(data: &[u8]) -> bool {
	let [cid_len, grease, packet @ ..] = data else {
		return false;
	};
	let cid_len = *cid_len as usize % (MAX_CID_SIZE + 1);
	let len = packet.len();

	let Ok((decoded, rest)) = PartialDecode::new(
		BytesMut::from(packet),
		&FixedLengthConnectionIdParser::new(cid_len),
		grease & 1 == 1,
	) else {
		return false;
	};

	let end = len - rest.map_or(0, |rest| rest.len());
	let skipped = end.checked_sub(decoded.len()).expect("the decode invented bytes");
	assert_eq!(decoded.data(), &packet[skipped..end], "the decode moved bytes");
	// A long header (0x80) with the 0-RTT type (0x10 of the type bits 0x30)
	assert!(
		skipped == 0 || packet[0] & 0xb0 == 0x90,
		"the decode skipped a packet that is not 0-RTT"
	);
	true
}

/// A side byte and a transport parameter block.
///
/// Whatever decodes re-encodes to a block that decodes to the same parameters.
pub fn params(data: &[u8]) -> bool {
	let Some((side, mut data)) = data.split_first() else {
		return false;
	};
	let side = if side & 1 == 0 { Side::Client } else { Side::Server };

	let Ok(params) = TransportParameters::read(side, &mut data) else {
		return false;
	};

	let mut encoded = Vec::new();
	params.write(&mut encoded);
	let decoded =
		TransportParameters::read(side, &mut encoded.as_slice()).expect("re-encoded parameters did not decode");
	assert_eq!(params, decoded, "parameters changed across a re-encode");
	true
}

/// A stream id built from an initiator, a direction, and an index keeps all three.
pub fn streamid(data: &[u8]) -> bool {
	let mut u = Unstructured::new(data);
	let (Ok(side), Ok(dir), Ok(index)) = (
		u.arbitrary::<bool>(),
		u.arbitrary::<bool>(),
		// A stream id is a 62-bit varint whose low two bits carry side and direction.
		u.int_in_range(0..=(1u64 << 60) - 1),
	) else {
		return false;
	};
	let side = if side { Side::Server } else { Side::Client };
	let dir = if dir { Dir::Uni } else { Dir::Bi };

	let id = StreamId::new(side, dir, index);
	assert_eq!(id.initiator(), side);
	assert_eq!(id.dir(), dir);
	assert_eq!(id.index(), index);
	true
}

/// The limits a [`streams`] run starts from.
#[derive(Arbitrary, Debug)]
struct StreamLimits {
	server: bool,
	max_remote_uni: u16,
	max_remote_bi: u16,
	send_window: u16,
	receive_window: u16,
	stream_receive_window: u16,
	uni: bool,
}

/// One step of a [`streams`] run.
#[derive(Arbitrary, Debug)]
enum StreamOp {
	Open,
	Accept {
		uni: bool,
	},
	Finish {
		id: u64,
	},
	ReceivedStopSending {
		id: u64,
		error_code: u64,
	},
	ReceivedReset {
		id: u64,
		error_code: u64,
		final_offset: u64,
		reliable_size: Option<u64>,
	},
	Reset {
		id: u64,
	},
}

/// An op sequence against a bare `StreamsState`, without a connection around it.
pub fn streams(data: &[u8]) -> bool {
	let mut u = Unstructured::new(data);
	let Ok(limits) = StreamLimits::arbitrary(&mut u) else {
		return false;
	};

	let side = if limits.server { Side::Server } else { Side::Client };
	let dir = if limits.uni { Dir::Uni } else { Dir::Bi };
	let mut pending = Retransmits::default();
	let mut state = StreamsState::new(
		side,
		limits.max_remote_uni.into(),
		limits.max_remote_bi.into(),
		limits.send_window.into(),
		limits.receive_window.into(),
		limits.stream_receive_window.into(),
	);

	while !u.is_empty() {
		let Ok(op) = StreamOp::arbitrary(&mut u) else {
			break;
		};
		match op {
			StreamOp::Open => {
				Streams::new(&mut state, &mut pending, false).open(dir, Default::default());
			}
			StreamOp::Accept { uni } => {
				let dir = if uni { Dir::Uni } else { Dir::Bi };
				Streams::new(&mut state, &mut pending, false).accept(dir);
			}
			StreamOp::Finish { id } => {
				let _ = crate::send::Stream::new(StreamId(id), &mut state, &mut pending, false).finish();
			}
			StreamOp::ReceivedStopSending { id, error_code } => {
				let _ = state.received_stop_sending(StreamId(id), varint(error_code), &mut pending);
			}
			StreamOp::ReceivedReset {
				id,
				error_code,
				final_offset,
				reliable_size,
			} => {
				let _ = state.received_reset(
					frame::ResetStream {
						id: StreamId(id),
						error_code: varint(error_code),
						final_offset: varint(final_offset),
						reliable_size: reliable_size.map(varint),
					},
					&mut pending,
				);
			}
			StreamOp::Reset { id } => {
				let _ = crate::send::Stream::new(StreamId(id), &mut state, &mut pending, false).reset(0u32.into());
			}
		}
	}
	true
}

/// A decrypted packet payload: every frame `frame::Iter` yields, until one fails, decoded both
/// with multipath negotiated and without.
///
/// An ACK's or PATH_ACK's ranges walk downward from its largest acknowledged packet without
/// overlapping, which is what the decoder's block scan promises the iterator. Without
/// multipath, the decoder yields the same frames, field for field, up to the first of RFC
/// 10069's, which fails there as an unknown type.
pub fn frame(data: &[u8]) -> bool {
	let payload = Bytes::copy_from_slice(data);
	let Ok(mut with) = frame::Iter::new(payload.clone(), true) else {
		return false;
	};
	let mut without = Some(frame::Iter::new(payload, false).expect("the same payload"));
	// What any type the decoder does not know fails with
	let unknown = frame::Iter::new(Bytes::from_static(&[0x40, 0x3d]), false)
		.expect("not empty")
		.next()
		.expect("one frame")
		.expect_err("an unknown type")
		.reason;

	let mut decoded = false;
	while let Some((frame, size)) = with.next_with_size() {
		let ty = match &frame {
			Ok(frame) => Some(frame.ty()),
			Err(err) => err.ty,
		};
		if let Some(iter) = &mut without {
			let (other, other_size) = iter.next_with_size().expect("frames end at the same place");
			if ty.is_some_and(|ty| MULTIPATH_FRAME_TYPES.contains(&ty)) {
				let err = other.expect_err("an RFC 10069 frame decoded without multipath");
				assert_eq!(
					(err.ty, err.reason),
					(ty, unknown),
					"refused other than as an unknown type"
				);
				assert!(iter.next().is_none(), "decoding went on past a refused frame");
				without = None;
			} else {
				// `Debug` shows every decoded field, or the error's type and reason
				assert_eq!(
					(format!("{other:?}"), other_size),
					(format!("{frame:?}"), size),
					"multipath changed how an RFC 9000 frame decodes"
				);
			}
		}

		let Ok(frame) = frame else {
			return false;
		};
		decoded = true;

		let ack = match frame {
			Frame::Ack(ack) => ack,
			Frame::PathAck(ack) => ack.into(),
			_ => continue,
		};
		let mut floor = ack.largest + 1;
		for range in ack.iter() {
			assert!(range.end() < &floor, "ACK ranges overlap or ascend");
			floor = *range.start();
		}
		if let Some(timestamps) = ack.receive_timestamps() {
			let mut latest = u64::MAX;
			for (packet, time) in timestamps {
				assert!(packet <= ack.largest, "timestamp exceeds the largest ACKed packet");
				assert!(time <= latest, "timestamps are out of arrival order");
				latest = time;
			}
		}
	}
	decoded
}

/// RFC 10069's frame types and draft-ietf-quic-receive-ts's PATH_ACK_RECEIVE_TIMESTAMPS, which
/// decode only with multipath
const MULTIPATH_FRAME_TYPES: [FrameType; 12] = [
	FrameType::PATH_ACK,
	FrameType::PATH_ACK_ECN,
	FrameType::PATH_ACK_RECEIVE_TIMESTAMPS,
	FrameType::PATH_ACK_RECEIVE_TIMESTAMPS_ECN,
	FrameType::PATH_ABANDON,
	FrameType::PATH_STATUS_BACKUP,
	FrameType::PATH_STATUS_AVAILABLE,
	FrameType::PATH_NEW_CONNECTION_ID,
	FrameType::PATH_RETIRE_CONNECTION_ID,
	FrameType::MAX_PATH_ID,
	FrameType::PATHS_BLOCKED,
	FrameType::PATH_CIDS_BLOCKED,
];

/// Truncate a fuzzer integer into the varint range.
fn varint(x: u64) -> VarInt {
	VarInt(x & VarInt::MAX.0)
}

/// A seed for one target.
pub struct Seed {
	/// The target whose corpus it belongs in.
	pub target: &'static str,
	/// The bytes to feed the target.
	pub data: Vec<u8>,
}

/// The inputs the fuzzer starts from.
///
/// Generated rather than committed so the corpus follows the code instead of rotting
/// next to it. `just rs fuzz` writes these out before each run; the tests below replay
/// them.
pub fn seeds() -> Vec<Seed> {
	let mut seeds = Vec::new();

	// Real datagrams from a handshake and a short exchange, so the packet target starts
	// from every header form the endpoints actually send.
	let datagrams = connection::datagrams();
	seeds.extend(endpoint::seeds(&datagrams));
	for datagram in datagrams {
		let mut data = vec![connection::CID_LEN as u8, 0];
		data.extend_from_slice(&datagram);
		seeds.push(Seed { target: "packet", data });
	}

	for side in [Side::Client, Side::Server] {
		let mut data = vec![side as u8];
		transport_parameters(side).write(&mut data);
		seeds.push(Seed { target: "params", data });
	}

	seeds.push(Seed {
		target: "streamid",
		data: vec![1, 0, 7, 0, 0, 0, 0, 0, 0, 0],
	});

	for ty in frame_types() {
		for fill in FRAME_FILLS {
			seeds.push(Seed {
				target: "frame",
				data: frame_seed(ty, fill),
			});
		}
	}
	for ecn in [
		None,
		Some(frame::EcnCounts {
			ect0: 3,
			ect1: 2,
			ce: 1,
		}),
	] {
		let mut ranges = crate::range_set::ArrayRangeSet::new();
		ranges.insert(0..6);
		let mut data = Vec::new();
		frame::Ack::encode(0, &ranges, ecn.as_ref(), true, &mut data);
		frame::ReceiveTimestamps::encode(5, [(3, 500), (2, 499), (5, 490)].into_iter(), 64, &mut data);
		seeds.push(Seed { target: "frame", data });
	}

	seeds.extend(crate::connection::mux::fuzz::seeds());

	// The op-sequence targets read `arbitrary` structures, which have no byte layout
	// worth writing by hand, so they start from noise of a few sizes.
	for target in ["streams", "connection"] {
		for (seed, len) in [64, 256, 1024].into_iter().enumerate() {
			let mut data = vec![0; len];
			StdRng::seed_from_u64(seed as u64).fill_bytes(&mut data);
			if target == "connection" {
				// The extensions' run on the one-path route, whatever its noise drew for the mode
				let mut extended = [connection::EXTENSIONS, &data].concat();
				extended[connection::EXTENSIONS.len()] &= !connection::MULTIPATH_MODE;
				seeds.push(Seed { target, data: extended });
				// The extensions' run that negotiates multipath, whose injected datagrams carry ECN
				let mut multipath = [connection::EXTENSIONS, &data].concat();
				multipath[connection::EXTENSIONS.len()] |= connection::MULTIPATH_MODE;
				seeds.push(Seed {
					target,
					data: multipath,
				});
				// The run that opens and abandons extra paths
				seeds.push(Seed {
					target,
					data: [connection::PATHS, &data].concat(),
				});
				// The hostile run at whatever its noise drew for the mode, and honest
				seeds.push(Seed {
					target,
					data: [connection::HOSTILE, &data].concat(),
				});
				let mut honest = [connection::HOSTILE, &data].concat();
				honest[connection::HOSTILE.len()] |= connection::HONEST;
				seeds.push(Seed { target, data: honest });
				// The run whose links go down while data fails over
				seeds.push(Seed {
					target,
					data: [connection::FAILOVER, &data].concat(),
				});
			}
			seeds.push(Seed { target, data });
		}
	}

	seeds
}

/// Parameters with every field set that `side` may receive: a client also gets the
/// server-only ones.
fn transport_parameters(side: Side) -> TransportParameters {
	let mut params = TransportParameters {
		initial_src_cid: Some(ConnectionId::new(&[0x01; 8])),
		initial_max_data: 1_000_000u32.into(),
		initial_max_stream_data_bidi_local: 100_000u32.into(),
		initial_max_stream_data_bidi_remote: 100_000u32.into(),
		initial_max_stream_data_uni: 100_000u32.into(),
		initial_max_streams_bidi: 16u32.into(),
		initial_max_streams_uni: 16u32.into(),
		max_idle_timeout: 30_000u32.into(),
		active_connection_id_limit: 4u32.into(),
		max_datagram_frame_size: Some(1200u32.into()),
		disable_active_migration: true,
		grease_quic_bit: true,
		min_ack_delay: Some(2_000u32.into()),
		max_receive_timestamps_per_ack: 32u32.into(),
		receive_timestamps_exponent: 3u32.into(),
		reset_stream_at: true,
		initial_max_path_id: Some(crate::path::Id(4)),
		address_discovery: Some(crate::transport_parameters::AddressDiscovery::Both),
		..TransportParameters::default()
	};
	if side.is_client() {
		params.original_dst_cid = Some(ConnectionId::new(&[0x02; 8]));
		params.retry_src_cid = Some(ConnectionId::new(&[0x03; 8]));
		params.stateless_reset_token = Some([0xab; RESET_TOKEN_SIZE].into());
		params.preferred_address = Some(PreferredAddress {
			address_v4: Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 42)),
			address_v6: Some(SocketAddrV6::new(Ipv6Addr::LOCALHOST, 24, 0, 0)),
			connection_id: ConnectionId::new(&[0x04]),
			stateless_reset_token: [0xcd; RESET_TOKEN_SIZE].into(),
		});
	}
	params
}

/// Every frame type the decoder dispatches: RFC 9000's, RESET_STREAM_AT, IMMEDIATE_ACK,
/// DATAGRAM, ACK_FREQUENCY, ACK_RECEIVE_TIMESTAMPS, OBSERVED_ADDRESS, and RFC 10069's.
fn frame_types() -> impl Iterator<Item = u64> {
	(0x00..=0x1f)
		.chain([0x24, 0x30, 0x31, 0x3e, 0x3f, 0xaf])
		.chain(0x3e75..=0x3e7c)
		.chain([0x9f81a6, 0x9f81a7])
		.chain([0x03178307, 0x03178308, 0x03178309, 0x0317830a])
}

/// Repeating one byte gives every field a small valid value: 0x00 an empty ACK block,
/// 0x01 a valid NEW_CONNECTION_ID length. The leftover bytes decode as PADDING or PING.
const FRAME_FILLS: [u8; 2] = [0x00, 0x01];

fn frame_seed(ty: u64, fill: u8) -> Vec<u8> {
	let mut data = Vec::new();
	data.write_var(ty);
	data.extend(std::iter::repeat_n(fill, 40));
	data
}

#[cfg(test)]
mod tests {
	use super::*;

	use std::collections::BTreeSet;

	fn target(name: &str) -> Target {
		TARGETS
			.iter()
			.find(|(target, _)| *target == name)
			.unwrap_or_else(|| panic!("no such target: {name}"))
			.1
	}

	/// Every seed runs, and every target has a seed that gets past its first parse.
	///
	/// The second half is the point: a corpus that parses nothing leaves the fuzzer
	/// mutating noise against an early `return`.
	#[test]
	fn seeds_reach_every_target() {
		let mut parsed = BTreeSet::new();
		for seed in seeds() {
			if target(seed.target)(&seed.data) {
				parsed.insert(seed.target);
			}
		}

		let missing: Vec<_> = TARGETS
			.iter()
			.map(|(name, _)| *name)
			.filter(|name| !parsed.contains(name))
			.collect();
		assert!(missing.is_empty(), "no seed parses for {missing:?}");
	}

	/// Every frame type the decoder knows has a seed that decodes.
	#[test]
	fn seeds_reach_every_frame() {
		let missing: Vec<_> = frame_types()
			.filter(|&ty| !FRAME_FILLS.iter().any(|&fill| frame(&frame_seed(ty, fill))))
			.collect();
		assert!(missing.is_empty(), "no frame seed decodes for {missing:02x?}");
	}

	/// Multipath changes how no one- or two-byte frame type decodes but RFC 10069's, which fail
	/// without it as unknown types; `frame` asserts both.
	#[test]
	fn multipath_changes_only_its_frames() {
		for ty in 0..=0x3fff {
			for fill in FRAME_FILLS {
				frame(&frame_seed(ty, fill));
			}
		}
	}

	/// Replay the crash inputs committed under `fuzz/regressions/`, so a bug the fuzzer
	/// found stays fixed on the stable toolchain, in the suite CI already runs.
	#[test]
	fn regressions() {
		let root =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join("fuzz/regressions");

		for (name, target) in TARGETS {
			// Nothing has crashed yet for this target; `fuzz/README.md` says what to
			// drop in here when something does.
			let dir = root.join(name);
			// Skip only a missing directory, so an unreadable one fails instead of passing empty.
			if !dir.try_exists().expect("could not check the regression directory") {
				continue;
			}
			let entries = std::fs::read_dir(&dir).expect("could not read the regression directory");

			for entry in entries {
				let path = entry.expect("could not read the regression directory").path();
				if path.extension().is_some_and(|ext| ext == "md") {
					continue;
				}
				let data = std::fs::read(&path).expect("could not read a regression input");
				target(&data);
				// The plain run negotiates multipath since the many-path route landed, and the
				// inputs found before then crashed the one-path route, so each replays on both
				if *name == "connection"
					&& !data.starts_with(connection::EXTENSIONS)
					&& !data.starts_with(connection::PATHS)
					&& !data.starts_with(connection::HOSTILE)
					&& !data.starts_with(connection::FAILOVER)
				{
					connection::connection_on_one_path(&data);
				}
			}
		}
	}
}
