//! Datagram delivery over native QUIC through a bufferbloated bottleneck.
//!
//! One stock server publishes a datagram track to two viewers: one on loopback and one
//! behind a rate limit below the offered bitrate, with a deep queue that drops what overflows
//! it. Datagrams are best-effort, so this records what each viewer got rather than timing
//! the work: the in-memory `session_delivery_datagram` benchmark owns protocol CPU, which
//! here would mix with QUIC, the shaper and the kernel.

use std::{sync::Arc, time::Duration};

use bytes::Bytes;
use moq_net::Timestamp;
use moq_tokio::quic::{driver, web};

use crate::receive_credit::{dial, rand_seed};

const TIMEOUT: Duration = Duration::from_secs(10);

/// How long a viewer waits for another datagram once the publisher has stopped.
const QUIET: Duration = Duration::from_secs(1);

/// The slow viewer's bottleneck, both ways: half the overloaded cell's offered rate.
const BOTTLENECK: u64 = 2_000_000;

/// Bytes per datagram payload: a typical full datagram once headers are added.
const PAYLOAD: usize = 1000;

/// How long each cell publishes.
const RUN: Duration = Duration::from_secs(8);

/// How long a datagram may take before it is late: twice the bottleneck's queue, so only one
/// that waited in the sender is.
const MAX_DELAY: Duration = Duration::from_millis(500);

/// A bottleneck below the offered bitrate, behind a deep but finite queue that drops what
/// overflows it. No random loss: every drop is congestion.
fn bufferbloat() -> moq_shaper::Profile {
	moq_shaper::Profile {
		delay: Duration::from_millis(10),
		rate: Some(moq_shaper::Rate {
			bits_per_second: BOTTLENECK,
			// One datagram, so a flight is paced rather than let through whole.
			burst: 1500,
			queue: Duration::from_millis(250),
		}),
		..Default::default()
	}
}

fn timed() -> moq_net::datagram::Info {
	moq_net::datagram::Info::default().with_timescale(moq_net::Timescale::MILLI)
}

/// One offered load.
#[derive(Clone, Copy)]
struct Cell {
	name: &'static str,
	/// Time between datagrams.
	interval: Duration,
	/// Whether the viewers ask for [`MAX_DELAY`].
	bounded: bool,
}

/// A datagram's payload: its index, then a fill derived from it, so a crossed, truncated
/// or corrupted delivery fails.
fn payload(index: u64) -> Bytes {
	let mut bytes = vec![index as u8; PAYLOAD];
	bytes[..8].copy_from_slice(&index.to_le_bytes());
	Bytes::from(bytes)
}

/// The index `payload` encoded, checking the rest of it.
fn decode(payload: &[u8]) -> u64 {
	assert_eq!(payload.len(), PAYLOAD, "datagram truncated");
	let index = u64::from_le_bytes(payload[..8].try_into().unwrap());
	assert!(
		payload[8..].iter().all(|byte| *byte == index as u8),
		"datagram corrupted"
	);
	index
}

/// A viewer's session to the server, `through` a shaper or direct.
struct Viewer {
	name: &'static str,
	datagrams: moq_net::datagram::Consumer,
	conn: driver::connection::Connection,
	/// Held for its max delay, which moq-lite-06 carries on the subscription the name's
	/// datagrams share.
	_stream: Option<moq_net::track::Subscriber>,
	_session: moq_net::Session,
	_endpoint: driver::endpoint::Endpoint,
}

impl Viewer {
	async fn connect(name: &'static str, version: moq_net::Version, addr: std::net::SocketAddr, bounded: bool) -> Self {
		let (endpoint, conn) = dial(version, addr, Default::default()).await;

		let origin = moq_tokio::origin::spawn();
		let transport = web::Session::raw(conn.clone());
		let (session, driver) = moq_net::Client::new()
			.with_versions(version.into())
			.with_subscriber(origin.clone())
			.connect(moq_net::clock::Instant::now(), transport)
			.await
			.expect("client handshake");
		tokio::spawn(moq_net::clock::run(driver));

		let consumer = origin.consume();
		let broadcast = kio::clock::timeout(TIMEOUT, consumer.follow("room", None).unwrap().available())
			.await
			.expect("resolve timeout")
			.expect("broadcast resolves")
			.unwrap();
		let stream = match bounded {
			true => {
				let range = moq_net::track::Range::from(moq_net::track::Start::Live {
					min: None,
					max: Some(MAX_DELAY),
				});
				let subscription = moq_net::track::Subscription::default().with_ranges([range]);
				let track = broadcast.track("audio").expect("stream track");
				Some(
					kio::clock::timeout(TIMEOUT, track.subscribe(subscription))
						.await
						.expect("subscribe timeout")
						.expect("subscribe"),
				)
			}
			false => None,
		};
		let datagrams = broadcast.datagrams("audio").expect("datagram track");
		// Answered once the publisher's session reads the track, so what it sends next arrives.
		kio::clock::timeout(TIMEOUT, datagrams.info())
			.await
			.expect("subscribe timeout")
			.expect("subscribe");
		Self {
			name,
			datagrams,
			conn,
			_stream: stream,
			_session: session,
			_endpoint: endpoint,
		}
	}

