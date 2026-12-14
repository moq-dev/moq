use kio::clock::Instant;
use moq_mux::estimate::{Mode, Target};
use std::time::Duration;

pub(crate) fn millis(duration: Duration) -> f64 {
	duration.as_nanos() as f64 / 1_000_000.0
}

pub(crate) mod tests {
	use super::*;

	/// One case of the conformance corpus at `doc/concept/audio-jitter/`.
	#[derive(serde::Deserialize)]
	pub(crate) struct Case {
		pub frame: f64,
		pub advertised: Option<f64>,
		pub delay: Option<f64>,
		pub arrival: Vec<f64>,
		pub media: Vec<f64>,
		/// Indices of the frames observed right after a declared end.
		#[serde(default)]
		pub ends: Vec<usize>,
		/// Indices of the frames skipped unread, reported by arrival instead of observed.
		#[serde(default)]
		pub skipped: Vec<usize>,
		pub target: Vec<(usize, f64)>,
	}

	impl Case {
		/// The expected target after each frame, expanded from the change list.
		pub fn series(&self) -> Vec<f64> {
			let mut changes = self.target.iter().peekable();
			let mut current = f64::NAN;
			(0..self.arrival.len())
				.map(|index| {
					if let Some(&&(at, value)) = changes.peek()
						&& at == index
					{
						current = value;
						changes.next();
					}
					current
				})
				.collect()
		}
	}

	/// A corpus case by name, read directly from the checked-in file so neither
	/// implementation is graded against the other.
	pub(crate) fn case(name: &str) -> Case {
		let path =
			std::path::PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR"))
				.join(format!("../../doc/concept/audio-jitter/{name}.json"));
		let json = std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
		serde_json::from_str(&json).unwrap()
	}

	pub(crate) fn duration(millis: f64) -> Duration {
		Duration::from_nanos((millis * 1_000_000.0) as u64)
	}

	/// Every case the document lists. Named rather than globbed, so a case that
	/// goes missing fails here instead of silently shrinking the suite.
	const CORPUS: [&str; 16] = [
		"advertised",
		"backlog",
		"batches",
		"buildup",
		"fixed",
		"flush",
		"idle",
		"join",
		"outage",
		"paced",
		"reorder",
		"silence",
		"skipped",
		"spike",
		"straggler",
		"tunein",
	];

	#[test]
	fn conforms_to_the_corpus() {
		for name in CORPUS {
			let case = case(name);
			let mut target = Target::new(
				case.delay
					.map_or(Mode::Auto(Duration::ZERO), |delay| Mode::Fixed(duration(delay))),
				case.advertised.map(duration),
			);
			target.set_frame(duration(case.frame));

			let series = case.series();
			for (index, (&arrival, &media)) in case.arrival.iter().zip(&case.media).enumerate() {
				if case.ends.contains(&index) {
					target.end();
				}
				let arrival = Instant::ZERO.saturating_add(duration(arrival));
				match case.skipped.contains(&index) {
					true => target.backlog(arrival),
					false => target.observe(arrival, duration(media)),
				}
				let actual = millis(target.delay());
				assert!(
					(actual - series[index]).abs() <= 1e-6,
					"{name}: frame {index} targets {actual}, expected {}",
					series[index]
				);
			}
		}
	}

	/// Every frame of `outage` from its second interval on also reported as a skipped
	/// group's arrival once observed, as a consumer closing groups below its cursor
	/// would. Taken as backlog, each would make its interval fold nothing: the prior
	/// would linger, and the outages that raise the target would go unmeasured.
	#[test]
	fn leaves_the_join_where_it_ended_once_an_interval_measured_the_path() {
		let case = case("outage");
		let mut plain = Target::new(Mode::Auto(Duration::ZERO), None);
		let mut reported = Target::new(Mode::Auto(Duration::ZERO), None);
		for (&arrival, &media) in case.arrival.iter().zip(&case.media) {
			let at = Instant::ZERO.saturating_add(duration(arrival));
			plain.observe(at, duration(media));
			reported.observe(at, duration(media));
			if arrival >= case.arrival[0] + 500.0 {
				reported.backlog(at);
			}
			assert_eq!(reported.delay(), plain.delay());
		}
	}
}
