use std::{
	fmt::{self, Write},
	mem,
	net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
	ops::{Range, RangeInclusive},
};

use bytes::{Buf, BufMut, Bytes};
use tinyvec::TinyVec;

use crate::{
	Dir, MAX_CID_SIZE, RESET_TOKEN_SIZE, ResetToken, StreamId, TransportError, TransportErrorCode, VarInt,
	coding::{self, BufExt, BufMutExt, UnexpectedEnd},
	range_set::ArrayRangeSet,
	shared::{ConnectionId, EcnCodepoint},
};

/// A QUIC frame type
#[derive(Copy, Clone, Eq, PartialEq)]
pub(crate) struct FrameType(u64);

impl FrameType {
	fn stream(self) -> Option<StreamInfo> {
		if STREAM_TYS.contains(&self.0) {
			Some(StreamInfo(self.0 as u8))
		} else {
			None
		}
	}
	fn datagram(self) -> Option<DatagramInfo> {
		if DATAGRAM_TYS.contains(&self.0) {
			Some(DatagramInfo(self.0 as u8))
		} else {
			None
		}
	}
}

impl coding::Codec for FrameType {
	fn decode<B: Buf>(buf: &mut B) -> coding::Result<Self> {
		Ok(Self(buf.get_var()?))
	}
	fn encode<B: BufMut>(&self, buf: &mut B) {
		buf.write_var(self.0);
	}
}

pub(crate) trait FrameStruct {
	/// Smallest number of bytes this type of frame is guaranteed to fit within.
	const SIZE_BOUND: usize;
}

macro_rules! frame_types {
    {$($name:ident = $val:expr,)*} => {
        impl FrameType {
            $(pub(crate) const $name: FrameType = FrameType($val);)*
        }

        impl fmt::Debug for FrameType {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self.0 {
                    $($val => f.write_str(stringify!($name)),)*
                    _ => write!(f, "Type({:02x})", self.0)
                }
            }
        }

        impl fmt::Display for FrameType {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self.0 {
                    $($val => f.write_str(stringify!($name)),)*
                    x if STREAM_TYS.contains(&x) => f.write_str("STREAM"),
                    x if DATAGRAM_TYS.contains(&x) => f.write_str("DATAGRAM"),
                    _ => write!(f, "<unknown {:02x}>", self.0),
                }
            }
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
struct StreamInfo(u8);

impl StreamInfo {
	fn fin(self) -> bool {
		self.0 & 0x01 != 0
	}
	fn len(self) -> bool {
		self.0 & 0x02 != 0
	}
	fn off(self) -> bool {
		self.0 & 0x04 != 0
	}
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
struct DatagramInfo(u8);

impl DatagramInfo {
	fn len(self) -> bool {
		self.0 & 0x01 != 0
	}
}

frame_types! {
	PADDING = 0x00,
	PING = 0x01,
	ACK = 0x02,
	ACK_ECN = 0x03,
	RESET_STREAM = 0x04,
	STOP_SENDING = 0x05,
	CRYPTO = 0x06,
	NEW_TOKEN = 0x07,
	// STREAM
	MAX_DATA = 0x10,
	MAX_STREAM_DATA = 0x11,
	MAX_STREAMS_BIDI = 0x12,
	MAX_STREAMS_UNI = 0x13,
	DATA_BLOCKED = 0x14,
	STREAM_DATA_BLOCKED = 0x15,
	STREAMS_BLOCKED_BIDI = 0x16,
	STREAMS_BLOCKED_UNI = 0x17,
	NEW_CONNECTION_ID = 0x18,
	RETIRE_CONNECTION_ID = 0x19,
	PATH_CHALLENGE = 0x1a,
	PATH_RESPONSE = 0x1b,
	CONNECTION_CLOSE = 0x1c,
	APPLICATION_CLOSE = 0x1d,
	HANDSHAKE_DONE = 0x1e,
	// https://datatracker.ietf.org/doc/html/draft-ietf-quic-reliable-stream-reset#section-4
	RESET_STREAM_AT = 0x24,
	// ACK Frequency
	ACK_FREQUENCY = 0xaf,
	IMMEDIATE_ACK = 0x1f,
	// draft-ietf-quic-address-discovery-01 §4.1
	OBSERVED_ADDRESS_V4 = 0x9f81a6,
	OBSERVED_ADDRESS_V6 = 0x9f81a7,
	// https://www.ietf.org/archive/id/draft-ietf-quic-receive-ts-03.html#section-4
	ACK_RECEIVE_TIMESTAMPS = 0x03178307,
	ACK_RECEIVE_TIMESTAMPS_ECN = 0x03178308,
	// https://www.rfc-editor.org/rfc/rfc10069#section-4
	PATH_ACK = 0x3e,
	PATH_ACK_ECN = 0x3f,
	PATH_ABANDON = 0x3e75,
	PATH_STATUS_BACKUP = 0x3e76,
	PATH_STATUS_AVAILABLE = 0x3e77,
	PATH_NEW_CONNECTION_ID = 0x3e78,
	PATH_RETIRE_CONNECTION_ID = 0x3e79,
	MAX_PATH_ID = 0x3e7a,
	PATHS_BLOCKED = 0x3e7b,
	PATH_CIDS_BLOCKED = 0x3e7c,
	// https://www.ietf.org/archive/id/draft-ietf-quic-receive-ts-03.html#section-5, which draft-04 keeps
	PATH_ACK_RECEIVE_TIMESTAMPS = 0x03178309,
	PATH_ACK_RECEIVE_TIMESTAMPS_ECN = 0x0317830a,
	// DATAGRAM
}

const STREAM_TYS: RangeInclusive<u64> = RangeInclusive::new(0x08, 0x0f);
const DATAGRAM_TYS: RangeInclusive<u64> = RangeInclusive::new(0x30, 0x31);

/// A decoded frame
///
/// `Conn::process_payload` moves out of each variant that needs dropping (one holding `Bytes`, a
/// `String`, ...) in an arm of its own, unconditionally. Left unmoved, or moved only behind a
/// match guard, in part (`Close::Connection(_)`), or through a binding of the whole frame, one
/// such variant makes rustc drop `frame` at the end of every loop: each frame that no arm moves
/// out of then calls this drop glue, and STREAM and ACK pay a discriminant check. `just rs
/// frame-drop` checks it.
#[derive(Debug)]
pub(crate) enum Frame {
	Padding,
	Ping,
	Ack(Ack),
	ResetStream(ResetStream),
	StopSending(StopSending),
	Crypto(Crypto),
	NewToken(NewToken),
	Stream(Stream),
	MaxData(VarInt),
	MaxStreamData { id: StreamId, offset: u64 },
	MaxStreams { dir: Dir, count: u64 },
	DataBlocked { offset: u64 },
	StreamDataBlocked { id: StreamId, offset: u64 },
	StreamsBlocked { dir: Dir, limit: u64 },
	NewConnectionId(NewConnectionId),
	RetireConnectionId(RetireConnectionId),
	PathChallenge(u64),
	PathResponse(u64),
	Close(Close),
	Datagram(Datagram),
	AckFrequency(AckFrequency),
	ObservedAddress(ObservedAddress),
	ImmediateAck,
	HandshakeDone,
	PathAck(PathAck),
	PathAbandon(PathAbandon),
	PathStatus(PathStatus),
	MaxPathId(VarInt),
	PathsBlocked(VarInt),
	PathCidsBlocked { path: VarInt, next: VarInt },
}

impl Frame {
	pub(crate) fn ty(&self) -> FrameType {
		use Frame::*;
		match self {
			Padding => FrameType::PADDING,
			ResetStream(x) => x.ty(),
			Close(self::Close::Connection(_)) => FrameType::CONNECTION_CLOSE,
			Close(self::Close::Application(_)) => FrameType::APPLICATION_CLOSE,
			MaxData(_) => FrameType::MAX_DATA,
			MaxStreamData { .. } => FrameType::MAX_STREAM_DATA,
			MaxStreams { dir: Dir::Bi, .. } => FrameType::MAX_STREAMS_BIDI,
			MaxStreams { dir: Dir::Uni, .. } => FrameType::MAX_STREAMS_UNI,
			Ping => FrameType::PING,
			DataBlocked { .. } => FrameType::DATA_BLOCKED,
			StreamDataBlocked { .. } => FrameType::STREAM_DATA_BLOCKED,
			StreamsBlocked { dir: Dir::Bi, .. } => FrameType::STREAMS_BLOCKED_BIDI,
			StreamsBlocked { dir: Dir::Uni, .. } => FrameType::STREAMS_BLOCKED_UNI,
			StopSending { .. } => FrameType::STOP_SENDING,
			RetireConnectionId(x) => match x.path {
				None => FrameType::RETIRE_CONNECTION_ID,
				Some(_) => FrameType::PATH_RETIRE_CONNECTION_ID,
			},
			Ack(x) => match (x.ecn.is_some(), x.timestamps.is_some()) {
				(false, false) => FrameType::ACK,
				(true, false) => FrameType::ACK_ECN,
				(false, true) => FrameType::ACK_RECEIVE_TIMESTAMPS,
				(true, true) => FrameType::ACK_RECEIVE_TIMESTAMPS_ECN,
			},
			Stream(x) => {
				let mut ty = *STREAM_TYS.start();
				if x.fin {
					ty |= 0x01;
				}
				if x.offset != 0 {
					ty |= 0x04;
				}
				FrameType(ty)
			}
			PathChallenge(_) => FrameType::PATH_CHALLENGE,
			PathResponse(_) => FrameType::PATH_RESPONSE,
			NewConnectionId(x) => match x.path {
				None => FrameType::NEW_CONNECTION_ID,
				Some(_) => FrameType::PATH_NEW_CONNECTION_ID,
			},
			Crypto(_) => FrameType::CRYPTO,
			NewToken(_) => FrameType::NEW_TOKEN,
			Datagram(_) => FrameType(*DATAGRAM_TYS.start()),
			AckFrequency(_) => FrameType::ACK_FREQUENCY,
			ObservedAddress(frame) => frame.ty(),
			ImmediateAck => FrameType::IMMEDIATE_ACK,
			HandshakeDone => FrameType::HANDSHAKE_DONE,
			PathAck(x) => x.ty(),
			PathAbandon(_) => FrameType::PATH_ABANDON,
			PathStatus(x) => x.ty(),
			MaxPathId(_) => FrameType::MAX_PATH_ID,
			PathsBlocked(_) => FrameType::PATHS_BLOCKED,
			PathCidsBlocked { .. } => FrameType::PATH_CIDS_BLOCKED,
		}
	}

	pub(crate) fn is_ack_eliciting(&self) -> bool {
		!matches!(*self, Self::Ack(_) | Self::PathAck(_) | Self::Padding | Self::Close(_))
	}
}

#[derive(Clone, Debug)]
pub(crate) enum Close {
	Connection(ConnectionClose),
	Application(ApplicationClose),
}

impl Close {
	/// Bound on either variant's size, excluding the reason
	pub(crate) const SIZE_BOUND: usize = ConnectionClose::SIZE_BOUND;

	pub(crate) fn encode<W: BufMut>(&self, out: &mut W, max_len: usize) {
		match self {
			Self::Connection(x) => x.encode(out, max_len),
			Self::Application(x) => x.encode(out, max_len),
		}
	}

	pub(crate) fn is_transport_layer(&self) -> bool {
		matches!(*self, Self::Connection(_))
	}
}

impl From<TransportError> for Close {
	fn from(x: TransportError) -> Self {
		Self::Connection(x.into())
	}
}
impl From<ConnectionClose> for Close {
	fn from(x: ConnectionClose) -> Self {
		Self::Connection(x)
	}
}
impl From<ApplicationClose> for Close {
	fn from(x: ApplicationClose) -> Self {
		Self::Application(x)
	}
}

/// Reason given by the transport for closing the connection
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionClose {
	/// Class of error as encoded in the specification
	pub error_code: TransportErrorCode,
	/// Type of frame that caused the close
	pub(crate) frame_type: Option<FrameType>,
	/// Human-readable reason for the close, with invalid UTF-8 replaced
	pub reason: String,
}

impl fmt::Display for ConnectionClose {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.error_code.fmt(f)?;
		if !self.reason.is_empty() {
			f.write_str(": ")?;
			f.write_str(&self.reason)?;
		}
		Ok(())
	}
}

impl From<TransportError> for ConnectionClose {
	fn from(x: TransportError) -> Self {
		Self {
			error_code: x.code,
			frame_type: x.frame,
			reason: x.reason,
		}
	}
}

impl FrameStruct for ConnectionClose {
	const SIZE_BOUND: usize = 1 + 8 + 8 + 8;
}

impl ConnectionClose {
	pub(crate) fn encode<W: BufMut>(&self, out: &mut W, max_len: usize) {
		out.write(FrameType::CONNECTION_CLOSE); // 1 byte
		out.write(self.error_code); // <= 8 bytes
		let ty = self.frame_type.map_or(0, |x| x.0);
		out.write_var(ty); // <= 8 bytes
		// Below the header, the reason is dropped rather than the frame
		let header = 1 + var_size(self.error_code.into()) + var_size(ty) + var_size(self.reason.len() as u64);
		let max_len = max_len.saturating_sub(header);
		let actual_len = self.reason.floor_char_boundary(max_len);
		out.write_var(actual_len as u64); // <= 8 bytes
		out.put_slice(&self.reason.as_bytes()[0..actual_len]); // whatever's left
	}
}

/// Encoded size of `x` as a VarInt
fn var_size(x: u64) -> usize {
	VarInt::from_u64(x).map_or(8, VarInt::size)
}

/// Reason given by an application for closing the connection
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationClose {
	/// Application-specific reason code
	pub error_code: VarInt,
	/// Human-readable reason for the close, with invalid UTF-8 replaced
	pub reason: String,
}

impl fmt::Display for ApplicationClose {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		if !self.reason.is_empty() {
			f.write_str(&self.reason)?;
			f.write_str(" (code ")?;
			self.error_code.fmt(f)?;
			f.write_str(")")?;
		} else {
			self.error_code.fmt(f)?;
		}
		Ok(())
	}
}

