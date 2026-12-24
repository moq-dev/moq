//! Real relay routing keeps held catalog/media identities while fresh readers follow replacements.
//!
//! Wait for route events over real sockets. The origin's controlled-time tests cover update holds;
//! elapsed host time here also includes scheduling and cannot bound that behavior.

use moq_net::frame::Frame;
use std::time::Duration;

use moq_mux::catalog::Stream;
use moq_net::{Identity, Timestamp, origin, track};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const LITE_07: &str = "moq-lite-07";

struct Relay {
	url: url::Url,
	running: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Drop for Relay {
	fn drop(&mut self) {
		self.running.abort();
	}
}

/// Print the relay's and the clients' events when a test fails.
///
/// Process-wide rather than scoped to the test's thread, so events from any thread the relay starts
/// are kept. The test writer leaves a passing test silent.
fn logs() {
	static INSTALLED: std::sync::Once = std::sync::Once::new();
	INSTALLED.call_once(|| {
		let filter = tracing_subscriber::filter::Targets::new()
			.with_default(tracing::Level::INFO)
			.with_target("moq_net", tracing::Level::DEBUG)
			.with_target("moq_relay", tracing::Level::DEBUG);
		let layer = tracing_subscriber::fmt::layer().with_ansi(false).with_test_writer();
		tracing_subscriber::registry().with(filter).with(layer).init();
	});
}

async fn relay() -> Relay {
	logs();
	kio::clock::host_time(); // a real relay on real sockets
	moq_tokio::crypto::install_default();
	let mut config = moq_relay::Config::default();
	config.drain_timeout = Some(Duration::ZERO.into());
	config.listen.bind = Some("127.0.0.1:0".parse().unwrap());
	config.listen.tls.generate = vec!["localhost".into()];
	config.listen.version = std::iter::once(LITE_07.parse().unwrap())
		.chain(moq_net::Versions::default().iter().copied())
		.collect();
	config.auth.public = vec![moq_auth::Prefix::all()];
	// The unit tests sharing this process raise SIGINT and SIGTERM, which must not stop it.
	let relay = moq_relay::Relay::load(config).await.unwrap().with_signals(false);
	let url = format!("https://{}/", relay.quic_addr().unwrap()).parse().unwrap();
	let ready = relay.ready();
	let running = tokio::spawn(relay.run());
	ready.wait().await.unwrap();
	Relay { url, running }
}

fn client(version: &str) -> moq_tokio::Client {
	let mut config = moq_tokio::connect::Config::default();
	config.tls.insecure = Some(true);
	config.bind = Some("127.0.0.1:0".parse().unwrap());
	config.version = vec![version.parse().unwrap()];
	config.init(Default::default()).unwrap().with_reconnect(false)
}

fn write(track: &track::Producer, tag: &str) {
	let group = track
		.append_group(Frame::new(
			Timestamp::from_millis(track.largest().map_or(0, |largest| largest.group + 1)).unwrap(),
			tag.as_bytes().to_vec(),
		))
		.unwrap();
	group.finish().unwrap();
}

async fn read(subscription: &mut track::Subscriber) -> String {
	let mut group = subscription.recv_group().await.unwrap().unwrap();
	let frame = group.read_frame().await.unwrap().unwrap();
	assert!(
		group.read_frame().await.unwrap().is_none(),
		"one finished frame per group"
	);
	String::from_utf8(frame.payload.to_vec()).unwrap()
}

struct Published {
	catalog: moq_mux::catalog::Producer,
	_catalog_broadcast: origin::Route,
	sibling: origin::Route,
	media: track::Producer,
}

fn publish(origin: &origin::Producer, identity: &Identity, tag: &str) -> Published {
	let options = || origin::RouteOptions::default().with_identity(identity.clone(), 0);
	let broadcast = origin.route("live/catalog.hang", options()).unwrap();
	let sibling = origin.route("live/media", options()).unwrap();
	// Media's max age, so its superseded groups stay fetchable.
	let media = sibling
		.broadcast()
		.create_track(
			"audio",
			track::Info::default()
				.with_timescale(moq_net::Timescale::MILLI)
				.with_max_age(hang::container::MAX_AGE),
		)
		.unwrap();
	write(&media, &format!("{tag}:0"));
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.broadcast().clone(), Default::default()).unwrap();
	catalog
		.mutate(
			|catalog| {
				let mut audio = hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
				audio.broadcast = Some(moq_net::path::Relative::new("./media").unwrap());
				catalog.audio.renditions.insert("audio".into(), audio);
			},
			None,
		)
		.unwrap();
	Published {
		catalog,
		_catalog_broadcast: broadcast,
		sibling,
		media,
	}
}

