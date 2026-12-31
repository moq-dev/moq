//! QMux record I/O over WebSocket: one Binary message per record.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use futures_util::{Sink, Stream};
use kio::clock::{Instant, Interval, MissedTickBehavior, Sleep};
use tokio_tungstenite::tungstenite;

use super::{READ_BUFFER, Transport};
use crate::{Config, Driver, Error, MAX_FRAME_SIZE, Session, Version};

type Message = tungstenite::Message;

/// The `Stream + Sink` bound a WebSocket needs to carry a session.
pub(crate) trait WsStream:
	Stream<Item = Result<Message, tungstenite::Error>> + Sink<Message, Error = tungstenite::Error> + Unpin
{
}
impl<T> WsStream for T where
	T: Stream<Item = Result<Message, tungstenite::Error>> + Sink<Message, Error = tungstenite::Error> + Unpin
{
}

/// WebSocket Pings, and how long the peer may go without sending a frame
///
/// Draft-00 negotiates no idle timeout and has no QX_PING, and WebSocket has none of its own:
/// when the peer's host crashes or its network drops without a TCP FIN, the socket stays open
/// until OS-level TCP keepalive probes, typically hours later. So a draft-00 session pings on the
/// session's PING interval and closes once its idle timeout passes without a frame. Without an
/// idle timeout it still pings at an explicit PING interval, as QUIC does, so a proxy's own idle
/// limit doesn't close it. Later drafts keep the peer alive and close on its silence in-band.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Ping {
	/// How often to send a Ping frame to the peer
	pub(crate) interval: Duration,
	/// Close the session if no frame is received from the peer within this window, if set
	pub(crate) timeout: Option<Duration>,
}

impl Ping {
	/// The Ping a session under `config` runs: draft-00 with an idle timeout or a PING interval only
	pub(super) fn for_session(config: &Config) -> Option<Self> {
		if config.version != Version::QMux00 {
			return None;
		}
		let timeout = config.idle_timeout;
		if timeout.is_none() && config.limits.ping_interval.is_none() {
			return None;
		}
		Some(Self {
			interval: kuic::transport::ping_interval(config.limits.ping_interval, timeout),
			timeout,
		})
	}
}

/// A WebSocket carrying a session, pinging on `qmux-00`, whose session can't probe its peer.
pub(crate) struct WsTransport<T> {
	ws: T,
	pub(crate) pacer: Option<crate::Pacer>,
	ping_config: Option<Ping>,
	ping_changes: Option<kio::Watch<Option<Duration>>>,
	/// Sends a Ping on each tick, once bound.
	ping: Option<Interval>,
	/// The last tick, or the bind time before the first tick.
	last_tick: Instant,
	/// A Ping is due but the socket had no room for it yet.
	ping_due: bool,
	/// Reset by every message; the peer is gone once it elapses.
	deadline: Option<(Sleep, Duration)>,
	/// The largest message the session accepts.
	recv_limit: usize,
	/// Where received records are copied, so each pins no more than the session counts.
	read: BytesMut,
	/// The peer's Close, the end of the stream, or an error was read, so nothing follows.
	ended: bool,
	/// Our Close went out.
	shutdown: bool,
	socket_stats: Option<crate::SharedSocketStats>,
	address: kixel_net::transport::Address,
}

impl<T: WsStream> WsTransport<T> {
	pub(crate) fn new(ws: T, address: kixel_net::transport::Address) -> Self {
		Self {
			ws,
			pacer: None,
			ping_config: None,
			ping_changes: None,
			ping: None,
			last_tick: Instant::ZERO,
			ping_due: false,
			deadline: None,
			recv_limit: MAX_FRAME_SIZE,
			read: BytesMut::new(),
			ended: false,
			shutdown: false,
			socket_stats: None,
			address,
		}
	}