impl FrameStruct for ApplicationClose {
	const SIZE_BOUND: usize = 1 + 8 + 8;
}

impl ApplicationClose {
	pub(crate) fn encode<W: BufMut>(&self, out: &mut W, max_len: usize) {
		out.write(FrameType::APPLICATION_CLOSE); // 1 byte
		out.write(self.error_code); // <= 8 bytes
		let max_len = max_len.saturating_sub(1 + self.error_code.size() + var_size(self.reason.len() as u64));
		let actual_len = self.reason.floor_char_boundary(max_len);
		out.write_var(actual_len as u64); // <= 8 bytes
		out.put_slice(&self.reason.as_bytes()[0..actual_len]); // whatever's left
	}
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct Ack {
	pub largest: u64,
	pub delay: u64,
	pub additional: Bytes,
	pub ecn: Option<EcnCounts>,
	/// The Receive Timestamps field of an ACK_RECEIVE_TIMESTAMPS frame, validated when parsed
	pub timestamps: Option<Bytes>,
}

impl fmt::Debug for Ack {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("Ack")
			.field("largest", &self.largest)
			.field("delay", &self.delay)
			.field("ecn", &self.ecn)
			.field("ranges", &debug_ranges(self.iter()))
			.field("timestamps", &self.receive_timestamps().map(|x| x.count()))
			.finish()
	}
}

/// An ACK's ranges as one string, for its `Debug`
fn debug_ranges(iter: AckIter<'_>) -> String {
	let mut ranges = "[".to_string();
	let mut first = true;
	for range in iter {
		if !first {
			ranges.push(',');
		}
		write!(ranges, "{range:?}").unwrap();
		first = false;
	}
	ranges.push(']');
	ranges
}

impl<'a> IntoIterator for &'a Ack {
	type Item = RangeInclusive<u64>;
	type IntoIter = AckIter<'a>;

	fn into_iter(self) -> AckIter<'a> {
		AckIter::new(self.largest, &self.additional[..])
	}
}

impl Ack {
	/// The size of an ACK, or a PATH_ACK of `path`, of the `newest` range alone, without receive
	/// timestamps: the least an acknowledgement leaving out its oldest ranges takes
	pub(crate) fn newest_size(
		path: Option<crate::path::Id>,
		delay: u64,
		newest: Range<u64>,
		ecn: Option<&EcnCounts>,
	) -> usize {
		let var = |x: u64| VarInt::from_u64(x).map_or(8, VarInt::size);
		let ty = match (path, ecn.is_some()) {
			(None, false) => FrameType::ACK,
			(None, true) => FrameType::ACK_ECN,
			(Some(_), false) => FrameType::PATH_ACK,
			(Some(_), true) => FrameType::PATH_ACK_ECN,
		};
		var(ty.0)
			+ path.map_or(0, |path| var(path.0.into()))
			+ var(newest.end - 1)
			+ var(delay)
			+ 1 + var(newest.end - newest.start - 1)
			+ ecn.map_or(0, |ecn| var(ecn.ect0) + var(ecn.ect1) + var(ecn.ce))
	}

	/// Writes the frame, leaving the Receive Timestamps field to [`ReceiveTimestamps::encode`]
	/// when `timestamps` makes it an ACK_RECEIVE_TIMESTAMPS frame
	pub(crate) fn encode<W: BufMut>(
		delay: u64,
		ranges: &ArrayRangeSet,
		ecn: Option<&EcnCounts>,
		timestamps: bool,
		buf: &mut W,
	) {
		buf.write(match (ecn.is_some(), timestamps) {
			(false, false) => FrameType::ACK,
			(true, false) => FrameType::ACK_ECN,
			(false, true) => FrameType::ACK_RECEIVE_TIMESTAMPS,
			(true, true) => FrameType::ACK_RECEIVE_TIMESTAMPS_ECN,
		});
		Self::encode_fields(delay, ranges, ecn, buf);
	}

	/// Writes the fields an ACK and a PATH_ACK share: the ranges, then any ECN counts
	fn encode_fields<W: BufMut>(delay: u64, ranges: &ArrayRangeSet, ecn: Option<&EcnCounts>, buf: &mut W) {
		let mut rest = ranges.iter().rev();
		let first = rest.next().unwrap();
		let largest = first.end - 1;
		let first_size = first.end - first.start;
		buf.write_var(largest);
		buf.write_var(delay);
		buf.write_var(ranges.len() as u64 - 1);
		buf.write_var(first_size - 1);
		let mut prev = first.start;
		for block in rest {
			let size = block.end - block.start;
			buf.write_var(prev - block.end - 1);
			buf.write_var(size - 1);
			prev = block.start;
		}
		if let Some(x) = ecn {
			x.encode(buf)
		}
	}

	pub(crate) fn iter(&self) -> AckIter<'_> {
		self.into_iter()
	}

	/// The ACK Delay in microseconds, given the sender's `ack_delay_exponent`, saturating so a huge
	/// field never wraps to a small delay
	pub(crate) fn delay_micros(&self, exponent: u64) -> u64 {
		self.delay.saturating_mul(1 << exponent)
	}

	/// The receive timestamps it reports, newest arrival first, or `None` for a plain ACK
	pub(crate) fn receive_timestamps(&self) -> Option<ReceiveTimestamps<'_>> {
		let mut data = &self.timestamps.as_ref()?[..];
		let ranges = data.get_var().unwrap();
		Some(ReceiveTimestamps {
			largest: self.largest,
			data,
			ranges,
			left: 0,
			packet: 0,
			time: None,
		})
	}
}

/// A PATH_ACK or PATH_ACK_RECEIVE_TIMESTAMPS frame: an ACK of one path's packets
///
/// Its own type, rather than an [`Ack`] beside a path, which would either grow every [`Frame`]
/// or cost a heap allocation per frame a peer packs into a packet. It keeps no receive timestamps:
/// the decoder checks and skips them until per-path timestamps land
/// (`quest/0.24/quic-multipath-receive-ts.md`).
pub(crate) struct PathAck {
	/// The path whose packets it acknowledges, as the peer sent it
	pub(crate) path: VarInt,
	pub(crate) largest: u64,
	pub(crate) delay: u64,
	pub(crate) additional: Bytes,
	pub(crate) ecn: Option<EcnCounts>,
	/// How many receive timestamps it carried, if it was a PATH_ACK_RECEIVE_TIMESTAMPS, whose
	/// timestamps were dropped: counted, past `u32::MAX` as that, so the limit holds
	pub(crate) timestamps: Option<u32>,
}

impl PathAck {
	pub(crate) fn ty(&self) -> FrameType {
		match (self.ecn.is_some(), self.timestamps.is_some()) {
			(false, false) => FrameType::PATH_ACK,
			(true, false) => FrameType::PATH_ACK_ECN,
			(false, true) => FrameType::PATH_ACK_RECEIVE_TIMESTAMPS,
			(true, true) => FrameType::PATH_ACK_RECEIVE_TIMESTAMPS_ECN,
		}
	}

