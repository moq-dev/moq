use super::*;

use moq_mux::catalog::CatalogFormat;

/// A broadcast at `path` publishing the VP8 rendition `video0` and only the `format` catalog
/// listing it, recording the name of every other track asked of it.
struct OneCatalog {
	_route: moq_net::origin::Route,
	_catalog: moq_net::track::Producer,
	video: Gops,
	asked: Arc<Mutex<Vec<String>>>,
}

impl OneCatalog {
	/// Publish it, its catalog declaring `max_group` as video0's `maxGroupDuration` when MSF, or
	/// the two-second join interval when Hang.
	async fn new(
		origin: &moq_net::origin::Producer,
		path: &str,
		format: CatalogFormat,
		max_group: Option<Duration>,
	) -> Self {
		let route = origin.route(path, moq_net::origin::RouteOptions::default()).unwrap();
		settle().await;
		let broadcast = route.broadcast();
		let asked = Arc::new(Mutex::new(Vec::new()));
		let mut requests = broadcast.requests();
		let asking = asked.clone();
		tokio::spawn(async move {
			while let Ok(track) = requests.requested_track().await {
				asking.lock().unwrap().push(track.name().to_string());
			}
		});

		let (name, json) = match format {
			CatalogFormat::Hang => {
				let mut catalog = joined();
				catalog.video.renditions.insert("video0".into(), video_config());
				(hang::Catalog::DEFAULT_NAME, serde_json::to_string(&catalog).unwrap())
			}
			CatalogFormat::Msf => {
				let mut track = moq_msf::Track::new("video0", moq_msf::Packaging::Legacy);
				track.role = Some(moq_msf::Role::Video);
				track.codec = Some("vp8".into());
				track.width = Some(320);
				track.height = Some(240);
				track.max_group_duration = max_group;
				(
					moq_msf::DEFAULT_NAME,
					moq_msf::Catalog::new(vec![track]).to_json().unwrap(),
				)
			}
			other => unreachable!("no test publishes {other:?}"),
		};
		let catalog = broadcast
			.create_track(name, hang::Catalog::default_track_info())
			.unwrap();
		catalog
			.append_group(Frame::new(moq_net::Timestamp::ZERO, bytes::Bytes::from(json)))
			.unwrap()
			.finish()
			.unwrap();
		let mut video = Gops {
			track: broadcast.create_track("video0", timed()).unwrap(),
		};
		for index in 0..3 {
			video.gop(index);
		}
		Self {
			_route: route,
			_catalog: catalog,
			video,
			asked,
		}
	}

	/// The tracks asked of it that it does not publish.
	fn asked(&self) -> Vec<String> {
		self.asked.lock().unwrap().clone()
	}
}

/// Serve `path` with `config` until its first rendition is playable, or `None` after five seconds.
async fn serve(origin: &moq_net::origin::Producer, path: &str, config: Config) -> Option<Broadcaster> {
	let broadcaster = Broadcaster::spawned(crate::resolved(origin, path).await, config);
	kio::clock::timeout(Duration::from_secs(5), broadcaster.ready())
		.await
		.ok()
		.map(|()| broadcaster)
}

#[tokio::test(start_paused = true)]
async fn an_msf_broadcast_is_served_from_its_msf_catalog() {
	let origin = produce_origin();
	let published = OneCatalog::new(&origin, "live.msf", CatalogFormat::Msf, Some(INTERVAL)).await;
	let broadcaster = serve(&origin, "live.msf", Config::default())
		.await
		.expect("an MSF catalog declaring maxGroupDuration is servable");
	assert!(broadcaster.master_playlist(None).contains("video/video0/media.m3u8"));
	assert!(broadcaster.manifest(None).unwrap().unwrap().contains("video0"));
	let playlist = broadcaster
		.rendition(Kind::Video, "video0")
		.unwrap()
		.media_playlist(None)
		.unwrap()
		.expect("a listed segment");
	// Two-second segments, on the grid maxGroupDuration declares.
	assert!(playlist.contains("#EXTINF:2.00000,\nseg/"), "{playlist}");
	assert_eq!(
		published.asked(),
		Vec::<String>::new(),
		"the Hang catalog is never asked for"
	);
}

