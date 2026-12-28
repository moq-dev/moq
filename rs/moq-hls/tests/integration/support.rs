//! A publisher and an HLS export on either side of a moq-net session over the in-memory
//! transport.

use std::time::Duration;

use axum::http::{Response, StatusCode, header};
use bytes::Bytes;
use moq_hls::Server;
use moq_hls::export::{Kind, Rendition, segments};

/// How long a step may take on the paused clock before the test fails.
pub const TIMEOUT: Duration = Duration::from_secs(10);

/// The media track every test publishes, which is also its rendition name.
pub const TRACK: &str = "video0";

/// A subscriber connected to a publisher over one session, as an export connects to its relay.
pub struct Pair {
	/// The publisher's origin, which the server session publishes.
	pub publisher: moq_net::origin::Producer,
	/// The subscriber's origin, which the client session inserts remote broadcasts into.
	pub subscriber: moq_net::origin::Producer,
	/// What the publisher's session served.
	stats: moq_net::stats::Registry,
	_client: moq_net::Session,
	server: Option<moq_net::Session>,
}

impl Pair {
	/// Connect on moq-lite-07: HLS reads segments by time, which a moq-lite-05/06 copy refuses.
	pub async fn connect() -> Self {
		Self::new("moq-lite-07".parse().unwrap(), Default::default()).await
	}

	/// Connect on `version`, with the publisher's origin built from `config`.
	pub async fn new(version: moq_net::Version, config: moq_net::origin::Config) -> Self {
		Self::link(version, config, Duration::ZERO).await
	}

	/// Connect on moq-lite-07 over a link with a round trip of `rtt`.
	pub async fn distant(rtt: Duration) -> Self {
		Self::link("moq-lite-07".parse().unwrap(), Default::default(), rtt / 2).await
	}

	async fn link(version: moq_net::Version, config: moq_net::origin::Config, latency: Duration) -> Self {
		let publisher = origin(config);
		let subscriber = origin(Default::default());
		let mut transport = moq_net::transport::memory::Config::default();
		transport.protocol = Some(version.alpn().to_string());
		transport.latency = latency;
		let stats = moq_net::stats::Registry::new(Default::default());
		let info = moq_net::stats::SessionInfo::new(moq_net::Path::from_static(""));
		let (client_transport, server_transport) = moq_net::transport::memory::pair(transport);
		let client = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(subscriber.clone());
		let server = moq_net::Server::new()
			.with_versions(version.into())
			.with_publisher(publisher.consume())
			.with_stats(stats.tier(Default::default()).session(info));
		let (client, server) = tokio::join!(
			async {
				let (session, driver) = client
					.connect(kio::clock::now(), client_transport)
					.await
					.expect("client session");
				tokio::spawn(moq_net::clock::run(driver));
				session
			},
			async {
				let (session, driver) = server
					.accept(kio::clock::now(), server_transport)
					.await
					.expect("server session");
				tokio::spawn(moq_net::clock::run(driver));
				session
			}
		);
		Self {
			publisher,
			subscriber,
			stats,
			_client: client,
			server: Some(server),
		}
	}

	/// An HLS server exporting everything the subscriber receives.
	pub fn server(&self) -> Server {
		spawn_server(self.subscriber.consume(), Default::default())
	}

	/// [`server`](Self::server), opted into Low-Latency HLS.
	pub fn low_latency(&self) -> Server {
		spawn_server(self.subscriber.consume(), low_latency(Default::default()))
	}

	/// Everything the publisher's session served so far.
	pub fn served(&self) -> moq_net::stats::Traffic {
		let mut total = moq_net::stats::Traffic::default();
		for (_, _, traffic) in self.stats.snapshot().traffic() {
			total.add(traffic);
		}
		total
	}

	/// Drop the publisher's session, as a publisher that lost its connection would.
	pub fn disconnect(&mut self) {
		drop(self.server.take().expect("connected"));
	}
}

pub fn spawn_server(origin: moq_net::origin::Consumer, config: moq_hls::server::Config) -> Server {
	let (server, driver) = Server::new(origin, config);
	tokio::spawn(driver.run());
	server
}

/// A server running `export` that opted into Low-Latency HLS.
pub fn low_latency(export: moq_hls::export::Config) -> moq_hls::server::Config {
	let mut config = moq_hls::server::Config::from(export);
	config.low_latency = true;
	config
}

fn origin(config: moq_net::origin::Config) -> moq_net::origin::Producer {
	let (origin, driver) = moq_net::origin::Producer::new(config);
	tokio::spawn(moq_net::clock::run(driver));
	origin
}

