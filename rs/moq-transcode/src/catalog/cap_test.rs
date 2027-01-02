//! Smaller rungs under a source cheaper than they are configured.

use proptest::prelude::*;

use super::*;

/// A rung's short side and bitrate.
type Priced = (u32, u64);

/// What a player spends `budget` on, out of `rungs` and the source beside them: `@moq/watch` takes
/// the largest picture it funds, and `moq-watch` the highest bitrate. The source is `None`.
fn picks(source: Priced, rungs: &[Priced], budget: u64) -> [Option<Priced>; 2] {
	let funded = || {
		std::iter::once((None, source))
			.chain(rungs.iter().map(|rung| (Some(*rung), *rung)))
			.filter(|(_, (_, bitrate))| *bitrate <= budget)
	};
	let largest = funded().max_by_key(|(_, rung)| *rung);
	let highest = funded().max_by_key(|(_, (side, bitrate))| (*bitrate, *side));
	[largest, highest].map(|pick| pick.and_then(|(rung, _)| rung))
}

/// What a ladder of smaller rungs owes its source: every one cheaper, each costing more than the
/// next smaller, and none picked by a player that could afford the source.
fn sound(source: Priced, rungs: &[Priced]) -> Result<(), String> {
	if let Some(rung) = rungs.iter().find(|(_, bitrate)| *bitrate >= source.1) {
		return Err(format!("{rung:?} costs as much as the source"));
	}
	if let Some(pair) = rungs
		.windows(2)
		.find(|pair| pair[0].0 >= pair[1].0 || pair[0].1 >= pair[1].1)
	{
		return Err(format!("{pair:?} out of order"));
	}
	// Selection changes only where a budget reaches a bitrate.
	for budget in rungs.iter().map(|(_, bitrate)| *bitrate).chain([source.1, u64::MAX]) {
		if budget >= source.1 && picks(source, rungs, budget) != [None; 2] {
			return Err(format!("picked over the source at {budget}"));
		}
	}
	Ok(())
}

/// The ladder as it was before the cap, and as it would be without one.
fn uncapped(ladder: &Ladder, source: &VideoConfig, undercuts: bool) -> Vec<Priced> {
	let (side, bitrate) = priced(source);
	ladder
		.rungs()
		.iter()
		.filter(|rung| rung.short_side < side && (!undercuts || rung.bitrate.as_bps() < bitrate))
		.map(|rung| (rung.short_side, rung.bitrate.as_bps()))
		.collect()
}

fn priced(source: &VideoConfig) -> Priced {
	let side = source.coded_width.unwrap().min(source.coded_height.unwrap());
	(side, source.bitrate.unwrap())
}

/// A still camera's 720p at 220 kbps keeps every smaller picture, each cheaper than it. Dropping
/// the rungs that don't undercut it loses the 360p a grid asks for, and keeping them as configured
/// has a viewer on a 500 kbps link spend it on a smaller picture.
#[test]
fn a_cheap_source_keeps_cheaper_smaller_rungs() {
	let ladder = Ladder::default();
	let input = source(1280, 720, Some(220_000));
	let rungs = rates(&resolve(&ladder, &input));
	assert_eq!(rungs, [(240, 59_323), (360, 123_046), (480, 196_608)]);
	sound(priced(&input), &rungs).unwrap();

	assert!(uncapped(&ladder, &input, true).is_empty());
	let configured = uncapped(&ladder, &input, false);
	assert_eq!(configured.len(), 3);
	sound(priced(&input), &configured).unwrap_err();
	// A link that funds the 240p rung as configured, and the source several times over.
	let budget = configured[0].1;
	assert_eq!(picks(priced(&input), &configured, budget)[1], Some(configured[0]));
	assert_eq!(picks(priced(&input), &rungs, budget), [None; 2]);
}

/// A source costing more than every smaller rung leaves them as configured.
#[test]
fn a_dearer_source_leaves_the_ladder_as_configured() {
	let ladder = self::ladder([rung(360, 600_000), rung(720, 3_500_000)]);
	let configured = [(360, 600_000), (720, 3_500_000)];
	assert_eq!(
		rates(&resolve(&ladder, &source(1920, 1080, Some(3_500_001)))),
		configured
	);
	assert_eq!(rates(&resolve(&ladder, &source(1920, 1080, None))), configured);
	let capped = rates(&resolve(&ladder, &source(1920, 1080, Some(3_500_000))));
	assert_eq!(capped, [(360, 539_267), (720, 3_145_728)]);
}

