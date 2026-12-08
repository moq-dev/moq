use super::*;
use crate::Hop;
use crate::model::ProduceTest;
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};

use crate::{ALPN_18, ALPN_22, ALPN_LITE_05};
use bytes::Bytes;

fn occurrences(log: &crate::lite::test_transport::Log, needle: &[u8]) -> usize {
	let writes = log.writes.lock().unwrap();
	writes.windows(needle.len()).filter(|window| *window == needle).count()
}

#[derive(Debug, Clone, Default)]
struct FakeError;
impl std::fmt::Display for FakeError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "fake transport error")
	}
}
impl std::error::Error for FakeError {}
impl crate::transport::Error for FakeError {
	fn session_error(&self) -> Option<(u32, String)> {
		Some((0, "closed".to_string()))
	}
}

/// A session that replays a queue of streams (each a `Vec<u8>`) in order from
/// `accept_uni` and `accept_bi`, and records the code it was closed with; everything
/// else is inert.
#[derive(Clone)]
struct FakeSession {
	address: crate::transport::Address,
	protocol: Option<&'static str>,
	uni: Arc<Mutex<VecDeque<Vec<u8>>>>,
	bi: Arc<Mutex<VecDeque<Vec<u8>>>>,
	closed: Arc<Mutex<Option<u32>>>,
	stops: Arc<Mutex<Vec<u32>>>,
	/// The peer grants no credit, so nothing this side writes is ever taken.
	withheld: bool,
	/// The receive window `set_limits` opened, or why it refused, or `None` when the
	/// transport cannot change it.
	window: Option<Opened>,
}

/// The window a transport opened, or why it refused.
type Opened = Arc<Mutex<Result<Option<std::num::NonZeroU64>, String>>>;

impl FakeSession {
	fn new(protocol: &'static str, uni: impl IntoIterator<Item = Vec<u8>>) -> Self {
		Self {
			address: crate::transport::Address::Setup,
			protocol: Some(protocol),
			uni: Arc::new(Mutex::new(uni.into_iter().collect())),
			bi: Default::default(),
			closed: Default::default(),
			stops: Default::default(),
			withheld: false,
			window: None,
		}
	}

	/// A transport that can change its receive window, or refuses with `refusal`.
	fn widening(mut self, refusal: Option<&str>) -> Self {
		let state = match refusal {
			Some(reason) => Err(reason.to_string()),
			None => Ok(None),
		};
		self.window = Some(Arc::new(Mutex::new(state)));
		self
	}

	/// The receive window `set_limits` opened.
	fn window(&self) -> Option<std::num::NonZeroU64> {
		let window = self.window.as_ref().expect("a widening transport");
		window.lock().unwrap().clone().expect("limits accepted")
	}

	fn withholding_credit(mut self) -> Self {
		self.withheld = true;
		self
	}

	fn with_bi(self, bi: Vec<u8>) -> Self {
		self.bi.lock().unwrap().push_back(bi);
		self
	}

	fn close_code(&self) -> Option<u32> {
		*self.closed.lock().unwrap()
	}
}

impl crate::transport::poll::Session for FakeSession {
	type SendStream = FakeSend;
	type RecvStream = FakeRecv;
	type Error = FakeError;

