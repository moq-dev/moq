use std::{sync::Mutex, task::Poll};

/// Why a WebTransport (or raw QUIC) session failed: its handshake, its connection, or a close.
#[derive(thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum Error {
	/// The QUIC connection failed underneath the session.
	#[error("connection error: {0}")]
	Connection(#[from] crate::quic::driver::connection::Error),

	/// The session closed with this application code and reason.
	#[error("closed: code={0} reason={1}")]
	Closed(u32, String),

	/// A stream named a different session.
	#[error("unknown session")]
	UnknownSession,

	/// The session ended with an HTTP/3 code that names no WebTransport code: the peer's
	/// connection close (`H3_NO_ERROR`, say) or CONNECT stream reset, or a malformed capsule
	/// (`H3_MESSAGE_ERROR`).
	#[error("http/3 closed: code={code} reason={reason:?}")]
	Http3 {
		/// The HTTP/3 error code.
		code: u64,
		/// The close reason.
		reason: String,
	},

	/// The HTTP/3 SETTINGS or CONNECT exchange failed.
	#[error("handshake failed: {0}")]
	Handshake(#[from] HandshakeError),

	/// A QUIC stream the session reads, such as a stream header, failed.
	#[error("read error: {0}")]
	Read(#[from] crate::quic::driver::recv::Error),

	/// A QUIC stream the session writes failed.
	#[error("write error: {0}")]
	Write(#[from] crate::quic::driver::send::Error),

	/// A datagram the session sends failed.
	#[error("datagram error: {0}")]
	Datagram(#[from] crate::quic::driver::datagram::Error),
}

/// Why the HTTP/3 SETTINGS or CONNECT exchange failed.
#[derive(thiserror::Error, Debug, Clone)]
#[non_exhaustive]
pub enum HandshakeError {
	/// A handshake stream ended before its message did.
	#[error("stream ended early")]
	UnexpectedEnd,

	/// The peer's SETTINGS do not enable WebTransport.
	#[error("WebTransport is not supported")]
	Unsupported,

	/// The SETTINGS were malformed.
	#[error("settings: {0}")]
	Settings(#[source] SettingsError),

	/// The CONNECT request or response was malformed.
	#[error("connect: {0}")]
	Connect(#[source] ConnectError),

	/// An HTTP status that does not fit the exchange: a client answered with anything but 200,
	/// or a server asked to accept with a status other than 200, or to reject with one outside
	/// 400 to 599.
	#[error("http status: {0}")]
	Status(u16),

	/// The CONNECT response selected a subprotocol the request did not offer.
	#[error("subprotocol not offered: {0}")]
	Protocol(String),
}

/// Malformed or unencodable HTTP/3 SETTINGS.
#[derive(thiserror::Error, Debug, Clone)]
#[error(transparent)]
pub struct SettingsError(web_transport_proto::SettingsError);

/// A malformed CONNECT request or response, or one that could not be encoded.
#[derive(thiserror::Error, Debug, Clone)]
#[error(transparent)]
pub struct ConnectError(web_transport_proto::ConnectError);

impl Error {
	/// Wrap the SETTINGS codec's error without exposing its type.
	pub(crate) fn settings(err: web_transport_proto::SettingsError) -> Self {
		HandshakeError::Settings(SettingsError(err)).into()
	}

	/// Wrap the CONNECT codec's error without exposing its type.
	pub(crate) fn connect(err: web_transport_proto::ConnectError) -> Self {
		HandshakeError::Connect(ConnectError(err)).into()
	}
}

/// The HTTP/3 code a closed session's streams are reset and stopped with.
pub(crate) const WT_SESSION_GONE: u64 = 0x170d7b68;

/// Why a session closed, shared by the session and its streams. The first close wins.
///
/// It also knows whether the session is raw QUIC, which decides how its close and stream
/// codes are encoded.
#[derive(Debug)]
pub(crate) struct CloseReason {
	// Raw QUIC carries the application code as is; HTTP/3 maps it into its own code space.
	raw: bool,
	reason: Mutex<Reason>,
}

#[derive(Debug, Default)]
struct Reason {
	state: State,
	/// Whoever waits for the next state: the CONNECT reader for WT_SESSION_GONE, and everyone
	/// who saw it for the reason.
	waiters: kio::WaiterList,
}

/// Where the session's close stands, each state following the last.
#[derive(Debug, Default)]
enum State {
	#[default]
	Open,
	/// The peer ended a stream with WT_SESSION_GONE, so it closed the session, for a reason that
	/// has yet to arrive.
	Gone,
	Closed(Recorded),
}

#[derive(Debug)]
pub(super) enum Recorded {
	/// The CONNECT reader has ended the session, even if QUIC is still open.
	Peer(Error),
	/// QUIC determines completion, including after a local capsule write.
	Connection(Error),
}

impl Recorded {
	fn error(&self) -> &Error {
		match self {
			Self::Peer(err) | Self::Connection(err) => err,
		}
	}
}

impl State {
	fn closed(&self) -> Option<&Recorded> {
		match self {
			Self::Closed(reason) => Some(reason),
			Self::Open | Self::Gone => None,
		}
	}
}

impl CloseReason {
	pub(crate) fn new(raw: bool) -> Self {
		Self {
			raw,
			reason: Mutex::default(),
		}
	}

	pub(crate) fn get(&self) -> Option<Error> {
		self.reason
			.lock()
			.unwrap()
			.state
			.closed()
			.map(|reason| reason.error().clone())
	}

	pub(super) fn peer(&self) -> Option<Error> {
		match self.reason.lock().unwrap().state.closed() {
			Some(Recorded::Peer(err)) => Some(err.clone()),
			_ => None,
		}
	}

	/// The QUIC code to reset or stop a stream with: WT_SESSION_GONE once the session closed,
	/// which tells the peer to read the session's close reason instead (draft-ietf-webtrans-http3 §4.4).
	pub(crate) fn encode_stream_code(&self, code: u32) -> crate::quic::driver::VarInt {
		if self.raw {
			return code.into();
		}
		if self.reason.lock().unwrap().state.closed().is_some() {
			return crate::quic::driver::VarInt::from_u64(WT_SESSION_GONE).unwrap();
		}
		crate::quic::driver::VarInt::try_from(web_transport_proto::error_to_http3(code)).unwrap()
	}

	/// Decode the peer's QUIC code for a stream reset or stop, or None if it is not one.
	pub(crate) fn decode_stream_code(&self, code: crate::quic::driver::VarInt) -> Option<u32> {
		let code = code.into_inner();
		// An older raw peer maps its codes into the HTTP/3 range too. No u32 reaches that
		// range, so the mapped form cannot be mistaken for a raw code.
		match web_transport_proto::error_from_http3(code) {
			Some(code) => Some(code),
			None if self.raw => u32::try_from(code).ok(),
			None => None,
		}
	}

	/// Poll the session's close reason when the peer reset or stopped a stream with
	/// WT_SESSION_GONE, which tears down the streams of a closed session
	/// (draft-ietf-webtrans-http3 §4.4), or None for any other code.
	///
	/// The reset can beat the close capsule, so this is pending until the reason is recorded,
	/// which the capsule, the connection's close, or the end of the CONNECT reader's grace
	/// always does.
	pub(crate) fn poll_session_gone(
		&self,
		waiter: &kio::Waiter,
		code: crate::quic::driver::VarInt,
	) -> Option<Poll<Error>> {
		if self.raw || code.into_inner() != WT_SESSION_GONE {
			return None;
		}
		let mut reason = self.reason.lock().unwrap();
		if let State::Closed(err) = &reason.state {
			return Some(Poll::Ready(err.error().clone()));
		}
		let mut woken = match std::mem::replace(&mut reason.state, State::Gone) {
			State::Open => reason.waiters.take(),
			State::Gone | State::Closed(_) => Default::default(),
		};
		reason.waiters.register(waiter);
		drop(reason);
		woken.wake();
		Some(Poll::Pending)
	}

	/// Ready once the peer closed the session without having said why. Pending for good once
	/// the reason is recorded.
	pub(super) fn poll_gone(&self, waiter: &kio::Waiter) -> Poll<()> {
		let mut reason = self.reason.lock().unwrap();
		match reason.state {
			State::Gone => Poll::Ready(()),
			State::Open => {
				reason.waiters.register(waiter);
				Poll::Pending
			}
			State::Closed(_) => Poll::Pending,
		}
	}

	/// Ready while the session takes new streams: always, except between the peer closing it and
	/// the reason being recorded, after which the accepts drain what arrived and end.
	pub(super) fn poll_accepting(&self, waiter: &kio::Waiter) -> Poll<()> {
		let mut reason = self.reason.lock().unwrap();
		match reason.state {
			State::Gone => {
				reason.waiters.register(waiter);
				Poll::Pending
			}
			State::Open | State::Closed(_) => Poll::Ready(()),
		}
	}

	/// Record the close reason, returning false if one was already recorded.
	pub(super) fn set(&self, err: Recorded) -> bool {
		let mut waiters = {
			let mut reason = self.reason.lock().unwrap();
			if reason.state.closed().is_some() {
				return false;
			}
			reason.state = State::Closed(err);
			reason.waiters.take()
		};
		waiters.wake();
		true
	}

	/// Replace an error caused by the connection closing with the recorded reason, or
	/// decode the peer's close code when none was recorded.
	pub(crate) fn map(&self, err: Error) -> Error {
		use crate::quic::driver::{connection, datagram, recv, send};

		// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
		let conn = match &err {
			Error::Connection(conn)
			| Error::Read(recv::Error::Connection(conn))
			| Error::Write(send::Error::Connection(conn))
			| Error::Datagram(datagram::Error::Connection(conn)) => Some(conn),
			Error::Closed(..) | Error::Http3 { .. } => None,
			_ => return err,
		};

		if let Some(reason) = self.get() {
			return reason;
		}

		// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
		let Some(connection::Error::ApplicationClosed(close)) = conn else {
			return err;
		};
		let code = close.error_code.into_inner();
		let reason = close.reason.clone();
		if self.raw {
			return match u32::try_from(code) {
				Ok(code) => Error::Closed(code, reason),
				Err(_) => err,
			};
		}
		match web_transport_proto::error_from_http3(code) {
			Some(code) => Error::Closed(code, reason),
			None => Error::Http3 { code, reason },
		}
	}
}

impl moq_net::transport::Error for Error {
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn close_kind(&self) -> moq_net::transport::CloseKind {
		use crate::quic::driver::{connection, datagram, recv, send};
		let conn = match self {
			Self::Connection(conn)
			| Self::Read(recv::Error::Connection(conn))
			| Self::Write(send::Error::Connection(conn))
			| Self::Datagram(datagram::Error::Connection(conn)) => conn,
			_ => return moq_net::transport::CloseKind::Transport,
		};
		match conn {
			connection::Error::TimedOut => moq_net::transport::CloseKind::IdleTimeout,
			connection::Error::LocallyClosed { .. } => moq_net::transport::CloseKind::Closed,
			_ => moq_net::transport::CloseKind::Transport,
		}
	}
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn session_error(&self) -> Option<(u32, String)> {
		match self {
			Self::Closed(code, reason) => Some((*code, reason.clone())),
			_ => None,
		}
	}
	// scan:allow(error-branch, wire): maps errors to close codes and transport kinds
	fn stream_error(&self) -> Option<u32> {
		// An open can fail while writing its WebTransport header, before it returns a stream.
		match self {
			Self::Write(crate::quic::driver::send::Error::Stopped(code)) => {
				web_transport_proto::error_from_http3(code.into_inner())
			}
			_ => None,
		}
	}
}

#[cfg(test)]
mod test;
