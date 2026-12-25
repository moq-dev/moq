//! The `kixel-00-wip` codec: every message a link carries, as plain values.
//!
//! Decoding refuses anything the draft forbids and never allocates more than the message it
//! reads. What a message means for a link is the driver's concern.

mod auth;
mod control;
mod dial;
mod route;
mod setup;

pub(crate) use auth::{Auth, AuthReply, MAX_REASON};
pub(crate) use control::{Goaway, Probe};
pub(crate) use dial::{DatagramVerdict, Dial, DialDatagram, MAX_DATAGRAM, MAX_PROTOCOL, Verdict};
pub(crate) use route::{Header, MAX_PREFIX_BYTES, MAX_PREFIXES, Route, prefix_size};
pub use setup::ProbeLevel;
pub(crate) use setup::{Setup, valid_implementation, valid_target};

use crate::Path;

/// The most bytes a message holds after its length.
pub(crate) const MAX_MESSAGE: usize = 65_535;

/// The most bytes a varint takes.
pub(crate) const MAX_VARINT: usize = 9;

/// The first varint of every stream.
pub(crate) mod stream {
	pub const SETUP: u64 = 0x1;
	pub const AUTH: u64 = 0x2;
	pub const ROUTE: u64 = 0x3;
	pub const PROBE: u64 = 0x4;
	pub const GOAWAY: u64 = 0x5;
}

/// Why a message failed to decode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum DecodeError {
	/// The buffer ends before the value does.
	#[error("the message is truncated")]
	Short,
	/// The draft forbids the value.
	#[error("{0}")]
	Invalid(&'static str),
}

/// The message holds more than [`MAX_MESSAGE`] bytes, or a value the draft forbids sending.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the message cannot be encoded")]
pub(crate) struct EncodeError;

/// Reads values off the front of a buffer.
#[derive(Clone, Copy)]
pub(crate) struct Decoder<'a>(&'a [u8]);

impl<'a> Decoder<'a> {
	pub fn new(buf: &'a [u8]) -> Self {
		Self(buf)
	}

	pub fn remaining(&self) -> usize {
		self.0.len()
	}

	pub fn bytes(&mut self, len: usize) -> Result<&'a [u8], DecodeError> {
		let (head, rest) = self.0.split_at_checked(len).ok_or(DecodeError::Short)?;
		self.0 = rest;
		Ok(head)
	}

	pub fn u8(&mut self) -> Result<u8, DecodeError> {
		let (first, rest) = self.0.split_first().ok_or(DecodeError::Short)?;
		self.0 = rest;
		Ok(*first)
	}

	pub fn bool(&mut self) -> Result<bool, DecodeError> {
		match self.u8()? {
			0 => Ok(false),
			1 => Ok(true),
			_ => Err(DecodeError::Invalid("a flag is neither 0 nor 1")),
		}
	}

	/// A leading-ones varint: the ones before the first zero bit count the bytes that follow.
	pub fn varint(&mut self) -> Result<u64, DecodeError> {
		let first = self.u8()?;
		let extra = first.leading_ones();
		// Past seven ones there is no zero bit, and no value bit either.
		let mask = 0xffu32 >> (extra + 1).min(8);
		let tail = self.bytes(extra as usize)?;
		Ok(tail.iter().fold(u64::from(u32::from(first) & mask), |value, byte| {
			value << 8 | u64::from(*byte)
		}))
	}

	/// Bytes behind their length, at most `max` of them.
	pub fn blob(&mut self, max: usize) -> Result<&'a [u8], DecodeError> {
		let len = self.varint()?;
		if len > max as u64 {
			return Err(DecodeError::Invalid("a field is longer than its limit"));
		}
		self.bytes(len as usize)
	}

	pub fn string(&mut self, max: usize) -> Result<&'a str, DecodeError> {
		std::str::from_utf8(self.blob(max)?).map_err(|_| DecodeError::Invalid("a string is not UTF-8"))
	}

	pub fn path(&mut self) -> Result<Path, DecodeError> {
		Path::new(self.string(Path::MAX_BYTES)?).map_err(|_| DecodeError::Invalid("an invalid path"))
	}

	/// A count of entries that take at least `min` bytes each, so it never exceeds what is left.
	pub fn count(&mut self, min: usize) -> Result<usize, DecodeError> {
		let count = self.varint()?;
		match count <= (self.remaining() / min) as u64 {
			true => Ok(count as usize),
			false => Err(DecodeError::Invalid("a count passes the end of its message")),
		}
	}

	/// Whatever is left must be nothing.
	pub fn finish(self) -> Result<(), DecodeError> {
		match self.0.is_empty() {
			true => Ok(()),
			false => Err(DecodeError::Invalid("a message is longer than its fields")),
		}
	}
}

