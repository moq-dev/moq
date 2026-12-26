use super::*;
pub(crate) use crate::test_support::estimate::*;

/// The documented scan: the first entry with the smallest key at or before `media`.
fn scan(history: &History, media: f64) -> Option<(f64, f64)> {
	let mut reference: Option<Entry> = None;
	for index in 0..history.len {
		let entry = history.ring[(history.head + index) & (history.ring.len() - 1)];
		if entry.media > media {
			break;
		}
		if reference.is_none_or(|best| entry.key() < best.key()) {
			reference = Some(entry);
		}
	}
	reference.map(|entry| (entry.arrival, entry.media))
}

/// The tree must pick exactly the entry the documented scan would, ties included,
/// since a tied entry with a different `(arrival, media)` rounds the delay differently.
#[test]
fn reference_matches_the_scan() {
	let mut estimator = Estimator::new(Duration::ZERO);
	let mut seed = 0x9e37_79b9_7f4a_7c15u64;
	for index in 0..400 {
		seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
		// Mostly in order, with an occasional reordered frame and a timestamp jump.
		let media = if index % 37 == 0 {
			(index as f64) * 20.0 - 900.0
		} else if index % 89 == 0 {
			(index as f64) * 20.0 + 3000.0
		} else {
			(index as f64) * 20.0
		};
		// Whole milliseconds of jitter tie often; the occasional fraction does not.
		let jitter = if index % 5 == 0 {
			(seed >> 40) as f64 / 1024.0
		} else {
			(seed >> 61) as f64
		};
		estimator.observe(
			at(index * 20).saturating_add(Duration::from_secs_f64(jitter / 1000.0)),
			media,
		);

		let history = &estimator.history;
		for query in [media - 30.0, media - 10.0, media, media + 10.0, media + 1.0e6] {
			let actual = history.reference(query).map(|entry| (entry.arrival, entry.media));
			assert_eq!(actual, scan(history, query), "frame {index}, query {query}");
		}
	}
}

/// A peer choosing a microsecond per frame cannot grow the history without bound,
/// and the full, wrapped ring still answers every prefix.
#[test]
fn the_history_is_capped() {
	let mut estimator = Estimator::new(Duration::ZERO);
	for index in 0..(MAX_HISTORY + 5000) {
		let media = index as f64 / 1000.0;
		estimator.observe(at((index + index % 7) as u64), media);
		if index % 997 == 0 {
			let history = &estimator.history;
			for query in [media - 3.0, media - 0.5, media] {
				let actual = history.reference(query).map(|entry| (entry.arrival, entry.media));
				assert_eq!(actual, scan(history, query), "frame {index}, query {query}");
			}
		}
	}
	assert_eq!(estimator.history.len, MAX_HISTORY);
	assert_eq!(estimator.history.ring.len(), MAX_HISTORY);
	assert!(estimator.target() <= Duration::from_secs(2));
}