	/// Writes a PATH_ACK of `path`'s packets in `ranges`
	pub(crate) fn encode<W: BufMut>(
		path: crate::path::Id,
		delay: u64,
		ranges: &ArrayRangeSet,
		ecn: Option<&EcnCounts>,
		buf: &mut W,
	) {
		buf.write(match ecn {
			None => FrameType::PATH_ACK,
			Some(_) => FrameType::PATH_ACK_ECN,
		});
		buf.write(VarInt::from(path));
		Ack::encode_fields(delay, ranges, ecn, buf);
	}

	/// Writes a PATH_ACK_RECEIVE_TIMESTAMPS of `path`'s packets in `ranges` with the packets and
	/// arrivals `received`, as [`ReceiveTimestamps::encode`] takes them, which this end never
	/// sends until per-path timestamps land, but a newer peer does
	#[cfg(test)]
	pub(crate) fn encode_receive_timestamps<W: BufMut>(
		path: crate::path::Id,
		delay: u64,
		ranges: &ArrayRangeSet,
		ecn: Option<&EcnCounts>,
		received: impl Iterator<Item = (u64, u64)>,
		buf: &mut W,
	) {
		buf.write(match ecn {
			None => FrameType::PATH_ACK_RECEIVE_TIMESTAMPS,
			Some(_) => FrameType::PATH_ACK_RECEIVE_TIMESTAMPS_ECN,
		});
		buf.write(VarInt::from(path));
		Ack::encode_fields(delay, ranges, ecn, buf);
		let largest = ranges.max().expect("an ACK acknowledges a packet");
		ReceiveTimestamps::encode(largest, received, usize::MAX, buf);
	}
}

/// The ACK a PATH_ACK carries, without its path
impl From<PathAck> for Ack {
	fn from(x: PathAck) -> Self {
		Self {
			largest: x.largest,
			delay: x.delay,
			additional: x.additional,
			ecn: x.ecn,
			timestamps: None,
		}
	}
}

impl fmt::Debug for PathAck {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("PathAck")
			.field("path", &self.path)
			.field("largest", &self.largest)
			.field("delay", &self.delay)
			.field("ecn", &self.ecn)
			.field("ranges", &debug_ranges(AckIter::new(self.largest, &self.additional)))
			.field("timestamps", &self.timestamps)
			.finish()
	}
}

/// The packets an ACK_RECEIVE_TIMESTAMPS frame reports, newest arrival first
///
/// Each is a packet number and when it arrived, in units of the exponent the frame's recipient
/// advertised since a basis only the frame's sender knows. Only differences between them mean
/// anything.
pub(crate) struct ReceiveTimestamps<'a> {
	largest: u64,
	data: &'a [u8],
	/// Timestamp ranges not yet started
	ranges: u64,
	/// Timestamps left in the current range
	left: u64,
	/// The packet the next timestamp in the current range belongs to
	packet: u64,
	/// The previous timestamp, which the next delta counts back from, or `None` before the first,
	/// which counts up from the basis
	time: Option<u64>,
}

impl ReceiveTimestamps<'_> {
	/// Writes the Receive Timestamps field for `received`, newest arrival first, keeping the
	/// newest that fit in `space` bytes
	///
	/// `received` holds each packet's number and arrival in units since the basis, and only
	/// packets the ACK whose largest is `largest` acknowledges. Arrivals never increase, so every
	/// delta is a step back in time. Returns how many it wrote.
	pub(crate) fn encode<W: BufMut>(
		largest: u64,
		received: impl Iterator<Item = (u64, u64)>,
		space: usize,
		buf: &mut W,
	) -> usize {
		// Ranges as (first index into `deltas`, Delta Largest Acknowledged)
		let mut ranges: Vec<(usize, u64)> = Vec::new();
		let mut deltas: Vec<u64> = Vec::new();
		// The field's size, starting with an empty Timestamp Range Count
		let mut size = 1;
		let mut prev: Option<(u64, u64)> = None;
		for (packet, time) in received {
			let delta = prev.map_or(time, |(_, prev)| prev - time);
			let extends = prev.is_some_and(|(prev, _)| prev.checked_sub(1) == Some(packet));
			let mut cost = varint_size(delta);
			if extends {
				let (start, _) = *ranges.last().unwrap();
				let count = (deltas.len() - start) as u64;
				cost += varint_size(count + 1) - varint_size(count);
			} else {
				cost += varint_size(largest - packet) + 1;
				cost += varint_size(ranges.len() as u64 + 1) - varint_size(ranges.len() as u64);
			}
			if size + cost > space {
				break;
			}
			size += cost;
			if !extends {
				ranges.push((deltas.len(), largest - packet));
			}
			deltas.push(delta);
			prev = Some((packet, time));
		}

		buf.write_var(ranges.len() as u64);
		for (i, &(start, gap)) in ranges.iter().enumerate() {
			let end = ranges.get(i + 1).map_or(deltas.len(), |&(next, _)| next);
			buf.write_var(gap);
			buf.write_var((end - start) as u64);
			for &delta in &deltas[start..end] {
				buf.write_var(delta);
			}
		}
		deltas.len()
	}
}

impl Iterator for ReceiveTimestamps<'_> {
	type Item = (u64, u64);

	fn next(&mut self) -> Option<(u64, u64)> {
		// Validated by `scan_receive_timestamps`
		while self.left == 0 {
			if self.ranges == 0 {
				return None;
			}
			self.ranges -= 1;
			self.packet = self.largest - self.data.get_var().unwrap();
			self.left = self.data.get_var().unwrap();
		}
		let delta = self.data.get_var().unwrap();
		let time = self.time.map_or(delta, |prev| prev - delta);
		self.time = Some(time);
		let packet = self.packet;
		self.packet = self.packet.wrapping_sub(1);
		self.left -= 1;
		Some((packet, time))
	}
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) struct EcnCounts {
	pub ect0: u64,
	pub ect1: u64,
	pub ce: u64,
}

impl std::ops::AddAssign<EcnCodepoint> for EcnCounts {
	fn add_assign(&mut self, rhs: EcnCodepoint) {
		match rhs {
			EcnCodepoint::Ect0 => {
				self.ect0 += 1;
			}
			EcnCodepoint::Ect1 => {
				self.ect1 += 1;
			}
			EcnCodepoint::Ce => {
				self.ce += 1;
			}
		}
	}
}

impl EcnCounts {
	pub(crate) const ZERO: Self = Self {
		ect0: 0,
		ect1: 0,
		ce: 0,
	};

	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write_var(self.ect0);
		out.write_var(self.ect1);
		out.write_var(self.ce);
	}
}

#[derive(Debug, Clone)]
pub(crate) struct Stream {
	pub(crate) id: StreamId,
	pub(crate) offset: u64,
	pub(crate) fin: bool,
	pub(crate) data: Bytes,
}

impl FrameStruct for Stream {
	const SIZE_BOUND: usize = 1 + 8 + 8 + 8;
}

/// Metadata from a stream frame
#[derive(Debug, Clone)]
pub(crate) struct StreamMeta {
	pub(crate) id: StreamId,
	pub(crate) offsets: Range<u64>,
	pub(crate) fin: bool,
}

// This manual implementation exists because `Default` is not implemented for `StreamId`
impl Default for StreamMeta {
	fn default() -> Self {
		Self {
			id: StreamId(0),
			offsets: 0..0,
			fin: false,
		}
	}
}

impl StreamMeta {
	pub(crate) fn encode<W: BufMut>(&self, length: bool, out: &mut W) {
		let mut ty = *STREAM_TYS.start();
		if self.offsets.start != 0 {
			ty |= 0x04;
		}
		if length {
			ty |= 0x02;
		}
		if self.fin {
			ty |= 0x01;
		}
		out.write_var(ty); // 1 byte
		out.write(self.id); // <=8 bytes
		if self.offsets.start != 0 {
			out.write_var(self.offsets.start); // <=8 bytes
		}
		if length {
			out.write_var(self.offsets.end - self.offsets.start); // <=8 bytes
		}
	}
}

/// A vector of [`StreamMeta`] with optimization for the single element case
pub(crate) type StreamMetaVec = TinyVec<[StreamMeta; 1]>;

#[derive(Debug, Clone)]
pub(crate) struct Crypto {
	pub(crate) offset: u64,
	pub(crate) data: Bytes,
}

impl Crypto {
	pub(crate) const SIZE_BOUND: usize = 17;

	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write(FrameType::CRYPTO);
		out.write_var(self.offset);
		out.write_var(self.data.len() as u64);
		out.put_slice(&self.data);
	}
}

#[derive(Debug, Clone)]
pub(crate) struct NewToken {
	pub(crate) token: Bytes,
}

impl NewToken {
	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write(FrameType::NEW_TOKEN);
		out.write_var(self.token.len() as u64);
		out.put_slice(&self.token);
	}

	pub(crate) fn size(&self) -> usize {
		1 + VarInt::from_u64(self.token.len() as u64).unwrap().size() + self.token.len()
	}
}

pub(crate) struct Iter {
	bytes: Bytes,
	last_ty: Option<FrameType>,
	/// Whether RFC 10069's frames decode, rather than fail as unknown types
	multipath: bool,
}

impl Iter {
	/// The frames of `payload`, where RFC 10069's decode only if `multipath` was negotiated
	pub(crate) fn new(payload: Bytes, multipath: bool) -> Result<Self, TransportError> {
		if payload.is_empty() {
			// "An endpoint MUST treat receipt of a packet containing no frames as a
			// connection error of type PROTOCOL_VIOLATION."
			// https://www.rfc-editor.org/rfc/rfc9000.html#name-frames-and-frame-types
			return Err(TransportError::PROTOCOL_VIOLATION("packet payload is empty"));
		}

		Ok(Self {
			bytes: payload,
			last_ty: None,
			multipath,
		})
	}

	/// Decode the next frame and report its encoded size, including its header.
	pub(crate) fn next_with_size(&mut self) -> Option<(Result<Frame, InvalidFrame>, usize)> {
		let remaining = self.bytes.len();
		let frame = self.next()?;
		Some((frame, remaining - self.bytes.len()))
	}

	fn take_len(&mut self) -> Result<Bytes, UnexpectedEnd> {
		let len = self.bytes.get_var()?;
		if len > self.bytes.remaining() as u64 {
			return Err(UnexpectedEnd);
		}
		Ok(self.bytes.split_to(len as usize))
	}