/// A rung left too little to encode is dropped, and so is one rounded onto the rung below it.
#[test]
fn a_collapsed_rung_is_dropped() {
	let ladder = Ladder::default();
	for bitrate in [0, 1, 2, 1_000] {
		assert!(
			resolve(&ladder, &source(1920, 1080, Some(bitrate))).is_empty(),
			"{bitrate}"
		);
	}
	let ladder = self::ladder([rung(240, 1_000_000), rung(360, 1_000_001), rung(480, 2_000_000)]);
	let rungs = resolve(&ladder, &source(1280, 720, Some(500_000)));
	assert_eq!(rates(&rungs), [(240, 196_608), (480, 393_216)]);
}

/// A fallback serves players that can't play the source, in a tier below it, so it keeps its
/// configured bitrate while the rungs beside the source are capped.
#[test]
fn a_fallback_is_not_capped() {
	use moq_video::encode::Codec::{H264, H265};
	let ladder = self::ladder([
		target(360, 600_000, Some(H264), None),
		target(480, 700_000, Some(H265), None),
	]);
	let mut input = hevc(1280, 720);
	input.bitrate = Some(220_000);
	let rungs = fallbacks(&ladder, &input);
	// Capping moved the 480p below the 360p, and the plan stays ascending.
	assert_eq!(rates(&rungs), [(480, 196_608), (360, 600_000)]);
	assert_eq!(named(&rungs), [("video/480p-h265", false), ("video/360p", true)]);
	assert_eq!(rates(&resolve(&ladder, &input)), [(360, 196_608), (480, 196_608)]);
}

#[test]
fn a_costly_codec_does_not_cap_a_cheaper_one() {
	use moq_video::encode::Codec::{H264, H265};
	let ladder = ladder([
		target(360, 100_000, Some(H264), None),
		target(480, 2_000_000, Some(H265), None),
	]);
	let rungs = resolve(&ladder, &source(1280, 720, Some(220_000)));
	assert_eq!(rates(&rungs), [(360, 100_000), (480, 196_608)]);
}

#[test]
fn a_resolution_drop_preserves_the_scale_of_surviving_rungs() {
	let ladder = ladder([rung(360, 600_000), rung(720, 3_500_000)]);
	let before = resolve(&ladder, &source(1920, 1080, Some(1_000_000)));
	assert_eq!(before.len(), 2);
	// Both inputs stay HD so the inferred colour space stays the same.
	let resized = source(1280, 720, Some(1_100_000));
	let after = resolve_configured(&ladder, Deinterlace::Auto, false, "video", &resized, &held(&before)).unwrap();
	assert_eq!(after.len(), 1);
	let survivor = after[0].1.as_ref().unwrap();
	assert_eq!(survivor.bitrate, before[0].bitrate);
	assert!(survivor.same_shape(&before[0]));
}

#[test]
fn an_equal_size_rung_retires_when_its_source_becomes_cheaper() {
	let ladder = ladder([rung(720, 600_000)]);
	let mut input = source(1280, 720, Some(600_001));
	let serving = resolve(&ladder, &input).remove(0);
	input.bitrate = Some(599_999);
	let keeps = |mode, source: &VideoConfig| holds(&ladder, mode, &serving, source, &Context::default());
	assert!(!keeps(Deinterlace::Auto, &input));
	input.interlaced = true;
	assert!(keeps(Deinterlace::Auto, &input));
	assert!(!keeps(Deinterlace::Off, &input));
}

#[test]
fn resizing_to_a_progressive_replacement_keeps_the_serving_rung() {
	let ladder = ladder([rung(720, 600_000)]);
	let mode = Deinterlace::Always;
	let before = resolve_rungs(&ladder, mode, "video", &source(1920, 1080, Some(800_000))).unwrap();
	let resized = source(1280, 720, Some(500_000));
	let after = resolve_rungs(&ladder, mode, "video", &resized).unwrap();
	assert!(before[0].same_shape(&after[0]));
	assert!(holds(&ladder, mode, &before[0], &resized, &Context::default()));
}

/// The ceiling a source's drift leaves in place, and where it moves.
#[test]
fn a_ceiling_holds_until_the_source_leaves_it() {
	let cap = |source: u64, held: Option<u64>| {
		Cap::new(
			source,
			4_000_000,
			held.map(|ceiling| Cap {
				top: 4_000_000,
				ceiling,
			}),
		)
		.map(|cap| cap.ceiling)
	};
	assert_eq!(cap(220_000, None), Some(196_608));
	assert_eq!(cap(196_609, None), Some(196_608));
	assert_eq!(cap(196_608, None), Some(131_072));
	// Once below the step, drifting back over it changes nothing.
	assert_eq!(cap(196_609, Some(131_072)), Some(131_072));
	assert_eq!(cap(262_144, Some(131_072)), Some(131_072));
	assert_eq!(cap(262_145, Some(131_072)), Some(262_144));
	// A source back over the ladder by a little is still capped, and by a lot is not.
	assert_eq!(cap(4_000_001, None), None);
	assert_eq!(cap(4_000_001, Some(3_145_728)), Some(3_145_728));
	assert_eq!(cap(6_291_457, Some(3_145_728)), None);
	let held = Cap::new(
		220_000,
		4_000_000,
		Some(Cap {
			top: 3_000_000,
			ceiling: 196_608,
		}),
	)
	.unwrap();
	assert_eq!(held.ceiling, 196_608);
	assert_eq!(held.top, 4_000_000);
}

