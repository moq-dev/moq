use std::collections::BTreeSet;

use super::Labels;

/// The definition: append `~` until no earlier label was given that name.
fn walked(labels: &[&str]) -> Vec<String> {
	let mut names = BTreeSet::new();
	(labels.iter())
		.map(|label| {
			let mut name = label.to_string();
			while !names.insert(name.clone()) {
				name.push('~');
			}
			name
		})
		.collect()
}

#[test]
fn labels_take_the_first_free_name() {
	const LABELS: [&str; 6] = ["a", "a~", "a~~", "~", "b~", "~a"];
	const LEN: u32 = 6;
	for case in 0..LABELS.len().pow(LEN) {
		let labels: Vec<_> = (0..LEN)
			.map(|at| LABELS[case / LABELS.len().pow(at) % LABELS.len()])
			.collect();
		let mut unique = Labels::default();
		let names: Vec<_> = labels.iter().map(|label| unique.unique(label.to_string())).collect();
		assert_eq!(names, walked(&labels), "{labels:?}");
	}
}

#[test]
fn labels_compress_traversed_paths() {
	let mut labels = Labels::default();
	for expected in ["a", "a~", "a~~", "a~~~"] {
		assert_eq!(labels.unique("a".to_owned()), expected);
	}
	assert_eq!(labels.taken["a"].get(&0), Some(&4));
}
