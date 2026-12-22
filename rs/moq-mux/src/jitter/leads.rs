/// The kept median is always the upper median of the last [`LEADS`] leads, whatever order they
/// come in, as leads fill the history and then push the oldest out.
#[test]
fn median_follows_the_last_leads() {
	use super::{LEADS, Leads};

	let mut state = 1u64;
	// Coarse, so leads repeat, and of both signs.
	let mut next = || {
		state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
		((state >> 33) % 101) as f64 / 100.0 - 0.5
	};
	let mut all = vec![next()];
	let mut leads = Leads::new(all[0]);
	for _ in 0..3 * LEADS {
		let mut last = all[all.len().saturating_sub(LEADS)..].to_vec();
		last.sort_by(f64::total_cmp);
		assert_eq!(leads.median.to_bits(), last[last.len() / 2].to_bits());
		assert_eq!(leads.recent.len(), last.len());
		all.push(next());
		leads.push(all[all.len() - 1]);
	}
}
