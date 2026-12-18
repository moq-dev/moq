# [S] Handle transitional resize on Windows WGC minimize/restore

## Goal

Restoring a minimized or hidden window under Windows WGC capture resumes reliably without spurious resize-induced stream termination.

Non-goals: disabling `wgc_window_minimize_or_hide_pauses_and_restore_resumes`, adding test retries, or swallowing genuine user window resizes (`wgc_window_resize_ends_for_reopen_at_the_new_size` must keep ending cleanly for reopen).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12371](https://github.com/moq-dev/moq/issues/12371)): ✅ investigate on `windows` host by logging the reported content size on restore and isolating parallel desktop `TestWindow`s; handle transitional restore sizes in WGC capture if real, otherwise fix test isolation (rejected: Close until reproduced).

Observed failure on Windows 11 (1 of 15 runs of `cargo test -p moq-video --features capture,openh264,render --lib -- --include-ignored`): `capture::wgc::native::tests::wgc_window_minimize_or_hide_pauses_and_restore_resumes` (`rs/moq-video/src/capture/wgc/native.rs:952-984`) logged `WGC source resized; ending capture for reopen` after `SW_RESTORE`/`SW_SHOW` and panicked at line 979 (`showing the window must resume the stream`).

Approach:
- On the `windows` host, log the opened size alongside the reported `ContentSize` (and window rect / minimized state) when `WGC source resized; ending capture for reopen` triggers in `rs/moq-video/src/capture/wgc/native.rs`, and run repeated iterations both in parallel (`cargo test -- --include-ignored`) and isolated (`--test-threads=1` / `nextest`) to determine whether Windows WGC itself emits a transient frame size during `SW_RESTORE` (e.g. a minimized/iconified or animating frame size) or whether parallel `TestWindow`s on the shared desktop interfere with each other.
- If WGC emits a real transitional restore size: handle it cleanly in `rs/moq-video/src/capture/wgc/native.rs` (skipping or confirming transitional restore sizes without breaking real resize detection in `wgc_window_resize_ends_for_reopen_at_the_new_size`) and add unit/desktop verification.
- If caused purely by parallel desktop `TestWindow` interference: isolate the desktop WGC tests (for example serializing desktop window tests via a mutex or dedicated positions/styles) and verify repeated `cargo test -p moq-video --features capture,openh264,render --lib -- --include-ignored` runs pass cleanly.

Public API: none. Wire: none.

## Hosts

- windows - requires a Windows desktop to run ignored WGC capture tests

## Closes

- [#12371](https://github.com/moq-dev/moq/issues/12371)
