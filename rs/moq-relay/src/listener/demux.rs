//! Splits a public web connection into HTTP, RTMP, and `tls://` qmux by its first bytes.
//!
//! `axum_server` runs the acceptor on each connection's own task, so a peer that
//! connects and sends nothing stalls only itself, under the same idle deadline
//! that bounds its TLS handshake and first request.

use std::{
	io,
	pin::Pin,
	sync::Arc,
	task::{Context, Poll},
	time::Duration,
};

use axum_server::tls_rustls::RustlsConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::{LazyConfigAcceptor, server::TlsStream};

use super::Accepted;

/// The RTMP version byte (C0) an RTMP handshake opens with.
const RTMP_VERSION: u8 = 0x03;

/// The bound on a TLS handshake, as `axum_server`'s own rustls acceptor sets.
const TLS_HANDSHAKE: Duration = Duration::from_secs(10);

/// A classified connection: the protocol its first bytes named.
pub(crate) enum Classified {
	Http(Stream),
	Rtmp(Stream),
	/// `tls://`: its ClientHello offered a moq ALPN, and the handshake negotiated one.
	Qmux(Box<TlsStream<Accepted>>),
	/// Its handshake negotiated a handshake-only ALPN, and it was closed after it.
	Handshake,
}

/// The TLS a listener terminates: HTTP's config, and `tls://`'s when it is served.
#[derive(Clone)]
pub(crate) struct Tls {
	pub(crate) http: RustlsConfig,
	/// The policy behind `http`, which builds each client's identity against its roots.
	pub(crate) serve: moq_tokio::tls::Serve,
	pub(crate) qmux: Option<moq_tokio::tcp::TlsAcceptor>,
	/// The ALPNs whose whole exchange is the handshake, such as ACME's `acme-tls/1`.
	pub(crate) handshake: Arc<[Vec<u8>]>,
}

/// Classify `accepted`, terminating TLS with `tls` when the listener serves it.
///
/// A plaintext C0 is RTMP on either listener. On a TLS listener anything else is
/// handed to rustls, which refuses whatever is not a ClientHello (0x16), so
/// plaintext HTTP is still refused there. A ClientHello that offers a moq ALPN is
/// `tls://`, finished with the listen identity. Otherwise a negotiated ALPN names
/// HTTP; RTMPS clients offer none, so a connection without one is sniffed again
/// on its first decrypted byte.
pub(crate) async fn classify(accepted: Accepted, tls: Option<&Tls>) -> io::Result<Classified> {
	let mut first = [0u8; 1];
	if accepted.stream.peek(&mut first).await? == 0 {
		return Err(io::ErrorKind::UnexpectedEof.into());
	}
	let Some(tls) = tls.filter(|_| first[0] != RTMP_VERSION) else {
		let stream = Stream {
			transport: Transport::Plain(accepted),
			peeked: None,
		};
		return Ok(match first[0] {
			RTMP_VERSION => Classified::Rtmp(stream),
			_ => Classified::Http(stream),
		});
	};

	let handshake = async {
		let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), accepted).await?;
		let alpns = start.client_hello().alpn();
		let qmux = tls
			.qmux
			.as_ref()
			.filter(|qmux| alpns.is_some_and(|alpns| qmux.offered(alpns)));
		let config = match qmux {
			Some(qmux) => qmux.config(),
			None => tls.http.get_inner(),
		};
		let stream = start.into_stream(config).await?;
		let handshake_only = stream
			.get_ref()
			.1
			.alpn_protocol()
			.is_some_and(|alpn| tls.handshake.iter().any(|only| only.as_slice() == alpn));
		Ok::<_, io::Error>((stream, qmux.is_some(), handshake_only))
	};
	let (mut tls, qmux, handshake_only) = kio::clock::timeout(TLS_HANDSHAKE, handshake)
		.await
		.map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
	if handshake_only {
		// The peer has what it came for. A failed close_notify changes nothing.
		let _ = kio::clock::timeout(TLS_HANDSHAKE, tls.shutdown()).await;
		return Ok(Classified::Handshake);
	}
	if qmux {
		return Ok(Classified::Qmux(Box::new(tls)));
	}
	if tls.get_ref().1.alpn_protocol().is_some() {
		return Ok(Classified::Http(Stream {
			transport: Transport::Tls(Box::new(tls)),
			peeked: None,
		}));
	}
	let first = tls.read_u8().await?;
	let stream = Stream {
		transport: Transport::Tls(Box::new(tls)),
		peeked: Some(first),
	};
	Ok(match first {
		RTMP_VERSION => Classified::Rtmp(stream),
		_ => Classified::Http(stream),
	})
}

/// An accepted connection after classification, plaintext or with TLS terminated.
pub(crate) struct Stream {
	transport: Transport,
	/// The decrypted byte read to classify the connection, replayed to the first read.
	peeked: Option<u8>,
}

enum Transport {
	Plain(Accepted),
	Tls(Box<TlsStream<Accepted>>),
}

impl Stream {
	fn accepted(&self) -> &Accepted {
		match &self.transport {
			Transport::Plain(accepted) => accepted,
			Transport::Tls(tls) => tls.get_ref().0,
		}
	}

	/// The accepted socket, for socket options and kernel statistics.
	pub(crate) fn tcp(&self) -> &TcpStream {
		&self.accepted().stream
	}

	/// The TLS session, when the connection carried one.
	pub(crate) fn tls(&self) -> Option<&rustls::ServerConnection> {
		match &self.transport {
			Transport::Plain(_) => None,
			Transport::Tls(tls) => Some(tls.get_ref().1),
		}
	}

	pub(crate) fn admission(&self) -> Option<super::Admission> {
		self.accepted().admission.clone()
	}
}

impl AsyncRead for Stream {
	fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
		if buf.remaining() > 0
			&& let Some(byte) = self.peeked.take()
		{
			buf.put_slice(&[byte]);
			return Poll::Ready(Ok(()));
		}
		match &mut self.transport {
			Transport::Plain(accepted) => Pin::new(accepted).poll_read(cx, buf),
			Transport::Tls(tls) => Pin::new(tls.as_mut()).poll_read(cx, buf),
		}
	}
}

impl AsyncWrite for Stream {
	fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
		match &mut self.transport {
			Transport::Plain(accepted) => Pin::new(accepted).poll_write(cx, buf),
			Transport::Tls(tls) => Pin::new(tls.as_mut()).poll_write(cx, buf),
		}
	}
	fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		match &mut self.transport {
			Transport::Plain(accepted) => Pin::new(accepted).poll_flush(cx),
			Transport::Tls(tls) => Pin::new(tls.as_mut()).poll_flush(cx),
		}
	}
	fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
		match &mut self.transport {
			Transport::Plain(accepted) => Pin::new(accepted).poll_shutdown(cx),
			Transport::Tls(tls) => Pin::new(tls.as_mut()).poll_shutdown(cx),
		}
	}
}

#[cfg(unix)]
impl std::os::fd::AsFd for Stream {
	fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
		std::os::fd::AsFd::as_fd(self.tcp())
	}
}