/// Ignore same-identity metadata updates, but keep the actual replacement representation.
async fn changed(follow: &mut origin::Routes) -> bool {
	loop {
		match follow.next().await.unwrap() {
			origin::RouteEvent {
				kind: origin::RouteKind::Restart,
				..
			} => return true,
			origin::RouteEvent {
				kind: origin::RouteKind::End | origin::RouteKind::Offline,
				..
			} => {
				assert!(matches!(
					follow.next().await,
					Some(origin::RouteEvent {
						kind: origin::RouteKind::Start,
						..
					})
				));
				return false;
			}
			origin::RouteEvent {
				kind: origin::RouteKind::Update,
				..
			} => {}
			other => panic!("expected replacement, got {other:?}"),
		}
	}
}

async fn replacement(version: &str) {
	let relay = relay().await;
	let (a, b) = (Identity::random(), Identity::random());
	let first_origin = moq_tokio::origin::spawn();
	let mut first = publish(&first_origin, &a, "A");
	let first_client = client(LITE_07).with_publisher(&first_origin);
	let _first_connection = first_client.clone().connect(relay.url.clone()).await.unwrap();
	let viewer_origin = moq_tokio::origin::spawn();
	let viewer = viewer_origin.consume();
	let watch = |path| {
		let prefix = moq_net::Prefixes::from(moq_net::Prefix::try_from(path).unwrap());
		viewer.scope("", &prefix).unwrap().routes()
	};
	let mut catalog_follow = watch("live/catalog.hang");
	let mut media_follow = watch("live/media");
	let viewer_client = client(version).with_subscriber(viewer_origin);
	let _viewer_connection = viewer_client.clone().connect(relay.url.clone()).await.unwrap();
	assert!(matches!(
		catalog_follow.next().await,
		Some(origin::RouteEvent {
			kind: origin::RouteKind::Start,
			..
		})
	));
	assert!(matches!(
		media_follow.next().await,
		Some(origin::RouteEvent {
			kind: origin::RouteKind::Start,
			..
		})
	));

	let held = viewer.request("live/catalog.hang", None).await.unwrap();
	let old = moq_mux::Source::new(viewer.clone(), held);
	let mut catalog = old.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang).await.unwrap();
	let snapshot = catalog.next().await.unwrap().unwrap().value;
	let reference = &snapshot.audio.renditions["audio"];
	let pinned = old.resolve(reference.broadcast.as_ref()).await.unwrap();
	let cold = pinned.track("audio").unwrap();
	let mut subscription = cold.subscribe(None).await.unwrap();
	assert_eq!(read(&mut subscription).await, "A:0");
	// A lazy handle made before the first lookup has no cached identity to fall
	// back to after retirement. This second handle observes the indexed track.
	let media = pinned.track("audio").unwrap();
	let mut cached = media
		.fetch_group(0, None)
		.await
		.expect("A:0 is fetchable before replacement");
	assert_eq!(cached.read_frame().await.unwrap().unwrap().payload.as_ref(), b"A:0");
	assert!(cached.read_frame().await.unwrap().is_none());

	// B claims both paths while A's session, catalog, and media producer remain open.
	let second_origin = moq_tokio::origin::spawn();
	let second_client = client(LITE_07).with_publisher(&second_origin);
	let second_connection = second_client.clone().connect(relay.url.clone()).await.unwrap();
	let second = publish(&second_origin, &b, "B");
	write(&second.media, "B:1");
	write(&second.media, "B:2");
	let _late = second
		.sibling
		.broadcast()
		.create_track("late", track::Info::default().with_priority(17))
		.unwrap();
	let catalog_restart = changed(&mut catalog_follow).await;
	let media_restart = changed(&mut media_follow).await;
	assert_eq!(
		catalog_restart,
		version == LITE_07,
		"only lite-07 carries the identity, which restarts in place"
	);
	assert_eq!(media_restart, catalog_restart);

	// Later catalog snapshots stay on A and resolving again keeps A's sibling pin.
	first
		.catalog
		.mutate(
			|catalog| catalog.audio.renditions.get_mut("audio").unwrap().bitrate = Some(64_000),
			None,
		)
		.unwrap();
	let later = catalog.next().await.unwrap().unwrap().value;
	assert_eq!(later.audio.renditions["audio"].bitrate, Some(64_000));
	assert!(
		old.resolve(reference.broadcast.as_ref())
			.await
			.unwrap()
			.is_clone(&pinned)
	);
	write(&first.media, "A:1");
	assert_eq!(read(&mut subscription).await, "A:1");

	// A fetch past A's live edge never reads B's group, though B has that group cached: on
	// lite-07 it waits for A's own, as any SUBSCRIBE does, and an older FETCH is refused.
	let mut cold_fetch = std::pin::pin!(cold.fetch_group(2, None));
	let mut media_fetch = std::pin::pin!(media.fetch_group(2, None));
	if version != LITE_07 {
		assert!(cold_fetch.as_mut().await.is_err());
		assert!(media_fetch.as_mut().await.is_err());
	}
	write(&first.media, "A:2");
	assert_eq!(
		read(&mut subscription).await,
		"A:2",
		"a past-edge fetch leaves A's held reader live"
	);
	if version == LITE_07 {
		for fetch in [cold_fetch, media_fetch] {
			let mut group = fetch.await.unwrap();
			assert_eq!(group.read_frame().await.unwrap().unwrap().payload.as_ref(), b"A:2");
		}
	}
	let mut cached = media.fetch_group(0, None).await.unwrap();
	assert_eq!(cached.read_frame().await.unwrap().unwrap().payload.as_ref(), b"A:0");
	if let Ok(late) = pinned.track("late")
		&& let Ok(info) = late.info().await
	{
		assert_ne!(info.priority, 17, "retired handle resolved B's metadata");
	}

	let subscribed = match pinned.track("late") {
		Ok(late) => late.subscribe(None).await.map(|_| ()),
		Err(err) => Err(err),
	};
	assert!(subscribed.is_err(), "retired handle subscribed to B's late track");

	// Fresh catalog handles start fresh pins instead of sharing the old Source's cache.
	let fresh = moq_mux::Source::new(viewer.clone(), viewer.request("live/catalog.hang", None).await.unwrap());
	let mut fresh_catalog = fresh
		.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let snapshot = fresh_catalog.next().await.unwrap().unwrap().value;
	let reference = &snapshot.audio.renditions["audio"];
	let new = fresh.resolve(reference.broadcast.as_ref()).await.unwrap();
	if version == LITE_07 {
		assert_eq!(
			new.info().identity.as_ref(),
			Some(&b),
			"only lite-07 carries the identity"
		);
	}
	assert!(!new.is_clone(&pinned));
	let mut new_subscription = new.track("audio").unwrap().subscribe(None).await.unwrap();
	let new_frame = read(&mut new_subscription).await;
	assert!(new_frame.starts_with("B:"), "fresh subscription read {new_frame}");

	// A still serves its held reader. Withdrawing B reveals A to fresh readers too.
	second_connection.abort(moq_net::Error::Stream(moq_net::StreamError::Cancel));
	drop(second);
	drop(second_origin);
	changed(&mut catalog_follow).await;
	changed(&mut media_follow).await;
	let returned = viewer.request("live/media", None).await.unwrap();
	let mut returned = returned.track("audio").unwrap().subscribe(None).await.unwrap();
	// A latest-group subscription drops a group the moment a newer one arrives, even with its
	// frame read off but not yet its end. Write the next group only once the first is whole.
	assert_eq!(
		read(&mut returned).await,
		"A:2",
		"the fallback starts at A's newest group"
	);
	write(&first.media, "A:3");
	assert_eq!(read(&mut returned).await, "A:3");
	assert_eq!(read(&mut subscription).await, "A:3");
}

