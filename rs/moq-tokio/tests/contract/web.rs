//! What a WebTransport server owes a peer that drives HTTP/3 by hand: how it sorts the peer's
//! streams, answers a CONNECT, and ends a session.
//!
//! The peer is always a raw connection over moq-tokio's driver, so a backend with a driver of
//! its own is tested against another.

use std::{
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	task::Poll,
	time::Duration,
};

use bytes::{Buf, Bytes};
use futures_util::FutureExt;
use kio::Waiter;
use moq_net::transport::{
	CloseKind, Error as _,
	poll::{RecvStream, SendStream, Session},
};
use moq_tokio::quic::driver::{
	VarInt, client,
	connection::{self, Connection},
	endpoint, recv, send,
};
use web_transport_proto::{Capsule, ConnectResponse, Frame, Settings};

use super::{CODE, Limits, PROTOCOL, REASON, accept_uni, leased, now, read_all, within};

/// More streams than one poll sorts.
const MANY: usize = 96;
/// The most a poll sorts before it yields.
const SORT_BUDGET: usize = 32;
/// Room for `MANY` streams several times over.
pub const CROWDED: Limits = Limits {
	window: None,
	stream_window: None,
	streams: Some(4 * MANY as u64),
};
/// A connection window the peer's critical streams could spend.
pub const TIGHT: Limits = Limits::window(16 * 1024, None);

/// The code that ends a stream because its session is gone.
const GONE: VarInt = VarInt::from_u32(0x170d7b68);
/// How long a session waits for the peer's reason after `GONE`.
const GRACE: Duration = Duration::from_secs(2);

/// The header in front of a stream of the session on CONNECT stream 0, and of another one.
const OWN: &[u8] = &[0x40, 0x54, 0x00];
const OTHER: &[u8] = &[0x40, 0x54, 0x04];
const OWN_BI: &[u8] = &[0x40, 0x41, 0x00];
/// The types of the QPACK streams, and one reserved for no use.
const QPACK_ENCODER: &[u8] = &[0x02];
const QPACK_DECODER: &[u8] = &[0x03];
const UNKNOWN: &[u8] = &[0x21];

/// A backend's WebTransport server.
pub trait Server {
	type Conn: Clone;
	type Request;
	type Session: Session + Clone;

	/// The next connection, its QUIC handshake complete.
	async fn accept(&self) -> Self::Conn;
	/// Take the CONNECT request.
	fn handshake(conn: Self::Conn) -> impl Future<Output = Result<Self::Request, String>>;
	/// Accept the session, naming `protocol` if any.
	async fn respond(request: Self::Request, protocol: Option<&str>) -> Result<Self::Session, String>;
	/// Refuse it.
	async fn reject(request: Self::Request, status: http::StatusCode) -> Result<(), String>;
	/// Close the connection under a session.
	fn close(session: &Self::Session, code: u64, reason: &str);
	/// How many streams the session evicted to free its window.
	fn evicted(session: &Self::Session) -> u64;
}

/// A server and the raw endpoint that dials it.
pub struct Dial<S> {
	pub server: S,
	pub addr: std::net::SocketAddr,
	pub endpoint: endpoint::Endpoint,
	pub config: client::Config,
}

impl<S: Server> Dial<S> {
	/// A fresh connection, as the peer and the server each hold it.
	pub async fn connect(&self) -> (Connection, S::Conn) {
		let connecting = self.endpoint.connect(&self.config, self.addr, "localhost").unwrap();
		let (conn, accepted) = futures_util::future::join(connecting, self.server.accept()).await;
		(conn.unwrap(), accepted)
	}

	/// A session, with the peer's end driven by hand.
	async fn session(&self) -> (Peer, S::Session) {
		let (conn, accepted) = within("a connection", self.connect()).await;
		let peer = Peer::new(conn).await;
		(peer, serve::<S>(accepted).await)
	}
}

