use super::*;

fn secs(secs: f64) -> Duration {
	Duration::from_secs_f64(secs)
}

fn recorder() -> (Arc<Mutex<Vec<Duration>>>, impl Fn() -> Declare) {
	let declared = Arc::new(Mutex::new(Vec::new()));
	let make = {
		let declared = declared.clone();
		move || -> Declare {
			let declared = declared.clone();
			Box::new(move |interval| declared.lock().unwrap().push(interval))
		}
	};
	(declared, make)
}

#[test]
fn nothing_is_declared_before_a_window_closes() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	let mut audio = intervals.join(Some(secs(0.1)), declare());
	let video = intervals.join(Some(secs(3.0)), declare());
	assert!(
		declared.lock().unwrap().is_empty(),
		"the tracks have written nothing yet"
	);
	audio.report(Some(secs(0.02)));
	assert_eq!(
		*declared.lock().unwrap(),
		[secs(3.0)],
		"the largest hint, not the first"
	);
	drop(video);
	assert_eq!(intervals.declared(), Some(secs(3.0)), "fixed once declared");
}

#[test]
fn an_unmeasured_member_holds_the_declaration_back() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	let mut audio = intervals.join(None, declare());
	let mut video = intervals.join(None, declare());
	audio.report(Some(secs(0.02)));
	assert!(declared.lock().unwrap().is_empty(), "the video is still measuring");
	video.report(Some(secs(2.0)));
	assert_eq!(*declared.lock().unwrap(), [secs(2.0)]);
	video.report(Some(secs(3.0)));
	assert_eq!(*declared.lock().unwrap(), [secs(2.0)], "fixed once declared");
}

#[test]
fn a_member_dropped_while_measuring_releases_the_declaration() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	let mut audio = intervals.join(None, declare());
	let video = intervals.join(None, declare());
	audio.report(Some(secs(1.0)));
	drop(video);
	assert_eq!(*declared.lock().unwrap(), [secs(1.0)]);
}

/// A publication shorter than a window still declares: each finished track counts what it
/// saw, or its hint.
#[test]
fn a_short_publication_declares_at_its_end() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	let mut video = intervals.join(Some(secs(2.0)), declare());
	let mut audio = intervals.join(None, declare());
	video.finish(Some(secs(0.5)));
	drop(video);
	assert!(declared.lock().unwrap().is_empty(), "the audio is still measuring");
	audio.finish(Some(secs(0.1)));
	drop(audio);
	assert_eq!(
		*declared.lock().unwrap(),
		[secs(2.0)],
		"the hint, though the video left first"
	);
}

/// A gate opening on hinted tracks declares the largest hint at once, with nothing written.
#[test]
fn a_settled_hinted_set_declares_the_largest_hint() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	let _audio = intervals.join(Some(secs(0.1)), declare());
	let _video = intervals.join(Some(secs(2.0)), declare());
	assert_eq!(intervals.open(false), Some(secs(2.0)));
	assert!(
		declared.lock().unwrap().is_empty(),
		"the caller writes it, not a callback"
	);
	assert_eq!(intervals.declared(), Some(secs(2.0)));
}

/// A lone member at the gate may be the first of tracks added one at a time.
#[test]
fn a_lone_hinted_member_waits_for_a_window() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	let mut audio = intervals.join(Some(secs(0.1)), declare());
	assert_eq!(intervals.open(false), None, "a longer video may follow");
	let _video = intervals.join(Some(secs(2.0)), declare());
	audio.report(Some(secs(0.02)));
	assert_eq!(*declared.lock().unwrap(), [secs(2.0)], "not the audio's 100ms");
}

/// A window written while the gate holds declares nothing: a longer track reserved alongside may
/// join before the gate opens, and the opening declares the largest of them.
#[test]
fn a_held_gate_waits_for_every_reserved_track() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	intervals.hold();
	let mut audio = intervals.join(Some(secs(0.1)), declare());
	audio.report(Some(secs(0.02)));
	drop(intervals.join(Some(secs(0.5)), declare()));
	assert!(declared.lock().unwrap().is_empty(), "the gate still holds");
	let _video = intervals.join(Some(secs(2.0)), declare());
	assert_eq!(intervals.open(false), Some(secs(2.0)));
	assert!(declared.lock().unwrap().is_empty(), "the caller writes it");
}

