use std::{
	fmt,
	future::Future,
	io::Cursor,
	pin::Pin,
	sync::{Arc, Mutex},
	task::{Context, Poll, Waker},
	time::Duration,
};

use bytes::{Buf, Bytes};
use futures::stream::{FuturesUnordered, StreamExt};
use kio::Waiter;

use web_transport_proto::{Frame, StreamUni, VarInt};

use crate::quic::driver::send;
use crate::quic::web::fan::Fan;
use crate::quic::web::{
	CloseReason, ConnectRequest, ConnectResponse, Connected, Error, Settings, recv::Stream as RecvStream,
	send::Stream as SendStream,
};

/// `H3_REQUEST_CANCELLED`: the peer abandoned its request, here the CONNECT stream.
const H3_REQUEST_CANCELLED: u64 = 0x010c;

/// `H3_MESSAGE_ERROR`: a malformed HTTP/3 message, here a truncated or undecodable capsule.
const H3_MESSAGE_ERROR: u64 = 0x010e;

/// An established WebTransport session, acting like a full QUIC connection. See
/// [`crate::quic::driver::connection::Connection`].
///
/// It is important to remember that WebTransport is layered on top of QUIC:
///   1. Each stream starts with a few bytes identifying the stream type and session ID.
///   2. Errors codes are encoded with the session ID, so they aren't full QUIC error codes.
///   3. Stream IDs may have gaps in them, used by HTTP/3 transparent to the application.
///
#[derive(Clone)]
pub struct Session {
	conn: crate::quic::driver::connection::Connection,
	mode: Mode,

	// Why the session closed: set once by a local close() or the CONNECT reader.
	close: Arc<CloseReason>,
}

/// Whether a [`Session`] is WebTransport over HTTP/3 or a raw QUIC connection.
#[derive(Clone)]
enum Mode {
	/// A raw QUIC connection, with the ALPN its handshake negotiated, copied out of the
	/// connection's lock so `protocol()` can borrow it.
	Raw { alpn: Option<Arc<str>> },
	/// WebTransport over HTTP/3, shared by the session's clones.
	Web(Arc<Web>),
}

/// The WebTransport layering a raw QUIC session goes without.
struct Web {
	/// The stream ID of the CONNECT request, which names the session.
	session_id: VarInt,

	/// The accept logic is stateful, so the clones share it.
	accept: Mutex<SessionAccept>,

	/// The headers in front of each stream and datagram we send.
	header_uni: Bytes,
	header_bi: Bytes,
	header_datagram: Bytes,

	/// Held so the control streams stay open until the last clone drops.
	settings: Settings,

	/// The send side of the CONNECT stream, which the first close takes to write the
	/// CloseWebTransportSession capsule.
	connect_send: Mutex<Option<crate::quic::driver::send::Stream>>,

	/// The CONNECT stream, whose capsules a close keeps reading.
	connect_id: crate::quic::driver::stream::Id,

	/// The request sent by the client.
	request: ConnectRequest,

	/// The response sent by the server, with the subprotocol it selected.
	response: ConnectResponse,
}

impl Web {
	/// The HTTP/3 streams a close must leave open besides the peer's QPACK ones: the CONNECT
	/// stream, which carries the capsules, and both control streams.
	fn critical(&self) -> [crate::quic::driver::stream::Id; 3] {
		let [peer, ours] = self.settings.control_ids();
		[self.connect_id, peer, ours]
	}
}

impl Session {
	pub(crate) fn new(
		conn: crate::quic::driver::connection::Connection,
		mut settings: Settings,
		connect: Connected,
	) -> Self {
		// The session ID is the stream ID of the CONNECT request.
		let session_id = connect.session_id();

		// Cache the tiny header we write in front of each stream we open.
		let mut header_uni = Vec::new();
		StreamUni::WEBTRANSPORT.encode(&mut header_uni);
		session_id.encode(&mut header_uni);

		let mut header_bi = Vec::new();
		Frame::WEBTRANSPORT.encode(&mut header_bi);
		session_id.encode(&mut header_bi);

		let mut header_datagram = Vec::new();
		session_id.encode(&mut header_datagram);

		let close = Arc::new(CloseReason::new(false));

		// Accept logic is stateful, so use an Arc<Mutex> to share it.
		let early = std::mem::take(settings.early.get_mut().unwrap());
		let accept = SessionAccept::new(conn.clone(), session_id, close.clone(), early);

		let web = Web {
			session_id,
			accept: Mutex::new(accept),
			header_uni: header_uni.into(),
			header_bi: header_bi.into(),
			header_datagram: header_datagram.into(),
			settings,
			connect_id: connect.send.id(),
			connect_send: Mutex::new(Some(connect.send)),
			request: connect.request.clone(),
			response: connect.response.clone(),
		};
		let this = Self {
			conn,
			mode: Mode::Web(Arc::new(web)),
			close: close.clone(),
		};

		// Run a background task to read capsules from the CONNECT recv stream.
		let conn2 = this.conn.clone();
		crate::runtime::detach(crate::panic::isolate(Self::run_recv(conn2, connect.recv, close)));

		this
	}

	// Read capsules from the CONNECT recv stream until it's closed,
	// then record the close error and tear down the connection.
	async fn run_recv(
		conn: crate::quic::driver::connection::Connection,
		mut recv: crate::quic::driver::recv::Stream,
		close: Arc<CloseReason>,
	) {
		let read = Self::read_capsules(&mut recv).await;
		// The capsule reader can lose the QUIC error when it reports a failed read.
		// Record the connection's reason to wake streams waiting after WT_SESSION_GONE.
		if !matches!(read, Ok(Some(_)))
			&& let Some(reason) = conn.close_reason()
		{
			if let Err(err) = read {
				tracing::debug!(?err, %reason, "CONNECT stream ended with the connection");
			}
			close.set(close.map(reason.into()));
			return;
		}
		let (http3_code, reason) = match read {
			Ok(Some((code, reason))) => (web_transport_proto::error_to_http3(code), reason),
			// A FIN without a capsule is a clean close with code 0.
			Ok(None) => (web_transport_proto::error_to_http3(0), String::new()),
			// The capsule reader hides a reset behind its own error, so ask the stream.
			Err(err) => match recv.reset_code().map(|code| code.into_inner()) {
				// A cancelled request is a clean close, which deployed peers expect as code 0.
				Some(H3_REQUEST_CANCELLED) => (web_transport_proto::error_to_http3(0), String::new()),
				Some(code) => {
					tracing::debug!(code, "CONNECT stream reset");
					(code, String::new())
				}
				None => {
					tracing::warn!(?err, "failed to read capsule");
					(H3_MESSAGE_ERROR, "malformed capsule".to_string())
				}
			},
		};
		let err = match web_transport_proto::error_from_http3(http3_code) {
			Some(code) => Error::Closed(code, reason.clone()),
			None => Error::Http3 {
				code: http3_code,
				reason: reason.clone(),
			},
		};
		// A local session close that already recorded its reason owns the teardown.
		if close.set(err) {
			conn.close(http3_code.try_into().unwrap(), &reason);
		}
	}

	// Keep reading capsules from the CONNECT recv stream until it's closed.
	// Returns Some((code, reason)) if a CloseWebTransportSession capsule was received,
	// or None if the stream closed without a capsule.
	async fn read_capsules(
		recv: &mut crate::quic::driver::recv::Stream,
	) -> Result<Option<(u32, String)>, web_transport_proto::CapsuleError> {
		let mut reader = web_transport_proto::Http3CapsuleReader::new(recv);
		loop {
			match reader.read().await? {
				Some(web_transport_proto::Capsule::CloseWebTransportSession { code, reason }) => {
					return Ok(Some((code, reason)));
				}
				Some(web_transport_proto::Capsule::Grease { .. }) => {}
				Some(web_transport_proto::Capsule::Unknown { typ, payload }) => {
					tracing::debug!(%typ, size = payload.len(), "unknown capsule");
				}
				None => return Ok(None),
			}
		}
	}

	/// Connect using an established QUIC connection if you want to create the connection yourself.
	/// This will only work with a brand new QUIC connection using the HTTP/3 ALPN.
	pub async fn connect(
		conn: crate::quic::driver::connection::Connection,
		request: impl Into<ConnectRequest>,
	) -> Result<Session, Error> {
		crate::runtime::scope(async move {
			let request = request.into();

			// Perform the H3 handshake by sending/receiving SETTINGS frames.
			let settings = Settings::connect(&conn).await?;

			// Send the HTTP/3 CONNECT request.
			let connect = Connected::open(&conn, request).await?;

			// Return the resulting session with a reference to the control/connect streams.
			// If either stream is closed, then the session will be closed, so we need to keep them
			// around.
			let session = Session::new(conn, settings, connect);

			Ok(session)
		})
		.await
	}

	/// The next unidirectional stream, after its WebTransport header.
	#[kio::wrapper]
	pub fn poll_accept_uni(&self, waiter: &Waiter) -> Poll<Result<RecvStream, Error>> {
		if let Some(web) = self.web() {
			poll_accept_uni_shared(&web.accept, waiter).map_err(|e| self.map_error(e))
		} else {
			self.conn
				.poll_accept_uni(waiter)
				.map_ok(|recv| RecvStream::new(recv, self.close.clone()))
				.map_err(|e| self.map_error(e))
		}
	}

	/// The next bidirectional stream, after its WebTransport header.
	#[kio::wrapper]
	pub fn poll_accept_bi(&self, waiter: &Waiter) -> Poll<Result<(SendStream, RecvStream), Error>> {
		if let Some(web) = self.web() {
			poll_accept_bi_shared(&web.accept, waiter).map_err(|e| self.map_error(e))
		} else {
			self.conn
				.poll_accept_bi(waiter)
				.map_ok(|(send, recv)| {
					(
						SendStream::new(send, self.close.clone(), Bytes::new()),
						RecvStream::new(recv, self.close.clone()),
					)
				})
				.map_err(|e| self.map_error(e))
		}
	}

	/// Open a unidirectional stream scheduled by `options`, pending only for the peer's stream
	/// credit. The stream writes its WebTransport header ahead of its first data.
	#[kio::wrapper]
	pub fn poll_open_uni(&self, waiter: &Waiter, options: send::Options<'_>) -> Poll<Result<SendStream, Error>> {
		let send = std::task::ready!(self.conn.poll_open_uni(waiter, options)).map_err(|e| self.map_error(e))?;
		let header = self.web().map_or_else(Bytes::new, |web| web.header_uni.clone());
		Poll::Ready(Ok(SendStream::new(send, self.close.clone(), header)))
	}

	/// Open a bidirectional stream scheduled by `options`, pending only for the peer's stream
	/// credit. The stream writes its WebTransport header ahead of its first data.
	#[kio::wrapper]
	pub fn poll_open_bi(
		&self,
		waiter: &Waiter,
		options: send::Options<'_>,
	) -> Poll<Result<(SendStream, RecvStream), Error>> {
		let (send, recv) = std::task::ready!(self.conn.poll_open_bi(waiter, options)).map_err(|e| self.map_error(e))?;
		let header = self.web().map_or_else(Bytes::new, |web| web.header_bi.clone());
		Poll::Ready(Ok((
			SendStream::new(send, self.close.clone(), header),
			RecvStream::new(recv, self.close.clone()),
		)))
	}

