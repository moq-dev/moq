use super::*;
use hang::catalog::AudioCodec;

fn candidate(name: &str, start: Option<u64>, end: Option<u64>) -> Candidate<AudioConfig> {
	let mut config = AudioConfig::new(AudioCodec::Pcm, 48_000, 1);
	config.start = start;
	config.end = end;
	(name.to_string(), config, Track::named(name))
}

fn turns() -> Vec<Candidate<AudioConfig>> {
	vec![
		candidate("first", Some(0), Some(1_000)),
		candidate("second", Some(2_000), Some(3_000)),
		candidate("second-low", Some(2_000), Some(3_000)),
		candidate("third", Some(3_000), None),
	]
}

fn names(candidates: Vec<Candidate<AudioConfig>>) -> Vec<String> {
	candidates.into_iter().map(|(name, ..)| name).collect()
}

fn selected(position: u64, reached: Option<u64>) -> Vec<String> {
	let mut candidates = turns();
	let reached = reached.map(Duration::from_millis);
	select(&mut candidates, Some(Duration::from_millis(position)), reached);
	names(candidates)
}

#[test]
fn the_window_covering_the_position_plays_or_the_next_to_open() {
	assert_eq!(selected(0, None), ["first"]);
	assert_eq!(selected(999, None), ["first"]);
	assert_eq!(
		selected(1_000, None),
		["second", "second-low"],
		"silence waits on the next turn"
	);
	assert_eq!(selected(2_999, None), ["second", "second-low"]);
	assert_eq!(selected(3_000, None), ["third"]);
	assert_eq!(selected(60_000, None), ["third"]);
}

#[test]
fn a_window_that_played_leaves_none_of_its_renditions() {
	assert_eq!(selected(2_900, Some(3_000)), ["third"]);
	let mut candidates = turns();
	select(&mut candidates, None, Some(Duration::from_millis(1_000)));
	assert_eq!(names(candidates), ["second", "second-low", "third"]);
}

/// Join a broadcast of `turns`, of which each named one carries media, and each of `finished` ended.
async fn joined(begun: &[&str], finished: &[&str]) -> Vec<String> {
	let origin = moq_tokio::origin::spawn();
	let broadcast = moq_net::broadcast::Info::new().produce();
	let (mut open, mut ended) = (Vec::new(), Vec::new());
	for (name, ..) in turns() {
		let track = broadcast
			.create_track(
				name.as_str(),
				hang::container::track_info(hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		if begun.contains(&name.as_str()) {
			let frame = moq_net::frame::Frame::new(moq_net::Timestamp::from_millis(1).unwrap(), bytes::Bytes::new());
			track.append_group(frame).unwrap().finish().unwrap();
		}
		match finished.contains(&name.as_str()) {
			true => ended.push(track.finish().unwrap()),
			false => open.push(track),
		}
	}
	let source = moq_mux::Source::pinned(origin.consume(), broadcast.consume());
	let mut candidates = turns();
	kio::clock::timeout(Duration::from_secs(1), join(&source, &mut candidates))
		.await
		.expect("the join waited on a scheduled turn");
	names(candidates)
}

#[tokio::test(start_paused = true)]
async fn a_join_lands_on_the_newest_turn_with_media() {
	assert_eq!(
		joined(&["first", "second", "third"], &["first", "second"]).await,
		["third"]
	);
	// The splice onto `third` is announced, but its first media is still to come.
	assert_eq!(joined(&["first", "second"], &["first"]).await, ["second", "second-low"]);
	assert_eq!(
		joined(&["first", "second", "third"], &["first", "second", "third"]).await,
		["third"]
	);
}
