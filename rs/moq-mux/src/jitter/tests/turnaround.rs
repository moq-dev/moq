use super::*;

/// The queue grows for half a hold and drains for the other half. Its ends look
/// level, but re-anchoring makes the rest of the drain look like clock drift.
#[tokio::test(start_paused = true)]
async fn a_turnaround_keeps_the_clock() {
	let delay = Duration::from_secs(10);
	let run = paced(
		delay,
		10.0,
		0.0,
		120.0,
		|_, sent| match sent {
			_ if sent < 20.0 => 0.0,
			_ if sent < 25.0 => 10.5 + (sent - 20.0) * 0.084,
			_ => (10.92 - (sent - 25.0) / 11.0).max(0.0),
		},
		|_, _| 0.0,
	)
	.await;
	assert_recovered(&run, delay, 10.0, 0, 2 * 10 * 16, "queue turnaround");
}

#[tokio::test(start_paused = true)]
async fn a_turnaround_in_a_two_second_hold_keeps_the_clock() {
	let run = lagged(0.0, 120.0, |sent| match sent {
		_ if sent < 20.0 => 0.0,
		_ if sent < 21.0 => 2.5 + (sent - 20.0) / 9.0,
		_ => (2.5 + 1.0 / 9.0 - (sent - 21.0) / 11.0).max(0.0),
	})
	.await;
	assert_recovered(&run, LAGGED, 10.0, 0, 2 * 10 * 8, "short queue turnaround");
}
