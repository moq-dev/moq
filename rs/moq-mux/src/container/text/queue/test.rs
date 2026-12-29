use super::*;
use moq_net::Timestamp;

fn cue(start: Timestamp, text: &str) -> Cue {
	Cue::new(start, start, text)
}

fn drain(queue: &mut Queue) -> Vec<String> {
	std::iter::from_fn(|| queue.pop()).map(|cue| cue.text).collect()
}

#[test]
fn cues_come_out_in_start_then_arrival_order() {
	let mut queue = Queue::default();
	for (ms, text) in [(3000, "d"), (1000, "a"), (2000, "b"), (2000, "c")] {
		queue.push(cue(Timestamp::from_millis(ms).unwrap(), text)).unwrap();
	}
	assert_eq!(queue.first().unwrap().text, "a");
	assert_eq!(drain(&mut queue), ["a", "b", "c", "d"]);
	assert_eq!(queue.bytes, 0);
}

/// A start past what microseconds hold is refused rather than queued at zero.
#[test]
fn a_start_that_does_not_fit_is_refused() {
	let mut queue = Queue::default();
	let far = Timestamp::from_secs((1 << 61) - 1).unwrap();
	assert!(matches!(queue.push(cue(far, "far")), Err(Error::Overflow)));
	let unscaled = Timestamp::unscaled(1);
	assert!(matches!(queue.push(cue(unscaled, "key")), Err(Error::Overflow)));
	assert!(queue.first().is_none());
}

/// The bound counts bytes, a cue's fixed size among them, and frees them as cues leave.
#[test]
fn held_bytes_are_bounded() {
	let mut queue = Queue::default();
	let start = Timestamp::ZERO;
	let large = "a".repeat(Queue::MAX_BYTES / 2);
	queue.push(cue(start, &large)).unwrap();
	assert!(matches!(queue.push(cue(start, &large)), Err(Error::TooManyCues)));
	queue.pop().unwrap();
	queue.push(cue(start, &large)).unwrap();
	queue.pop().unwrap();

	let mut held = 0;
	while queue.push(cue(start, "")).is_ok() {
		held += 1;
	}
	assert!(held <= Queue::MAX_BYTES / std::mem::size_of::<Cue>());
	assert_eq!(drain(&mut queue).len(), held);
	assert_eq!(queue.bytes, 0);
}
