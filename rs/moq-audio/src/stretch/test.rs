use super::*;
use serde::Deserialize;

#[derive(Deserialize)]
struct Rule {
	name: String,
	rate: u32,
	lag: f64,
	depth: f64,
	trough: f64,
	bound: f64,
	read: f64,
	decision: Decision,
}

#[derive(Deserialize)]
struct Case {
	name: String,
	rate: u32,
	channels: usize,
	input: Vec<f32>,
	decisions: Vec<Decision>,
	shifts: Vec<i64>,
	output: Vec<f32>,
}

/// Play interleaved `input` the way the ring does: topped up to a window
/// before each hop boundary decides.
fn play(stretch: &mut Stretch, channels: usize, input: &[f32], decisions: &[Decision]) -> (Vec<f32>, Vec<i64>) {
	let frames = input.len() / channels;
	let mut output = Vec::new();
	let mut chunk = vec![0.0; stretch.hop * channels];
	let mut shifts = Vec::new();
	let mut fed = 0;
	loop {
		let count = (frames - fed)
			.min(stretch.window.saturating_sub(stretch.queued()))
			.min(stretch.room());
		stretch
			.spare(count)
			.copy_from_slice(&input[fed * channels..(fed + count) * channels]);
		stretch.commit(count);
		fed += count;
		if stretch.due() {
			if stretch.queued() == 0 {
				break;
			}
			let decision = decisions[shifts.len().min(decisions.len() - 1)];
			shifts.push(stretch.next(decision));
		}
		let played = stretch.read(&mut chunk);
		if played == 0 {
			break;
		}
		output.extend_from_slice(&chunk[..played * channels]);
	}
	(output, shifts)
}

#[test]
fn shared_decision_vectors() {
	let rules: Vec<Rule> = serde_json::from_str(include_str!(
		"../../../../doc/concept/audio-jitter/stretch/decisions.json"
	))
	.unwrap();
	for rule in rules {
		let inputs = Inputs {
			lag: rule.lag,
			depth: rule.depth,
			trough: rule.trough,
			bound: rule.bound,
			read: rule.read,
		};
		assert_eq!(decide(rule.rate, inputs), rule.decision, "{}", rule.name);
	}
}

#[test]
fn shared_pcm_vectors() {
	let cases: Vec<Case> =
		serde_json::from_str(include_str!("../../../../doc/concept/audio-jitter/stretch/corpus.json")).unwrap();
	for case in cases {
		let mut stretch = Stretch::new(case.rate, case.channels);
		let (output, shifts) = play(&mut stretch, case.channels, &case.input, &case.decisions);
		assert_eq!(shifts, case.shifts, "{}", case.name);
		assert_eq!(output.len(), case.output.len(), "{}", case.name);
		for (index, (&actual, &expected)) in output.iter().zip(&case.output).enumerate() {
			assert!(
				(actual - expected).abs() <= 0.000001,
				"{} sample {index}: {actual} != {expected}",
				case.name
			);
		}
	}
}

/// A 100 Hz tone at 8 kHz, whose 80-frame period is exactly one hop.
fn tone(frames: usize) -> Vec<f32> {
	(0..frames)
		.map(|i| 0.25 * (2.0 * std::f32::consts::PI * i as f32 / 80.0).sin())
		.collect()
}

fn bridge(rate: u32) -> Decision {
	decide(
		rate,
		Inputs {
			lag: 0.0,
			depth: 0.0,
			trough: 0.0,
			bound: rate as f64,
			read: 128.0,
		},
	)
}

#[test]
fn splices_no_faster_than_the_cap_refills_its_allowance() {
	// A bridge asks to splice every hop: past a burst of one span, any run of
	// hops repeats at most a tenth of what it plays.
	let mut stretch = Stretch::new(8000, 1);
	let (_, shifts) = play(&mut stretch, 1, &tone(8000), &[bridge(8000)]);
	assert!(shifts.iter().filter(|&&shift| shift != 0).count() > 10);
	for from in 0..shifts.len() {
		let mut repeated = 0;
		for (to, shift) in shifts.iter().enumerate().skip(from) {
			repeated -= shift;
			let limit = stretch.span as f64 + 0.1 * (to - from + 1) as f64 * stretch.hop as f64;
			assert!(repeated as f64 <= limit, "hops {from}..={to} repeated {repeated}");
		}
	}
}

