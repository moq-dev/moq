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

/// What a push did: its importing and exporting ends' wire bytes, and the packets its queue dropped.
struct Pushed {
	importer: SocketAddr,
	exporter: SocketAddr,
	received: Wire,
	sent: Wire,
	queue_drops: u64,
}

/// Push eight seconds of video at `latency` from a [`Client`](crate::Client) into a [`Server`],
/// through a link of `kbps` that queues `queue` before it drops.
fn push(latency: Duration, kbps: u64, queue: Duration) -> Pushed {
	sim::run_seeded(1, async move {
		let network = kuic::sim::udp::Network::new(1);
		let origin = || {
			let (origin, driver) = origin::Producer::new(origin::Config::default());
			drop(sim::spawn(moq_net::clock::run(driver)));
			origin
		};
		let (listening, calling) = (host(&network, 1), host(&network, 2));
		let (importer, exporter) = (listening.bind, calling.bind);
		network.path(exporter, importer, |path| {
			path.latency = DELAY;
			path.link.bottleneck = Some(Bottleneck::timed(kbps * 1000 / 8, queue));
		});
		network.path(importer, exporter, |path| path.latency = DELAY);

		let config = |host| Config {
			latency,
			sim: Some(host),
		};
		let mut server = Server::bind(importer, config(listening)).await.unwrap();
		let client = crate::Client::new(importer, "live", config(calling)).unwrap();
		let (received, sent) = (Wire::new(), Wire::new());

		let (source, destination) = (origin(), origin());
		let consumer = source.consume();
		let mut export = Export::new(&consumer, moq_net::Path::from_static("live"));
		export.wire = sent.clone();
		let mut import = Import::new(&destination, moq_net::Path::from_static("live"));
		import.wire = received.clone();
		// The fixture's video is filler no demuxer takes apart.
		import.mode = ImportMode::Passthrough;
		import.ingest.linger = Duration::ZERO;

		// A keyframe of 60 kB a second, amid 800 kb/s.
		let size = |index: u64| if index.is_multiple_of(GROUP) { 60_000 } else { 4_000 };
		drop(sim::spawn(publish(source.clone(), 8 * GROUP, size, None)));
		let (served, called) = futures::future::join(
			async {
				let Some(Request::Publish(publish)) = server.accept().await else {
					panic!("m=publish must create a publish request");
				};
				publish.accept(import).await
			},
			client.publish(export),
		)
		.await;
		served.unwrap();
		called.unwrap();
		Pushed {
			importer,
			exporter,
			received,
			sent,
			queue_drops: network.totals().queue_drops,
		}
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
}