	fn poll_accept_uni(&self, _waiter: &kio::Waiter) -> std::task::Poll<Result<Self::RecvStream, Self::Error>> {
		match self.uni.lock().unwrap().pop_front() {
			Some(data) => std::task::Poll::Ready(Ok(crate::transport::poll::Buffered::new(FakeChunks {
				data: data.into(),
				stops: self.stops.clone(),
			}))),
			None if self.close_code().is_some() => std::task::Poll::Ready(Err(FakeError)),
			None => std::task::Poll::Pending,
		}
	}
	fn poll_accept_bi(
		&self,
		_waiter: &kio::Waiter,
	) -> std::task::Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		match self.bi.lock().unwrap().pop_front() {
			Some(data) => std::task::Poll::Ready(Ok((
				FakeSend {
					withheld: self.withheld,
				},
				crate::transport::poll::Buffered::new(FakeChunks {
					data: data.into(),
					stops: self.stops.clone(),
				}),
			))),
			None => std::task::Poll::Pending,
		}
	}
	fn poll_open_bi(
		&self,
		_waiter: &kio::Waiter,
		_: crate::transport::poll::SendOptions<'_, crate::transport::poll::Ungrouped>,
	) -> std::task::Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		std::task::Poll::Pending
	}

	fn poll_open_uni(
		&self,
		_waiter: &kio::Waiter,
		_: crate::transport::poll::SendOptions<'_, crate::transport::poll::Ungrouped>,
	) -> std::task::Poll<Result<Self::SendStream, Self::Error>> {
		std::task::Poll::Pending
	}
	fn set_limits(&self, limits: crate::transport::Limits) -> Result<(), crate::transport::LimitsError> {
		let Some(window) = &self.window else {
			return Err(crate::transport::LimitsError::Unsupported);
		};
		let mut window = window.lock().unwrap();
		match &mut *window {
			Ok(opened) => {
				*opened = limits.receive_window;
				Ok(())
			}
			Err(reason) => Err(crate::transport::LimitsError::Refused(reason.clone())),
		}
	}
	fn send_group(&self, _: i64) -> Option<crate::transport::poll::Ungrouped> {
		None
	}

	fn send_datagram(
		&self,
		_: Bytes,
		_: crate::transport::poll::SendOptions<'_, crate::transport::poll::Ungrouped>,
	) -> Result<(), Self::Error> {
		Ok(())
	}
	fn poll_recv_datagram(&self, _waiter: &kio::Waiter) -> std::task::Poll<Result<Bytes, Self::Error>> {
		std::task::Poll::Pending
	}
	fn max_datagram_size(&self) -> usize {
		1200
	}
	fn address(&self) -> crate::transport::Address {
		self.address
	}
	fn protocol(&self) -> Option<&str> {
		self.protocol
	}
	fn close(&self, code: u32, _reason: &str) {
		self.closed.lock().unwrap().get_or_insert(code);
	}
	fn poll_closed(&self, _waiter: &kio::Waiter) -> std::task::Poll<Self::Error> {
		std::task::Poll::Pending
	}
}

#[derive(Clone, Default)]
struct FakeSend {
	withheld: bool,
}
impl crate::transport::poll::SendStream for FakeSend {
	type Error = FakeError;
	type Group = crate::transport::poll::Ungrouped;
	type Offset = ();

	fn offset(&self) -> Self::Offset {}
	fn poll_write(&mut self, _waiter: &kio::Waiter, buf: &[u8]) -> std::task::Poll<Result<usize, Self::Error>> {
		match self.withheld {
			true => std::task::Poll::Pending,
			false => std::task::Poll::Ready(Ok(buf.len())),
		}
	}
	fn set_priority(&mut self, _order: i64) {}
	fn set_group(&mut self, group: &Self::Group) {
		match *group {}
	}

	fn finish(&mut self) -> Result<(), Self::Error> {
		Ok(())
	}
	fn reset(&mut self, _code: u32) {}
	fn reset_at(&mut self, _offset: &(), _code: u32) {}
	fn poll_closed(&self, _waiter: &kio::Waiter) -> std::task::Poll<Result<(), Self::Error>> {
		std::task::Poll::Ready(Ok(()))
	}
}

type FakeRecv = crate::transport::poll::Buffered<FakeChunks>;

struct FakeChunks {
	data: VecDeque<u8>,
	stops: Arc<Mutex<Vec<u32>>>,
}
impl crate::transport::poll::Chunks for FakeChunks {
	type Error = FakeError;
	fn poll_read_chunk(
		&mut self,
		_waiter: &kio::Waiter,
		max: usize,
	) -> std::task::Poll<Result<Option<Bytes>, Self::Error>> {
		if self.data.is_empty() {
			return std::task::Poll::Ready(Ok(None));
		}
		let size = max.min(self.data.len());
		std::task::Poll::Ready(Ok(Some(self.data.drain(..size).collect())))
	}
	fn stop(&mut self, code: u32) {
		self.stops.lock().unwrap().push(code);
	}
}