/// Generate one test per case, each given the `CROWDED` limits unless it names others.
macro_rules! web_contract {
	($run:path) => {
		web_contract!(@ $run:
			a_dial_without_a_shared_protocol_is_refused,
			the_handshake_takes_other_streams_first,
			the_handshake_passes_a_stalled_header,
			the_handshake_keeps_only_streams_holding_credit,
			the_handshake_ends_with_the_connection,
			a_rejection_reaches_the_peer,
			a_rejection_refuses_non_error_statuses,
			accepts_yield_between_skipped_arrivals,
			stray_datagrams_are_dropped,
			critical_streams_never_hold_the_window(TIGHT),
			a_close_waits_for_the_peer_to_reset_its_streams,
			a_close_sorts_past_a_yield,
			a_close_outlives_its_session,
			a_pipelined_capsule_closes_the_session,
			a_connection_close_keeps_its_reason,
			the_connect_stream_ends_the_session,
			a_broken_connect_stream_is_not_a_clean_close,
			a_gone_session_ends_after_the_grace,
			a_gone_session_waits_out_the_peers_grace,
			a_gone_session_leaves_a_local_close_alone,
		);
	};
	(@ $run:path: $($case:ident $(($limits:ident))?),* $(,)?) => {
		$(#[test]
		fn $case() {
			let [.., limits] = [crate::contract::web::CROWDED, $(crate::contract::web::$limits)?];
			$run(limits, crate::contract::web::$case);
		})*
	};
}

/// A raw QUIC peer with its half of the HTTP/3 handshake sent.
pub struct Peer {
	pub conn: Connection,
	control: send::Stream,
	connect: (send::Stream, recv::Stream),
}

/// The peer's SETTINGS, with the control stream's type in front.
pub fn settings() -> Vec<u8> {
	let mut settings = Settings::default();
	settings.enable_webtransport(1);
	let mut bytes = Vec::new();
	settings.encode(&mut bytes);
	bytes
}

fn connect_request() -> Vec<u8> {
	let url: url::Url = "https://localhost/room?token=abc".parse().unwrap();
	let request = web_transport_proto::ConnectRequest::new(url).with_protocol(PROTOCOL);
	let mut bytes = Vec::new();
	request.encode(&mut bytes).unwrap();
	bytes
}

/// A DATA frame carrying `payload`.
fn data(payload: &[u8]) -> Vec<u8> {
	let mut bytes = Vec::new();
	Frame::DATA.encode(&mut bytes);
	web_transport_proto::VarInt::from_u64(payload.len() as u64)
		.unwrap()
		.encode(&mut bytes);
	bytes.extend_from_slice(payload);
	bytes
}

fn close_capsule(code: u32, reason: &str) -> Vec<u8> {
	let mut capsule = Vec::new();
	let reason = reason.to_string();
	Capsule::CloseWebTransportSession { code, reason }.encode(&mut capsule);
	data(&capsule)
}

impl Peer {
	pub async fn new(conn: Connection) -> Self {
		let control = open(&conn, &settings()).await;
		let mut connect = conn.open_bi(Default::default()).await.unwrap();
		connect.0.write_all(&connect_request()[..]).await.unwrap();
		Self { conn, control, connect }
	}

	/// Read the answer to the CONNECT, returning it with whatever arrived behind it.
	async fn response(&mut self) -> (ConnectResponse, Vec<u8>) {
		let mut bytes = Vec::new();
		loop {
			let mut rest = bytes.as_slice();
			match ConnectResponse::decode(&mut rest) {
				Ok(response) => {
					let rest = rest.to_vec();
					return (response, rest);
				}
				Err(web_transport_proto::ConnectError::UnexpectedEnd) => {}
				Err(err) => panic!("bad CONNECT response: {err}"),
			}
			read_more(&mut self.connect.1, &mut bytes).await;
		}
	}

	/// Read the close capsule, of which `bytes` already arrived.
	async fn capsule(&mut self, mut bytes: Vec<u8>) -> (u32, String) {
		loop {
			let mut rest = bytes.as_slice();
			if let Ok((frame, mut payload)) = Frame::read(&mut rest) {
				assert_eq!(frame, Frame::DATA, "only DATA carries capsules");
				let Capsule::CloseWebTransportSession { code, reason } = Capsule::decode(&mut payload).unwrap() else {
					panic!("another capsule arrived first");
				};
				assert!(!payload.has_remaining(), "one capsule");
				return (code, reason);
			}
			read_more(&mut self.connect.1, &mut bytes).await;
		}
	}
}

/// Accept the session on `conn`.
pub async fn serve<S: Server>(conn: S::Conn) -> S::Session {
	let request = within("the CONNECT", S::handshake(conn)).await.unwrap();
	S::respond(request, Some(PROTOCOL)).await.unwrap()
}

/// Open a raw unidirectional stream carrying `bytes`.
async fn open(conn: &Connection, bytes: &[u8]) -> send::Stream {
	let mut send = conn.open_uni(Default::default()).await.unwrap();
	send.write_all(bytes).await.unwrap();
	send
}