	/// The next datagram, with its WebTransport session header removed.
	///
	/// A datagram that does not name this session, such as another session's on the same
	/// connection, is dropped: datagrams are unreliable, so a stray one must not end the session.
	#[kio::wrapper]
	pub fn poll_recv_datagram(&self, waiter: &Waiter) -> Poll<Result<Bytes, Error>> {
		loop {
			let mut datagram =
				std::task::ready!(self.conn.poll_recv_datagram(waiter)).map_err(|e| self.map_error(e))?;
			let Some(web) = self.web() else {
				return Poll::Ready(Ok(datagram));
			};
			let mut cursor = Cursor::new(&datagram);
			match VarInt::decode(&mut cursor) {
				Ok(actual) if actual == web.session_id => {
					return Poll::Ready(Ok(datagram.split_off(cursor.position() as usize)));
				}
				_ => tracing::debug!("dropping a datagram for an unknown session"),
			}
		}
	}

	/// Sends an application datagram to the remote peer, scheduled by `options`.
	///
	/// Datagrams are unreliable and may be dropped or delivered out of order.
	/// The data must be smaller than [`max_datagram_size`](Self::max_datagram_size).
	/// See [`Connection::send_datagram`](crate::quic::driver::connection::Connection::send_datagram) for how
	/// `options` schedule it.
	pub fn send_datagram(&self, data: impl Buf, options: send::Options<'_>) -> Result<(), Error> {
		// Prepend the header naming the session, which is empty for a raw QUIC session. The
		// payload is chained rather than copied.
		let header = self.web().map_or_else(Bytes::new, |web| web.header_datagram.clone());
		let datagram = header.chain(data);
		self.conn
			.send_datagram(datagram, options)
			.map_err(|e| self.map_error(e))?;
		Ok(())
	}

	/// Open a send group at `priority`, for streams and datagrams to join with [`send::Options`]
	/// or [`SendStream::set_group`].
	///
	/// See [`crate::quic::driver::send::Group`]. The HTTP/3 streams stay outside every group,
	/// so they go first.
	pub fn send_group(&self, priority: i64) -> crate::quic::driver::send::Group {
		self.conn.send_group(priority)
	}

	/// Computes the maximum size of datagrams that may be passed to
	/// [`send_datagram`](Self::send_datagram), or 0 when the peer does not accept datagrams.
	pub fn max_datagram_size(&self) -> usize {
		self.conn
			.max_datagram_size()
			.unwrap_or(0)
			.saturating_sub(self.datagram_header_len())
	}

	/// Close the session with an error code and reason.
	///
	/// When there is a session ID (WebTransport over HTTP/3), every stream either side sends on,
	/// the HTTP/3 ones aside, is first ended with `WT_SESSION_GONE`: writers see their streams
	/// stopped, and the close waits until the peer acknowledged what was written and reset its
	/// own streams, for up to `max(3 RTT, 100 ms)`, since Chrome crashes on a capsule arriving
	/// under live streams (<https://issues.chromium.org/issues/589817008>). Then a
	/// `CloseWebTransportSession` capsule is written on the CONNECT stream before the QUIC
	/// connection is closed, so browser clients receive the close code and reason via
	/// `WebTransport.closed`. Writing the capsule, its acknowledgement, and the peer's own close
	/// share one more `max(3 RTT, 100 ms)` deadline, so a peer withholding flow-control credit or
	/// acknowledgements cannot hold the connection open; it then sees a plain connection close.
	///
	/// The capsule write and connection close happen asynchronously in a spawned task
	/// that keeps the session alive until then, so the caller may drop it right away.
	/// `await` [`Session::closed()`] to learn when the connection is gone. Session
	/// operations will fail once the QUIC connection is closed.
	pub fn close(&self, code: u32, reason: &str) {
		// First close wins: a no-op if the connection already closed, the background
		// task recorded a remote close, or close() was already called.
		if let Some(err) = self.conn.close_reason() {
			self.close.set(self.map_error(err));
			return;
		}
		if self.web().is_none() {
			// Raw QUIC mode: no capsule needed. The connection decides which close stands,
			// including an endpoint close it has yet to take, so record the one it took.
			self.conn.close(code.into(), reason);
			if let Some(err) = self.conn.close_reason() {
				self.close.set(self.map_error(err));
			}
			return;
		}
		let err = Error::Connection(crate::quic::driver::connection::Error::LocallyClosed {
			code: code.into(),
			reason: reason.to_string(),
		});
		if !self.close.set(err) {
			return;
		}

		if let Some(web) = self.web() {
			// Take the send stream for the capsule write.
			let send = web.connect_send.lock().unwrap().take();

			if let Some(send) = send {
				let capsule = web_transport_proto::Capsule::CloseWebTransportSession {
					code,
					reason: reason.to_string(),
				};
				let timeout = (self.conn.rtt() * 3).max(Duration::from_millis(100));
				let critical = web.critical();

				// The task owns a clone of the whole session, not just the connection:
				// dropping the caller's last handle would otherwise end the HTTP/3
				// control and QPACK streams before the capsule is delivered, which a
				// browser treats as a connection error, losing the code and reason.
				let session = self.clone();
				crate::runtime::detach(crate::panic::isolate(async move {
					session.close_with_capsule(send, capsule, code, timeout, critical).await;
				}));
			}
		}
	}

	/// Have the peer end the streams it sends on, deliver the close capsule and FIN, then give
	/// the peer its teardown grace.
	async fn close_with_capsule(
		&self,
		send: crate::quic::driver::send::Stream,
		capsule: web_transport_proto::Capsule,
		code: u32,
		timeout: std::time::Duration,
		critical: [crate::quic::driver::stream::Id; 3],
	) {
		let http3_code: crate::quic::driver::VarInt = web_transport_proto::error_to_http3(code).try_into().unwrap();

		// Chrome's renderer crashes when the capsule arrives while the page still reads and
		// writes streams (https://issues.chromium.org/issues/589817008), so end every stream
		// either side sends on, the HTTP/3 ones aside, and send the capsule once the peer has
		// reset its own. The session is closed, so the resets and stops carry WT_SESSION_GONE.
		let gone = self.close.encode_stream_code(0);
		let web = self.web().expect("a capsule close is HTTP/3");
		let quiesce = kio::wait(|waiter| poll_quiesce_shared(&web.accept, waiter, gone, &critical));
		match kio::clock::timeout(timeout, quiesce).await {
			Ok(Ok(())) => {}
			Ok(Err(e)) => {
				tracing::debug!(?e, "connection ended before the peer ended its streams");
				return;
			}
			Err(_) => {
				tracing::debug!("peer left streams open past the deadline; closing anyway");
				web.accept.lock().unwrap().abandon_quiesce(gone, &critical);
			}
		}

		// Encode the capsule, then wrap it in an HTTP/3 DATA frame.
		// In HTTP/3, capsule data is carried inside DATA frames on the CONNECT
		// stream (RFC 9297 Section 3.2).
		let mut capsule_bytes = Vec::new();
		capsule.encode(&mut capsule_bytes);

		let mut frame = Vec::new();
		Frame::DATA.encode(&mut frame);
		let Ok(len) = VarInt::try_from(capsule_bytes.len()) else {
			tracing::warn!("capsule too large to encode as DATA frame");
			self.conn.close(http3_code, "");
			return;
		};
		len.encode(&mut frame);
		frame.extend_from_slice(&capsule_bytes);

		// One deadline bounds the write, the FIN's ACK, and the peer's close together: the write
		// needs the peer's flow-control credit and the ACK its cooperation, so a peer withholding
		// either would otherwise hold the connection open until the endpoint closes.
		let deliver = async {
			// Write the DATA frame to the CONNECT send stream.
			let send = match send.finish_with(&frame[..]).await {
				Ok(send) => send,
				Err(e) => {
					tracing::warn!(?e, "failed to write CloseWebTransportSession capsule");
					return;
				}
			};

			// A queued write is not delivery: tearing down QUIC before the DATA and FIN
			// are acknowledged can discard the capsule during loss recovery. Transport
			// failure (including endpoint shutdown) also completes this wait.
			match send.await {
				Ok(None) => {}
				Ok(Some(code)) => {
					tracing::debug!(?code, "peer stopped the CONNECT stream during close");
					return;
				}
				Err(e) => {
					tracing::debug!(?e, "connection ended before the close capsule was acknowledged");
					return;
				}
			}

			// Wait for the peer to close the connection after receiving the capsule.
			self.conn.closed().await;
		};
		if kio::clock::timeout(timeout, deliver).await.is_err() {
			tracing::debug!("close deadline passed; force-closing connection");
		}
		// The first close stands, so this is a no-op once the connection already ended.
		self.conn.close(http3_code, "");
	}

	/// Return why the session was closed, or None if it's not closed. See
	/// [`crate::quic::driver::connection::Connection::close_reason`].
	pub fn close_reason(&self) -> Option<Error> {
		self.conn.close_reason().map(|e| self.map_error(e))
	}

	/// Report an error caused by the connection closing as the session's close reason.
	fn map_error(&self, e: impl Into<Error>) -> Error {
		self.close.map(e.into())
	}

	/// The WebTransport layering, or `None` on a raw QUIC session.
	fn web(&self) -> Option<&Web> {
		match &self.mode {
			Mode::Web(web) => Some(web),
			Mode::Raw { .. } => None,
		}
	}

	/// The bytes in front of each datagram we send, naming the session.
	fn datagram_header_len(&self) -> usize {
		self.web().map_or(0, |web| web.header_datagram.len())
	}

	/// Create a new session from a raw QUIC connection.
	///
	/// This is used to pretend like a QUIC connection is a WebTransport session,
	/// making it easier to support WebTransport and raw QUIC simultaneously.
	///
	/// There is no HTTP/3 exchange, so [`Self::request`] and [`Self::response`] both
	/// return `None`. [`Self::protocol`] reports the ALPN negotiated by the QUIC
	/// handshake, when one was negotiated.
	pub fn raw(conn: crate::quic::driver::connection::Connection) -> Self {
		// A connection exists only once its handshake completed, so the ALPN is settled.
		let alpn = conn
			.handshake_data()
			.and_then(|data| String::from_utf8(data.alpn?).ok())
			.map(Arc::from);
		Self {
			conn,
			mode: Mode::Raw { alpn },
			close: Arc::new(CloseReason::new(true)),
		}
	}

	/// Returns the [`ConnectRequest`] if this session was established over HTTP/3,
	/// or `None` for a raw QUIC session.
	pub fn request(&self) -> Option<&ConnectRequest> {
		self.web().map(|web| &web.request)
	}

	/// Returns the [`ConnectResponse`] if this session was established over HTTP/3,
	/// or `None` for a raw QUIC session.
	pub fn response(&self) -> Option<&ConnectResponse> {
		self.web().map(|web| &web.response)
	}

	/// Returns the application protocol negotiated for this session.
	///
	/// For an HTTP/3 session this is the subprotocol the server selected via
	/// `WT-Available-Protocols`; for a raw QUIC session it is the negotiated ALPN.
	/// `None` if neither was negotiated or the ALPN is not valid UTF-8.
	pub fn protocol(&self) -> Option<&str> {
		match &self.mode {
			Mode::Web(web) => web.response.protocol.as_deref(),
			Mode::Raw { alpn } => alpn.as_deref(),
		}
	}