/// Encode a lite-05 Setup Stream: the `DataType::Setup` tag then the SETUP message.
fn lite05_setup(path: Option<&str>, role: Option<Role>, hop: Option<Hop>) -> Vec<u8> {
	let v = lite::Version::Lite05;
	let mut buf = Vec::new();
	lite::DataType::Setup
		.encode(&mut crate::coding::Encoder::new(&mut buf, v.into()), v)
		.unwrap();
	lite::Setup {
		probe: lite::ProbeLevel::None,
		path: path.map(str::to_string),
		role,
		cost: None,
		hop,
		node: None,
		token: None,
		ietf: false,
		implementation: None,
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, v.into()), v)
	.unwrap();
	buf
}

/// Encode a moq-transport Setup Stream: the unified SETUP message, whose parameters
/// carry the request path the same way lite-05's does.
fn ietf_setup(version: ietf::Version, path: Option<&str>) -> Vec<u8> {
	let mut params = ietf::Parameters::default();
	if let Some(path) = path {
		params.set_bytes(ietf::ParameterBytes::Path, path.as_bytes().to_vec());
	}
	ietf_setup_with(version, params)
}

fn ietf_setup_with(version: ietf::Version, params: ietf::Parameters) -> Vec<u8> {
	let parameters = params.encode_bytes(version).unwrap();

	let mut buf = Vec::new();
	setup::Setup { parameters }
		.encode(
			&mut crate::coding::Encoder::new(&mut buf, (crate::Version::ietf(version)).into()),
			crate::Version::ietf(version),
		)
		.unwrap();
	buf
}

/// A moq-lite-02 CLIENT_SETUP, sent on the bidi stream the `moql` ALPN negotiates over.
fn moql_setup() -> Vec<u8> {
	let version = crate::Version::lite(lite::Version::Lite02);
	let mut buf = Vec::new();
	setup::Client {
		versions: crate::coding::Versions::from([version.into()]),
		parameters: Bytes::new(),
	}
	.encode(&mut crate::coding::Encoder::new(&mut buf, version.into()), version)
	.unwrap();
	buf
}

fn setup_token() -> setup::Token {
	setup::Token {
		kind: setup::Token::OUT_OF_BAND,
		value: vec![0x00, 0xff, b'j', b'w', b't'],
	}
}

fn token_params(version: ietf::Version) -> ietf::Parameters {
	let mut params = ietf::Parameters::default();
	ietf::token::into_setup(&mut params, &setup_token(), version).unwrap();
	params
}

/// An acceptor taken with `Handshake::requests()` BEFORE `ok()` must govern the
/// session the driver then runs, through the REAL accept path (`handshake` -> `ok`).
/// Its auth link routes a request token to that pre-ok consumer after `ok()`, instead of
/// falling to the `Unsupported` default, and granting admits.
/// A QUIC server has no other point to install the verifier.
#[kio::test]
async fn a_pre_ok_verifier_governs_the_session() {
	let cases = [(
		FakeSession::new(ALPN_18, [ietf_setup(ietf::Version::Draft18, Some("room/alice"))]),
		ietf::Version::Draft18,
	)];

	for (session, version) in cases {
		let mut request = Server::new()
			.handshake(kio::clock::now(), session)
			.await
			.unwrap_or_else(|e| panic!("accept at {version:?}: {e}"));

		// Install the verifier before ok(), as a QUIC server must.
		let mut requests = request.requests();
		let auth = request.auth.clone();
		let (_net_session, _driver) = request.ok().await.unwrap_or_else(|e| panic!("ok at {version:?}: {e}"));

		// The same link passed to the driver must still reach the pre-ok consumer.
		let verdict = auth.verify_request(
			crate::setup::Token {
				kind: crate::setup::Token::OUT_OF_BAND,
				value: b"jwt".to_vec(),
			},
			None,
		);
		let received = requests.next().await.expect("the pre-ok consumer receives the request");
		assert_eq!(received.token().as_ref(), b"jwt", "{version:?}");
		let _issued = received.accept(crate::auth::Grant::all());
		assert!(verdict.grant().await.is_ok(), "granting admits at {version:?}");
	}
}