	/// Start a session driving the transport as `wrap` returns it, and connect the draft-00 Ping
	/// timer to runtime limit changes.
	pub(crate) async fn start<W: Transport>(
		mut self,
		side: kuic::Side,
		config: Config,
		wrap: impl FnOnce(Self) -> W,
	) -> Result<(Session, Driver<W>), Error> {
		self.ping_config = Ping::for_session(&config);
		let changes = (config.version == Version::QMux00).then(|| kio::Producer::new(None));
		self.ping_changes = changes.as_ref().map(|changes| changes.consume().into());
		Session::start_with_ping(wrap(self), side, config, changes).await
	}

	#[cfg(test)]
	pub(crate) fn with_ping(mut self, ping: Ping) -> Self {
		self.ping_config = Some(ping);
		self
	}

	pub(crate) fn with_socket_stats(mut self, stats: crate::SharedSocketStats) -> Self {
		self.socket_stats = Some(stats);
		self
	}

	/// Copy a received message into a read buffer of our own, as [`Stream`](super::Stream)
	/// reads into one.
	///
	/// tungstenite slices messages out of its own read buffer, which its growth policy can
	/// leave several times larger than the session counts a record as pinning.
	fn record(&mut self, data: &[u8]) -> Bytes {
		// Reuse the buffer in place once no record still points into it.
		if self.read.capacity() < data.len() && !self.read.try_reclaim(data.len()) {
			self.read = BytesMut::with_capacity(READ_BUFFER.max(data.len()));
		}
		self.read.extend_from_slice(data);
		self.read.split().freeze()
	}

	/// Read the peer's next message, setting `ended` once nothing can follow it.
	fn poll_message(&mut self, cx: &mut Context<'_>) -> Poll<Option<Result<Message, tungstenite::Error>>> {
		let message = ready!(Pin::new(&mut self.ws).poll_next(cx));
		self.ended = matches!(message, Some(Ok(Message::Close(_))) | Some(Err(_)) | None);
		Poll::Ready(message)
	}

	/// Note a Ping that came due; the driver's next flush sends it.
	fn poll_ping(&mut self, waiter: &kio::Waiter) {
		if let Some(changes) = &mut self.ping_changes {
			let mut updated = None;
			// Read each new setting and keep the receive waiter parked for the next one.
			let _ = changes.poll(waiter, |interval| {
				updated = **interval;
				Poll::<()>::Pending
			});
			if let Some(explicit) = updated {
				let timeout = self.deadline.as_ref().map(|(_, timeout)| *timeout);
				let interval = kuic::transport::ping_interval(Some(explicit), timeout);
				if self.ping.as_ref().is_none_or(|ping| ping.period() != interval) {
					self.schedule_ping(interval);
				}
			}
		}
		let Some(ping) = &mut self.ping else {
			return;
		};
		let mut cx = waiter.context();
		while ping.poll_tick(&mut cx).is_ready() {
			self.ping_due = true;
			self.last_tick = kio::clock::now();
		}
	}

	fn schedule_ping(&mut self, interval: Duration) {
		let mut ping = kio::clock::interval_at(self.last_tick.saturating_add(interval), interval);
		ping.set_missed_tick_behavior(MissedTickBehavior::Delay);
		self.ping = Some(ping);
	}
}

impl<T: WsStream> Transport for WsTransport<T> {
	fn bind(&mut self, config: &Config) {
		self.recv_limit = match config.version.uses_records() {
			true => usize::try_from(config.max_record_size).unwrap_or(usize::MAX),
			false => MAX_FRAME_SIZE,
		};
		self.last_tick = kio::clock::now();
		if let Some(config) = self.ping_config {
			// The first tick is one interval out, so we don't ping on connect. A long pause
			// sends one Ping, not a catch-up burst.
			self.schedule_ping(config.interval);
			self.deadline = config.timeout.map(|timeout| (kio::clock::sleep(timeout), timeout));
		}
	}