	/// The error the session closed with. See [`crate::quic::driver::connection::Connection::closed`].
	///
	/// If the peer sent a `CloseWebTransportSession` capsule, the returned error will be
	/// [`Error::Closed`] with the code and reason from the capsule.
	///
	/// After [`close()`](Self::close), this waits for the `CloseWebTransportSession` capsule
	/// to be delivered, for at most `max(3 RTT, 100 ms)` beyond the stream quiesce, and then for
	/// the QUIC connection to send its own close, so resolving does not prove the peer saw the
	/// capsule. Use
	/// [`close_reason()`](Self::close_reason) for a non-blocking check.
	#[kio::wrapper]
	pub fn poll_closed(&self, waiter: &Waiter) -> Poll<Error> {
		self.conn.poll_closed(waiter).map(|e| self.map_error(e))
	}

	/// The QUIC connection carrying this session.
	pub fn connection(&self) -> &crate::quic::driver::connection::Connection {
		&self.conn
	}

	/// Return connection-level statistics.
	pub fn stats(&self) -> crate::quic::driver::connection::Stats {
		self.conn.stats()
	}
}

impl fmt::Debug for Session {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		self.conn.fmt(f)
	}
}

impl PartialEq for Session {
	fn eq(&self, other: &Self) -> bool {
		self.conn.stable_id() == other.conn.stable_id()
	}
}

impl Eq for Session {}

// Poll the shared accept state, then wake the *other* accepters once the lock is
// released.
//
// `SessionAccept` does not wake them itself: a waker is free to resume its task
// inline, and the first thing a resumed accepter does is take this same lock. An
// arrival or a failure is exactly what the others are parked waiting to retry
// after, so `Ready` is the signal.
fn poll_accept_uni_shared(accept: &Mutex<SessionAccept>, waiter: &Waiter) -> Poll<Result<RecvStream, Error>> {
	let (result, waiters, hold) = {
		let mut accept = accept.lock().unwrap();
		let waiters = accept.uni_waiters.clone();

		// The poll below drives the shared accept futures with this list's waker, and one
		// of them may wake it inline. `Fan` holds those back while this guard is alive.
		let hold = waiters.hold();
		let result = accept.poll_accept_uni(waiter);

		(result, waiters, hold)
	};

	// Dropped after the accept lock, never before: that is where a held-back wake is
	// delivered, and delivering it under the lock is the hazard the hold exists for.
	drop(hold);

	if result.is_ready() {
		waiters.wake();
	}

	result
}

// [`SessionAccept::poll_quiesce`] under the accept lock, holding back both lists' wakes as the
// accepts above do, since it drives both.
fn poll_quiesce_shared(
	accept: &Mutex<SessionAccept>,
	waiter: &Waiter,
	code: crate::quic::driver::VarInt,
	critical: &[crate::quic::driver::stream::Id],
) -> Poll<Result<(), Error>> {
	let (result, holds) = {
		let mut accept = accept.lock().unwrap();
		let holds = (accept.uni_waiters.hold(), accept.bi_waiters.hold());
		(accept.poll_quiesce(waiter, code, critical), holds)
	};
	// Dropped after the accept lock, for the reason `poll_accept_uni_shared` gives.
	drop(holds);
	result
}

fn poll_accept_bi_shared(
	accept: &Mutex<SessionAccept>,
	waiter: &Waiter,
) -> Poll<Result<(SendStream, RecvStream), Error>> {
	let (result, waiters, hold) = {
		let mut accept = accept.lock().unwrap();
		let waiters = accept.bi_waiters.clone();

		// The poll below drives the shared accept futures with this list's waker, and one
		// of them may wake it inline. `Fan` holds those back while this guard is alive.
		let hold = waiters.hold();
		let result = accept.poll_accept_bi(waiter);

		(result, waiters, hold)
	};

	// Dropped after the accept lock, never before: that is where a held-back wake is
	// delivered, and delivering it under the lock is the hazard the hold exists for.
	drop(hold);

	if result.is_ready() {
		waiters.wake();
	}

	result
}

/// A stream whose header is being read, with its ID, which a close spares until it knows the
/// stream's type.
pub(crate) struct Classifying<T: ?Sized> {
	id: crate::quic::driver::stream::Id,
	header: Pin<Box<T>>,
}

impl<T: ?Sized> Classifying<T> {
	pub(crate) fn new(id: crate::quic::driver::stream::Id, header: Pin<Box<T>>) -> Self {
		Self { id, header }
	}
}

impl<T: Future + ?Sized> Future for Classifying<T> {
	type Output = T::Output;

	fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T::Output> {
		self.header.as_mut().poll(cx)
	}
}

/// A unidirectional stream's header: its type, the session a WebTransport stream names, and the
/// stream positioned after it.
pub(crate) type UniHeader = (StreamUni, Option<VarInt>, crate::quic::driver::recv::Stream);
/// A unidirectional stream whose header is being read.
pub(crate) type PendingUni = dyn Future<Output = Result<UniHeader, Error>> + Send;
type PendingBi = dyn Future<Output = Result<Option<(crate::quic::driver::send::Stream, crate::quic::driver::recv::Stream)>, Error>>
	+ Send;

// Logic just for accepting streams, which is annoying because of the stream header.
struct SessionAccept {
	session_id: VarInt,

	// Shared close reason for propagation to accepted streams.
	close: Arc<CloseReason>,

	// We also need to keep a reference to the qpack streams if the endpoint (incorrectly) creates
	// them. Again, this is just so they don't get closed until we drop the session.
	qpack_encoder: Option<crate::quic::driver::recv::Stream>,
	qpack_decoder: Option<crate::quic::driver::recv::Stream>,

	conn: crate::quic::driver::connection::Connection,
	uni_park: kio::Park,
	bi_park: kio::Park,
	// Pending WebTransport headers must be decoded before returning this error.
	uni_end: Option<Error>,
	bi_end: Option<Error>,

	// Keep track of work being done to read/write the WebTransport stream header.
	pending_uni: FuturesUnordered<Classifying<PendingUni>>,
	pending_bi: FuturesUnordered<Classifying<PendingBi>>,

	// Waiters from concurrent callers of accept_bi / accept_uni.
	// Every clone of the session polls this one struct, so an arrival has to be fanned
	// out: each caller registers here and all of them are woken when a stream lands -
	// by the caller that saw it, once it has released the lock on this struct.
	bi_waiters: Fan,
	uni_waiters: Fan,

	// `Waker::from(waiters.clone())`, cached so the inner accept futures are polled with
	// the same waker every time. That waker outlives every caller, so an accepter that
	// drops its future cannot take the wakeup path with it, and the layer below holds
	// one registration rather than one per caller.
	bi_waker: Waker,
	uni_waker: Waker,
}

impl SessionAccept {
	/// Accept `session_id`'s streams on `conn`, starting with the unidirectional streams the
	/// HTTP/3 handshake found ahead of the peer's control stream.
	pub(crate) fn new(
		conn: crate::quic::driver::connection::Connection,
		session_id: VarInt,
		close: Arc<CloseReason>,
		early: Vec<Classifying<PendingUni>>,
	) -> Self {
		let bi_waiters = Fan::default();
		let uni_waiters = Fan::default();
		let bi_waker = bi_waiters.waker();
		let uni_waker = uni_waiters.waker();

		Self {
			session_id,
			close,

			qpack_decoder: None,
			qpack_encoder: None,

			conn,
			uni_park: Default::default(),
			bi_park: Default::default(),
			uni_end: None,
			bi_end: None,

			pending_uni: early.into_iter().collect(),
			pending_bi: FuturesUnordered::new(),

			bi_waiters,
			uni_waiters,
			bi_waker,
			uni_waker,
		}
	}

	/// Poll for the next unidirectional WebTransport stream.
	///
	/// `waiter` is parked until a stream arrives, the accept fails, or the caller drops
	/// it. The registration is weak and owned by the caller: keep the [`Waiter`] alive
	/// until it is woken, or it will be reclaimed and nothing will wake you. Drive this
	/// with [`kio::wait`], which holds the waiter inside the future it builds.
	///
	/// A `Ready` here means every *other* parked accepter should be woken so it can
	/// retry. This does not do that itself - see `poll_accept_uni_shared`, which wakes
	/// them once the lock on this struct is released.
	//
	// Poll-based because we accept and decode streams in parallel. In async land this
	// would be a `tokio::JoinSet`, but that needs a runtime; `FuturesUnordered` is
	// runtime-agnostic.
	fn poll_accept_uni(&mut self, waiter: &Waiter) -> Poll<Result<RecvStream, Error>> {
		// Register before polling, not on the way out: the shared waker can fire from the
		// layer below at any point here, and a wake that lands before the caller is on
		// the list would be lost.
		self.uni_waiters.register(waiter);

		let waker = self.uni_waker.clone();
		let cx = &mut Context::from_waker(&waker);

		loop {
			// Accept any new streams.
			if self.uni_end.is_none()
				&& let Poll::Ready(res) = self.conn.poll_accept_uni(self.uni_park.hold(cx))
			{
				// Start decoding the header and add the future to the list of pending streams.
				match res {
					Ok(recv) => {
						let id = recv.id();
						self.pending_uni
							.push(Classifying::new(id, Box::pin(read_uni_header(recv))));
						continue;
					}
					Err(err) => self.uni_end = Some(err.into()),
				}
			}

			// Poll the list of pending streams.
			let (typ, session, recv) = match self.pending_uni.poll_next_unpin(cx) {
				Poll::Ready(Some(Ok(res))) => res,
				Poll::Ready(Some(Err(err))) => {
					log_header_error(err, "unidirectional");
					continue;
				}
				Poll::Ready(None) => return self.uni_end.clone().map_or(Poll::Pending, |err| Poll::Ready(Err(err))),
				Poll::Pending => return Poll::Pending,
			};

			// Decide if we keep looping based on the type.
			match typ {
				StreamUni::WEBTRANSPORT if session == Some(self.session_id) => {
					let recv = RecvStream::new(recv, self.close.clone());
					return Poll::Ready(Ok(recv));
				}
				StreamUni::WEBTRANSPORT => {
					log_header_error(Error::UnknownSession, "unidirectional");
				}
				StreamUni::QPACK_DECODER => {
					self.qpack_decoder = Some(recv);
				}
				StreamUni::QPACK_ENCODER => {
					self.qpack_encoder = Some(recv);
				}
				_ => {
					// ignore unknown streams
					tracing::debug!(?typ, "ignoring unknown unidirectional stream");
				}
			}
		}
	}

	/// Poll for the next bidirectional WebTransport stream.
	///
	/// The same contract as [`poll_accept_uni`](Self::poll_accept_uni): the `waiter`
	/// registration is weak and owned by the caller, and a `Ready` is what the other
	/// parked accepters need to be woken for.
	fn poll_accept_bi(&mut self, waiter: &Waiter) -> Poll<Result<(SendStream, RecvStream), Error>> {
		// Register before polling; see `poll_accept_uni`.
		self.bi_waiters.register(waiter);

		let waker = self.bi_waker.clone();
		let cx = &mut Context::from_waker(&waker);

		loop {
			// Accept any new streams.
			if self.bi_end.is_none()
				&& let Poll::Ready(res) = self.conn.poll_accept_bi(self.bi_park.hold(cx))
			{
				// Start decoding the header and add the future to the list of pending streams.
				match res {
					Ok((send, recv)) => {
						let id = recv.id();
						let header = Box::pin(Self::decode_bi(send, recv, self.session_id));
						self.pending_bi.push(Classifying::new(id, header));
						continue;
					}
					Err(err) => self.bi_end = Some(err.into()),
				}
			}

			// Poll the list of pending streams.
			let res = match self.pending_bi.poll_next_unpin(cx) {
				Poll::Ready(Some(Ok(res))) => res,
				Poll::Ready(Some(Err(err))) => {
					log_header_error(err, "bidirectional");
					continue;
				}
				Poll::Ready(None) => return self.bi_end.clone().map_or(Poll::Pending, |err| Poll::Ready(Err(err))),
				Poll::Pending => return Poll::Pending,
			};

			if let Some((send, recv)) = res {
				// Wrap the streams in our own types for correct error codes.
				// The peer opened it, so this half carries no header.
				let send = SendStream::new(send, self.close.clone(), Bytes::new());
				let recv = RecvStream::new(recv, self.close.clone());
				return Poll::Ready(Ok((send, recv)));
			}

			// Keep looping if it's a stream we want to ignore.
		}
	}