/// An accepted session reserves into the registry the server was given, so one
/// allocator spans every session a server accepts, as a client's spans its dials.
#[kio::test]
async fn an_accepted_session_shares_the_servers_allocator() {
	let allocator = crate::bandwidth::Allocator::default();
	let mut target = allocator.target();
	let session = FakeSession::new(ALPN_18, [ietf_setup(ietf::Version::Draft18, None)]);
	let request = Server::new()
		.with_allocator(allocator.clone())
		.handshake(kio::clock::now(), session)
		.await
		.expect("accept");
	let (session, _driver) = request.ok().await.expect("ok");

	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast.create_track("t", crate::track::Info::timed()).unwrap();
	let _reserved = session
		.allocator()
		.reserve(&track.demand(), crate::bandwidth::Rate::from_bps(1_000_000));
	assert_eq!(
		target.poll_changed(&kio::Waiter::noop()),
		std::task::Poll::Ready(crate::bandwidth::Rate::from_bps(1_000_000))
	);
}

/// A peer that never takes the SETUP reply is refused at the handshake's deadline
/// with the timeout code, and the session's stats count it.
#[kio::test]
async fn a_reply_the_peer_never_takes_fails_at_the_deadline() {
	let registry = stats::Registry::new(Default::default());
	let version = Version::lite(lite::Version::Lite02);
	let session = FakeSession::new(ALPN_LITE, [])
		.with_bi(moql_setup())
		.withholding_credit();
	let start = kio::clock::now();
	let deadline = start.saturating_add(DEFAULT_TIMEOUT);
	let request = Server::new()
		.handshake(start, session.clone())
		.await
		.unwrap()
		.with_stats(
			registry
				.tier(Default::default())
				.session(crate::stats::SessionInfo::new(crate::Path::from_static("room"))),
		);
	let Err(err) = request.ok().await else {
		panic!("a reply the peer never took completed");
	};
	assert!(matches!(err, Error::Timeout), "{err:?}");
	assert_eq!(kio::clock::now(), deadline);
	assert_eq!(session.close_code(), Some(version.session_code(&SessionError::Timeout)));
	let failed = registry.snapshot().sessions()[0].1.sessions_failed;
	assert_eq!(failed.count(stats::Failure::Application), 1, "{failed:?}");
}

/// A client that never sends its SETUP is refused at the accept deadline with the timeout
/// code, which its version can't pick yet. The deadline is the one the caller handed over,
/// as after a transport handshake that started the clock.
#[kio::test]
async fn a_setup_that_never_arrives_fails_at_the_deadline() {
	for session in [
		FakeSession::new(ALPN_22, []),
		FakeSession::new(ALPN_LITE_05, []),
		FakeSession::new(ALPN_LITE, []),
	] {
		let deadline = kio::clock::now().saturating_add(std::time::Duration::from_secs(3));
		let accept = Server::new()
			.handshake(kio::clock::now(), session.clone())
			.with_deadline(Some(deadline));
		let Err(err) = accept.await else {
			panic!("{:?}: accepted without a SETUP", session.protocol);
		};
		assert!(matches!(err, Error::Timeout), "{err:?}");
		assert_eq!(kio::clock::now(), deadline);
		assert_eq!(session.close_code(), Some(SessionError::Timeout.to_code()));
	}
}

/// An admission decision that never comes is refused at the deadline the accept started,
/// counted in the session's stats, and `ok` after it fails rather than starting.
#[kio::test]
async fn an_admission_past_the_deadline_is_refused() {
	let registry = stats::Registry::new(Default::default());
	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(Some("room"), None, None)]);
	let start = kio::clock::now();
	let mut request = Server::new()
		.with_timeout(Some(std::time::Duration::from_secs(5)))
		.handshake(start, session.clone())
		.await
		.unwrap()
		.with_stats(
			registry
				.tier(Default::default())
				.session(crate::stats::SessionInfo::new(crate::Path::from_static("room"))),
		);
	request.expired().await;
	assert_eq!(
		kio::clock::now(),
		start.saturating_add(std::time::Duration::from_secs(5))
	);
	let version = Version::lite(lite::Version::Lite05);
	assert_eq!(session.close_code(), Some(version.session_code(&SessionError::Timeout)));
	let failed = registry.snapshot().sessions()[0].1.sessions_failed;
	assert_eq!(failed.count(stats::Failure::Application), 1, "{failed:?}");
	let Err(err) = request.with_limits(Default::default()).ok().await else {
		panic!("an expired handshake started");
	};
	assert!(matches!(err, Error::Timeout), "{err:?}");
}

