//! Shared WebTransport stream wrappers for native QUIC runtimes (`moq-tokio` and `moq-uring`).
//!
//! Both runtimes layer WebTransport stream headers, HTTP/3 error-code translation, and
//! `WT_SESSION_GONE` resolution over their own QUIC stream drivers. The stream state machines and
//! `moq-net` poll-trait adapters live here once, parameterized by each runtime's driver and
//! session close handle.

use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::task::Poll;

pub mod recv;
pub mod send;

/// The HTTP/3 error code a closed WebTransport session's streams are reset and stopped with
/// (draft-ietf-webtrans-http3 section 4.4).
pub const WT_SESSION_GONE: u64 = 0x170d7b68;

/// Session close state shared between a WebTransport (or raw QUIC) session and its streams.
pub trait Close: 'static {
	/// The session-level error type reported by streams when the session closes.
	type Error: moq_net::transport::Error + Clone + fmt::Debug;

	/// Encode an application stream code for resetting or stopping a stream, returning
	/// [`WT_SESSION_GONE`] once the session has closed.
	fn encode_stream_code(&self, code: u32) -> kuic::VarInt;

	/// Decode a peer's QUIC stream reset or stop code into a WebTransport application code, or
	/// `None` if it lies outside the session's code space.
	fn decode_stream_code(&self, code: kuic::VarInt) -> Option<u32>;

	/// Poll for the session's close reason when the peer used [`WT_SESSION_GONE`], or `None` for
	/// any other code (or raw QUIC).
	fn poll_session_gone(&self, waiter: &kio::Waiter, code: kuic::VarInt) -> Option<Poll<Self::Error>>;

	/// Replace a connection-level error with the session's recorded close reason or decoded peer
	/// close code.
	fn map_error(&self, err: Self::Error) -> Self::Error;
}

impl<T: Close> Close for Arc<T> {
	type Error = T::Error;

	fn encode_stream_code(&self, code: u32) -> kuic::VarInt {
		T::encode_stream_code(self, code)
	}
	fn decode_stream_code(&self, code: kuic::VarInt) -> Option<u32> {
		T::decode_stream_code(self, code)
	}
	fn poll_session_gone(&self, waiter: &kio::Waiter, code: kuic::VarInt) -> Option<Poll<Self::Error>> {
		T::poll_session_gone(self, waiter, code)
	}
	fn map_error(&self, err: Self::Error) -> Self::Error {
		T::map_error(self, err)
	}
}

impl<T: Close> Close for Rc<T> {
	type Error = T::Error;

	fn encode_stream_code(&self, code: u32) -> kuic::VarInt {
		T::encode_stream_code(self, code)
	}
	fn decode_stream_code(&self, code: kuic::VarInt) -> Option<u32> {
		T::decode_stream_code(self, code)
	}
	fn poll_session_gone(&self, waiter: &kio::Waiter, code: kuic::VarInt) -> Option<Poll<Self::Error>> {
		T::poll_session_gone(self, waiter, code)
	}
	fn map_error(&self, err: Self::Error) -> Self::Error {
		T::map_error(self, err)
	}
}
