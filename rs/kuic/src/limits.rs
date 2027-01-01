use std::num::NonZeroU64;

use thiserror::Error;

use crate::{Duration, MAX_STREAM_COUNT, VarInt};

/// Flow-control windows, stream counts, bitrate caps, and the PING interval, at construction in
/// [`transport::Config::limits`](crate::transport::Config::limits) or on a live connection through
/// [`Connection::set_limits`](crate::connection::Connection::set_limits), such as a relay widening
/// them once it knows the peer is another relay, or capping its bitrate once it knows the peer's
/// grant, or probing a peer link faster
///
/// Each limit is `None` to take the default at construction, or to leave it as it is on a live
/// connection. Each is non-zero because zero streams or a zero window credits nothing and wedges
/// the connection, and a zero PING interval would probe without pause. Build one from
/// [`Limits::default`] and set the fields to change.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
	/// Max concurrent streams each side may open, applied to each direction: this many
	/// bidirectional and this many unidirectional
	///
	/// The peer hears it as its limit, and an open here waits on it as well as on the peer's,
	/// unless [`max_local_streams`](Self::max_local_streams) takes its place. A stream counts
	/// until all its state is gone, which waits for the peer to acknowledge how it ended.
	pub max_streams: Option<NonZeroU64>,
	/// Max concurrent streams this side may open in each direction, in place of `max_streams`
	///
	/// The peer's own limit still applies, and it never hears this one. Opens here follow
	/// `max_streams` until this is set, and only this afterwards.
	pub max_local_streams: Option<NonZeroU64>,
	/// Connection-wide receive window, in bytes: 4 MiB by default on a QUIC connection, and
	/// 1 MiB on kuic's mux
	///
	/// Bounds what one peer can make this side buffer across all of its streams. A window as
	/// large as a QUIC varint allows ([`VarInt::MAX`]) leaves the connection unbounded, so only
	/// the open streams times `stream_receive_window` limit it.
	pub receive_window: Option<NonZeroU64>,
	/// Receive window of each stream, in bytes
	///
	/// Setting this smaller than `receive_window` helps ensure that a single stream doesn't
	/// monopolize receive buffers. Changed on a live connection, it applies as each stream's
	/// credit is next extended.
	pub stream_receive_window: Option<NonZeroU64>,
	/// The part of its receive window a bidirectional stream starts with, in bytes, `None` for
	/// all of it
	///
	/// The rest is granted once its reader took an eighth of that or waits for more than that, up
	/// to the window it sets ([`recv::Stream::set_window`](crate::recv::Stream::set_window)). So
	/// streams nobody reads past a header, or whose readers keep a small window, hold little of
	/// `receive_window` between them. The peer learns it in the handshake, so a live connection
	/// keeps the one it was built with.
	pub initial_bidi_window: Option<NonZeroU64>,
	/// Cap on outgoing data held until the peer acknowledges it, in bytes
	///
	/// Data counts until the buffer it was written from is released, and so does tracking which
	/// parts of it the peer acknowledged or the network lost. A [`Bytes`](bytes::Bytes) the caller
	/// sliced from a larger buffer counts by its own length, not that buffer's.
	///
	/// A full window blocks new writes. Tracking many separate ranges of data already written can
	/// exceed it for a while, until the peer acknowledges more.
	pub send_window: Option<NonZeroU64>,
	/// Cap on what the peer sends, held by pacing its connection credit
	///
	/// Stream data and datagram payload both count. Credit already granted cannot be withdrawn,
	/// so a lowered cap is reached once the peer spends it, and a datagram past the cap is dropped.
	/// A cap set at construction counts the initial window as credit already granted. The
	/// `qmux` crate refuses a cap, since it never paces; kuic's own mux ignores one.
	pub receive_rate: Option<Rate>,
	/// Cap on what this side sends, counting every ack-eliciting packet, retransmissions and loss
	/// probes included
	///
	/// Set at construction, it counts the handshake too. The `qmux` crate refuses a cap, since it
	/// never paces; kuic's own mux ignores one.
	pub send_rate: Option<Rate>,
	/// How long the peer may go unheard before a probe goes out, by default derived from the
	/// effective idle timeout (see [`transport::ping_interval`](crate::transport::ping_interval))
	///
	/// Set it for a NAT binding that lives shorter than the idle timeout, or to learn sooner that
	/// a peer went quiet or, on QUIC, stopped hearing us: either makes it stale after twice this
	/// interval, counted for the latter from a send it never acknowledged, of which even an idle or
	/// receive-only connection makes one per interval. Each QUIC or QMux connection
	/// probes up to an eighth of it early, so idle connections don't probe in lockstep. One no shorter than
	/// the effective idle timeout could never keep the connection up, so the derived interval
	/// runs instead. A peer can't drive this one, so unlike the derived interval it has no floor.
	///
	/// A peer advertising a shorter idle timeout than ours is probed sooner but turns stale no sooner.
	/// Where we set none, one advertising a long timeout is probed no later than at the default's.
	pub ping_interval: Option<Duration>,
}

