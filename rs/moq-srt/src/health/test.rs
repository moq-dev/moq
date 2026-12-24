use super::*;

/// The connection's lines, each without what precedes its message.
fn lines(logs: &[&str]) -> Vec<String> {
	logs.iter()
		.filter_map(|line| line.split_once("SRT link ").map(|(_, fields)| fields.to_owned()))
		.collect()
}

fn health(media: MediaDirection) -> Health {
	let peer = "10.0.0.2:5000".parse().unwrap();
	Health::new(
		peer,
		moq_net::Path::from_static("live/cam0"),
		media,
		Duration::from_millis(500),
	)
}

/// Reports arrive far more often than lines, each line counts only what the last one had not, and
/// the end logs the rest.
#[test]
#[tracing_test::traced_test]
fn lines_count_since_the_last_one() {
	let mut health = health(MediaDirection::Receive);
	let mut stats = SocketStatistics::default();
	for report in 1..=30 {
		stats.elapsed_time = Duration::from_millis(250) * report;
		stats.rx_unique_data += 10;
		stats.rx_loss_data += 2;
		stats.rx_retransmit_data += 1;
		stats.rx_acknowledged_time = Duration::from_millis(480);
		if report == 21 {
			stats.rx_average_rtt = Some(Duration::from_millis(40));
			stats.rx_dropped_data = 3;
		}
		health.update(&stats);
	}
	health.finish();
	logs_assert(|logs| {
		assert_eq!(
			lines(logs),
			[
				"peer=10.0.0.2:5000 path=live/cam0 interval=5s packets=200 lost=40 retransmitted=20 dropped=0 buffer=480ms latency=500ms",
				"peer=10.0.0.2:5000 path=live/cam0 interval=2.5s rtt=40ms packets=100 lost=20 retransmitted=10 dropped=3 buffer=480ms latency=500ms",
			]
		);
		Ok(())
	});
}

/// An end right after a line has nothing left to log.
#[test]
#[tracing_test::traced_test]
fn an_end_with_nothing_new_logs_nothing() {
	let mut stats = SocketStatistics::default();
	stats.elapsed_time = LOG_INTERVAL;
	let mut health = health(MediaDirection::Send);
	health.update(&stats);
	health.finish();
	logs_assert(|logs| {
		assert_eq!(lines(logs).len(), 1);
		Ok(())
	});
}