	fn try_next(&mut self) -> Result<Frame, IterErr> {
		let ty = self.bytes.get::<FrameType>()?;
		self.last_ty = Some(ty);
		Ok(match ty {
			FrameType::PADDING => {
				// Each zero byte is its own PADDING frame, so yield the whole run as one
				let run = self.bytes.iter().position(|&b| b != 0).unwrap_or(self.bytes.len());
				self.bytes.advance(run);
				Frame::Padding
			}
			FrameType::RESET_STREAM => Frame::ResetStream(ResetStream {
				id: self.bytes.get()?,
				error_code: self.bytes.get()?,
				final_offset: self.bytes.get()?,
				reliable_size: None,
			}),
			FrameType::RESET_STREAM_AT => Frame::ResetStream(ResetStream {
				id: self.bytes.get()?,
				error_code: self.bytes.get()?,
				final_offset: self.bytes.get()?,
				reliable_size: Some(self.bytes.get()?),
			}),
			FrameType::CONNECTION_CLOSE => Frame::Close(Close::Connection(ConnectionClose {
				error_code: self.bytes.get()?,
				frame_type: {
					let x = self.bytes.get_var()?;
					if x == 0 { None } else { Some(FrameType(x)) }
				},
				reason: String::from_utf8_lossy(&self.take_len()?).into_owned(),
			})),
			FrameType::APPLICATION_CLOSE => Frame::Close(Close::Application(ApplicationClose {
				error_code: self.bytes.get()?,
				reason: String::from_utf8_lossy(&self.take_len()?).into_owned(),
			})),
			FrameType::MAX_DATA => Frame::MaxData(self.bytes.get()?),
			FrameType::MAX_STREAM_DATA => Frame::MaxStreamData {
				id: self.bytes.get()?,
				offset: self.bytes.get_var()?,
			},
			FrameType::MAX_STREAMS_BIDI => Frame::MaxStreams {
				dir: Dir::Bi,
				count: self.bytes.get_var()?,
			},
			FrameType::MAX_STREAMS_UNI => Frame::MaxStreams {
				dir: Dir::Uni,
				count: self.bytes.get_var()?,
			},
			FrameType::PING => Frame::Ping,
			FrameType::DATA_BLOCKED => Frame::DataBlocked {
				offset: self.bytes.get_var()?,
			},
			FrameType::STREAM_DATA_BLOCKED => Frame::StreamDataBlocked {
				id: self.bytes.get()?,
				offset: self.bytes.get_var()?,
			},
			FrameType::STREAMS_BLOCKED_BIDI => Frame::StreamsBlocked {
				dir: Dir::Bi,
				limit: self.bytes.get_var()?,
			},
			FrameType::STREAMS_BLOCKED_UNI => Frame::StreamsBlocked {
				dir: Dir::Uni,
				limit: self.bytes.get_var()?,
			},
			FrameType::STOP_SENDING => Frame::StopSending(StopSending {
				id: self.bytes.get()?,
				error_code: self.bytes.get()?,
			}),
			FrameType::RETIRE_CONNECTION_ID => Frame::RetireConnectionId(RetireConnectionId {
				path: None,
				sequence: self.bytes.get_var()?,
			}),
			FrameType::ACK
			| FrameType::ACK_ECN
			| FrameType::ACK_RECEIVE_TIMESTAMPS
			| FrameType::ACK_RECEIVE_TIMESTAMPS_ECN => Frame::Ack(self.ack(ty)?),
			FrameType::PATH_CHALLENGE => Frame::PathChallenge(self.bytes.get()?),
			FrameType::PATH_RESPONSE => Frame::PathResponse(self.bytes.get()?),
			FrameType::NEW_CONNECTION_ID => Frame::NewConnectionId(self.new_connection_id(None)?),
			FrameType::CRYPTO => Frame::Crypto(Crypto {
				offset: self.bytes.get_var()?,
				data: self.take_len()?,
			}),
			FrameType::NEW_TOKEN => Frame::NewToken(NewToken {
				token: self.take_len()?,
			}),
			FrameType::HANDSHAKE_DONE => Frame::HandshakeDone,
			FrameType::ACK_FREQUENCY => Frame::AckFrequency(AckFrequency {
				sequence: self.bytes.get()?,
				ack_eliciting_threshold: self.bytes.get()?,
				request_max_ack_delay: self.bytes.get()?,
				reordering_threshold: self.bytes.get()?,
			}),
			FrameType::IMMEDIATE_ACK => Frame::ImmediateAck,
			FrameType::OBSERVED_ADDRESS_V4 | FrameType::OBSERVED_ADDRESS_V6 => {
				Frame::ObservedAddress(ObservedAddress::decode(ty, &mut self.bytes)?)
			}
			FrameType::PATH_ACK
			| FrameType::PATH_ACK_ECN
			| FrameType::PATH_ABANDON
			| FrameType::PATH_STATUS_BACKUP
			| FrameType::PATH_STATUS_AVAILABLE
			| FrameType::PATH_NEW_CONNECTION_ID
			| FrameType::PATH_RETIRE_CONNECTION_ID
			| FrameType::MAX_PATH_ID
			| FrameType::PATHS_BLOCKED
			| FrameType::PATH_CIDS_BLOCKED => self.multipath_frame(ty)?,
			_ => {
				if let Some(s) = ty.stream() {
					Frame::Stream(Stream {
						id: self.bytes.get()?,
						offset: if s.off() { self.bytes.get_var()? } else { 0 },
						fin: s.fin(),
						data: if s.len() {
							self.take_len()?
						} else {
							self.take_remaining()
						},
					})
				} else if let Some(d) = ty.datagram() {
					Frame::Datagram(Datagram {
						data: if d.len() {
							self.take_len()?
						} else {
							self.take_remaining()
						},
					})
				} else if matches!(
					ty,
					FrameType::PATH_ACK_RECEIVE_TIMESTAMPS | FrameType::PATH_ACK_RECEIVE_TIMESTAMPS_ECN
				) {
					// Past STREAM and DATAGRAM, so the match above keeps the shape it had before
					// these two 32-bit types, which every frame's decode would otherwise pay for
					self.multipath_frame(ty)?
				} else {
					return Err(IterErr::InvalidFrameId);
				}
			}
		})
	}

	/// The rest of an ACK or a PATH_ACK of type `ty`, past its path
	///
	/// Forced inline: with `multipath_frame` as its second caller, LLVM moves it out of line,
	/// which costs every ACK a call and the small send rows up to 13% more I-cache misses.
	#[inline(always)]
	fn ack(&mut self, ty: FrameType) -> Result<Ack, IterErr> {
		let largest = self.bytes.get_var()?;
		let delay = self.bytes.get_var()?;
		let extra_blocks = self.bytes.get_var()?;
		let n = scan_ack_blocks(&self.bytes, largest, extra_blocks)?;
		let additional = self.bytes.split_to(n);
		let ecn = match ty {
			FrameType::ACK_ECN | FrameType::ACK_RECEIVE_TIMESTAMPS_ECN | FrameType::PATH_ACK_ECN => Some(EcnCounts {
				ect0: self.bytes.get_var()?,
				ect1: self.bytes.get_var()?,
				ce: self.bytes.get_var()?,
			}),
			_ => None,
		};
		let timestamps = match ty {
			FrameType::ACK_RECEIVE_TIMESTAMPS | FrameType::ACK_RECEIVE_TIMESTAMPS_ECN => {
				let (n, _) = scan_receive_timestamps(&self.bytes, largest)?;
				Some(self.bytes.split_to(n))
			}
			_ => None,
		};
		Ok(Ack {
			delay,
			largest,
			additional,
			ecn,
			timestamps,
		})
	}

	/// The rest of a NEW_CONNECTION_ID, or of a PATH_NEW_CONNECTION_ID for `path`
	fn new_connection_id(&mut self, path: Option<VarInt>) -> Result<NewConnectionId, IterErr> {
		let sequence = self.bytes.get_var()?;
		let retire_prior_to = self.bytes.get_var()?;
		// RFC 9000 section 19.15, which RFC 10069 section 4.4 applies per path
		if retire_prior_to > sequence {
			return Err(IterErr::Malformed);
		}
		let length = self.bytes.get::<u8>()? as usize;
		if length > MAX_CID_SIZE || length == 0 {
			return Err(IterErr::Malformed);
		}
		if length > self.bytes.remaining() {
			return Err(IterErr::UnexpectedEnd);
		}
		let mut stage = [0; MAX_CID_SIZE];
		self.bytes.copy_to_slice(&mut stage[0..length]);
		let id = ConnectionId::new(&stage[..length]);
		if self.bytes.remaining() < RESET_TOKEN_SIZE {
			return Err(IterErr::UnexpectedEnd);
		}
		let mut reset_token = [0; RESET_TOKEN_SIZE];
		self.bytes.copy_to_slice(&mut reset_token);
		Ok(NewConnectionId {
			path,
			sequence,
			retire_prior_to,
			id,
			reset_token: reset_token.into(),
		})
	}

	/// One of RFC 10069's frames, each of which starts with a path ID or a path ID limit
	///
	/// The one check that refuses them without multipath, made before reading past the type, so
	/// a connection that did not negotiate it sees an unknown type (RFC 9000 section 12.4) and
	/// its other frames pay nothing for the check. Out of line, off the decoder every frame
	/// passes through.
	#[inline(never)]
	fn multipath_frame(&mut self, ty: FrameType) -> Result<Frame, IterErr> {
		if !self.multipath {
			return Err(IterErr::InvalidFrameId);
		}
		let path = self.bytes.get()?;
		Ok(match ty {
			FrameType::PATH_ACK
			| FrameType::PATH_ACK_ECN
			| FrameType::PATH_ACK_RECEIVE_TIMESTAMPS
			| FrameType::PATH_ACK_RECEIVE_TIMESTAMPS_ECN => {
				// `ack` reads the ranges and ECN counts both forms share, so the ACK decoder every
				// frame shares learns no more types
				let (ranges, timestamps) = match ty {
					FrameType::PATH_ACK => (FrameType::PATH_ACK, false),
					FrameType::PATH_ACK_ECN => (FrameType::PATH_ACK_ECN, false),
					FrameType::PATH_ACK_RECEIVE_TIMESTAMPS => (FrameType::PATH_ACK, true),
					_ => (FrameType::PATH_ACK_ECN, true),
				};
				let Ack {
					largest,
					delay,
					additional,
					ecn,
					..
				} = self.ack(ranges)?;
				// Checked as an ACK_RECEIVE_TIMESTAMPS's are, then dropped, keeping their count
				let timestamps = match timestamps {
					true => {
						let (n, count) = scan_receive_timestamps(&self.bytes, largest)?;
						self.bytes.advance(n);
						Some(u32::try_from(count).unwrap_or(u32::MAX))
					}
					false => None,
				};
				Frame::PathAck(PathAck {
					path,
					largest,
					delay,
					additional,
					ecn,
					timestamps,
				})
			}
			FrameType::PATH_ABANDON => Frame::PathAbandon(PathAbandon {
				path,
				error_code: self.bytes.get()?,
			}),
			FrameType::PATH_STATUS_BACKUP | FrameType::PATH_STATUS_AVAILABLE => Frame::PathStatus(PathStatus {
				path,
				sequence: self.bytes.get()?,
				status: match ty {
					FrameType::PATH_STATUS_BACKUP => crate::path::Status::Backup,
					_ => crate::path::Status::Available,
				},
			}),
			FrameType::PATH_NEW_CONNECTION_ID => Frame::NewConnectionId(self.new_connection_id(Some(path))?),
			FrameType::PATH_RETIRE_CONNECTION_ID => Frame::RetireConnectionId(RetireConnectionId {
				path: Some(path),
				sequence: self.bytes.get_var()?,
			}),
			FrameType::MAX_PATH_ID => Frame::MaxPathId(path),
			FrameType::PATHS_BLOCKED => Frame::PathsBlocked(path),
			FrameType::PATH_CIDS_BLOCKED => Frame::PathCidsBlocked {
				path,
				next: self.bytes.get()?,
			},
			// Only the types `try_next` sends here reach it
			_ => return Err(IterErr::InvalidFrameId),
		})
	}

