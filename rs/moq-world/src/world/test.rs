use super::*;
use kio::clock;

fn input(viewer: &str, sequence: u32, keys: &[&str], drag: [i32; 2]) -> Input {
	Input {
		viewer: viewer.into(),
		sequence,
		received: clock::now(),
		keys: keys.iter().collect(),
		drag,
	}
}

fn echoed(echoes: &[Echo]) -> Vec<(&str, u32)> {
	echoes
		.iter()
		.map(|echo| (echo.viewer.as_str(), echo.sequence))
		.collect()
}

/// Both viewers steer the one camera, and each is told its own sequence even when they match.
#[tokio::test(start_paused = true)]
async fn viewers_combine_and_are_reported_apart() {
	let mut world = World::default();
	let echoes = world.step(&[input("a", 1, &["KeyW"], [0; 2]), input("b", 1, &[], [30, 0])], 0.1);
	assert_eq!(echoed(&echoes), [("a", 1), ("b", 1)]);

	let mut expected = Camera::default();
	expected.turn(30.0, 0.0, 0.002);
	expected.walk(0.0, 1.0, 0.1);
	assert!(world.camera == expected);
}

#[tokio::test(start_paused = true)]
async fn opposite_drags_and_keys_cancel() {
	let mut world = World::default();
	let inputs = [input("a", 1, &["KeyW"], [0; 2]), input("b", 1, &["KeyS"], [0; 2])];
	assert_eq!(world.step(&inputs, 0.1), []);
	assert!(world.camera == Camera::default());
}

/// An input is reported on several frames, then no more, and one that moves nothing never is.
#[tokio::test(start_paused = true)]
async fn an_applied_input_is_reported_on_a_few_frames() {
	let mut world = World::default();
	let held = [input("a", 3, &["KeyW"], [0; 2])];
	for _ in 0..TIMING_FRAMES {
		assert_eq!(echoed(&world.step(&held, 0.1)), [("a", 3)]);
	}
	assert_eq!(world.step(&held, 0.1), []);

	assert_eq!(world.step(&[input("a", 4, &[], [0; 2])], 0.1), []);
	assert_eq!(world.marker(&held), Some(3), "the release changed no picture");
}

/// A viewer that left is forgotten, so its successor starts unmarked.
#[tokio::test(start_paused = true)]
async fn a_departed_viewer_is_not_reported() {
	let mut world = World::default();
	let inputs = [input("a", 9, &["KeyW"], [0; 2])];
	world.step(&inputs, 0.1);
	assert_eq!(world.step(&[], 0.1), []);
	assert_eq!(world.marker(&inputs), None);
}

#[tokio::test(start_paused = true)]
async fn the_marker_needs_a_lone_viewer() {
	let mut world = World::default();
	let one = [input("a", 7, &["KeyW"], [0; 2])];
	let two = [one[0].clone(), input("b", 7, &["KeyD"], [0; 2])];
	assert_eq!(world.marker(&one), None, "nothing was applied yet");
	world.step(&two, 0.1);
	assert_eq!(world.marker(&one), Some(7));
	assert_eq!(world.marker(&two), None);
	assert_eq!(world.marker(&[]), None);
}

/// The layout `demo/world/src/marker.ts` reads back.
#[test]
fn mark_frame_encodes_the_sequence_lowest_bit_first() {
	let sequence = 0x8000_0005;
	let mut pixels = vec![0x123456; scene::WIDTH * scene::HEIGHT];
	mark_frame(&mut pixels, sequence);
	let cell = |index: usize| pixels[(index / 17 * 6 + 3) * scene::WIDTH + index % 17 * 6 + 3];
	assert_eq!((cell(0), cell(1)), (0xffffff, 0));
	for bit in 0..32 {
		let expected = if sequence >> bit & 1 == 1 { 0xffffff } else { 0 };
		assert_eq!(cell(bit + 2), expected, "bit {bit}");
	}
	// Only the 102x12 corner is drawn over.
	assert_eq!(pixels[102], 0x123456);
	assert_eq!(pixels[12 * scene::WIDTH], 0x123456);
}
