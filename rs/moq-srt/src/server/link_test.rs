//! What both ends of a push log of their link, over a queue that fills and then drops.

use kio::clock::sim;
use kuic::sim::Bottleneck;

use super::pull_test::{GROUP, host, publish};
use super::*;

/// The one-way delay of the path, each way.
const DELAY: Duration = Duration::from_millis(20);

/// One end of a connection: its lines' counts summed, and its last round trip.
#[derive(Debug, Default)]
struct End {
	lines: usize,
	rtt: Option<String>,
	packets: u64,
	lost: u64,
	retransmitted: u64,
	dropped: u64,
}

impl End {
	/// Read the lines of the end whose peer is `peer`.
	fn read(logs: &[&str], peer: SocketAddr) -> Self {
		let mut end = Self::default();
		for line in logs {
			let Some((_, fields)) = line.split_once("SRT link ") else {
				continue;
			};
			let fields: std::collections::HashMap<_, _> =
				fields.split(' ').filter_map(|field| field.split_once('=')).collect();
			if fields["peer"] != peer.to_string() {
				continue;
			}
			let count = |name| fields[name].parse::<u64>().unwrap();
			end.lines += 1;
			end.rtt = fields.get("rtt").map(|rtt| rtt.to_string());
			end.packets += count("packets");
			end.lost += count("lost");
			end.retransmitted += count("retransmitted");
			end.dropped += count("dropped");
		}
		end
	}
}

/// What a push did: its importing and exporting ends' wire bytes, the packets the network's queues
/// dropped, and the reports its broadcast published.
struct Pushed {
	importer: SocketAddr,
	exporter: SocketAddr,
	received: Wire,
	sent: Wire,
	queue_drops: u64,
	reports: Vec<hang::stats::Snapshot>,
}

impl Pushed {
	/// The contribution link in the final report.
	fn ingest(&self) -> &hang::stats::Ingest {
		&self.reports.last().expect("a report").ingest
	}
}

/// An origin driven for the rest of the simulation.
fn origin() -> origin::Producer {
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	drop(sim::spawn(moq_net::clock::run(driver)));
	origin
}

/// The one handle of a gateway's reports, sampled every second as `moq import --report` does.
fn sampled() -> report::Reports {
	let reports = report::Reports::default();
	let sampler = reports.clone();
	drop(sim::spawn(async move {
		loop {
			kio::clock::sleep(Duration::from_secs(1)).await;
			sampler.update(Default::default());
		}
	}));
	reports
}

/// Every report the broadcast at `path` publishes, through its final one.
async fn reported(consumer: origin::Consumer, path: String) -> Vec<hang::stats::Snapshot> {
	let broadcast = consumer.follow(path.as_str(), None).unwrap().available().await;
	let track = broadcast.unwrap().unwrap().track(hang::stats::TRACK).unwrap();
	let config = hang::catalog::JsonConfig::new(hang::catalog::Mode::Snapshot);
	let mut reader = moq_mux::json::Consumer::from_track(track, &config).await.unwrap();
	let mut reports = Vec::new();
	while let Some(report) = kio::wait(|waiter| reader.poll_next(waiter)).await.unwrap() {
		reports.push(report.value);
	}
	reports
}

/// Push eight seconds of video at `latency` through a link of `kbps` that queues `queue` before
/// it drops.
fn push(latency: Duration, kbps: u64, queue: Duration) -> Pushed {
	let link = Bottleneck::timed(kbps * 1000 / 8, queue);
	push_each(latency, vec![Some(link)]).remove(0)
}