	/// End every stream either side sends on, sparing `critical` and the QPACK streams, as
	/// [`Connection::poll_quiesce`](crate::quic::driver::connection::Connection::poll_quiesce)
	/// does with `code`.
	///
	/// Nobody else accepts once the session closed, so this accepts and classifies the peer's
	/// streams itself, dropping the session's, which ends them. A stream still mid-header may be
	/// a QPACK stream, so it is spared, without waiting on it: Chrome opens its QPACK streams
	/// without writing to them, and waiting out the grace lets the page open more streams under
	/// the capsule. Poll it through [`poll_quiesce_shared`], which holds the wakes the
	/// classification causes.
	fn poll_quiesce(
		&mut self,
		waiter: &Waiter,
		code: crate::quic::driver::VarInt,
		critical: &[crate::quic::driver::stream::Id],
	) -> Poll<Result<(), Error>> {
		while let Poll::Ready(Ok(_)) = self.poll_accept_uni(waiter) {}
		while let Poll::Ready(Ok(_)) = self.poll_accept_bi(waiter) {}
		let keep = self.quiesce_keep(critical);
		self.conn.poll_quiesce(waiter, code, &keep).map_err(Into::into)
	}

	/// Give up a quiesce that is not ready, as
	/// [`Connection::abandon_quiesce`](crate::quic::driver::connection::Connection::abandon_quiesce)
	/// does, sparing what [`Self::poll_quiesce`] last spared.
	fn abandon_quiesce(&self, code: crate::quic::driver::VarInt, critical: &[crate::quic::driver::stream::Id]) {
		self.conn.abandon_quiesce(code, &self.quiesce_keep(critical));
	}

	// The streams a quiesce spares: `critical`, the QPACK streams, and those still mid-header.
	fn quiesce_keep(&self, critical: &[crate::quic::driver::stream::Id]) -> Vec<crate::quic::driver::stream::Id> {
		let qpack = [&self.qpack_encoder, &self.qpack_decoder];
		let qpack = qpack.into_iter().flatten().map(|recv| recv.id());
		let pending = self.pending_uni.iter().map(|header| header.id);
		let pending = pending.chain(self.pending_bi.iter().map(|header| header.id));
		critical.iter().copied().chain(qpack).chain(pending).collect()
	}

	// Reads the stream header, returning Some if it's a WebTransport stream.
	async fn decode_bi(
		send: crate::quic::driver::send::Stream,
		mut recv: crate::quic::driver::recv::Stream,
		expected_session: VarInt,
	) -> Result<Option<(crate::quic::driver::send::Stream, crate::quic::driver::recv::Stream)>, Error> {
		let typ = read_varint(&mut recv).await?;
		if Frame(typ) != Frame::WEBTRANSPORT {
			tracing::debug!(?typ, "ignoring unknown bidirectional stream");
			return Ok(None);
		}

		// Read the session ID and validate it.
		let session_id = read_varint(&mut recv).await?;
		if session_id != expected_session {
			return Err(Error::UnknownSession);
		}

		Ok(Some((send, recv)))
	}
}

/// Read a unidirectional stream's header: its type, then the session ID if it is a WebTransport
/// stream. Which session is the caller's to check.
pub(crate) async fn read_uni_header(mut recv: crate::quic::driver::recv::Stream) -> Result<UniHeader, Error> {
	let typ = StreamUni(read_varint(&mut recv).await?);
	let session = match typ {
		StreamUni::WEBTRANSPORT => Some(read_varint(&mut recv).await?),
		_ => None,
	};
	Ok((typ, session, recv))
}

// Read a stream header VarInt, keeping the read's real cause. `VarInt::read` reports any
// failure as a truncation, which would hide a stream the peer reset before its header
// arrived.
async fn read_varint(recv: &mut crate::quic::driver::recv::Stream) -> Result<VarInt, Error> {
	let mut buf = [0u8; 8];
	recv.read_exact(&mut buf[..1]).await?;

	// The first two bits encode the length.
	let size = 1 << (buf[0] >> 6);
	recv.read_exact(&mut buf[1..size]).await?;

	Ok(VarInt::decode(&mut &buf[..size]).expect("a complete varint"))
}

// Without reliable reset, a stream the peer resets early loses its header with it, which
// moq does routinely. Anything else is a misbehaving peer.
pub(crate) fn log_header_error(err: Error, direction: &'static str) {
	match err {
		Error::Read(crate::quic::driver::recv::Error::Reset(_) | crate::quic::driver::recv::Error::Connection(_)) => {
			tracing::debug!(?err, direction, "stream closed before its header")
		}
		_ => tracing::warn!(?err, direction, "failed to decode stream header"),
	}
}

struct Metrics(crate::quic::driver::connection::Stats);

impl moq_net::transport::Metrics for Metrics {
	fn streams_evicted(&self) -> Option<u64> {
		Some(self.0.credit.evicted)
	}

	fn bytes_lost(&self) -> Option<u64> {
		Some(self.0.path.lost_bytes)
	}

	fn packets_sent(&self) -> Option<u64> {
		Some(self.0.udp_tx.datagrams)
	}

	fn packets_received(&self) -> Option<u64> {
		Some(self.0.udp_rx.datagrams)
	}

	fn packets_lost(&self) -> Option<u64> {
		Some(self.0.path.lost_packets)
	}

	fn rtt(&self) -> Option<std::time::Duration> {
		Some(self.0.path.rtt)
	}

	/// The congestion controller's bandwidth estimate, in bits per second.
	fn estimated_send_rate(&self) -> Option<moq_net::bandwidth::Rate> {
		self.0
			.path
			.bandwidth_estimate
			.map(|bytes| moq_net::bandwidth::Rate::from_bps(bytes.saturating_mul(8)))
	}
}

impl moq_net::transport::poll::Session for Session {
	type SendStream = SendStream;
	type RecvStream = RecvStream;
	type Error = Error;
	fn poll_accept_uni(&self, waiter: &Waiter) -> Poll<Result<RecvStream, Error>> {
		Self::poll_accept_uni(self, waiter)
	}
	fn poll_accept_bi(&self, waiter: &Waiter) -> Poll<Result<(SendStream, RecvStream), Error>> {
		Self::poll_accept_bi(self, waiter)
	}
	fn poll_open_uni(
		&self,
		waiter: &Waiter,
		options: moq_net::transport::poll::SendOptions<'_, send::Group>,
	) -> Poll<Result<SendStream, Error>> {
		Self::poll_open_uni(
			self,
			waiter,
			send::Options {
				group: options.group,
				priority: options.priority,
			},
		)
	}
	fn poll_open_bi(
		&self,
		waiter: &Waiter,
		options: moq_net::transport::poll::SendOptions<'_, send::Group>,
	) -> Poll<Result<(SendStream, RecvStream), Error>> {
		Self::poll_open_bi(
			self,
			waiter,
			send::Options {
				group: options.group,
				priority: options.priority,
			},
		)
	}
	fn send_group(&self, priority: i64) -> Option<send::Group> {
		Some(Self::send_group(self, priority))
	}
	fn send_datagram(
		&self,
		payload: Bytes,
		options: moq_net::transport::poll::SendOptions<'_, send::Group>,
	) -> Result<(), Error> {
		Self::send_datagram(
			self,
			payload,
			send::Options {
				group: options.group,
				priority: options.priority,
			},
		)
	}
	fn poll_recv_datagram(&self, waiter: &Waiter) -> Poll<Result<Bytes, Error>> {
		Self::poll_recv_datagram(self, waiter)
	}
	fn max_datagram_size(&self) -> usize {
		Self::max_datagram_size(self)
	}
	fn protocol(&self) -> Option<&str> {
		Self::protocol(self)
	}
	fn address(&self) -> moq_net::transport::Address {
		match self.mode {
			Mode::Web(_) => moq_net::transport::Address::Uri,
			Mode::Raw { .. } => moq_net::transport::Address::Setup,
		}
	}
	fn close(&self, code: u32, reason: &str) {
		Self::close(self, code, reason);
	}
	fn poll_closed(&self, waiter: &Waiter) -> Poll<Error> {
		Self::poll_closed(self, waiter)
	}
	fn metrics(&self) -> impl moq_net::transport::Metrics {
		Metrics(self.conn.stats())
	}
	fn wire(&self) -> Option<moq_net::transport::Wire> {
		Some(self.conn.wire())
	}
	fn probe(&self) -> Option<moq_net::transport::Probe> {
		self.conn.probe()
	}
	fn receive_window(&self) -> Option<moq_net::transport::ReceiveWindow> {
		Some(self.conn.receive_window())
	}
	/// Only raw QUIC: a browser's WebTransport API may discard a reset stream's prefix unread
	/// even when its QUIC stack negotiated RESET_STREAM_AT, and nothing here tells a browser apart.
	fn reliable_reset(&self) -> bool {
		matches!(self.mode, Mode::Raw { .. }) && self.conn.reset_stream_at()
	}
	/// The connection's limits, which every WebTransport session on it shares.
	fn set_limits(&self, limits: moq_net::transport::Limits) -> Result<(), moq_net::transport::LimitsError> {
		let mut quic = kuic::Limits::default();
		quic.receive_window = limits.receive_window;
		self.conn
			.set_limits(quic)
			.map_err(|err| moq_net::transport::LimitsError::Refused(err.to_string()))
	}
	/// QUIC probes the peer, so every WebTransport session on the connection shares its liveness.
	fn probes(&self) -> bool {
		true
	}
	fn poll_liveness(&self, waiter: &Waiter, last: moq_net::transport::Liveness) -> Poll<moq_net::transport::Liveness> {
		let stale = last == moq_net::transport::Liveness::Stale;
		self.conn.poll_stale(waiter, stale).map(|stale| match stale {
			true => moq_net::transport::Liveness::Stale,
			false => moq_net::transport::Liveness::Live,
		})
	}
}

