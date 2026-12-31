use crate::coding::{Decode, DecodeError, Decoder, Encode, EncodeError, Encoder};

use super::Version;

// Lite control messages are buffered whole before decoding, so the limit is checked as
// soon as the length prefix arrives. The same ceiling as SETUP: paths, track names, and
// hop chains fit with room to spare, and the JavaScript reader matches it.
pub(super) const MAX_MESSAGE_SIZE: usize = u16::MAX as usize;

/// Read a lite message's varint size prefix, refusing one past `max`.
pub(super) fn decode_size(r: &mut Decoder<'_>, max: usize) -> Result<usize, DecodeError> {
	let size = r.varint()?;
	match usize::try_from(size) {
		Ok(size) if size <= max => Ok(size),
		_ => Err(DecodeError::MessageTooLarge {
			size: usize::try_from(size).unwrap_or(usize::MAX),
			max,
		}),
	}
}

/// A trait for lite messages that are automatically size-prefixed during encoding/decoding.
///
/// Lite messages use a varint size prefix.
pub trait Message<'a>: Sized + std::fmt::Debug {
	/// The control metric class, or none for media headers.
	const CONTROL: Option<crate::stats::Message> = None;
	/// The largest body this receiver accepts for this message.
	const MAX_SIZE: usize = MAX_MESSAGE_SIZE;

	/// Encode this message body (without size prefix).
	fn encode_msg(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError>;

	/// Decode a message body (without size prefix).
	fn decode_msg(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError>;
}

impl<'a, T: Message<'a>> Encode<Version> for T {
	fn encode(&self, w: &mut Encoder<'_>, version: Version) -> Result<(), EncodeError> {
		tracing::trace!(?self, "encoding");
		let prefix = w.prefix_varint();
		self.encode_msg(w, version)?;
		// Never emit a body our own receiver would refuse.
		if w.since(&prefix) > Self::MAX_SIZE {
			w.discard(prefix);
			return Err(EncodeError::TooLarge);
		}
		w.fill(prefix)?;
		w.control = T::CONTROL;
		Ok(())
	}
}

impl<'a, T: Message<'a>> Decode<'a, Version> for T {
	fn decode(r: &mut Decoder<'a>, version: Version) -> Result<Self, DecodeError> {
		decode_with(r, |body| T::decode_msg(body, version))
	}
}

/// Decode a size-prefixed `T`, reading its body with `decode` in place of
/// [`Message::decode_msg`], for a body whose bounds come from the session.
pub(super) fn decode_with<'a, T: Message<'a>>(
	r: &mut Decoder<'a>,
	decode: impl FnOnce(&mut Decoder<'a>) -> Result<T, DecodeError>,
) -> Result<T, DecodeError> {
	let size = decode_size(r, T::MAX_SIZE)?;
	let mut body = r.sub(size)?;

	// The body is complete, so running short inside it is malformed, not a wait for more.
	let result = decode(&mut body)
		.map_err(DecodeError::complete)
		.and_then(|msg| match body.is_empty() {
			true => Ok(msg),
			false => Err(DecodeError::Long),
		});

	match &result {
		Ok(msg) => tracing::trace!(?msg, "decoded"),
		Err(err) => tracing::warn!(%err, "decode failed"),
	}
	if result.is_ok() {
		r.control = T::CONTROL;
	}
	result
}

/// Kani proofs over every input (`just rs kani`): each harness states its unwind bound.
#[cfg(kani)]
mod proofs {
	use super::*;
	use crate::coding::{Form, varint};

	/// The size prefix never admits a body past `max`, whatever the prefix says, and reads
	/// nothing past the varint.
	#[kani::proof]
	#[kani::unwind(11)]
	fn size_never_exceeds_the_cap() {
		let bytes: [u8; varint::MAX_LEN] = kani::any();
		let len: usize = kani::any_where(|&len| len <= varint::MAX_LEN);
		let form = if kani::any() { Form::Quic } else { Form::LeadingOnes };
		let max: usize = kani::any();
		let mut r = Decoder::new(&bytes[..len], form);
		// scan:allow(error-branch, test): Kani proof
		match decode_size(&mut r, max) {
			Ok(size) => {
				assert!(size <= max);
				let mut prefix = Decoder::new(&bytes[..len], form);
				assert_eq!(prefix.varint().unwrap(), size as u64);
				assert_eq!(prefix.remaining(), r.remaining());
			}
			Err(DecodeError::MessageTooLarge { size, max: refused }) => {
				assert_eq!(refused, max);
				assert!(size > max);
			}
			Err(DecodeError::Short) => assert_eq!(r.remaining(), len),
			Err(_) => panic!("a size prefix fails only short or too large"),
		}
	}
}

#[cfg(test)]
mod tests;
