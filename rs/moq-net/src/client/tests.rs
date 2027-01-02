use super::*;
use crate::model::ProduceTest;
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};

use std::task::Poll;

use crate::coding::{Decode, Encode};
use crate::{ALPN_LITE_04, SessionError};
use bytes::{BufMut, Bytes};

#[derive(Debug, Clone, Default)]
struct FakeError(crate::transport::CloseKind);

impl std::fmt::Display for FakeError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "fake transport error")
	}
}

impl std::error::Error for FakeError {}

impl crate::transport::Error for FakeError {
	fn close_kind(&self) -> crate::transport::CloseKind {
		self.0
	}
	fn session_error(&self) -> Option<(u32, String)> {
		None
	}
}

#[derive(Clone, Default)]
struct FakeSession {
	state: Arc<FakeSessionState>,
	/// The sender, set by [`Self::with_probe`].
	probe: Option<crate::transport::Probe>,
}

#[derive(Default)]
struct FakeSessionState {
	failure: Option<crate::transport::CloseKind>,
	panic_on_poll: std::sync::atomic::AtomicBool,
	protocol: Option<&'static str>,
	control_stream: Mutex<Option<(FakeSendStream, FakeRecvStream)>>,
	close_events: kio::Shared<Vec<(u32, String)>>,
	control_writes: Arc<Mutex<Vec<u8>>>,
	send_rate: Mutex<Option<u64>>,
	wire: crate::transport::Wire,
}

fn any_close(events: &kio::Ref<'_, Vec<(u32, String)>>) -> Poll<()> {
	match events.is_empty() {
		true => Poll::Pending,
		false => Poll::Ready(()),
	}
}

impl FakeSession {
	fn new(protocol: Option<&'static str>, server_control_bytes: Vec<u8>) -> Self {
		let writes = Arc::new(Mutex::new(Vec::new()));
		let send = FakeSendStream { writes: writes.clone() };
		let recv = crate::transport::poll::Buffered::new(FakeChunks {
			data: VecDeque::from(server_control_bytes),
		});
		let state = FakeSessionState {
			failure: None,
			panic_on_poll: Default::default(),
			protocol,
			control_stream: Mutex::new(Some((send, recv))),
			close_events: kio::Shared::default(),
			control_writes: writes,
			send_rate: Mutex::new(None),
			wire: crate::transport::Wire::new(),
		};
		Self {
			state: Arc::new(state),
			probe: None,
		}
	}

	fn set_send_rate(&self, rate: Option<u64>) {
		*self.state.send_rate.lock().unwrap() = rate;
	}

	/// Give the transport a sender, so the session hands it a target.
	fn with_probe(mut self) -> Self {
		self.probe = Some(crate::transport::Probe::new());
		self
	}

	/// What the session last handed the sender, in bits per second.
	fn probe_target(&self) -> u64 {
		self.probe.as_ref().expect("built with_probe").target().as_bps()
	}

	fn set_sent_bytes(&self, bytes: u64) {
		self.state.wire.set_sent_bytes(bytes);
	}

	fn control_writes(&self) -> Vec<u8> {
		self.state.control_writes.lock().unwrap().clone()
	}

	async fn wait_for_first_close(&self) -> (u32, String) {
		let events = self.state.close_events.wait(any_close).await;
		events[0].clone()
	}
}

impl crate::transport::poll::Session for FakeSession {
	type SendStream = FakeSendStream;
	type RecvStream = FakeRecvStream;
	type Error = FakeError;

	fn poll_accept_uni(&self, _waiter: &kio::Waiter) -> Poll<Result<Self::RecvStream, Self::Error>> {
		Poll::Pending
	}