/// One publisher run of a broadcast: a catalog declaring its join interval and a single video
/// rendition.
pub struct Publisher {
	/// The route, which announces its path while it lives.
	pub route: moq_net::origin::Route,
	/// The catalog.
	pub catalog: moq_mux::catalog::Producer,
	/// The media track, until [`Self::finish`].
	pub media: Option<moq_mux::container::Producer<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>>,
	/// The media track once [`Self::finish`] ended it.
	pub finished: Option<moq_mux::container::Finished<moq_mux::catalog::hang::Wire, hang::catalog::VideoConfig>>,
}

impl Publisher {
	/// Announce `path` on `origin` with `options` and publish its catalog.
	pub fn new(origin: &moq_net::origin::Producer, path: &str, options: moq_net::origin::RouteOptions) -> Self {
		Self::with_video(origin, path, options, video_config())
	}

	/// Publish with the given codec from the start of the track.
	pub fn with_video(
		origin: &moq_net::origin::Producer,
		path: &str,
		options: moq_net::origin::RouteOptions,
		config: hang::catalog::VideoConfig,
	) -> Self {
		Self::build(origin, path, options, config, catalog_config())
	}

	/// Publish a catalog declaring no join interval until it measures one from the media, as a
	/// publisher that knows no GOP does.
	pub fn measured(origin: &moq_net::origin::Producer, path: &str) -> Self {
		Self::build(
			origin,
			path,
			Default::default(),
			video_config(),
			moq_mux::catalog::Config::default(),
		)
	}

	fn build(
		origin: &moq_net::origin::Producer,
		path: &str,
		options: moq_net::origin::RouteOptions,
		config: hang::catalog::VideoConfig,
		catalog: moq_mux::catalog::Config,
	) -> Self {
		let route = origin.route(path, options).expect("publish");
		let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), catalog).expect("catalog");
		let reserved = catalog.reserve();
		let track = route.broadcast().create_track(TRACK, timed()).expect("track");
		let media = reserved
			.video(
				track,
				moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
				config,
			)
			.expect("rendition");
		drop(reserved);
		Self {
			route,
			catalog,
			media: Some(media),
			finished: None,
		}
	}

	/// Write one-second frames for each second in `start..end`, a keyframe on every even second.
	/// Segments are cut on a four-second grid, so writing up to 13 completes segments 0 to 2 and
	/// leaves the GOP at 12s open.
	pub fn write(&mut self, start: u64, end: u64, payload: u8) {
		for second in start..end {
			self.media
				.as_mut()
				.expect("open")
				.write(frame(second, payload))
				.expect("write");
		}
	}

	/// Finish the media and then the catalog, as a publisher ending cleanly does.
	pub fn finish(&mut self) {
		let media = self.media.take().expect("open");
		self.finished = Some(media.finish().expect("finish media"));
		self.catalog.finish().expect("finish catalog");
	}
}

/// A catalog config declaring a four-second join interval up front, so renditions are listed before
/// any media and a recorder can start first. The two-second GOPs pack two to a segment.
pub fn catalog_config() -> moq_mux::catalog::Config {
	let mut catalog = moq_mux::catalog::hang::Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(4));
	moq_mux::catalog::Config::default().with_catalog(catalog)
}

/// A millisecond track: the frames written here carry timestamps. It sets no publisher max
/// age, so the segments a playlist lists stay fetchable once superseded.
pub fn timed() -> moq_net::track::Info {
	moq_net::track::Info::default()
		.with_timescale(moq_net::Timescale::MILLI)
		.with_max_age(None)
}

/// A 320x240 VP8 rendition, whose init its catalog config alone describes.
pub fn video_config() -> hang::catalog::VideoConfig {
	let mut config = hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8);
	config.coded_width = Some(320);
	config.coded_height = Some(240);
	config.framerate = Some(30.0);
	config
}

/// A VP8 frame at `second`, a keyframe on even seconds, tagged with `payload` so each run's
/// media differs byte for byte.
pub fn frame(second: u64, payload: u8) -> moq_mux::container::Frame {
	let keyframe = second.is_multiple_of(2);
	let mut bytes = if keyframe {
		vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]
	} else {
		vec![0x31, 0x00, 0x00]
	};
	bytes.extend_from_slice(&[payload; 8]);
	moq_mux::container::Frame::new(moq_net::Timestamp::from_secs(second).expect("timestamp"), bytes)
		.with_keyframe(keyframe)
}