/// Append whatever arrives next, failing on the stream's end.
async fn read_more(recv: &mut recv::Stream, bytes: &mut Vec<u8>) {
	let chunk = within("the CONNECT stream", recv.read_chunk(usize::MAX)).await;
	bytes.extend_from_slice(&chunk.unwrap().expect("the stream ended early"));
}

/// Wait until the server received everything sent so far, which an acknowledged stream of an
/// unknown type written last shows: neither loopback nor the simulated path reorders.
pub async fn settle(conn: &Connection) {
	let last = open(conn, UNKNOWN).await.finish();
	within("an ACK", last.closed()).await.unwrap();
}

/// Whether the peer left `send` alone.
fn open_still(send: &send::Stream) -> bool {
	now(|waiter| send.poll_closed(waiter)).is_pending()
}

/// The HTTP/3 code a server closed `conn` with.
async fn closed_with(conn: &Connection) -> u64 {
	match within("the connection to close", conn.closed()).await {
		connection::Error::ApplicationClosed(close) => close.error_code.into_inner(),
		err => panic!("the server closed without an application code: {err:?}"),
	}
}

struct Woken(AtomicBool);

impl std::task::Wake for Woken {
	fn wake(self: Arc<Self>) {
		self.0.store(true, Ordering::SeqCst);
	}
}

/// Poll until ready, returning how many polls yielded first. Each must have woken its waiter,
/// since nothing else would.
fn count_yields<T>(mut poll: impl FnMut(&Waiter) -> Poll<T>) -> (usize, T) {
	let mut yields = 0;
	loop {
		let woken = Arc::new(Woken(AtomicBool::new(false)));
		if let Poll::Ready(value) = poll(&Waiter::new(woken.clone().into())) {
			return (yields, value);
		}
		assert!(woken.0.load(Ordering::SeqCst), "pending without a wake");
		yields += 1;
	}
}

/// A dial offering no protocol the server speaks fails in the handshake with TLS's
/// `no_application_protocol`, never reaching the application, and the server serves the next.
pub async fn a_dial_without_a_shared_protocol_is_refused<S: Server>(dial: Dial<S>) {
	let mut tls = moq_tokio::tls::Connect::default();
	tls.trust = moq_tokio::tls::Trust::Insecure;
	let mut tls = tls.build().unwrap();
	tls.alpn_protocols = vec![b"unknown".to_vec()];
	let config = client::Config::new(Arc::new(tls));
	let connecting = dial.endpoint.connect(&config, dial.addr, "localhost").unwrap();
	let refused = tokio::select! {
		refused = within("the refusal", connecting) => refused.map(drop),
		_ = dial.server.accept() => panic!("the server accepted an unknown protocol"),
	};
	assert!(
		matches!(&refused, Err(connection::Error::ConnectionClosed(close)) if close.error_code == kuic::TransportErrorCode::crypto(0x78)),
		"{refused:?}"
	);
	within("a connection", dial.connect()).await;
}

/// QPACK streams, one of an unknown type, and an eager client's own ahead of the control stream
/// neither fail nor stall the handshake, and the session keeps what it must.
pub async fn the_handshake_takes_other_streams_first<S: Server>(dial: Dial<S>) {
	let (conn, accepted) = dial.connect().await;
	let qpack = open(&conn, QPACK_ENCODER).await;
	let _unknown = open(&conn, UNKNOWN).await;
	open(&conn, &[OWN, b"early"].concat()).await.finish();
	let _peer = Peer::new(conn).await;
	let session = serve::<S>(accepted).await;
	assert_eq!(read_all(&mut accept_uni(&session).await).await.unwrap(), b"early");
	assert!(open_still(&qpack), "closing a QPACK stream ends the peer's connection");
}

/// A stream that stalls partway through its header does not hold off the control stream behind
/// it, and still reaches the session once the rest arrives.
pub async fn the_handshake_passes_a_stalled_header<S: Server>(dial: Dial<S>) {
	let (conn, accepted) = dial.connect().await;
	let mut stalled = open(&conn, &OWN[..1]).await;
	let _peer = Peer::new(conn).await;
	let session = serve::<S>(accepted).await;
	stalled.write_all(&OWN[1..]).await.unwrap();
	stalled.write_all(&b"late"[..]).await.unwrap();
	stalled.finish();
	assert_eq!(read_all(&mut accept_uni(&session).await).await.unwrap(), b"late");
}

