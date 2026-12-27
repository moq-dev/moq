use super::*;

/// How long kodecs-srt waits for a silent peer by default, as its `Config` documents.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5);

/// The gateway's options at `latency`.
fn options(latency: Duration) -> Config {
	crate::server::options(latency).unwrap()
}

/// A plaintext call to `remote`.
fn dial(remote: SocketAddr) -> Dial {
	Dial {
		remote,
		local: None,
		stream_id: None,
		encryption: None,
	}
}

#[tokio::test]
async fn dual_stack_listener_accepts_an_ipv4_caller() {
	clock::host_time();
	let config = options(Duration::from_millis(50));
	let mut listener = Listener::bind(&Network::Host, "[::]:0".parse().unwrap(), config.clone())
		.await
		.unwrap();
	let localhost = std::net::Ipv4Addr::LOCALHOST;
	let remote = (localhost, listener.local_addr().port()).into();
	let caller = async { call(&Network::Host, dial(remote), config).await.unwrap() };
	let accept = async {
		let request = listener.accept().await.unwrap();
		assert_eq!(request.remote().ip().to_canonical(), localhost);
		request.accept(None).await.unwrap().unwrap()
	};
	tokio::join!(caller, accept);
}

/// A server and a caller on one simulated network, and the server's address.
fn simulated() -> (Network, Network, SocketAddr) {
	let network = kuic::sim::udp::Network::new(1);
	let host = |bind: &str| {
		Network::Sim(crate::sim::Host {
			network: network.clone(),
			bind: bind.parse().unwrap(),
		})
	};
	(
		host("10.0.0.1:9000"),
		host("10.0.0.2:5000"),
		"10.0.0.1:9000".parse().unwrap(),
	)
}

/// Complete the handshake but never drive the caller again. No data can be ACKed.
/// kodecs-srt must age unsent and unacknowledged packets out before the idle timeout.
#[kio::test]
async fn a_stalled_peer_drops_late_packets_and_keeps_sending() {
	let options = options(Duration::from_millis(50));
	let (server, client, listening) = simulated();
	let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
	let socket = Arc::new(client.bind_caller(listening).await.unwrap());
	let caller = clock::sim::spawn(connect(socket, dial(listening), options));
	let mut sender = listener.accept().await.unwrap().accept(None).await.unwrap().unwrap();
	let _peer = caller.await.unwrap().unwrap();
	let mut stats = sender.statistics();
	clock::timeout(IDLE_TIMEOUT, async {
		let payload = Bytes::from_static(&[7; 1316]);
		for _ in 0..DATA_QUEUE * 2 {
			sender.send(Instant::now(), payload.clone()).await.unwrap();
		}
		while stats.borrow_and_update().tx_dropped_data == 0 {
			stats.changed().await.expect("connection closed before a drop");
		}
		let before = stats.borrow().tx_unique_data;
		for _ in 0..DATA_QUEUE * 2 {
			sender.send(Instant::now(), payload.clone()).await.unwrap();
		}
		while stats.borrow_and_update().tx_unique_data == before {
			stats.changed().await.expect("delivery stalled after the drop");
		}
		assert_eq!(stats.borrow().rx_ack, 0);
	})
	.await
	.expect("sender waited for ACKs");
}

/// A handle that never reads what its peer floods it with can still send: the payloads it
/// leaves unread back the peer off instead of stalling its connection.
#[kio::test]
async fn an_unread_connection_keeps_sending() {
	// Twice what the queues each way hold, so either filling would stall.
	const MESSAGES: usize = 2 * DATA_QUEUE;
	let options = options(Duration::from_millis(50));

	let (server, client, listening) = simulated();
	let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
	let caller = clock::sim::spawn(async move { call(&client, dial(listening), options).await });
	let mut quiet = listener
		.accept()
		.await
		.expect("a handshake")
		.accept(None)
		.await
		.unwrap()
		.unwrap();
	let mut flood = caller.await.unwrap().unwrap();

	let payload = Bytes::from_static(&[7; 1316]);
	// The peer streams at about 10 Mb/s for as long as it can, and reads nothing either.
	let flooding = clock::sim::spawn({
		let payload = payload.clone();
		async move {
			while flood.send(Instant::now(), payload.clone()).await.is_ok() {
				clock::sleep(Duration::from_millis(1)).await;
			}
		}
	});
	// Until the quiet side has taken in more than its handle's queue holds, so a task that
	// waited for room there would be stuck already.
	let mut statistics = quiet.statistics();
	clock::timeout(Duration::from_secs(10), async {
		while statistics.borrow_and_update().rx_unique_data < MESSAGES as u64 {
			statistics.changed().await.expect("the quiet side closed");
		}
	})
	.await
	.expect("the quiet side stopped receiving");
	clock::timeout(Duration::from_secs(10), async {
		for _ in 0..MESSAGES {
			quiet.send(Instant::now(), payload.clone()).await.unwrap();
		}
	})
	.await
	.expect("sending stalled behind unread payloads");
	flooding.abort();
}

