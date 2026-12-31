use std::sync::Arc;

/// Keep the I/O kind and OS error, identifying the socket that actually failed to bind.
pub(crate) fn bind(addr: impl std::fmt::Display, source: std::io::Error) -> std::io::Error {
	#[derive(Debug, thiserror::Error)]
	#[error("at {addr}")]
	struct Bind {
		addr: String,
		source: std::io::Error,
	}
	std::io::Error::new(
		source.kind(),
		Bind {
			addr: addr.to_string(),
			source,
		},
	)
}

/// Renders an error and its `source()` chain into a single message.
///
/// Dependency errors are stored as messages so their crates stay out of this crate's public
/// API. Several of them (reqwest above all) keep the useful detail in `source()`, which a
/// plain `to_string()` would drop.
pub(crate) fn message(err: impl std::error::Error) -> String {
	use std::fmt::Write;

	let mut out = err.to_string();
	let mut source = err.source();
	while let Some(err) = source {
		let _ = write!(out, ": {err}");
		source = err.source();
	}
	out
}

/// Generates `From` conversions into message-carrying variants of the enclosing module's `Error`,
/// so `?` still works on a dependency's error without that dependency reaching our public API.
macro_rules! from_message {
	($($ty:ty => $variant:ident),* $(,)?) => {
		$(
			impl From<$ty> for Error {
				fn from(err: $ty) -> Self {
					Self::$variant($crate::error::message(err))
				}
			}
		)*
	};
}

pub(crate) use from_message;

/// Whether an HTTP response status means "ask again later".
///
/// A response that arrived is the server's answer, and only this narrow set invites another
/// attempt: request timeout, rate limit, and the gateway/overload statuses. Every other status,
/// `404` and `403` included, is settled.
pub(crate) fn status_retryable(status: u16) -> bool {
	matches!(status, 408 | 429 | 502 | 503 | 504)
}

