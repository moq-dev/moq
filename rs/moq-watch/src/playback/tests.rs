use super::*;

/// A half whose renditions hold nothing, opening a named rendition.
type TestHalf = Half<(), &'static str>;

fn track(name: &str) -> Track {
	Track {
		broadcast: None,
		name: name.to_string(),
	}
}

fn running(task: u64, name: &str) -> Running<()> {
	Running {
		task,
		track: track(name),
		data: (),
	}
}

/// Both halves, with a snapshot on hand that both have read and `video` playing as task 1.
fn playing(video: &str) -> (Playback, TestHalf, TestHalf) {
	let mut playback = Playback::default();
	let (mut video_half, mut audio) = (TestHalf::default(), TestHalf::default());
	playback.received(Default::default());
	playback.read(&mut video_half, false);
	playback.started(&mut video_half, running(1, video));
	playback.read(&mut audio, false);
	(playback, video_half, audio)
}

/// A track is finished once its task reaches the track's own end, so a later pick skips it, even
/// when a stop raced that end. One that was disabled may be enabled again, and one the catalog moved
/// off or retired did not end on its own.
#[test]
fn only_a_track_reaching_its_own_end_is_finished() {
	type Step = fn(&mut Playback, &mut TestHalf);
	let replace: Step = |playback, video| playback.started(video, running(2, "next"));
	let turn: Step = |_, video| video.turn();
	let move_off: Step = |_, video| video.move_off();
	let stop: Step = |playback, video| playback.stop(video);
	let retire: Step = |_, video| {
		assert!(video.retire());
		assert!(!video.retire(), "told to retire once");
		assert!(video.playing(), "a retired rendition plays out");
	};
	let cases: [(&str, &[Step], bool, bool); 9] = [
		("played out", &[], true, true),
		("disabled", &[], false, false),
		("stopped as it ended", &[stop], true, true),
		("replaced as it ended", &[turn, replace], true, true),
		("moved off", &[move_off], true, false),
		("moved off, then stopped", &[move_off, stop], true, false),
		("moved off, then replaced", &[move_off, replace], true, false),
		("moved off twice", &[move_off, move_off], true, false),
		("retired", &[retire], true, false),
	];
	for (label, steps, reached_end, finished) in cases {
		let (mut playback, mut video, _audio) = playing("a");
		for step in steps {
			step(&mut playback, &mut video);
		}
		let replaced = !video.is_current(1);
		assert!(
			!playback.wants(&video) || video.switching().is_some(),
			"{label}: still driven"
		);
		playback.ended(&mut video, 1, reached_end);
		assert_eq!(playback.finished(&track("a")), finished, "{label}");
		assert!(!playback.finished(&track("next")), "{label}");
		assert_eq!(video.playing(), replaced, "{label}: only a replacement plays on");
		assert_eq!(video.is_current(2), replaced, "{label}");
	}
}

/// A publisher retiring a rendition (a transcode ladder resizing under a
/// source that changed resolution) names the replacement in a catalog
/// snapshot and only then finishes the retired track, at the end of the group
/// it was mid-way through. So the snapshot lands while both halves are still
/// playing and has to be kept: it is the only warning the player gets, and
/// the half whose track ends afterwards reads it then.
#[test]
fn a_finished_track_re_arms_its_half() {
	let (mut playback, mut video, mut audio) = playing("video");
	playback.started(&mut audio, running(2, "audio"));

	// The snapshot naming the replacement, while the retired track plays on.
	playback.received(Default::default());
	assert!(
		playback.pending(&video, &audio).is_none(),
		"nothing to start while both halves play"
	);

	playback.ended(&mut video, 1, true);
	assert!(!playback.done(&video, &audio), "playback ended on a retired rendition");
	assert!(audio.playing(), "audio ended with the video rendition");
	assert!(
		playback.pending(&video, &audio).is_some(),
		"the retirement snapshot was dropped"
	);
	assert!(playback.wants(&video), "the replacement was never looked for");
	assert!(!playback.wants(&audio), "audio is still playing its own rendition");

	// The replacement lands and playback carries on.
	playback.read(&mut video, false);
	playback.started(&mut video, running(3, "video"));
	assert!(playback.pending(&video, &audio).is_none());
	assert!(!playback.done(&video, &audio));
}

/// A track that ends with nothing newer on offer stays stopped. Reading the
/// snapshot it was selected from again would resubscribe to the rendition
/// that just finished, and do it again the moment that ended too.
#[test]
fn a_read_snapshot_is_not_read_twice() {
	// A video-only catalog: both halves read the snapshot, only one found something in it.
	let (mut playback, mut video, audio) = playing("video");

	playback.ended(&mut video, 1, true);
	assert!(
		playback.pending(&video, &audio).is_none(),
		"the player would resubscribe in a loop"
	);

	playback.received(Default::default());
	assert!(
		playback.pending(&video, &audio).is_some(),
		"a fresh snapshot must be read"
	);
}

