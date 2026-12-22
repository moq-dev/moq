use super::*;

/// A path without `reorder` delivers in send order, including datagrams that arrive on the
/// same instant, whatever order the schedule runs tasks in.
#[test]
fn tied_arrivals_keep_send_order() {
	const SENT: u8 = 16;
	for seed in 0..32 {
		kio::clock::sim::run_seeded(seed, async move {
			let network = Network::new(seed);
			let a = network.bind("10.0.0.1:1".parse().unwrap()).unwrap();
			let b = network.bind("10.0.0.2:1".parse().unwrap()).unwrap();
			network.path(a.local_addr(), b.local_addr(), |path| {
				path.latency = Duration::from_millis(10)
			});
			for i in 0..SENT {
				a.send(b.local_addr(), None, &[i]);
			}
			let mut received = Vec::new();
			while received.len() < SENT as usize {
				received.extend(kio::wait(|waiter| b.poll_recv(waiter)).await.contents);
			}
			assert_eq!(received, (0..SENT).collect::<Vec<_>>(), "seed {seed}");
		});
	}
}

/// A datagram that lands before everything already in flight arrives on time, not with the rest.
#[test]
fn a_later_send_arrives_first() {
	kio::clock::sim::run(async {
		let network = Network::new(0);
		let [slow, fast, to] =
			["10.0.0.1:1", "10.0.0.2:1", "10.0.0.3:1"].map(|addr| network.bind(addr.parse().unwrap()).unwrap());
		for (from, latency) in [(&slow, 1000), (&fast, 10)] {
			network.path(from.local_addr(), to.local_addr(), |path| {
				path.latency = Duration::from_millis(latency)
			});
		}
		let start = kio::clock::now();
		let slow_arrival = slow.send(to.local_addr(), None, b"slow");
		// Park the delivery on the slow arrival first.
		kio::clock::sleep(Duration::from_millis(100)).await;
		let fast_arrival = fast.send(to.local_addr(), None, b"fast");
		assert_eq!(fast_arrival, [start.saturating_add(Duration::from_millis(110))]);
		for (contents, arrival) in [(b"fast", fast_arrival), (b"slow", slow_arrival)] {
			assert_eq!(to.recv().await.contents, contents);
			assert_eq!([kio::clock::now()], arrival[..]);
		}
	});
}

/// A network that outlives a run which ended with a datagram in flight delivers in the next.
#[test]
fn a_network_outlives_its_run() {
	let network = Network::new(0);
	let [a, b] = ["10.0.0.1:1", "10.0.0.2:1"].map(|addr| network.bind(addr.parse().unwrap()).unwrap());
	network.path(a.local_addr(), b.local_addr(), |path| {
		path.latency = Duration::from_millis(10)
	});
	for contents in [b"first", b"again"] {
		kio::clock::sim::run(async {
			a.send(b.local_addr(), None, contents);
			// The delivery parks on the arrival before the first run ends.
			kio::clock::sleep(Duration::from_millis(1)).await;
			if contents == b"again" {
				assert_eq!(b.recv().await.contents, b"first");
				assert_eq!(b.recv().await.contents, b"again");
			}
		});
	}
}