/// A caller that admits past the deadline without racing it gets the timeout from `ok`.
#[kio::test]
async fn ok_past_the_deadline_is_refused() {
	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]);
	let request = Server::new()
		.with_timeout(Some(std::time::Duration::from_secs(1)))
		.handshake(kio::clock::now(), session.clone())
		.await
		.unwrap();
	kio::clock::sleep(std::time::Duration::from_secs(1)).await;
	let Err(err) = request.ok().await else {
		panic!("a late admission started");
	};
	assert!(matches!(err, Error::Timeout), "{err:?}");
	let version = Version::lite(lite::Version::Lite05);
	assert_eq!(session.close_code(), Some(version.session_code(&SessionError::Timeout)));
}

/// Admitting opens the receive window the server or the request names, before the
/// session starts; a transport that cannot change its window starts as it is.
#[kio::test]
async fn ok_opens_the_receive_window() {
	let window = std::num::NonZeroU64::new(1 << 20).unwrap();
	let wider = std::num::NonZeroU64::new(4 << 20).unwrap();
	let server = Server::new().with_receive_window(window);

	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]).widening(None);
	let request = server.handshake(kio::clock::now(), session.clone()).await.unwrap();
	let _accepted = request.ok().await.expect("ok");
	assert_eq!(session.window(), Some(window));

	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]).widening(None);
	let request = server.handshake(kio::clock::now(), session.clone()).await.unwrap();
	let _accepted = request.with_receive_window(wider).ok().await.expect("ok");
	assert_eq!(session.window(), Some(wider));

	let fixed = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]);
	let request = server.handshake(kio::clock::now(), fixed.clone()).await.unwrap();
	let _accepted = request.ok().await.expect("a transport that can't widen starts");
	assert_eq!(fixed.close_code(), None);
}

/// A window the transport refuses fails the session and tells the peer, rather than
/// serving it on the window it was held back to.
#[kio::test]
async fn a_refused_window_closes_the_session() {
	let window = std::num::NonZeroU64::new(1 << 20).unwrap();
	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]).widening(Some("too small"));
	let request = Server::new()
		.with_receive_window(window)
		.handshake(kio::clock::now(), session.clone())
		.await
		.unwrap();
	let Err(err) = request.ok().await else {
		panic!("served on a refused window");
	};
	assert!(matches!(err, Error::Transport(_)), "{err:?}");
	let version = Version::lite(lite::Version::Lite05);
	let code = version.session_code(&SessionError::from(&err));
	assert_eq!(session.close_code(), Some(code));
}

/// A reply the caller stops waiting for, as a relay does at its drain deadline, is
/// refused like one past the handshake's own deadline.
#[kio::test]
async fn an_abandoned_reply_fails_like_the_deadline() {
	let registry = stats::Registry::new(Default::default());
	let version = Version::lite(lite::Version::Lite02);
	let session = FakeSession::new(ALPN_LITE, [])
		.with_bi(moql_setup())
		.withholding_credit();
	let request = Server::new()
		.handshake(kio::clock::now(), session.clone())
		.await
		.unwrap()
		.with_stats(
			registry
				.tier(Default::default())
				.session(crate::stats::SessionInfo::new(crate::Path::from_static("room"))),
		);
	let abandoned = kio::clock::timeout(std::time::Duration::from_secs(1), request.ok()).await;
	assert!(abandoned.is_err(), "a reply the peer never took completed");
	assert_eq!(session.close_code(), Some(version.session_code(&SessionError::Timeout)));
	let failed = registry.snapshot().sessions()[0].1.sessions_failed;
	assert_eq!(failed.count(stats::Failure::Application), 1, "{failed:?}");
}

