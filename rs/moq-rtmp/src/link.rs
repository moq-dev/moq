//! Drives a [`kodecs_rtmp`] connection over an async byte stream, timed by kio's clock.

use kodecs_rtmp::Io;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::Result;
use crate::server::Stream;

/// The most taken off the socket at once, and the most read ahead of an [`Io`] that wants none.
pub(crate) const READ_BUFFER: usize = 16 * 1024;

/// One connection's socket. Every call is cancel-safe: what was written is reported to the [`Io`]
/// at once, and what was read is handed to it or kept.
pub(crate) struct Link<S> {
	pub(crate) stream: S,
	start: kio::clock::Instant,
	/// Written since the last flush.
	unflushed: bool,
	/// Read by [`Self::read_ahead`] and not handed to the [`Io`] yet.
	ahead: Vec<u8>,
	buffer: Box<[u8]>,
}

impl<S: Stream> Link<S> {
	pub(crate) fn new(stream: S) -> Self {
		Self {
			stream,
			start: kio::clock::Instant::now(),
			unflushed: false,
			ahead: Vec::new(),
			buffer: vec![0; READ_BUFFER].into_boxed_slice(),
		}
	}

	/// The time since the connection began, which stamps what we send.
	pub(crate) fn now(&self) -> Duration {
		self.start.elapsed()
	}

	/// Write everything `io` owes the peer, then flush it.
	pub(crate) async fn write(&mut self, io: &mut Io) -> Result<()> {
		self.send(io).await?;
		self.flush().await
	}

	/// Write everything `io` owes the peer, which a buffering transport such as TLS can hold until
	/// [flushed](Self::flush).
	pub(crate) async fn send(&mut self, io: &mut Io) -> Result<()> {
		while !io.outgoing().is_empty() {
			let written = self.stream.write(io.outgoing()).await?;
			if written == 0 {
				return Err(std::io::Error::from(std::io::ErrorKind::WriteZero).into());
			}
			io.sent(written);
			self.unflushed = true;
		}
		Ok(())
	}

	pub(crate) async fn flush(&mut self) -> Result<()> {
		if self.unflushed {
			self.stream.flush().await?;
			self.unflushed = false;
		}
		Ok(())
	}

	/// Read once into `io`, returning whether the peer is still there.
	pub(crate) async fn read(&mut self, io: &mut Io) -> Result<bool> {
		if !self.ahead.is_empty() {
			io.read(&std::mem::take(&mut self.ahead)).map_err(crate::Error::rtmp)?;
			return Ok(true);
		}
		let read = self.stream.read(&mut self.buffer).await?;
		io.read(&self.buffer[..read]).map_err(crate::Error::rtmp)?;
		Ok(read != 0)
	}

	/// Read once without an [`Io`] to take it, to learn whether the peer is still there. Fails once
	/// [`READ_BUFFER`] is kept.
	pub(crate) async fn read_ahead(&mut self) -> Result<bool> {
		let room = READ_BUFFER.saturating_sub(self.ahead.len());
		if room == 0 {
			return Err(crate::Error::Session(format!(
				"the peer sent {READ_BUFFER} bytes ahead of its answer"
			)));
		}
		self.ahead.reserve(room);
		let read = (&mut self.stream).take(room as u64).read_buf(&mut self.ahead).await?;
		Ok(read != 0)
	}
}

#[cfg(test)]
pub(crate) mod wire;