	fn take_remaining(&mut self) -> Bytes {
		mem::take(&mut self.bytes)
	}

	/// The payload past the frames parsed so far, so the mux can interleave its own frame types
	pub(crate) fn into_rest(self) -> Bytes {
		self.bytes
	}
}

impl Iterator for Iter {
	type Item = Result<Frame, InvalidFrame>;
	fn next(&mut self) -> Option<Self::Item> {
		if !self.bytes.has_remaining() {
			return None;
		}
		match self.try_next() {
			Ok(x) => Some(Ok(x)),
			Err(e) => {
				// Corrupt frame, skip it and everything that follows
				self.bytes.clear();
				Some(Err(InvalidFrame {
					ty: self.last_ty,
					reason: e.reason(),
				}))
			}
		}
	}
}

#[derive(Debug)]
pub(crate) struct InvalidFrame {
	pub(crate) ty: Option<FrameType>,
	pub(crate) reason: &'static str,
}

impl From<InvalidFrame> for TransportError {
	fn from(err: InvalidFrame) -> Self {
		let mut te = Self::FRAME_ENCODING_ERROR(err.reason);
		te.frame = err.ty;
		te
	}
}

/// Validate exactly `n` ACK ranges in `buf` and return the number of bytes they cover
fn scan_ack_blocks(mut buf: &[u8], largest: u64, n: u64) -> Result<usize, IterErr> {
	let total_len = buf.remaining();
	let first_block = buf.get_var()?;
	let mut smallest = largest.checked_sub(first_block).ok_or(IterErr::Malformed)?;
	for _ in 0..n {
		let gap = buf.get_var()?;
		smallest = smallest.checked_sub(gap + 2).ok_or(IterErr::Malformed)?;
		let block = buf.get_var()?;
		smallest = smallest.checked_sub(block).ok_or(IterErr::Malformed)?;
	}
	Ok(total_len - buf.remaining())
}

/// Checks a Receive Timestamps field, returning its length
///
/// Every packet it names is at most `largest`, and no delta steps back past the basis.
fn scan_receive_timestamps(mut buf: &[u8], largest: u64) -> Result<(usize, u64), IterErr> {
	let total_len = buf.remaining();
	let ranges = buf.get_var()?;
	let mut time = None;
	let mut timestamps = 0u64;
	for _ in 0..ranges {
		let packet = largest.checked_sub(buf.get_var()?).ok_or(IterErr::Malformed)?;
		let count = buf.get_var()?;
		// A range names `count` packets counting down from `packet`, so needs `count` numbers
		if count > packet.saturating_add(1) {
			return Err(IterErr::Malformed);
		}
		timestamps = timestamps.saturating_add(count);
		for _ in 0..count {
			let delta = buf.get_var()?;
			time = Some(match time {
				None => delta,
				Some(prev) => u64::checked_sub(prev, delta).ok_or(IterErr::Malformed)?,
			});
		}
	}
	Ok((total_len - buf.remaining(), timestamps))
}

fn varint_size(x: u64) -> usize {
	VarInt::from_u64(x).unwrap().size()
}

enum IterErr {
	UnexpectedEnd,
	InvalidFrameId,
	Malformed,
}

impl IterErr {
	fn reason(&self) -> &'static str {
		use IterErr::*;
		match *self {
			UnexpectedEnd => "unexpected end",
			InvalidFrameId => "invalid frame ID",
			Malformed => "malformed",
		}
	}
}

impl From<UnexpectedEnd> for IterErr {
	fn from(_: UnexpectedEnd) -> Self {
		Self::UnexpectedEnd
	}
}

#[derive(Debug, Clone)]
pub(crate) struct AckIter<'a> {
	largest: u64,
	data: &'a [u8],
}

impl<'a> AckIter<'a> {
	fn new(largest: u64, data: &'a [u8]) -> Self {
		Self { largest, data }
	}
}

impl Iterator for AckIter<'_> {
	type Item = RangeInclusive<u64>;
	fn next(&mut self) -> Option<RangeInclusive<u64>> {
		if !self.data.has_remaining() {
			return None;
		}
		let block = self.data.get_var().unwrap();
		let largest = self.largest;
		if let Ok(gap) = self.data.get_var() {
			self.largest -= block + gap + 2;
		}
		Some(largest - block..=largest)
	}
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct ResetStream {
	pub(crate) id: StreamId,
	pub(crate) error_code: VarInt,
	pub(crate) final_offset: VarInt,
	/// The prefix the sender still delivers, set for RESET_STREAM_AT and absent for RESET_STREAM
	pub(crate) reliable_size: Option<VarInt>,
}

impl FrameStruct for ResetStream {
	const SIZE_BOUND: usize = 1 + 8 + 8 + 8 + 8;
}

impl ResetStream {
	fn ty(&self) -> FrameType {
		match self.reliable_size {
			Some(_) => FrameType::RESET_STREAM_AT,
			None => FrameType::RESET_STREAM,
		}
	}

	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write(self.ty()); // 1 byte
		out.write(self.id); // <= 8 bytes
		out.write(self.error_code); // <= 8 bytes
		out.write(self.final_offset); // <= 8 bytes
		if let Some(reliable_size) = self.reliable_size {
			out.write(reliable_size); // <= 8 bytes
		}
	}
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct StopSending {
	pub(crate) id: StreamId,
	pub(crate) error_code: VarInt,
}

impl FrameStruct for StopSending {
	const SIZE_BOUND: usize = 1 + 8 + 8;
}

impl StopSending {
	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write(FrameType::STOP_SENDING); // 1 byte
		out.write(self.id); // <= 8 bytes
		out.write(self.error_code) // <= 8 bytes
	}
}

#[derive(Debug, Copy, Clone)]
pub(crate) struct NewConnectionId {
	/// The path it is issued for, which makes it a PATH_NEW_CONNECTION_ID, or `None` for a
	/// NEW_CONNECTION_ID
	pub(crate) path: Option<VarInt>,
	pub(crate) sequence: u64,
	pub(crate) retire_prior_to: u64,
	pub(crate) id: ConnectionId,
	pub(crate) reset_token: ResetToken,
}

impl NewConnectionId {
	/// The most bytes it encodes to, a PATH_NEW_CONNECTION_ID's type and path taking 9 more than
	/// a NEW_CONNECTION_ID's type
	pub(crate) fn size_bound(&self) -> usize {
		const BOUND: usize = 1 + 8 + 8 + 1 + MAX_CID_SIZE + RESET_TOKEN_SIZE;
		match self.path {
			None => BOUND,
			Some(_) => BOUND + 1 + 8,
		}
	}

	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		match self.path {
			None => out.write(FrameType::NEW_CONNECTION_ID),
			Some(path) => {
				out.write(FrameType::PATH_NEW_CONNECTION_ID);
				out.write(path);
			}
		}
		out.write_var(self.sequence);
		out.write_var(self.retire_prior_to);
		out.write(self.id.len() as u8);
		out.put_slice(&self.id);
		out.put_slice(&self.reset_token);
	}
}

/// A RETIRE_CONNECTION_ID, or a PATH_RETIRE_CONNECTION_ID when it names a path
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct RetireConnectionId {
	pub(crate) path: Option<VarInt>,
	pub(crate) sequence: u64,
}

impl RetireConnectionId {
	/// The most bytes it encodes to
	pub(crate) fn size_bound(&self) -> usize {
		match self.path {
			None => 1 + 8,
			Some(_) => 2 + 8 + 8,
		}
	}

	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		match self.path {
			None => out.write(FrameType::RETIRE_CONNECTION_ID),
			Some(path) => {
				out.write(FrameType::PATH_RETIRE_CONNECTION_ID);
				out.write(path);
			}
		}
		out.write_var(self.sequence);
	}
}

/// Smallest number of bytes PATH_ABANDON, PATH_STATUS_AVAILABLE, PATH_STATUS_BACKUP,
/// MAX_PATH_ID, PATHS_BLOCKED, and PATH_CIDS_BLOCKED are guaranteed to fit within: a two-byte
/// type and up to two varints
pub(crate) const PATH_FRAME_SIZE_BOUND: usize = 2 + 8 + 8;

/// A PATH_ABANDON frame
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct PathAbandon {
	pub(crate) path: VarInt,
	pub(crate) error_code: VarInt,
}

impl PathAbandon {
	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write(FrameType::PATH_ABANDON);
		out.write(self.path);
		out.write(self.error_code);
	}
}

/// A PATH_STATUS_AVAILABLE or PATH_STATUS_BACKUP frame
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct PathStatus {
	pub(crate) path: VarInt,
	pub(crate) sequence: VarInt,
	pub(crate) status: crate::path::Status,
}

impl PathStatus {
	fn ty(&self) -> FrameType {
		match self.status {
			crate::path::Status::Available => FrameType::PATH_STATUS_AVAILABLE,
			crate::path::Status::Backup => FrameType::PATH_STATUS_BACKUP,
		}
	}

	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write(self.ty());
		out.write(self.path);
		out.write(self.sequence);
	}
}

/// Writes a MAX_PATH_ID frame raising the largest path ID the peer may use to `max`
pub(crate) fn encode_max_path_id<W: BufMut>(max: crate::path::Id, out: &mut W) {
	out.write(FrameType::MAX_PATH_ID);
	out.write(VarInt::from(max));
}