/// Push eight seconds of video at `latency` from a [`Client`](crate::Client) per link into one
/// [`Server`], whose connections share one gateway's reports. A `None` link never queues.
fn push_each(latency: Duration, links: Vec<Option<Bottleneck>>) -> Vec<Pushed> {
	sim::run_seeded(1, async move {
		let network = kuic::sim::udp::Network::new(1);
		let config = |host| Config {
			latency,
			sim: Some(host),
		};
		let listening = host(&network, 1);
		let importer = listening.bind;
		let mut server = Server::bind(importer, config(listening)).await.unwrap();
		let destination = origin();
		let reports = sampled();

		let mut pushes = Vec::new();
		for (index, link) in links.into_iter().enumerate() {
			let calling = host(&network, 2 + index as u8);
			let exporter = calling.bind;
			network.path(exporter, importer, |path| {
				path.latency = DELAY;
				path.link.bottleneck = link;
			});
			network.path(importer, exporter, |path| path.latency = DELAY);

			let name = format!("live/{index}");
			let client = crate::Client::new(importer, name.as_str(), config(calling)).unwrap();
			let (received, sent) = (Wire::new(), Wire::new());

			// A keyframe of 60 kB a second, amid 800 kb/s.
			let size = |index: u64| if index.is_multiple_of(GROUP) { 60_000 } else { 4_000 };
			let source = origin();
			drop(sim::spawn(publish(source.clone(), 8 * GROUP, size, None)));
			let wire = sent.clone();
			let called = sim::spawn(async move {
				let consumer = source.consume();
				let mut export = Export::new(&consumer, moq_net::Path::from_static("live"));
				export.wire = wire;
				client.publish(export).await
			});

			// One caller at a time, so this is `name`'s.
			let Some(Request::Publish(request)) = server.accept().await else {
				panic!("m=publish must create a publish request");
			};
			assert_eq!(request.resource(), name);
			let reader = sim::spawn(reported(destination.consume(), name.clone()));
			let (destination, wire, reports) = (destination.clone(), received.clone(), reports.clone());
			let served = sim::spawn(async move {
				let mut import = Import::new(&destination, moq_net::Path::new(&name).unwrap());
				import.wire = wire;
				// The fixture's video is filler no demuxer takes apart.
				import.mode = ImportMode::Passthrough;
				import.ingest.linger = Duration::ZERO;
				import.ingest.report = Some(reports);
				request.accept(import).await
			});
			pushes.push((exporter, received, sent, called, served, reader));
		}

		// Listening until every push ends keeps the server's socket open.
		let mut pushed = Vec::new();
		for (exporter, received, sent, called, served, reader) in pushes {
			served.await.unwrap().unwrap();
			called.await.unwrap().unwrap();
			pushed.push(Pushed {
				importer,
				exporter,
				received,
				sent,
				queue_drops: network.totals().queue_drops,
				reports: reader.await.unwrap(),
			});
		}
		drop(server);
		pushed
	})
}

/// Keyframes overflow the queue of a link with room to repair them inside a long latency.
#[test]
#[tracing_test::traced_test]
fn repaired_loss_drops_nothing() {
	let pushed = push(Duration::from_secs(2), 4_000, Duration::from_millis(50));
	assert!(pushed.queue_drops > 0, "the queue never overflowed");
	logs_assert(|logs| {
		let import = End::read(logs, pushed.exporter);
		let export = End::read(logs, pushed.importer);
		for end in [&import, &export] {
			assert!(end.lines > 1, "{end:?}");
			assert!(end.rtt.is_some(), "{end:?}");
			assert!(end.packets > 0 && end.lost > 0 && end.retransmitted > 0, "{end:?}");
			assert_eq!(end.dropped, 0, "{end:?}");
		}
		assert_eq!(import.packets, export.packets, "{import:?} {export:?}");
		Ok(())
	});
	assert!(pushed.sent.lost_bytes() > 0);
	assert!(pushed.sent.lost_bytes() < pushed.sent.sent_bytes());
	assert_eq!(pushed.received.lost_bytes(), 0, "an import sends no media to lose");

	assert!(pushed.reports.len() > 2, "reported only as it ended");
	let ingest = pushed.ingest();
	assert!(ingest.rtt.is_some_and(|rtt| rtt >= DELAY * 2), "{ingest:?}");
	assert!(
		ingest.lost_packets > Some(0) && ingest.retransmitted_packets > Some(0),
		"{ingest:?}"
	);
	assert_eq!(ingest.dropped_packets, Some(0), "{ingest:?}");
	assert!(ingest.buffer.is_some(), "{ingest:?}");
}

