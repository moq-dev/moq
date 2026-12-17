//! The negotiated registries for errors reported by a stream.

use crate::{Error, StreamError, ietf, lite};

/// The stream reset registry of the protocol a stream belongs to.
///
/// Every [`Reader`](super::Reader) and [`Writer`](super::Writer) carries the negotiated
/// version, which is what picks the registry here. The two wires draw on the same names,
/// but they do not agree on every value: moq-lite's are fixed by
/// [`StreamError::to_code`] (a later version adds codes but never moves one), while
/// moq-transport's moved across the drafts we negotiate (see the `ietf::error` module). Sending a code from the wrong table is silent, because the
/// number is valid in both.
///
/// Encoding and decoding live on one trait so a peer cannot be told a code from one table
/// and read against another: implement both halves or neither.
pub trait StreamCodes {
	/// The code to reset a stream, or send STOP_SENDING, with.
	fn encode_stream_code(&self, err: &StreamError) -> u32;

	/// Read a code the peer reset a stream (or sent STOP_SENDING) with.
	fn decode_stream_code(&self, code: u32) -> StreamError;

	/// Read the session close reported while using this stream's protocol.
	fn decode_session_code(&self, code: u32) -> crate::SessionError {
		crate::SessionError::from_code(code)
	}

	/// Turn a transport failure into an [`Error`], reading a stream reset with this
	/// registry.
	///
	/// Session closes use the same negotiated protocol as stream resets.
	fn transport_error<E: crate::transport::Error>(&self, err: E) -> Error {
		self.transport_error_with(err, |_| {})
	}

	/// Classify before conversion, while the transport still distinguishes codes from faults.
	fn transport_error_with<E: crate::transport::Error>(&self, err: E, fault: impl FnOnce(&E)) -> Error {
		if let Some((code, _reason)) = err.session_error() {
			return self.decode_session_code(code).into();
		}

		if let Some(code) = err.stream_error() {
			return self.decode_stream_code(code).into();
		}

		if err.close_kind() == crate::transport::CloseKind::Transport {
			fault(&err);
		}
		Error::from_transport(err)
	}
}

/// moq-lite's registry, specified by draft-lcurley-moq-lite (Error Codes). A code a version
/// lacks is sent there as the closest one it has, and not read back there.
impl StreamCodes for lite::Version {
	fn encode_stream_code(&self, err: &StreamError) -> u32 {
		err.to_code()
	}

	fn decode_stream_code(&self, code: u32) -> StreamError {
		StreamError::from_code(code)
	}
}

/// moq-transport's registry.
impl StreamCodes for ietf::Version {
	fn decode_session_code(&self, code: u32) -> crate::SessionError {
		ietf::error::from_session_code(code)
	}

	fn encode_stream_code(&self, err: &StreamError) -> u32 {
		ietf::error::to_stream_code(err)
	}

	fn decode_stream_code(&self, code: u32) -> StreamError {
		ietf::error::from_stream_code(code)
	}
}

/// The negotiated version before it is narrowed to one protocol, e.g. the SETUP stream a
/// pre-lite-05 session opens.
impl StreamCodes for crate::Version {
	fn decode_session_code(&self, code: u32) -> crate::SessionError {
		match self.0 {
			crate::Draft::Lite(version) => version.decode_session_code(code),
			crate::Draft::Ietf(version) => version.decode_session_code(code),
		}
	}

	fn encode_stream_code(&self, err: &StreamError) -> u32 {
		match self.0 {
			crate::Draft::Lite(version) => version.encode_stream_code(err),
			crate::Draft::Ietf(version) => version.encode_stream_code(err),
		}
	}

	fn decode_stream_code(&self, code: u32) -> StreamError {
		match self.0 {
			crate::Draft::Lite(version) => version.decode_stream_code(code),
			crate::Draft::Ietf(version) => version.decode_stream_code(code),
		}
	}
}

#[cfg(test)]
mod tests;