	fn poll_recv(&mut self, waiter: &kio::Waiter) -> Poll<Result<Bytes, Error>> {
		self.poll_ping(waiter);

		let mut cx = waiter.context();
		// Prefer a message over the deadline: if both are ready, the peer is alive.
		while let Poll::Ready(message) = self.poll_message(&mut cx) {
			// Any message, data or control, proves the peer is alive.
			if let Some((sleep, timeout)) = &mut self.deadline {
				sleep.reset(kio::clock::now().saturating_add(*timeout));
			}
			// scan:allow(error-branch, api): tungstenite's oversized-message error
			let message = match message {
				Some(Ok(message)) => message,
				// The socket is capped at the record limit, so it refuses a larger message
				// before buffering it whole; the socket stays writable for the close.
				Some(Err(tungstenite::Error::Capacity(tungstenite::error::CapacityError::MessageTooLong {
					..
				}))) => return Poll::Ready(Err(Error::FrameTooLarge)),
				// Keep the WebSocket error, so callers can still tell a protocol fault apart.
				Some(Err(err)) => return Poll::Ready(Err(Error::websocket(err))),
				None => return Poll::Ready(Err(Error::Closed)),
			};
			match message {
				// The binding makes an empty message a no-op, unlike an empty record.
				Message::Binary(data) if data.is_empty() => {}
				Message::Binary(data) if data.len() > self.recv_limit => return Poll::Ready(Err(Error::FrameTooLarge)),
				Message::Binary(data) => return Poll::Ready(Ok(self.record(&data))),
				// tungstenite queued the Close reply and refuses any other write now, so a due
				// Ping would fail the flush that sends the reply.
				Message::Close(_) => {
					self.ping_due = false;
					return Poll::Ready(Err(Error::Closed));
				}
				// QMux rides binary messages only; text means the peer speaks something else.
				Message::Text(_) => return Poll::Ready(Err(Error::ProtocolViolation)),
				// tungstenite queues a Pong reply when it reads a Ping; the next flush sends it.
				Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => {}
			}
		}

		if let Some((sleep, _)) = &mut self.deadline {
			ready!(Pin::new(sleep).poll(&mut cx));
			tracing::debug!("websocket ping timeout");
			return Poll::Ready(Err(Error::Closed));
		}
		Poll::Pending
	}

	fn poll_ready(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		Pin::new(&mut self.ws)
			.poll_ready(&mut waiter.context())
			.map_err(|_| Error::Closed)
	}

	fn send(&mut self, record: Bytes) -> Result<(), Error> {
		// Still one message per record, since the message boundary is the record boundary, but
		// tungstenite only appends it to its write buffer until the flush.
		Pin::new(&mut self.ws)
			.start_send(Message::Binary(record))
			.map_err(|_| Error::Closed)
	}

	/// Queues a due Ping first. Waiting for its room here, on the driver's waiter,
	/// matters: the socket keeps a single write waker, which the driver's own writes take.
	fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let mut cx = waiter.context();
		if self.ping_due {
			ready!(Pin::new(&mut self.ws).poll_ready(&mut cx)).map_err(|_| Error::Closed)?;
			Pin::new(&mut self.ws)
				.start_send(Message::Ping(Bytes::new()))
				.map_err(|_| Error::Closed)?;
			self.ping_due = false;
		}
		Pin::new(&mut self.ws).poll_flush(&mut cx).map_err(|_| Error::Closed)
	}

	fn poll_close(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Error>> {
		let mut cx = waiter.context();
		if !self.shutdown {
			ready!(Pin::new(&mut self.ws).poll_close(&mut cx)).map_err(|_| Error::Closed)?;
			self.shutdown = true;
		}
		// Closing a TCP socket with unread peer data can reset it and discard our close, so
		// discard what the peer still sends until its own Close.
		while !self.ended {
			// An error ends the drain like a Close does: our close is already out.
			let _ = ready!(self.poll_message(&mut cx));
		}
		Poll::Ready(Ok(()))
	}

	fn pacer(&self) -> Option<crate::Pacer> {
		self.pacer.clone()
	}

	fn socket_stats(&self) -> Option<crate::SharedSocketStats> {
		self.socket_stats.clone()
	}

	fn address(&self) -> kixel_net::transport::Address {
		self.address
	}
}

#[cfg(test)]
mod tests;
