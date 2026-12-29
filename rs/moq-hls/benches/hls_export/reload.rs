//! Each iteration publishes a two-second GOP (four part cuts per rendition).
//! Compare one successful classic refresh per GOP to a held request for each part.
//! Divide CPU and counters by four times the number of renditions for per-part costs.
use super::*;
use futures_util::{StreamExt, stream::FuturesUnordered};
use moq_hls::{Server, server::Request};
use std::cell::Cell;
use swole::{Counter, bench};

static REQUESTS: Counter = Counter::new("origin_requests");
static WAKES: Counter = Counter::new("reload_repolls");
static RENDERS: Counter = Counter::new("playlist_renders");
static PARTS: Counter = Counter::new("published_parts");

fn cases() -> Vec<Case> {
	[1, 4, 8]
		.into_iter()
		.flat_map(|renditions| {
			[1, 16, 128].map(|waiters| Case {
				renditions,
				waiters,
				..VIDEO
			})
		})
		.collect()
}

struct Ladder {
	server: Server,
	routes: Vec<Route>,
	tracks: Vec<track::Producer>,
	msn: Cell<u64>,
	viewers: usize,
	_catalog: moq_json::snapshot::Producer<Catalog>,
	_route: moq_net::origin::Route,
	_origin: moq_net::origin::Producer,
	runtime: tokio::runtime::Runtime,
}

/// Viewers of a server that opted into Low-Latency HLS.
fn low_latency(case: Case) -> Ladder {
	let mut config = moq_hls::server::Config::default();
	config.low_latency = true;
	ladder(case, config)
}

/// Viewers of a server's default classic playlists.
fn plain(case: Case) -> Ladder {
	ladder(case, Default::default())
}

fn ladder(case: Case, config: moq_hls::server::Config) -> Ladder {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.start_paused(true)
		.build()
		.unwrap();
	let _entered = runtime.enter();
	let origin = moq_tokio::origin::spawn();
	let identity = moq_net::Identity::random();
	let token = moq_hls::export::token(&identity);
	let route = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(identity, 0),
		)
		.unwrap();
	let broadcast = route.broadcast();
	let mut catalog = Catalog::default();
	catalog.sync.interval = Some(Duration::from_secs(2));
	let mut tracks = Vec::new();
	let mut routes = Vec::new();
	for i in 0..case.renditions {
		let name = format!("media{i}");
		let track = broadcast
			.create_track(
				name.clone(),
				track::Info::default().with_timescale(moq_net::Timescale::MILLI),
			)
			.unwrap();
		let mut config = VideoConfig::new(VideoCodec::VP8);
		config.coded_width = Some(320);
		config.coded_height = Some(240);
		config.framerate = Some(30.0);
		catalog.video.renditions.insert(name.clone(), config);
		routes.push(Route::parse(&format!("/live/@{token}/video/{name}/media.m3u8")).unwrap());
		for msn in 0..2 {
			publish(&track, 1, msn);
		}
		tracks.push(track);
	}
	let track = broadcast
		.create_track(hang::Catalog::DEFAULT_NAME, hang::Catalog::default_track_info())
		.unwrap();
	let mut publisher =
		moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false));
	publisher.update(&catalog, Timestamp::ZERO).unwrap();
	let (server, driver) = Server::new(origin.consume(), config);
	runtime.spawn(driver.run());
	for route in &routes {
		assert_eq!(
			runtime.block_on(server.respond(route, Request::default())).status(),
			200
		);
	}
	Ladder {
		server,
		routes,
		tracks,
		msn: Cell::new(2),
		viewers: case.waiters,
		_catalog: publisher,
		_route: route,
		_origin: origin,
		runtime,
	}
}

impl Ladder {
	fn run(&self, blocking: bool) {
		let msn = self.msn.get();
		self.msn.set(msn + 1);
		self.runtime.block_on(async {
			let mut groups = Vec::new();
			for track in &self.tracks {
				let timestamp = Timestamp::from_millis(msn * 2000).unwrap();
				let mut buf = BytesMut::new();
				hang::container::Frame {
					timestamp,
					payload: Bytes::from_static(&[0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0]),
				}
				.encode(&mut buf)
				.unwrap();
				groups.push(
					track
						.append_group(moq_net::frame::Frame::new(timestamp, buf.freeze()))
						.unwrap(),
				);
			}
			// One FIFO bottleneck per rendition, at the playback fixture's 1 Mbit/s.
			// Each response joins behind all bytes queued before it. Only one response
			// per viewer can be in flight, so backpressure bounds the queue.
			let links: Vec<_> = self.routes.iter().map(|_| Cell::new(kio::clock::now())).collect();
			let viewers = self.routes.iter().zip(&links).flat_map(|(route, link)| {
				(0..self.viewers).map(move |v| async move {
					for part in 0..4 {
						if !blocking {
							if part != 3 {
								continue;
							}
							kio::clock::sleep(Duration::from_secs(2)).await;
						}
						let mut query = format!("jwt={v}");
						if blocking {
							query.push_str(&format!("&_HLS_msn={msn}&_HLS_part={part}"));
						}
						REQUESTS.add(1);
						let mut response = std::pin::pin!(self.server.respond(route, Request::new(Some(&query))));
						let mut first = true;
						let response = std::future::poll_fn(|cx| {
							if !first {
								WAKES.add(1);
							}
							first = false;
							response.as_mut().poll(cx)
						})
						.await;
						assert_eq!(response.status(), 200);
						RENDERS.add(1);
						let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
						let end = link
							.get()
							.max(kio::clock::now())
							.saturating_add(Duration::from_secs_f64(body.len() as f64 / 125_000.));
						link.set(end);
						kio::clock::sleep_until(end).await;
					}
				})
			});
			let feed = async {
				for part in 0..4 {
					kio::clock::sleep(Duration::from_millis(500)).await;
					for group in &mut groups {
						for frame in (part * 15 + 1)..=((part + 1) * 15).min(59) {
							let timestamp = Timestamp::from_millis(msn * 2000 + frame * 2000 / 60).unwrap();
							hang::container::Frame {
								timestamp,
								payload: Bytes::from_static(&[0x31, 0, 0]),
							}
							.write_to(group)
							.unwrap();
						}
						PARTS.add(1);
					}
				}
				for group in groups {
					group.finish_at((msn + 1) * 2000).unwrap();
				}
			};
			let viewers = viewers.collect::<FuturesUnordered<_>>();
			tokio::join!(viewers.collect::<Vec<_>>(), feed);
		});
	}
}

#[bench(args=cases(),setup=low_latency)]
fn held(ladder: &Ladder) {
	ladder.run(true)
}

#[bench(args=cases(),setup=plain)]
fn classic(ladder: &Ladder) {
	ladder.run(false)
}
