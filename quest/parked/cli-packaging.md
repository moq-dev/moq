# [M] Ship capture and playback

## Goal

A released `moq` binary can capture and play, and carries every video backend
its platform can load without system libraries. Both features work and
neither is reachable today: every distribution builds default features, and
`capture` and `play` are not among them.

## Plan

Nix (`cargoExtraArgs = "-p moq-cli"`), Docker, winget, and
`cargo install moq-cli` all build defaults, so `moq import capture` and
`moq play` are unreachable for everyone who does not build from source. That
is a packaging gap, not a documentation one: `doc/bin/cli/capture.md` already
documents the `--features capture` build.

Decided 2026-12-07 (maintainer, `/quest-plan` backlog audit), superseding the
2026-10-26 "defaults stay lean" / `--features full` plan: ✅ turn `capture` and
`play` (alongside `transcode`, `openh264`, `vaapi`, `nvidia`, and `v4l2` where
the platform supports them, matching the library `capture` defaults in
[ALSA without a load-time link](/quest/parked/capture-alsa-link.md)) **on in
`moq-cli`'s `default` features** once Linux audio and PipeWire load their system
libraries at runtime, keeping individual opt-out flags for minimal
`default-features = false` builds (rejected: keeping defaults lean and requiring
`--features full`). Every distribution (`cargo install moq-cli`, Nix, Docker,
winget, Homebrew, and release binaries) therefore ships capture and playback out
of the box without a separate `full` feature. Update `doc/bin/cli/capture.md`
accordingly.

`moq-cli`'s `default` already carries `play-terminal` (`play --render terminal`,
without sound) and `kodecs-h264-encode` (the software fallback behind
`import testsrc`), since neither links a system library. `play` includes
`play-terminal`, so turning `play` on adds the window and speaker to it.

The individual sub-features stay, so a self-compiler can still pick a subset
with `--no-default-features`. `vaapi` and `nvidia` load their driver libraries
at runtime (dlopen), so they belong in `default`. On Linux the microphone pulls
ALSA through cpal at load time, which is why turning `capture` on in `default`
waits on [ALSA without a load-time link](/quest/parked/capture-alsa-link.md);
`play` pulls winit plus a GPU stack. macOS and Windows use OS frameworks and
add nothing.

Check each distribution actually builds: the Nix overlay needs those system
dependencies present, and a Docker image without them fails at build rather
than at run. Then verify the shipped artifact runs `moq devices`,
`moq play`, and a `transcode` command on each platform, since a feature that compiles into the binary and
then fails to open a device is the same gap one layer down.

`rs/moq-cli/Cargo.toml` already includes `v4l2` in `default` (activating whenever
`capture`/`transcode`/`play` enables `moq-video`). Verify the Linux ARM release
builds run on a Raspberry Pi 4 (or a 32-bit board on the armv7 release) through
the V4L2 M2M hardware encoder (`rs/moq-video/src/encode/backend/v4l2.rs`, already run on a Pi
4's `bcm2835-codec`) with no GStreamer detour. That Pi 4 run covered only
640x360 once, so the hardware check also covers `set_bitrate` on a running
encoder (congestion control retunes through it) and 1080p, which codes as 1088
rows and relies on the compose rectangle to crop back. If no Pi 4 is reachable
from the implementing host, split or record the Pi 4 hardware run as a
`Maintainer (PC):` wait rather than stalling packaging.

`moq-cli.yml` already passes `linux-features: v4l2` to `release-binary.yml`;
once `capture` and `play` are in `default`, `release-binary.yml` needs no extra
feature flag for them.

Add a board hardware note to `doc/bin/cli/capture.md` next to the capture build
instructions: Raspberry Pi 5 has no video encoder and Jetson Orin Nano ships
without NVENC; Pi 4, CM4, and Zero 2 W encode through kernel V4L2 M2M, while
Jetson Orin NX and above require NVIDIA's userspace `libnvv4l2`/NVMM path
(tracked in [v4l2-jetson-libnvv4l2](/quest/0.22.x/v4l2-jetson-libnvv4l2.md),
since `/dev/v4l2-nvenc` is not reachable via raw kernel V4L2 ioctls). RK3588
encodes through rkmpp in a vendor kernel, not V4L2, so it stays on the
`moq-gst` route.

`pipewire` stayed out of `default` until it loads lazily. Decided 2026-12-01
(maintainer, /quest-import of
[moq-dev/kodecs#36](https://github.com/moq-dev/kodecs/pull/36)'s
follow-up): ✅ that happens through kodecs: moq-video's PipeWire capture
moves to `kodecs-pipewire` ([moq-video's PipeWire on kodecs](/quest/0.24/video-pipewire-kodecs.md))
and moq-audio's Linux hosts load at runtime
([Linux audio off cpal](/quest/0.24/cpal-alsa-runtime.md)), so `default` carries
PipeWire (rejected: keeping the wait on a cpal release); moq-video's comes
with its `capture`, which it folds into.

Decided in the 2026-09-30 audit: the v4l2 encode quest folded in here, since
its remaining work was one release feature flag and a doc note.

Decided in the 2026-10-06 audit: this does not wait on the library
`capture` defaults. `moq-cli`'s `capture` feature enables `moq-video/capture`
and `moq-audio/capture` explicitly, and `default` enables `capture` and `play`.

Decided 2026-11-15 (maintainer, /quest-complete): ✅ (A) wait for the cpal
release that loads libasound at runtime (RustAudio/cpal#1421 is open; the last
release is 0.18.2), so this stays blocked on
[ALSA without a load-time link](/quest/parked/capture-alsa-link.md), and ✅ (D)
fork cpal, alsa, and alsa-sys only once the wait becomes a blocker (rejected:
(B) ship on macOS and Windows first and leave Linux waiting; (C) Linux
release binaries take libasound as a load-time requirement). Superseded
2026-12-01 (above): Linux audio leaves cpal for kodecs's runtime-loaded
crates, so neither the cpal release nor the fork is needed.

## Required

- [Audio capture without runtime system libraries](/quest/parked/capture-alsa-link.md) - the microphone path must start without system audio libraries before every distribution can ship it
- [moq-video's PipeWire on kodecs](/quest/0.24/video-pipewire-kodecs.md) - `default` carries PipeWire once moq-video's `capture` loads libpipewire at runtime