macro_rules! versions {
	($($name:ident: $version:literal),+ $(,)?) => {$(
		#[tokio::test]
		async fn $name() {
			replacement($version).await;
		}
	)+};
}

versions! {
	lite07: "moq-lite-07",
	ietf22: "moq-transport-22",
}

/// A derivative published beneath its source's path, as `moq transcode` does, ends a TS export
/// cleanly while the source stays up: its route covers the path without serving a catalog there.
/// The source refuses that catalog on every version, so the export ends once its follow runs out,
/// rather than wait longer for an answer.
async fn nested_end(version: &str) {
	const NESTED: &str = "cam.hang/transcode.hang";
	let relay = relay().await;
	let publish = |path: &'static str, options: origin::RouteOptions| {
		let publisher = client(version);
		let url = relay.url.clone();
		async move {
			let origin = moq_tokio::origin::spawn();
			let route = origin.route(path, options).unwrap();
			let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
			let _ = route.announce();
			let connection = publisher.with_publisher(&origin).connect(url).await.unwrap();
			(catalog, route, connection, origin)
		}
	};
	let _source = publish("cam.hang", origin::RouteOptions::default()).await;

	for stitch in [false, true] {
		let (mut catalog, route, _connection, _origin) = publish(NESTED, origin::RouteOptions::hidden()).await;
		let viewer_origin = moq_tokio::origin::spawn();
		let viewer = viewer_origin.consume();
		let mut routes = viewer.routes();
		let _viewer_connection = client(version)
			.with_subscriber(viewer_origin)
			.connect(relay.url.clone())
			.await
			.unwrap();
		while !matches!(
			routes.next().await.unwrap(),
			origin::RouteEvent { kind: origin::RouteKind::Start, announce, .. } if announce.prefix.as_str() == NESTED
		) {}

		let nested = moq_mux::Source::new(viewer.clone(), viewer.request(NESTED, None).await.unwrap());
		let read = nested.catalog::<()>(Default::default()).await.unwrap();
		let mut watched = nested.catalog::<()>(Default::default()).await.unwrap();
		let export = moq_mux::container::ts::Export::new(nested, read, Duration::ZERO);
		let follow = Duration::from_secs(1);
		let mut follower = moq_mux::container::ts::Follower::new(export)
			.unwrap()
			.with_follow(follow)
			.with_stitch(stitch);

		// The route goes once the viewer read the end, which it would cut short.
		catalog.finish().unwrap();
		while watched.next().await.unwrap().is_some() {}
		drop((catalog, route));
		let end = kio::clock::timeout(Duration::from_secs(20), follower.next())
			.await
			.expect("the source's route must not keep the export");
		assert!(matches!(end, Ok(None)), "stitch {stitch}: {end:?}");
	}
}

