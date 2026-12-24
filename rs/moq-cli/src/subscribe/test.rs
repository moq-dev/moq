use super::*;
use hang::catalog::{AAC, AudioCodec, AudioConfig, Catalog, H264, VideoConfig};

const FORMATS: [SubscribeFormat; 3] = [SubscribeFormat::Mp4, SubscribeFormat::Fmp4, SubscribeFormat::Mkv];

async fn snapshot(format: SubscribeFormat, mixed: bool, name: Option<&str>) -> anyhow::Result<Catalog> {
	let origin = moq_tokio::origin::spawn();
	let publication = origin.route("demo", moq_net::origin::RouteOptions::hidden()).unwrap();
	let mut producer = catalog::Producer::<()>::new(&mut publication.broadcast().clone(), Default::default()).unwrap();
	let mut catalog = producer.modify(None).unwrap();
	catalog
		.audio
		.renditions
		.insert("dolby".into(), AudioConfig::new(AudioCodec::Ac3, 48_000, 2));
	if mixed {
		catalog.audio.renditions.insert(
			"aac".into(),
			AudioConfig::new(AudioCodec::AAC(AAC { profile: 2 }), 48_000, 2),
		);
		catalog.video.renditions.insert(
			"video".into(),
			VideoConfig::new(H264 {
				profile: 0x42,
				constraints: 0,
				level: 0x1e,
				in_band: true,
			}),
		);
	}
	drop(catalog);
	publication.announce().unwrap();
	let consumer = origin.consume();
	let resolved = consumer
		.follow("demo", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let args = SubscribeArgs {
		format,
		max_delay: Duration::ZERO,
		delay: None,
		follow: Duration::ZERO,
		stitch: false,
		fragment_duration: None,
		mux_rate: None,
		tracks: Vec::new(),
		passthrough: false,
		rtp: None,
		output: None,
		catalog: None,
		select: SelectArgs {
			audio_name: name.map(str::to_owned),
			..Default::default()
		},
	};
	let subscribe = Subscribe::new(moq_mux::Source::new(consumer, resolved), CatalogFormat::Hang, args);
	let mut stream = subscribe.stream().await.unwrap();
	Ok(stream.next().await?.unwrap().value)
}

#[tokio::test(start_paused = true)]
async fn default_export_skips_dolby() {
	for format in FORMATS {
		let catalog = snapshot(format, true, None).await.unwrap();
		assert_eq!(catalog.audio.renditions.keys().collect::<Vec<_>>(), ["aac"]);
		assert!(catalog.video.renditions.contains_key("video"));
	}
}

#[tokio::test(start_paused = true)]
async fn explicit_dolby_fails_even_with_video() {
	for format in FORMATS {
		assert!(snapshot(format, true, Some("dolby")).await.is_err());
	}
}

#[tokio::test(start_paused = true)]
async fn dolby_alone_fails() {
	for format in FORMATS {
		assert!(snapshot(format, false, None).await.is_err());
	}
}
