//! Messages over one transport stream, whole or not at all.

use std::task::{Poll, ready};

use bytes::{Buf, BytesMut};

use super::{Error, ResetCode, violation};
use crate::{
	transport::{poll, poll::Lease as _},
	wire::{DecodeError, Decoder, MAX_VARINT, Message, frame},
};

/// How a stream ended before this side was done with it.
#[derive(Debug)]
pub(crate) enum Ended {
	/// The peer reset or stopped it.
	Reset(ResetCode),
	/// The transport gave it up, with its session or for want of room. The link fails with it,
	/// deaf to that much of what the peer says.
	Failed(Error),
}

impl Ended {
	fn new(err: &impl crate::transport::Error) -> Self {
		match err.stream_error() {
			Some(code) => Self::Reset(ResetCode(code)),
			None => Self::Failed(Error::transport(err)),
		}
	}
}

/// What a read of a stream found.
pub(crate) enum Recv<T> {
	Message(T),
	/// The peer finished the stream, between messages.
	Finished,
	Ended(Ended),
	/// The bytes are no message.
	Malformed(DecodeError),
}

impl<T> Recv<T> {
	/// A message, or `None` once the peer finished or reset the stream.
	pub fn optional(self) -> Result<Option<T>, Error> {
		match self {
			Self::Message(msg) => Ok(Some(msg)),
			Self::Finished | Self::Ended(Ended::Reset(_)) => Ok(None),
			Self::Ended(Ended::Failed(err)) => Err(err),
			Self::Malformed(err) => Err(violation(err.to_string())),
		}
	}
}

/// What a read does with the bytes it found.
enum Take {
	Read,
	/// Leave them for the next read.
	Leave,
}

/// A receive stream read one value at a time.
pub(crate) struct Reader<R> {
	stream: R,
	/// What the next value takes, as far as its first bytes say.
	want: usize,
}

impl<R: poll::RecvStream> Reader<R> {
	/// Read `stream` ahead of any the services keep: a transport out of room gives up theirs
	/// first.
	pub fn new(mut stream: R) -> Self {
		stream.set_priority(i64::MAX);
		Self { stream, want: 1 }
	}

	/// The stream, ranked as it came.
	pub fn into_inner(mut self) -> R {
		self.stream.set_priority(0);
		self.stream
	}

	pub fn stop(&mut self, code: ResetCode) {
		self.stream.stop(code.0);
	}

	/// Read what `measure` says the front of the stream holds. It answers with the bytes the
	/// value takes, which may name more than arrived, from the first `peek` bytes. Only a value
	/// that fits those may be left.
	fn poll_value<T>(
		&mut self,
		waiter: &kio::Waiter,
		peek: usize,
		take: Take,
		measure: impl Fn(&[u8]) -> Result<usize, DecodeError>,
		decode: impl FnOnce(&[u8]) -> Result<T, DecodeError>,
	) -> Poll<Recv<T>> {
		loop {
			let mut lease = match ready!(self.stream.poll_lease(waiter, self.want)) {
				Ok(lease) => lease,
				Err(err) => return Poll::Ready(Recv::Ended(Ended::new(&err))),
			};
			let held = lease.remaining();
			if held == 0 {
				return Poll::Ready(Recv::Finished);
			}
			let mut head = [0; 2 * MAX_VARINT];
			let mut len = 0;
			for chunk in lease.chunks() {
				let take = chunk.len().min(peek - len);
				head[len..len + take].copy_from_slice(&chunk[..take]);
				len += take;
				if len == peek {
					break;
				}
			}
			let want = match measure(&head[..len]) {
				Ok(want) => want,
				// Its length has yet to arrive whole.
				Err(DecodeError::Short) if len < peek => held + 1,
				Err(err) => return Poll::Ready(Recv::Malformed(err)),
			};
			if held < want {
				if held < self.want {
					// Leased short, so nothing more comes.
					return Poll::Ready(Recv::Malformed(DecodeError::Short));
				}
				self.want = want;
				continue;
			}
			self.want = 1;
			let value = match take {
				Take::Read => {
					let value = decode(&lease.copy_to_bytes(want));
					lease.release();
					value
				}
				Take::Leave => decode(&head[..want]),
			};
			return Poll::Ready(match value {
				Ok(value) => Recv::Message(value),
				// The whole value arrived, so it claims more than its own length.
				Err(DecodeError::Short) => {
					Recv::Malformed(DecodeError::Invalid("a message is shorter than its fields"))
				}
				Err(err) => Recv::Malformed(err),
			});
		}
	}

