//! A test binary that makes a `kio::clock::sim::Replay` without invoking
//! `kio::clock::sim::replayable!()` fails at setup, rather than running cases whose hash
//! order it cannot replay.

#[test]
#[should_panic(expected = "invoke kio::clock::sim::replayable!()")]
fn a_binary_without_replayable_fails_at_setup() {
	let replay = kio::clock::sim::Replay::new(|()| async {});
	replay.run(0, &());
}