/// The rendition `server` exports for `path` once its catalog lists it.
pub async fn rendition(server: &Server, path: &str) -> std::sync::Arc<Rendition> {
	let broadcaster = kio::clock::timeout(TIMEOUT, server.broadcaster(path))
		.await
		.expect("resolve timed out")
		.expect("announced");
	let mut renditions = broadcaster.renditions();
	loop {
		match kio::clock::timeout(TIMEOUT, renditions.next()).await {
			Ok(Ok(Some(moq_hls::export::renditions::Event::Added(rendition)))) if rendition.name == TRACK => {
				return rendition;
			}
			Ok(Ok(Some(_))) => continue,
			result => panic!("the catalog never listed {TRACK}: {:?}", result.map(|r| r.map(|_| ()))),
		}
	}
}

/// Read `cursor` until it ends, returning the segment numbers read and how it ended.
pub async fn drain(cursor: &mut segments::Consumer) -> (Vec<u64>, moq_hls::Result<()>) {
	let mut read = Vec::new();
	loop {
		match kio::clock::timeout(TIMEOUT, cursor.next())
			.await
			.expect("the cursor stalled")
		{
			Ok(Some(segment)) => read.push(segment.segment),
			Ok(None) => return (read, Ok(())),
			Err(err) => return (read, Err(err)),
		}
	}
}

/// GET `uri` from `app`, with the whole body read.
pub async fn get(app: &axum::Router, uri: &str) -> Response<Bytes> {
	use tower::ServiceExt;
	let request = axum::extract::Request::builder()
		.uri(uri)
		.body(axum::body::Body::empty())
		.expect("request");
	let (parts, body) = app.clone().oneshot(request).await.expect("infallible").into_parts();
	let body = axum::body::to_bytes(body, usize::MAX).await.expect("body");
	Response::from_parts(parts, body)
}

/// Poll `uri` until it answers 200 with a body containing `needle`, returning the body.
pub async fn listed(app: &axum::Router, uri: &str, needle: &str) -> String {
	until_listed(uri, needle, || async {
		let response = get(app, uri).await;
		(response.status(), String::from_utf8_lossy(response.body()).into_owned())
	})
	.await
}

/// Wait for the live grid without starting the HTTP part index or fetching any media.
/// The test tracks carry their AVC init in the catalog.
pub async fn indexed(server: &Server, path: &str, number: u64) {
	let video = rendition(server, path).await;
	until_listed(path, &format!(".{number}.m4s"), || async {
		match video.media_playlist(None).unwrap() {
			Some(body) => (StatusCode::OK, body),
			None => (StatusCode::NOT_FOUND, String::new()),
		}
	})
	.await;
}

async fn until_listed<F: Future<Output = (StatusCode, String)>>(
	uri: &str,
	needle: &str,
	load: impl Fn() -> F,
) -> String {
	let deadline = kio::clock::now().saturating_add(TIMEOUT);
	loop {
		let (status, body) = load().await;
		if status == StatusCode::OK && body.contains(needle) {
			return body;
		}
		assert!(
			kio::clock::now() < deadline,
			"{uri} never listed {needle}: {status} {body}"
		);
		kio::clock::sleep(Duration::from_millis(50)).await;
	}
}

/// Assert `response` is a 404 that a CDN won't pin, since the resource may appear later.
pub fn assert_missing(response: &Response<Bytes>) {
	assert_eq!(response.status(), StatusCode::NOT_FOUND);
	assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
}

/// The segment numbers a media playlist lists, in order.
pub fn numbers(playlist: &str) -> Vec<u64> {
	playlist
		.lines()
		.filter_map(|line| line.strip_prefix("seg/")?.strip_suffix(".m4s"))
		.map(|name| name.rsplit('.').next().expect("a number").parse().expect("numbered"))
		.collect()
}

/// The media playlist URI the master playlist of `path` lists for [`TRACK`], under its identity.
pub async fn media_uri(app: &axum::Router, path: &str) -> String {
	let master = listed(app, &format!("/{path}/master.m3u8"), TRACK).await;
	let line = master
		.lines()
		.find(|line| line.ends_with(&format!("/{}/{TRACK}/media.m3u8", Kind::Video.as_str())))
		.unwrap_or_else(|| panic!("no {TRACK} variant in {master}"));
	format!("/{path}/{line}")
}

/// The URI `playlist` lists for segment `n`.
pub fn segment(playlist: &str, n: u64) -> String {
	let suffix = format!(".{n}.m4s");
	playlist
		.lines()
		.find(|line| line.starts_with("seg/") && line.ends_with(&suffix))
		.unwrap_or_else(|| panic!("no segment {n} in {playlist}"))
		.to_string()
}
