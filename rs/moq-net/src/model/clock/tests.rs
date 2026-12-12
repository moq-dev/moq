use super::*;

/// Outside the simulator the host clock moves on its own, which must not age
/// cached groups a test never stepped.
#[test]
fn unit_tests_freeze_the_cache_clock() {
	let frozen = wall();
	while kio::clock::now() <= frozen {
		std::hint::spin_loop();
	}
	assert_eq!(wall(), frozen);
}

#[test]
fn each_ambient_clock_owns_its_wall_anchor() {
	let first = kio::clock::sim::run(async { anchor() });
	let second = kio::clock::sim::run(async {
		kio::clock::sim::step_wall(kio::clock::Manual::WALL_START + Duration::from_secs(86_400));
		let before = anchor();
		kio::clock::sim::step_wall(kio::clock::Manual::WALL_START - Duration::from_secs(86_400));
		assert_eq!(
			anchor(),
			before,
			"a wall correction does not retime an established anchor"
		);
		before
	});
	assert!(
		second.1 > first.1 + Duration::from_secs(60),
		"the later wall belongs to a new clock"
	);
}
