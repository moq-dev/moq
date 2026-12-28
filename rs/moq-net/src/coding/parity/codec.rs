//! What the script calls, by the names that `rattle/parity/src/codec.rt` has for the port.

use std::cmp::Ordering;
use std::fmt::{Debug, Display};
use std::time::Duration;

use crate::coding::{Encoder, varint};
use crate::{SessionError, StreamError};

pub(super) use crate::coding::{DecodeError, Decoder, EncodeError, Form};
pub(super) use crate::{Timescale, Timestamp};

pub fn size(value: u64, form: Form) -> Option<usize> {
	varint::size(value, form).ok()
}

pub fn decode_error(error: DecodeError) -> u8 {
	match error {
		DecodeError::Short => 1,
		DecodeError::Long => 2,
		DecodeError::InvalidString(_) => 3,
		DecodeError::InvalidMessage(_) => 4,
		DecodeError::InvalidSubscribeLocation => 5,
		DecodeError::InvalidValue => 6,
		DecodeError::TooMany => 7,
		DecodeError::BoundsExceeded => 8,
		DecodeError::ExpectedEnd => 9,
		DecodeError::MessageTooLarge { .. } => 10,
		DecodeError::Duplicate => 11,
		DecodeError::TrailingBytes => 12,
		DecodeError::Version => 13,
		// The port leaves these to a crate for the IETF drafts.
		DecodeError::Session(_) | DecodeError::MalformedAuthToken | DecodeError::MultipleAuthTokens => 0,
	}
}

pub fn encode_error(error: EncodeError) -> u8 {
	match error {
		EncodeError::BoundsExceeded => 1,
		EncodeError::TooLarge => 2,
		EncodeError::Short => 3,
		EncodeError::InvalidState => 4,
		EncodeError::TooMany => 5,
		EncodeError::Version => 6,
		EncodeError::Unsupported => 7,
	}
}

/// The buffer that an encoder writes to. The port's owns its own.
pub struct Writer {
	buf: Vec<u8>,
	form: Form,
}

impl Writer {
	pub fn new(form: Form) -> Writer {
		Writer { buf: Vec::new(), form }
	}

	fn encoder(&mut self) -> Encoder<'_> {
		Encoder::new(&mut self.buf, self.form)
	}

	pub fn slice(&mut self, bytes: &[u8]) {
		self.encoder().slice(bytes);
	}

	pub fn u8(&mut self, value: u8) {
		self.encoder().u8(value);
	}

	pub fn bool(&mut self, value: bool) {
		self.encoder().bool(value);
	}

	pub fn varint(&mut self, value: u64) -> Result<(), EncodeError> {
		self.encoder().varint(value)
	}

	pub fn varint_opt(&mut self, value: Option<u64>) -> Result<(), EncodeError> {
		self.encoder().varint_opt(value)
	}

	pub fn bytes(&mut self, bytes: &[u8]) -> Result<(), EncodeError> {
		self.encoder().bytes(bytes)
	}

	pub fn string(&mut self, text: &str) -> Result<(), EncodeError> {
		self.encoder().string(text)
	}

	pub fn body(&mut self, bytes: &[u8], is_wide: bool, is_kept: bool) -> Result<usize, EncodeError> {
		let mut encoder = self.encoder();
		let prefix = match is_wide {
			true => encoder.prefix_u16(),
			false => encoder.prefix_varint(),
		};
		encoder.slice(bytes);
		let len = encoder.since(&prefix);
		match is_kept {
			true => encoder.fill(prefix)?,
			false => encoder.discard(prefix),
		}
		Ok(len)
	}

	pub fn finish(self) -> Vec<u8> {
		self.buf
	}
}

pub fn session(code: u32) -> (u32, String) {
	let error = SessionError::from_code(code);
	(error.to_code(), shown(&error))
}

pub fn stream(code: u32) -> (u32, String) {
	let error = StreamError::from_code(code);
	(error.to_code(), shown(&error))
}

fn shown<T: Debug + Display>(it: &T) -> String {
	format!("{it:?} {it}")
}

pub fn time_shown(it: Timestamp) -> String {
	format!("{it:?}")
}

pub fn scale_shown(it: Timescale) -> String {
	shown(&it)
}

pub fn compare(one: Timestamp, other: Timestamp) -> Option<Ordering> {
	one.partial_cmp(&other)
}

pub fn from_duration(it: Duration) -> Option<Timestamp> {
	it.try_into().ok()
}

pub fn to_duration(it: Timestamp) -> Option<Duration> {
	it.try_into().ok()
}