/// Appends values to a buffer.
#[derive(Default)]
pub(crate) struct Encoder(Vec<u8>);

impl Encoder {
	pub fn into_inner(self) -> Vec<u8> {
		self.0
	}

	pub fn u8(&mut self, value: u8) {
		self.0.push(value);
	}

	pub fn bytes(&mut self, bytes: &[u8]) {
		self.0.extend_from_slice(bytes);
	}

	/// The shortest leading-ones form of `value`.
	pub fn varint(&mut self, value: u64) {
		let len = varint_size(value);
		let bytes = value.to_be_bytes();
		// One leading one per byte that follows, then the value's own top bits.
		let ones = !(0xffu32 >> (len - 1)) as u8;
		match bytes.len().checked_sub(len) {
			Some(top) => {
				self.u8(ones | bytes[top]);
				self.bytes(&bytes[top + 1..]);
			}
			None => {
				self.u8(ones);
				self.bytes(&bytes);
			}
		}
	}

	pub fn blob(&mut self, bytes: &[u8]) {
		self.varint(bytes.len() as u64);
		self.bytes(bytes);
	}

	/// `body` behind its length.
	pub fn message(&mut self, body: Self) -> Result<(), EncodeError> {
		if body.0.len() > MAX_MESSAGE {
			return Err(EncodeError);
		}
		self.blob(&body.0);
		Ok(())
	}
}

/// The bytes `value` takes as a varint.
pub(crate) fn varint_size(value: u64) -> usize {
	let bits = 64 - value.leading_zeros() as usize;
	bits.div_ceil(7).clamp(1, MAX_VARINT)
}

/// A message as it stands on its stream.
pub(crate) trait Message: Sized {
	/// Whether a varint naming the message's type goes before its length.
	const TYPED: bool;

	/// Decode the whole of `body`, which holds the message named `typ`.
	fn decode(typ: u64, body: Decoder<'_>) -> Result<Self, DecodeError>;

	/// Encode the body, returning the message's type.
	fn encode(&self, body: &mut Encoder) -> Result<u64, EncodeError>;

	/// The message as its stream carries it.
	fn to_vec(&self) -> Result<Vec<u8>, EncodeError> {
		let mut body = Encoder::default();
		let typ = self.encode(&mut body)?;
		let mut out = Encoder::default();
		if Self::TYPED {
			out.varint(typ);
		}
		out.message(body)?;
		Ok(out.into_inner())
	}
}

/// The type and body length of the message at the front of `buf`, and the bytes they take.
pub(crate) fn frame<M: Message>(buf: &mut Decoder<'_>) -> Result<(u64, usize), DecodeError> {
	let typ = match M::TYPED {
		true => buf.varint()?,
		false => 0,
	};
	let len = buf.varint()?;
	match len <= MAX_MESSAGE as u64 {
		true => Ok((typ, len as usize)),
		false => Err(DecodeError::Invalid("a message is longer than 65535 bytes")),
	}
}

#[cfg(test)]
mod tests;
