use super::*;

pub(crate) fn args(flags: &[&str]) -> TestsrcArgs {
	let mut argv = vec!["moq", "--connect", "http://localhost", "import", "testsrc"];
	argv.extend_from_slice(flags);
	let cli = crate::args::Invocation::try_parse_from(argv).unwrap();
	cli.validate().unwrap();
	let crate::args::Command::Import(import) = cli.stages.into_iter().next().unwrap() else {
		panic!("expected import");
	};
	let crate::args::ImportSource::Testsrc(args) = import.source else {
		panic!("expected testsrc");
	};
	args
}

/// 2025-06-01T12:34:56.789Z, as the clock writes it below.
fn noon() -> Wall {
	Wall::from_unix_secs(1_748_781_296) + Duration::from_millis(789)
}

fn slot(index: u64, elapsed: Duration, wall: Wall) -> Slot {
	Slot {
		index,
		elapsed,
		timestamp: moq_net::Timestamp::ZERO,
		wall,
	}
}

/// Read `line` back from a luma plane by sampling the middle of every dot, or `None` where a
/// glyph is not one the pattern writes. Only the line's length and place are used.
fn read(luma: &[u8], size: moq_video::Size, line: &Line) -> Option<String> {
	let width = size.width as usize;
	(0..line.text.len())
		.map(|at| {
			let rows: [u8; GLYPH.1] = std::array::from_fn(|row| {
				(0..GLYPH.0).fold(0, |bits, column| {
					let x = line.left(size) + (at * ADVANCE + column) * line.dot + line.dot / 2;
					let y = line.top + row * line.dot + line.dot / 2;
					bits << 1 | u8::from(luma[y * width + x] >= 128)
				})
			});
			"0123456789:.FRAME ".chars().find(|&char| glyph(char) == rows)
		})
		.collect()
}

/// The clock and frame index a decoded picture shows, or `None` if either is unreadable.
pub(crate) fn shown(picture: &[u8], size: moq_video::Size) -> Option<(Duration, u64)> {
	let lines = lines(size, clock(Wall::UNIX_EPOCH), counter(0));
	let clock = read(picture, size, &lines[0])?;
	let index = read(picture, size, &lines[1])?;
	let part = |range: std::ops::Range<usize>| clock[range].parse::<u64>().ok();
	let millis = ((part(0..2)? * 60 + part(3..5)?) * 60 + part(6..8)?) * 1000 + part(9..12)?;
	Some((
		Duration::from_millis(millis),
		index.strip_prefix("FRAME ")?.parse().ok()?,
	))
}

#[test]
fn the_picture_shows_its_time_and_index() {
	for flags in [
		[].as_slice(),
		&["--width", "320", "--height", "180"],
		&["--width", "360", "--height", "640"],
		&["--width", "80", "--height", "80"],
	] {
		let source = Pictures::new(&args(flags)).unwrap();
		let picture = source
			.next(slot(1234, Duration::from_secs(41), noon()))
			.unwrap()
			.unwrap();
		let time = Duration::from_millis((12 * 3600 + 34 * 60 + 56) * 1000 + 789);
		assert_eq!(shown(picture.data(), source.size()), Some((time, 1234)), "{flags:?}");
	}
}

/// Any even size draws, too small for text or with a counter wider than the picture.
#[test]
fn every_size_draws() {
	for (width, height) in [(2, 2), (2, 1080), (1080, 2), (78, 78), (80, 28), (80, 30), (4096, 16)] {
		let (width, height) = (width.to_string(), height.to_string());
		let source = Pictures::new(&args(&["--width", &width, "--height", &height])).unwrap();
		for index in [0, u64::MAX] {
			source.next(slot(index, Duration::MAX, noon())).unwrap().unwrap();
		}
	}
}

/// The bars match the color space a player infers for the size, and scroll with time.
#[test]
fn the_bars_are_colored_and_move() {
	// The left edge starts on white, so the picture an eighth of a turn later starts on yellow.
	let yellow = |flags: &[&str]| {
		let source = Pictures::new(&args(flags)).unwrap();
		let pixels = source.size().pixels() as usize;
		let first = source.next(slot(0, Duration::ZERO, noon())).unwrap().unwrap();
		assert_eq!(
			[first.data()[0], first.data()[pixels], first.data()[pixels * 5 / 4]],
			[180, 128, 128]
		);
		let later = source.next(slot(1, SCROLL / 8, noon())).unwrap().unwrap();
		[later.data()[0], later.data()[pixels], later.data()[pixels * 5 / 4]]
	};
	// 75% yellow in each space, from ITU-R BT.601 and BT.709.
	assert_eq!(yellow(&["--width", "640", "--height", "480"]), [162, 44, 142]);
	assert_eq!(yellow(&[]), [168, 44, 136]);
}

#[test]
fn the_beep_starts_each_second_at_its_pitch() {
	let tone = Tone::new(&args(&[]));
	// Starting 40 ms before a second, so the beep begins 1920 samples in.
	let wall = Wall::from_unix_secs(1_748_781_296) - Duration::from_millis(40);
	let rate = wav::SAMPLE_RATE as usize;
	let mut samples = Vec::new();
	for index in (0..rate as u64).step_by(960) {
		let elapsed = Duration::from_nanos(index * 1_000_000_000 / rate as u64);
		let block = tone.next(slot(index, elapsed, wall + elapsed), 960).unwrap();
		samples.extend(block.as_chunks().0.iter().map(|&sample| f32::from_le_bytes(sample)));
	}
	assert_eq!(samples.len(), rate);
	let beep = 1920..1920 + BEEP as usize;
	assert!(
		samples[..beep.start]
			.iter()
			.chain(&samples[beep.end..])
			.all(|&sample| sample == 0.0)
	);
	let sounding = &samples[beep];
	let peak = sounding.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
	assert!((LEVEL * 0.99..=LEVEL).contains(&peak), "{peak}");
	// 440 Hz for a tenth of a second rises through zero 44 times, the first at its start.
	let rises = sounding
		.windows(2)
		.filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
		.count();
	assert_eq!(rises, 44);
	// Neither end clicks.
	let step = sounding
		.windows(2)
		.fold(0.0f32, |step, pair| step.max((pair[1] - pair[0]).abs()));
	assert!(
		step < 0.02 && sounding[0] == 0.0 && sounding[sounding.len() - 1].abs() < 0.02,
		"{step}"
	);
}

#[test]
fn a_duration_ends_both_media() {
	let args = args(&["--duration", "110ms", "--width", "16", "--height", "16", "--fps", "10"]);
	let source = Pictures::new(&args).unwrap();
	assert!(
		source
			.next(slot(1, Duration::from_millis(100), noon()))
			.unwrap()
			.is_some()
	);
	assert!(
		source
			.next(slot(2, Duration::from_millis(200), noon()))
			.unwrap()
			.is_none()
	);

	let tone = Tone::new(&args);
	let len = |index| {
		tone.next(slot(index, Duration::ZERO, noon()), 960)
			.map(|block| block.len() / 4)
	};
	// 110 ms is five blocks and a half.
	assert_eq!([len(4800), len(5280)], [Some(480), None]);
}