/// A serving rung ends with the snapshot its source falls to its bitrate in, even if no replacement
/// resolves. A same-size rung must also undercut the source unless it deinterlaces or is a fallback.
#[test]
fn a_rung_ends_once_its_source_costs_no_more() {
	let ladder = Ladder::default();
	let at = |rung: &Resolved, side: u32, bitrate| {
		holds(
			&ladder,
			Deinterlace::Auto,
			rung,
			&source(side * 16 / 9, side, bitrate),
			&Context::default(),
		)
	};
	let rung = resolved(360);
	assert!(at(&rung, 720, Some(600_001)));
	assert!(!at(&rung, 720, Some(600_000)));
	assert!(at(&rung, 720, None));
	assert!(!at(&rung, 360, Some(600_000)));
	let fallback = Resolved { fallback: true, ..rung };
	assert!(at(&fallback, 720, Some(600_000)));
}

fn ladders() -> impl Strategy<Value = Ladder> {
	prop::collection::vec((1..600u32, 1..3_000_000u64), 1..8).prop_map(|steps| {
		let (mut side, mut bitrate) = (0, 0);
		ladder(steps.into_iter().map(|(up, more)| {
			side += up * 2;
			bitrate += more;
			rung(side, bitrate)
		}))
	})
}

/// Over any ladder, source and published ceiling, smaller rungs are [`sound`] and cost no more than
/// configured. With no ceiling to hold, ones that all undercut the source stay as configured.
#[test]
fn smaller_rungs_always_undercut_the_source() {
	let caught = std::cell::Cell::new(0);
	proptest!(|(
		ladder in ladders(),
		width in 16..4_000u32,
		height in 16..4_000u32,
		bitrate in prop_oneof![0..2_000_000u64, 0..20_000_000u64, any::<u64>()],
		held in prop::option::of(0..20_000_000u64),
	)| {
		let input = source(width, height, Some(bitrate));
		let (side, _) = priced(&input);
		let held_map = held.map(|ceiling| (moq_video::encode::Codec::H264, Cap { top: 4_000_000, ceiling })).into_iter().collect();
		let resolved: Vec<_> = resolve_configured(&ladder, Deinterlace::Auto, false, "video", &input, &held_map)
			.unwrap()
			.into_iter()
			.map(|(configured, rung)| (configured.bitrate, rung.unwrap()))
			.collect();
		prop_assert!(resolved.iter().all(|(configured, rung)| rung.bitrate <= *configured));
		let rungs: Vec<_> = resolved.into_iter().map(|(_, rung)| rung).filter(|rung| rung.short_side < side).collect();
		prop_assert_eq!(sound((side, bitrate), &rates(&rungs)), Ok(()));
		// The ladder without a cap, as the control: what the oracle has to catch.
		let configured = uncapped(&ladder, &input, false);
		match sound((side, bitrate), &configured) {
			Ok(()) if held.is_none() => prop_assert_eq!(rates(&rungs), configured),
			Ok(()) => {}
			Err(_) => caught.set(caught.get() + 1),
		}
	});
	assert!(caught.get() > 0, "no case needed the cap");
}

/// Resolving under the ceiling already published, as a serving ladder does, a source drifting
/// within a few percent of any bitrate moves its rungs at most once.
#[test]
fn drift_moves_the_ladder_at_most_once() {
	let moved = std::cell::Cell::new(0);
	proptest!(|(bitrate in 100_000..5_000_000u64, drift in prop::collection::vec(950..1_050u64, 2..20))| {
		let ladder = Ladder::default();
		let step = |held: HashMap<moq_video::encode::Codec, Cap>, permille| {
			let input = source(1920, 1080, Some(bitrate * permille / 1_000));
			let rungs = resolve_configured(&ladder, Deinterlace::Auto, false, "video", &input, &held).unwrap();
			rungs.into_iter().map(|(_, rung)| rung.unwrap()).collect::<Vec<_>>()
		};
		let run = |carry: bool| {
			let mut moves = 0;
			let mut last: Option<Vec<Resolved>> = None;
			for permille in &drift {
				let held = held(last.iter().filter(|_| carry).flatten());
				let next = step(held, *permille);
				moves += usize::from(last.is_some_and(|last| last != next));
				last = Some(next);
			}
			moves
		};
		prop_assert!(run(true) <= 1);
		moved.set(moved.get().max(run(false)));
	});
	// The control: the steps alone flap.
	assert!(moved.get() > 1, "no drift crossed a step twice");
}
