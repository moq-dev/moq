mod clean_end;
mod connected;
mod ffmpeg;
mod lite;
mod references;
mod shared_port;
mod sync;
#[cfg(all(
	target_os = "linux",
	any(
		target_arch = "x86_64",
		target_arch = "aarch64",
		target_arch = "riscv64",
		target_arch = "loongarch64",
		target_arch = "powerpc64"
	)
))]
mod uring;
mod wire;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::time::Duration;

use axum::Router;
use bytes::Bytes;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::codec::{Bridge, Frame, Track};
use crate::peer::Offer;
use crate::{Client, Server, server};
use moq_mux::catalog::Stream as _;

const TIMEOUT: Duration = Duration::from_secs(10);
const OPUS_PACKET: &[u8] = &[0xfc, 0xff, 0xfe];
const OLD_PACKET: &[u8] = &[0xfc, 0x01, 0x02];
const NEW_PACKET: &[u8] = &[0xfc, 0x99, 0x99];

/// Serve `app` on a loopback port.
async fn serve(app: Router) -> std::net::SocketAddr {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
		.await
		.expect("bind HTTP listener");
	let address = listener.local_addr().expect("HTTP listener address");
	tokio::spawn(async move { axum::serve(listener, app).await.expect("serve HTTP") });
	address
}

/// A server on a UDP port of its own.
async fn bind() -> Server {
	Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap()
}

/// An accepted or dialed session's task.
type Session = JoinHandle<crate::Result<()>>;

/// A server that publishes offers POSTed to `/whip/{path}` into `origin`, and plays from it to
/// those POSTed to `/whep/{path}`.
struct Gateway {
	server: Server,
	address: std::net::SocketAddr,
	/// Each accepted session's resource id and task.
	sessions: mpsc::Receiver<(String, Session)>,
}

impl Gateway {
	async fn new(origin: &moq_net::origin::Producer) -> Self {
		Self::on(bind().await, origin, None).await
	}

	/// The same on `server`, each publisher under `rate`.
	async fn on(server: Server, origin: &moq_net::origin::Producer, rate: Option<moq_net::bandwidth::Limit>) -> Self {
		type Path = axum::extract::Path<(String, String)>;
		let (accepted, sessions) = mpsc::channel(1);
		let (gateway, origin) = (server.clone(), origin.clone());
		let accept = async move |axum::extract::Path((role, name)): Path, offer: String| {
			let path = moq_net::Path::new(&name).unwrap();
			let response = if role == "whip" {
				let mut request = server::whip::Request::new(&origin, path, &offer);
				request.rate = rate;
				server::whip::accept(&gateway, request).await
			} else {
				let subscriber = origin.consume();
				server::whep::accept(&gateway, server::whep::Request::new(&subscriber, path, &offer)).await
			}
			.unwrap();
			let (id, answer) = (response.resource_id.clone(), response.answer.clone());
			let location = format!("/{role}/{name}/{id}");
			accepted.send((id, tokio::spawn(response.run()))).await.unwrap();
			([(axum::http::header::LOCATION, location)], answer)
		};
		let address = serve(Router::new().route("/{role}/{name}", axum::routing::post(accept))).await;
		Self {
			server,
			address,
			sessions,
		}
	}

	fn url(&self, path: &str) -> url::Url {
		format!("http://{}/{path}", self.address).parse().unwrap()
	}

	/// The next session it accepts.
	async fn accepted(&mut self) -> (String, Session) {
		kio::clock::timeout(TIMEOUT, self.sessions.recv())
			.await
			.expect("negotiation timed out")
			.unwrap()
	}

	async fn session(&mut self) -> Session {
		self.accepted().await.1
	}
}