/// Ahead of SETTINGS, one poll sorts a bounded number of streams, and a stream is kept only while
/// it still holds its credit.
pub async fn the_handshake_keeps_only_streams_holding_credit<S: Server>(dial: Dial<S>) {
	let (conn, accepted) = dial.connect().await;
	for header in [OWN, UNKNOWN, &[]] {
		for _ in 0..MANY / 3 {
			open(&conn, header).await.finish();
		}
	}
	open(&conn, &[OWN, b"x"].concat()).await.finish();
	let peer = Peer::new(conn).await;
	settle(&peer.conn).await;

	let mut handshake = Box::pin(S::handshake(accepted));
	let (yields, request) = count_yields(|waiter| waiter.poll_future(handshake.as_mut()));
	assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");
	let session = S::respond(request.unwrap(), None).await.unwrap();
	assert_eq!(read_all(&mut accept_uni(&session).await).await.unwrap(), b"x");
	assert!(now(|waiter| session.poll_accept_uni(waiter)).is_pending());
}

/// A peer that closes before its SETTINGS fails the handshake rather than leaving it waiting.
pub async fn the_handshake_ends_with_the_connection<S: Server>(dial: Dial<S>) {
	let (conn, accepted) = dial.connect().await;
	let _qpack = open(&conn, QPACK_ENCODER).await;
	let (request, ()) = futures_util::future::join(within("the handshake", S::handshake(accepted)), async {
		conn.close(0u32.into(), "done");
	})
	.await;
	assert!(request.is_err());
}

/// A refusal reaches the peer as its status, with the critical streams open underneath it:
/// closing one is a connection error that would hide the answer.
pub async fn a_rejection_reaches_the_peer<S: Server>(dial: Dial<S>) {
	let (conn, accepted) = dial.connect().await;
	let mut peer = Peer::new(conn).await;
	let request = within("the CONNECT", S::handshake(accepted)).await.unwrap();
	let reject = within("the refusal", S::reject(request, http::StatusCode::NOT_FOUND));
	let read = async {
		let (response, _) = peer.response().await;
		peer.conn.close(0u32.into(), "refused");
		response
	};
	let (rejected, response) = futures_util::future::join(reject, read).await;
	rejected.unwrap();
	assert_eq!(response.status, http::StatusCode::NOT_FOUND);
}

/// Refusing with a success, an interim answer, or what is no error at all fails before writing.
pub async fn a_rejection_refuses_non_error_statuses<S: Server>(dial: Dial<S>) {
	// 600 is a valid HTTP status, but no error.
	for status in [100, 200, 204, 302, 600] {
		let (conn, accepted) = dial.connect().await;
		let _peer = Peer::new(conn).await;
		let request = within("the CONNECT", S::handshake(accepted)).await.unwrap();
		let rejected = S::reject(request, http::StatusCode::from_u16(status).unwrap()).now_or_never();
		assert!(matches!(rejected, Some(Err(_))), "{status}: {rejected:?}");
	}
}

/// Accepts and datagram receives skip a bounded number of arrivals per poll, then still find the
/// session's own.
pub async fn accepts_yield_between_skipped_arrivals<S: Server>(dial: Dial<S>) {
	let (peer, session) = dial.session().await;
	// Another session's streams, those of an unknown type, and those with no header at all.
	for skipped in [OTHER, UNKNOWN, &[]] {
		for _ in 0..MANY {
			open(&peer.conn, skipped).await.finish();
		}
		open(&peer.conn, &[OWN, b"x"].concat()).await.finish();
		settle(&peer.conn).await;
		let (yields, recv) = count_yields(|waiter| session.poll_accept_uni(waiter));
		assert_eq!(read_all(&mut recv.unwrap()).await.unwrap(), b"x");
		assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");
	}

	let mut held = Vec::new();
	for header in std::iter::repeat_n(UNKNOWN, MANY).chain([OWN_BI]) {
		let (mut send, recv) = peer.conn.open_bi(Default::default()).await.unwrap();
		send.write_all(header).await.unwrap();
		held.push((send, recv));
	}
	settle(&peer.conn).await;
	let (yields, stream) = count_yields(|waiter| session.poll_accept_bi(waiter));
	stream.unwrap();
	assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");

	for _ in 0..MANY {
		peer.conn.send_datagram(&[0x01][..], Default::default()).unwrap();
	}
	peer.conn.send_datagram(&b"\0ok"[..], Default::default()).unwrap();
	settle(&peer.conn).await;
	let (yields, datagram) = count_yields(|waiter| session.poll_recv_datagram(waiter));
	assert_eq!(datagram.unwrap(), &b"ok"[..]);
	assert!(yields >= MANY / SORT_BUDGET, "{yields} yields");
}