#[test]
fn never_reaches_back_across_a_boundary_it_forgot() {
	let mut stretch = Stretch::new(8000, 1);
	let input = tone(2 * stretch.window);
	let window = stretch.window;
	stretch.spare(window).copy_from_slice(&input[..window]);
	stretch.commit(window);
	stretch.next(HOLD);
	let mut out = vec![0.0; stretch.hop];
	stretch.read(&mut out);
	let hop = stretch.hop;
	stretch.spare(hop).copy_from_slice(&input[window..window + hop]);
	stretch.commit(hop);
	stretch.forget();
	assert_eq!(
		stretch.next(bridge(8000)),
		0,
		"without history there is nowhere to repeat from"
	);
}

#[test]
fn maps_a_crossfades_played_share_onto_the_input_it_shifts_to() {
	let mut stretch = Stretch::new(8000, 1);
	let (window, hop) = (stretch.window, stretch.hop);
	let input = tone(window + hop);
	stretch.spare(window).copy_from_slice(&input[..window]);
	stretch.commit(window);
	// A hop of history, so the bridge can reach back one period.
	stretch.next(HOLD);
	stretch.read(&mut vec![0.0; hop]);
	stretch.spare(hop).copy_from_slice(&input[window..]);
	stretch.commit(hop);
	assert_eq!(stretch.ahead(), window);

	assert_eq!(stretch.next(bridge(8000)), -80);
	// Half the crossfade moves the playhead half of a hop less the period it
	// repeats: nowhere.
	stretch.read(&mut vec![0.0; hop / 2]);
	assert_eq!(stretch.ahead(), window);
	assert_eq!(stretch.available(), window + hop / 2);
	stretch.read(&mut vec![0.0; hop / 2]);
	assert!(stretch.due());
	assert_eq!(stretch.ahead(), window);
}

#[test]
fn a_discard_finishes_a_crossfade_and_holds_past_it() {
	let mut stretch = Stretch::new(8000, 1);
	let input = tone(stretch.window + stretch.hop);
	let (window, hop) = (stretch.window, stretch.hop);
	stretch.spare(window).copy_from_slice(&input[..window]);
	stretch.commit(window);
	stretch.next(HOLD);
	stretch.read(&mut vec![0.0; hop]);
	stretch.spare(hop).copy_from_slice(&input[window..]);
	stretch.commit(hop);
	assert_eq!(stretch.next(bridge(8000)), -80);
	let available = stretch.available();
	assert_eq!(stretch.discard(hop / 2), hop / 2);
	assert_eq!(stretch.available(), available - hop / 2);
	// Past the crossfade and across the next boundary, to the end of what it holds.
	assert_eq!(stretch.discard(10 * hop), available - hop / 2);
	assert_eq!(stretch.available(), 0);
}

#[test]
fn plays_without_allocating() {
	let mut stretch = Stretch::new(48_000, 2);
	let input = vec![0.25; stretch.window * 2];
	let mut output = vec![0.0; 2 * stretch.hop];
	let (_, allocations) = crate::allocation::measure(|| {
		let window = stretch.window;
		stretch.spare(window).copy_from_slice(&input);
		stretch.commit(window);
		stretch.next(Decision {
			pace: 0.1,
			low: 240,
			high: 480,
			urgent: true,
		});
		stretch.read(&mut output);
	});
	assert_eq!(allocations.operations, 0);
}

/// A `hz` tone at `rate`.
fn sine(rate: u32, hz: u32, frames: usize) -> Vec<f32> {
	(0..frames)
		.map(|i| (0.25 * (2.0 * std::f64::consts::PI * hz as f64 * i as f64 / rate as f64).sin()) as f32)
		.collect()
}

