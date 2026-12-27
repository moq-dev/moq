# [M] Enable default play-terminal and built-in moq import testsrc in moq-cli

## Goal

Make the prebuilt `moq` binary (`curl -fsSL https://moq.sh | sh` and default `cargo install moq-cli`) deliver a zero-dependency 5-second local or remote demo without FFmpeg, local media files, or system GUI/audio libraries: play live video straight in the terminal (`moq ... play --render terminal`) and publish a built-in synthetic timecode test stream (`moq ... import testsrc`).

Non-goals: enabling full windowed `wgpu`/`winit`/`cpal` `play`, `capture`, or `transcode` in `default` (those stay owned by [cli-packaging](/quest/parked/cli-packaging.md) behind ALSA/PipeWire runtime loading), or changing any existing CLI flag behavior.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ split terminal playback (`play-terminal`) into `moq-cli`'s `default` features and add built-in `moq import testsrc` so `curl -fsSL https://moq.sh | sh` works immediately with zero external dependencies, folding cleanly into `cli-packaging.md` once ALSA/PipeWire runtime loading lands (rejected: `testsrc`-only; deferring all CLI demo features to `cli-packaging.md`).

Decided 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ restore this quest in `0.22.x` after `#14540` deleted `quest/0.22.x/adoption/`, while tracking flagship examples in `moq-dev/demos` and head-to-head LL-HLS/QMux protocol benchmarks in [moq-dev/bench#228](https://github.com/moq-dev/bench/issues/228) (rejected: keeping all adoption work outside `moq-dev/moq`; restoring `flagship-examples` in-repo).

Steps:

1. **Split `play-terminal` out of `play` in `rs/moq-cli/Cargo.toml`**:
   - Add a `play-terminal` feature (enabled in `default`) that compiles `rs/moq-cli/src/play/terminal.rs` using already-linked pure-Rust `kodecs-h264` decoding and `moq-watch` (with `windows` console APIs on Windows), keeping `wgpu`, `winit`, `pollster`, `moq-video/render`, `moq-audio/playback`, and `moq-watch/speaker` behind `play`.
   - In `rs/moq-cli/src/play/mod.rs` and `terminal.rs`, allow `--render terminal|kitty|halfblock` without the `play` feature, including in the `Args::supported()` guard in `args.rs` that `main.rs` checks before dialing (disabling speaker output cleanly unless `play` is compiled in, and keeping a clear error if `--render window` is requested without `play`).
   - Add unit/integration tests verifying default-feature builds run `play --render halfblock` against an in-process broadcast, through the CLI entry point with a pseudo-terminal on stdout.
2. **Add `moq import testsrc` in `rs/moq-cli`**:
   - Add a lightweight synthetic video+audio source (`import testsrc`, supporting `--width`, `--height`, `--fps`, `--bitrate`, `--duration`, `--demand`, `--audio <on|demand|off>`) generating a moving color-bar + live wall-clock/frame-counter pattern and 440 Hz periodic beep (reusing the `moq-video` + `moq-audio` encode pipeline from `import raw`).
   - Ensure software H.264 encoding works out of the box when no hardware encoder is available (evaluate enabling pure-Rust `kodecs-h264-encode` in `default` and check binary size impact with `just rs` / `sh/size/`; keep `default-features = false` minimal).
   - Add a round-trip test publishing `import testsrc` through an in-process relay and decoding frames via `play` / `export`.
3. **Update docs**:
   - Document `import testsrc` and default terminal playback in `doc/bin/cli/import.md`, `doc/bin/cli/play.md`, `rs/moq-cli/README.md`, and `README.md` (and note `play-terminal` in `quest/parked/cli-packaging.md` once it is free of PR conflicts).
   - Verify with `just ci` (including cross-lint for macOS/Windows).

Public API: additive CLI subcommand (`moq import testsrc`), flags (`--width`, `--height`, `--fps`, `--bitrate`, `--duration`, `--demand`, `--audio`), and additive `play-terminal` Cargo feature in `moq-cli`. Wire: none.

## Related

- [Ship capture and playback](/quest/parked/cli-packaging.md) - eventual full `capture` + windowed `play` + `transcode` default features in `moq-cli`