/// Errors produced while configuring or establishing native MoQ connections.
///
/// Backend-specific failures live in per-backend error types ([`crate::tls::Error`],
/// the per-backend `Error` types, etc.). They're wrapped in `Arc` here so the aggregate
/// stays `Clone` even though the underlying transport/IO errors are not.
#[derive(Debug, Clone, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// A caller-configured URL carries `?jwt=` beside configured tokens or a dial signer.
	#[error("a caller-configured URL carrying ?jwt= cannot be combined with tokens or dials")]
	UrlJwtWithTokens,

	/// A peer redirected a connection whose addresses were fixed by the caller.
	#[error("peer redirect refused for a connection with fixed addresses")]
	PinnedRedirect,

	/// A peer's GOAWAY named a redirect the connection's policy refuses, or one it
	/// could not parse. Terminal: the peer is leaving, so redialing is ignoring it.
	#[error("GOAWAY redirect refused: {0}")]
	RefusedRedirect(String),

	/// Reading or writing a socket, certificate, or key file failed.
	#[error(transparent)]
	Io(Arc<std::io::Error>),

	/// The MoQ session itself failed, after the transport was established.
	#[error(transparent)]
	MoqNet(#[from] moq_net::Error),

	/// A [`link`](crate::link) could not start, or its client never asked for one.
	#[cfg(feature = "_kixel")]
	#[error(transparent)]
	Link(#[from] kixel_net::link::Error),

	/// The client's origins cannot be served over a [`link`](crate::link).
	#[cfg(feature = "_kixel")]
	#[error(transparent)]
	Service(moq_net::link::Error),

	/// The tunnels of a [`link`](crate::link) could not start.
	#[cfg(feature = "_kixel")]
	#[error(transparent)]
	Tunnels(#[from] kixel_net::stream::Error),

	/// The pushed tracks of a link could not start.
	#[cfg(feature = "_kixel")]
	#[error("push: {0}")]
	Push(#[from] moq_net::link::push::Error),

	/// The peer connected for a [`link`](crate::link), where only a MoQ session is taken.
	#[cfg(feature = "_kixel")]
	#[error("the peer asked for a link rather than a MoQ session")]
	UnexpectedLink,

	/// The server dialed for a [`link`](crate::link) takes none.
	#[cfg(feature = "_kixel")]
	#[error("the server takes no links")]
	NoLinks,

	/// The log filter string (ex. `RUST_LOG`) isn't a valid tracing directive.
	#[error("invalid log directive: {0}")]
	Directive(String),

	/// Logging was initialized twice, or something else already claimed the global subscriber.
	#[error("failed to set global tracing subscriber: {0}")]
	SetSubscriber(String),

	/// Logging couldn't attach to Android's logcat.
	#[error("failed to initialize Android logcat layer")]
	Logcat(#[source] Arc<std::io::Error>),

	/// The selected log format is unavailable for this build or platform.
	#[error("log format unavailable: {0}")]
	LogFormatUnavailable(&'static str),

	/// No configured backend or listener can serve this. The string names what is missing.
	#[error("{0}")]
	NoBackend(&'static str),

	/// Key logging was enabled without a destination, including a boolean binding's missing env path.
	#[error("quic.keylog needs a nonempty path; boolean keylog settings require SSLKEYLOGFILE")]
	KeylogUnset,

	/// A zero [`client::Config::healthy`](crate::client::Config::healthy), which would count every
	/// session as healthy.
	#[error("the healthy backoff bar must be non-zero")]
	BackoffHealthy,

	/// The idle timeout is zero, or longer than QUIC's millisecond varint can carry.
	#[error("quic.idle_timeout must be from 1ms to under 2^62 milliseconds, or \"none\" for no limit")]
	IdleTimeoutRange,

	/// The PING interval is zero.
	#[error("quic.ping_interval must be non-zero; leave it unset to derive it from the idle timeout")]
	PingIntervalZero,

	/// A timeout that `none` turns off is zero. The payload names the setting.
	#[error("{0} must be non-zero, or \"none\" for no limit")]
	ZeroBound(&'static str),

	/// A client dialing from a server's socket was also given a setting that picks its own.
	/// The payload names the setting.
	#[error("{0} does not apply to a client dialing from a server's listening socket; leave it unset")]
	DialerConflict(&'static str),

	/// A QUIC flow-control window is zero or too large to express. The payload names
	/// which one.
	#[error("quic {0} must be non-zero and fit a QUIC varint")]
	WindowRange(&'static str),

	/// A QUIC stream limit is zero or past the 2^60 a peer accepts.
	#[error("quic max_streams must be between 1 and 2^60")]
	StreamsRange,

	/// The QUIC connection receive window can't fit the largest message a session
	/// assembles. The payload is the minimum, in bytes.
	#[error("quic receive_window must be at least {0} bytes to fit the largest message")]
	ReceiveWindowTooSmall(u64),

	/// Every backend we tried gave up without reporting why.
	#[error("failed to connect to server")]
	ConnectFailed,

	/// The dial and handshake together outlived the connect timeout.
	///
	/// Each transport bounds its own dial, but nothing else bounds the MoQ handshake that
	/// follows it. This deadline turns a peer that never answers into an error the caller can
	/// retry instead of a wait that never ends. A dial that had already lost an address or a
	/// transport reports [`Self::ConnectTimeoutFailures`] instead.
	#[error("connect timed out after {0:?}")]
	ConnectTimeout(std::time::Duration),

	/// The connect timeout passed after part of the dial had already failed, such as an
	/// address with a rejected certificate beside one that never answered.
	///
	/// Always names at least one failure; a dial with none is [`Self::ConnectTimeout`]. Retryable
	/// like it, whatever the failures say, since what never answered could still have worked.
	#[error(
		"connect timed out after {timeout:?}; failed attempts: {}",
		crate::failover::describe(failures)
	)]
	#[non_exhaustive]
	ConnectTimeoutFailures {
		/// The connect timeout.
		timeout: std::time::Duration,
		/// What failed before it, by transport and then in dial order.
		failures: Vec<crate::failover::Failure>,
	},

	/// The client can never dial this URL's scheme; see [`Client::dialable`](crate::Client::dialable).
	#[error("can't dial {scheme}://: {missing}")]
	Undialable {
		/// The URL's scheme.
		scheme: String,
		/// What the client lacks to dial it.
		missing: crate::client::Missing,
	},

	/// A client certificate is configured, but the URL's scheme can't present it to a
	/// server authenticated by a trusted root. The payload is the scheme.
	#[error("{0}:// can't present the client certificate; dial https://, wss://, moqt://, moql://, or tls:// instead")]
	ClientCertScheme(String),

	/// Leaf certificate pins are configured, but the URL's scheme has no TLS certificate to pin.
	#[error("{0}:// can't use leaf certificate pins; dial https://, wss://, moqt://, moql://, or tls:// instead")]
	LeafPinScheme(String),

	/// A client on a simulated host dials only QUIC, since every other transport opens a real
	/// socket. The payload is the scheme.
	#[cfg(feature = "_test")]
	#[error("{0}:// can't be dialed from a simulated host; dial https://, moqt://, or moql:// instead")]
	SimScheme(String),

	/// The server rejected the connection with an auth status. See [`crate::ConnectError`].
	#[error(transparent)]
	Connect(#[from] crate::ConnectError),

	/// Both halves of the QUIC/WebSocket race failed, so neither error alone tells the story.
	#[error("failed to connect to server: QUIC failed: {quic}; WebSocket failed: {websocket}")]
	TransportRace {
		/// Why the QUIC attempt failed.
		quic: Arc<Error>,
		/// Why the WebSocket attempt failed.
		websocket: Arc<Error>,
	},

	/// Client authentication was configured without a QUIC or `tls://` listener.
	#[error(
		"mTLS needs a QUIC listener (listen.bind / --listen) or a TLS TCP listener (listen.tcp.tls / --listen-tcp-tls); the plaintext TCP and Unix listeners never ask for a client certificate"
	)]
	MtlsUnsupported,

	/// A worker group was asked for more members than the connection ID's one-byte
	/// steering prefix can name.
	#[error("QUIC workers cannot exceed {max}; {count} were requested")]
	WorkerCount {
		/// What was asked for.
		count: u16,
		/// The ceiling, set by the byte the steering filter reads.
		max: u16,
	},

	/// Another worker group already holds this listen port.
	///
	/// A second group on an overlapping address would silently join the first's
	/// `SO_REUSEPORT` group and break its steering, so the port is locked while
	/// the first is alive, whatever the address: a group on a different address
	/// sharing the port is refused too.
	#[error("another QUIC worker group already holds port {}", addr.port())]
	WorkerOverlap {
		/// The address this group asked for.
		addr: std::net::SocketAddr,
	},

	/// The sockets a caller bound for a worker group cannot serve one. The string says why.
	#[error("cannot serve QUIC workers on the supplied sockets: {0}")]
	ExternalSockets(String),

	/// The worker group's listen address did not resolve.
	///
	/// Resolved once for the whole group, so a DNS answer that rotates between
	/// queries cannot hand members different addresses.
	#[error("QUIC workers failed to resolve the listen address")]
	WorkerResolve(#[source] Arc<std::io::Error>),

	/// A worker thread could not be spawned, or died before it finished binding.
	#[error("QUIC worker {index} failed to start")]
	WorkerStart {
		/// The member that failed.
		index: u16,
		/// Why, when the thread got far enough to say.
		#[source]
		source: Arc<std::io::Error>,
	},

	/// The server's WebTransport response carried a status outside the valid HTTP range.
	#[error("invalid status code")]
	InvalidStatusCode,

	/// Reconnecting gave up, usually after the backoff timeout expired. The string has the details.
	#[error("{0}")]
	Reconnect(String),

	/// The connection or listener was stopped locally, by closing it or dropping the last handle.
	///
	/// Not a failure: it is what a caller asked for. Distinct from [`Self::Reconnect`]
	/// so a status watcher can tell an expected teardown from a connection that gave up.
	#[error("stopped locally")]
	Stopped,

	/// A task serving this connection panicked. The panic itself is logged.
	#[error("panicked")]
	Panic,

	/// A listener's endpoint stopped, so [`Listener::accept`](crate::Listener::accept) can never
	/// yield another session. The endpoint's own failure is logged where it happened.
	#[error("the {0} listener stopped accepting")]
	Accept(crate::Transport),

	/// Loading certificates or building the TLS config failed.
	#[error(transparent)]
	Tls(Arc<crate::tls::Error>),

	/// The QUIC backend failed.
	#[error(transparent)]
	Quic(Arc<crate::quic::Error>),

	/// The WebSocket fallback transport failed.
	#[error(transparent)]
	WebSocket(Arc<crate::websocket::Error>),

	/// The TCP (qmux) transport failed.
	#[error(transparent)]
	Tcp(Arc<crate::tcp::Error>),

	/// The Unix socket transport failed.
	#[cfg(unix)]
	#[error(transparent)]
	Unix(Arc<crate::unix::Error>),

	/// `watch::Files` could not watch a file's directory. The string has the details.
	#[error("failed to watch files: {0}")]
	Watch(String),

	/// A qmux session refused the limits [`crate::server::Request::with_quic_limits`] set,
	/// such as a rate cap, which qmux cannot pace.
	#[error("qmux refused the session limits: {0}")]
	QmuxLimits(String),
}

#[cfg(feature = "_kixel")]
impl From<moq_net::link::Error> for Error {
	fn from(err: moq_net::link::Error) -> Self {
		match err {
			moq_net::link::Error::Link(err) => Self::Link(err),
			moq_net::link::Error::Session(err) => Self::MoqNet(err),
			err => Self::Service(err),
		}
	}
}

impl Error {
	/// The auth rejection behind this error, digging through backend and race variants.
	pub fn connect_error(&self) -> Option<crate::ConnectError> {
		match self {
			Self::Connect(err) => Some(*err),
			Self::MoqNet(
				moq_net::Error::Stream(moq_net::StreamError::Unauthorized)
				| moq_net::Error::Session(moq_net::SessionError::Unauthorized),
			) => Some(crate::ConnectError::Unauthorized),
			Self::Quic(err) => err.connect_error(),
			Self::TransportRace { quic, websocket } => quic.connect_error().or_else(|| websocket.connect_error()),
			Self::WebSocket(err) => err.connect_error(),
			_ => None,
		}
	}

	/// True if the server rejected us for auth reasons, so retrying won't help without new credentials.
	pub fn is_auth(&self) -> bool {
		// Neither code has an HTTP status, so neither has a `ConnectError` to report.
		matches!(
			self,
			Self::MoqNet(err) if matches!(
				moq_net::SessionError::from(err),
				moq_net::SessionError::Expired | moq_net::SessionError::MalformedAuthToken
			)
		) || self.connect_error().is_some_and(|err| err.is_auth())
	}

	/// Whether the server closed the session only for lack of capacity; see [`moq_net::Error::busy`].
	pub(crate) fn busy(&self) -> bool {
		matches!(self, Self::MoqNet(err) if err.busy())
	}

	/// The HTTP status a server answered a connection attempt with, if it answered with one at all.
	///
	/// `None` covers everything else: a dial that never got a response, a QUIC handshake that
	/// failed, a URL we couldn't parse. Only a status the peer actually sent shows up here, and
	/// whether it invites another attempt is the caller's call (`408`, `429`, `502`, `503`, and
	/// `504` are the ones worth repeating). This reports only HTTP responses; local configuration errors are
	/// classified separately by the reconnect loop.
	pub fn status(&self) -> Option<u16> {
		match self {
			// A race is only settled when both halves were answered, and answered with something not
			// worth repeating: one transport being refused says nothing about the other, so a `404`
			// over QUIC alongside a dead WebSocket is still just a failed dial.
			Self::TransportRace { quic, websocket } => match (quic.status(), websocket.status()) {
				(Some(quic), Some(websocket)) if !status_retryable(quic) && !status_retryable(websocket) => Some(quic),
				_ => None,
			},

			Self::Quic(err) => err.status(),
			Self::WebSocket(err) => err.status(),
			_ => None,
		}
	}

	/// What to do after a connection attempt failed with this error.
	///
	/// A dial that never got an answer, timed out, or ran out of retries asks again
	/// ([`moq_net::Retry::Same`]), as does a local stop. A configuration this client can't use,
	/// a URL none of its transports dials, a refused GOAWAY redirect, an HTTP status the server
	/// settled on (see [`Self::status`]), and an HTTP auth rejection never work. A MoQ session error
	/// keeps moq-net's own verdict, which answers `Same` for any session close whatever its
	/// code, so check [`Self::is_auth`] first before reconnecting.
	pub fn retry(&self) -> moq_net::Retry {
		use moq_net::Retry;
		if let Self::MoqNet(err) = self {
			return err.retry();
		}
		if self.connect_error().is_some() || self.status().is_some_and(|status| !status_retryable(status)) {
			return Retry::Never;
		}
		match self {
			Self::UrlJwtWithTokens => Retry::Never,
			// One transport failing says nothing about the other, so the race asks again
			// unless both halves never work.
			Self::TransportRace { quic, websocket } => match (quic.retry(), websocket.retry()) {
				(Retry::Never, Retry::Never) => Retry::Never,
				_ => Retry::Same,
			},
			Self::Io(_)
			| Self::ConnectFailed
			| Self::ConnectTimeout(_)
			| Self::ConnectTimeoutFailures { .. }
			| Self::InvalidStatusCode
			| Self::Reconnect(_)
			| Self::Stopped => Retry::Same,
			// A URL the backend can never dial is settled; any other backend failure may pass.
			Self::Quic(err) => err.retry(),
			Self::WebSocket(err) => err.retry(),
			Self::Tcp(err) => err.retry(),
			#[cfg(unix)]
			Self::Unix(_) => Retry::Same,
			_ => Retry::Never,
		}
	}
}

impl Error {
	/// What a dial past its deadline reports, given what had `failures` before it.
	pub(crate) fn expired(failure: moq_net::reconnect::Failure, failures: Vec<crate::failover::Failure>) -> Self {
		match failure {
			moq_net::reconnect::Failure::Timeout(timeout) if !failures.is_empty() => {
				Self::ConnectTimeoutFailures { timeout, failures }
			}
			// Cut off early for the next address, which is no connect timeout.
			moq_net::reconnect::Failure::Attempt(_) if !failures.is_empty() => Self::Reconnect(format!(
				"{failure}; failed attempts: {}",
				crate::failover::describe(&failures)
			)),
			failure => failure.into(),
		}
	}
}

/// What a connection reports when moq-net's reconnect policy fails an attempt or gives up.
impl From<moq_net::reconnect::Failure> for Error {
	fn from(failure: moq_net::reconnect::Failure) -> Self {
		use moq_net::reconnect::Failure;
		match failure {
			Failure::UrlJwtWithTokens => Self::UrlJwtWithTokens,
			Failure::Timeout(timeout) => Self::ConnectTimeout(timeout),
			Failure::Refused(reason) => Self::RefusedRedirect(reason.to_string()),
			Failure::Fixed => Self::PinnedRedirect,
			failure => Self::Reconnect(failure.to_string()),
		}
	}
}

// The wrapped sources aren't `Clone`, so `#[from]` can't store them behind `Arc`
// directly. These hand-written conversions keep `?` ergonomic at the call sites.
impl From<std::io::Error> for Error {
	fn from(err: std::io::Error) -> Self {
		Self::Io(Arc::new(err))
	}
}

// Flattened to its message so `tracing-subscriber` stays out of this crate's public API.
impl From<tracing_subscriber::filter::ParseError> for Error {
	fn from(err: tracing_subscriber::filter::ParseError) -> Self {
		Self::Directive(err.to_string())
	}
}

impl From<crate::tls::Error> for Error {
	fn from(err: crate::tls::Error) -> Self {
		Self::Tls(Arc::new(err))
	}
}

impl From<crate::quic::Error> for Error {
	fn from(err: crate::quic::Error) -> Self {
		if let Some(err) = err.connect_error() {
			return Self::Connect(err);
		}

		Self::Quic(Arc::new(err))
	}
}

impl From<crate::websocket::Error> for Error {
	fn from(err: crate::websocket::Error) -> Self {
		if let Some(err) = err.connect_error() {
			return Self::Connect(err);
		}

		Self::WebSocket(Arc::new(err))
	}
}

impl From<crate::tcp::Error> for Error {
	fn from(err: crate::tcp::Error) -> Self {
		Self::Tcp(Arc::new(err))
	}
}

#[cfg(unix)]
impl From<crate::unix::Error> for Error {
	fn from(err: crate::unix::Error) -> Self {
		Self::Unix(Arc::new(err))
	}
}

/// Convenience alias for results produced by this crate.
pub type Result<T> = std::result::Result<T, Error>;

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn expired_and_malformed_credentials_are_auth_rejections() {
		assert!(Error::MoqNet(moq_net::Error::Expired).is_auth());
		assert!(Error::MoqNet(moq_net::SessionError::Expired.into()).is_auth());
		assert!(Error::MoqNet(moq_net::SessionError::MalformedAuthToken.into()).is_auth());
	}

	/// A dial that got no answer asks again; one that never works, or that the peer settled, does not.
	#[test]
	fn retry_separates_failed_dials_from_settled_ones() {
		use moq_net::Retry;
		let websocket = |status| {
			Error::from(crate::websocket::Error::Connect {
				message: "upgrade".into(),
				status,
			})
		};
		let race = |quic: Error, websocket: Error| Error::TransportRace {
			quic: Arc::new(quic),
			websocket: Arc::new(websocket),
		};
		let cases = [
			(Error::UrlJwtWithTokens, Retry::Never),
			(Error::ConnectFailed, Retry::Same),
			(Error::ConnectTimeout(std::time::Duration::from_secs(1)), Retry::Same),
			(
				Error::ConnectTimeoutFailures {
					timeout: std::time::Duration::from_secs(1),
					failures: vec![crate::failover::Failure {
						transport: crate::Transport::WebSocket,
						addr: None,
						error: crate::ConnectError::Unauthorized.into(),
					}],
				},
				Retry::Same,
			),
			(Error::Reconnect("gave up".into()), Retry::Same),
			(Error::Stopped, Retry::Same),
			(websocket(None), Retry::Same),
			(websocket(Some(503)), Retry::Same),
			(websocket(Some(404)), Retry::Never),
			(crate::ConnectError::Unauthorized.into(), Retry::Never),
			(Error::PinnedRedirect, Retry::Never),
			(Error::RefusedRedirect("bad url".into()), Retry::Never),
			(Error::NoBackend("none"), Retry::Never),
			(Error::ClientCertScheme("ws".into()), Retry::Never),
			(Error::LeafPinScheme("ws".into()), Retry::Never),
			(
				Error::Undialable {
					scheme: "ftp".into(),
					missing: crate::client::Missing::Transport,
				},
				Retry::Never,
			),
			(Error::Panic, Retry::Never),
			(Error::MoqNet(moq_net::Error::Closed), Retry::Same),
			(Error::MoqNet(moq_net::SessionError::Unauthorized.into()), Retry::Same),
			(Error::MoqNet(moq_net::Error::ProtocolViolation), Retry::Never),
			(race(Error::ConnectFailed, Error::NoBackend("none")), Retry::Same),
			(race(Error::PinnedRedirect, Error::NoBackend("none")), Retry::Never),
			(crate::tcp::Error::MissingPort.into(), Retry::Never),
			(crate::tcp::Error::MissingHostname.into(), Retry::Never),
			(crate::tcp::Error::NoAddresses.into(), Retry::Same),
			(crate::websocket::Error::MissingHostname.into(), Retry::Never),
			(crate::quic::Error::InvalidDnsName.into(), Retry::Never),
			(crate::quic::Error::NoDnsEntries.into(), Retry::Same),
		];
		for (err, retry) in cases {
			assert_eq!(err.retry(), retry, "{err}");
		}
	}

	#[test]
	fn transport_race_propagates_nested_connect_errors() {
		let quic = Error::TransportRace {
			quic: Arc::new(crate::ConnectError::Unauthorized.into()),
			websocket: Arc::new(crate::ConnectError::Forbidden.into()),
		};
		assert_eq!(quic.connect_error(), Some(crate::ConnectError::Unauthorized));

		let websocket = Error::TransportRace {
			quic: Arc::new(Error::ConnectFailed),
			websocket: Arc::new(crate::ConnectError::Forbidden.into()),
		};
		assert_eq!(websocket.connect_error(), Some(crate::ConnectError::Forbidden));
	}
}