	/// Every datagram until [`QUIET`] passes without one after `done` is set: each one's
	/// index and arrival time.
	async fn receive(mut self, done: Arc<tokio::sync::Notify>) -> (Self, Vec<(u64, kio::clock::Instant)>) {
		let mut arrivals = Vec::new();
		let finished = done.notified();
		tokio::pin!(finished);
		let mut stopping = false;
		loop {
			let next = self.datagrams.recv();
			let datagram = if stopping {
				match kio::clock::timeout(QUIET, next).await {
					Ok(datagram) => datagram,
					Err(_) => break,
				}
			} else {
				tokio::select! {
					datagram = next => datagram,
					_ = &mut finished => {
						stopping = true;
						continue;
					}
				}
			};
			let datagram = datagram.expect("datagram").expect("track ended");
			arrivals.push((decode(&datagram.payload), kio::clock::now()));
		}
		(self, arrivals)
	}
}

/// What one viewer got of `offered` datagrams sent at `sent`.
struct Report {
	received: usize,
	/// Datagrams offered that did not arrive within [`MAX_DELAY`], lost ones included.
	late: usize,
	/// Arrivals with a lower index than one already received.
	reordered: usize,
	/// QUIC DATAGRAM frames the viewer's connection received.
	frames: u64,
	/// From the publisher's append to the viewer's receive, sorted.
	latency: Vec<Duration>,
}

impl Report {
	fn new(viewer: &Viewer, arrivals: &[(u64, kio::clock::Instant)], sent: &[kio::clock::Instant]) -> Self {
		let mut seen = vec![false; sent.len()];
		let mut newest = None;
		let mut reordered = 0;
		let mut latency = Vec::with_capacity(arrivals.len());
		for &(index, arrived) in arrivals {
			let slot = seen.get_mut(index as usize).expect("an index never offered");
			assert!(!*slot, "{}: datagram {index} delivered twice", viewer.name);
			*slot = true;
			if newest.is_some_and(|newest| index < newest) {
				reordered += 1;
			}
			newest = newest.max(Some(index));
			latency.push(arrived.saturating_duration_since(sent[index as usize]));
		}
		latency.sort();
		Self {
			received: arrivals.len(),
			late: sent.len() - latency.partition_point(|latency| *latency <= MAX_DELAY),
			reordered,
			frames: viewer.conn.stats().frame_rx.datagram,
			latency,
		}
	}

	fn percentile(&self, p: usize) -> f64 {
		self.latency
			.get(self.latency.len().saturating_sub(1) * p / 100)
			.map_or(f64::NAN, |latency| latency.as_secs_f64() * 1e3)
	}
}

