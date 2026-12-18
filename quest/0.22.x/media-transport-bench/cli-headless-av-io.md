# [M] Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI

## Goal

The default packaged Nix `moq` binary (`nix build .#moq`, built without camera,
window, or audio device stacks) supports:

1. Real-time paced raw media publishing via
   `moq <connection options> import capture --video-file <y4m> --audio-file <wav>`
   (encoded through `moq-video` + `moq-audio` with built-in bandwidth adaptation
   and `--rendition` support, finishing cleanly at EOF with `--linger` allowed).
2. Inbound session bandwidth estimation wired into a `--listen` publisher's
   `moq_net::bandwidth::Allocator`, so a direct listening publisher adapts its
   encoder bitrate under receiver congestion rather than encoding fixed-rate.
3. Full headless A/V playout via
   `moq <connection options> play --output-video <y4m> --output-audio <wav>`
   backed by `rs/moq-watch`'s handle-based `Player` API (allowing `--metrics`
   with video enabled and recording per-frame presentation timestamps plus a
   verified runtime manifest).

So [moq-dev/bench](https://github.com/moq-dev/bench) can black-box benchmark the
exact shipped `nix build .#moq` binary across direct and relay topologies with
zero custom MoQ code.

## Plan

Decided 2026-12-17 (maintainer, `/quest-plan` on
[media-transport-bench](/quest/0.22.x/media-transport-bench/README.md)):

- ✅ Use the real `moq <conn> import capture --video-file <y4m> --audio-file <wav>`
  and `moq <conn> play --output-video <y4m> --output-audio <wav>` CLI paths and
  make both headless file paths **device-independent** (compiled into default
  `moq-cli` / `nix build .#moq` without `wgpu`/`winit`/`cpal`/ALSA, while
  keeping live camera/display/mic/window/speaker flags gated on `capture` and
  `play`) (rejected: gating headless file I/O behind `capture`/`play` and
  shipping a separate `moq-full` Nix package; using the retired `moq publish`
  spelling).
- ✅ Wire inbound session bandwidth estimation into a `--listen` publisher's
  `Allocator` (`rs/moq-cli/src/main.rs:495` currently gives `--listen`
  `Allocator::unlimited()`), fixing a real direct-server adaptation gap so the
  asymmetric `MoQ JS Direct (receiver-impaired)` row (`moq --listen` →
  `moq-shaper` → Chrome `@moq/watch`) runs a genuine single adaptive encoder
  (rejected: leaving listening publishers fixed-rate; forcing an ABR ladder on
  the direct row).
- ✅ Rely on `kodecs-h264` (from
  [kodecs-h264-backend](/quest/0.22.x/media-transport-bench/kodecs-h264-backend.md))
  rather than enabling `openh264` in `nix/overlay.nix`.

Implementation steps:

- **Device-independent file-backed `import capture` (`rs/moq-cli/src/args.rs`,
  `rs/moq-cli/src/publish.rs`):**
  - Compile `ImportSource::Capture` unconditionally for file sources
    (`--video-file <y4m>` in `video-source` and `--audio-file <wav>` in
    `audio-source`), keeping live device flags (`--camera`, `--display`,
    `--window`, `--app`, `--microphone`, `--system-audio`, `--app-audio`) gated
    on `cfg(feature = "capture")` with a clear error if no file source is given
    in a non-`capture` build.
  - Pace standard Y4M I420/NV12 frames at the Y4M header's framerate into
    `moq-video::encode` (honoring `--bitrate`, `--rendition`, `--codec`,
    `--software`/`--hardware`, and `bandwidth::Allocator`) and 48 kHz PCM WAV
    into `moq-audio::encode` (honoring `--audio-bitrate`).
  - Fail loud on invalid/unsupported Y4M or WAV headers, finish cleanly at EOF
    by default (updating `ImportSource::linger_refusal` at
    `rs/moq-cli/src/args.rs:971` so file-backed capture is a clean-end source
    compatible with `--linger`), and support optional `--loop` for continuous
    publishing.
- **Inbound `--listen` publisher bandwidth adaptation (`rs/moq-cli/src/main.rs`):**
  - Surface active inbound subscriber sessions' send bandwidth estimates from
    `spawn_server` into the publisher's `moq_net::bandwidth::Allocator` (e.g.
    minimum / active peer send estimate for direct 1:1 listeners, falling back
    cleanly when no subscriber is connected) so `--listen` publishers back off
    and recover on congested downlinks just like `--connect` publishers do.
  - Add a unit/integration test proving a `--listen` publisher lowers its
    encoder bitrate under a shaped downlink bottleneck and recovers when
    bandwidth returns.
- **Device-independent headless `moq play` (`rs/moq-cli/src/play/`):**
  - Compile `moq play` unconditionally for headless file output
    (`--output-video <y4m>` and `--output-audio <wav>`), keeping window/speaker
    output gated on `cfg(feature = "play")`.
  - Drive headless playout from `rs/moq-watch`'s handle-based `Player` API,
    pacing decoded frames and PCM audio against `moq_mux::Sync` without opening
    `wgpu`, `winit`, or `cpal`.
  - Allow `--metrics` with video enabled when headless A/V output is active,
    recording per-frame video presentation wall-clock timestamps and a
    structured runtime manifest (actual negotiated transport such as QUIC or
    WebTransport, negotiated video/audio codecs and encoder/decoder backends,
    and `moq` version/commit) so `moq-dev/bench` can verify zero silent fallback
    and compute exact glass-to-glass latency and lip sync.
- **Verification & docs:**
  - Add an end-to-end integration test running
    `moq --listen ... import capture --video-file ... --audio-file ...` ↔
    `moq --connect ... play --output-video ... --output-audio ... --metrics ...`
    (both direct and through `moq-relay`) using `kodecs-h264`, asserting valid
    non-empty Y4M and WAV outputs, intact frame/sample counts, and populated
    runtime manifest fields.
  - Verify the same round trip succeeds with the packaged `nix build .#moq`
    binary (without `openh264`, `capture`, or `play`).
  - Document the new additive flags in `doc/bin/cli.md`.

Public API: additive CLI flags on `moq` (`import capture --video-file`,
`--audio-file`, `--loop`; `play --output-video`, `--output-audio`) and
inbound `--listen` allocator wiring. Wire: none.

## Required

- [Extract reusable rs/moq-watch synced player crate](/quest/0.22.x/media-transport-bench/watch-crate.md) - provides the handle-based `Player` API that headless A/V playout pulls frames and PCM from
- [Add kodecs-h264 software H.264 encode and decode backend to moq-video](/quest/0.22.x/media-transport-bench/kodecs-h264-backend.md) - provides default pure-Rust software H.264 for the packaged Nix `moq` binary without `openh264`

## Related

- [Export moq-shaper in flake.nix and verify WebRTC ICE/UDP shaping](/quest/0.22.x/media-transport-bench/shaper-flake-and-ice.md) - companion `moq`-side prerequisite for `moq-dev/bench`
- [moq-dev/bench#4](https://github.com/moq-dev/bench/issues/4) - MoQ native and JS adapters consuming these CLI flags
