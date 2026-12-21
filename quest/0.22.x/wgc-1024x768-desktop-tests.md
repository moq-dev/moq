# [S] Fix WGC cursor and odd-size color tests on 1024x768 Windows desktop

## Goal

Make `wgc_cursor_is_drawn_only_when_asked` and `wgc_window_color_survives_capture_encode_and_decode` pass reliably on the maintained 1024×768 Windows 11 GPU host while preserving real cursor-visibility, odd-edge cropping, and BT.601 + BT.709 color-matrix coverage.

Non-goals: weakening pixel, color, or odd-dimension assertions, skipping either test on 1024×768 desktops, or editing `quest/0.22.x/windows-gpu-tests.md` (owned by open PR #11806).

## Plan

Imported 2026-12-20 from [moq-dev/moq#12759](https://github.com/moq-dev/moq/issues/12759). Kept standalone from [windows-gpu-tests.md](/quest/0.22.x/windows-gpu-tests.md) because open [moq-dev/moq#11806](https://github.com/moq-dev/moq/pull/11806) owns and deletes that file.

Observed failures on Windows 11 with an RTX 5060 Ti driving a 1024×768 desktop (`cargo test -p moq-video --features capture,openh264,render --lib -- --ignored wgc_cursor_is wgc_window_color --test-threads=1`, failing in both parallel and serial runs):

- `wgc_cursor_is_drawn_only_when_asked` (`rs/moq-video/src/capture/wgc/native.rs:1060-1081`) counted 22,181 non-red pixels with both `Cursor::Drawn` and `Cursor::Hidden`, failing `assert!(off[0] > off[1] + 50)`.
- `wgc_window_color_survives_capture_encode_and_decode` (`rs/moq-video/src/capture/wgc/native.rs:1086-1144`) requests a `1281x801` test window (`native.rs:1088`) to exceed the 576-line BT.709 threshold (`rs/moq-video/src/color.rs:119-121`). On a 1024×768 desktop Windows clamps the window to `1030x781` visible bounds, so `TestWindow::odd` (`native.rs:854-869`) panics at `assert_eq!((visible.width % 2, visible.height % 2), (1, 1))` (`native.rs:863`) before capture starts.

Approach:

1. On the `windows` host, check whether the desktop has a visible cursor (`GetCursorInfo` / pointer state) when `wgc_cursor_is_drawn_only_when_asked` starts and ensure the test establishes a visible cursor over the `TestWindow` (or verify whether WGC cursor capture requires active cursor visibility on this desktop/session) so `Cursor::Drawn` draws the cursor and `Cursor::Hidden` omits it without relaxing `off[0] > off[1] + 50`.
2. In `wgc_window_color_survives_capture_encode_and_decode`, choose a BT.709 fixture size that fits within a 1024×768 desktop (accounting for DWM frame borders and taskbar work area) while remaining above 576 lines and keeping odd width and height (for example `801x601` or `961x641`), so `TestWindow::odd` succeeds without OS clamping and still exercises odd-edge cropping, BT.601 (`641x481`), BT.709, and Media Foundation + OpenH264 SPS color round-trip.
3. Verify `cargo test -p moq-video --features capture,openh264,render --lib -- --ignored wgc_cursor_is wgc_window_color --test-threads=1` and the full ignored `wgc_*` suite pass on the `windows` host.

Public API: none. Wire: none.

## Hosts

- windows - Windows 11 desktop at 1024×768 with WGC

## Closes

- [#12759](https://github.com/moq-dev/moq/issues/12759)

## Related

- [The Windows GPU tests run on a real GPU](/quest/0.22.x/windows-gpu-tests.md) - broader Windows GPU test pass on the same host (owned by #11806)
