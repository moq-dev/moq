use super::*;

#[test]
fn rtt_window_tracks_reroutes_without_changing_recovery() {
	let ms = Duration::from_millis;
	let mut pair = Pair::default();
	pair.latency = ms(15);
	// Lone PINGs get delayed ACKs. The baseline must exclude the peer's waiting time.
	let (client, _) = pair.connect_without_ack_frequency(client_config());
	assert_eq!(pair.client_conn_mut(client).min_rtt(), Some(ms(30)));
	for second in 1..=70 {
		pair.latency = if second <= 20 { ms(140) } else { ms(45) };
		pair.time = pair.time.saturating_add(Duration::from_secs(1) - pair.latency * 2);
		pair.client_conn_mut(client).ping();
		pair.drive();
		let conn = pair.client_conn_mut(client);
		if second == 20 {
			assert!(conn.rtt() > ms(200));
			assert_eq!(conn.min_rtt(), Some(ms(30)));
		}
		assert_eq!(conn.stats().path.min_rtt, ms(30));
	}
	let conn = pair.client_conn_mut(client);
	assert_eq!(conn.min_rtt(), Some(ms(90)));
	assert_eq!(conn.stats().min_rtt, Some(ms(90)));
}

#[test]
fn rtt_window_expires_stale_buckets_when_idle() {
	let ms = Duration::from_millis;
	let mut server = server_config();
	server.transport.idle_timeout = Some(Duration::from_secs(120));
	let mut pair = Pair::new(Default::default(), server);
	pair.latency = ms(15);
	let mut cfg = client_config();
	// Keep the idle connection alive past 60s without keep-alive probes.
	cfg.transport.idle_timeout = Some(Duration::from_secs(120));
	let (client, _) = pair.connect_with(cfg);
	assert_eq!(pair.client_conn_mut(client).min_rtt(), Some(ms(30)));

	// Advance past 60s with no new RTT samples and drive a timeout tick.
	pair.time = pair.time.saturating_add(Duration::from_secs(61));
	let now = pair.time;
	pair.client_conn_mut(client).handle_timeout(now);
	let conn = pair.client_conn_mut(client);
	assert_eq!(conn.min_rtt(), None);
	assert_eq!(conn.stats().min_rtt, None);

	// Direct check of RttWindow::min_rtt_at across bucket boundaries without mutating.
	let mut window = connection::RttWindow::default();
	window.observe(Instant::ZERO, ms(30));
	assert_eq!(
		window.min_rtt_at(Instant::ZERO.saturating_add(Duration::from_millis(59_999))),
		Some(ms(30))
	);
	assert_eq!(
		window.min_rtt_at(Instant::ZERO.saturating_add(Duration::from_secs(60))),
		None
	);
}

#[test]
fn rtt_window_matches_bucket_history() {
	let mut clock = kio::clock::Manual::new();
	let mut window = connection::RttWindow::default();
	assert_eq!(window.min_rtt(), None);
	let mut history = Vec::new();
	for (elapsed, micros) in [
		(0, 0),
		(9999, 12),
		(1, 5),
		(49999, 8),
		(1, 12),
		(10000, 10),
		(120000, 90),
	] {
		clock.advance(Duration::from_millis(elapsed));
		let bucket = (clock.now() - Instant::ZERO).as_secs() / 10;
		let sample = Duration::from_micros(micros);
		window.observe(clock.now(), sample);
		history.push((bucket, sample));
		let expected = history
			.iter()
			.filter(|(at, _)| bucket - at < 6)
			.map(|(_, rtt)| *rtt)
			.min();
		assert_eq!(window.min_rtt(), expected);
	}
}
