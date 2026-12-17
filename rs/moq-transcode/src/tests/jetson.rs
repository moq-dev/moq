use super::*;

/// A Jetson's codecs, which `libnvv4l2` drives through the `v4l2` backend, or `None` on a host
/// without them. Their frames stay in NVMM from the decoder through the VIC's scaling into
/// the encoder.
fn jetson_config() -> Option<Config> {
	if !std::path::Path::new("/dev/v4l2-nvenc").exists() {
		return None;
	}
	let mut config = Config::default();
	config.encoder.backend = moq_video::encode::Backend::Named("v4l2".into());
	config.decoder.backend = moq_video::decode::Backend::Named("v4l2".into());
	Some(config)
}

/// The multi-rung live path on a Jetson: one decode, each rung scaled on the VIC and encoded
/// by the Jetson's encoder. Skips on a host without one.
#[tokio::test(start_paused = true)]
async fn live_multi_rung_jetson() {
	let Some(config) = jetson_config() else {
		return;
	};
	// Both above the encoder's 160x64 minimum.
	let config = Config {
		ladder: Ladder::new([
			Rung::new(180, moq_net::bandwidth::Rate::from_bps(200_000)),
			Rung::new(120, moq_net::bandwidth::Rate::from_bps(100_000)),
		])
		.unwrap(),
		..config
	};
	live_groups(config, &["video/180p", "video/120p"]).await;
}

/// A fetched group through a Jetson's decoder, VIC, and encoder. Skips on a host without one.
#[tokio::test]
async fn end_to_end_jetson() {
	kio::clock::host_time(); // Real hardware decoder and encoder.
	let Some(config) = jetson_config() else {
		return;
	};
	fetch_rung(config).await;
}