/// Even a narrowed pick waits for a new snapshot, which may already have arrived.
#[test]
fn a_failure_waits_for_exactly_the_next_snapshot() {
	for narrowed in [false, true] {
		for newer in [false, true] {
			let (mut playback, mut half, _) = playing("current");
			playback.read(&mut half, narrowed);
			if newer {
				playback.received(Default::default());
			}
			playback.failed_task(&mut half, 1, track("current"));
			assert_eq!(playback.wants(&half), newer);
			assert_eq!(playback.claiming(&half), newer);
			assert!(!playback.finished(&track("current")));
			assert!(!playback.available(&track("current")));
			assert!(playback.available(&track("next")));
			playback.received(Default::default());
			assert!(playback.wants(&half));
			playback.read(&mut half, false);
			assert!(!playback.wants(&half));
			assert!(!playback.available(&track("current")));
		}
	}
}

#[test]
fn a_cut_during_retirement_keeps_the_ready_upgrade_and_its_narrowed_read() {
	for newer in [false, true] {
		let (mut playback, mut audio, _) = playing("low");
		audio.upgrade();
		playback.read(&mut audio, true);
		assert!(audio.hand_over("high"));
		if newer {
			playback.received(Default::default());
		}
		playback.failed_task(&mut audio, 1, track("low"));
		assert_eq!(audio.opening(), Some(&"high"));
		assert!(!playback.wants(&audio));
		playback.started(&mut audio, running(2, "high"));
		playback.ended(&mut audio, 2, true);
		assert!(playback.wants(&audio), "the upgrade skipped other renditions");
		assert!(!playback.available(&track("low")));
	}
}

/// A switching half picks a replacement from the snapshot on hand while it plays on, and
/// picks once per snapshot: a newer one asks again until the replacement starts.
#[test]
fn a_switching_half_picks_while_it_plays() {
	let (mut playback, mut video, mut audio) = playing("wide");
	assert!(playback.pending(&video, &audio).is_none());

	video.turn();
	assert!(playback.wants(&video), "a switch picks from the snapshot on hand");
	playback.read(&mut video, false);
	assert!(playback.pending(&video, &audio).is_none(), "picked once per snapshot");
	playback.received(Default::default());
	assert!(playback.wants(&video), "a newer snapshot picks again");
	playback.read(&mut video, false);

	playback.started(&mut video, running(2, "tall"));
	playback.received(Default::default());
	assert!(!playback.wants(&video), "the replacement plays");
	playback.read(&mut audio, false);

	// Given up, the half keeps playing what it has.
	video.turn();
	video.give_up();
	assert!(!playback.wants(&video));
	assert!(video.playing());
	assert_eq!(video.switching(), None);
}

/// A move's replacement stays wanted after an attempt finds nothing, so the next snapshot
/// tries again rather than leaving the moved rendition playing; the same snapshot is not
/// tried twice. Moving back onto the playing track ends the switch.
#[test]
fn a_failed_move_tries_again_from_the_next_snapshot() {
	let (mut playback, mut video, _audio) = playing("a");

	video.move_off();
	playback.read(&mut video, false);
	video.give_up();
	assert_eq!(video.switching(), Some(Switch::Move));
	assert!(!playback.wants(&video), "the same snapshot is tried once");

	// A turn doesn't narrow a move.
	video.turn();
	assert_eq!(video.switching(), Some(Switch::Move));
	playback.read(&mut video, false);

	playback.received(Default::default());
	assert!(playback.wants(&video), "the move was given up");

	video.stay();
	assert!(!playback.wants(&video));
	playback.ended(&mut video, 1, true);
	assert!(
		playback.finished(&track("a")),
		"a track moved back onto is finished by its end"
	);
}

/// A turn tries only renditions shaped like the window. Once the rendition it would have
/// replaced ends, the rest are no worse than nothing, so the half reads the snapshot again.
#[test]
fn a_narrowed_read_is_read_again_once_its_rendition_ends() {
	let (mut playback, mut video, audio) = playing("wide");

	video.turn();
	playback.read(&mut video, true);
	video.give_up();
	assert_eq!(video.switching(), None);
	assert!(playback.pending(&video, &audio).is_none());

	playback.ended(&mut video, 1, true);
	assert!(
		playback.wants(&video),
		"the renditions the turn skipped were never tried"
	);
	playback.read(&mut video, false);
	playback.started(&mut video, running(2, "tall"));
	playback.ended(&mut video, 2, false);
	assert!(!playback.wants(&video), "a full read is not read again");
}