#[tokio::test]
async fn a_nested_end_under_its_source_is_clean_on_lite07() {
	nested_end(LITE_07).await;
}

#[tokio::test]
async fn a_nested_end_under_its_source_is_clean_on_lite06() {
	nested_end("moq-lite-06").await;
}

#[tokio::test]
async fn a_nested_end_under_its_source_is_clean_on_ietf22() {
	nested_end("moq-transport-22").await;
}

/// A worker claiming `live`, answering each request with a job's exact route: the catalog,
/// which names `./media`, and the media it references.
struct Worker {
	claim: origin::Claim,
	jobs: std::sync::Arc<std::sync::Mutex<Vec<Job>>>,
}

/// One answered request, held so its route stays advertised.
struct Job {
	path: String,
	route: origin::Route,
	_catalog: Option<moq_mux::catalog::Producer>,
	media: Option<track::Producer>,
}

impl Worker {
	fn new(origin: &origin::Producer) -> Self {
		let claim = origin.claim("live", origin::RouteOptions::default()).unwrap();
		let jobs = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
		let (handler, answered) = (claim.clone(), jobs.clone());
		tokio::spawn(async move {
			while let Some(request) = handler.requested().await {
				let path = request.path().to_string();
				let route = request.route(origin::RouteOptions::hidden()).unwrap();
				let (catalog, media) = match path.as_str() {
					"live/catalog.hang" => {
						let mut catalog =
							moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default())
								.unwrap();
						catalog
							.mutate(
								|catalog| {
									let mut audio =
										hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
									audio.broadcast = Some(moq_net::path::Relative::new("./media").unwrap());
									catalog.audio.renditions.insert("audio".into(), audio);
								},
								None,
							)
							.unwrap();
						(Some(catalog), None)
					}
					_ => {
						let media = route
							.broadcast()
							.create_track(
								"audio",
								track::Info::default().with_timescale(moq_net::Timescale::MILLI),
							)
							.unwrap();
						write(&media, "job:0");
						(None, Some(media))
					}
				};
				route.announce().unwrap();
				answered.lock().unwrap().push(Job {
					path,
					route,
					_catalog: catalog,
					media,
				});
			}
		});
		Self { claim, jobs }
	}

	fn answered(&self) -> Vec<String> {
		self.jobs.lock().unwrap().iter().map(|job| job.path.clone()).collect()
	}
}