	fn poll_accept_bi(&self, _waiter: &kio::Waiter) -> Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		Poll::Pending
	}

	fn poll_open_bi(
		&self,
		_waiter: &kio::Waiter,
		_: crate::transport::poll::SendOptions<'_, crate::transport::poll::Ungrouped>,
	) -> Poll<Result<(Self::SendStream, Self::RecvStream), Self::Error>> {
		Poll::Ready(
			self.state
				.control_stream
				.lock()
				.unwrap()
				.take()
				.ok_or(FakeError(crate::transport::CloseKind::Closed)),
		)
	}

	fn poll_open_uni(
		&self,
		_waiter: &kio::Waiter,
		_: crate::transport::poll::SendOptions<'_, crate::transport::poll::Ungrouped>,
	) -> Poll<Result<Self::SendStream, Self::Error>> {
		Poll::Pending
	}

	fn send_group(&self, _: i64) -> Option<crate::transport::poll::Ungrouped> {
		None
	}

	fn send_datagram_buf(
		&self,
		payload: &mut dyn bytes::Buf,
		_: crate::transport::poll::SendOptions<'_, crate::transport::poll::Ungrouped>,
	) -> Result<(), Self::Error> {
		payload.advance(payload.remaining());
		Ok(())
	}

	fn poll_recv_datagram(&self, _waiter: &kio::Waiter) -> Poll<Result<Bytes, Self::Error>> {
		Poll::Pending
	}

	fn max_datagram_size(&self) -> usize {
		1200
	}

	fn address(&self) -> crate::transport::Address {
		crate::transport::Address::Setup
	}
	fn protocol(&self) -> Option<&str> {
		self.state.protocol
	}

	fn close(&self, code: u32, reason: &str) {
		self.state.close_events.lock().push((code, reason.to_string()));
	}

	fn poll_closed(&self, waiter: &kio::Waiter) -> Poll<Self::Error> {
		assert!(
			!self
				.state
				.panic_on_poll
				.swap(false, std::sync::atomic::Ordering::Relaxed),
			"injected driver poll panic"
		);
		if let Some(kind) = self.state.failure {
			return Poll::Ready(FakeError(kind));
		}
		let _ = std::task::ready!(self.state.close_events.poll(waiter, any_close));
		Poll::Ready(FakeError(crate::transport::CloseKind::Closed))
	}

	fn metrics(&self) -> impl crate::transport::Metrics {
		FakeMetrics {
			send_rate: *self.state.send_rate.lock().unwrap(),
		}
	}

	fn wire(&self) -> Option<crate::transport::Wire> {
		Some(self.state.wire.clone())
	}

	fn probe(&self) -> Option<crate::transport::Probe> {
		self.probe.clone()
	}
}

struct FakeMetrics {
	send_rate: Option<u64>,
}

impl crate::transport::Metrics for FakeMetrics {
	fn estimated_send_rate(&self) -> Option<crate::bandwidth::Rate> {
		self.send_rate.map(crate::bandwidth::Rate::from_bps)
	}
}

#[derive(Clone, Default)]
struct FakeSendStream {
	writes: Arc<Mutex<Vec<u8>>>,
}

impl crate::transport::poll::SendStream for FakeSendStream {
	type Error = FakeError;
	type Group = crate::transport::poll::Ungrouped;
	type Offset = ();

	fn offset(&self) -> Self::Offset {}

	fn poll_write(&mut self, _waiter: &kio::Waiter, buf: &[u8]) -> Poll<Result<usize, Self::Error>> {
		self.writes.lock().unwrap().put_slice(buf);
		Poll::Ready(Ok(buf.len()))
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

	fn poll_closed(&self, _waiter: &kio::Waiter) -> Poll<Result<(), Self::Error>> {
		Poll::Ready(Ok(()))
	}
}

type FakeRecvStream = crate::transport::poll::Buffered<FakeChunks>;

struct FakeChunks {
	data: VecDeque<u8>,
}

impl crate::transport::poll::Chunks for FakeChunks {
	type Error = FakeError;

	fn poll_read_chunk(&mut self, _waiter: &kio::Waiter, max: usize) -> Poll<Result<Option<Bytes>, Self::Error>> {
		if self.data.is_empty() {
			return Poll::Ready(Ok(None));
		}

		let size = max.min(self.data.len());
		Poll::Ready(Ok(Some(self.data.drain(..size).collect())))
	}

