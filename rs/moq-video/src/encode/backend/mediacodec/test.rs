use super::*;
use kio::clock::{Deadlines, Instant};

#[test]
fn input_wait_expires_with_a_frozen_caller_clock() {
	let config = Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap());
	let format = encoder_format(&config, MIME_H264).unwrap();
	let codec = start(Codec::H264, &format).unwrap();

	// Hold every slot so the native dequeue has to wait. Bound the test even
	// if the caller's frozen clock makes the poll sequence infinite.
	let mut held = Vec::new();
	let deadlines = Deadlines::new(Instant::ZERO);
	let start = Instant::now();
	let entered = deadlines.enter();
	for (attempt, timeout) in input_polls().enumerate() {
		assert!(attempt < 200, "the native input wait never expired");
		if let DequeuedInputBufferResult::Buffer(buffer) = codec.dequeue_input_buffer(timeout).unwrap() {
			held.push(buffer);
		}
	}
	drop(entered);
	assert!(start.elapsed() >= INPUT_TIMEOUT);
	assert!(!held.is_empty());
}
