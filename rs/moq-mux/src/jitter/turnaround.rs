/// The queue grows for half a hold and drains for the other half. Its ends look
/// level, but re-anchoring makes the rest of the drain look like clock drift.
#[tokio::test(start_paused = true)]
async fn a_turnaround_keeps_the_clock() {
	use std::time::Duration;

	use super::tests::{assert_recovered, paced};

	for (seconds, initial, growth) in [(10, 10.5, 0.084), (2, 2.5, 1.0 / 9.0)] {
		let delay = Duration::from_secs(seconds);
		let half = delay.as_secs_f64() / 2.0;
		let peak = initial + half * growth;
		let run = paced(
			delay,
			10.0,
			0.0,
			120.0,
			|_, sent| match sent - 20.0 {
				t if t < 0.0 => 0.0,
				t if t < half => initial + t * growth,
				t => (peak - (t - half) / 11.0).max(0.0),
			},
			|_, _| 0.0,
		)
		.await;
		// Frames are late until the queue drains back within the delay.
		let late = half + (peak - delay.as_secs_f64()) * 11.0;
		assert_recovered(&run, delay, 10.0, 0, 2 * 10 * late.ceil() as u64, "queue turnaround");
	}
}

/// Both tracks share the same encoder cadence, so neither can provide a flat
/// reference. A repeating GOP must not make every hold drop the whole group.
#[tokio::test(start_paused = true)]
async fn a_pause_with_periodic_send_ahead_recovers() {
	use std::time::Duration;

	use super::tests::{assert_recovered, paced};

	let delay = Duration::from_secs(2);
	let fps = 30_000.0 / 1_001.0;
	let run = paced(
		delay,
		fps,
		0.0,
		60.0,
		|_, sent| {
			let wander = 0.1 * (1.0 - (sent * fps * std::f64::consts::TAU / 60.0).cos());
			wander + if sent >= 20.0 { 2.5 } else { 0.0 }
		},
		|_, _| 0.0,
	)
	.await;
	assert_recovered(&run, delay, fps, 1, 2 * 60, "periodic send-ahead");
}