/// A connection whose handle has no room for what is due sleeps until something else is: simulated
/// time stands still while a task spins, so this would never end.
#[test]
fn an_unread_connection_sleeps() {
	let (server, client, listening) = simulated();
	clock::sim::run_seeded(1, async move {
		let options = options(Duration::from_millis(50));
		let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
		let caller = clock::sim::spawn(async move { call(&client, dial(listening), options).await.unwrap() });
		let quiet = listener.accept().await.unwrap().accept(None).await.unwrap().unwrap();
		let mut sender = caller.await.unwrap();
		for _ in 0..2 * DATA_QUEUE {
			sender
				.send(Instant::now(), Bytes::from_static(&[7; 188]))
				.await
				.unwrap();
			clock::sleep(Duration::from_millis(1)).await;
		}
		clock::sleep(IDLE_TIMEOUT).await;
		let statistics = quiet.statistics();
		assert_eq!(statistics.borrow().rx_unique_data, 2 * DATA_QUEUE as u64);
	});
}

/// A handle that reads only after its peer has closed still gets every payload, including
/// the one waiting for room in its full queue when the connection ended.
#[kio::test]
async fn a_full_handle_gets_every_payload_after_the_peer_closes() {
	// One more than the handle's queue holds, so the last waits for room.
	const MESSAGES: usize = DATA_QUEUE + 1;
	let options = options(Duration::from_millis(50));

	let (server, client, listening) = simulated();
	let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
	let caller = clock::sim::spawn(async move { call(&client, dial(listening), options).await });
	let mut receiver = listener
		.accept()
		.await
		.expect("a handshake")
		.accept(None)
		.await
		.unwrap()
		.unwrap();
	let mut sender = caller.await.unwrap().unwrap();

	let mut statistics = receiver.statistics();
	for i in 0..MESSAGES {
		sender
			.send(Instant::now(), Bytes::from(vec![i as u8; 188]))
			.await
			.unwrap();
	}
	// Close only once everything arrived, so the receiving side holds it all.
	clock::timeout(Duration::from_secs(10), async {
		while statistics.borrow_and_update().rx_unique_data < MESSAGES as u64 {
			statistics.changed().await.expect("the connection ended early");
		}
	})
	.await
	.expect("the payloads never arrived");
	drop(sender);
	// The receiving connection ends, dropping its statistics, before anything is read.
	clock::timeout(Duration::from_secs(10), async {
		while statistics.changed().await.is_ok() {}
	})
	.await
	.expect("the connection never ended");

	let mut received = Vec::new();
	while let Some((_, payload)) = clock::timeout(Duration::from_secs(3), receiver.recv())
		.await
		.expect("the handle never closed")
	{
		received.push(payload[0]);
	}
	let expected: Vec<u8> = (0..MESSAGES).map(|i| i as u8).collect();
	assert_eq!(received, expected);
}

/// A connection's last report counts everything it did, though it ends before its first is due.
#[test]
fn a_connection_reports_once_more_as_it_ends() {
	const MESSAGES: u64 = 10;
	let (server, client, listening) = simulated();
	clock::sim::run_seeded(1, async move {
		let options = options(Duration::from_millis(50));
		let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
		let caller = clock::sim::spawn(async move { call(&client, dial(listening), options).await.unwrap() });
		let mut sender = listener.accept().await.unwrap().accept(None).await.unwrap().unwrap();
		let mut statistics = sender.statistics();
		let start = Instant::now();
		let mut receiver = caller.await.unwrap();

		for _ in 0..MESSAGES {
			sender
				.send(Instant::now(), Bytes::from_static(&[7; 188]))
				.await
				.unwrap();
		}
		for _ in 0..MESSAGES {
			receiver.recv().await.expect("the sender closed early");
		}
		drop(sender);

		// The task closes the channel after its last report.
		while statistics.changed().await.is_ok() {}
		assert!(Instant::now().saturating_duration_since(start) < STATISTICS_INTERVAL);
		assert_eq!(statistics.borrow().tx_unique_data, MESSAGES);
	});
}