	fn stop(&mut self, _code: u32) {}
}

fn mock_server_setup(negotiated: Version) -> Vec<u8> {
	let mut encoded = Vec::new();
	let server = setup::Server {
		version: negotiated.into(),
		parameters: Bytes::new(),
	};
	server
		.encode(
			&mut crate::coding::Encoder::new(&mut encoded, negotiated.into()),
			negotiated,
		)
		.unwrap();

	// Add a setup-stream SessionInfo frame using the negotiated Lite version.
	let info = lite::SessionInfo { bitrate: Some(1) };
	let lite_v = lite::Version::try_from(negotiated).unwrap();
	info.encode(&mut crate::coding::Encoder::new(&mut encoded, lite_v.into()), lite_v)
		.unwrap();

	encoded
}

async fn run_alpn_lite_fallback_case(protocol: Option<&'static str>) {
	let fake = FakeSession::new(protocol, mock_server_setup(Version::lite(lite::Version::Lite01)));
	let client = Client::new().with_versions(
		[
			Version::lite(lite::Version::Lite03),
			Version::lite(lite::Version::Lite02),
			Version::lite(lite::Version::Lite01),
		]
		.into(),
	);

	// Start the returned driver after the handshake completes.
	let (_session, driver) = client.connect(kio::clock::now(), fake.clone()).await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));

	// Verify the client offered every configured moq-lite version over the `moql` SETUP.
	let mut setup_bytes = Bytes::from(fake.control_writes());
	let setup = crate::coding::decode_buf(&mut setup_bytes, Version::lite(lite::Version::Lite02), |r, v| {
		setup::Client::decode(r, v)
	})
	.unwrap();
	let advertised: Vec<Version> = setup.versions.iter().map(|v| Version::try_from(*v).unwrap()).collect();
	assert_eq!(
		advertised,
		vec![
			Version::lite(lite::Version::Lite03),
			Version::lite(lite::Version::Lite02),
			Version::lite(lite::Version::Lite01),
		]
	);

	// The first close comes from the lite connection driver.
	// Any non-Version error here means SessionInfo decoded successfully
	// after set_version(). This test cares about the SETUP framing
	// fallback, not the specific close code. Cancel is what we'd see
	// with no origin; a protocol violation (or similar) is what an
	// auto-created origin's first interaction with a Lite01 peer trips.
	let (code, _) = fake.wait_for_first_close().await;
	// Session closes encode through the session registry, so compare against that one.
	assert_ne!(code, SessionError::Version.to_code(), "SessionInfo failed to decode");
}

/// `connect` must not depend on the peer answering. A peer that opens the announce
/// stream and then says nothing (or promises a count it never delivers) used to hold
/// `connect` for the life of the session, since it waited for the initial announce
/// set. Resolving a path you need is `request`'s job, which waits for
/// that path rather than for the peer to finish talking.
#[kio::test]
async fn connect_does_not_wait_for_the_peer_to_announce() {
	// Serves bidi streams, so the announce stream opens, and never answers on them.
	let gate = kio::Producer::new(true);
	let transport =
		crate::lite::test_transport::SinkSession::gated_bi(gate.consume()).with_protocol(crate::version::ALPN_LITE_05);

	// A subscribe origin is what makes the client open an announce stream at all.
	let origin = crate::origin::Config::new(std::num::NonZeroU64::new(1).unwrap()).produce();
	let client = Client::new()
		.with_versions([Version::lite(lite::Version::Lite05)].into())
		.with_subscriber(origin);

	// Paused time auto-advances while every task is idle, so a `connect` that waits
	// on the silent peer trips this rather than hanging the suite.
	let (_session, _driver) = kio::clock::timeout(
		std::time::Duration::from_secs(30),
		client.connect(kio::clock::now(), transport),
	)
	.await
	.expect("connect waited on a peer that never announced")
	.expect("connect failed");
}

fn dialed(url: &str) -> Client {
	Client::new().with_url(url.parse().unwrap())
}