/// A datagram that names no session, or another one, is dropped rather than ending the session.
pub async fn stray_datagrams_are_dropped<S: Server>(dial: Dial<S>) {
	let (peer, session) = dial.session().await;
	// Session IDs are client bidi stream IDs, so 1 is never one; an empty datagram names none.
	for datagram in [&[0x01, b'x'][..], &[], b"\0ok"] {
		peer.conn.send_datagram(datagram, Default::default()).unwrap();
	}
	let datagram = within("the datagram", session.recv_datagram()).await.unwrap();
	assert_eq!(datagram, &b"ok"[..]);
	session
		.send_datagram_buf(&mut (&b"ba"[..]).chain(Bytes::from_static(b"ck")), Default::default())
		.unwrap();
	let datagram = within("the answer", peer.conn.recv_datagram()).await.unwrap();
	assert_eq!(datagram, &b"\0back"[..]);
}

/// What the peer sends on the HTTP/3 critical streams never holds the connection window, however
/// much that is, nor keeps a stuck one from evicting the least urgent stream. They stay open,
/// since stopping one would end the connection.
pub async fn critical_streams_never_hold_the_window<S: Server>(dial: Dial<S>) {
	const WINDOW: usize = 16 * 1024;
	const UNIT: usize = 12 * 1024;
	let (mut peer, session) = dial.session().await;
	let mut encoder = open(&peer.conn, QPACK_ENCODER).await;
	let mut decoder = open(&peer.conn, QPACK_DECODER).await;

	// Each takes several windows, so the writes end only as their credit comes back.
	let flood = vec![0; 4 * WINDOW];
	for stream in [&mut encoder, &mut decoder, &mut peer.control] {
		let mut flooded = std::pin::pin!(async {
			stream.write_all(&flood[..]).await.unwrap();
			settle(&peer.conn).await;
		});
		let flooded = kio::wait(|waiter| {
			assert!(session.poll_accept_uni(waiter).is_pending());
			waiter.poll_future(flooded.as_mut())
		});
		within("the flood", flooded).await;
	}
	assert_eq!(S::evicted(&session), 0);

	// Two units arrive in part, and neither has room for the rest.
	let unit = [OWN, &[b'x'; UNIT]].concat();
	let _low = open(&peer.conn, &unit[..UNIT / 2]).await;
	let mut low = accept_uni(&session).await;
	low.set_priority(0);
	let reading = async {
		let mut high = accept_uni(&session).await;
		high.set_priority(1);
		futures_util::future::join(leased(&mut low, UNIT), leased(&mut high, UNIT)).await
	};
	let (_high, (low, high)) = futures_util::future::join(open(&peer.conn, &unit), reading).await;
	let low = low.unwrap_err();
	assert_eq!(low.close_kind(), CloseKind::Evicted, "{low:?}");
	assert_eq!(high.unwrap().0, UNIT);
	for stream in [&encoder, &decoder, &peer.control] {
		assert!(open_still(stream), "a critical stream was stopped");
	}
}

