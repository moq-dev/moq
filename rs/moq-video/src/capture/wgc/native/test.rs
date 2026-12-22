use super::*;
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_POPUP};
use windows::core::w;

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

#[test]
fn picker_distinguishes_tool_and_shell_windows_from_app_windows() {
	// SAFETY: these windows use a system class and belong to this thread.
	// Destroy both before checking the result, even if the filter is wrong.
	unsafe {
		let create = |style| {
			CreateWindowExW(
				style,
				w!("STATIC"),
				w!("capture picker test"),
				WS_POPUP,
				0,
				0,
				32,
				32,
				None,
				None,
				None,
				None,
			)
			.unwrap()
		};
		let normal = create(WS_EX_NOACTIVATE);
		let tool = create(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW);
		let included = (shell_or_tool(normal), shell_or_tool(tool));
		DestroyWindow(tool).unwrap();
		DestroyWindow(normal).unwrap();
		assert_eq!(included, (false, true));
		if !GetShellWindow().0.is_null() {
			assert!(shell_or_tool(GetShellWindow()));
		}
	}
}