#[test]
fn setup_path_is_the_request_target() {
	// An empty path and an absent one both mean the server's default, so we send
	// neither. A peer on published lite-05 rejects an empty value outright.
	let cases = [
		("unix:///run/moq.sock?path=/room", Some("/room")),
		("unix:///run/moq.sock?path=room", Some("/room")),
		("unix:///run/moq.sock?path=/my+room", Some("/my%20room")),
		("unix:///run/moq.sock?path=/caf%C3%A9", Some("/caf%C3%A9")),
		("unix:///run/moq.sock?path=/a%252Fb%23", Some("/a%2Fb%23")),
		("moqt://relay/room?user=auth0|abc", Some("/room?user=auth0%7Cabc")),
		("moqt://relay/[room]/%2f?x=%zz", Some("/%5Broom%5D/%2f?x=%25zz")),
		// The whole resource path is one form-encoded value, so a `?query` inside it
		// arrives percent-encoded and comes back out whole.
		("unix:///run/moq.sock?path=/room%3Fjwt%3Dabc", Some("/room?jwt=abc")),
		("unix:///run/moq.sock?path=", None),
		("unix:///run/moq.sock", None),
		("tcp://localhost:4443/room?jwt=abc", Some("/room?jwt=abc")),
		("tcp://localhost:4443", None),
		("moqt://relay.example.com/anon?jwt=abc", Some("/anon?jwt=abc")),
		("moql://relay.example.com/anon", Some("/anon")),
		("moqt://relay.example.com", None),
		(
			"iroh://k5lnrlndqpqcgh4d5nhbnbnhcyrgvw6ttxwrsvsu4nlt6foorxaa/",
			Some("/"),
		),
		// The fragment is processed by the client and never sent (draft-22 6.1.1).
		("moqt://relay.example.com/anon?jwt=abc#pos:12", Some("/anon?jwt=abc")),
		// A trailing `?` is an empty query, not a query.
		("moqt://relay.example.com/anon?", Some("/anon")),
		("moqt://relay.example.com?", None),
	];

	for (url, want) in cases {
		let client = dialed(url);
		assert_eq!(
			client.setup_path(crate::transport::Address::Setup).as_deref(),
			want,
			"{url}"
		);
		// The transport's own request URI carries the target: a SETUP path is a violation.
		assert_eq!(client.setup_path(crate::transport::Address::Uri), None, "{url}");
	}
	assert_eq!(Client::new().setup_path(crate::transport::Address::Setup), None);
}

#[test]
fn setup_authority_is_only_for_moqt() {
	let cases = [
		("moqt://relay.example.com/anon?jwt=abc", Some("relay.example.com")),
		("moqt://relay.example.com:4443/anon", Some("relay.example.com:4443")),
		("moqt://[::1]:4443", Some("[::1]:4443")),
		// Userinfo is a credential, and never goes on the wire.
		(
			"moqt://user:pass@relay.example.com:4443",
			Some("relay.example.com:4443"),
		),
		// A hostless URL has no authority to send.
		("moqt:///anon", None),
		// Only the draft's `moqt://` scheme is required to send it.
		("moql://relay.example.com", None),
		("tcp://relay.example.com:4443", None),
		("iroh://k5lnrlndqpqcgh4d5nhbnbnhcyrgvw6ttxwrsvsu4nlt6foorxaa", None),
	];

	for (url, want) in cases {
		let client = dialed(url);
		assert_eq!(
			client.setup_authority(crate::transport::Address::Setup).as_deref(),
			want,
			"{url}"
		);
		assert_eq!(client.setup_authority(crate::transport::Address::Uri), None, "{url}");
	}
}

#[kio::test]
async fn alpn_lite_falls_back_to_moql_setup_and_switches_version_post_setup() {
	run_alpn_lite_fallback_case(Some(ALPN_LITE)).await;
}

#[kio::test]
async fn no_alpn_falls_back_to_moql_setup_and_switches_version_post_setup() {
	run_alpn_lite_fallback_case(None).await;
}