/// A close resets every stream the server sends on, stops every stream the peer sends on, and
/// writes its capsule only once the peer reset them, since Chrome crashes on a capsule arriving
/// under a write in flight (https://issues.chromium.org/issues/589817008). It classifies the
/// streams nobody accepted itself, so the control, QPACK, and CONNECT streams stay open, and so
/// does one still mid-header, which may yet turn out to be QPACK.
pub async fn a_close_waits_for_the_peer_to_reset_its_streams<S: Server>(dial: Dial<S>) {
	let (mut peer, session) = dial.session().await;
	let (response, rest) = peer.response().await;
	assert_eq!(response.status, http::StatusCode::OK);
	assert!(rest.is_empty());

	let qpack = open(&peer.conn, QPACK_ENCODER).await;
	let (mut held, mut held_recv) = peer.conn.open_bi(Default::default()).await.unwrap();
	held.write_all(OWN_BI).await.unwrap();
	let _held = within("the bidi stream", session.accept_bi()).await.unwrap();
	let (mut bi, mut bi_recv) = peer.conn.open_bi(Default::default()).await.unwrap();
	bi.write_all(OWN_BI).await.unwrap();
	let uni = open(&peer.conn, OWN).await;
	let stalled = open(&peer.conn, &OWN[..1]).await;
	settle(&peer.conn).await;

	session.close(CODE, REASON);
	for stream in [&uni, &bi, &held] {
		assert_eq!(within("the stop", stream.closed()).await.unwrap(), Some(GONE));
	}
	// The server's halves are reset as well, ending the reads.
	for recv in [&mut bi_recv, &mut held_recv] {
		assert_eq!(within("the reset", recv.received_reset()).await.unwrap(), Some(GONE));
	}
	let early = peer.connect.1.read_chunk(1).now_or_never();
	assert!(early.is_none(), "the capsule arrived before the resets: {early:?}");

	for stream in [uni, bi, held] {
		stream.reset(GONE);
	}
	let capsule = within("the capsule", peer.capsule(Vec::new())).await;
	assert_eq!(capsule, (CODE, REASON.to_string()));
	// Any stop of these would have been sent with those above, long before the capsule.
	for (what, stream) in [
		("control", &peer.control),
		("CONNECT", &peer.connect.0),
		("QPACK", &qpack),
		("mid-header", &stalled),
	] {
		assert!(open_still(stream), "the {what} stream was stopped");
	}
}

/// A close sorts every arrival before it ends any stream, however many polls that takes, so none
/// of the session's is spared as mid-header.
pub async fn a_close_sorts_past_a_yield<S: Server>(dial: Dial<S>) {
	let (peer, session) = dial.session().await;
	let qpack = open(&peer.conn, QPACK_ENCODER).await;
	let mut own = Vec::new();
	for _ in 0..MANY {
		own.push(open(&peer.conn, &OWN[..1]).await);
	}
	settle(&peer.conn).await;
	// Accept them all mid-header, then let every header complete: first more than a poll's worth
	// that end naming another session, leaving nothing to wait for, then the session's own.
	for _ in 0..MANY {
		assert!(now(|waiter| session.poll_accept_uni(waiter)).is_pending());
	}
	for mut other in own.drain(..MANY - 8) {
		other.write_all(&OTHER[1..]).await.unwrap();
		other.finish();
	}
	for send in &mut own {
		send.write_all(&OWN[1..]).await.unwrap();
	}
	settle(&peer.conn).await;

	session.close(CODE, REASON);
	for send in own {
		assert_eq!(within("the stop", send.closed()).await.unwrap(), Some(GONE));
		send.reset(GONE);
	}
	for (what, stream) in [("QPACK", &qpack), ("control", &peer.control)] {
		assert!(open_still(stream), "the {what} stream was stopped");
	}
}

/// A close outlives the caller's last handle, dropped right after it.
pub async fn a_close_outlives_its_session<S: Server>(dial: Dial<S>) {
	let capsule = ended_by(&dial, |session| session.close(CODE, REASON)).await;
	assert_eq!(capsule, (CODE, REASON.to_string()));
}

/// The close capsule the peer reads once `end` lets go of the last handle, with the server's
/// control stream open underneath it: a browser reports that stream's end in place of the code
/// and reason.
pub async fn ended_by<S: Server>(dial: &Dial<S>, end: impl FnOnce(S::Session)) -> (u32, String) {
	let (mut peer, session) = dial.session().await;
	let (_, rest) = peer.response().await;
	let mut control = within("the control stream", peer.conn.accept_uni()).await.unwrap();
	let mut received = Vec::new();
	while Settings::decode(&mut received.as_slice()).is_err() {
		read_more(&mut control, &mut received).await;
	}

	end(session);
	let capsule = within("the capsule", peer.capsule(rest)).await;
	// Anything sent before the capsule has been processed by now.
	let end = control.read_chunk(1).now_or_never();
	assert!(end.is_none(), "the control stream ended under the capsule: {end:?}");
	capsule
}

/// A close capsule written in the same burst as the CONNECT, before any answer, still closes the
/// session with its code.
pub async fn a_pipelined_capsule_closes_the_session<S: Server>(dial: Dial<S>) {
	let (conn, accepted) = dial.connect().await;
	let mut peer = Peer::new(conn).await;
	peer.connect
		.0
		.write_all(&close_capsule(CODE, REASON)[..])
		.await
		.unwrap();
	settle(&peer.conn).await;
	let session = serve::<S>(accepted).await;
	let err = within("the pipelined close", session.closed()).await;
	assert_eq!(err.session_error(), Some((CODE, REASON.to_string())), "{err:?}");
}