#[tokio::test(start_paused = true)]
async fn an_explicit_format_overrides_the_name() {
	let origin = produce_origin();
	let published = OneCatalog::new(&origin, "live", CatalogFormat::Msf, Some(INTERVAL)).await;
	let config = Config {
		catalog_format: Some(CatalogFormat::Msf),
		..Default::default()
	};
	serve(&origin, "live", config)
		.await
		.expect("the configured MSF catalog is read");
	assert_eq!(published.asked(), Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn an_msf_catalog_without_max_group_duration_lists_nothing() {
	let origin = produce_origin();
	let mut published = OneCatalog::new(&origin, "live.msf", CatalogFormat::Msf, None).await;
	let broadcaster = Broadcaster::spawned(crate::resolved(&origin, "live.msf").await, Config::default());
	for index in 3..6 {
		published.video.gop(index);
	}
	assert!(
		kio::clock::timeout(Duration::from_secs(5), broadcaster.ready())
			.await
			.is_err(),
		"no join interval, so no grid to number segments on"
	);
	assert!(broadcaster.rendition(Kind::Video, "video0").is_none());
	assert!(!broadcaster.master_playlist(None).contains("video0"));
}

#[tokio::test(start_paused = true)]
async fn hang_and_unsuffixed_broadcasts_read_only_the_hang_catalog() {
	for path in ["live.hang", "live"] {
		let origin = produce_origin();
		let published = OneCatalog::new(&origin, path, CatalogFormat::Hang, None).await;
		serve(&origin, path, Config::default())
			.await
			.unwrap_or_else(|| panic!("{path} is served from its Hang catalog"));
		assert_eq!(
			published.asked(),
			Vec::<String>::new(),
			"{path} asked for the MSF catalog"
		);
	}

	// An explicit Hang overrides a `.msf` name, as for a dual-catalog publisher whose MSF catalog
	// declares no maxGroupDuration.
	let origin = produce_origin();
	let published = OneCatalog::new(&origin, "live.msf", CatalogFormat::Hang, None).await;
	let config = Config {
		catalog_format: Some(CatalogFormat::Hang),
		..Default::default()
	};
	serve(&origin, "live.msf", config)
		.await
		.expect("the configured Hang catalog is read");
	assert_eq!(published.asked(), Vec::<String>::new());
}

/// The negative check behind the tests above: a broadcast missing the catalog its name picks is
/// asked for that one, and never served from the other.
#[tokio::test(start_paused = true)]
async fn the_wrong_catalog_is_asked_for_and_never_read() {
	let origin = produce_origin();
	let published = OneCatalog::new(&origin, "live.msf", CatalogFormat::Hang, None).await;
	assert!(serve(&origin, "live.msf", Config::default()).await.is_none());
	assert!(published.asked().iter().all(|name| name == moq_msf::DEFAULT_NAME));
	assert!(!published.asked().is_empty());
}

/// The server's first-request catalog probe asks for the catalog the name picks, or the one its
/// export config names.
#[cfg(feature = "server")]
#[tokio::test(start_paused = true)]
async fn the_server_probes_the_catalog_the_name_picks() {
	let origin = produce_origin();
	let msf = OneCatalog::new(&origin, "live.msf", CatalogFormat::Msf, Some(INTERVAL)).await;
	let hang = OneCatalog::new(&origin, "live", CatalogFormat::Hang, None).await;
	let server = crate::Server::spawned(origin.consume(), Default::default());
	for path in ["live.msf", "live"] {
		let broadcaster = server.broadcaster(path).await.expect("announced");
		kio::clock::timeout(Duration::from_secs(5), broadcaster.ready())
			.await
			.unwrap_or_else(|_| panic!("{path} serves"));
	}
	assert_eq!(msf.asked(), Vec::<String>::new());
	assert_eq!(hang.asked(), Vec::<String>::new());

	let origin = produce_origin();
	let msf = OneCatalog::new(&origin, "live", CatalogFormat::Msf, Some(INTERVAL)).await;
	let mut config = crate::server::Config::default();
	config.export.catalog_format = Some(CatalogFormat::Msf);
	let server = crate::Server::spawned(origin.consume(), config);
	let broadcaster = server.broadcaster("live").await.expect("announced");
	kio::clock::timeout(Duration::from_secs(5), broadcaster.ready())
		.await
		.expect("the configured MSF catalog serves");
	assert_eq!(msf.asked(), Vec::<String>::new());
}