#[test]
fn lite_session_warns_once_on_transport_failure() {
	use crate::transport::CloseKind;
	for (kind, expected) in [(CloseKind::Transport, 1), (CloseKind::IdleTimeout, 0)] {
		let mut fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
		Arc::get_mut(&mut fake.state).unwrap().failure = Some(kind);
		let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
		let now = crate::clock::Instant::now();
		let (session, mut driver) = pollster::block_on(client.connect(now, fake)).unwrap();
		let warnings = crate::test_tracing::capture(tracing::Level::WARN, || {
			let _ = driver.poll(now, &kio::Waiter::noop());
			let _ = driver.poll(now, &kio::Waiter::noop());
		});
		assert!(session.poll_closed(&kio::Waiter::noop()).is_ready());
		assert_eq!(warnings.len(), expected, "{kind:?}: {warnings:?}");
	}
}

// No executor is running: only explicitly polling the driver may process
// a session close, and the driver must not retain a session handle.
#[test]
fn driver_is_caller_polled_and_holds_no_session() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());

	let runtime = crate::clock::Deadlines::new(crate::clock::Instant::now());
	let (session, mut driver) = pollster::block_on(client.connect(runtime.now(), fake.clone())).unwrap();
	assert_eq!(session.version(), Version::lite(lite::Version::Lite04));

	// Construction leaves the driver idle until the caller polls it.
	assert!(driver.poll(runtime.now(), &kio::Waiter::noop()).is_ok());

	// The caller drops their only session clone; the machine observes the
	// last handle going away and closes the transport.
	drop(session);
	assert!(fake.state.close_events.read().is_empty());
	let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	assert_eq!(fake.state.close_events.read()[0].0, SessionError::Cancel.to_code());
}

// Clones share the connection: the transport closes on the LAST drop, and
// abort() closes it explicitly (first close wins). Both are relayed through
// the machine, so each takes a tick to land.
#[test]
fn session_clones_share_the_close() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());

	let runtime = crate::clock::Deadlines::new(crate::clock::Instant::now());
	let (session, mut driver) = pollster::block_on(client.connect(runtime.now(), fake.clone())).unwrap();
	let clone = session.clone();

	// One clone dropping does nothing while another is alive.
	drop(session);
	assert!(fake.state.close_events.read().is_empty());
	let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	assert!(fake.state.close_events.read().is_empty());

	clone.abort(Error::Stream(crate::StreamError::Cancel));
	let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	assert_eq!(fake.state.close_events.read()[0].0, SessionError::Cancel.to_code());

	// And the machine publishes the transport's terminal error, which is
	// what `closed()` reports.
	let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	pollster::block_on(clone.closed());

	// The final drop requests no second close: the handle-side close is once.
	let closes = fake.state.close_events.read().len();
	drop(clone);
	let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	assert_eq!(fake.state.close_events.read().len(), closes);
}

// A transport that only knows this side closed it leaves the reason to the session,
// which reports it from `closed()` and records it in the session's stats.
#[test]
fn a_local_close_reports_this_sides_reason() {
	use crate::stats::{Failure, Failures, Registry, Tier};
	let ended = |abort: Error| {
		let registry = Registry::new(Default::default());
		let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
		let client = Client::new()
			.with_versions(Version::lite(lite::Version::Lite04).into())
			.with_stats(
				registry
					.tier(Tier::default())
					.session(crate::stats::SessionInfo::new(crate::Path::from_static("root"))),
			);
		let runtime = crate::clock::Deadlines::new(crate::clock::Instant::now());
		let (session, mut driver) = pollster::block_on(client.connect(runtime.now(), fake)).unwrap();
		session.abort(abort);
		// One poll closes the transport, the next publishes how it ended.
		let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
		let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
		let err = pollster::block_on(session.closed());
		drop((client, session, driver));
		(err, registry.snapshot().sessions()[0].1.sessions_failed)
	};

	let (err, failed) = ended(Error::Expired);
	assert!(matches!(err, Error::Expired), "{err:?}");
	assert_eq!(failed.count(Failure::Expired), 1);

	// Anything the peer is told is "no error" is a clean close.
	let (err, failed) = ended(Error::GoingAway);
	assert!(matches!(err, Error::Session(SessionError::Cancel)), "{err:?}");
	assert_eq!(failed, Failures::default());
}