/// Writes a PATHS_BLOCKED frame, saying the peer's limit of `max` kept a path from opening
pub(crate) fn encode_paths_blocked<W: BufMut>(max: crate::path::Id, out: &mut W) {
	out.write(FrameType::PATHS_BLOCKED);
	out.write(VarInt::from(max));
}

/// Writes a PATH_CIDS_BLOCKED frame
pub(crate) fn encode_path_cids_blocked<W: BufMut>(path: crate::path::Id, next: VarInt, out: &mut W) {
	out.write(FrameType::PATH_CIDS_BLOCKED);
	out.write(VarInt::from(path));
	out.write(next);
}

/// An unreliable datagram
#[derive(Debug, Clone)]
pub(crate) struct Datagram {
	/// Payload
	pub data: Bytes,
}

impl FrameStruct for Datagram {
	const SIZE_BOUND: usize = 1 + 8;
}

impl Datagram {
	/// The largest payload whose length-prefixed frame fits in `budget` bytes, if any frame does
	///
	/// Exact, rather than reserving [`SIZE_BOUND`](FrameStruct::SIZE_BOUND)'s 8-byte length: a
	/// 1200-byte `max_datagram_frame_size` carries 1197 bytes. Below two bytes not even an empty
	/// frame fits, and RFC 9221 section 3 reads a limit of 0 as no DATAGRAM support.
	pub(crate) fn max_payload(budget: u64) -> Option<u64> {
		let mut payload = budget.checked_sub(2)?;
		while payload > 0 && 1 + VarInt::from_u64(payload).map_or(8, VarInt::size) as u64 + payload > budget {
			payload -= 1;
		}
		Some(payload)
	}
}

/// An outgoing datagram's payload, kept as the chunks it was handed in
///
/// A header chained in front of a payload costs no copy of the payload.
#[derive(Debug)]
pub(crate) enum OutgoingDatagram {
	// A WebTransport session ID (up to 8 bytes) and three QUIC varints (up to 24).
	Prefixed {
		prefix: tinyvec::ArrayVec<[u8; 32]>,
		payload: Bytes,
	},
	// Share storage with the prefix case: every stream also occupies a scheduler slot.
	Chunks {
		chunks: tinyvec::TinyVec<[Bytes; 2]>,
		len: usize,
	},
}

impl OutgoingDatagram {
	/// Take all of `data`, a chunk at a time.
	pub(crate) fn new(mut data: impl Buf) -> Self {
		let len = data.remaining();
		let mut prefix = tinyvec::ArrayVec::new();
		// Leave the final chunk for copy_to_bytes even when the payload itself is tiny.
		while data.has_remaining() {
			let chunk = data.chunk();
			if chunk.len() == data.remaining() || chunk.len() > prefix.capacity() - prefix.len() {
				break;
			}
			prefix.extend_from_slice(chunk);
			data.advance(chunk.len());
		}
		if data.chunk().len() == data.remaining() {
			return Self::Prefixed {
				prefix,
				payload: data.copy_to_bytes(data.remaining()),
			};
		}
		let mut chunks = tinyvec::TinyVec::new();
		if !prefix.is_empty() {
			chunks.push(Bytes::copy_from_slice(&prefix));
		}
		while data.has_remaining() {
			let chunk = data.chunk().len();
			chunks.push(data.copy_to_bytes(chunk));
		}
		Self::Chunks { chunks, len }
	}

	/// The payload's length.
	pub(crate) fn len(&self) -> usize {
		match self {
			Self::Prefixed { prefix, payload } => prefix.len() + payload.len(),
			Self::Chunks { len, .. } => *len,
		}
	}

	/// The length-prefixed frame's size.
	pub(crate) fn size(&self) -> usize {
		Self::frame_size(self.len())
	}

	/// The size of the length-prefixed frame of a `len`-byte payload.
	pub(crate) fn frame_size(len: usize) -> usize {
		1 + VarInt::from_u64(len as u64).map_or(8, |len| len.size()) + len
	}

	/// Write the length-prefixed frame.
	pub(crate) fn encode<W: BufMut>(&self, out: &mut W) {
		out.write(FrameType(*DATAGRAM_TYS.start() | 1)); // 1 byte
		// Safe to unwrap because we check length sanity before queueing datagrams
		out.write(VarInt::from_u64(self.len() as u64).unwrap()); // <= 8 bytes
		match self {
			Self::Prefixed { prefix, payload } => {
				out.put_slice(prefix);
				out.put_slice(payload);
			}
			Self::Chunks { chunks, .. } => {
				for chunk in chunks {
					out.put_slice(chunk);
				}
			}
		}
	}
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct AckFrequency {
	pub(crate) sequence: VarInt,
	pub(crate) ack_eliciting_threshold: VarInt,
	pub(crate) request_max_ack_delay: VarInt,
	pub(crate) reordering_threshold: VarInt,
}

/// draft-ietf-quic-address-discovery-01 §4.1.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(crate) struct ObservedAddress {
	pub(crate) sequence: VarInt,
	pub(crate) address: SocketAddr,
}

impl ObservedAddress {
	// Only the handshake and a change of path need this in the frame decoder.
	#[cold]
	fn decode(ty: FrameType, buf: &mut Bytes) -> coding::Result<Self> {
		let sequence = buf.get()?;
		let ip = if ty == FrameType::OBSERVED_ADDRESS_V4 {
			IpAddr::V4(buf.get::<Ipv4Addr>()?)
		} else {
			IpAddr::V6(buf.get::<Ipv6Addr>()?)
		};
		Ok(Self {
			sequence,
			address: SocketAddr::new(ip, buf.get()?),
		})
	}

	fn ty(self) -> FrameType {
		match self.address {
			SocketAddr::V4(_) => FrameType::OBSERVED_ADDRESS_V4,
			SocketAddr::V6(_) => FrameType::OBSERVED_ADDRESS_V6,
		}
	}

	pub(crate) fn encode(self, buf: &mut impl BufMut) {
		buf.write(self.ty());
		buf.write(self.sequence);
		match self.address.ip() {
			IpAddr::V4(ip) => buf.write(ip),
			IpAddr::V6(ip) => buf.write(ip),
		}
		buf.write(self.address.port());
	}
}

impl FrameStruct for ObservedAddress {
	const SIZE_BOUND: usize = 4 + 8 + 16 + 2;
}