/// The largest jump, in degrees, in a whole-`hz` tone's phase from one block
/// of `output` to the next: a splice off a whole number of its periods jumps.
/// Each block holds a whole number of periods, at least 20 ms, so it measures
/// the phase without leakage.
fn phase_jump(rate: u32, hz: u32, output: &[f32]) -> f64 {
	let periods = (1..).find(|&periods| (periods * rate).is_multiple_of(hz)).unwrap();
	let period = (periods * rate / hz) as usize;
	let block = period * (rate as usize / 50).div_ceil(period);
	let omega = 2.0 * std::f64::consts::PI * hz as f64 / rate as f64;
	let phases: Vec<f64> = output
		.chunks_exact(block)
		.enumerate()
		.map(|(index, chunk)| {
			let (mut re, mut im) = (0.0, 0.0);
			for (i, &sample) in chunk.iter().enumerate() {
				let at = omega * (index * block + i) as f64;
				re += sample as f64 * at.cos();
				im += sample as f64 * at.sin();
			}
			im.atan2(re).to_degrees()
		})
		.collect();
	phases
		.windows(2)
		.map(|pair| ((pair[1] - pair[0] + 540.0) % 360.0 - 180.0).abs())
		.fold(0.0, f64::max)
}

/// Splice a tone under `decision` at 48 kHz, returning the largest phase jump
/// and how far the splices moved the playhead.
fn splice_tone(hz: u32, decision: Decision) -> (f64, i64) {
	let rate = 48_000;
	let mut stretch = Stretch::new(rate, 1);
	let (output, shifts) = play(&mut stretch, 1, &sine(rate, hz, rate as usize / 2), &[decision]);
	(phase_jump(rate, hz, &output), shifts.iter().sum())
}

#[test]
fn a_bridge_keeps_a_tones_phase_once_its_allowance_is_spent() {
	// Bridging at once, every hop: once the first splices spend the allowance,
	// what refills between them reaches only part of a hop, which still holds a
	// whole period of any tone at least half a hop short: 109.1 frames at 440 Hz
	// and 218.2 at 220 Hz.
	let bridge = bridge(48_000);
	for hz in [440, 220] {
		let (jump, moved) = splice_tone(hz, bridge);
		assert!(moved < -2400, "{hz} Hz repeated only {} frames", -moved);
		assert!(jump < 5.0, "{hz} Hz jumped {jump:.1} degrees");
	}
}

#[test]
fn a_narrow_speed_up_keeps_a_tones_phase() {
	// No range holds a whole number of the tone's periods: 109.1 frames at
	// 440 Hz and 480 at 100 Hz. One not reaching a hop waits instead.
	for (hz, low, high) in [(440, 440, 540), (440, 240, 300), (100, 500, 700)] {
		let (jump, moved) = splice_tone(
			hz,
			Decision {
				pace: CAP,
				low,
				high,
				urgent: false,
			},
		);
		assert!(jump < 5.0, "{hz} Hz in {low}..={high} jumped {jump:.1} degrees");
		// A range reaching a hop from zero still speeds up.
		assert!(high < 480 || moved > 0, "{hz} Hz in {low}..={high} never spliced");
	}
}

/// The trough is the least depth over the last 500 ms of hop boundaries: a
/// dip holds it down for 50 of them, then passes, and a clear forgets it.
#[test]
fn the_trough_holds_a_dip_for_half_a_second() {
	let mut stretch = Stretch::new(48_000, 1);
	assert_eq!(stretch.trough(2_000.0), 2_000.0);
	assert_eq!(stretch.trough(500.0), 500.0);
	for _ in 0..49 {
		assert_eq!(stretch.trough(3_000.0), 500.0);
	}
	assert_eq!(stretch.trough(3_000.0), 3_000.0);
	assert_eq!(stretch.trough(2_500.0), 2_500.0);
	stretch.trough(100.0);
	stretch.clear();
	assert_eq!(stretch.trough(4_000.0), 4_000.0);
}

/// A splice moves every depth the trough noted before it by its shift, so a
/// speed-up never takes the room an earlier one already took.
#[test]
fn a_splice_moves_the_depths_the_trough_noted() {
	let mut stretch = Stretch::new(8000, 1);
	let (window, hop) = (stretch.window, stretch.hop);
	let input = tone(window + hop);
	stretch.spare(window).copy_from_slice(&input[..window]);
	stretch.commit(window);
	// A hop of history, so the bridge can reach back one period.
	stretch.next(HOLD);
	stretch.read(&mut vec![0.0; hop]);
	stretch.spare(hop).copy_from_slice(&input[window..]);
	stretch.commit(hop);
	assert_eq!(stretch.trough(1_000.0), 1_000.0);
	// Repeating a period leaves that much more ahead of where the playhead was.
	assert_eq!(stretch.next(bridge(8000)), -80);
	assert_eq!(stretch.trough(5_000.0), 1_080.0);
}