/// Wake the worker for `path` through the claim and wait for the job's own route to reach the
/// viewer. The job carries another identity than the claim's, so the first subscription
/// through the claim is reset rather than read: a player holding one stream requests again.
async fn wake(viewer: &origin::Consumer, routes: &mut origin::Routes, path: &str, track: &str) {
	let cold = viewer.request(path, None).await.unwrap();
	let first = cold.track(track).unwrap().subscribe(None).await;
	if let Ok(mut first) = first {
		assert!(
			kio::clock::timeout(Duration::from_secs(10), first.recv_group())
				.await
				.expect("the first subscription hung")
				.is_err(),
			"the first subscription through the claim read the job"
		);
	}
	loop {
		match routes.next().await.unwrap() {
			origin::RouteEvent {
				kind: origin::RouteKind::Start,
				announce,
				..
			} if announce.prefix.as_str() == path => break,
			_ => {}
		}
	}
}

/// A player reads a worker's jobs over a real lite-07 relay once each job's own route has
/// reached it: the catalog and its pinned media each restart the first request through the
/// claim onto the job, under the job's identity, never the claim's. Once the media job ends,
/// the claim keeps its identity and the held pin is refused rather than answered by a
/// restarted job.
#[tokio::test]
async fn a_player_reads_a_claims_jobs_under_their_own_identities() {
	let relay = relay().await;
	let worker_origin = moq_tokio::origin::spawn();
	let worker = Worker::new(&worker_origin);
	let routing = worker.claim.identity();
	let _worker_connection = client(LITE_07)
		.with_publisher(&worker_origin)
		.connect(relay.url.clone())
		.await
		.unwrap();
	let viewer_origin = moq_tokio::origin::spawn();
	let viewer = viewer_origin.consume();
	let mut routes = viewer.routes();
	let _viewer_connection = client(LITE_07)
		.with_subscriber(viewer_origin)
		.connect(relay.url.clone())
		.await
		.unwrap();
	assert!(matches!(
		routes.next().await,
		Some(origin::RouteEvent {
			kind: origin::RouteKind::Start,
			..
		})
	));

	wake(&viewer, &mut routes, "live/catalog.hang", hang::Catalog::DEFAULT_NAME).await;
	wake(&viewer, &mut routes, "live/media", "audio").await;
	assert_eq!(worker.answered(), ["live/catalog.hang", "live/media"]);

	let held = viewer.request("live/catalog.hang", None).await.unwrap();
	let source = moq_mux::Source::new(viewer.clone(), held);
	let mut catalog = source
		.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let snapshot = catalog.next().await.unwrap().unwrap().value;
	let reference = &snapshot.audio.renditions["audio"];
	let pinned = source.resolve(reference.broadcast.as_ref()).await.unwrap();
	let media_identity = worker
		.jobs
		.lock()
		.unwrap()
		.iter()
		.find(|job| job.media.is_some())
		.unwrap()
		.route
		.identity();
	assert_eq!(pinned.info().identity.as_ref(), Some(&media_identity));
	assert_ne!(media_identity, routing, "the job serves the claim's identity");
	let mut subscription = pinned.track("audio").unwrap().subscribe(None).await.unwrap();
	assert_eq!(read(&mut subscription).await, "job:0");
	assert_eq!(worker.answered(), ["live/catalog.hang", "live/media"]);

	// The media job ends: only its path ends, and nothing answers the old pin again.
	let media = {
		let mut jobs = worker.jobs.lock().unwrap();
		let index = jobs.iter().position(|job| job.media.is_some()).unwrap();
		jobs.remove(index)
	};
	media.route.broadcast().close();
	drop(media);
	assert_eq!(worker.claim.identity(), routing, "the job's end moved the claim");
	loop {
		match routes.next().await.unwrap() {
			origin::RouteEvent {
				kind: origin::RouteKind::End | origin::RouteKind::Offline,
				announce: end,
				..
			} if end.prefix.as_str() == "live/media" => break,
			_ => {}
		}
	}
	assert!(
		viewer.request("live/media", media_identity).await.is_err(),
		"a request pinned to the ended job resolved"
	);
	assert_eq!(
		worker.answered(),
		["live/catalog.hang"],
		"a pinned request woke the worker"
	);
}