/// A task that closes the transport itself, as a protocol violation on one request does,
/// is the session's reason even when the transport reports only a local close, and it
/// wins over whatever closes it after.
#[test]
fn a_task_close_is_the_sessions_reason() {
	use crate::stats::{Failure, Registry, Tier};
	use crate::transport::poll::Session as _;
	let registry = Registry::new(Default::default());
	let client = Client::new()
		.with_versions(Version::lite(lite::Version::Lite04).into())
		.with_stats(
			registry
				.tier(Tier::default())
				.session(crate::stats::SessionInfo::new(crate::Path::from_static("root"))),
		);
	let runtime = crate::clock::Deadlines::new(crate::clock::Instant::now());
	let task = Transport::new(FakeSession::new(Some(ALPN_LITE_04), Vec::new()));
	let (session, mut driver) = pollster::block_on(client.connect_boxed(runtime.now(), task.clone())).unwrap();
	task.close(SessionError::ProtocolViolation.to_code(), "malformed");
	session.abort(Error::Stream(crate::StreamError::App(7)));
	let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	let err = pollster::block_on(session.closed());
	assert!(
		matches!(err, Error::Session(SessionError::ProtocolViolation)),
		"{err:?}"
	);
	drop((client, session, driver));
	let failed = registry.snapshot().sessions()[0].1.sessions_failed;
	assert_eq!(failed.count(Failure::ProtocolViolation), 1, "{failed:?}");
	assert_eq!(failed.count(Failure::Application), 0, "{failed:?}");
}

// Dropping the driver instead of running it tears the session
// down: the machine was the only transport holder, and `closed()` resolves
// rather than parking forever on a machine nobody polls.
#[test]
fn dropped_driver_resolves_closed() {
	for polled in [false, true] {
		let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
		let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
		let runtime = crate::clock::Deadlines::new(crate::clock::Instant::now());
		let (session, mut driver) = pollster::block_on(client.connect(runtime.now(), fake)).unwrap();
		if polled {
			assert!(driver.poll(runtime.now(), &kio::Waiter::noop()).is_ok());
		}
		drop(driver);
		assert!(matches!(
			pollster::block_on(session.closed()),
			Error::Session(SessionError::Cancel)
		));
	}
}

#[test]
fn driver_panic_is_published_before_the_executor_drops_it() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
	let runtime = crate::clock::Deadlines::new(crate::clock::Instant::now());
	let (session, mut driver) = pollster::block_on(client.connect(runtime.now(), fake.clone())).unwrap();
	fake.state
		.panic_on_poll
		.store(true, std::sync::atomic::Ordering::Relaxed);
	let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
		let _ = driver.poll(runtime.now(), &kio::Waiter::noop());
	}));
	assert!(panic.is_err(), "the owner must still receive the panic");
	assert!(matches!(
		futures_util::FutureExt::now_or_never(session.closed()),
		Some(Error::Transport(message)) if message == "session driver panicked"
	));
	// Even a caller that catches the panic cannot resume the damaged session.
	assert!(matches!(
		driver.poll(runtime.now(), &kio::Waiter::noop()),
		Err(Error::Transport(_))
	));
	drop(driver); // outside unwinding, as an executor's catch_unwind drops a failed future
	assert!(matches!(pollster::block_on(session.closed()), Error::Transport(_)));
}

// `stats()` reads the machine's latest sample and primes the sampler, so a
// periodic poller observes fresh counters without consuming the bandwidth
// channel.
#[kio::test]
async fn stats_reads_prime_the_sampler() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
	fake.set_send_rate(Some(1_000_000));

	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
	let (session, driver) = client.connect(kio::clock::now(), fake.clone()).await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));

	// The construction-time snapshot, before the machine sampled anything.
	assert_eq!(
		session.stats().estimated_send_rate,
		Some(crate::bandwidth::Rate::from_bps(1_000_000))
	);

	// That read was demand: the machine keeps sampling while stats are read,
	// so the new rate shows up within an interval (paused time auto-advances).
	fake.set_send_rate(Some(2_000_000));
	while session.stats().estimated_send_rate != Some(crate::bandwidth::Rate::from_bps(2_000_000)) {
		kio::clock::sleep(std::time::Duration::from_millis(10)).await;
	}
}

