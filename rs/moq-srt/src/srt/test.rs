use super::*;

/// Complete the handshake but never drive the caller again. No data can be ACKed.
/// kodecs-srt must age unsent and unacknowledged packets out before the idle timeout.
#[tokio::test]
async fn a_stalled_peer_drops_late_packets_and_keeps_sending() {
	clock::host_time();
	let options = crate::server::options(Duration::from_millis(50));
	let mut listener = Listener::bind(&Network::Host, "127.0.0.1:0".parse().unwrap(), options.clone())
		.await
		.unwrap();
	let caller = tokio::spawn(connect(&Network::Host, listener.local_addr(), None, options));
	let mut sender = listener.accept().await.unwrap().accept(None).await.unwrap().unwrap();
	let _peer = caller.await.unwrap().unwrap();
	assert!(sender.settings().peer_too_late_packet_drop);
	let mut stats = sender.statistics();
	clock::timeout(sender.settings().peer_idle_timeout, async {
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
#[tokio::test]
async fn an_unread_connection_keeps_sending() {
	clock::host_time(); // real SRT sockets
	// Twice what the queues each way hold, so either filling would stall.
	const MESSAGES: usize = 2 * DATA_QUEUE;
	let options = crate::server::options(Duration::from_millis(50));

	let mut listener = Listener::bind(&Network::Host, "127.0.0.1:0".parse().unwrap(), options.clone())
		.await
		.unwrap();
	let caller = tokio::spawn(call(
		&Network::Host,
		listener.local_addr(),
		Some("flood".parse().unwrap()),
		options,
	));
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
	let flooding = tokio::spawn({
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

/// A handle that reads only after its peer has closed still gets every payload, including
/// the one waiting for room in its full queue when the connection ended.
#[tokio::test]
async fn a_full_handle_gets_every_payload_after_the_peer_closes() {
	clock::host_time(); // real SRT sockets
	// One more than the handle's queue holds, so the last waits for room.
	const MESSAGES: usize = DATA_QUEUE + 1;
	let options = crate::server::options(Duration::from_millis(50));

	let mut listener = Listener::bind(&Network::Host, "127.0.0.1:0".parse().unwrap(), options.clone())
		.await
		.unwrap();
	let caller = tokio::spawn(call(
		&Network::Host,
		listener.local_addr(),
		Some("close".parse().unwrap()),
		options,
	));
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

/// A connection's last report counts everything it did, however long its statistics
/// interval: here, longer than the connection lives.
#[tokio::test]
async fn a_connection_reports_once_more_as_it_ends() {
	clock::host_time(); // real SRT sockets
	const MESSAGES: u64 = 10;
	let mut options = crate::server::options(Duration::from_millis(50));
	options.session.statistics_interval = Duration::from_secs(3600);

	let mut listener = Listener::bind(&Network::Host, "127.0.0.1:0".parse().unwrap(), options.clone())
		.await
		.unwrap();
	let caller = tokio::spawn(call(
		&Network::Host,
		listener.local_addr(),
		Some("report".parse().unwrap()),
		options,
	));
	let mut sender = listener
		.accept()
		.await
		.expect("a handshake")
		.accept(None)
		.await
		.unwrap()
		.unwrap();
	let mut receiver = caller.await.unwrap().unwrap();

	let mut statistics = sender.statistics();
	for _ in 0..MESSAGES {
		sender
			.send(Instant::now(), Bytes::from_static(&[7; 188]))
			.await
			.unwrap();
	}
	for _ in 0..MESSAGES {
		clock::timeout(Duration::from_secs(3), receiver.recv())
			.await
			.expect("the receiver stalled")
			.expect("the sender closed early");
	}
	drop(sender);

	// Wait for the task to end, which closes the channel after its last report.
	let report = clock::timeout(Duration::from_secs(10), async {
		while statistics.changed().await.is_ok() {}
		statistics.borrow().clone()
	})
	.await
	.expect("the connection never ended");
	assert_eq!(report.tx_unique_data, MESSAGES);
}

/// An answer that outlived its handshake, because the caller's address started another, applies
/// only to its own: kodecs-srt keeps each caller's session apart, as libsrt does, so the stale
/// acceptance opens the gone caller's connection, which idles out, and the newer handshake still
/// opens once answered.
#[tokio::test]
async fn a_stale_answer_applies_to_no_later_handshake() {
	clock::host_time(); // real SRT sockets
	let options = crate::server::options(Duration::from_millis(50));
	let mut listener = Listener::bind(&Network::Host, "127.0.0.1:0".parse().unwrap(), options.clone())
		.await
		.unwrap();
	let addr = listener.local_addr();
	let socket = Arc::new(Socket::Host(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap()));
	let call = |options: SocketOptions| {
		let socket = socket.clone();
		tokio::spawn(async move { handshake(&socket, addr, None, options).await })
	};

	// The first caller concludes, then gives up before an answer.
	let first = call(options.clone());
	let stale = clock::timeout(CONNECT_TIMEOUT, listener.accept())
		.await
		.expect("the first handshake never asked")
		.unwrap();
	first.abort();
	let _ = first.await;

	// The same address starts over.
	let second = call(options);
	let fresh = clock::timeout(CONNECT_TIMEOUT, listener.accept())
		.await
		.expect("the second handshake never asked")
		.unwrap();
	assert_eq!(stale.remote(), fresh.remote());

	let _stale = clock::timeout(CONNECT_TIMEOUT, stale.accept(None))
		.await
		.expect("the stale answer hung")
		.unwrap()
		.expect("the stale handshake was refused");
	let _connection = clock::timeout(CONNECT_TIMEOUT, fresh.accept(None))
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
	let listening: SocketAddr = "10.0.0.1:9000".parse().unwrap();
	let network = kuic::sim::udp::Network::new(1);
	let host = |bind: &str| {
		Network::Sim(crate::sim::Host {
			network: network.clone(),
			bind: bind.parse().unwrap(),
		})
	};
	let (server, client) = (host("10.0.0.1:9000"), host("10.0.0.2:5000"));
	clock::sim::run_seeded(1, async move {
		let options = crate::server::options(LATENCY);
		assert!(options.session.peer_idle_timeout < LATENCY);
		let mut listener = Listener::bind(&server, listening, options.clone()).await.unwrap();
		let caller = clock::sim::spawn(async move { connect(&client, listening, None, options).await.unwrap() });
		let mut receiver = listener.accept().await.unwrap().accept(None).await.unwrap().unwrap();
		let (connection, clock, socket) = caller.await.unwrap();

		// Drive the caller by hand: one whole message, then the first packet of a later one.
		let sent = Instant::now();
		let mut caller = DuplexConnection::new(connection);
		let whole = Bytes::from_static(b"whole");
		let unfinished = Bytes::from(vec![7; 2 * SRT_PAYLOAD]);
		for (at, payload) in [(sent, whole.clone()), (sent.saturating_add(LATENCY / 4), unfinished)] {
			caller.handle_data_input(clock.now(), Some((clock.to_srt(at), payload)));
		}
		let (mut buffer, mut media) = (Vec::new(), 0);
		while media < 2 {
			let now = clock.now();
			assert!(!caller.should_close(now));
			if caller.should_update_statistics(now) {
				caller.update_statistics(now);
			}
			let Some(packet) = caller.next_packet(now) else {
				clock::sleep(caller.next_timer(now, false).saturating_duration_since(now)).await;
				continue;
			};
			media += usize::from(matches!(packet.0, Packet::Data(_)));
			send(&socket, &mut buffer, &packet, None).await.unwrap();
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
