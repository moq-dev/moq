/// The queue grows for half a hold and drains for the other half. Its ends look
/// level, but re-anchoring makes the rest of the drain look like clock drift.
#[kio::test]
async fn a_turnaround_keeps_the_clock() {
	for (delay, initial, growth) in [(10.0, 10.5, 0.084), (2.0, 2.5, 1.0 / 9.0)] {
		let half: f64 = delay / 2.0;
		let peak = initial + half * growth;
		let run = super::test::trace(delay, 120.0)
			.lag(|_, sent| match sent - 20.0 {
				t if t < 0.0 => 0.0,
				t if t < half => initial + t * growth,
				t => (peak - (t - half) / 11.0).max(0.0),
			})
			.run();
		// Frames are late until the queue drains back within the delay.
		let late = half + (peak - delay) * 11.0;
		run.carried_on("queue turnaround", 0, 2 * 10 * late.ceil() as u64);
	}
}

/// Both tracks share the same encoder cadence, so neither can provide a flat
/// reference. A repeating GOP must not make every hold drop the whole group.
#[kio::test]
async fn a_pause_with_periodic_send_ahead_recovers() {
	let fps = 30_000.0 / 1_001.0;
	super::test::trace(2.0, 60.0)
		.fps(fps)
		.lag(|_, sent| {
			let wander = 0.1 * (1.0 - (sent * fps * std::f64::consts::TAU / 60.0).cos());
			wander + if sent >= 20.0 { 2.5 } else { 0.0 }
		})
		.run()
		.carried_on("periodic send-ahead", 1, 2 * 60);
}