	pub fn poll_varint(&mut self, waiter: &kio::Waiter) -> Poll<Recv<u64>> {
		self.poll_value(waiter, 1, Take::Read, varint_len, |bytes| Decoder::new(bytes).varint())
	}

	/// True on FIN, false as soon as even one trailing byte arrives.
	pub fn poll_fin(&mut self, waiter: &kio::Waiter) -> Poll<Result<bool, Ended>> {
		let lease = ready!(self.stream.poll_lease(waiter, 1)).map_err(|err| Ended::new(&err))?;
		Poll::Ready(Ok(!lease.has_remaining()))
	}

	/// The varint the stream begins with, left there for the next read.
	pub fn poll_peek(&mut self, waiter: &kio::Waiter) -> Poll<Recv<u64>> {
		self.poll_value(waiter, MAX_VARINT, Take::Leave, varint_len, |bytes| {
			Decoder::new(bytes).varint()
		})
	}

	/// Pass the varint [`Self::poll_peek`] read.
	pub fn skip(&mut self) {
		// It arrived whole, so only a stream that failed since has less, which its next read says.
		let _ = self.poll_varint(&kio::Waiter::noop());
	}

	pub fn poll_message<M: Message>(&mut self, waiter: &kio::Waiter) -> Poll<Recv<M>> {
		let peek = if M::TYPED { 2 * MAX_VARINT } else { MAX_VARINT };
		let measure = |head: &[u8]| {
			let mut buf = Decoder::new(head);
			let (_, len) = frame::<M>(&mut buf)?;
			Ok(head.len() - buf.remaining() + len)
		};
		self.poll_value(waiter, peek, Take::Read, measure, |bytes| {
			let mut buf = Decoder::new(bytes);
			let (typ, _) = frame::<M>(&mut buf)?;
			M::decode(typ, buf)
		})
	}

	/// A varint and a flag, which a Route Stream opens with.
	pub fn poll_header<T>(
		&mut self,
		waiter: &kio::Waiter,
		decode: impl FnOnce(&mut Decoder<'_>) -> Result<T, DecodeError>,
	) -> Poll<Recv<T>> {
		let measure = |head: &[u8]| Ok(head.first().map_or(1, |first| first.leading_ones() as usize + 2));
		self.poll_value(waiter, 1, Take::Read, measure, |bytes| decode(&mut Decoder::new(bytes)))
	}
}

/// How many bytes the varint starting `head` takes.
fn varint_len(head: &[u8]) -> Result<usize, DecodeError> {
	Ok(head.first().map_or(1, |first| first.leading_ones() as usize + 1))
}

/// A send stream written one message at a time.
pub(crate) struct Writer<W> {
	stream: W,
	buf: BytesMut,
	/// Bytes the transport took, which tell a slow peer from a stuck one.
	written: u64,
}

impl<W: poll::SendStream> Writer<W> {
	pub fn new(stream: W) -> Self {
		Self {
			stream,
			buf: BytesMut::new(),
			written: 0,
		}
	}

	pub fn buffer(&mut self, bytes: &[u8]) {
		self.buf.extend_from_slice(bytes);
	}

	pub fn push<M: Message>(&mut self, msg: &M) -> Result<(), Error> {
		let bytes = msg.to_vec().map_err(|_| Error::Invalid("a message past 65535 bytes"))?;
		self.buffer(&bytes);
		Ok(())
	}

	pub fn written(&self) -> u64 {
		self.written
	}

	/// Ready once the transport took everything buffered.
	pub fn poll_flush(&mut self, waiter: &kio::Waiter) -> Poll<Result<(), Ended>> {
		while self.buf.has_remaining() {
			match ready!(self.stream.poll_write_buf(waiter, &mut self.buf)) {
				Ok(n) => self.written += n as u64,
				Err(err) => return Poll::Ready(Err(Ended::new(&err))),
			}
		}
		Poll::Ready(Ok(()))
	}

	/// Ready once the peer stopped the stream.
	pub fn poll_stopped(&self, waiter: &kio::Waiter) -> Poll<Ended> {
		match ready!(self.stream.poll_closed(waiter)) {
			Ok(()) => Poll::Pending,
			Err(err) => Poll::Ready(Ended::new(&err)),
		}
	}

	/// End the stream, or reset it if the transport has yet to take all of a message: the peer
	/// would take one cut short for a violation.
	pub fn finish(&mut self) {
		if self.buf.has_remaining() {
			return self.reset(ResetCode::CANCELLED);
		}
		// It fails only on a stream already ended, which says as much.
		let _ = self.stream.finish();
	}

	pub fn reset(&mut self, code: ResetCode) {
		self.stream.reset(code.0);
	}
}
