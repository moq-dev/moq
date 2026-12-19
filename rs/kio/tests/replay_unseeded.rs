//! A test binary that makes a `kio::clock::sim::Replay` without invoking
//! `kio::clock::sim::replayable!()` fails at setup, rather than running cases whose hash
//! order it cannot replay.
#![cfg(all(feature = "unsafe", target_os = "linux", target_env = "gnu"))]

#[test]
fn a_binary_without_replayable_fails_at_setup() {
	let replay = kio::clock::sim::Replay::new(|()| async {});
	let failure = std::panic::catch_unwind(|| replay.run(0, &())).expect_err("the case fails");
	let failure = failure.downcast_ref::<String>().expect("a formatted panic");
	let kept = failure
		.split_once("kept in ")
		.and_then(|(_, rest)| rest.split_once("; replay"))
		.map(|(dir, _)| dir)
		.expect("the panic names the kept files");
	std::fs::remove_dir_all(kept).unwrap();
	assert!(failure.contains("invoke kio::clock::sim::replayable!()"), "{failure}");
}