/// A handshake the caller stops waiting for before the client's SETUP arrives closes
/// nothing and lets go of the transport, so the caller's own deadline decides the close.
#[kio::test]
async fn an_abandoned_accept_closes_nothing() {
	for session in [
		FakeSession::new(ALPN_22, []),
		FakeSession::new(ALPN_LITE_05, []),
		FakeSession::new(ALPN_LITE, []),
	] {
		let observed = session.clone();
		let abandoned = kio::clock::timeout(
			std::time::Duration::from_secs(1),
			Server::new().handshake(kio::clock::now(), session),
		)
		.await;
		assert!(abandoned.is_err(), "{:?}: accepted without a SETUP", observed.protocol);
		assert_eq!(observed.close_code(), None, "{:?}", observed.protocol);
		assert_eq!(Arc::strong_count(&observed.closed), 1, "{:?}", observed.protocol);
	}
}

/// A rejection counts by the code the peer is told, so a "no error" close is clean
/// however this side spelled it.
#[kio::test]
async fn a_rejection_counts_by_its_code() {
	for (err, failed) in [
		(Error::GoingAway, None),
		(Error::Session(SessionError::Cancel), None),
		(
			Error::Stream(crate::StreamError::Unauthorized),
			Some(stats::Failure::Application),
		),
	] {
		let registry = stats::Registry::new(Default::default());
		let session = FakeSession::new(ALPN_22, [ietf_setup(ietf::Version::Draft22, None)]);
		Server::new()
			.handshake(kio::clock::now(), session)
			.await
			.unwrap()
			.with_stats(
				registry
					.tier(Default::default())
					.session(crate::stats::SessionInfo::new(crate::Path::from_static("room"))),
			)
			.close(err.clone());
		let failures = registry.snapshot().sessions()[0].1.sessions_failed;
		for kind in stats::Failure::ALL {
			let expected = u64::from(failed == Some(*kind));
			assert_eq!(failures.count(*kind), expected, "{err:?}: {kind:?}");
		}
	}
}

#[kio::test]
async fn handshake_exposes_the_setup_token() {
	let ietf = FakeSession::new(
		ALPN_22,
		[ietf_setup_with(
			ietf::Version::Draft22,
			token_params(ietf::Version::Draft22),
		)],
	);
	let request = Server::new().handshake(kio::clock::now(), ietf).await.unwrap();
	assert_eq!(request.token(), Some(&setup_token()));
}

#[kio::test]
async fn handshake_without_a_token_reports_none() {
	let ietf = FakeSession::new(ALPN_22, [ietf_setup(ietf::Version::Draft22, None)]);
	let lite = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]);
	for (name, session) in [("draft-22", ietf), ("lite-05", lite)] {
		let request = Server::new().handshake(kio::clock::now(), session).await.unwrap();
		assert_eq!(request.token(), None, "{name}");
	}
}

/// A SETUP the server refuses closes the session with the code naming why.
#[kio::test]
async fn a_refused_setup_token_closes_with_its_code() {
	let delete = [0x0, 0x7]; // DELETE alias 7
	let truncated = [0x3]; // USE_VALUE with no Token Type
	for (raw, code) in [
		(&delete[..], SessionError::ProtocolViolation),
		(&truncated[..], crate::ietf::error::session::KEY_VALUE_FORMATTING),
	] {
		let mut params = ietf::Parameters::default();
		params.set_bytes(ietf::ParameterBytes::AuthorizationToken, raw.to_vec());

		let session = FakeSession::new(ALPN_22, [ietf_setup_with(ietf::Version::Draft22, params)]);
		let result = Server::new().handshake(kio::clock::now(), session.clone()).await;
		assert!(result.is_err());
		assert_eq!(session.close_code(), Some(code.to_code()), "{code}");
	}
}