/// A bitrate cap in one direction of a connection, averaged with one second of it as a burst
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rate {
	/// No cap
	Unlimited,
	/// At most this many bytes per second
	BytesPerSecond(NonZeroU64),
}

impl Limits {
	/// Refuse the limits a peer would reject: a stream count past 2^60, or a receive window
	/// past a QUIC varint
	pub fn validate(&self) -> Result<(), LimitsError> {
		let varint = |window: Option<NonZeroU64>| window.is_some_and(|window| VarInt::from_u64(window.get()).is_err());
		if self.max_streams.is_some_and(|streams| streams.get() > MAX_STREAM_COUNT) {
			return Err(LimitsError::MaxStreams);
		}
		if varint(self.receive_window) {
			return Err(LimitsError::ReceiveWindow);
		}
		if varint(self.stream_receive_window) {
			return Err(LimitsError::StreamReceiveWindow);
		}
		if varint(self.initial_bidi_window) {
			return Err(LimitsError::InitialBidiWindow);
		}
		if self.ping_interval.is_some_and(|interval| interval.is_zero()) {
			return Err(LimitsError::PingInterval);
		}
		Ok(())
	}
}

/// Why [`Limits`] cannot be applied
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum LimitsError {
	/// The stream limit is past the 2^60 a peer accepts
	#[error("max_streams must be at most 2^60")]
	MaxStreams,
	/// The receive window does not fit a QUIC varint
	#[error("receive_window must fit a QUIC varint")]
	ReceiveWindow,
	/// The stream receive window does not fit a QUIC varint
	#[error("stream_receive_window must fit a QUIC varint")]
	StreamReceiveWindow,
	/// The PING interval is zero
	#[error("ping_interval must be non-zero")]
	PingInterval,
	/// The initial window of bidirectional streams does not fit a QUIC varint
	#[error("initial_bidi_window must fit a QUIC varint")]
	InitialBidiWindow,
}

#[cfg(test)]
mod tests {
	use super::*;

	fn limits(max_streams: u64, receive_window: u64, send_window: u64) -> Limits {
		Limits {
			max_streams: NonZeroU64::new(max_streams),
			receive_window: NonZeroU64::new(receive_window),
			stream_receive_window: NonZeroU64::new(receive_window),
			send_window: NonZeroU64::new(send_window),
			..Limits::default()
		}
	}

	#[test]
	fn validate_accepts_the_wire_maximums() {
		assert_eq!(Limits::default().validate(), Ok(()));
		assert_eq!(
			limits(MAX_STREAM_COUNT, VarInt::MAX.into_inner(), u64::MAX).validate(),
			Ok(())
		);
	}

	#[test]
	fn validate_refuses_what_a_peer_would_reject() {
		assert_eq!(
			limits(MAX_STREAM_COUNT + 1, 1, 1).validate(),
			Err(LimitsError::MaxStreams)
		);
		assert_eq!(
			limits(1, VarInt::MAX.into_inner() + 1, 1).validate(),
			Err(LimitsError::ReceiveWindow)
		);
		let stream = Limits {
			stream_receive_window: NonZeroU64::new(VarInt::MAX.into_inner() + 1),
			..Limits::default()
		};
		assert_eq!(stream.validate(), Err(LimitsError::StreamReceiveWindow));
	}
}