/// A connection closed without a capsule, by either end, reports its own reason, not a clean end.
pub async fn a_connection_close_keeps_its_reason<S: Server>(dial: Dial<S>) {
	let (peer, session) = dial.session().await;
	let code = web_transport_proto::error_to_http3(CODE);
	peer.conn.close(code.try_into().unwrap(), REASON);
	let err = within("the session", session.closed()).await;
	assert_eq!(err.session_error(), Some((CODE, REASON.to_string())), "{err:?}");
	S::close(&session, 0, "late");
	let err = within("the session", session.closed()).await;
	assert_eq!(err.session_error(), Some((CODE, REASON.to_string())), "{err:?}");
}

/// How a peer lets go of its CONNECT stream.
#[derive(Clone, Copy, Debug)]
enum End {
	Open,
	Fin,
	Reset(u64),
}

impl End {
	/// End `send` this way, returning it if it stays open.
	fn apply(self, send: send::Stream) -> Option<send::Stream> {
		match self {
			End::Open => return Some(send),
			End::Fin => drop(send.finish()),
			End::Reset(code) => send.reset(code.try_into().unwrap()),
		}
		None
	}
}

/// Every end of the CONNECT stream closes the session, and gives the peer's connection the
/// matching code: a FIN or a cancel is clean, and a capsule settles it with the stream still open.
pub async fn the_connect_stream_ends_the_session<S: Server>(dial: Dial<S>) {
	const CANCELLED: u64 = 0x010c;
	// A zero-length frame of a reserved type, so the server sees the stream without a capsule.
	let empty = &[0x21, 0x00][..];
	for (bytes, end, code) in [
		(empty, End::Fin, 0),
		(empty, End::Reset(CANCELLED), 0),
		(&close_capsule(7, "")[..], End::Open, 7),
	] {
		let (peer, session) = dial.session().await;
		let (mut send, _recv) = peer.connect;
		send.write_all(bytes).await.unwrap();
		// Held open to the end, except as `end` says.
		let _send = end.apply(send);
		let err = within("the session", session.closed()).await;
		assert_eq!(err.session_error(), Some((code, String::new())), "{end:?}: {err:?}");
		let expected = web_transport_proto::error_to_http3(code);
		assert_eq!(closed_with(&peer.conn).await, expected, "{end:?}");
	}
}

/// A peer that failed is not one that left: a CONNECT stream reset keeps its code, and capsules
/// that end early or do not parse are an `H3_MESSAGE_ERROR`, for both ends.
pub async fn a_broken_connect_stream_is_not_a_clean_close<S: Server>(dial: Dial<S>) {
	const INTERNAL_ERROR: u64 = 0x0102;
	const MESSAGE_ERROR: u64 = 0x010e;
	let mapped = web_transport_proto::error_to_http3(7);
	let capsule = close_capsule(CODE, REASON);
	// A close capsule with a reason that is no UTF-8, and one too short for its code.
	let garbled = data(&[0x68, 0x43, 0x05, 0, 0, 0, 0, 0xff]);
	let short = data(&[0x68, 0x43, 0x03, 0, 0, 0]);
	for (bytes, end, code, session) in [
		// The peer's own code, which it may also have picked from the application's space.
		(&[0x21, 0x00][..], End::Reset(mapped), mapped, Some((7, String::new()))),
		(&[0x21, 0x00], End::Reset(INTERNAL_ERROR), INTERNAL_ERROR, None),
		(&capsule[..5], End::Reset(INTERNAL_ERROR), INTERNAL_ERROR, None),
		// Cut inside the DATA frame, its header, and the capsule it carries whole.
		(&capsule[..capsule.len() - 1], End::Fin, MESSAGE_ERROR, None),
		(&capsule[..1], End::Fin, MESSAGE_ERROR, None),
		(&data(&[0x68, 0x43, 0x08, 0]), End::Fin, MESSAGE_ERROR, None),
		(&short, End::Open, MESSAGE_ERROR, None),
		(&garbled, End::Open, MESSAGE_ERROR, None),
	] {
		let case = format!("{bytes:x?} {end:?}");
		let (peer, server) = dial.session().await;
		let (mut send, _recv) = peer.connect;
		send.write_all(bytes).await.unwrap();
		let _send = end.apply(send);
		let err = within("the session", server.closed()).await;
		assert_eq!(err.session_error(), session, "{case}: {err:?}");
		assert_eq!(closed_with(&peer.conn).await, code, "{case}");
	}
}

