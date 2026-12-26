use std::ops::Deref;

use super::{ConnectRequest, ConnectResponse};

/// CONNECT headers can carry credentials under any name, so log only routing metadata.
struct Request<'a>(&'a ConnectRequest);

impl std::fmt::Debug for Request<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("ConnectRequest")
			.field("url", &crate::RedactedUrl::new(&self.0.url))
			.field("protocols", &self.0.protocols)
			.finish()
	}
}

/// An HTTP/3 CONNECT request/response for establishing a WebTransport session.
pub struct Connecting {
	// The request that was sent by the client.
	pub request: ConnectRequest,

	// A reference to the send/recv stream, so we don't close it until dropped.
	pub(crate) send: crate::quic::driver::send::Stream,
	pub(crate) recv: crate::quic::driver::recv::Stream,
}

impl Connecting {
	pub async fn accept(conn: &crate::quic::driver::connection::Connection) -> Result<Self, super::Error> {
		// Accept the stream that will be used to send the HTTP CONNECT request.
		// If they try to send any other type of HTTP request, we will error out.
		let (send, mut recv) = conn.accept_bi().await?;

		let request = web_transport_proto::ConnectRequest::read(&mut recv)
			.await
			.map_err(super::Error::connect)?;
		let request = ConnectRequest::from_proto(request).map_err(super::Error::connect)?;
		tracing::debug!(request = ?Request(&request), "received CONNECT request");

		// The request was successfully decoded, so we can send a response.
		Ok(Self { request, send, recv })
	}

	fn validate(&self, response: &ConnectResponse) -> Result<(), super::Error> {
		// Validate that our protocol was in the client's request.
		if let Some(protocol) = &response.protocol
			&& !self.request.protocols.contains(protocol)
		{
			return Err(super::HandshakeError::Protocol(protocol.clone()).into());
		}

		Ok(())
	}

	// Called by the server to send a response to the client and establish the session.
	pub async fn respond(mut self, response: impl Into<ConnectResponse>) -> Result<Connected, super::Error> {
		let response = response.into();

		self.validate(&response)?;
		tracing::debug!(?response, "sending CONNECT response");
		response
			.to_proto()
			.write(&mut self.send)
			.await
			.map_err(super::Error::connect)?;

		Ok(Connected {
			request: self.request,
			response,
			send: self.send,
			recv: self.recv,
		})
	}

	/// Send an error response, returning its finished stream to wait on its delivery and the
	/// request stream, held so the peer sees no STOP_SENDING before the close.
	pub async fn reject(
		self,
		response: ConnectResponse,
	) -> Result<(crate::quic::driver::send::Finished, crate::quic::driver::recv::Stream), super::Error> {
		self.validate(&response)?;
		let mut buf = Vec::new();
		response.to_proto().encode(&mut buf).map_err(super::Error::connect)?;
		Ok((self.send.finish_with(&buf[..]).await?, self.recv))
	}
}

impl Deref for Connecting {
	type Target = ConnectRequest;

	fn deref(&self) -> &Self::Target {
		&self.request
	}
}

pub struct Connected {
	// The request that was sent by the client.
	pub request: ConnectRequest,

	// The response sent by the server.
	pub response: ConnectResponse,

	// A reference to the send/recv stream, so we don't close it until dropped.
	pub(crate) send: crate::quic::driver::send::Stream,
	pub(crate) recv: crate::quic::driver::recv::Stream,
}

impl Connected {
	/// Open a new WebTransport session on the given connection for the given URL.
	///
	/// You may add any number of subprotocols allowing the server to select from.
	/// If the list is empty the field will be omitted in the request header.
	pub async fn open(
		conn: &crate::quic::driver::connection::Connection,
		request: impl Into<ConnectRequest>,
	) -> Result<Self, super::Error> {
		let request = request.into();

		// Create a new stream that will be used to send the CONNECT frame.
		let (mut send, mut recv) = conn.open_bi(Default::default()).await?;

		tracing::debug!(request = ?Request(&request), "sending CONNECT request");
		request
			.to_proto()
			.write(&mut send)
			.await
			.map_err(super::Error::connect)?;

		let response = web_transport_proto::ConnectResponse::read(&mut recv)
			.await
			.map_err(super::Error::connect)?;
		let response = ConnectResponse::from_proto(response);
		tracing::debug!(?response, "received CONNECT response");

		// Throw an error if we didn't get a 200 OK.
		if response.status != http::StatusCode::OK {
			return Err(super::HandshakeError::Status(response.status.as_u16()).into());
		}

		// Validate that the server's protocol was in our request.
		if let Some(protocol) = &response.protocol
			&& !request.protocols.contains(protocol)
		{
			return Err(super::HandshakeError::Protocol(protocol.clone()).into());
		}

		Ok(Self {
			request,
			response,
			send,
			recv,
		})
	}

	// The session ID is the stream ID of the CONNECT request.
	pub fn session_id(&self) -> web_transport_proto::VarInt {
		// Convert from the QUIC VarInt to the WebTransport VarInt, since web-transport-proto
		// doesn't depend on kuic.
		let stream_id = crate::quic::driver::VarInt::from(self.send.id());
		web_transport_proto::VarInt::try_from(stream_id.into_inner()).unwrap()
	}
}
