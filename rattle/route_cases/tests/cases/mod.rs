//! `mir/cases.txt`: a function, a case's bytes, and what Rattle's interpreter answered.

/// Runs every case of `function`, and compares. Miri, which takes thousands of times as long, runs the few that are marked for
/// it.
pub fn agree(function: &str, run: impl Fn(&[u8]) -> u64) {
	let mut count = 0;
	for line in include_str!("../../mir/cases.txt").lines() {
		let fields: Vec<&str> = line.split(' ').collect();
		let [name, input, answer, marks @ ..] = &fields[..] else {
			panic!("not a case: {line}");
		};
		if *name != function || (cfg!(miri) && !marks.contains(&"miri")) {
			continue;
		}
		let bytes: Vec<u8> = (0..input.len())
			.step_by(2)
			.map(|at| u8::from_str_radix(&input[at..at + 2], 16).unwrap())
			.collect();
		assert_eq!(run(&bytes).to_string(), *answer, "{function} {input}");
		count += 1;
	}
	assert!(count > 2, "only {count} cases of {function}");
}