impl AckFrequency {
	pub(crate) fn encode<W: BufMut>(&self, buf: &mut W) {
		buf.write(FrameType::ACK_FREQUENCY);
		buf.write(self.sequence);
		buf.write(self.ack_eliciting_threshold);
		buf.write(self.request_max_ack_delay);
		buf.write(self.reordering_threshold);
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::coding::Codec;
	use assert_matches::assert_matches;

	fn frames(buf: Vec<u8>) -> Vec<Frame> {
		Iter::new(Bytes::from(buf), true)
			.unwrap()
			.collect::<Result<Vec<_>, _>>()
			.unwrap()
	}

	#[test]
	fn padding_runs_decode_as_one_frame() {
		let mut iter = Iter::new(Bytes::from_static(&[0, 0, 0, 0x01, 0, 0]), false).unwrap();
		assert_matches!(iter.next_with_size(), Some((Ok(Frame::Padding), 3)));
		assert_matches!(iter.next_with_size(), Some((Ok(Frame::Ping), 1)));
		assert_matches!(iter.next_with_size(), Some((Ok(Frame::Padding), 2)));
		assert!(iter.next().is_none());
	}

	#[test]
	fn application_close_coding() {
		for &error_code in APPLICATION_ERROR_CODES {
			for reason in [String::new(), "application closed".to_string()] {
				let original = ApplicationClose {
					error_code: VarInt::from_u64(error_code).unwrap(),
					reason,
				};
				let max_len = ApplicationClose::SIZE_BOUND + original.reason.len();
				let mut buf = Vec::new();
				original.encode(&mut buf, max_len);
				assert!(buf.len() <= max_len);
				let frames = frames(buf);
				assert_eq!(frames.len(), 1);
				match &frames[0] {
					Frame::Close(Close::Application(decoded)) => assert_eq!(decoded, &original),
					x => panic!("incorrect frame {x:?}"),
				}
			}
		}
	}

	/// Truncation never splits a character, so the peer decodes the prefix without replacement
	#[test]
	fn close_reason_truncation_keeps_whole_characters() {
		let original = ApplicationClose {
			error_code: VarInt(0),
			reason: "é".repeat(64),
		};
		// An odd budget lands mid-character.
		let mut buf = Vec::new();
		original.encode(&mut buf, ApplicationClose::SIZE_BOUND + 10);
		match &frames(buf)[0] {
			Frame::Close(Close::Application(decoded)) => {
				assert!(!decoded.reason.is_empty());
				assert!(original.reason.starts_with(&decoded.reason));
			}
			x => panic!("incorrect frame {x:?}"),
		}
	}

	#[test]
	fn application_close_reason_truncation() {
		for &error_code in APPLICATION_ERROR_CODES {
			for (reason_len, max_len) in [
				(63, ApplicationClose::SIZE_BOUND),
				(64, ApplicationClose::SIZE_BOUND),
				(16383, ApplicationClose::SIZE_BOUND),
				(16384, ApplicationClose::SIZE_BOUND),
				(128, 64),
				(128, 65),
				(128, 66),
				(128, 80),
				(2048, 1200),
			] {
				let original = ApplicationClose {
					error_code: VarInt::from_u64(error_code).unwrap(),
					reason: (0..reason_len).map(|i| char::from(b'a' + (i % 26) as u8)).collect(),
				};
				let mut buf = Vec::new();
				original.encode(&mut buf, max_len);
				assert!(
					buf.len() <= max_len,
					"error code {error_code}, reason length {reason_len}: encoded {} bytes with a budget of {max_len}",
					buf.len(),
				);
				let frames = frames(buf);
				assert_eq!(frames.len(), 1);
				match &frames[0] {
					Frame::Close(Close::Application(decoded)) => {
						assert_eq!(decoded.error_code, original.error_code);
						assert!(!decoded.reason.is_empty());
						assert!(decoded.reason.len() < original.reason.len());
						assert_eq!(decoded.reason, original.reason[..decoded.reason.len()]);
					}
					x => panic!("incorrect frame {x:?}"),
				}
			}
		}
	}

	/// A budget below the header drops the reason instead of underflowing
	#[test]
	fn close_encoding_below_header() {
		let closes = [
			Close::Connection(ConnectionClose {
				error_code: TransportErrorCode::crypto(0x2a),
				frame_type: Some(FrameType::RESET_STREAM),
				reason: "transport closed".into(),
			}),
			Close::Application(ApplicationClose {
				error_code: VarInt::from_u32(0x4000),
				reason: "application closed".into(),
			}),
		];
		for close in closes {
			for max_len in 0..Close::SIZE_BOUND + 4 {
				let mut buf = Vec::new();
				close.encode(&mut buf, max_len);
				assert_eq!(frames(buf).len(), 1, "budget {max_len}");
			}
		}
	}

	/// The out-of-order example from draft-ietf-quic-receive-ts-03 section 8
	#[test]
	fn receive_timestamps_coding() {
		let mut ranges = ArrayRangeSet::new();
		ranges.insert(87..101);
		// Newest arrival first: 92 to 95 arrived late, after 96 to 100
		let received = [
			(95, 395),
			(94, 394),
			(93, 392),
			(92, 390),
			(100, 380),
			(99, 370),
			(98, 360),
			(97, 355),
			(96, 350),
			(91, 330),
			(90, 320),
			(89, 310),
			(88, 305),
			(87, 300),
		];
		let mut buf = Vec::new();
		Ack::encode(0, &ranges, None, true, &mut buf);
		let header = buf.len();
		assert_eq!(
			ReceiveTimestamps::encode(100, received.iter().copied(), usize::MAX, &mut buf),
			received.len()
		);
		// The draft's three ranges: 4 from 95, 5 from 100, 5 from 91
		let mut field = &buf[header..];
		let mut fields = Vec::new();
		while field.has_remaining() {
			fields.push(field.get_var().unwrap());
		}
		assert_eq!(
			fields,
			[3, 5, 4, 395, 1, 2, 2, 0, 5, 10, 10, 10, 5, 5, 9, 5, 20, 10, 10, 5, 5]
		);

		let frames = frames(buf.clone());
		let [Frame::Ack(ack)] = &frames[..] else {
			panic!("incorrect frames {frames:?}");
		};
		assert_eq!(frames[0].ty(), FrameType::ACK_RECEIVE_TIMESTAMPS);
		assert_eq!(ack.receive_timestamps().unwrap().collect::<Vec<_>>(), received);

		// Space for only the newest range keeps it whole and drops the rest
		let mut short = Vec::new();
		assert_eq!(
			ReceiveTimestamps::encode(100, received.iter().copied(), 9, &mut short),
			4
		);
		assert_eq!(short, [1, 5, 4, 0x41, 0x8b, 1, 2, 2]);
	}

	/// An ACK Delay too large to scale reads as the longest delay, not a wrapped short one
	#[test]
	fn ack_delay_saturates() {
		let mut ranges = ArrayRangeSet::new();
		ranges.insert_one(0);
		for (delay, exponent, micros) in [(100, 3, 800), (1 << 61, 3, u64::MAX), (VarInt::MAX.0, 20, u64::MAX)] {
			let mut buf = Vec::new();
			Ack::encode(delay, &ranges, None, false, &mut buf);
			let frames = frames(buf);
			let [Frame::Ack(ack)] = &frames[..] else {
				panic!("incorrect frames {frames:?}");
			};
			assert_eq!(ack.delay_micros(exponent), micros, "{delay} << {exponent}");
		}
	}

	/// A delta that steps back past the basis, or a range below packet zero, is malformed
	#[test]
	fn receive_timestamps_malformed() {
		for field in [
			&[1u8, 0, 2, 5, 6][..],
			&[1, 3, 5, 1, 1, 1, 1, 1][..],
			&[1, 11, 1, 0][..],
		] {
			let mut buf = Vec::new();
			buf.write(FrameType::ACK_RECEIVE_TIMESTAMPS);
			// Largest 10, no delay, one range of one packet
			buf.extend_from_slice(&[10, 0, 0, 0]);
			buf.extend_from_slice(field);
			assert!(
				Iter::new(buf.into(), false).unwrap().next().unwrap().is_err(),
				"{field:?}"
			);
		}
	}

	#[test]
	fn ack_coding() {
		const PACKETS: &[u64] = &[1, 2, 3, 5, 10, 11, 14];
		let mut ranges = ArrayRangeSet::new();
		for &packet in PACKETS {
			ranges.insert(packet..packet + 1);
		}
		let mut buf = Vec::new();
		const ECN: EcnCounts = EcnCounts {
			ect0: 42,
			ect1: 24,
			ce: 12,
		};
		Ack::encode(42, &ranges, Some(&ECN), false, &mut buf);
		let frames = frames(buf);
		assert_eq!(frames.len(), 1);
		match &frames[0] {
			Frame::Ack(ack) => {
				let mut packets = ack.iter().flatten().collect::<Vec<_>>();
				packets.sort_unstable();
				assert_eq!(&packets[..], PACKETS);
				assert_eq!(ack.ecn, Some(ECN));
			}
			x => panic!("incorrect frame {x:?}"),
		}
	}

	#[test]
	fn ack_frequency_coding() {
		let mut buf = Vec::new();
		let original = AckFrequency {
			sequence: VarInt(42),
			ack_eliciting_threshold: VarInt(20),
			request_max_ack_delay: VarInt(50_000),
			reordering_threshold: VarInt(1),
		};
		original.encode(&mut buf);
		let frames = frames(buf);
		assert_eq!(frames.len(), 1);
		match &frames[0] {
			Frame::AckFrequency(decoded) => assert_eq!(decoded, &original),
			x => panic!("incorrect frame {x:?}"),
		}
	}

	#[test]
	fn reset_stream_at_coding() {
		for reliable_size in [None, Some(VarInt(0)), Some(VarInt(3))] {
			let mut buf = Vec::new();
			ResetStream {
				id: StreamId(2),
				error_code: VarInt(7),
				final_offset: VarInt(9),
				reliable_size,
			}
			.encode(&mut buf);
			assert!(buf.len() <= ResetStream::SIZE_BOUND);
			let frames = frames(buf);
			assert_eq!(frames.len(), 1);
			assert_matches!(
				&frames[0],
				Frame::ResetStream(ResetStream { id: StreamId(2), error_code: VarInt(7), final_offset: VarInt(9), reliable_size: r })
					if *r == reliable_size
			);
		}
	}

	/// Writes one frame
	type Encode<'a> = &'a dyn Fn(&mut Vec<u8>);

	fn new_cid(path: Option<VarInt>) -> NewConnectionId {
		NewConnectionId {
			path,
			sequence: 2,
			retire_prior_to: 1,
			id: ConnectionId::new(&[0xab; 8]),
			reset_token: [0xcd; RESET_TOKEN_SIZE].into(),
		}
	}

	const ECN: EcnCounts = EcnCounts {
		ect0: 4,
		ect1: 2,
		ce: 1,
	};

	/// Each of RFC 10069's frames, encoded naming `path`
	fn multipath_frames(path: crate::path::Id) -> Vec<Vec<u8>> {
		let mut ranges = ArrayRangeSet::new();
		ranges.insert(3..9);
		ranges.insert(12..13);
		let wire = VarInt::from(path);
		let received = || [(12, 50), (8, 40), (7, 35)].into_iter();
		let encoders: [Encode<'_>; 12] = [
			&|buf| PathAck::encode(path, 3, &ranges, None, buf),
			&|buf| PathAck::encode(path, 3, &ranges, Some(&ECN), buf),
			&|buf| PathAck::encode_receive_timestamps(path, 3, &ranges, None, received(), buf),
			&|buf| PathAck::encode_receive_timestamps(path, 3, &ranges, Some(&ECN), received(), buf),
			&|buf| {
				PathAbandon {
					path: wire,
					error_code: VarInt(0x3e),
				}
				.encode(buf)
			},
			&|buf| {
				PathStatus {
					path: wire,
					sequence: VarInt(5),
					status: crate::path::Status::Backup,
				}
				.encode(buf)
			},
			&|buf| {
				PathStatus {
					path: wire,
					sequence: VarInt(6),
					status: crate::path::Status::Available,
				}
				.encode(buf)
			},
			&|buf| new_cid(Some(wire)).encode(buf),
			&|buf| {
				RetireConnectionId {
					path: Some(wire),
					sequence: 1,
				}
				.encode(buf)
			},
			&|buf| encode_max_path_id(path, buf),
			&|buf| encode_paths_blocked(path, buf),
			&|buf| encode_path_cids_blocked(path, VarInt(3), buf),
		];
		encoders
			.iter()
			.map(|encode| {
				let mut buf = Vec::new();
				encode(&mut buf);
				buf
			})
			.collect()
	}

	/// The frames `multipath_frames(path)` encodes, field by field
	fn check_multipath_frames(decoded: &[Frame], path: crate::path::Id) {
		let wire = VarInt::from(path);
		let [
			Frame::PathAck(ack),
			Frame::PathAck(ack_ecn),
			Frame::PathAck(ack_ts),
			Frame::PathAck(ack_ts_ecn),
			Frame::PathAbandon(abandon),
			Frame::PathStatus(backup),
			Frame::PathStatus(available),
			Frame::NewConnectionId(cid),
			Frame::RetireConnectionId(retired),
			Frame::MaxPathId(max),
			Frame::PathsBlocked(blocked),
			Frame::PathCidsBlocked {
				path: cids_blocked,
				next: VarInt(3),
			},
		] = decoded
		else {
			panic!("incorrect frames {decoded:?}");
		};
		for (ack, ecn, timestamps) in [
			(ack, None, None),
			(ack_ecn, Some(ECN), None),
			(ack_ts, None, Some(3)),
			(ack_ts_ecn, Some(ECN), Some(3)),
		] {
			assert_eq!(
				(ack.path, ack.largest, ack.delay, ack.ecn, ack.timestamps),
				(wire, 12, 3, ecn, timestamps)
			);
			let ack = Ack::from(PathAck {
				additional: ack.additional.clone(),
				..*ack
			});
			assert_eq!(ack.iter().collect::<Vec<_>>(), [12..=12, 3..=8]);
		}
		assert_eq!(
			abandon,
			&PathAbandon {
				path: wire,
				error_code: VarInt(0x3e)
			}
		);
		assert_eq!(
			backup,
			&PathStatus {
				path: wire,
				sequence: VarInt(5),
				status: crate::path::Status::Backup
			}
		);
		assert_eq!(
			available,
			&PathStatus {
				path: wire,
				sequence: VarInt(6),
				status: crate::path::Status::Available
			}
		);
		let expected = new_cid(Some(wire));
		assert_eq!(
			(cid.path, cid.sequence, cid.retire_prior_to, cid.id, cid.reset_token),
			(
				expected.path,
				expected.sequence,
				expected.retire_prior_to,
				expected.id,
				expected.reset_token
			)
		);
		assert_eq!(
			retired,
			&RetireConnectionId {
				path: Some(wire),
				sequence: 1
			}
		);
		for x in [max, blocked, cids_blocked] {
			assert_eq!(x, &wire);
		}
		for frame in decoded {
			assert_eq!(
				frame.is_ack_eliciting(),
				!matches!(frame, Frame::PathAck(_)),
				"{frame:?}"
			);
		}
	}

	/// Each of RFC 10069's frames decodes to what was encoded, alone and back to back, for a
	/// one-byte path ID and the largest
	#[test]
	fn multipath_coding() {
		for path in [crate::path::Id(7), crate::path::Id(u32::MAX)] {
			let encoded = multipath_frames(path);
			let alone: Vec<_> = encoded.iter().cloned().flat_map(frames).collect();
			check_multipath_frames(&alone, path);
			check_multipath_frames(&frames(encoded.concat()), path);
		}
	}

	/// Without multipath each of RFC 10069's frames is an unknown type, even cut short to its
	/// type alone, while the RFC 9000 frames that share their shape still decode
	#[test]
	fn multipath_frames_need_multipath() {
		let decode = |buf: Vec<u8>, multipath| Iter::new(buf.into(), multipath).unwrap().next().unwrap();
		let unknown = decode(vec![0x40, 0x3d], false).unwrap_err();

		for buf in multipath_frames(crate::path::Id(1)) {
			let ty = decode(buf.clone(), true).expect("decodes with multipath").ty();
			let mut bare = Vec::new();
			bare.write(ty);
			for buf in [buf, bare] {
				let err = decode(buf, false).unwrap_err();
				assert_eq!((err.ty, err.reason), (Some(ty), unknown.reason), "{ty:?}");
			}
		}

		let mut ranges = ArrayRangeSet::new();
		ranges.insert(0..1);
		let mut plain = Vec::new();
		Ack::encode(0, &ranges, None, false, &mut plain);
		new_cid(None).encode(&mut plain);
		RetireConnectionId {
			path: None,
			sequence: 0,
		}
		.encode(&mut plain);
		let decoded: Vec<_> = Iter::new(plain.into(), false).unwrap().map(Result::unwrap).collect();
		assert_matches!(
			&decoded[..],
			[
				Frame::Ack(_),
				Frame::NewConnectionId(NewConnectionId { path: None, .. }),
				Frame::RetireConnectionId(RetireConnectionId {
					path: None,
					sequence: 0
				}),
			]
		);
	}

	/// A peer's PATH_ACK gets the same range checks as an ACK: none reaches below packet 0
	#[test]
	fn path_ack_ranges_checked() {
		// Largest, delay, range count, then the ranges; and the ranges' bounds, if valid
		for (fields, ranges) in [
			(&[5, 0, 0, 5][..], Some(&[(0, 5)][..])),
			(&[5, 0, 1, 0, 3, 0][..], Some(&[(5, 5), (0, 0)][..])),
			(&[5, 0, 0, 6][..], None),
			(&[5, 0, 1, 0, 4, 0][..], None),
			(&[5, 0, 1, 0, 3, 1][..], None),
			// More ranges than the frame has bytes for
			(&[63, 0, 0x7f, 0xff, 0, 0, 0, 0, 0][..], None),
		] {
			for ty in [FrameType::ACK, FrameType::PATH_ACK] {
				let mut buf = Vec::new();
				buf.write(ty);
				if ty == FrameType::PATH_ACK {
					buf.write(VarInt(1));
				}
				buf.extend_from_slice(fields);
				let decoded = match Iter::new(buf.into(), true).unwrap().next().unwrap() {
					Ok(Frame::Ack(ack)) => Some(ack),
					Ok(Frame::PathAck(ack)) => Some(Ack::from(ack)),
					Ok(frame) => panic!("incorrect frame {frame:?}"),
					Err(_) => None,
				};
				assert_eq!(
					decoded
						.map(|ack| ack.iter().map(|x| (*x.start(), *x.end())).collect::<Vec<_>>())
						.as_deref(),
					ranges,
					"{ty:?} {fields:?}"
				);
			}
		}
	}

	/// A PATH_NEW_CONNECTION_ID is held to NEW_CONNECTION_ID's Retire Prior To and length
	/// bounds (RFC 9000 section 19.15)
	#[test]
	fn path_new_connection_id_bounds() {
		for (retire_prior_to, len, valid) in [
			(2, 1, true),
			(2, MAX_CID_SIZE, true),
			(3, 8, false),
			(2, 0, false),
			(2, MAX_CID_SIZE + 1, false),
		] {
			for path in [None, Some(VarInt(1))] {
				let mut buf = Vec::new();
				new_cid(path).encode(&mut buf);
				// The type, the path, and the sequence number come before Retire Prior To
				let at = buf.len() - RESET_TOKEN_SIZE - 8 - 2;
				buf.truncate(at);
				buf.extend_from_slice(&[retire_prior_to, len as u8]);
				buf.extend(std::iter::repeat_n(0xab, len));
				buf.extend_from_slice(&[0xcd; RESET_TOKEN_SIZE]);
				let decoded = Iter::new(buf.into(), true).unwrap().next().unwrap();
				assert_eq!(decoded.is_ok(), valid, "{path:?} {retire_prior_to} {len}");
			}
		}

		// A CID or reset token cut short
		let mut buf = Vec::new();
		new_cid(Some(VarInt(1))).encode(&mut buf);
		for len in [buf.len() - RESET_TOKEN_SIZE - 1, buf.len() - 1] {
			let decoded = Iter::new(Bytes::copy_from_slice(&buf[..len]), true)
				.unwrap()
				.next()
				.unwrap();
			assert!(decoded.is_err(), "{len}");
		}
	}

	/// Each CID frame's size bound is exact for its largest encoding, with a path or without, and
	/// RFC 10069's other frames fit theirs
	#[test]
	fn multipath_size_bounds() {
		let max = VarInt::MAX;
		for path in [None, Some(max)] {
			let cid = NewConnectionId {
				path,
				sequence: max.into_inner(),
				retire_prior_to: max.into_inner(),
				id: ConnectionId::new(&[0xab; MAX_CID_SIZE]),
				reset_token: [0xcd; RESET_TOKEN_SIZE].into(),
			};
			let mut buf = Vec::new();
			cid.encode(&mut buf);
			assert_eq!(buf.len(), cid.size_bound(), "{path:?}");

			let retire = RetireConnectionId {
				path,
				sequence: max.into_inner(),
			};
			let mut buf = Vec::new();
			retire.encode(&mut buf);
			assert_eq!(buf.len(), retire.size_bound(), "{path:?}");
		}

		let id = crate::path::Id(u32::MAX);
		let encoders: [Encode<'_>; 5] = [
			&|buf| {
				PathAbandon {
					path: max,
					error_code: max,
				}
				.encode(buf)
			},
			&|buf| {
				PathStatus {
					path: max,
					sequence: max,
					status: crate::path::Status::Available,
				}
				.encode(buf)
			},
			&|buf| encode_max_path_id(id, buf),
			&|buf| encode_paths_blocked(id, buf),
			&|buf| encode_path_cids_blocked(id, max, buf),
		];
		for encode in encoders {
			let mut buf = Vec::new();
			encode(&mut buf);
			assert!(buf.len() <= PATH_FRAME_SIZE_BOUND, "{buf:x?}");
		}
	}

	#[test]
	fn immediate_ack_coding() {
		let mut buf = Vec::new();
		FrameType::IMMEDIATE_ACK.encode(&mut buf);
		let frames = frames(buf);
		assert_eq!(frames.len(), 1);
		assert_matches!(&frames[0], Frame::ImmediateAck);
	}

	const APPLICATION_ERROR_CODES: &[u64] = &[
		0,
		63,
		64,
		16383,
		16384,
		(1 << 30) - 1,
		1 << 30,
		VarInt::MAX.into_inner(),
	];

	#[test]
	fn outgoing_datagram_chains_without_copying() {
		let payload = Bytes::from(vec![7; 100]);
		let mut body = (&b"hdr"[..]).chain(payload.clone());
		let before = crate::tests::allocation::ALLOCATIONS.get();
		let datagram = OutgoingDatagram::new(&mut body as &mut dyn Buf);
		assert_eq!(crate::tests::allocation::ALLOCATIONS.get() - before, 0);
		assert!(!body.has_remaining());
		assert_eq!(datagram.len(), 103);
		let OutgoingDatagram::Prefixed { payload: queued, .. } = &datagram else {
			panic!("expected a shared payload")
		};
		assert_eq!(queued.as_ptr(), payload.as_ptr(), "the payload is not copied");

		let mut out = Vec::new();
		datagram.encode(&mut out);
		assert_eq!(out.len(), datagram.size());
		let frame = Iter::new(Bytes::from(out), false).unwrap().next().unwrap().unwrap();
		let Frame::Datagram(frame) = frame else {
			panic!("{frame:?}")
		};
		assert_eq!(&frame.data[..3], b"hdr");
		assert_eq!(frame.data[3..], payload[..]);
	}

	#[test]
	fn outgoing_datagram_keeps_chunk_order_past_the_inline_prefix() {
		for first in [0, 1, 32, 33] {
			let head = Bytes::from(vec![1; first]);
			let middle = Bytes::from(vec![2; 64]);
			let tail = Bytes::from_static(b"tail");
			let datagram = OutgoingDatagram::new(head.clone().chain(middle.clone()).chain(tail.clone()));
			let mut out = Vec::new();
			datagram.encode(&mut out);
			assert_eq!(out.len(), datagram.size());
			assert_eq!(&out[out.len() - datagram.len()..], [head, middle, tail].concat());
		}
	}

	#[test]
	fn datagram_max_payload_is_exact() {
		// Not even an empty frame fits
		assert_eq!(Datagram::max_payload(0), None);
		assert_eq!(Datagram::max_payload(1), None);
		for budget in [2u64, 3, 64, 65, 66, 1200, 16385, 16386, 1 << 20] {
			let payload = Datagram::max_payload(budget).unwrap();
			let frame = |n: u64| OutgoingDatagram::new(Bytes::from(vec![0; n as usize])).size() as u64;
			assert!(frame(payload) <= budget, "{budget}: {payload} overflows");
			assert!(frame(payload + 1) > budget, "{budget}: {payload} isn't the largest");
		}
		assert_eq!(Datagram::max_payload(1200), Some(1197));
	}
}

#[cfg(kani)]
mod proofs;
