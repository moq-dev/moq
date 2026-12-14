use super::{
	super::{Config, idle, run_seeded, run_with},
	Assertions,
};

/// Hits `"even"` on even seeds and `"odd"` on odd ones, and checks an invariant every run.
async fn case(seed: u64) {
	crate::sim_always!(seed < 1000, "seed-bounded", "seed {seed}");
	crate::sim_sometimes!(seed.is_multiple_of(2), "even");
	crate::sim_sometimes!(!seed.is_multiple_of(2), "odd");
	crate::sim_sometimes!("every");
	// Spawned tasks run on the same thread, so their hits count too.
	crate::clock::sim::spawn(async { crate::sim_sometimes!("spawned") })
		.await
		.unwrap();
}

#[test]
fn observe_counts_in_process_runs() {
	let mut sites = Assertions::new(["even", "odd", "every", "spawned"]);
	sites.observe(|| {
		for seed in 0..5 {
			run_seeded(seed, case(seed));
		}
	});
	sites.verify();
	assert_eq!(sites.hits("even"), 3);
	assert_eq!(sites.hits("odd"), 2);
	assert_eq!(sites.hits("every"), 5);
	assert_eq!(sites.hits("spawned"), 5);
}

#[test]
fn verify_names_unhit_sites() {
	let mut sites = Assertions::new(["even", "odd", "never"]);
	sites.observe(|| run_seeded(0, case(0)));
	let failure = std::panic::catch_unwind(|| sites.verify()).expect_err("odd and never are unhit");
	let failure = failure.downcast_ref::<String>().expect("a formatted panic");
	assert!(failure.contains(r#"["never", "odd"]"#), "{failure}");
}

#[test]
fn hits_outside_a_simulated_run_count_for_nothing() {
	let mut sites = Assertions::new(["outside"]);
	sites.observe(|| crate::sim_sometimes!("outside"));
	assert_eq!(sites.hits("outside"), 0);
}

#[test]
fn nested_observers_both_count() {
	let mut outer = Assertions::default();
	let mut inner = Assertions::default();
	outer.observe(|| {
		run_seeded(0, case(0));
		inner.observe(|| run_seeded(2, case(2)));
	});
	assert_eq!(outer.hits("even"), 2);
	assert_eq!(inner.hits("even"), 1);
}

#[test]
fn always_panics_with_its_site() {
	let failure = std::panic::catch_unwind(|| run_seeded(2000, case(2000))).expect_err("the invariant breaks");
	let failure = failure.downcast_ref::<String>().expect("a formatted panic");
	assert!(
		failure.contains(r#"kio::sim_always!("seed-bounded") failed: seed < 1000: seed 2000"#),
		"{failure}"
	);
}

#[test]
fn caught_panics_still_fail_the_run_with_the_first_invariant() {
	let failure = std::panic::catch_unwind(|| {
		run_seeded(0, async {
			for site in ["first", "second"] {
				std::panic::catch_unwind(|| crate::sim_always!(false, site, "in task"))
					.expect_err("the assertion panics immediately");
			}
		});
	})
	.expect_err("catching an invariant failure must not let the run pass");
	let failure = failure.downcast_ref::<String>().expect("a formatted panic");
	assert!(
		failure.contains(r#"kio::sim_always!("first") failed: false: in task"#),
		"{failure}"
	);
	assert!(failure.contains(file!()), "{failure}");
	run_seeded(1, async {});
}

#[test]
fn extra_probe_polls_do_not_count_as_hits() {
	let mut sites = Assertions::default();
	let mut polls = 0;
	sites.observe(|| {
		run_with(
			0,
			Config {
				probe: true,
				..Config::default()
			},
			async {
				let mut settled = std::pin::pin!(idle());
				std::future::poll_fn(|cx| {
					polls += 1;
					crate::sim_sometimes!("polled");
					settled.as_mut().poll(cx)
				})
				.await;
			},
		);
	});
	assert_eq!(polls, 3);
	assert_eq!(sites.hits("polled"), 2);
}
