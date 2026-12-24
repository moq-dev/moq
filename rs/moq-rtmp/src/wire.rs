//! A stream carrying [`kodecs_rtmp`]'s bytes, timed by kio's clock.
//!
//! kodecs-rtmp does no I/O and reads no clock: each state of a connection holds an [`Io`] that
//! queues what to write and takes what was read, and its polls take the time elapsed since the
//! connection began. [`Wire`] moves those bytes and measures that time on kio's monotonic clock,
//! so a simulated clock drives every stamp and a wall-clock step leaves them alone.

use std::io;
use std::time::Duration;

use kodecs_rtmp::Io;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::server::{HANDSHAKE_TIMEOUT, Stream};
use crate::{Error, Result};

/// Read buffer size for pulling RTMP chunk-stream bytes off the socket.
pub(crate) const READ_BUFFER: usize = 16 * 1024;

/// What each side of an RTMP handshake sends: a version byte and two 1536-byte packets.
const HANDSHAKE_SIZE: usize = 1 + 2 * 1536;

/// Wrap a failure of the RTMP connection or of a call on it.
pub(crate) fn rtmp(err: kodecs_rtmp::Error) -> Error {
	Error::Session(format!("rtmp: {err}"))
}

/// A stream carrying one RTMP connection.
pub(crate) struct Wire<S> {
	pub(crate) stream: S,
	start: kio::clock::Instant,
	/// How many bytes [`read`](Self::read) took, which says whether the handshake has arrived.
	received: usize,
	/// What was read off the stream before the connection's [`Io`] would take it, which the next
	/// [`read`](Self::read) hands over first.
	pub(crate) early: Vec<u8>,
	buffer: Box<[u8]>,
	/// Bytes were written since the last flush.
	unflushed: bool,
}

impl<S: Stream> Wire<S> {
	/// Carry a new connection on `stream`, whose time starts now.
	pub(crate) fn new(stream: S) -> Self {
		Self {
			stream,
			start: kio::clock::Instant::now(),
			received: 0,
			early: Vec::new(),
			buffer: vec![0; READ_BUFFER].into_boxed_slice(),
			unflushed: false,
		}
	}

	/// How long ago the connection began, which every poll of its state takes.
	pub(crate) fn elapsed(&self) -> Duration {
		self.start.elapsed()
	}

	/// Whether [`flush`](Self::flush) has anything to do.
	pub(crate) fn owes(&self, io: &Io) -> bool {
		self.unflushed || !io.outgoing().is_empty()
	}

	/// Write everything `io` has queued. Cancel-safe: `io` keeps what was not written.
	pub(crate) async fn write(&mut self, io: &mut Io) -> io::Result<()> {
		while !io.outgoing().is_empty() {
			let n = self.stream.write(io.outgoing()).await?;
			if n == 0 {
				return Err(io::ErrorKind::WriteZero.into());
			}
			io.sent(n);
			self.unflushed = true;
		}
		Ok(())
	}

	/// [`write`](Self::write), then flush, since a buffering transport such as TLS can hold what
	/// the peer waits on until flushed. Cancel-safe.
	pub(crate) async fn flush(&mut self, io: &mut Io) -> io::Result<()> {
		self.write(io).await?;
		if self.unflushed {
			self.stream.flush().await?;
			self.unflushed = false;
		}
		Ok(())
	}

	/// Read once into `io`, returning whether the peer is still there. Cancel-safe.
	///
	/// `io` refuses input until its state was polled until nothing remained and its replies were
	/// [written](Self::write), so a peer that never reads its replies stalls.
	pub(crate) async fn read(&mut self, io: &mut Io) -> Result<bool> {
		if !self.early.is_empty() {
			io.read(&self.early).map_err(rtmp)?;
			self.early = Vec::new();
			return Ok(true);
		}
		let n = self.stream.read(&mut self.buffer).await?;
		io.read(&self.buffer[..n]).map_err(rtmp)?;
		self.received = self.received.saturating_add(n);
		Ok(n != 0)
	}

	/// [`flush`](Self::flush) then [`read`](Self::read) for a connection still being set up: the
	/// peer's whole handshake must arrive within [`HANDSHAKE_TIMEOUT`] of the connection's start.
	pub(crate) async fn exchange(&mut self, io: &mut Io) -> Result<bool> {
		if self.received >= HANDSHAKE_SIZE {
			self.flush(io).await?;
			return self.read(io).await;
		}
		let deadline = self.start.saturating_add(HANDSHAKE_TIMEOUT);
		let connected = kio::clock::timeout_at(deadline, async {
			self.flush(io).await?;
			self.read(io).await
		})
		.await
		.map_err(|_| Error::Session("RTMP handshake timed out".into()))??;
		match connected {
			true => Ok(true),
			false => Err(Error::Session("rtmp peer closed during handshake".into())),
		}
	}
}

#[cfg(test)]
pub(crate) mod test;