#[kio::test]
async fn credit_only_stats_leave_byte_totals_unknown() {
	for &version in Version::ALL {
		let setup = if version.alpn() == ALPN_LITE {
			mock_server_setup(version)
		} else {
			Vec::new()
		};
		let mut fake = FakeSession::new(Some(version.alpn()), setup);
		let wire = crate::transport::Wire::without_bytes();
		wire.set_credit_stalls(2, std::time::Duration::from_millis(3));
		Arc::get_mut(&mut fake.state).unwrap().wire = wire;
		let client = Client::new().with_versions(version.into());
		let (session, _driver) = client.connect(kio::clock::now(), fake).await.unwrap();
		let stats = session.stats();
		assert_eq!(stats.credit_stalls, Some(2));
		assert_eq!((stats.bytes_sent, stats.bytes_received), (None, None));
	}
}

// Sampling stops when the supervisor ends, but `stats()` keeps serving its
// cell, so the last thing the supervisor does is take a final snapshot.
// Without one, "what did that session move?" asked at teardown answers with
// the construction-time snapshot: this backend reports no send rate, so
// there is no bandwidth consumer keeping the sampler ticking, and the test
// never reads stats while the session is live.
#[kio::test]
async fn stats_capture_the_final_counters() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
	fake.set_send_rate(None);
	fake.set_sent_bytes(0);

	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
	let (session, driver) = client.connect(kio::clock::now(), fake.clone()).await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));
	assert!(
		session.send_bandwidth().is_none(),
		"no send-rate estimate, so nothing samples on its own"
	);

	fake.set_sent_bytes(4242);

	session.abort(Error::Stream(crate::StreamError::Cancel));
	session.closed().await;

	assert_eq!(
		session.stats().bytes_sent,
		Some(4242),
		"the closing snapshot must carry the session's final counters"
	);
}

// The send-bandwidth sampler lives inside the driver: it samples as soon as a
// consumer exists and keeps sampling on its interval. Simulated time makes
// the interval fire deterministically.
#[kio::test]
async fn send_bandwidth_samples_while_the_driver_runs() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new());
	fake.set_send_rate(Some(1_000_000));

	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
	let (session, driver) = client.connect(kio::clock::now(), fake.clone()).await.unwrap();
	let mut bandwidth = session.send_bandwidth().expect("backend reports an estimate");
	assert_eq!(
		bandwidth.peek(),
		Some(crate::bandwidth::Rate::from_bps(1_000_000)),
		"the estimate is readable before the sampler first runs"
	);
	kio::clock::sim::spawn(crate::clock::run(driver));

	assert_eq!(
		bandwidth.changed().await.unwrap(),
		Some(crate::bandwidth::Rate::from_bps(1_000_000))
	);

	// This transport has no probe sender, so its reservation gets the full estimate.
	let (_broadcast, track) = reservable();
	let reserved = session
		.allocator()
		.reserve(&track.demand(), crate::bandwidth::Rate::from_bps(4_000_000));
	assert_eq!(reserved.rate(), bandwidth.peek());
	assert!(!reserved.consume().probed());

	// A later change is picked up by the next interval tick.
	fake.set_send_rate(Some(2_000_000));
	assert_eq!(
		bandwidth.changed().await.unwrap(),
		Some(crate::bandwidth::Rate::from_bps(2_000_000))
	);
}

/// A track to reserve against, with the broadcast keeping it alive.
fn reservable() -> (crate::broadcast::Producer, crate::track::Producer) {
	let broadcast = crate::broadcast::Info::default().produce();
	let track = broadcast.create_track("t", crate::track::Info::timed()).unwrap();
	(broadcast, track)
}

