use std::task::Poll;

use bytes::Bytes;

use crate::{Config, Error};

/// Record I/O over a reliable transport, polled by a session's [`Driver`](crate::Driver).
///
/// Each record is one complete QMux record, or one frame on draft-00: a WebSocket message
/// carries one, and a byte stream delimits them itself. The `native` feature supplies
/// `Stream` for Tokio byte streams. Implement this trait for a transport with its own
/// message boundaries or lifecycle.
///
/// The driver polls receiving and sending from one task, so a write blocked on the
/// transport never stalls reads, and the session sheds unreliable datagrams rather than
/// buffering them behind a stalled transport.
///
/// # Wakeups
///
/// The driver polls a method again only after the `waiter` it passed was woken, so each
/// `poll_*` method must arrange that wakeup before it returns [`Poll::Pending`], as a future
/// does with its [`Context`](std::task::Context): poll the I/O underneath through
/// [`waiter.context()`](kio::Waiter::context), or register `waiter` on whatever will wake it.
/// A `Pending` without that wakeup stalls the session.
///
/// [`poll_recv`](Self::poll_recv) gets a waiter of its own, and the driver polls it only
/// after that waiter is woken. [`poll_flush`](Self::poll_flush) runs only after a step
/// that received or queued a record, or whose last flush did not finish. So a transport that
/// writes on its own, such as a keep-alive Ping or a Pong reply, notes it from `poll_recv`
/// (waking that waiter from its timer), and the flush that follows queues and sends it, waiting
/// for room on the flush's waiter.
pub trait Transport {
	/// Bind the session's framing, before the first poll.
	fn bind(&mut self, _config: &Config) {}

	/// Receive the next complete record.
	///
	/// An error ends the receive side; the driver does not poll it again.
	fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Error>>;

	/// Wait for room to queue another record with [`send`](Self::send).
	fn poll_ready(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>>;

	/// Queue one record, after [`poll_ready`](Self::poll_ready) found room.
	fn send(&mut self, record: Bytes) -> Result<(), Error>;

	/// Write out everything queued.
	///
	/// The driver polls this after a step that received or queued a record, or whose last
	/// flush did not finish, so it also sends control messages the transport queued while
	/// receiving, such as a WebSocket Pong.
	fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>>;

	/// Flush and gracefully close the transport, then drain the peer until it finishes: the end
	/// of a byte stream, or a WebSocket Close. Only the peer bounds that, so the driver bounds
	/// the wait.
	fn poll_close(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>>;

	/// Live limits when the transport can pace bytes before decoding records.
	fn pacer(&self) -> Option<crate::Pacer> {
		None
	}

	/// Statistics for the connection underneath, if it exposes any.
	///
	/// A transport that returns `None` leaves the session reporting only what it can measure
	/// itself, i.e. the `QX_PING` round trip.
	fn socket_stats(&self) -> Option<crate::SharedSocketStats> {
		None
	}

	/// Where the session's request target travels. Most transports carry no request URI,
	/// so the default is [`Address::Setup`](kixel_net::transport::Address::Setup).
	fn address(&self) -> kixel_net::transport::Address {
		kixel_net::transport::Address::Setup
	}
}

/// The size of each read buffer: one default record with its size field, or one draft-00
/// frame. Records are sliced out of it, and the session counts every slice as pinning a whole
/// buffer of this size. A larger record gets a buffer of its own size.
#[cfg(feature = "native")]
pub(crate) const READ_BUFFER: usize = crate::MAX_FRAME_SIZE;

#[cfg(feature = "native")]
mod stream;
#[cfg(feature = "native")]
pub use stream::Stream;
#[cfg(feature = "native")]
pub(crate) use stream::build as build_stream_session;

#[cfg(feature = "native")]
mod websocket;
#[cfg(all(test, feature = "native"))]
pub(crate) use websocket::Ping;
#[cfg(feature = "native")]
pub(crate) use websocket::WsTransport;

/// Implement [`Transport`] for a newtype by forwarding every method to its only field, so a
/// transport module can name its driver without exposing the third-party types inside it.
#[cfg(feature = "native")]
macro_rules! forward {
	($wrapper:ident) => {
		$crate::transport::forward!(@impl [] $wrapper);
	};
	($wrapper:ident<$t:ident>, $($bound:tt)*) => {
		$crate::transport::forward!(@impl [$t: $($bound)*] $wrapper<$t>);
	};
	(@impl [$($generics:tt)*] $wrapper:ty) => {
		impl<$($generics)*> $crate::transport::Transport for $wrapper {
			fn bind(&mut self, config: &$crate::Config) {
				self.0.bind(config)
			}

			fn poll_recv(&mut self, waiter: &kio::Waiter) -> std::task::Poll<Result<bytes::Bytes, $crate::Error>> {
				self.0.poll_recv(waiter)
			}

			fn poll_ready(&mut self, waiter: &kio::Waiter) -> std::task::Poll<Result<(), $crate::Error>> {
				self.0.poll_ready(waiter)
			}

			fn send(&mut self, record: bytes::Bytes) -> Result<(), $crate::Error> {
				self.0.send(record)
			}

			fn poll_flush(&mut self, waiter: &kio::Waiter) -> std::task::Poll<Result<(), $crate::Error>> {
				self.0.poll_flush(waiter)
			}

			fn poll_close(&mut self, waiter: &kio::Waiter) -> std::task::Poll<Result<(), $crate::Error>> {
				self.0.poll_close(waiter)
			}

			fn pacer(&self) -> Option<$crate::Pacer> {
				self.0.pacer()
			}

			fn socket_stats(&self) -> Option<$crate::SharedSocketStats> {
				self.0.socket_stats()
			}

			fn address(&self) -> kixel_net::transport::Address {
				self.0.address()
			}
		}
	};
}
#[cfg(feature = "native")]
pub(crate) use forward;