/// A lone member that wrote a window while the gate held declares when the gate opens.
#[test]
fn a_lone_member_with_a_window_declares_at_the_opening() {
	let (_, declare) = recorder();
	let intervals = Intervals::default();
	intervals.hold();
	let mut audio = intervals.join(Some(secs(0.1)), declare());
	audio.report(Some(secs(0.02)));
	assert_eq!(intervals.open(false), Some(secs(0.1)));
}

/// A failed opening forgets its declaration, so the next opening declares afresh.
#[test]
fn a_reclosed_gate_declares_again() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	intervals.hold();
	let _audio = intervals.join(Some(secs(0.1)), declare());
	let _video = intervals.join(Some(secs(2.0)), declare());
	let before = intervals.opening();
	assert_eq!(intervals.open(false), Some(secs(2.0)));
	intervals.reclose(before);
	assert_eq!(intervals.declared(), None, "never reached the wire");
	let _late = intervals.join(Some(secs(4.0)), declare());
	assert!(declared.lock().unwrap().is_empty(), "held again");
	assert_eq!(intervals.open(false), Some(secs(4.0)));
}

/// A failed opening forgets that it settled the track set: a lone member left once a sibling
/// departs still waits for a window.
#[test]
fn a_reclosed_gate_unsettles_the_track_set() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	intervals.hold();
	let mut audio = intervals.join(Some(secs(0.1)), declare());
	let video = intervals.join(None, declare());
	let before = intervals.opening();
	assert_eq!(intervals.open(false), None, "the video is unmeasured");
	intervals.reclose(before);
	drop(video);
	assert_eq!(intervals.open(false), None, "a lone member waits for a window");
	audio.report(Some(secs(0.02)));
	assert_eq!(*declared.lock().unwrap(), [secs(0.1)]);
}

/// A failed opening forgets only what it settled: a window a track wrote while the opening
/// published, on another thread, still settles the set, and that track reports it only once.
#[test]
fn a_reclosed_gate_keeps_a_window_measured_meanwhile() {
	let (_, declare) = recorder();
	let intervals = Intervals::default();
	intervals.hold();
	let mut audio = intervals.join(None, declare());
	let before = intervals.opening();
	audio.report(Some(secs(0.5)));
	assert_eq!(intervals.open(false), Some(secs(0.5)));
	intervals.reclose(before);
	audio.report(Some(secs(0.5)));
	assert_eq!(intervals.open(false), Some(secs(0.5)), "the window was measured");
}

/// A lone hinted member behind an explicit outer reservation declares at the opening.
#[test]
fn a_lone_member_of_a_batch_declares_at_the_opening() {
	let (_, declare) = recorder();
	let intervals = Intervals::default();
	intervals.hold();
	let _video = intervals.join(Some(secs(2.0)), declare());
	assert_eq!(intervals.open(true), Some(secs(2.0)));
}

/// An unhinted member of a settled set is probed before the declaration.
#[test]
fn a_settled_set_waits_for_its_unhinted_member() {
	let (declared, declare) = recorder();
	let intervals = Intervals::default();
	let _audio = intervals.join(Some(secs(0.1)), declare());
	let mut video = intervals.join(None, declare());
	assert_eq!(intervals.open(false), None, "the video is still measuring");
	video.report(Some(secs(2.0)));
	assert_eq!(*declared.lock().unwrap(), [secs(2.0)]);
}

#[test]
fn a_hint_is_never_replaced_by_a_measurement() {
	let (_, declare) = recorder();
	let intervals = Intervals::default();
	let mut video = intervals.join(Some(secs(2.0)), declare());
	video.report(Some(secs(1.0)));
	video.report(Some(secs(3.0)));
	assert_eq!(video.interval(), Some(secs(2.0)));
}

#[test]
#[tracing_test::traced_test]
fn a_published_interval_warns_once_for_a_late_longer_group() {
	let (_, declare) = recorder();
	let intervals = Intervals::default();
	intervals.declare(secs(2.0));
	let mut video = intervals.join(None, declare());
	video.report(Some(secs(3.0)));
	video.report(Some(secs(4.0)));
	logs_assert(|lines| {
		let warnings: Vec<_> = lines
			.iter()
			.filter(|line| line.contains("track's groups are longer than the declared join interval"))
			.collect();
		match warnings.as_slice() {
			[line] if line.contains("gop=3s") && line.contains("sync_interval=2s") => Ok(()),
			lines => Err(format!("expected one warning with both lengths, got {lines:?}")),
		}
	});
}