/// Every version gates on the SETUP stream before starting, so the path is known at
/// authorization time. An empty path is valid on the wire and means the same as omitting
/// it, so a client that wants the root doesn't have to special-case the parameter; a
/// client that omits the role is bidirectional.
#[kio::test]
async fn handshake_reads_the_path() {
	let room = Some("/team/room");
	for (alpn, setup, want) in [
		(ALPN_18, ietf_setup(ietf::Version::Draft18, room), "/team/room"),
		(ALPN_22, ietf_setup(ietf::Version::Draft22, room), "/team/room"),
		(ALPN_22, ietf_setup(ietf::Version::Draft22, None), ""),
		(ALPN_22, ietf_setup(ietf::Version::Draft22, Some("")), ""),
		(ALPN_LITE_05, lite05_setup(room, None, None), "/team/room"),
		(ALPN_LITE_05, lite05_setup(None, None, None), ""),
		(ALPN_LITE_05, lite05_setup(Some(""), None, None), ""),
	] {
		let session = FakeSession::new(alpn, [setup]);
		let request = Server::new().handshake(kio::clock::now(), session).await.unwrap();
		assert_eq!((request.path(), request.role()), (want, None), "{alpn}");
	}
}

/// `without_publisher` and `without_subscriber` clear the origins a shared [`Server`] set,
/// so a session the caller scopes to one direction inherits nothing in the other.
#[kio::test]
async fn handshake_clears_the_servers_origins() {
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]);
	let request = Server::new()
		.with_publisher(&origin)
		.with_subscriber(origin.clone())
		.handshake(kio::clock::now(), session)
		.await
		.unwrap()
		.without_publisher()
		.without_subscriber();
	let server = &request.inner.as_ref().expect("pending").server;
	assert!(server.publish.is_none(), "kept the server's publisher");
	assert!(server.subscribe.is_none(), "kept the server's subscriber");
}

/// Encode a lite-05 GROUP uni stream header (just the `DataType::Group` tag).
fn lite05_group() -> Vec<u8> {
	let mut buf = Vec::new();
	lite::DataType::Group
		.encode(
			&mut crate::coding::Encoder::new(&mut buf, lite::Version::Lite05.into()),
			lite::Version::Lite05,
		)
		.unwrap();
	buf
}

#[kio::test]
async fn uri_address_rejects_setup_path_presence() {
	for version in [
		Version::lite(lite::Version::Lite05),
		Version::lite(lite::Version::Lite06),
		Version::lite(lite::Version::Lite07),
		Version::ietf(ietf::Version::Draft18),
		Version::ietf(ietf::Version::Draft22),
	] {
		let alpn = version.alpn();
		for path in ["", "/team/room?jwt=other"] {
			let setup = match version {
				Version(crate::Draft::Lite(_)) => lite05_setup(Some(path), None, None),
				Version(crate::Draft::Ietf(version)) => ietf_setup(version, Some(path)),
			};
			let mut session = FakeSession::new(alpn, [setup]);
			session.address = crate::transport::Address::Uri;
			let observed = session.clone();
			let result = Server::new()
				.with_versions(version.into())
				.handshake(kio::clock::now(), session)
				.await;
			assert!(
				matches!(result, Err(Error::ProtocolViolation)),
				"{alpn}: URI address accepted a SETUP path"
			);
			assert_eq!(observed.close_code(), Some(3));
		}
	}
}

#[kio::test]
async fn uri_address_accepts_setup_without_path() {
	for version in [
		Version::lite(lite::Version::Lite05),
		Version::lite(lite::Version::Lite06),
		Version::lite(lite::Version::Lite07),
		Version::ietf(ietf::Version::Draft18),
		Version::ietf(ietf::Version::Draft22),
	] {
		let alpn = version.alpn();
		let setup = match version {
			Version(crate::Draft::Lite(_)) => lite05_setup(None, None, None),
			Version(crate::Draft::Ietf(version)) => ietf_setup(version, None),
		};
		let mut session = FakeSession::new(alpn, [setup]);
		session.address = crate::transport::Address::Uri;
		let request = Server::new()
			.with_versions(version.into())
			.handshake(kio::clock::now(), session)
			.await
			.unwrap();
		assert_eq!(request.path(), "");
	}
}