/// A stream ended with `GONE` means the peer closed the session: no further stream is accepted,
/// and without a reason within the grace the session ends, along with every wait.
pub async fn a_gone_session_ends_after_the_grace<S: Server>(dial: Dial<S>) {
	// One dial at a time, since the server accepts in arrival order.
	let (reset, stopped) = (dial.session().await, dial.session().await);
	// The code reaches the reader as a reset, and the writer as a stop.
	futures_util::future::join(gone::<S>(reset, false), gone::<S>(stopped, true)).await;
}

async fn gone<S: Server>((peer, session): (Peer, S::Session), stop: bool) {
	let (mut send, recv) = peer.conn.open_bi(Default::default()).await.unwrap();
	send.write_all(OWN_BI).await.unwrap();
	let (server_send, mut server_recv) = within("the stream", session.accept_bi()).await.unwrap();
	let start = kio::clock::now();
	// Kept, since dropping either half would end it with another code.
	let _held = match stop {
		true => (Some(send), recv.stop(GONE)).0,
		false => {
			send.reset(GONE);
			None
		}
	};
	// Meeting the end is what tells the session.
	let ended = async {
		match stop {
			true => server_send.closed().await.unwrap_err().session_error(),
			false => server_recv.read_chunk(1).await.unwrap_err().session_error(),
		}
	};
	let later = async {
		kio::clock::sleep(GRACE / 20).await;
		let _uni = open(&peer.conn, &[OWN, b"x"].concat()).await;
		settle(&peer.conn).await;
		let uni = now(|waiter| session.poll_accept_uni(waiter)).map(|uni| uni.map(drop));
		assert!(uni.is_pending(), "stop={stop}: {uni:?}");
		assert!(now(|waiter| session.poll_accept_bi(waiter)).is_pending());
		// Parked across the end, which wakes it to drain what arrived.
		accept_uni(&session).await;
		within("the session", session.closed()).await
	};
	let (ended, closed) = futures_util::future::join(within("the stream", ended), later).await;
	assert!(matches!(ended, Some((0, _))), "{ended:?}");
	assert!(matches!(closed.session_error(), Some((0, _))), "{closed:?}");
	assert!(start.elapsed() >= GRACE);
}

/// A closing peer may hold its capsule for a whole grace of its own, waiting on our streams, so
/// the reason still counts after that long.
pub async fn a_gone_session_waits_out_the_peers_grace<S: Server>(dial: Dial<S>) {
	let (mut peer, session) = dial.session().await;
	let send = open(&peer.conn, OWN).await;
	let mut recv = accept_uni(&session).await;
	send.reset(GONE);
	let capsule = async {
		kio::clock::sleep(GRACE * 3 / 4).await;
		peer.connect
			.0
			.write_all(&close_capsule(CODE, REASON)[..])
			.await
			.unwrap();
	};
	let (err, ()) = futures_util::future::join(within("the read", recv.read_chunk(1)), capsule).await;
	let err = err.unwrap_err();
	assert_eq!(err.session_error(), Some((CODE, REASON.to_string())), "{err:?}");
}

/// A local close while the peer's reason is awaited owns the teardown, so the grace running out
/// ends neither it nor the CONNECT stream under its capsule.
pub async fn a_gone_session_leaves_a_local_close_alone<S: Server>(dial: Dial<S>) {
	let (mut peer, session) = dial.session().await;
	let (_, rest) = peer.response().await;
	// Never reset, so the close waits out its own grace before the capsule.
	let _open = open(&peer.conn, OWN).await;
	let _held = accept_uni(&session).await;
	let send = open(&peer.conn, OWN).await;
	let mut recv = accept_uni(&session).await;
	send.reset(GONE);
	let hold = kio::clock::timeout(GRACE * 3 / 4, recv.read_chunk(1)).await;
	assert!(hold.is_err(), "no reason yet: {hold:?}");
	session.close(CODE, REASON);
	let capsule = within("the capsule", peer.capsule(rest)).await;
	assert_eq!(capsule, (CODE, REASON.to_string()));
	assert!(open_still(&peer.connect.0), "the CONNECT stream was stopped");
}
