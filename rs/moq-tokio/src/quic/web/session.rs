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
	CloseReason, ConnectRequest, ConnectResponse, Connected, Error, Recorded, Settings, recv::Stream as RecvStream,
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
		crate::runtime::Spawner::current().spawn(crate::panic::isolate(Self::run_recv(conn2, connect.recv, close)));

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
			close.set(Recorded::Connection(close.map(reason.into())));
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
		if close.set(Recorded::Peer(err)) {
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
			self.close.set(Recorded::Connection(self.map_error(err)));
			return;
		}
		if self.web().is_none() {
			// Raw QUIC mode: no capsule needed. The connection decides which close stands,
			// including an endpoint close it has yet to take, so record the one it took.
			self.conn.close(code.into(), reason);
			if let Some(err) = self.conn.close_reason() {
				self.close.set(Recorded::Connection(self.map_error(err)));
			}
			return;
		}
		let err = Error::Connection(crate::quic::driver::connection::Error::LocallyClosed {
			code: code.into(),
			reason: reason.to_string(),
		});
		if !self.close.set(Recorded::Connection(err)) {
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
				crate::runtime::Spawner::current().spawn(crate::panic::isolate(async move {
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
		self.close
			.peer()
			.or_else(|| self.conn.close_reason().map(|e| self.map_error(e)))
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
		// run_recv wakes streams waiting on WT_SESSION_GONE before closing QUIC.
		// The ensuing QUIC close wakes anyone already parked here.
		if let Some(err) = self.close.peer() {
			return Poll::Ready(err);
		}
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
	// them. Again, this is just so they don't get closed until we drop the session. Boxed, so
	// a session whose peer opens neither keeps no room for them.
	qpack_encoder: Option<Box<crate::quic::driver::recv::Stream>>,
	qpack_decoder: Option<Box<crate::quic::driver::recv::Stream>>,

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

		let cx = &mut Context::from_waker(&self.uni_waker);

		loop {
			// Accept any new streams, decoding already-buffered headers inline to avoid
			// boxing a future and touching FuturesUnordered on every group stream.
			let (typ, session, recv) = if self.uni_end.is_none()
				&& let Poll::Ready(res) = self.uni_park.poll(cx, |waiter| self.conn.poll_accept_uni(waiter))
			{
				match res {
					Ok(mut recv) => match try_read_uni_header(&mut recv) {
						Some((typ, session)) => (typ, session, recv),
						None => {
							let id = recv.id();
							self.pending_uni
								.push(Classifying::new(id, Box::pin(read_uni_header(recv))));
							continue;
						}
					},
					Err(err) => {
						self.uni_end = Some(err.into());
						continue;
					}
				}
			} else if self.pending_uni.is_empty() {
				return self.uni_end.clone().map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
			} else {
				match self.pending_uni.poll_next_unpin(cx) {
					Poll::Ready(Some(Ok(res))) => res,
					Poll::Ready(Some(Err(err))) => {
						log_header_error(err, "unidirectional");
						continue;
					}
					Poll::Ready(None) => {
						return self.uni_end.clone().map_or(Poll::Pending, |err| Poll::Ready(Err(err)));
					}
					Poll::Pending => return Poll::Pending,
				}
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
					self.qpack_decoder = Some(Box::new(recv));
				}
				StreamUni::QPACK_ENCODER => {
					self.qpack_encoder = Some(Box::new(recv));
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
				&& let Poll::Ready(res) = self.bi_park.poll(cx, |waiter| self.conn.poll_accept_bi(waiter))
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

/// Decode a unidirectional stream's header inline if its bytes are already buffered in the
/// first chunk, consuming nothing on partial/reset/EOF so the async fallback handles it.
fn try_read_uni_header(recv: &mut crate::quic::driver::recv::Stream) -> Option<(StreamUni, Option<VarInt>)> {
	let Poll::Ready(Ok(mut lease)) = recv.poll_lease(&Waiter::noop(), 1) else {
		return None;
	};
	let mut slice = lease.chunk();
	let start = slice.len();
	let Ok(typ) = VarInt::decode(&mut slice).map(StreamUni) else {
		lease.release();
		return None;
	};
	let session = match typ {
		StreamUni::WEBTRANSPORT => match VarInt::decode(&mut slice) {
			Ok(id) => Some(id),
			Err(_) => {
				lease.release();
				return None;
			}
		},
		_ => None,
	};
	let consumed = start - slice.len();
	lease.advance(consumed);
	lease.release();
	Some((typ, session))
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
	fn peer_acks(&self) -> bool {
		true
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
mod test;
