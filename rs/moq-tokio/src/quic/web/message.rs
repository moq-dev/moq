//! The HTTP/3 CONNECT request and response that open a WebTransport session.

use std::fmt;

use url::Url;

/// A CONNECT request to open a WebTransport session.
///
/// The [`Debug`](fmt::Debug) output is safe to log: it redacts the URL's userinfo, query, and
/// fragment, and every header value but `origin` and `user-agent`.
#[derive(Clone)]
#[non_exhaustive]
pub struct ConnectRequest {
	/// The URL to connect to.
	pub url: Url,

	/// The subprotocols offered, in preference order.
	pub protocols: Vec<String>,

	/// Ordinary HTTP/3 request headers, including repeated values.
	///
	/// Offer subprotocols with `protocols`; a `wt-available-protocols` entry here fails to encode.
	pub headers: http::HeaderMap,
}

impl ConnectRequest {
	/// A request for `url`, offering no subprotocols and carrying no headers.
	pub fn new(url: impl Into<Url>) -> Self {
		Self {
			url: url.into(),
			protocols: Vec::new(),
			headers: http::HeaderMap::new(),
		}
	}

	/// Offer one more subprotocol.
	pub fn with_protocol(mut self, protocol: impl Into<String>) -> Self {
		self.protocols.push(protocol.into());
		self
	}

	/// The request a peer sent, refusing a URL with userinfo or a fragment.
	///
	/// The decoder joins `:authority` and `:path` before parsing, so an `@` or `#` in either can
	/// hide the rest of it. A `?` in `:authority` leaves no trace here.
	pub(crate) fn from_proto(
		request: web_transport_proto::ConnectRequest,
	) -> Result<Self, web_transport_proto::ConnectError> {
		let url = &request.url;
		if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
			return Err(web_transport_proto::ConnectError::WrongAuthority);
		}
		Ok(Self {
			url: request.url,
			protocols: request.protocols,
			headers: request.headers,
		})
	}

	/// The request to send, without the URL's userinfo: RFC 9114 section 4.3.1 bars it from
	/// `:authority`, and [`Self::from_proto`] refuses it.
	pub(crate) fn to_proto(&self) -> web_transport_proto::ConnectRequest {
		let mut url = self.url.clone();
		// These fail only for a URL without a host, which has no userinfo.
		let _ = url.set_username("");
		let _ = url.set_password(None);
		let mut request = web_transport_proto::ConnectRequest::new(url);
		request.protocols = self.protocols.clone();
		request.headers = self.headers.clone();
		request
	}
}

impl From<Url> for ConnectRequest {
	fn from(url: Url) -> Self {
		Self::new(url)
	}
}

// Reuse the encoder's redaction rather than keeping a second copy in sync.
impl fmt::Debug for ConnectRequest {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt::Debug::fmt(&self.to_proto(), f)
	}
}

/// A CONNECT response accepting or rejecting a WebTransport session.
///
/// Header values are redacted in [`Debug`](fmt::Debug), as for [`ConnectRequest`].
#[derive(Clone)]
#[non_exhaustive]
pub struct ConnectResponse {
	/// The HTTP status.
	pub status: http::StatusCode,

	/// The subprotocol the server selected, if any.
	pub protocol: Option<String>,

	/// Ordinary HTTP/3 response headers, including repeated values.
	///
	/// Select a subprotocol with `protocol`; a `wt-protocol` entry here fails to encode.
	pub headers: http::HeaderMap,
}

impl ConnectResponse {
	/// A response with `status`, selecting no subprotocol and carrying no headers.
	pub fn new(status: http::StatusCode) -> Self {
		Self {
			status,
			protocol: None,
			headers: http::HeaderMap::new(),
		}
	}

	/// Select the subprotocol negotiated with the client.
	pub fn with_protocol(mut self, protocol: impl Into<String>) -> Self {
		self.protocol = Some(protocol.into());
		self
	}

	/// Append a header without replacing earlier values.
	pub fn with_header(mut self, name: http::HeaderName, value: http::HeaderValue) -> Self {
		self.headers.append(name, value);
		self
	}

	/// Extend the headers, replacing values for names present in `headers`.
	pub fn with_headers(mut self, headers: http::HeaderMap) -> Self {
		self.headers.extend(headers);
		self
	}

	pub(crate) fn from_proto(response: web_transport_proto::ConnectResponse) -> Self {
		Self {
			status: response.status,
			protocol: response.protocol,
			headers: response.headers,
		}
	}

	pub(crate) fn to_proto(&self) -> web_transport_proto::ConnectResponse {
		let mut response = web_transport_proto::ConnectResponse::new(self.status);
		response.protocol = self.protocol.clone();
		response.headers = self.headers.clone();
		response
	}
}

impl From<http::StatusCode> for ConnectResponse {
	fn from(status: http::StatusCode) -> Self {
		Self::new(status)
	}
}

impl fmt::Debug for ConnectResponse {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		fmt::Debug::fmt(&self.to_proto(), f)
	}
}
