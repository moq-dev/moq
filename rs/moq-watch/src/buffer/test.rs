use super::*;

fn frame(ms: u64, keyframe: bool) -> Frame {
	Frame::new(
		moq_net::Timestamp::from_millis(ms).unwrap(),
		bytes::Bytes::from_static(b"encoded"),
	)
	.with_keyframe(keyframe)
}

#[test]
fn eviction_keeps_only_decodable_media_inside_the_age_window() {
	let mut buffer = Buffer::default();
	let age = Duration::from_millis(100);
	buffer.push(frame(0, true), age);
	buffer.push(frame(50, false), age);
	buffer.push(frame(100, true), age);
	buffer.push(frame(150, false), age);
	assert_eq!(buffer.frames.front().unwrap().timestamp.as_millis().unwrap(), 100);
	assert_eq!(buffer.bytes, 14);
	buffer.pop();
	assert_eq!(buffer.bytes, 7);
	buffer.push(frame(260, false), age);
	buffer.push(frame(280, false), age);
	assert_eq!(buffer.frames.len(), 3, "no later keyframe to resume at");
	assert_eq!(buffer.push(frame(300, true), age), 3);
	assert_eq!(buffer.bytes, 7);
}

#[test]
fn eviction_drops_the_retained_keyframes_leading_pictures() {
	let mut buffer = Buffer::default();
	let age = Duration::from_millis(100);
	for (ms, keyframe) in [
		(0, true),
		(50, false),
		(100, true),
		(80, false),
		(90, false),
		(110, false),
	] {
		buffer.push(frame(ms, keyframe), age);
	}
	buffer.push(frame(95, false), age);
	let kept: Vec<_> = buffer.frames.iter().map(|f| f.timestamp.as_millis().unwrap()).collect();
	assert_eq!(kept, [100, 110], "80, 90 and 95 reference the evicted group");
	assert_eq!(buffer.bytes, 14);
	assert_eq!(buffer.oldest().unwrap().as_millis().unwrap(), 100);
	buffer.push(frame(200, true), age);
	buffer.push(frame(180, false), age);
	assert_eq!(buffer.frames.len(), 4, "a continuous group keeps its leading pictures");
}

#[test]
fn reordered_timestamps_keep_decode_order_and_the_newest_edge() {
	let mut buffer = Buffer::default();
	for (ms, keyframe) in [(0, true), (99, false), (33, false), (66, false)] {
		buffer.push(frame(ms, keyframe), Duration::from_millis(100));
	}
	assert_eq!(
		buffer
			.frames
			.iter()
			.map(|f| f.timestamp.as_millis().unwrap())
			.collect::<Vec<_>>(),
		[0, 99, 33, 66]
	);
	assert_eq!(buffer.edge.unwrap().as_millis().unwrap(), 99);
}
#[test]
fn age_expiry_finds_a_reordered_picture_behind_the_front() {
	let mut buffer = Buffer::default();
	let age = Duration::from_millis(100);
	for (ms, keyframe) in [(0, true), (99, false), (33, false)] {
		buffer.push(frame(ms, keyframe), age);
	}
	buffer.pop();
	buffer.push(frame(150, false), age);
	buffer.push(frame(160, true), age);
	assert_eq!(
		buffer.frames.len(),
		1,
		"the 33ms picture expired behind the 99ms reference"
	);
	assert_eq!(buffer.bytes, 7);
}

#[test]
fn shrinking_delay_preserves_references_until_the_decoder_catches_up() {
	let mut buffer = Buffer::default();
	let long = Duration::from_millis(400);
	let short = Duration::from_millis(100);
	for at in [0, 100, 200, 300] {
		buffer.push(frame(at, at == 0), long);
	}
	assert_eq!(buffer.push(frame(333, false), short), 0);
	for at in [0, 100, 200] {
		assert_eq!(buffer.pop().unwrap().timestamp.as_millis().unwrap(), at);
	}
	assert_eq!(buffer.push(frame(366, false), short), 0);
	assert_eq!(buffer.push(frame(433, true), short), 3);
	assert_eq!(buffer.oldest().unwrap().as_millis().unwrap(), 433);
}

#[test]
fn a_backlog_older_than_the_budget_resumes_at_its_newest_keyframe() {
	let mut buffer = Buffer::default();
	let age = Duration::from_millis(100);
	for (ms, keyframe) in [(0, true), (40, false), (50, true), (60, false)] {
		buffer.push(frame(ms, keyframe), age);
	}
	assert_eq!(buffer.push(frame(300, false), age), 2);
	assert_eq!(buffer.oldest().unwrap().as_millis().unwrap(), 50);
	assert_eq!(
		buffer.push(frame(340, false), age),
		0,
		"its group is all there is to play"
	);
	assert_eq!(buffer.frames.len(), 4);
}
