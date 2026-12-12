//! Over native QUIC, a session's per-track egress counts payload once the peer acknowledged
//! it, and never counts payload a group reset discarded before its acknowledgement came back.
//!
//! A shaper delays each way by [`DELAY`], so a round trip leaves time to look at the counts
//! before an acknowledgement lands, and to reset a group whose payload is still unacknowledged.
//! The server takes its stats context through [`moq_tokio::server::Request::with_stats`], as
//! a relay does.

use std::time::Duration;

use moq_net::frame::Frame;
use moq_net::{Timestamp, stats, track};
use moq_tokio::quic::web;

use crate::receive_credit::{dial, rand_seed};

const TIMEOUT: Duration = Duration::from_secs(10);

/// The one-way delay each way, so an acknowledgement trails the payload by twice this.
const DELAY: Duration = Duration::from_millis(500);

const FRAME: usize = 1000;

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

/// Wait until `session` reports `want` for the track.
async fn settles(session: &stats::Session, want: (u64, u64, u64, u64)) {
	let settled = kio::clock::timeout(TIMEOUT, async {
		while egress(session) != Some(want) {
			kio::clock::sleep(Duration::from_millis(10)).await;
		}
	})
	.await;
	assert!(settled.is_ok(), "settled at {:?}, not {want:?}", egress(session));
}

async fn counts_acknowledged_payload(version: &str) {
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

	let registry = stats::Registry::new(stats::Config::new());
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
	let profile = moq_shaper::Profile {
		delay: DELAY,
		..Default::default()
	};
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
	settles(&stats, (1, 0, 0, 0)).await;

	// A frame put on the wire, then reset before its acknowledgement could come back: well
	// inside the round trip, though loopback put it out at once.
	let group = track.append_group(Frame::new(Timestamp::ZERO, vec![1; FRAME])).unwrap();
	kio::clock::sleep(DELAY / 5).await;
	assert_eq!(
		egress(&stats),
		Some((1, 0, 0, 0)),
		"{version}: counted before acknowledged"
	);
	group.abort();
	// Past the round trip, when its acknowledgement would have landed.
	kio::clock::sleep(4 * DELAY).await;
	assert_eq!(
		egress(&stats),
		Some((1, 0, 0, 0)),
		"{version}: a reset frame counts nothing"
	);
	assert_eq!(
		transmitted(&registry),
		FRAME as u64,
		"{version}: the reset frame went out"
	);

	// A frame counts once acknowledged, after the subscriber already has it.
	let at = Timestamp::from_millis(1).unwrap();
	track
		.append_group(Frame::new(at, vec![2; FRAME]))
		.unwrap()
		.finish()
		.unwrap();
	let frame = kio::clock::timeout(TIMEOUT, async {
		loop {
			let Ok(Some(mut group)) = reader.recv_group().await else {
				panic!("the track ended");
			};
			// The reset group may arrive first, cut short.
			if let Ok(Some(frame)) = group.read_frame().await
				&& frame.timestamp == at
			{
				return frame;
			}
		}
	})
	.await
	.expect("frame timeout");
	assert_eq!(frame.payload.len(), FRAME, "{version}");
	assert_eq!(
		egress(&stats),
		Some((1, 0, 0, 0)),
		"{version}: counted before the acknowledgement came back"
	);
	settles(&stats, (1, FRAME as u64, 1, 1)).await;
	shaper.verify().expect("the shaper delayed the path");
}

#[tokio::test]
async fn lite_track_egress_counts_acknowledged_payload() {
	counts_acknowledged_payload("moq-lite-07").await;
}

#[tokio::test]
async fn ietf_track_egress_counts_acknowledged_payload() {
	counts_acknowledged_payload("moq-transport-22").await;
}
