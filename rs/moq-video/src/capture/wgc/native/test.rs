use super::*;

#[test]
fn restored_window_cancels_a_stale_minimized_frame_at_the_resize_deadline() {
	let opened = Size::new(627, 474);
	let mut settle = Settle::new(opened);
	let now = Instant::now();
	assert_eq!(settle.observe(&Size::new(146, 28), now), Settled::Waiting);
	let deadline = settle.deadline().unwrap();
	let restored = windows::Graphics::SizeInt32 {
		Width: 627,
		Height: 474,
	};
	assert!(!window_resized(&mut settle, restored, deadline));
	assert_eq!(settle.deadline(), None);
	assert_eq!(settle.observe(&opened, deadline), Settled::Open);
}
