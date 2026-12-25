use super::*;
use std::time::Duration;

/// Whether a superseded media group nobody read is still served `age` after it was published by
/// an import run with `flags`.
async fn served(flags: &[&str], age: Duration) -> bool {
	let args = ["moq", "--connect", "http://127.0.0.1:9/", "import"];
	let invocation = Invocation::try_parse_from(args.iter().chain(flags).chain(&["ts"])).expect("parse");
	let mut cache = MoqSide::cache(&invocation.stages);
	// A host short on memory evicts groups before they age out.
	cache.headroom = Some(moq_relay::Size::NONE);
	let (cluster, driver) = invocation.moq.cluster_with(cache).expect("cluster");
	tokio::spawn(driver.run());

	let route = cluster
		.origin
		.route("live", moq_net::origin::RouteOptions::default())
		.expect("route");
	let track = route
		.broadcast()
		.create_track(
			"video",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.expect("track");
	let group = |timestamp, payload: &'static [u8]| {
		let frame = moq_net::frame::Frame::new(timestamp, payload);
		track.append_group(frame).expect("group")
	};
	let old = group(moq_net::Timestamp::ZERO, b"old");
	let mut reader = old.consume();
	old.finish().expect("finish");
	let _live = group(moq_net::Timestamp::from_millis(2_000).expect("timestamp"), b"new");

	kio::clock::sleep(age).await;
	reader.read_frame().await.is_ok()
}

// A player's first request for an HLS segment reaches the publisher, which holds the only copy of
// media nobody asked for before. So it keeps what `--max-age` says can still be fetched.
#[tokio::test(start_paused = true)]
async fn an_import_keeps_groups_for_its_max_age() {
	assert!(served(&["--max-age", "90s"], Duration::from_secs(85)).await);
	assert!(!served(&["--max-age", "90s"], Duration::from_secs(200)).await);
	// The default still bounds what an idle track pins.
	assert!(!served(&[], Duration::from_secs(85)).await);
	assert!(!served(&["--max-age", "5s"], Duration::from_secs(85)).await);
	assert!(served(&["--max-age", "5s"], Duration::from_secs(25)).await);
}