/// Subscribe to the first Opus rendition in `broadcast`'s catalog.
async fn opus_output(broadcast: &moq_net::broadcast::Consumer) -> Track {
	let mut catalogs = moq_mux::catalog::Consumer::<()>::new(broadcast, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.expect("output catalog track");
	let catalog = kio::clock::timeout(TIMEOUT, catalogs.next())
		.await
		.expect("output catalog timed out")
		.expect("read output catalog")
		.expect("output catalog ended")
		.value;
	let (track_name, config) = catalog.audio.renditions.iter().next().expect("output Opus rendition");
	let track = broadcast
		.track(track_name)
		.expect("output Opus track")
		.subscribe(None)
		.await
		.expect("subscribe to output Opus track");
	Track::opus(track, config).expect("output Opus container")
}

/// The broadcast `path` of `origin`, once it is announced.
async fn follow(origin: &moq_net::origin::Producer, path: &str) -> moq_net::broadcast::Consumer {
	let mut following = origin.consume().follow(path, None).unwrap();
	following.available().await.unwrap().unwrap()
}

/// The catalog of `broadcast`, group by group.
async fn listing(broadcast: &moq_net::broadcast::Consumer) -> moq_net::track::Subscriber {
	let track = broadcast.track(hang::Catalog::DEFAULT_NAME).unwrap();
	track.subscribe(None).await.unwrap()
}

/// Push the broadcast `source` of `origin` to `url`.
async fn publish(origin: &moq_net::origin::Producer, url: url::Url) -> Session {
	publish_with(origin, url, Default::default()).await
}

/// The same with `options`.
async fn publish_with(
	origin: &moq_net::origin::Producer,
	url: url::Url,
	options: crate::client::PublishOptions,
) -> Session {
	let source = origin.consume();
	let broadcast = source.request("source", None).await.unwrap();
	let source = moq_mux::Source::new(source, broadcast);
	tokio::spawn(async move { Client::new().unwrap().publish_with_options(url, source, options).await })
}

/// Pull `url` into the broadcast `output` of `origin`.
fn pull(origin: &moq_net::origin::Producer, url: url::Url, ingest: moq_mux::Ingest) -> Session {
	let origin = origin.clone();
	tokio::spawn(async move {
		let mut pull = crate::client::Pull::new(url, &origin, moq_net::Path::from_static("output"));
		pull.ingest = ingest;
		Client::new().unwrap().pull_ingest(pull).await
	})
}

/// Pull `url` into a fresh broadcast.
async fn view(url: url::Url, ingest: moq_mux::Ingest) -> (Session, moq_net::broadcast::Consumer) {
	let origin = moq_tokio::origin::spawn();
	let viewer = pull(&origin, url, ingest);
	(viewer, follow(&origin, "output").await)
}

/// A bare str0m WHEP viewer of an audio line alone. This observes RTP directly, before
/// conversion back to MoQ.
struct RawView {
	/// Drives it, ending with the server's close.
	task: JoinHandle<()>,
	/// Each payload it receives, until the task ends.
	payloads: mpsc::UnboundedReceiver<Vec<u8>>,
	client_hellos: Arc<AtomicUsize>,
}

impl RawView {
	async fn new(url: url::Url) -> Self {
		let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
		Self::on(url, Arc::new(udp)).await
	}

	async fn on(url: url::Url, udp: Arc<tokio::net::UdpSocket>) -> Self {
		use str0m::media::{Direction, MediaKind};

		let local = udp.local_addr().unwrap();
		let socket = crate::ice::Socket::new(udp.clone(), vec![local], crate::ice::reader(udp)).unwrap();
		let client_hellos = socket.client_hellos();
		let config = crate::session::rtc_config();
		let (offer, sdp) = Offer::new(config, socket, &[(MediaKind::Audio, Direction::RecvOnly)]);
		let client = Client::new().unwrap();
		let res = client.exchange(&url, sdp, None).await.unwrap();
		let (answer, _) = client.answer(res).await.unwrap();
		let mut agent = offer.accept(answer);

		let (tx, payloads) = mpsc::unbounded_channel();
		let task = tokio::spawn(async move {
			loop {
				match agent.next().await {
					Ok(str0m::Event::MediaData(data)) => tx.send(data.data.to_vec()).unwrap(),
					Ok(_) => {}
					Err(crate::ice::Error::Closed) => return,
					Err(err) => panic!("the viewer failed: {err:?}"),
				}
			}
		});
		Self {
			task,
			payloads,
			client_hellos,
		}
	}
}

/// What a test watches play: a raw WHEP viewer's payloads, or a track's.
trait Viewer {
	/// The next payload, or `None` once the viewer closed.
	async fn played(&mut self) -> Option<Vec<u8>>;
}

impl Viewer for RawView {
	async fn played(&mut self) -> Option<Vec<u8>> {
		kio::clock::timeout(TIMEOUT, self.payloads.recv())
			.await
			.expect("the viewer neither received nor closed")
	}
}

impl Viewer for Track {
	async fn played(&mut self) -> Option<Vec<u8>> {
		let frame = kio::clock::timeout(TIMEOUT, self.next())
			.await
			.expect("output Opus packet timed out")
			.expect("read output Opus packet")?;
		Some(frame.payload.to_vec())
	}
}

/// The next payload `viewer` plays other than `stale`, or `None` once it closed.
async fn fresh(viewer: &mut impl Viewer, stale: Option<&[u8]>) -> Option<Vec<u8>> {
	loop {
		let played = viewer.played().await?;
		if Some(played.as_slice()) != stale {
			return Some(played);
		}
	}
}

/// An Opus identity of the broadcast `source`, which keeps sending while a test waits on its
/// viewer, as a live one does.
/// Each packet's group ends whole where the packet does, so a paused source's last one
/// ages out before a session that connects past its delay budget reads it, which a loaded
/// host does to the first packet as readily as a later one.
///
/// Dropping it kills the identity the way a dropped publisher session does.
struct Source {
	bridge: Option<Box<dyn Bridge>>,
	catalog: moq_mux::catalog::Producer,
	/// Announces the broadcast until this drops.
	_route: moq_net::origin::Route,
	/// The next packet's timestamp.
	at: Duration,
	/// What it last sent live, which may still be in flight after its viewer played it.
	sent: Option<&'static [u8]>,
	finished: Option<crate::codec::Finished>,
}

impl Source {
	/// How far apart it sends packets, in both media time and wall time.
	const STEP: Duration = Duration::from_millis(20);

	fn new(origin: &moq_net::origin::Producer) -> Self {
		Self::with_identity(origin, moq_net::Identity::random())
	}

	fn with_identity(origin: &moq_net::origin::Producer, identity: moq_net::Identity) -> Self {
		let options = moq_net::origin::RouteOptions::default().with_identity(identity, 0);
		let route = origin.route("source", options).unwrap();
		let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
		Self::on(route, catalog)
	}

	/// An Opus rendition of `route`'s broadcast.
	fn on(route: moq_net::origin::Route, catalog: moq_mux::catalog::Producer) -> Self {
		let bridge = crate::codec::opus::Bridge::new(route.broadcast().clone(), catalog.clone(), 48_000, 2).unwrap();
		Self {
			bridge: Some(Box::new(bridge)),
			catalog,
			_route: route,
			at: Self::STEP,
			sent: None,
			finished: None,
		}
	}

	/// Take the path over with a fresh identity, returning once the origin serves it.
	async fn take_over(origin: &moq_net::origin::Producer) -> Self {
		let identity = moq_net::Identity::random();
		let mut identities = origin.consume().follow("source", identity.clone()).unwrap();
		let mut new = Self::with_identity(origin, identity);
		new.push(NEW_PACKET);
		let started = kio::clock::timeout(TIMEOUT, identities.available())
			.await
			.expect("the replacement never took over")
			.unwrap();
		assert!(started.is_some());
		new
	}

	/// Send `payload` once.
	fn push(&mut self, payload: &'static [u8]) {
		let frame = Frame {
			timestamp_us: self.at.as_micros() as u64,
			payload: Bytes::from_static(payload),
		};
		self.bridge.as_mut().expect("finished").push(frame).unwrap();
		self.at += Self::STEP;
	}

	/// Send `payload` every [`Self::STEP`] until `viewer` plays something other than an earlier
	/// live payload, and require that to be it. Repeating the last payload skips nothing.
	async fn play(&mut self, payload: &'static [u8], viewer: &mut impl Viewer) {
		let stale = self.sent.filter(|sent| *sent != payload);
		let played = self.until(payload, fresh(viewer, stale)).await;
		assert_eq!(played.as_deref(), Some(payload));
	}

	/// Send `payload` every [`Self::STEP`] until `done` resolves, and return its output.
	async fn until<T>(&mut self, payload: &'static [u8], done: impl Future<Output = T>) -> T {
		self.sent = Some(payload);
		tokio::pin!(done);
		loop {
			self.push(payload);
			tokio::select! {
				output = &mut done => return output,
				_ = kio::clock::sleep(Self::STEP) => {}
			}
		}
	}

	/// End the track cleanly after `payload`, still serving it.
	fn finish(&mut self, payload: &'static [u8]) {
		self.push(payload);
		self.finished = Some(self.bridge.take().expect("finished").finish().unwrap());
	}
}

/// An origin with a [`Source`] that has sent its first packet, for sessions on real sockets.
fn live() -> (moq_net::origin::Producer, Source) {
	kio::clock::host_time();
	let origin = moq_tokio::origin::spawn();
	let mut source = Source::new(&origin);
	source.push(OPUS_PACKET);
	source.sent = Some(OPUS_PACKET);
	(origin, source)
}

/// An ingest that serves what it finished until the test stops it.
fn lingering() -> moq_mux::Ingest {
	let mut ingest = moq_mux::Ingest::default();
	ingest.linger = TIMEOUT * 100;
	ingest
}

/// A WHEP view and a WHIP push stay on the identity their session resolved: a publisher taking
/// over the path never reaches it, so the session never resets its timestamps or codec state, and
/// it fails once that identity's route dies.
#[tokio::test]
async fn a_session_stays_on_its_identity_until_the_route_dies() {
	for push in [false, true] {
		let (origin, mut source) = live();
		let mut gateway = Gateway::new(&origin).await;
		let (session, output) = if push {
			let pushed = publish(&origin, gateway.url("whip/ingested")).await;
			(pushed, follow(&origin, "ingested").await)
		} else {
			let (_viewer, output) = view(gateway.url("whep/source"), Default::default()).await;
			(gateway.session().await, output)
		};
		let mut played = opus_output(&output).await;
		source.play(OPUS_PACKET, &mut played).await;

		let _new = Source::take_over(&origin).await;
		source.play(OLD_PACKET, &mut played).await;

		drop(source);
		let ended = kio::clock::timeout(TIMEOUT, session)
			.await
			.expect("the session outlived its route")
			.unwrap();
		assert!(ended.is_err(), "the session ended cleanly");
	}
}

/// A broadcast that ends cleanly ends its WHEP sessions once they have sent what they hold,
/// closing the peer connection so the viewer learns to reconnect rather than freeze. So it does
/// for a viewer that joined once the catalog ended, while a track still sent.
#[tokio::test]
async fn a_whep_viewer_ends_with_its_broadcast() {
	for catalog_ended in [false, true] {
		let (origin, mut source) = live();
		if catalog_ended {
			source.catalog.finish().unwrap();
		}
		let mut gateway = Gateway::new(&origin).await;
		let mut viewer = RawView::new(gateway.url("whep/source")).await;
		let session = gateway.session().await;
		source.play(OPUS_PACKET, &mut viewer).await;

		// The publisher's final packet, then its clean end, as an RTMP `deleteStream` does.
		source.finish(NEW_PACKET);
		if !catalog_ended {
			source.catalog.finish().unwrap();
		}
		assert_eq!(
			fresh(&mut viewer, Some(OPUS_PACKET)).await.as_deref(),
			Some(NEW_PACKET),
			"the final packet was lost"
		);
		assert_eq!(
			fresh(&mut viewer, Some(OPUS_PACKET)).await,
			None,
			"the viewer was not closed"
		);
		// The payloads also end if the viewer panicked, so only its task tells a clean close.
		kio::clock::timeout(TIMEOUT, viewer.task)
			.await
			.expect("the viewer outlived its payloads")
			.expect("the viewer failed");
		kio::clock::timeout(TIMEOUT, session)
			.await
			.expect("the session outlived its broadcast")
			.unwrap()
			.expect("the session ended cleanly");
	}
}

/// A viewer re-offering from the address its abandoned session still holds plays on its
/// new session: its answer to the new session's check proves the address, which moves once ICE
/// connects there. A first DTLS flight between the two reaches the new session, so it plays without
/// resending its ClientHello.
#[tokio::test]
async fn a_reoffer_from_the_same_address_plays() {
	let (origin, mut source) = live();
	let mut gateway = Gateway::new(&origin).await;
	let udp = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let mut old = RawView::on(gateway.url("whep/source"), udp.clone()).await;
	let _old_session = gateway.session().await;
	source.play(OPUS_PACKET, &mut old).await;

	// The peer drops its connection without a word, then offers again from the same address.
	old.task.abort();
	let _ = old.task.await;
	let mut new = RawView::on(gateway.url("whep/source"), udp).await;
	let _new_session = gateway.session().await;
	source.play(OPUS_PACKET, &mut new).await;
	assert_eq!(
		new.client_hellos.load(Relaxed),
		1,
		"the first flight was lost and retransmitted"
	);
}

/// A capped WHIP session sends its publisher REMB at nine tenths of the cap, follows a
/// live update at once, lifts the ceiling with the cap, and leaves a publisher under the
/// cap running.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_capped_whip_publisher_is_steered_by_remb() {
	use moq_net::bandwidth::{Cap, Limit, Rate};

	kio::clock::host_time(); // real sockets
	/// Wait for the logs to contain `line`: the REMB is only visible in the client's.
	async fn logged(line: &str) {
		kio::clock::timeout(TIMEOUT, async {
			while !logs_contain(line) {
				kio::clock::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("never logged {line}"));
	}

	let origin = moq_tokio::origin::spawn();
	let route = origin.route("source", Default::default()).unwrap();
	let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let mut vp8 = crate::codec::vp8::Bridge::new(route.broadcast().clone(), catalog).unwrap();
	// A VP8 keyframe header for 320x240.
	vp8.push(Frame {
		timestamp_us: 0,
		payload: Bytes::from_static(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
	})
	.unwrap();

	let rate = Limit::new(Cap::new(Rate::from_mbps(2)));
	let mut gateway = Gateway::on(bind().await, &origin, Some(rate.clone())).await;
	let pushed = publish(&origin, gateway.url("whip/ingested")).await;
	let session = gateway.session().await;

	logged("bps=1800000").await;
	rate.set(Cap::new(Rate::from_mbps(1)));
	logged("bps=900000").await;
	// Lifting the cap lifts the publisher's ceiling rather than leaving the last one.
	rate.set(None);
	logged(&format!("bps={}", 0x3ffff_u64 << 45)).await;
	assert!(!session.is_finished(), "a publisher under the cap was closed");
	assert!(!pushed.is_finished(), "a publisher under the cap stopped");
}

/// A publisher that ignores the steering, sending media past the cap plus its burst, is
/// closed with the typed error.
#[tokio::test]
async fn a_whip_publisher_past_its_cap_plus_burst_is_closed() {
	use moq_net::bandwidth::{Cap, Limit, Rate};

	// 8 kbps with a tenth of a second of burst allows 100 bytes up front.
	let cap = Cap::new(Rate::from_kbps(8)).with_burst(Duration::from_millis(100));
	const LOUD: &[u8] = &[0xfc; 1000];
	let (origin, mut source) = live();
	let mut gateway = Gateway::on(bind().await, &origin, Some(Limit::new(cap))).await;
	let _pushed = publish(&origin, gateway.url("whip/ingested")).await;
	let session = gateway.session().await;
	let ended = kio::clock::timeout(TIMEOUT, source.until(LOUD, session))
		.await
		.expect("the publisher past its cap stayed open")
		.unwrap();
	assert!(
		matches!(ended, Err(crate::Error::RateLimited { cap: rate }) if rate == cap.rate),
		"{ended:?}"
	);
}

#[tokio::test]
#[tracing_test::traced_test]
async fn whip_and_whep_round_trip_opus() {
	round_trip_opus(bind().await).await;
	assert!(logs_contain("whip client connected"));
	assert!(logs_contain("whep client connected"));
	for (scheme, path) in [("http", "/whip/ingested"), ("http", "/whep/ingested")] {
		let origin = format!("{scheme}://127.0.0.1");
		assert!(
			logs_contain(&format!("origin={origin}")),
			"client logs omitted {origin}"
		);
		assert!(!logs_contain(path), "client logs leaked path {path}");
	}
	for secret in ["jwt", "canary-7f3e", "user", "pass", "user:pass"] {
		assert!(!logs_contain(secret), "client logs leaked {secret}");
	}
}

#[tokio::test]
async fn whip_and_whep_round_trip_opus_over_ipv6() {
	let server = Server::bind("[::1]:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	round_trip_opus(server).await;
}

async fn round_trip_opus(server: Server) {
	let (source_origin, mut source) = live();
	let origin = moq_tokio::origin::spawn();
	let mut gateway = Gateway::on(server, &origin, None).await;

	// Credentials in the dialed URLs must never reach the client's connect logs.
	let secret = |path: &str| {
		let mut url = gateway.url(path);
		url.set_username("user").unwrap();
		url.set_password(Some("pass")).unwrap();
		url.set_query(Some("jwt=canary-7f3e"));
		url
	};
	let (whip, whep) = (secret("whip/ingested"), secret("whep/ingested"));
	// Each client call resolves once its session ends, so the test drives them aside.
	let _pushed = publish(&source_origin, whip).await;
	let (whip_id, whip_task) = gateway.accepted().await;

	let mut output = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut output, Default::default()).unwrap();
	let viewed = output.consume();
	#[expect(deprecated, reason = "exercise the caller-owned WHEP API until its removal")]
	let _pulled = tokio::spawn(async move { Client::new().unwrap().pull(whep, &output, &catalog).await });
	let (whep_id, whep_task) = gateway.accepted().await;
	source.play(OPUS_PACKET, &mut opus_output(&viewed).await).await;

	assert!(gateway.server.terminate(&whep_id));
	assert!(gateway.server.terminate(&whip_id));
	kio::clock::timeout(TIMEOUT, whep_task).await.unwrap().unwrap().unwrap();
	// The DELETE ended the ingest cleanly, so it serves the finished broadcast for the
	// linger; dropping the session, as an interrupt does, ends that at once.
	let ingested = origin.consume().request("ingested", None).await.unwrap();
	assert!(!ingested.is_closed(), "the finished ingest lingers");
	whip_task.abort();
	let stopped = kio::clock::timeout(TIMEOUT, whip_task).await.unwrap();
	assert!(stopped.unwrap_err().is_cancelled());
	assert!(ingested.is_closed(), "the interrupt closes the finished ingest");
	assert!(!gateway.server.terminate(&whip_id));
	assert!(!gateway.server.terminate(&whep_id));
}
