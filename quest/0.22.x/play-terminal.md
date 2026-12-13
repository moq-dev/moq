# [M] Render video in the terminal in moq play

## Goal

`moq play` renders a MoQ broadcast's video directly inside a terminal or `tmux` pane when opted into via `--render <terminal|kitty|halfblock>`, using the Kitty graphics protocol where supported and falling back to truecolor Unicode half-blocks (`▀`) everywhere else, while reusing `moq play`'s existing decode, presentation sync, orientation selection, feedback reporting, and audio playback pipeline (`--audio off` works for headless/SSH sessions).

Non-goals: bidirectional call or room UI (`moq call`), interactive TUI controls beyond quitting (`q`, `Esc`, `Ctrl-C`), Sixel/ASCII/Braille renderers, tmux DCS passthrough hacks, automatic fallback from `--render window` when headless, or any wire or library (`moq-video`) public API changes.

## Plan

Settled decisions (2026-12-12, maintainer, `/quest-plan`):

- **Scope**: ✅ terminal video rendering inside `moq play` (rejected: two-way terminal video-call/room command, drop).
- **Protocol**: ✅ Kitty graphics protocol + truecolor Unicode half-block (`▀`) fallback (rejected: half-blocks only; multi-protocol with Sixel/ASCII/Braille).
- **Activation**: ✅ explicit opt-in only, keeping the native `winit`/`wgpu` window as the default (rejected: auto-selecting terminal when headless without a display server).
- **Cargo feature**: ✅ keep inside the existing `play` feature in `rs/moq-cli/Cargo.toml` (rejected: splitting out a separate `play-terminal` or `play-window` feature, since [Ship capture and playback](/quest/m3/cli-packaging.md) is already moving `play` into `default` features).
- **CLI flag**: ✅ `--render <window|terminal|kitty|halfblock>` defaulting to `window` (rejected: `--terminal` bool only; `--terminal` + `--terminal-protocol`).

### CLI surface (`rs/moq-cli/src/play/args.rs`, `rs/moq-cli/src/play/mod.rs`)

- Add `Render` (`#[derive(usage_rs::ValueEnum, Clone, Copy, Debug, Default, PartialEq, Eq)]`) with variants `Window` (default), `Terminal`, `Kitty`, and `Halfblock`, exposed on `play::Args` as `--render`.
- In `Args::validate()`: reject any non-`Window` `--render` value when `--video off` is set (which also covers `--metrics`), mirroring how `--video-codec` / `--video-name` conflict with `--video off`.
- In `play::run()`: keep `headless::run` for `--video off`, `window::run` for `Render::Window`, and dispatch `Render::Terminal | Render::Kitty | Render::Halfblock` to a new `terminal::run`.
- Fail loud at startup in `terminal::run` if stdout is not a TTY (`!std::io::stdout().is_terminal()`) rather than writing ANSI escape sequences into a pipe or file.

### Media pipeline integration (`rs/moq-cli/src/play/terminal.rs`, `rs/moq-cli/src/play/output.rs`)

- Implement `Output` for the terminal presenter with `Speaker = moq_audio::playback::Engine` (matching `window.rs` and `headless.rs`, so audio plays normally and `--audio off` disables it cleanly over SSH) and `render()` returning `moq_video::Output::Cpu` (the portable exit guaranteed to yield `Surface::I420` across every decoder backend, avoiding GPU-only surface download errors).
- Share the video presentation-schedule pop and `Screen` feedback-reporting state (`moq_mux::report::Received`, `VIDEO_EARLY_TOLERANCE`, `drained` notification, `Event::Ended`/`Finished`/`Failed`/`VideoReport`) with `window.rs` rather than duplicating drift-prone timing logic.
- Drive `Media`'s existing `viewport` watch channel (`Option<Orientation>`) from the terminal pane's aspect ratio (using pixel dimensions when reported by the terminal, otherwise `cols` vs `rows * 2` assuming ~1:2 character cells) and update it on terminal resize so portrait/landscape rendition selection tracks the pane shape.

### Terminal protocol selection and rendering (`rs/moq-cli/src/play/terminal.rs`)

