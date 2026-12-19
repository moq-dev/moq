//! Run both receivers over the same generated schedule, including every
//! intermediate estimate, ring wrap and WSOLA hop.
use crate::jitter::{millis, tests::duration};
use crate::{ring, stretch};
use kio::clock::Instant;
use moq_mux::estimate::{Mode, Target};
use serde::Deserialize;
use std::time::Duration;

#[derive(Deserialize)]
struct Trace {
	seed: u32,
	samples: Vec<f32>,
	steps: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
	arrival: f64,
	media: f64,
	end: bool,
	backlog: bool,
	jitter: String,
	frames: usize,
	gap: usize,
	pcm: Vec<f32>,
	lag: f64,
	depth: f64,
	pace: String,
	low: i64,
	high: i64,
	urgent: bool,
	shift: i64,
	played: Vec<u32>,
	queued: usize,
	available: usize,
}

#[test]
#[ignore = "requires Bun and workspace dependencies; run by just test audio-properties"]
fn audio_properties() {
	let script = std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap())
		.join("../../test/audio-properties.ts");
	let output = std::process::Command::new("bun").arg(script).output().unwrap();
	assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
	let traces: Vec<Trace> = serde_json::from_slice(&output.stdout).unwrap();
	assert!(!traces.is_empty());
	for Trace { seed, samples, steps } in traces {
		let mut jitter = Target::new(Mode::Auto(Duration::ZERO), None);
		let rate = 8000;
		let (mut writer, mut reader) = ring::channel(
			1,
			rate,
			rate,
			ring::Config {
				// The native ring primes with latency zeros, the JS ring waits
				// for the first write. Start both at the first real sample.
				latency: Duration::ZERO,
				capacity: Duration::from_secs(1),
				correction: ring::Correction::Fixed {
					pad: false,
					trim: false,
				},
				comfort: false,
			},
		);
		reader.start();
		let mut stretch = stretch::Stretch::new(rate, 1);
		let mut written = 0;
		let mut splices = 0;
		for (i, s) in steps.into_iter().enumerate() {
			if s.end {
				jitter.end();
			}
			let arrival = Instant::ZERO.saturating_add(duration(s.arrival));
			if s.backlog {
				jitter.backlog(arrival);
			} else {
				jitter.observe(arrival, duration(s.media));
			}
			assert_eq!(
				millis(jitter.delay()).to_bits(),
				s.jitter.parse::<u64>().unwrap(),
				"{seed}/{i} jitter"
			);

			let mut input = vec![0.; s.gap];
			input.extend((0..s.frames).map(|j| samples[(written + s.gap + j) % samples.len()]));
			assert_eq!(writer.push(&input), ring::Push::Ok);
			let mut pcm = vec![0.; input.len()];
			assert_eq!(
				reader.read_at_frame(&mut pcm, written, input.len(), input.len()),
				ring::Read::Ok
			);
			assert_eq!(pcm, s.pcm, "{seed}/{i} ring");
			assert_eq!(reader.available(), 0);
			written += input.len();

			let inputs = stretch::Inputs {
				lag: s.lag,
				depth: s.depth,
				trough: stretch.trough(s.depth),
				bound: 800.,
				read: s.frames as f64,
			};
			let decision = stretch::decide(rate, inputs);
			assert_eq!(
				decision.pace.to_bits(),
				s.pace.parse::<u64>().unwrap(),
				"{seed}/{i} pace"
			);
			assert_eq!(
				(decision.low, decision.high, decision.urgent),
				(s.low, s.high, s.urgent),
				"{seed}/{i} range"
			);
			let count = stretch.room().min(stretch.window.saturating_sub(stretch.queued()));
			for (j, sample) in stretch.spare(count).iter_mut().enumerate() {
				*sample = samples[(written + j) % samples.len()];
			}
			stretch.commit(count);
			assert_eq!(stretch.next(decision), s.shift, "{seed}/{i} splice");
			splices += usize::from(s.shift != 0);
			let mut played = vec![0.; stretch.hop];
			assert_eq!(stretch.read(&mut played), stretch.hop);
			assert_eq!(
				played.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
				s.played,
				"{seed}/{i} crossfade"
			);
			assert_eq!(
				(stretch.queued(), stretch.available()),
				(s.queued, s.available),
				"{seed}/{i} depth"
			);
		}
		assert!(written > rate as usize && splices > 0);
	}
}
