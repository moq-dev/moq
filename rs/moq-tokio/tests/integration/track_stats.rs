//! Over native QUIC, a session's per-track egress counts payload once the peer acknowledged
//! it, and never counts payload a group reset discarded before its acknowledgement came back.
//!
//! A shaper holds the subscriber's packets, acknowledgements included, while the payload
//! still flows to it, so the subscriber reading a frame proves it crossed the path while the
//! publisher cannot yet have heard it arrived, whatever the scheduling. The server takes its
//! stats context through [`moq_tokio::server::Request::with_stats`], as a relay does.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::{Timestamp, stats, track};
use moq_shaper::ingress::Direction;
use moq_tokio::quic::web;

use crate::receive_credit::{dial, rand_seed};

const TIMEOUT: Duration = Duration::from_secs(10);

/// The payload of the frame that counts.
const FRAME: usize = 1000;

/// The payload of the frame reset before its acknowledgement, apart from [`FRAME`] so the
/// counts tell which one landed.
const RESET: usize = 600;

/// What `session` sent on track `video` of `room`: subscriptions, bytes, frames, groups.
fn egress(session: &stats::Session) -> Option<(u64, u64, u64, u64)> {
	let entry = session.track(&moq_net::Path::from_static("room"), "video")?;
	let egress = entry.egress;
	Some((egress.subscriptions, egress.bytes, egress.frames, egress.groups))
}

/// The payload `registry`'s sessions put on the wire, acknowledged or not.
fn transmitted(registry: &stats::Registry) -> u64 {
	registry
		.snapshot()
		.sessions()
		.into_iter()
		.filter_map(|(_, presence)| presence.transmitted_bytes)
		.sum()
}

/// Wait until `read` returns `want`.
async fn settles<T: PartialEq + std::fmt::Debug>(read: impl Fn() -> T, want: T) {
	let settled = kio::clock::timeout(TIMEOUT, async {
		while read() != want {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await;
	assert!(settled.is_ok(), "settled at {:?}, not {want:?}", read());
}

/// The next group the subscriber receives.
async fn next_group(reader: &mut track::Subscriber) -> moq_net::group::Consumer {
	kio::clock::timeout(TIMEOUT, reader.recv_group())
		.await
		.expect("group timeout")
		.expect("receive a group")
		.expect("the track ended")
}

/// The next frame of `group`.
async fn next_frame(group: &mut moq_net::group::Consumer) -> Frame {
	kio::clock::timeout(TIMEOUT, group.read_frame())
		.await
		.expect("frame timeout")
		.expect("read a frame")
		.expect("the group ended")
}

async fn counts_acknowledged_payload(version: &str) {
	kio::clock::host_time(); // real QUIC sockets
	let _ = rind_rustls::default_provider().install_default();
	let version: moq_net::Version = version.parse().expect("version");

	let publisher = moq_tokio::origin::spawn();
	let route = publisher
		.route("room", moq_net::origin::RouteOptions::default())
		.expect("broadcast");
	let track = route
		.broadcast()
		.create_track(
			"video",
			track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.expect("track");

	let registry = stats::Registry::new(stats::Config::new().with_tracks(true));
	let stats = registry
		.tier(stats::Tier::default())
		.session(stats::SessionInfo::new(moq_net::Path::from_static("viewer")));

	let mut config = moq_tokio::listen::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.generate = vec!["localhost".into()];
	config.version = vec![version];
	let mut server = config
		.init(Default::default())
		.expect("init server")
		.listen()
		.await
		.expect("listen");
	let server_addr: std::net::SocketAddr = ([127, 0, 0, 1], server.local_addr().expect("addr").port()).into();
	let profile = moq_shaper::Profile::default();
	let shaper = moq_shaper::Shaper::bind(moq_shaper::Config {
		bind: "127.0.0.1:0".parse().unwrap(),
		target: server_addr,
		seed: rand_seed(),
		up: profile.clone(),
		down: profile,
	})
	.await
	.expect("start the shaper");
	let served = stats.clone();
	tokio::spawn(async move {
		let request = server.accept().await.expect("accept");
		let session = request
			.with_publisher(&publisher)
			.with_stats(served)
			.ok()
			.await
			.expect("session");
		let _ = session.closed().await;
	});

	let (_endpoint, conn) = dial(version, shaper.addr(), Default::default()).await;
	let subscriber = moq_tokio::origin::spawn();
	let (_client, driver) = moq_net::Client::new()
		.with_versions(version.into())
		.with_subscriber(subscriber.clone())
		.connect(moq_net::clock::Instant::now(), web::Session::raw(conn))
		.await
		.expect("client handshake");
	tokio::spawn(moq_net::clock::run(driver));

	let remote = kio::clock::timeout(TIMEOUT, subscriber.consume().follow("room", None).unwrap().available())
		.await
		.expect("resolve timeout")
		.expect("broadcast resolves")
		.unwrap();
	let mut reader = kio::clock::timeout(TIMEOUT, remote.track("video").unwrap().subscribe(None))
		.await
		.expect("subscribe timeout")
		.expect("subscribe");
	crate::wanted(track.demand()).await.expect("track open");
	settles(|| egress(&stats), Some((1, 0, 0, 0))).await;

	// Every packet the subscriber sends, acknowledgements included, waits at the shaper from
	// here, so nothing sent from here on can be acknowledged until it is released.
	let acks = shaper.hold(Direction::Up);

	// A frame the subscriber reads, so it crossed the path, then reset.
	let group = track.append_group(Frame::new(Timestamp::ZERO, vec![1; RESET])).unwrap();
	let mut reset = next_group(&mut reader).await;
	assert_eq!(next_frame(&mut reset).await.payload.len(), RESET, "{version}");
	assert_eq!(
		egress(&stats),
		Some((1, 0, 0, 0)),
		"{version}: counted before acknowledged"
	);
	group.abort();
	// The stream's writer bills what went out as it lets go of the reset stream, so from
	// here no acknowledgement can bill the frame. A moq-transport subscriber answers the
	// reset by fetching the rest of the group, which waits at the shaper too, so its read
	// can't tell.
	settles(|| transmitted(&registry), RESET as u64).await;

	// A frame the subscriber reads before its acknowledgement comes back.
	let at = Timestamp::from_millis(1).unwrap();
	track
		.append_group(Frame::new(at, vec![2; FRAME]))
		.unwrap()
		.finish()
		.unwrap();
	let frame = next_frame(&mut next_group(&mut reader).await).await;
	assert_eq!((frame.timestamp, frame.payload.len()), (at, FRAME), "{version}");
	assert_eq!(
		egress(&stats),
		Some((1, 0, 0, 0)),
		"{version}: counted before the acknowledgement came back"
	);

	// The released acknowledgements cover both frames' packets, yet only the frame still
	// standing counts.
	drop(acks);
	settles(|| egress(&stats), Some((1, FRAME as u64, 1, 1))).await;
	assert_eq!(transmitted(&registry), (RESET + FRAME) as u64, "{version}");
	shaper.verify().expect("the shaper kept forwarding");
}

#[tokio::test]
async fn lite_track_egress_counts_acknowledged_payload() {
	counts_acknowledged_payload("moq-lite-07").await;
}

#[tokio::test]
async fn ietf_track_egress_counts_acknowledged_payload() {
	counts_acknowledged_payload("moq-transport-22").await;
}