/// A turn that starts its replacement still skipped the renditions shaped against the
/// window, so once that replacement finishes, the half reads the snapshot again in full and
/// can go back to the rendition it turned away from.
#[test]
fn a_turns_replacement_ending_reads_its_snapshot_again() {
	let (mut playback, mut video, audio) = playing("wide");

	video.turn();
	playback.read(&mut video, true);
	playback.started(&mut video, running(2, "tall"));
	assert!(playback.pending(&video, &audio).is_none());

	playback.ended(&mut video, 2, true);
	assert!(playback.finished(&track("tall")));
	assert!(!playback.finished(&track("wide")), "the turn stopped it");
	assert!(playback.wants(&video), "the rendition the turn left is still playable");
}

/// An upgrade picks from the snapshot on hand while what plays plays on, which stays on its
/// track: replaced, it is stopped, and given up, it plays on. Only a playing half upgrades.
#[test]
fn an_upgrade_replaces_what_plays_on_its_track() {
	let (mut playback, mut video, audio) = playing("low");
	video.upgrade();
	assert_eq!(video.switching(), Some(Switch::Upgrade));
	assert!(playback.wants(&video), "an upgrade picks from the snapshot on hand");
	playback.read(&mut video, true);
	video.give_up();
	assert_eq!(
		video.switching(),
		None,
		"an upgrade with nothing better keeps what plays"
	);
	assert!(playback.pending(&video, &audio).is_none());

	video.upgrade();
	playback.read(&mut video, true);
	playback.started(&mut video, running(2, "high"));
	assert!(!video.is_current(1));
	playback.ended(&mut video, 1, true);
	assert!(
		playback.finished(&track("low")),
		"an upgrade's rendition stays on its track"
	);

	// The upgrade skipped the renditions ranked below the one it left.
	playback.ended(&mut video, 2, false);
	assert!(
		playback.wants(&video),
		"the renditions the upgrade skipped were never tried"
	);

	playback.stop(&mut video);
	video.upgrade();
	assert_eq!(video.switching(), None, "an idle half has nothing to upgrade");
}

/// An upgrade can hand the half to its opened replacement once what plays has played out what
/// it holds: the replacement waits for that end, which is no finish, and plays from the read
/// the upgrade narrowed. Only a settled half watches for an upgrade.
#[test]
fn a_handed_over_replacement_plays_once_its_predecessor_ends() {
	let (mut playback, mut audio, _video) = playing("low");
	assert!(audio.settled());
	audio.upgrade();
	assert!(!audio.settled(), "a switch under way keeps the watch for later");
	playback.read(&mut audio, true);
	assert!(audio.hand_over("high"));
	assert!(audio.opening().is_none(), "the replacement waits for the end");
	assert!(audio.running().is_some(), "what plays plays out");
	assert!(!playback.wants(&audio));
	assert_eq!(audio.next(), Some(&"high"));

	// A snapshot arriving while what plays retires left the replacement in place.
	playback.received(Default::default());
	playback.ended(&mut audio, 1, true);
	assert!(
		!playback.finished(&track("low")),
		"a retired rendition's end is no finish"
	);
	assert_eq!(audio.opening(), Some(&"high"));
	assert!(!playback.wants(&audio), "the replacement is not picked over");

	assert!(!audio.hand_over("other"), "only an upgrade hands over");

	// One the catalog disabled or moved is dropped, so the half picks again once what plays ends.
	playback.read(&mut audio, false);
	playback.started(&mut audio, running(2, "high"));
	audio.upgrade();
	playback.read(&mut audio, true);
	assert!(audio.hand_over("higher"));
	audio.drop_next();
	playback.ended(&mut audio, 2, true);
	assert!(audio.opening().is_none());
	assert!(playback.wants(&audio), "the dropped replacement is picked again");
}

/// A stopped rendition still drives its half until its task ends, so nothing is picked and
/// playback does not end under it; a rendition opening for it carries on.
#[test]
fn a_stopped_rendition_drives_its_half_until_it_ends() {
	let (mut playback, mut video, mut audio) = playing("a");
	video.move_off();
	video.open("b");
	playback.stop(&mut video);
	assert!(video.running().is_none());
	assert!(video.is_current(1));
	assert_eq!(video.opening(), Some(&"b"));

	playback.received(Default::default());
	playback.catalog_ended = true;
	assert!(!playback.wants(&video), "the stopped task still drives it");
	assert!(!playback.done(&video, &audio));

	playback.ended(&mut video, 1, false);
	assert_eq!(video.opening(), Some(&"b"), "the opening plays once ready");
	assert!(!playback.done(&video, &audio));
	video.give_up();
	playback.read(&mut video, false);
	playback.read(&mut audio, false);
	assert!(playback.done(&video, &audio));
}