/// Publish datagrams at `cell`'s rate to a loopback viewer and a bufferbloated one.
async fn measure(version: &str, cell: Cell) {
	let _ = rind_rustls::default_provider().install_default();
	let version: moq_net::Version = version.parse().expect("version");

	let publisher = moq_tokio::origin::spawn();
	let broadcast = publisher
		.route("room", moq_net::origin::RouteOptions::hidden())
		.expect("broadcast");
	let mut datagrams = broadcast.broadcast().create_datagrams("audio", timed()).unwrap();
	let _stream = cell.bounded.then(|| {
		let info = moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI);
		broadcast.broadcast().create_track("audio", info).unwrap()
	});
	broadcast.announce().expect("announce");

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
	let shaper = moq_shaper::Shaper::bind(moq_shaper::Config {
		bind: "127.0.0.1:0".parse().unwrap(),
		target: server_addr,
		seed: rand_seed(),
		up: bufferbloat(),
		down: bufferbloat(),
	})
	.await
	.expect("start the shaper");
	let accept = tokio::spawn(async move {
		loop {
			let request = server.accept().await.expect("accept");
			let session = request.with_publisher(&publisher).ok().await.expect("session");
			tokio::spawn(async move {
				let _ = session.closed().await;
			});
		}
	});

	let viewers = [
		Viewer::connect("loopback", version, server_addr, cell.bounded).await,
		Viewer::connect("bufferbloat", version, shaper.addr(), cell.bounded).await,
	];

	let done = Arc::new(tokio::sync::Notify::new());
	let receivers: Vec<_> = viewers
		.into_iter()
		.map(|viewer| tokio::spawn(viewer.receive(done.clone())))
		.collect();
	let offered = (RUN.as_nanos() / cell.interval.as_nanos()) as u64;
	let mut sent = Vec::with_capacity(offered as usize);
	let mut ticks = kio::clock::interval(cell.interval);
	ticks.set_missed_tick_behavior(kio::clock::MissedTickBehavior::Burst);
	for index in 0..offered {
		ticks.tick().await;
		sent.push(kio::clock::now());
		datagrams
			.write(moq_net::datagram::Datagram::new(
				Timestamp::from_millis(index).unwrap(),
				payload(index),
			))
			.expect("write datagram");
	}
	done.notify_waiters();

	// Drain every viewer before the shaper's snapshot, so its drops and any forwarding
	// failure cover the same window as `received` and `lost`.
	let mut finished = Vec::with_capacity(receivers.len());
	for receiver in receivers {
		finished.push(receiver.await.unwrap());
	}
	let shaped = shaper.verify().unwrap_or_else(|err| panic!("shaper: {err:#}"));
	for (viewer, arrivals) in finished {
		let report = Report::new(&viewer, &arrivals, &sent);
		let overflowed = if viewer.name == "bufferbloat" {
			shaped.down.overflowed
		} else {
			0
		};
		println!(
			"{version},{},{},{offered},{},{},{},{overflowed},{},{},{:.1},{:.1},{:.1}",
			cell.name,
			viewer.name,
			offered as usize - report.received,
			report.late,
			offered.saturating_sub(report.frames + overflowed),
			report.frames as i64 - report.received as i64,
			report.reordered,
			report.percentile(50),
			report.percentile(99),
			report.percentile(100),
		);
		if viewer.name == "loopback" {
			// The slow viewer's queue and drops must not reach the other session.
			assert_eq!(
				report.received as u64, offered,
				"{version}: the loopback viewer lost datagrams"
			);
		}
	}
	accept.abort();
}

/// Datagram delivery to a loopback viewer and a bufferbloated one, below and above the
/// bottleneck's rate. Reports per viewer the datagrams offered and lost, those that did not
/// arrive within [`MAX_DELAY`], those that never left the sender (so approximate as the next),
/// those the bottleneck's full queue dropped (UDP packets, so approximate), QUIC DATAGRAM
/// frames received that delivered no datagram (padding, or ones the session discarded),
/// reordered arrivals, and append-to-receive latency percentiles. Only `offered` is a
/// workload dimension; the counts are `_packets` columns, all smaller-is-better, so the
/// nightly benchmark table records them as measurements (see bench/README.md). What the
/// sender's QUIC datagram buffer holds waits there until it is sent or displaced, or in a
/// `_max_delay` cell until it would arrive late. Only moq-lite-05 and 06 let a datagram's
/// subscription ask for that. Fails if a datagram arrives twice or corrupted, or if the
/// loopback viewer loses any. Run by nightly.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "release benchmark, run by nightly"]
async fn benchmark_datagram_delivery() {
	let cells = [
		// 1 Mbit/s of payload: under the bottleneck.
		Cell {
			name: "under",
			interval: Duration::from_millis(8),
			bounded: false,
		},
		// 4 Mbit/s of payload: twice the bottleneck.
		Cell {
			name: "over",
			interval: Duration::from_millis(2),
			bounded: false,
		},
	];
	let bounded = [("under_max_delay", cells[0]), ("over_max_delay", cells[1])].map(|(name, cell)| Cell {
		name,
		bounded: true,
		..cell
	});
	println!(
		"version,cell,viewer,offered,lost_packets,late_packets,unsent_packets,overflowed_packets,undelivered_frame_packets,reordered_packets,p50_ms,p99_ms,max_ms"
	);
	for version in ["moq-lite-06", "moq-lite-07", "moq-transport-22"] {
		for cell in cells {
			measure(version, cell).await;
		}
	}
	for cell in bounded {
		measure("moq-lite-06", cell).await;
	}
}
