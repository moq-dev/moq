use crate::quic::web::{
	ConnectRequest, ConnectResponse, Connecting, Error, HandshakeError, Session, Settings, session::Sorter,
};

/// How long [`Request::reject`] waits for the peer to acknowledge its response.
const CLOSE_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// `H3_NO_ERROR`, for closing a connection that did what it came to do.
const H3_NO_ERROR: u32 = 0x0100;

/// `H3_GENERAL_PROTOCOL_ERROR`, for closing a connection whose rejection never went out.
const H3_GENERAL_PROTOCOL_ERROR: u32 = 0x0101;

/// A mostly complete WebTransport handshake, just awaiting the server's decision on whether to
/// accept or reject the session based on the URL.
pub struct Request {
	conn: crate::quic::driver::connection::Connection,
	settings: Settings,
	/// Holds the peer's streams open, for the session to take over.
	///
	/// Only moved out whole, so an unwind never exposes it half updated.
	sorter: std::panic::AssertUnwindSafe<Sorter>,
	connect: Connecting,
}

impl Request {
	/// Accept a new WebTransport session from a client, on a connection whose handshake may
	/// still be underway (see [`Connecting::into_half_rtt`](crate::quic::driver::connection::Connecting::into_half_rtt)).
	pub async fn accept(conn: crate::quic::driver::connection::Connection) -> Result<Self, Error> {
		// Our SETTINGS go out as 0.5-RTT data, so the client holds them when its handshake
		// completes and sends its CONNECT at once rather than a round trip later.
		let established = async { conn.established().await.map_err(Error::from) };
		let ((settings, sorter), ()) = tokio::try_join!(biased; Settings::connect(&conn), established)?;

		// Accept the CONNECT request but don't send a response yet. It is read only once the
		// handshake completes, so whoever admits it sees the client's certificates.
		let connect = Connecting::accept(&conn).await?;

		// Return the resulting request with a reference to the settings/connect streams.
		Ok(Self {
			conn,
			settings,
			sorter: std::panic::AssertUnwindSafe(sorter),
			connect,
		})
	}

	/// Accept the request without selecting a subprotocol.
	pub async fn ok(self) -> Result<Session, Error> {
		self.respond(ConnectResponse::new(http::StatusCode::OK)).await
	}

	/// Reply to the session with the given response, usually 200 OK.
	///
	/// [ConnectResponse::with_protocol] can be used to select a subprotocol.
	pub async fn respond(self, response: impl Into<ConnectResponse>) -> Result<Session, Error> {
		let response = response.into();
		if response.status != http::StatusCode::OK {
			return Err(HandshakeError::Status(response.status.as_u16()).into());
		}
		let connect = self.connect.respond(response).await?;
		Ok(Session::new(self.conn, self.settings, self.sorter.0, connect))
	}

	/// Reject the session with a 4xx or 5xx response, which may carry headers such as
	/// `Retry-After`.
	///
	/// Returns once the peer has the response, or after a grace period if it never
	/// acknowledges it, and closes the connection. The HTTP/3 control streams stay open until
	/// then: RFC 9114 makes closing one a connection error, which would hide the status.
	pub async fn reject(self, response: impl Into<ConnectResponse>) -> Result<(), Error> {
		let response = response.into();
		if !response.status.is_client_error() && !response.status.is_server_error() {
			return Err(HandshakeError::Status(response.status.as_u16()).into());
		}
		// The HTTP/3 streams outlive the close, so they drop after the guard.
		let Self {
			conn,
			settings: _settings,
			sorter: _sorter,
			connect,
		} = self;
		// Closes however this returns, including a caller cancelling it mid-grace.
		let mut close = Close {
			conn,
			code: H3_GENERAL_PROTOCOL_ERROR,
			_recv: None,
		};
		let (finished, recv) = connect.reject(response).await?;
		close.code = H3_NO_ERROR;
		close._recv = Some(recv);
		// Either way the connection closes next; a peer that never acknowledges idles out.
		let _ = kio::clock::timeout(CLOSE_GRACE, finished).await;
		Ok(())
	}

	/// The client's CONNECT request.
	pub fn request(&self) -> &ConnectRequest {
		&self.connect.request
	}

	/// Returns the underlying QUIC connection.
	pub fn connection(&self) -> &crate::quic::driver::connection::Connection {
		&self.conn
	}
}

/// Closes a rejected connection with `code` when dropped.
struct Close {
	conn: crate::quic::driver::connection::Connection,
	code: u32,
	/// The request stream, which drops only after the close so the peer sees no STOP_SENDING
	/// ahead of it.
	_recv: Option<crate::quic::driver::recv::Stream>,
}

impl Drop for Close {
	fn drop(&mut self) {
		self.conn.close(self.code.into(), "");
	}
}