/// Cancelling an opening keeps the phase, so a switch still wants its replacement and a
/// stopped rendition still drives its half.
#[test]
fn cancelling_an_opening_keeps_the_phase() {
	let (mut playback, mut video, _audio) = playing("wide");
	video.turn();
	playback.read(&mut video, true);
	video.open("tall");
	video.cancel_opening();
	assert!(video.opening().is_none());
	assert_eq!(video.switching(), Some(Switch::Turn));
	playback.received(Default::default());
	assert!(playback.wants(&video), "the turn picks again from the next snapshot");

	video.open("tall");
	playback.stop(&mut video);
	video.cancel_opening();
	assert!(video.opening().is_none());
	assert!(video.is_current(1), "the stopped task still drives the half");
}

/// A rendition that ends while its replacement opens leaves the opening to play once ready.
#[test]
fn a_replacement_still_opening_outlives_the_rendition_it_replaces() {
	let (mut playback, mut video, _audio) = playing("wide");
	video.turn();
	playback.read(&mut video, true);
	video.open("tall");

	playback.ended(&mut video, 1, true);
	assert!(!video.playing());
	assert_eq!(video.opening(), Some(&"tall"));
	assert!(
		playback.finished(&track("wide")),
		"a turn's rendition finishes by its end"
	);

	playback.started(&mut video, running(2, "tall"));
	assert!(video.opening().is_none());
	assert!(video.is_current(2));
}

/// Turning back gives up a turn's opening and keeps what plays; a move's switch stays
/// wanted when its opening is given up, and moving back drops the opening.
#[test]
fn giving_up_ends_a_turn_but_not_a_move() {
	let (playback, mut video, _audio) = playing("wide");
	video.turn();
	playback.read(&mut video, true);
	video.open("tall");
	video.give_up();
	assert_eq!(video.switching(), None);
	assert!(video.opening().is_none());

	video.move_off();
	video.open("other");
	video.give_up();
	assert_eq!(video.switching(), Some(Switch::Move));
	assert!(video.opening().is_none());

	video.open("other");
	video.stay();
	assert_eq!(video.switching(), None);
	assert!(video.opening().is_none(), "nothing replaces a rendition moved back");
}

#[test]
fn a_disabled_half_picks_nothing_until_enabled_again() {
	let (mut playback, mut video, _) = playing("video");
	assert!(video.set_enabled(false));
	assert!(!video.set_enabled(false));
	playback.stop(&mut video);
	playback.ended(&mut video, 1, false);
	playback.received(Default::default());
	assert!(!playback.wants(&video), "a disabled half picks nothing");
	assert!(video.set_enabled(true));
	assert!(
		playback.wants(&video),
		"enabled again, it picks from the snapshot on hand"
	);
}

#[test]
fn an_outbid_rendition_plays_until_its_replacement_starts() {
	let (mut playback, mut video, _) = playing("high");
	video.outbid();
	assert_eq!(video.switching(), Some(Switch::Bandwidth));
	assert!(playback.wants(&video));
	playback.read(&mut video, true);
	// Nothing better funded opened, so what plays keeps playing.
	video.give_up();
	assert!(video.settled());
	video.outbid();
	playback.started(&mut video, running(2, "low"));
	assert!(video.settled());
	// The rendition it replaced was stopped, not finished, so it can play again.
	playback.ended(&mut video, 1, true);
	assert!(
		playback.finished(&track("high")),
		"it reached its end before it was stopped"
	);
}

/// The catalog track ending is what ends playback, since it is the only thing
/// that rules out a replacement rendition. Tracks ending before it just stop
/// their own half.
#[test]
fn playback_ends_with_the_catalog() {
	let mut playback = Playback::default();
	let (mut video, audio) = (TestHalf::default(), TestHalf::default());
	playback.started(&mut video, running(1, "video"));

	playback.catalog_ended = true;
	assert!(
		!playback.done(&video, &audio),
		"playback ended while video was still playing"
	);

	playback.ended(&mut video, 1, true);
	assert!(playback.done(&video, &audio));
}

/// The catalog's last word can be the replacement for the rendition it
/// retires, and the retired track outlives the catalog by the group it was
/// mid-way through. So a half that has not read the final snapshot yet is
/// still a half that can start something, however finished everything else
/// looks.
#[test]
fn a_final_snapshot_outlives_the_catalog() {
	let (mut playback, mut video, mut audio) = playing("video");

	// The last snapshot names the replacement, then the catalog ends, then the
	// retired track does.
	playback.received(Default::default());
	playback.catalog_ended = true;
	playback.ended(&mut video, 1, true);

	assert!(
		playback.pending(&video, &audio).is_some(),
		"the final snapshot was never offered"
	);
	assert!(
		!playback.done(&video, &audio),
		"playback ended with a replacement still unread"
	);

	// Read it for both halves, the way the selection pass does, find nothing
	// playable in it, and only then stop.
	playback.read(&mut video, false);
	playback.read(&mut audio, false);
	assert!(playback.done(&video, &audio));
}
