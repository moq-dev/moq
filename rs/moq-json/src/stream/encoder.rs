//! The track-free half of stream publishing: records in, frame payloads out.

use std::marker::PhantomData;

use bytes::Bytes;
use serde::Serialize;

use crate::Result;

/// Codec options for an [`Encoder`], and so for the [`Producer`](super::Producer) wrapping one.
///
/// Empty for now. Build from [`Default`]; the struct is `#[non_exhaustive]`, so new options stay
/// additive.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Config {}

/// Encodes JSON records into frame payloads.
///
/// The track-free core of [`Producer`](super::Producer). Unlike
/// [`snapshot::Encoder`](crate::snapshot::Encoder) there are no group boundaries to report: a log is
/// an unbroken sequence of self-contained records, so every payload is simply the next frame.
///
/// Payloads must reach the wire in order. A group has no size cap, so the encoder keeps no budget.
pub struct Encoder<T> {
	/// The most bytes one record may hold. A field rather than the constant so a test can shrink it
	/// to a size it can reach.
	pub(super) max_frame_bytes: u64,

	/// Reused key buffers for refusing a repeated key.
	check: crate::strict::Scratch,

	_marker: PhantomData<fn(T)>,
}

impl<T> Encoder<T> {
	/// Create an encoder.
	pub fn new(_config: Config) -> Self {
		Self {
			max_frame_bytes: crate::MAX_GROUP_BYTES,
			check: Default::default(),
			_marker: PhantomData,
		}
	}
}

impl<T: Serialize> Encoder<T> {
	/// Encode one record into the next frame payload.
	///
	/// Each record stands alone, so one that never reaches the wire leaves a gap in the log but
	/// nothing undecodable.
	///
	/// Errors with [`moq_net::StreamError::FrameTooLarge`] if the record is larger than one frame may be
	/// (32 MiB, what moq-net's group cache holds), with [`crate::Error::Json`] if it nests too
	/// deeply for a decoder to read, and with [`crate::Error::DuplicateKey`] if it repeats a key
	/// within one object. The refused record leaves the encoder untouched.
	pub fn encode(&mut self, value: &T) -> Result<Bytes> {
		let payload = Bytes::from(crate::strict::to_vec(value, 0)?);
		if payload.len() as u64 > self.max_frame_bytes {
			return Err(moq_net::Error::Stream(moq_net::StreamError::FrameTooLarge).into());
		}
		crate::strict::check(&payload, &mut self.check)?;

		Ok(payload)
	}
}