/// A player reads a worker's jobs over a real lite-07 relay without waking them first: the
/// catalog and the media it references each resolve through the claim, whose broadcast each
/// job's own route supersedes, and the source follows both onto their jobs. Each path wakes the
/// worker once.
#[tokio::test]
async fn a_player_follows_a_cold_claim_onto_its_jobs() {
	let watchdog = Duration::from_secs(10);
	let relay = relay().await;
	let worker_origin = moq_tokio::origin::spawn();
	let worker = Worker::new(&worker_origin);
	let routing = worker.claim.identity();
	let _worker_connection = client(LITE_07)
		.with_publisher(&worker_origin)
		.connect(relay.url.clone())
		.await
		.unwrap();
	let viewer_origin = moq_tokio::origin::spawn();
	let viewer = viewer_origin.consume();
	let mut routes = viewer.routes();
	let _viewer_connection = client(LITE_07)
		.with_subscriber(viewer_origin)
		.connect(relay.url.clone())
		.await
		.unwrap();
	assert!(matches!(
		routes.next().await,
		Some(origin::RouteEvent {
			kind: origin::RouteKind::Start,
			..
		})
	));

	let cold = viewer.request("live/catalog.hang", None).await.unwrap();
	let source = moq_mux::Source::new(viewer.clone(), cold);
	let mut catalog = kio::clock::timeout(watchdog, source.catalog::<()>(moq_mux::catalog::CatalogFormat::Hang))
		.await
		.expect("the catalog hung")
		.expect("the catalog follows onto its job");
	assert_ne!(source.broadcast().info().identity.as_ref(), Some(&routing));
	let snapshot = catalog.next().await.unwrap().unwrap().value;
	let reference = &snapshot.audio.renditions["audio"];
	let binding = source.bind(reference.broadcast.as_ref()).unwrap();
	let (media, mut subscription) = kio::clock::timeout(watchdog, binding.subscribe("audio", None))
		.await
		.expect("the media hung")
		.expect("the media follows onto its job");
	assert_ne!(media.info().identity.as_ref(), Some(&routing));
	assert_eq!(read(&mut subscription).await, "job:0");
	assert_eq!(worker.answered(), ["live/catalog.hang", "live/media"]);
}
