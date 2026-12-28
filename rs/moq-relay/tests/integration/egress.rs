//! Finished groups must reach both egress meters without another write.
use moq_net::{
	Timestamp,
	frame::Frame,
	stats::{Registry, Role},
};
use moq_relay::{Relay, cluster::Peer};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

async fn relay(name: &str, peers: Vec<Peer>, version: &str) -> (url::Url, Registry) {
	let mut config = crate::relay_config();
	config.listen.config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.config.tls.generate = vec!["localhost".into()];
	config.listen.config.version = vec!["moq-lite-07".parse().unwrap(), "moq-lite-06".parse().unwrap()];
	config.connect.tls.insecure = Some(true);
	config.connect.websocket.enabled = Some(false);
	config.connect.version = vec![version.parse().unwrap()];
	config.cluster.connect = peers;
	config.cluster.tier = Some("internal".into());
	config.stats.mode = Some(moq_relay::stats::Mode::Full);
	config.stats.node = Some(name.into());
	config.stats.interval = Some(Duration::from_secs(3600).into());
	let mut relay = Relay::load(config).await.unwrap().with_signals(false);
	let mut admissions = relay.admissions().unwrap();
	tokio::spawn(async move {
		while let Some(admission) = admissions.next().await {
			let mut grant = moq_auth::Grant::new(moq_auth::Prefix::all(), moq_auth::Prefix::all());
			grant.root = Some(String::new());
			if admission.request.path == "/peer" {
				grant.link = Some(moq_auth::Link::Peer);
				grant.tier = Some("internal".into());
			} else {
				grant.tier = Some("customer".into());
			}
			admission.grant(moq_auth::lease::Consumer::fixed(grant));
		}
	});
	let url = format!("https://{}/", relay.quic_addr().unwrap()).parse().unwrap();
	let stats = relay.cluster().stats.clone();
	let ready = relay.ready();
	tokio::spawn(relay.run());
	ready.wait().await.unwrap();
	(url, stats)
}

#[tokio::test]
async fn finished_groups_reach_both_egress_meters() {
	kio::clock::host_time();
	moq_tokio::crypto::install_default();
	// The publisher and upstream serve both versions. Only the edge chooses
	// the cluster dialect. Each transfer requests a fresh track.
	let (a, upstream) = relay("a", vec![], "moq-lite-07").await;
	let publisher = moq_tokio::origin::spawn();
	let route = publisher.route("live", Default::default()).unwrap();
	let mut requests = route.broadcast().requests();
	let mut config = moq_tokio::connect::Config::default();
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.tls.insecure = Some(true);
	config.websocket.enabled = Some(false);
	config.version = vec!["moq-lite-06".parse().unwrap()];
	let _publisher = config
		.clone()
		.init(Default::default())
		.unwrap()
		.with_reconnect(false)
		.with_publisher(&publisher)
		.connect(a.clone())
		.await
		.unwrap();
	config.version.clear();
	let viewer = config.init(Default::default()).unwrap().with_reconnect(false);
	for version in ["moq-lite-06", "moq-lite-07"] {
		let transfer = transfer(version, &a, &upstream, &mut requests, viewer.clone());
		kio::clock::timeout(TIMEOUT * 2, Box::pin(transfer))
			.await
			.expect("two-relay transfer");
	}
}

async fn transfer(
	version: &str,
	a: &url::Url,
	upstream: &Registry,
	requests: &mut moq_net::broadcast::Requests,
	viewer: moq_tokio::Client,
) {
	let (b, edge) = relay(version, vec![Peer::new(a.join("peer").unwrap().to_string())], version).await;
	let origin = moq_tokio::origin::spawn();

	let viewer = viewer.with_subscriber(origin.clone()).connect(b).await.unwrap();
	let broadcast = origin
		.consume()
		.follow("live", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let video = broadcast.track(version).unwrap();

	let append = |track: &moq_net::track::Producer, i: u8| {
		let frame = Frame::new(Timestamp::from_millis(i.into()).unwrap(), vec![i; 1000]);
		track.append_group(frame).unwrap().finish().unwrap();
	};
	let bytes = || {
		let count = |registry: &Registry, tier: &str, role| {
			registry
				.snapshot()
				.traffic()
				.into_iter()
				.find(|(t, r, _)| t.as_str() == tier && *r == role)
				.map_or(0, |(_, _, traffic)| traffic.bytes)
		};
		[
			count(upstream, "customer", Role::Subscriber),
			count(upstream, "internal", Role::Publisher),
			count(&edge, "internal", Role::Subscriber),
			count(&edge, "customer", Role::Publisher),
		]
	};
	let expected = bytes().map(|base| base + 8000);
	let (subscriber, track) = tokio::join!(video.subscribe(None), async {
		let track = requests.requested_track().await.unwrap().accept(crate::timed());
		append(&track, 0);
		track
	});
	let mut subscriber = subscriber.unwrap();
	// Let the next group supersede this one as soon as the viewer reads it,
	// even if QUIC is still delaying its ACK.
	for i in 0..8 {
		if i != 0 {
			append(&track, i);
		}
		let mut group = subscriber.recv_group().await.unwrap().unwrap();
		let frame = group.read_frame().await.unwrap().unwrap();
		assert_eq!(&frame.payload[..], &[i; 1000]);
	}
	// No further writes, track end or disconnect to drive delivery. Stats have no wake.
	let idle = kio::clock::timeout(TIMEOUT, async {
		while bytes() != expected {
			tokio::task::yield_now().await;
		}
	})
	.await;
	let before = bytes();
	drop((subscriber, video, broadcast));
	viewer.close().await.unwrap();
	while edge
		.snapshot()
		.sessions()
		.iter()
		.any(|(t, p)| t.as_str() == "customer" && p.active() != 0)
	{
		tokio::task::yield_now().await;
	}
	let after = bytes();
	assert!(idle.is_ok(), "{version} idle {before:?}, disconnected {after:?}");
	assert_eq!(after, expected);
}