- **Startup probe (`--render terminal`)**: when `$TMUX` is set, select half-blocks directly (plain `tmux` drops raw Kitty APC unless DCS-wrapped and `allow-passthrough` is enabled). Otherwise, while stdin and stdout are TTYs in raw mode, send a Kitty graphics query (`\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\`) followed immediately by a Primary Device Attributes sentinel (`\x1b[c`) so non-Kitty terminals terminate the wait on the DA1 reply instead of idling; bound the wait with a short timeout (e.g. 100 ms) and drain the probe reply before drawing. Use Kitty graphics if the `OK` response arrives, otherwise fall back to half-blocks. `--render kitty` and `--render halfblock` skip probing and pin that backend directly.
- **Resize and aspect fit**: reuse `play::layout::fit` to letterbox/pillarbox decoded frames into the pane without stretching. Scale frames down with `Frame::resize(..., &resize::Config { output: Output::Cpu, .. })` before `Surface::to_rgba(&convert::Config::default())` so YUV-to-RGBA conversion runs on the small target picture rather than full decoded resolution (rounding to even pixels as I420 requires, then trimming 1 column if the pane width is odd).
- **Half-block renderer**: encode 2 vertical RGB pixels per cell with `▀` (`\x1b[38;2;R;G;Bm\x1b[48;2;R;G;Bm▀`), diff against the previous cell grid to emit only changed runs (and skip redundant SGR codes when consecutive cells share fg/bg), and wrap each frame in Synchronized Output (`\x1b[?2026h` ... `\x1b[?2026l`). Reset the previous grid on resize or cleared frames.
- **Kitty graphics renderer**: transmit tightly packed RGB24 (`f=24`, base64-encoded via the existing `base64` dependency in 4096-byte chunks) at the pane's pixel size (from `TIOCGWINSZ` `ws_xpixel`/`ws_ypixel` when non-zero, capped so 4K panes do not saturate TTY bandwidth, or derived from cell size otherwise), replacing a fixed image ID in place (`a=T,i=1,q=2,...`) inside Synchronized Output so frames update flicker-free without scrolling or accumulating memory in the terminal. Delete the image placement (`\x1b_Ga=d,d=i,i=1,q=2\x1b\\`) on exit and resize.
- **Terminal lifecycle and input**: enter the alternate screen (`\x1b[?1049h`), hide the cursor (`\x1b[?25l`), enable raw mode (so keystrokes and probe replies never echo over frames), and guard restoration with an RAII drop guard that unconditionally deletes any Kitty image, shows the cursor, leaves the alternate screen, and restores terminal mode on normal exit, `q`/`Esc`/`Ctrl-C`, stream end, or error. Watch `SIGWINCH` on Unix (and poll `terminal_size` on Windows) so pane resizes (`ctrl-b %`) redraw cleanly. Keep the implementation cross-platform (`just rs cross-lint-changed` covers macOS and Windows) without adding heavy TUI or image-decoding crates.

### Docs and verification

- Document `--render <window|terminal|kitty|halfblock>` in `doc/bin/cli.md`, and add the user-facing feature try-and-promote follow-up quest per `quest guide` when landing.
- Unit tests:
  - CLI validation tests in `rs/moq-cli/src/play/args.rs` covering `--render` parsing, default (`window`), and conflicts with `--video off` / `--metrics`.
  - Virtual-terminal tests using the existing `vt100` dev-dependency verifying half-block color/pixel placement, letterboxing, incremental cell diffing across consecutive frames, full redraw on resize, and clean alternate-screen/cursor restoration on drop.
  - Protocol parser/encoder tests verifying Kitty probe response parsing (Kitty `OK` + DA1, DA1-only non-Kitty, timeout fallback, `$TMUX` bypass) and Kitty graphics chunking/framing (`f=24`, `m=1`/`m=0`, replacement ID, cleanup sequence).
  - Deterministic end-to-end test driving `terminal` presentation against a synthetic `moq_video::Frame` queue and `Presentation` clock (mocked time), verifying frame pacing, late-frame drops, `drained` wakeups, and `VideoReport` shown/stall accounting without requiring a real TTY.

Public API: additive CLI flag `--render <window|terminal|kitty|halfblock>` on `moq play` (default `window`). Wire: none.

## Related

- [Render the first video frame immediately in moq play while the jitter buffer fills](/quest/0.22.x/play-first-frame-poster.md) - shared presentation schedule and `Screen` first-frame behavior apply to terminal playback too
- [Ship capture and playback](/quest/m3/cli-packaging.md) - moves `play` (including terminal rendering) into `moq-cli`'s default features
- [moq play plays compose.json compositions](/quest/m3/layers/play.md) - future composited playback on `moq play`