#[cfg(test)]
mod tests {
	use std::{
		io::{self, IoSliceMut},
		net::{Ipv4Addr, SocketAddr},
		sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		},
	};

	use rcgen::CertifiedKey;
	use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};

	use super::*;

	const SESSION: VarInt = VarInt::from_u32(0);

	#[derive(Debug, Default)]
	struct Gate {
		blocked: AtomicBool,
		attempted: tokio::sync::Notify,
		wakers: Mutex<Vec<Waker>>,
	}

	#[derive(Debug)]
	struct Socket {
		inner: Box<dyn crate::quic::driver::endpoint::AsyncUdpSocket>,
		gate: Arc<Gate>,
	}

	impl crate::quic::driver::endpoint::AsyncUdpSocket for Socket {
		fn poll_recv(
			&self,
			cx: &mut Context<'_>,
			bufs: &mut [IoSliceMut<'_>],
			meta: &mut [kuic_sock::udp::RecvMeta],
		) -> Poll<io::Result<usize>> {
			self.inner.poll_recv(cx, bufs, meta)
		}

		fn try_send(&self, transmit: &kuic_sock::udp::Transmit<'_>) -> io::Result<()> {
			if self.gate.blocked.load(Ordering::SeqCst) {
				self.gate.attempted.notify_one();
				return Err(io::ErrorKind::WouldBlock.into());
			}
			self.inner.try_send(transmit)
		}

		fn poll_writable(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
			let mut wakers = self.gate.wakers.lock().unwrap();
			if self.gate.blocked.load(Ordering::SeqCst) {
				if !wakers.iter().any(|waker| waker.will_wake(cx.waker())) {
					wakers.push(cx.waker().clone());
				}
				return Poll::Pending;
			}
			drop(wakers);
			self.inner.poll_writable(cx)
		}

		fn local_addr(&self) -> io::Result<SocketAddr> {
			self.inner.local_addr()
		}
	}

	/// A connected client and server QUIC connection, plus the endpoints that drive them.
	async fn pair() -> (
		crate::quic::driver::connection::Connection,
		crate::quic::driver::connection::Connection,
		[crate::quic::driver::endpoint::Endpoint; 2],
	) {
		let (client, server, endpoints, _) = gated_pair().await;
		(client, server, endpoints)
	}

	#[tokio::test]
	#[tracing_test::traced_test]
	async fn connect_credentials_stay_out_of_traces() {
		let (client, server, _endpoints) = pair().await;
		let url: url::Url = "https://localhost/room?jwt=url-credential".parse().unwrap();
		let mut request = ConnectRequest::new(url);
		request
			.headers
			.append(http::header::AUTHORIZATION, "Bearer header-credential".parse().unwrap());
		request
			.headers
			.append(http::header::COOKIE, "session=cookie-credential".parse().unwrap());
		let accept = async {
			let request = crate::quic::web::Connecting::accept(&server).await.unwrap();
			assert_eq!(request.headers[http::header::COOKIE], "session=cookie-credential");
			request.respond(http::StatusCode::OK).await.unwrap()
		};
		let (client, server) = tokio::join!(Connected::open(&client, request), accept);
		assert_eq!(client.unwrap().request.url, server.request.url);
		assert!(logs_contain("sending CONNECT request"));
		assert!(logs_contain("received CONNECT request"));
		for secret in ["url-credential", "header-credential", "cookie-credential"] {
			assert!(!logs_contain(secret));
		}
	}

	async fn gated_pair() -> (
		crate::quic::driver::connection::Connection,
		crate::quic::driver::connection::Connection,
		[crate::quic::driver::endpoint::Endpoint; 2],
		Arc<Gate>,
	) {
		gated_pair_with_transport(Default::default(), Default::default()).await
	}

	async fn gated_pair_with_transport(
		server_transport: crate::quic::driver::transport::Config,
		client_transport: crate::quic::driver::transport::Config,
	) -> (
		crate::quic::driver::connection::Connection,
		crate::quic::driver::connection::Connection,
		[crate::quic::driver::endpoint::Endpoint; 2],
		Arc<Gate>,
	) {
		crate::crypto::install_default();

		let CertifiedKey { cert, signing_key } = (|| -> std::result::Result<_, rcgen::Error> {
			let signing_key = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
			let mut params = rcgen::CertificateParams::new(vec!["localhost".into()])?;
			params.serial_number = Some(1u64.into());
			let cert = params.self_signed(&signing_key)?;
			Ok(rcgen::CertifiedKey { cert, signing_key })
		})()
		.unwrap();
		let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(signing_key.serialize_der()));

		let mut server_config =
			crate::quic::driver::server::Config::with_single_cert(vec![cert.der().clone()], key).unwrap();
		server_config.transport = server_transport;
		let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		let gate = Arc::new(Gate::default());
		let socket = Socket {
			inner: crate::quic::driver::wrap_udp_socket(udp).unwrap(),
			gate: gate.clone(),
		};
		let socket: Box<dyn crate::quic::driver::endpoint::AsyncUdpSocket> = Box::new(socket);
		let server = crate::quic::driver::endpoint::Endpoint::new(
			crate::quic::driver::endpoint::Config::default().with_server(server_config),
			socket,
		)
		.unwrap();

		let mut roots = rustls::RootCertStore::empty();
		roots.add(cert.der().clone()).unwrap();
		let mut client_config = crate::quic::driver::client::Config::with_root_certificates(Arc::new(roots)).unwrap();
		client_config.transport = client_transport;
		let udp = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
		let client = crate::quic::driver::endpoint::Endpoint::new(Default::default(), udp).unwrap();

		let connecting = client
			.connect(&client_config, server.local_addr(), "localhost")
			.unwrap();
		let accept = async { server.accept().await.unwrap().accept().unwrap().await.unwrap() };
		let (client_conn, server_conn) = tokio::join!(async { connecting.await.unwrap() }, accept);

		(client_conn, server_conn, [client, server], gate)
	}

	/// Rejecting a CONNECT cannot accidentally advertise success or an interim response.
	#[tokio::test]
	async fn a_rejection_refuses_non_error_statuses() {
		use futures::FutureExt;
		// 600 is a valid HTTP status, but no error.
		for status in [100, 200, 204, 302, 600] {
			let (client, server, _endpoints) = pair().await;
			let (client, ()) = tokio::join!(
				Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
				async {
					let request = crate::quic::web::Request::accept(server).await.unwrap();
					let code = http::StatusCode::from_u16(status).unwrap();
					assert!(matches!(request.reject(code).now_or_never(),
						Some(Err(crate::quic::web::Error::Handshake(crate::quic::web::HandshakeError::Status(actual)))) if actual == status));
				},
			);
			assert!(client.is_err());
		}
	}

	/// A rejection carries its headers, so a server can tell the client when to retry.
	#[tokio::test]
	async fn a_rejection_carries_its_headers() {
		let (client, server, _endpoints) = pair().await;
		let reject = async {
			let request = crate::quic::web::Request::accept(server).await.unwrap();
			let mut response = ConnectResponse::new(http::StatusCode::SERVICE_UNAVAILABLE);
			response.headers.insert(http::header::RETRY_AFTER, "5".parse().unwrap());
			request.reject(response).await.unwrap();
		};
		// The client's own handshake stops at the status, so read the raw response.
		let connect = async {
			let _settings = Settings::connect(&client).await.unwrap();
			let (mut send, mut recv) = client.open_bi(Default::default()).await.unwrap();
			let url = url::Url::parse("https://localhost/").unwrap();
			ConnectRequest::new(url).to_proto().write(&mut send).await.unwrap();
			web_transport_proto::ConnectResponse::read(&mut recv).await.unwrap()
		};
		let ((), response) = tokio::join!(reject, connect);
		assert_eq!(response.status, http::StatusCode::SERVICE_UNAVAILABLE);
		assert_eq!(response.headers[http::header::RETRY_AFTER], "5");
	}

	/// A rejection cancelled while it waits for the client's acknowledgement still closes.
	#[tokio::test]
	async fn a_cancelled_rejection_still_closes() {
		let (client, server, _endpoints, gate) = gated_pair().await;
		// The caller may hold the connection past the rejection, so no last-handle close can help.
		let conn = server.clone();
		let reject = async {
			let request = crate::quic::web::Request::accept(server).await.unwrap();
			// The response cannot leave, so the rejection waits out its grace period.
			gate.blocked.store(true, Ordering::SeqCst);
			let mut reject = Box::pin(request.reject(http::StatusCode::SERVICE_UNAVAILABLE));
			assert!(futures::poll!(&mut reject).is_pending());
			drop(reject);
			let reason = conn.close_reason();
			assert!(
				matches!(
					reason,
					Some(crate::quic::driver::connection::Error::LocallyClosed { .. })
				),
				"cancelling the rejection left it open: {reason:?}"
			);
			gate.blocked.store(false, Ordering::SeqCst);
			for waker in std::mem::take(&mut *gate.wakers.lock().unwrap()) {
				waker.wake();
			}
		};
		// The close discards the unsent response, so the client's handshake just ends.
		let (client, ()) = tokio::join!(
			Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
			reject,
		);
		assert!(client.is_err());
	}

	/// An empty FIN needs no read; payload remains readable before the close watch ends.
	#[tokio::test]
	async fn clean_fin_ends_close_watch() {
		for framed in [false, true] {
			for payload in [Bytes::new(), Bytes::from(vec![0xa5; 64 * 1024 + 1])] {
				let (client, server, _endpoints) = pair().await;
				let (client, server) = if framed {
					let (client, server) = tokio::join!(
						Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
						async { crate::quic::web::Request::accept(server).await.unwrap().ok().await },
					);
					(client.unwrap(), server.unwrap())
				} else {
					(Session::raw(client), Session::raw(server))
				};
				let mut send = client.open_uni(Default::default()).await.unwrap();
				send.write_all(payload.clone()).await.unwrap();
				let finished = send.finish();
				let mut recv = server.accept_uni().await.unwrap();
				if !payload.is_empty() {
					assert_eq!(recv.read_to_end(payload.len()).await.unwrap(), payload);
				}
				// The FIN is acknowledged, so checking close needs no timing assumption.
				assert!(finished.await.unwrap().is_none());
				assert!(matches!(recv.poll_closed(&Waiter::noop()), Poll::Ready(Ok(()))));
				assert!(recv.read_chunk(1).await.unwrap().is_none());
			}
		}
	}

	/// Both a WebTransport session over `client`/`server`, or both raw QUIC.
	async fn sessions(
		framed: bool,
		client: crate::quic::driver::connection::Connection,
		server: crate::quic::driver::connection::Connection,
	) -> (Session, Session) {
		if !framed {
			return (Session::raw(client), Session::raw(server));
		}
		let (client, server) = tokio::join!(
			Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server).await.unwrap().ok().await },
		);
		(client.unwrap(), server.unwrap())
	}

	/// Both ends advertise RESET_STREAM_AT, so a raw QUIC reset keeps its prefix for the peer's
	/// reader, which lets a lite-07 publisher account for a reset group by its header alone.
	/// WebTransport never claims it, since a browser's API may drop that prefix anyway.
	#[tokio::test]
	async fn only_raw_quic_resets_are_reliable() {
		use moq_net::transport::poll::Session as _;

		for framed in [false, true] {
			let (client, server, _endpoints) = pair().await;
			let (client, server) = sessions(framed, client, server).await;
			assert_eq!(client.reliable_reset(), !framed, "framed: {framed}");
			assert_eq!(server.reliable_reset(), !framed, "framed: {framed}");
		}
	}

	/// Out of connection flow control, an open still returns its stream at once and the
	/// stream's header waits for room with its data, so an open waits only for stream credit.
	#[tokio::test]
	async fn an_open_waits_only_for_stream_credit() {
		use moq_net::transport::poll::SendStream as _;

		for framed in [false, true] {
			let mut server_transport = crate::quic::driver::transport::Config::default();
			server_transport.limits.receive_window = std::num::NonZeroU64::new(16 * 1024);
			let (client, server, _endpoints, _gate) =
				gated_pair_with_transport(server_transport, Default::default()).await;
			let (client, server) = sessions(framed, client, server).await;

			// The server reads nothing yet, so the connection's window stays spent.
			let payload = Bytes::from(vec![0xa5; 64 * 1024]);
			let mut rest = payload.clone();
			let mut first = client.open_uni(Default::default()).await.unwrap();
			while matches!(first.poll_write_buf(&Waiter::noop(), &mut rest), Poll::Ready(Ok(_))) {}
			assert!(rest.has_remaining(), "framed: {framed}");
			let Poll::Ready(Ok(mut second)) = client.poll_open_uni(&Waiter::noop(), Default::default()) else {
				panic!("framed: {framed}: the open waited on more than stream credit");
			};
			// A stream finished before its header fits could never deliver its FIN.
			let Poll::Ready(Ok(mut empty)) = client.poll_open_uni(&Waiter::noop(), Default::default()) else {
				panic!("framed: {framed}: the open waited on more than stream credit");
			};
			if framed {
				assert!(matches!(
					moq_net::transport::poll::SendStream::finish(&mut empty),
					Err(crate::quic::web::send::Error::Unsent)
				));
				assert!(matches!(
					empty.poll_closed(&Waiter::noop()),
					Poll::Ready(Err(crate::quic::web::send::Error::Unsent))
				));
			}
			drop(empty);

			let send = async {
				first.write_all(rest).await.unwrap();
				second.write_all(&b"second"[..]).await.unwrap();
				(first.finish(), second.finish())
			};
			let recv = async {
				let mut read = Vec::new();
				for _ in 0..2 {
					let mut recv = server.accept_uni().await.unwrap();
					read.push(recv.read_to_end(payload.len()).await.unwrap());
				}
				read.sort_by_key(Vec::len);
				read
			};
			let (finished, read) = tokio::join!(send, recv);
			assert_eq!(read, [b"second".to_vec(), payload.to_vec()], "framed: {framed}");
			drop(finished);
		}
	}

	/// An offset past the payload resolves once the peer acknowledges it, header and all, and the
	/// acknowledgment alone wakes a waiter on a stream still open, with no FIN or further write.
	/// A reset drops the handle to the stream but keeps that answer, whether it cut an open
	/// stream or followed an acknowledged FIN, while bytes it cut before their acknowledgment
	/// fail.
	#[tokio::test]
	async fn an_offset_stays_acknowledged_through_a_reset() {
		use moq_net::transport::poll::SendStream;

		for (framed, finish) in [false, true]
			.into_iter()
			.flat_map(|framed| [(framed, false), (framed, true)])
		{
			let (client, server, _endpoints) = pair().await;
			let (client, server) = sessions(framed, client, server).await;
			let mut send = client.open_uni(Default::default()).await.unwrap();
			send.write_all(&b"payload"[..]).await.unwrap();
			let payload = SendStream::offset(&send);
			let recv = async {
				let mut recv = server.accept_uni().await.unwrap();
				let mut read = Vec::new();
				while read.len() < 7 {
					read.extend_from_slice(&recv.read_chunk(usize::MAX).await.unwrap().unwrap());
				}
				(recv, read)
			};
			let (acked, (recv, read)) = tokio::join!(kio::wait(|waiter| send.poll_acked(waiter, &payload)), recv);
			assert_eq!(read, b"payload", "framed: {framed}");
			assert!(matches!(acked, Ok(())), "framed: {framed}: {acked:?}");

			// The driver runs on this thread, so nothing acknowledges this before the reset.
			let cut = match finish {
				true => {
					SendStream::finish(&mut send).unwrap();
					let (closed, ()) =
						tokio::join!(kio::wait(|waiter| SendStream::poll_closed(&send, waiter)), async {
							let mut recv = recv;
							assert!(recv.read_chunk(usize::MAX).await.unwrap().is_none(), "framed: {framed}");
						});
					closed.unwrap();
					None
				}
				false => {
					let written = SendStream::poll_write(&mut send, &Waiter::noop(), b"more");
					assert!(matches!(written, Poll::Ready(Ok(4))), "framed: {framed}");
					Some(SendStream::offset(&send))
				}
			};
			let end = SendStream::offset(&send);

			SendStream::reset(&mut send, 1);
			let acked = |offset| SendStream::poll_acked(&send, &Waiter::noop(), offset);
			assert!(
				matches!(acked(&payload), Poll::Ready(Ok(()))),
				"framed: {framed}, finished: {finish}: the reset forgot it"
			);
			assert_eq!(SendStream::offset(&send), end, "framed: {framed}, finished: {finish}");
			if let Some(cut) = cut {
				assert!(
					matches!(acked(&cut), Poll::Ready(Err(_))),
					"framed: {framed}: the reset cut it"
				);
			}
		}
	}

	/// A peer that stops the stream after acknowledging its payload leaves that payload
	/// acknowledged: the stop fails only the bytes it had not.
	#[tokio::test]
	async fn an_offset_stays_acknowledged_through_a_stop() {
		use moq_net::transport::poll::SendStream;

		for framed in [false, true] {
			let (client, server, _endpoints) = pair().await;
			let (client, server) = sessions(framed, client, server).await;
			let mut send = client.open_uni(Default::default()).await.unwrap();
			send.write_all(&b"payload"[..]).await.unwrap();
			let payload = SendStream::offset(&send);
			let recv = async {
				let mut recv = server.accept_uni().await.unwrap();
				let mut read = Vec::new();
				while read.len() < 7 {
					read.extend_from_slice(&recv.read_chunk(usize::MAX).await.unwrap().unwrap());
				}
				recv
			};
			let (acked, recv) = tokio::join!(kio::wait(|waiter| send.poll_acked(waiter, &payload)), recv);
			assert!(matches!(acked, Ok(())), "framed: {framed}: {acked:?}");

			recv.stop(3);
			let stopped = kio::wait(|waiter| SendStream::poll_closed(&send, waiter)).await;
			assert!(
				matches!(stopped, Err(crate::quic::web::send::Error::Stopped(3))),
				"framed: {framed}: {stopped:?}"
			);
			let acked = SendStream::poll_acked(&send, &Waiter::noop(), &payload);
			assert!(
				matches!(acked, Poll::Ready(Ok(()))),
				"framed: {framed}: the stop forgot it: {acked:?}"
			);
		}
	}

	/// Once a read met the peer's reset, the close watch keeps reporting it rather than a clean end.
	#[tokio::test]
	async fn a_read_reset_stays_reset_for_the_close_watch() {
		for framed in [false, true] {
			let (client, server, _endpoints) = pair().await;
			let (client, server) = sessions(framed, client, server).await;
			let mut send = client.open_uni(Default::default()).await.unwrap();
			send.write_all(&b"partial"[..]).await.unwrap();
			let mut recv = server.accept_uni().await.unwrap();
			send.reset(7);
			loop {
				match recv.read_chunk(usize::MAX).await {
					Ok(Some(_)) => continue,
					Err(crate::quic::web::recv::Error::Reset(7)) => break,
					other => panic!("expected the reset, got {other:?}"),
				}
			}
			for _ in 0..2 {
				assert!(matches!(
					recv.closed().await,
					Err(crate::quic::web::recv::Error::Reset(7))
				));
			}
		}
	}

	/// Leased bytes handed back unread hold the close watch off, rather than being discarded
	/// behind a clean end; once read through a lease, the stream ends.
	#[tokio::test]
	async fn an_unread_lease_holds_the_close_watch_off() {
		for framed in [false, true] {
			let (client, server, _endpoints) = pair().await;
			let (client, server) = sessions(framed, client, server).await;
			let mut send = client.open_uni(Default::default()).await.unwrap();
			send.write_all(&b"leased"[..]).await.unwrap();
			let finished = send.finish();
			let mut recv = server.accept_uni().await.unwrap();
			// The FIN is acknowledged, so it has arrived and only the lease holds the end off.
			assert!(finished.await.unwrap().is_none());

			let waiter = Waiter::noop();
			let Poll::Ready(lease) = recv.poll_lease(&waiter, 6) else {
				panic!("acknowledged bytes are leasable");
			};
			let lease = lease.unwrap();
			assert!(lease.is_fin());
			drop(lease);
			assert!(recv.poll_closed(&Waiter::noop()).is_pending());

			let Poll::Ready(lease) = recv.poll_lease(&waiter, 6) else {
				panic!("restored bytes are leasable");
			};
			let mut lease = lease.unwrap();
			assert_eq!(lease.copy_to_bytes(6), &b"leased"[..]);
			lease.release();
			assert!(matches!(recv.poll_closed(&Waiter::noop()), Poll::Ready(Ok(()))));
		}
	}

	/// A datagram that names no session, or another one, is dropped rather than ending the session.
	#[tokio::test]
	async fn a_stray_datagram_is_dropped() {
		let (client, server, _endpoints) = pair().await;
		let (client, server) = sessions(true, client, server).await;
		// Session IDs are client bidi stream IDs, so 1 is never one; an empty datagram names none.
		for stray in [&[0x01, b'x'][..], &[][..]] {
			client.connection().send_datagram(stray, Default::default()).unwrap();
		}
		client.send_datagram(&b"ok"[..], Default::default()).unwrap();
		let datagram = kio::clock::timeout(Duration::from_secs(10), server.recv_datagram())
			.await
			.expect("no datagram arrived")
			.unwrap();
		assert_eq!(datagram, &b"ok"[..]);
	}

	/// Accepted headers buffered before the connection closed precede its terminal error.
	#[tokio::test]
	async fn buffered_stream_headers_precede_the_close() {
		let (client, server, _endpoints) = pair().await;
		let (client, server) = tokio::join!(
			Session::connect(client, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server).await.unwrap().ok().await },
		);
		let (client, server) = (client.unwrap(), server.unwrap());
		let mut uni = client.open_uni(Default::default()).await.unwrap();
		uni.write_all(&b"uni"[..]).await.unwrap();
		assert!(uni.finish().await.unwrap().is_none());
		let (mut bi, _recv) = client.open_bi(Default::default()).await.unwrap();
		bi.write_all(&b"bi"[..]).await.unwrap();
		assert!(bi.finish().await.unwrap().is_none());
		client.close(0, "done");
		server.closed().await;
		let mut uni = server.accept_uni().await.unwrap();
		assert_eq!(uni.read_to_end(3).await.unwrap(), b"uni");
		let (_send, mut bi) = server.accept_bi().await.unwrap();
		assert_eq!(bi.read_to_end(2).await.unwrap(), b"bi");
		assert!(server.accept_uni().await.is_err());
		assert!(server.accept_bi().await.is_err());
	}

	/// A close resets every stream the server sends on, stops every stream the peer sends on,
	/// and sends its capsule only once the peer reset them, since Chrome crashes on a capsule
	/// arriving under a write in flight (https://issues.chromium.org/issues/589817008). It classifies the streams nobody accepted
	/// yet itself, stopping the session's and sparing a QPACK stream and one still mid-header.
	#[tokio::test]
	async fn close_waits_for_the_peer_to_reset_its_streams() {
		let (client_conn, server_conn, _endpoints) = pair().await;
		let (client, server) = tokio::join!(
			Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		let (client, server) = (client.unwrap(), server.unwrap());
		// The connection's own streams, whose stop and reset the test sees directly: a session
		// stream ended with WT_SESSION_GONE waits for the capsule's reason instead. The server
		// accepts and holds one, as moq-net does, and none of the rest before the close.
		let web = client.web().unwrap();
		let (mut held, mut held_recv) = client.conn.open_bi(Default::default()).await.unwrap();
		held.write_all(web.header_bi.clone()).await.unwrap();
		let (mut held_writer, _held_reader) = server.accept_bi().await.unwrap();
		let mut uni = client.conn.open_uni(Default::default()).await.unwrap();
		uni.write_all(web.header_uni.clone()).await.unwrap();
		let (mut bi, mut bi_recv) = client.conn.open_bi(Default::default()).await.unwrap();
		bi.write_all(web.header_bi.clone()).await.unwrap();
		let mut qpack = client.conn.open_uni(Default::default()).await.unwrap();
		let mut header = Vec::new();
		StreamUni::QPACK_ENCODER.encode(&mut header);
		qpack.write_all(&header[..]).await.unwrap();
		// And one stalled mid-header, which may yet turn out to be QPACK: it is spared, and
		// holds neither the other streams' stops nor the capsule.
		let mut stalled = client.conn.open_uni(Default::default()).await.unwrap();
		stalled.write_all(&[0x40][..]).await.unwrap();
		for stream in [&uni, &bi, &qpack, &stalled] {
			kio::wait(|waiter| stream.poll_acked(waiter, stream.offset()))
				.await
				.unwrap();
		}

		// An accept parked as a session's reader keeps one, as moq-net does.
		let parked = server.clone();
		let _accepting = tokio::spawn(crate::runtime::boxed(async move {
			let mut held = Vec::new();
			while let Ok(recv) = parked.accept_uni().await {
				held.push(recv);
			}
		}));
		tokio::task::yield_now().await;
		server.close(2, "unauthorized");
		let gone = crate::quic::driver::VarInt::from_u64(super::super::error::WT_SESSION_GONE).unwrap();
		assert_eq!(uni.closed().await.unwrap(), Some(gone));
		assert_eq!(bi.closed().await.unwrap(), Some(gone));
		assert_eq!(held.closed().await.unwrap(), Some(gone));
		// The server's halves of the bidirectional streams are reset as well, ending the reads.
		assert_eq!(bi_recv.received_reset().await.unwrap(), Some(gone));
		assert_eq!(held_recv.received_reset().await.unwrap(), Some(gone));
		// Its writer learns the session closed instead of writing on.
		assert!(held_writer.write(&mut &b"late"[..]).await.is_err());
		assert!(client.close.get().is_none(), "the capsule arrived before the resets");
		// Any stop of these would have arrived with the three above. Checked on the peer rather
		// than by counting the server's STOP_SENDING frames, which includes loss probes' resends
		// whenever an ACK runs late.
		{
			use futures::FutureExt;
			let connect = web.connect_send.lock().unwrap();
			let connect = connect.as_ref().expect("CONNECT stream");
			for (what, stream) in [
				("control", web.settings.control()),
				("CONNECT", connect),
				("QPACK", &qpack),
				("mid-header", &stalled),
			] {
				assert!(
					stream.closed().now_or_never().is_none(),
					"the {what} stream was stopped"
				);
			}
		}

		uni.reset(gone);
		bi.reset(gone);
		held.reset(gone);
		let err = client.closed().await;
		assert!(
			matches!(err, Error::Closed(2, ref reason) if reason == "unauthorized"),
			"{err:?}"
		);
	}

	/// A socket that stays stalled cannot hold a close open: the connection closes at the
	/// deadline and the close task lets go of the HTTP/3 streams. The peer then sees a plain
	/// connection close instead of the capsule.
	#[tokio::test]
	async fn close_ends_at_the_deadline_on_a_stalled_socket() {
		// Real sockets, so the host clock: a watchdog the close beats never fires.
		kio::clock::host_time();
		let (client_conn, server_conn, _endpoints, gate) = gated_pair().await;
		let (_client, server) = tokio::join!(
			Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		let server = server.unwrap();
		let conn = server.conn.clone();
		let Mode::Web(web) = &server.mode else {
			panic!("an HTTP/3 session");
		};
		let settings = Arc::downgrade(web);
		gate.blocked.store(true, Ordering::SeqCst);
		server.close(2, "unauthorized");
		drop(server);
		gate.attempted.notified().await;
		kio::clock::timeout(Duration::from_secs(10), conn.closed())
			.await
			.expect("the close outlived its deadline");
		tokio::task::yield_now().await;
		assert_eq!(
			settings.strong_count(),
			0,
			"close task retained the HTTP/3 streams past the deadline"
		);
	}

	/// A peer that stops granting flow-control credit cannot hold a close open: the capsule write
	/// gives up at the deadline and the connection closes. The credit withheld is the CONNECT
	/// stream's, since a kuic peer evicts unread streams to free a stuck connection window.
	#[tokio::test]
	async fn close_ends_when_the_peer_withholds_credit() {
		use futures::FutureExt;

		let mut client_transport = crate::quic::driver::transport::Config::default();
		client_transport.limits.stream_receive_window = std::num::NonZeroU64::new(1024);
		let (client, server_conn, _endpoints, _gate) =
			gated_pair_with_transport(Default::default(), client_transport).await;
		// A raw peer that completes the handshake and then reads nothing, not even the CONNECT
		// stream, so the server's writes spend that stream's window for good.
		let (connected, server) = tokio::join!(
			async {
				let settings = Settings::connect(&client).await.unwrap();
				let connected = Connected::open(&client, url::Url::parse("https://localhost/").unwrap())
					.await
					.unwrap();
				(settings, connected)
			},
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		let server = server.unwrap();
		let conn = server.conn.clone();
		{
			let web = server.web().unwrap();
			let mut connect = web.connect_send.lock().unwrap();
			let connect = connect.as_mut().unwrap();
			// Filler the peer never reads, until the window is spent.
			let mut rest = Bytes::from(vec![0x21; 4 * 1024]);
			while rest.has_remaining()
				&& let Some(Ok(_)) = connect.write(&mut rest).now_or_never()
			{}
			assert!(rest.has_remaining(), "the window never ran out");
		}

		// Real sockets, so the host clock: a watchdog the close beats never fires.
		kio::clock::host_time();
		let start = kio::clock::now();
		server.close(2, "unauthorized");
		drop(server);
		kio::clock::timeout(Duration::from_secs(10), conn.closed())
			.await
			.expect("the close outlived its deadline");
		// The write gave up at the deadline rather than failing outright.
		assert!(start.elapsed() >= Duration::from_millis(100), "{:?}", start.elapsed());
		drop(connected);
	}

	fn assert_reset(err: Error) {
		assert!(
			matches!(
				&err,
				Error::Read(crate::quic::driver::recv::Error::Reset(code)) if code.into_inner() == 7
			),
			"{err:?}"
		);
	}

	/// A CONNECT stream cut off by the connection's close is ordinary teardown, not a warning.
	#[tokio::test]
	#[tracing_test::traced_test]
	async fn capsule_read_ends_quietly_with_connection() {
		use moq_net::transport::Error as _;

		let (client, server, _endpoints) = pair().await;

		// A zero-length reserved frame, so the server sees the stream without a capsule.
		let (mut send, _recv) = client.open_bi(Default::default()).await.unwrap();
		send.write_all(&[0x21, 0x00][..]).await.unwrap();
		let (_send, recv) = server.accept_bi().await.unwrap();

		let code = web_transport_proto::error_to_http3(42).try_into().unwrap();
		client.close(code, "done");
		let close = Arc::new(CloseReason::new(false));
		Session::run_recv(server, recv, close.clone()).await;
		assert_eq!(close.get().unwrap().session_error(), Some((42, "done".into())));
		assert!(!logs_contain("failed to read capsule"), "an ordinary close warned");
	}

	/// Run the server's CONNECT reader over a stream the client writes `prefix` to and then ends
	/// with `end`, returning the recorded close and the HTTP/3 code the client's connection got.
	async fn connect_stream_end(
		prefix: &'static [u8],
		end: impl FnOnce(crate::quic::driver::send::Stream),
	) -> (Error, u64) {
		let (client, server, _endpoints) = pair().await;
		let (mut send, _recv) = client.open_bi(Default::default()).await.unwrap();
		send.write_all(prefix).await.unwrap();
		let (_send, recv) = server.accept_bi().await.unwrap();
		end(send);

		let close = Arc::new(CloseReason::new(false));
		Session::run_recv(server, recv, close.clone()).await;
		let crate::quic::driver::connection::Error::ApplicationClosed(closed) = client.closed().await else {
			panic!("the server closed without an application code");
		};
		(close.get().unwrap(), closed.error_code.into_inner())
	}

	/// A CONNECT stream that ends mid-capsule is malformed: H3_MESSAGE_ERROR, not a clean close.
	#[tokio::test]
	#[tracing_test::traced_test]
	async fn capsule_read_truncated_is_a_message_error() {
		// A DATA frame that promises 5 bytes and carries 1.
		let (err, code) = connect_stream_end(&[0x00, 0x05, 0x01], |send| drop(send.finish())).await;
		assert!(matches!(err, Error::Http3 { code: 0x010e, .. }), "{err:?}");
		assert_eq!(code, 0x010e);
		assert!(
			logs_contain("failed to read capsule"),
			"a truncated capsule was not reported"
		);
	}

	/// A CONNECT stream finished without a capsule closes the session cleanly with code 0.
	#[tokio::test]
	async fn connect_fin_without_capsule_closes_cleanly() {
		let (err, code) = connect_stream_end(&[0x21, 0x00], |send| drop(send.finish())).await;
		assert!(
			matches!(err, Error::Closed(0, ref reason) if reason.is_empty()),
			"{err:?}"
		);
		assert_eq!(code, web_transport_proto::error_to_http3(0));
	}

	/// The peer's CONNECT reset keeps its code rather than being blamed on framing.
	#[tokio::test]
	async fn connect_reset_keeps_the_peer_code() {
		let reset = |code: u64| connect_stream_end(&[0x21, 0x00], move |send| send.reset(code.try_into().unwrap()));

		// H3_REQUEST_CANCELLED is a clean cancel, echoed as code 0 like a FIN.
		let (err, code) = reset(0x010c).await;
		assert!(
			matches!(err, Error::Closed(0, ref reason) if reason.is_empty()),
			"{err:?}"
		);
		assert_eq!(code, web_transport_proto::error_to_http3(0));

		// A WebTransport code decodes and is echoed.
		let wt7 = web_transport_proto::error_to_http3(7);
		let (err, code) = reset(wt7).await;
		assert!(
			matches!(err, Error::Closed(7, ref reason) if reason.is_empty()),
			"{err:?}"
		);
		assert_eq!(code, wt7);

		// Any other HTTP/3 code passes through as is.
		let (err, code) = reset(0x0102).await;
		assert!(
			matches!(err, Error::Http3 { code: 0x0102, ref reason } if reason.is_empty()),
			"{err:?}"
		);
		assert_eq!(code, 0x0102);
	}

	#[tokio::test]
	async fn webtransport_accepts_a_buffered_uni_after_the_peer_close() {
		let (client, server, _endpoints) = pair().await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		// WebTransport stream type, session ID 0, then the application payload.
		send.write_all(&[0x40, 0x54, 0x00, b'l', b'a', b's', b't'][..])
			.await
			.unwrap();
		let send = send.finish();
		assert!(send.closed().await.unwrap().is_none());
		client.close(0u32.into(), "done");
		server.closed().await;
		let mut accept = SessionAccept::new(server, SESSION, Arc::new(CloseReason::new(false)), Vec::new());
		let mut recv = kio::wait(|waiter| accept.poll_accept_uni(waiter))
			.await
			.expect("buffered uni precedes the close");
		assert_eq!(recv.read_to_end(64).await.unwrap(), b"last");
		assert!(kio::wait(|waiter| accept.poll_accept_uni(waiter)).await.is_err());
	}

	/// A uni stream reset before its header arrived reports the reset, not a foreign session.
	#[tokio::test]
	async fn uni_reset_before_header() {
		let (client, server, _endpoints) = pair().await;

		// The stream type alone, so the reset also cuts off the session ID.
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&[0x40, 0x54][..]).await.unwrap();
		send.reset(7u32.into());

		let recv = server.accept_uni().await.unwrap();
		let err = read_uni_header(recv).await.err().unwrap();
		assert_reset(err);
	}

	/// A bi stream reset before its header arrived reports the reset, not a foreign session.
	#[tokio::test]
	async fn bi_reset_before_header() {
		let (client, server, _endpoints) = pair().await;

		let (send, _recv) = client.open_bi(Default::default()).await.unwrap();
		send.reset(7u32.into());

		let (send, recv) = server.accept_bi().await.unwrap();
		let err = SessionAccept::decode_bi(send, recv, SESSION).await.err().unwrap();
		assert_reset(err);
	}

	/// A stream reset before any payload still delivers its header, so the peer attributes the
	/// reset to the session instead of dropping a stream it cannot place.
	#[tokio::test]
	async fn reset_delivers_header() {
		let (client_conn, server_conn, _endpoints) = pair().await;
		let (client, server) = tokio::join!(
			Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		let (client, server) = (client.unwrap(), server.unwrap());

		client.open_uni(Default::default()).await.unwrap().reset(7);
		let (send, _recv) = client.open_bi(Default::default()).await.unwrap();
		send.reset(8);

		let read = async {
			let mut uni = server.accept_uni().await.unwrap();
			let (_send, mut bi) = server.accept_bi().await.unwrap();
			(
				uni.read_chunk(usize::MAX).await.unwrap_err(),
				bi.read_chunk(usize::MAX).await.unwrap_err(),
			)
		};
		// Without the header the server never surfaces the streams, so bound the wait.
		let (uni, bi) = kio::clock::timeout(Duration::from_secs(10), read).await.unwrap();
		assert!(matches!(uni, crate::quic::web::recv::Error::Reset(7)), "{uni:?}");
		assert!(matches!(bi, crate::quic::web::recv::Error::Reset(8)), "{bi:?}");
	}

	/// A stream dropped before `finish` is reset with WebTransport code 0, still after its
	/// header, so the peer neither reads the truncated data as complete nor loses the reset.
	#[tokio::test]
	async fn drop_resets_after_header() {
		let (client_conn, server_conn, _endpoints) = pair().await;
		let (client, server) = tokio::join!(
			Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		let (client, server) = (client.unwrap(), server.unwrap());

		let mut uni = client.open_uni(Default::default()).await.unwrap();
		uni.write_all(&b"truncated"[..]).await.unwrap();
		drop(uni);
		let (mut send, mut client_bi) = client.open_bi(Default::default()).await.unwrap();
		send.write_all(&b"request"[..]).await.unwrap();
		drop(send.finish());

		let read = async {
			let mut uni = server.accept_uni().await.unwrap();
			// The accepted half carries no header of its own, but still needs the code mapped.
			let (send, mut bi) = server.accept_bi().await.unwrap();
			assert_eq!(bi.read_to_end(usize::MAX).await.unwrap(), b"request");
			drop(send);
			let uni = loop {
				match uni.read_chunk(usize::MAX).await {
					Ok(Some(_)) => {}
					res => break res,
				}
			};
			(uni, client_bi.read_chunk(usize::MAX).await)
		};
		// Without the header the server never surfaces the stream, so bound the wait.
		let (uni, bi) = kio::clock::timeout(Duration::from_secs(10), read).await.unwrap();
		assert!(matches!(uni, Err(crate::quic::web::recv::Error::Reset(0))), "{uni:?}");
		assert!(matches!(bi, Err(crate::quic::web::recv::Error::Reset(0))), "{bi:?}");
	}

	/// A stream dropped before its end is stopped with WebTransport code 0, not the driver's raw
	/// 0, which falls outside the HTTP/3 range and reaches the writer as an invalid stop.
	#[tokio::test]
	async fn drop_stops_with_mapped_code() {
		let (client_conn, server_conn, _endpoints) = pair().await;
		let (client, server) = tokio::join!(
			Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		let (client, server) = (client.unwrap(), server.unwrap());

		let mut uni = client.open_uni(Default::default()).await.unwrap();
		uni.write_all(&b"unread"[..]).await.unwrap();
		let (mut bi, _client_recv) = client.open_bi(Default::default()).await.unwrap();
		bi.write_all(&b"unread"[..]).await.unwrap();

		let mut recv = server.accept_uni().await.unwrap();
		recv.read_chunk(usize::MAX).await.unwrap();
		drop(recv);
		let (_server_send, mut recv) = server.accept_bi().await.unwrap();
		recv.read_chunk(usize::MAX).await.unwrap();
		drop(recv);

		let stopped = |mut send: SendStream| async move {
			// Ready writes can monopolize the runtime the driver needs to receive STOP_SENDING.
			assert_eq!(send.closed().await.unwrap(), Some(0));
			send.write(&mut &b"more"[..]).await.unwrap_err()
		};
		let (uni, bi) = kio::clock::timeout(Duration::from_secs(10), async {
			tokio::join!(stopped(uni), stopped(bi))
		})
		.await
		.unwrap();
		assert!(matches!(uni, crate::quic::web::send::Error::Stopped(0)), "{uni:?}");
		assert!(matches!(bi, crate::quic::web::send::Error::Stopped(0)), "{bi:?}");
	}

	/// Streams released after a close are reset and stopped with WT_SESSION_GONE, so the peer
	/// reads the close's code and reason from them, whether the reset or the capsule lands first.
	#[tokio::test]
	async fn streams_after_close_carry_the_close_reason() {
		let (client_conn, server_conn, _endpoints) = pair().await;
		let (client, server) = tokio::join!(
			Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		let (client, server) = (client.unwrap(), server.unwrap());

		let mut send = server.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"setup"[..]).await.unwrap();
		let mut client_send = client.open_uni(Default::default()).await.unwrap();
		client_send.write_all(&b"setup"[..]).await.unwrap();
		let mut recv = client.accept_uni().await.unwrap();
		let mut server_recv = server.accept_uni().await.unwrap();
		server_recv.read_chunk(usize::MAX).await.unwrap();

		server.close(21, "version");
		drop((send, server_recv));

		let read = async {
			let read = loop {
				match recv.read_chunk(usize::MAX).await {
					Ok(Some(_)) => {}
					res => break res,
				}
			};
			let write = loop {
				if let Err(err) = client_send.write(&mut &b"more"[..]).await {
					break err;
				}
			};
			(read, write)
		};
		let (read, write) = kio::clock::timeout(Duration::from_secs(10), read).await.unwrap();
		assert!(
			matches!(&read, Err(crate::quic::web::recv::Error::Session(Error::Closed(21, reason))) if reason == "version"),
			"{read:?}"
		);
		assert!(
			matches!(&write, crate::quic::web::send::Error::Session(Error::Closed(21, reason)) if reason == "version"),
			"{write:?}"
		);
	}

	/// A stream that names another session is dropped, and the session's own stream after it
	/// still arrives.
	#[tokio::test]
	async fn uni_other_session() {
		let (client, server, _endpoints) = pair().await;

		for header in [[0x40, 0x54, 0x04], [0x40, 0x54, 0x00]] {
			let mut send = client.open_uni(Default::default()).await.unwrap();
			send.write_all(&header[..]).await.unwrap();
			send.write_all(&header[2..]).await.unwrap();
			send.finish();
		}

		let mut accept = SessionAccept::new(server, SESSION, Arc::new(CloseReason::new(false)), Vec::new());
		let mut recv = kio::wait(|waiter| accept.poll_accept_uni(waiter)).await.unwrap();
		assert_eq!(recv.read_to_end(64).await.unwrap(), [0x00]);
	}

	/// Run the HTTP/3 handshake on both ends once `before` has opened the client's streams that
	/// precede its control stream.
	async fn handshake_after(
		before: impl AsyncFnOnce(&crate::quic::driver::connection::Connection) -> Vec<crate::quic::driver::send::Stream>,
	) -> (
		Session,
		Session,
		Vec<crate::quic::driver::send::Stream>,
		[crate::quic::driver::endpoint::Endpoint; 2],
	) {
		let (client_conn, server_conn, endpoints) = pair().await;
		let early = before(&client_conn).await;
		let (client, server) = tokio::join!(
			Session::connect(client_conn, url::Url::parse("https://localhost/").unwrap()),
			async { crate::quic::web::Request::accept(server_conn).await.unwrap().ok().await },
		);
		(client.unwrap(), server.unwrap(), early, endpoints)
	}

	/// A QPACK stream, or one of an unknown type, ahead of the control stream neither fails nor
	/// stalls the handshake, and the QPACK stream stays open.
	#[tokio::test]
	async fn handshake_takes_qpack_and_unknown_streams_first() {
		let (client, server, _early, _endpoints) = handshake_after(async |conn| {
			let mut streams = Vec::new();
			// A QPACK encoder stream, then a reserved (grease) type.
			for header in [&[0x02][..], &[0x21]] {
				let mut send = conn.open_uni(Default::default()).await.unwrap();
				send.write_all(header).await.unwrap();
				streams.push(send);
			}
			streams
		})
		.await;

		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&b"after"[..]).await.unwrap();
		drop(send.finish());
		let mut recv = server.accept_uni().await.unwrap();
		assert_eq!(recv.read_to_end(64).await.unwrap(), b"after");

		// Closing the QPACK stream would end the peer's HTTP/3 connection, so the session holds it.
		let accept = server.web().expect("an HTTP/3 session").accept.lock().unwrap();
		assert!(accept.qpack_encoder.is_some(), "the QPACK stream was dropped");
	}

	/// A stream that stalls partway through its header does not hold off the control stream
	/// behind it, and still reaches the session once the rest arrives.
	#[tokio::test]
	async fn handshake_passes_a_stalled_header() {
		let (_client, server, mut early, _endpoints) = handshake_after(async |conn| {
			let mut send = conn.open_uni(Default::default()).await.unwrap();
			// The first byte of the two-byte WebTransport stream type.
			send.write_all(&[0x40][..]).await.unwrap();
			vec![send]
		})
		.await;

		let mut send = early.remove(0);
		send.write_all(&[0x54, 0x00, b'l', b'a', b't', b'e'][..]).await.unwrap();
		send.finish();
		let mut recv = server.accept_uni().await.unwrap();
		assert_eq!(recv.read_to_end(64).await.unwrap(), b"late");
	}

	/// A WebTransport stream an eager client opens before its control stream reaches the session.
	#[tokio::test]
	async fn handshake_keeps_an_early_webtransport_stream() {
		let (_client, server, _early, _endpoints) = handshake_after(async |conn| {
			let mut send = conn.open_uni(Default::default()).await.unwrap();
			send.write_all(&[0x40, 0x54, 0x00, b'e', b'a', b'r', b'l', b'y'][..])
				.await
				.unwrap();
			// A finished stream delivers its data and FIN without its handle.
			send.finish();
			Vec::new()
		})
		.await;

		let mut recv = server.accept_uni().await.unwrap();
		assert_eq!(recv.read_to_end(64).await.unwrap(), b"early");
	}

	/// A peer that closes before sending its control stream fails the handshake rather than
	/// leaving it waiting.
	#[tokio::test]
	async fn handshake_ends_with_the_connection() {
		let (client, server, _endpoints) = pair().await;
		let mut send = client.open_uni(Default::default()).await.unwrap();
		send.write_all(&[0x02][..]).await.unwrap();
		client.close(0u32.into(), "done");
		assert!(crate::quic::web::Request::accept(server).await.is_err());
	}
}