/// A link below the bitrate can't repair what it loses inside a short latency.
#[test]
#[tracing_test::traced_test]
fn a_link_below_the_bitrate_drops() {
	let pushed = push(Duration::from_millis(100), 800, Duration::from_millis(200));
	assert!(pushed.queue_drops > 0, "the queue never overflowed");
	logs_assert(|logs| {
		let import = End::read(logs, pushed.exporter);
		let export = End::read(logs, pushed.importer);
		assert!(import.lost > 0 && import.dropped > 0, "{import:?}");
		// Every packet sent was either received or given up on.
		assert_eq!(import.packets + import.dropped, export.packets, "{import:?} {export:?}");
		Ok(())
	});
	assert!(pushed.sent.lost_bytes() > 0);
	assert!(pushed.sent.lost_bytes() < pushed.sent.sent_bytes());

	let ingest = pushed.ingest();
	assert!(
		ingest.lost_packets > Some(0) && ingest.dropped_packets > Some(0),
		"{ingest:?}"
	);
}

/// Connections sharing a gateway's reports each carry the link that feeds them.
#[test]
fn each_connection_reports_its_own_link() {
	let impaired = Bottleneck::timed(4_000 * 1000 / 8, Duration::from_millis(50));
	let pushed = push_each(Duration::from_secs(2), vec![None, Some(impaired)]);
	let [clean, impaired] = [&pushed[0], &pushed[1]];
	assert!(impaired.queue_drops > 0, "the queue never overflowed");
	for report in &clean.reports {
		let ingest = &report.ingest;
		assert!(ingest.lost_packets.unwrap_or(0) == 0, "{ingest:?}");
		assert!(ingest.retransmitted_packets.unwrap_or(0) == 0, "{ingest:?}");
	}
	assert_eq!(clean.ingest().lost_packets, Some(0), "a measured zero is explicit");
	assert!(impaired.ingest().lost_packets > Some(0), "{:?}", impaired.ingest());
}

/// A connection over before its first periodic statistics still reports its link on every program
/// it published, since the final report waits for the connection's last statistics.
#[test]
fn a_short_connection_reports_its_link_on_every_program() {
	const LATENCY: Duration = Duration::from_millis(50);
	let (reports, took) = sim::run_seeded(1, async {
		let network = kuic::sim::udp::Network::new(1);
		let config = |host| Config {
			latency: LATENCY,
			sim: Some(host),
		};
		let listening = host(&network, 1);
		let addr = listening.bind;
		let mut server = Server::bind(addr, config(listening)).await.unwrap();
		let destination = origin();
		let readers = [1, 2].map(|program| sim::spawn(reported(destination.consume(), format!("live/{program}"))));

		let client = crate::Client::new(addr, "live", config(host(&network, 2))).unwrap();
		let started = Instant::now();
		let caller = sim::spawn(async move {
			let mut caller = crate::sim::Caller::publish(&client).await.unwrap();
			for payload in crate::fuzz::two_programs().chunks(7 * 188) {
				caller.send(bytes::Bytes::copy_from_slice(payload)).await.unwrap();
			}
		});
		let Some(Request::Publish(request)) = server.accept().await else {
			panic!("m=publish must create a publish request");
		};
		let mut import = Import::new(&destination, moq_net::Path::from_static("live"));
		import.mode = ImportMode::Semantic(Some(Program::All));
		import.ingest.linger = Duration::ZERO;
		// Nothing samples these, so only the final report is written.
		import.ingest.report = Some(report::Reports::default());
		request.accept(import).await.unwrap();
		let took = Instant::now().saturating_duration_since(started);
		caller.await.unwrap();
		let [first, second] = readers;
		([first.await.unwrap(), second.await.unwrap()], took)
	});
	assert!(
		took < Duration::from_millis(250),
		"outlived a statistics interval: {took:?}"
	);
	for reports in reports {
		assert_eq!(reports.len(), 1, "{reports:?}");
		let ingest = &reports[0].ingest;
		assert_eq!(ingest.lost_packets, Some(0), "{ingest:?}");
		assert_eq!(ingest.dropped_packets, Some(0), "{ingest:?}");
		assert!(ingest.buffer.is_some(), "{ingest:?}");
	}
}
