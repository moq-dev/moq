use super::*;
use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_EX_NOACTIVATE, WS_POPUP};
use windows::core::w;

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
