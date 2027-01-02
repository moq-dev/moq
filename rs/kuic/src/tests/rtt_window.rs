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