/// An answer that outlived its handshake, because the caller's address started another, applies
/// only to its own: kodecs-srt keeps each caller's session apart, as libsrt does, so the stale
/// acceptance opens the gone caller's connection, which idles out, and the newer handshake still
/// opens once answered.
#[kio::test]
async fn a_stale_answer_applies_to_no_later_handshake() {
	let options = options(Duration::from_millis(50));
	let (server, client, listening) = simulated();
	let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
	let socket = Arc::new(client.bind_caller(listening).await.unwrap());
	let call = |options| clock::sim::spawn(connect(socket.clone(), dial(listening), options));

	// The first caller concludes, then gives up before an answer.
	let first = call(options.clone());
	let stale = clock::timeout(IDLE_TIMEOUT, listener.accept())
		.await
		.expect("the first handshake never asked")
		.unwrap();
	first.abort();
	let _ = first.await;

	// The same address starts over.
	let second = call(options);
	let fresh = clock::timeout(IDLE_TIMEOUT, listener.accept())
		.await
		.expect("the second handshake never asked")
		.unwrap();
	assert_eq!(stale.remote(), fresh.remote());

	let _stale = clock::timeout(IDLE_TIMEOUT, stale.accept(None))
		.await
		.expect("the stale answer hung")
		.unwrap()
		.expect("the stale handshake was refused");
	let _connection = clock::timeout(IDLE_TIMEOUT, fresh.accept(None))
		.await
		.expect("the fresh answer hung")
		.unwrap()
		.unwrap();
	second.await.unwrap().expect("the second caller never connected");
}

/// A vanished caller's connection ends once its whole messages are released.
#[test]
fn a_vanished_caller_ends_with_its_last_whole_message() {
	// Past the idle timeout, so the caller is given up on before its message is due.
	const LATENCY: Duration = Duration::from_secs(8);
	const { assert!(IDLE_TIMEOUT.as_millis() < LATENCY.as_millis()) };
	let (server, client, listening) = simulated();
	clock::sim::run_seeded(1, async move {
		let options = options(LATENCY);
		let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
		let caller = clock::sim::spawn(async move {
			let socket = Arc::new(client.bind_caller(listening).await.unwrap());
			connect(socket, dial(listening), options).await.unwrap()
		});
		let mut receiver = listener.accept().await.unwrap().accept(None).await.unwrap().unwrap();
		let (
			Link {
				mut connection,
				clock,
				socket,
				mut buffer,
				..
			},
			_,
		) = caller.await.unwrap();

		// Drive the caller by hand: one whole message, then the first packet of a later one.
		let sent = Instant::now();
		let whole = Bytes::from_static(b"whole");
		let unfinished = Bytes::from(vec![7; 2 * SRT_PAYLOAD]);
		for (at, payload) in [(sent, whole.clone()), (sent.saturating_add(LATENCY / 4), unfinished)] {
			connection.send(clock.now(), clock.to_srt(at), payload).unwrap();
		}
		while connection.stats(clock.now()).tx_data < 2 {
			connection.handle_timeout(clock.now());
			match connection.poll_transmit(clock.now(), u64::MAX, 1, &mut buffer) {
				Some(transmit) => send(&socket, &buffer, &transmit).await,
				None => clock.sleep_until(connection.poll_timeout()).await,
			}
		}

		assert_eq!(receiver.recv().await.expect("the whole message").1, whole);
		assert!(receiver.recv().await.is_none(), "an unfinished message was delivered");
		let took = Instant::now().saturating_duration_since(sent);
		assert_eq!(receiver.ended().await.unwrap_err().kind(), io::ErrorKind::TimedOut);
		assert!(
			(LATENCY..LATENCY + LATENCY / 8).contains(&took),
			"the connection ended after {took:?}"
		);
	});
}

/// A caller nobody accepts is refused, one the listener never hears gives up, and neither is an
/// error of the other's kind.
#[test]
fn a_call_reports_why_it_failed() {
	let (server, client, listening) = simulated();
	clock::sim::run_seeded(1, async move {
		let options = options(Duration::from_millis(50));
		let start = Instant::now();
		let err = call(&client, dial(listening), options.clone()).await.err().unwrap();
		assert_eq!(err.kind(), io::ErrorKind::TimedOut);
		assert_eq!(
			Instant::now().saturating_duration_since(start),
			Duration::from_secs(3),
			"libsrt's default connect timeout"
		);

		let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
		drop(clock::sim::spawn(async move { drop(listener.accept().await) }));
		let err = call(&client, dial(listening), options).await.err().unwrap();
		assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
		assert_eq!(
			err.get_ref().and_then(|err| err.downcast_ref::<Reason>()),
			Some(&Reason::Refused(CoreRejectReason::Peer.into()))
		);
	});
}