#[kio::test]
async fn handshake_reads_lite05_role() {
	let session = FakeSession::new(
		ALPN_LITE_05,
		[lite05_setup(Some("/team/room"), Some(Role::Publisher), None)],
	);
	let request = Server::new().handshake(kio::clock::now(), session).await.unwrap();
	assert_eq!(request.role(), Some(Role::Publisher));
}

#[kio::test]
async fn handshake_holds_uni_stream_before_setup() {
	let session = FakeSession::new(
		ALPN_LITE_05,
		[lite05_group(), lite05_setup(Some("/team/room"), None, None)],
	);
	let stops = session.stops.clone();
	let request = Server::new().handshake(kio::clock::now(), session).await.unwrap();
	assert_eq!(request.path(), "/team/room");
	assert!(stops.lock().unwrap().is_empty(), "the early stream must stay open");
}

#[kio::test]
async fn handshake_reads_buffered_setup_after_transport_close() {
	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(Some("/closed"), None, None)]);
	crate::transport::poll::Session::close(&session, SessionError::Cancel.to_code(), "closed");
	let request = Server::new().handshake(kio::clock::now(), session).await.unwrap();
	assert_eq!(request.path(), "/closed");
}

#[kio::test]
async fn accepted_lite_setup_refuses_a_second_setup_stream() {
	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, None)]);
	let transport = session.clone();
	let request = Server::new().handshake(kio::clock::now(), session).await.unwrap();
	let (_session, mut driver) = request.ok().await.unwrap();
	transport.uni.lock().unwrap().push_back(vec![1]);
	let _ = driver.poll(kio::clock::now(), &kio::Waiter::noop());
	assert_eq!(transport.close_code(), Some(SessionError::ProtocolViolation.to_code()));
}

#[kio::test]
async fn handshake_reads_lite05_peer_hop() {
	let hop = Hop::new(42).unwrap();
	let session = FakeSession::new(ALPN_LITE_05, [lite05_setup(None, None, Some(hop))]);
	let request = Server::new().handshake(kio::clock::now(), session).await.unwrap();
	assert_eq!(request.declared_node(), crate::NodeId::new(42));
}

#[kio::test]
async fn anonymous_peer_hop_filters_routes_from_server_session() {
	let other = Hop::new(778).unwrap();
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();

	let gate = kio::Producer::new(true);
	let transport = crate::lite::test_transport::SinkSession::gated_bi(gate.consume());
	let log = transport.log.clone();
	let version = ietf::Version::Draft18;
	let request = Handshake {
		peer: Peer::default(),
		assigned_node: crate::NodeId::random(),
		auth: crate::auth::Link::ietf(),
		timer: Timer::new(None),
		inner: Some(RequestInner {
			server: Server::new().with_publisher(&origin),
			runtime: Deadlines::new(kio::clock::now()),
			handshake: PausedHandshake::Ietf(PausedIetf {
				session: Transport::new(transport),
				version,
				peer_setup: ietf::PeerSetup {
					stream: crate::coding::Reader::new(
						crate::transport::boxed::RecvStream::new(crate::lite::test_transport::PendingRecv),
						Version::ietf(version),
					),
					size: 0,
					options: ietf::SetupOptions {
						path: None,
						token: None,
						implementation: None,
						declared: ietf::peer::Peer::default(),
					},
					early: Vec::new(),
				},
			}),
		}),
	};
	let assigned = Hop::from(request.assigned_node);

	let mut echoed_hops = crate::Hops::new();
	echoed_hops.push(crate::Hop::UNKNOWN).unwrap();
	let _echoed = origin
		.announce(
			"echoed-route",
			crate::origin::RouteInfo::new()
				.with_hops(echoed_hops)
				.with_via(assigned),
		)
		.unwrap();

	let mut local_hops = crate::Hops::new();
	local_hops.push(other).unwrap();
	let _local = origin
		.announce("local-route", crate::origin::RouteInfo::new().with_hops(local_hops))
		.unwrap();

	let (session, driver) = request.ok().await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));

	for _ in 0..100 {
		if occurrences(&log, b"local-route") > 0 {
			break;
		}
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	}

	assert_eq!(occurrences(&log, b"echoed-route"), 0);
	assert_eq!(occurrences(&log, b"local-route"), 1);
	drop(session);
}