/// Run the driver until the sender's target reads `bps`.
async fn probes_to(fake: &FakeSession, bps: u64) {
	while fake.probe_target() != bps {
		kio::clock::sleep(std::time::Duration::from_millis(1)).await;
	}
}

// The session probes for every reservation on its allocator, demanded or not: a
// stopped rendition loses its viewers, and still has to be funded to resume.
#[kio::test]
async fn the_sender_probes_to_the_reservations() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new()).with_probe();
	fake.set_send_rate(Some(1_000_000));

	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
	let (session, driver) = client.connect(kio::clock::now(), fake.clone()).await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));
	let bandwidth = session.allocator();

	let (_watched_broadcast, watched) = reservable();
	let _sub = watched.subscribe(None);
	let watched = bandwidth.reserve(&watched.demand(), crate::bandwidth::Rate::from_bps(4_000_000));
	probes_to(&fake, 5_000_000).await;

	assert_eq!(watched.rate(), Some(crate::bandwidth::Rate::from_bps(800_000)));
	assert_eq!(
		session.send_bandwidth().unwrap().peek(),
		Some(crate::bandwidth::Rate::from_bps(1_000_000))
	);

	let (_idle_broadcast, idle) = reservable();
	let idle = bandwidth.reserve(&idle.demand(), crate::bandwidth::Rate::from_bps(1_000_000));
	probes_to(&fake, 6_250_000).await;

	idle.update(crate::bandwidth::Rate::from_bps(2_000_000));
	probes_to(&fake, 7_500_000).await;

	drop(watched);
	probes_to(&fake, 2_500_000).await;
	drop(idle);
	probes_to(&fake, 0).await;
}

// An override replaces the sum, zero turns probing off, and clearing it follows the
// reservations again.
#[kio::test]
async fn an_override_replaces_the_reservations() {
	let fake = FakeSession::new(Some(ALPN_LITE_04), Vec::new()).with_probe();
	let client = Client::new().with_versions(Version::lite(lite::Version::Lite04).into());
	let (session, driver) = client.connect(kio::clock::now(), fake.clone()).await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));
	let bandwidth = session.allocator();

	let (_broadcast, track) = reservable();
	let _reserved = bandwidth.reserve(&track.demand(), crate::bandwidth::Rate::from_bps(4_000_000));
	probes_to(&fake, 5_000_000).await;

	bandwidth.set_target(Some(crate::bandwidth::Rate::ZERO));
	probes_to(&fake, 0).await;

	bandwidth.set_target(Some(crate::bandwidth::Rate::from_bps(10_000_000)));
	probes_to(&fake, 10_000_000).await;

	bandwidth.set_target(None);
	probes_to(&fake, 5_000_000).await;
}

// A reconnecting caller dials every session with one allocator, so a reservation
// taken before the reconnect still moves the next session's target.
#[kio::test]
async fn a_reconnect_keeps_following_the_reservations() {
	let bandwidth = crate::bandwidth::Allocator::default();
	let client = Client::new()
		.with_versions(Version::lite(lite::Version::Lite04).into())
		.with_allocator(bandwidth.clone());

	let (_broadcast, track) = reservable();
	let reserved = bandwidth.reserve(&track.demand(), crate::bandwidth::Rate::from_bps(4_000_000));

	let first = FakeSession::new(Some(ALPN_LITE_04), Vec::new()).with_probe();
	let (session, driver) = client.connect(kio::clock::now(), first.clone()).await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));
	probes_to(&first, 5_000_000).await;
	session.abort(Error::Stream(crate::StreamError::Cancel));
	session.closed().await;
	drop(session);

	let second = FakeSession::new(Some(ALPN_LITE_04), Vec::new()).with_probe();
	let (_session, driver) = client.connect(kio::clock::now(), second.clone()).await.unwrap();
	kio::clock::sim::spawn(crate::clock::run(driver));
	probes_to(&second, 5_000_000).await;

	reserved.update(crate::bandwidth::Rate::from_bps(3_000_000));
	probes_to(&second, 3_750_000).await;
	assert_eq!(
		first.probe_target(),
		5_000_000,
		"a closed session's sender is left alone"
	);
}
