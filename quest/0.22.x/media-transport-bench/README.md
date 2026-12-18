# Media transport benchmark prerequisites

## Goal

Expose the reusable `moq`-side primitives (`moq-shaper` as a Nix package verified
on WebRTC UDP/ICE flows, the consolidated `rs/moq-watch` native A/V playback
crate mirroring `@moq/watch`, pure-Rust `kodecs-h264` software H.264 in
`rs/moq-video`, and device-independent headless Y4M/WAV file I/O plus inbound
`--listen` bandwidth adaptation on the default Nix `moq` CLI) so the dedicated
open-source shootout repository
[moq-dev/bench](https://github.com/moq-dev/bench) can benchmark MoQ (JS browser
and Rust native, direct and via `moq-relay`) against Chrome WebRTC, Pion,
`str0m`, LiveKit, and mediasoup on an identical black-box A/V yardstick without
bespoke benchmark-only MoQ code.

Non-goals: hosting non-MoQ WebRTC/SFU toolchains or the public `bench.moq.dev`
index inside `moq-dev/moq` (those live in
[moq-dev/bench](https://github.com/moq-dev/bench)), benchmarking proprietary
commercial black-box services by default, enabling `openh264` in the Nix `moq`
package, or replacing `moq`'s internal CI regression gates
(`test/audio-quality`, `test/video-quality`).

## Plan

Decided 2026-12-17 (maintainer, `/quest-plan` on open-source media transport
benchmark index):

- **Goal:** ✅ Build an open-source, reproducible end-to-end A/V media transport
  benchmark suite and published interactive index comparing MoQ (JS browser and
  Rust native, direct and via relay) against multiple WebRTC stacks (P2P and
  SFU) under controlled impairments, reusing `moq-shaper` and our audio/video
  quality scoring to surface real MoQ gaps and publish verifiable results
  (rejected: harness-only without public index; commercial black-box provider
  parity by default; dropping).
- **Repo placement:** ✅ Dedicated repository
  [moq-dev/bench](https://github.com/moq-dev/bench) consuming `moq`,
  `moq-relay`, and `moq-shaper` via Nix flake inputs (overridable locally with
  `--override-input moq path:../moq`), keeping Go/C++/SFU toolchains out of
  `moq-dev/moq` and giving external WebRTC/SFU maintainers a neutral repo to
  audit and PR adapters (rejected: putting cross-transport shootout under
  `moq-dev/moq`'s `bench/transports/`).
- **v1 matrix & fairness:** ✅ H.264 + Opus across every stack with each stack's
  own built-in adaptation (single adaptive encoder for direct/P2P, idiomatic
  simulcast/ABR ladder for SFUs and relays; zero bespoke external rate
  controllers). MoQ covers JS Direct (asymmetric browser↔native server: Chrome
  `@moq/publish` → Rust `moq` server for clean/sender-impaired, Rust `moq`
  server → Chrome `@moq/watch` for clean/receiver-impaired, backed by inbound
  `--listen` session bandwidth adaptation), JS Relay, Native Direct, and Native
  Relay; WebRTC covers Chrome P2P, Pion P2P, `str0m` P2P, LiveKit SFU, and
  mediasoup SFU (rejected: single-layer-only on relays/SFUs; duplicating both
  single-layer and ladder rows in v1; dropping MoQ JS Direct; leaving `--listen`
  publishers fixed-rate; adding commercial/WebSocket/raw-WebTransport rows in
  v1).
- **Network impairment & scoring:** ✅ Dual 1:1 suite separating `moq-shaper`
  bufferbloat/dynamic-rate profiles from LiveTok-parity lossy/capped profiles,
  graded via black-box media stamping (720p30 talking-head from
  `corpus.moq.dev` + 48 kHz speech with sync markers) with VMAF + received
  coverage, ViSQOL v3 audio MOS + coverage, glass-to-glass audio/video latency,
  freeze ratio/max freeze, effective FPS, lip-sync offset (ms + ITU-R BT.1359
  %), TTFF, and downloadable side-by-side recordings (rejected: bufferbloat-only;
  LiveTok-parity-only; 1:N fanout in v1; lightweight synthetic markers without
  VMAF/ViSQOL).
- **Native MoQ surface, software H.264 & milestone:** ✅ Consolidate the
  existing `quest/0.24/mobile-sdk/watch-crate.md` into `0.22.x/media-transport-bench/`
  (preserving its handle-based `Player` API, `moq_mux::Sync` wiring, and
  bandwidth-claim ABR while exposing headless frame/PCM pull), add pure-Rust
  `kodecs-h264` software H.264 encode/decode to `rs/moq-video` (instead of
  `openh264`), make headless Y4M/WAV I/O on `moq import capture` and `moq play`
  device-independent so default `nix build .#moq` carries it, wire inbound
  `--listen` bandwidth adaptation, and export `moq-shaper` in `flake.nix`.
  Placed in `0.22.x` as an explicit maintainer decision (matching
  `0.22.x/bench-coverage/`): every deliverable is purely additive with no wire
  change and unblocks `moq-dev/bench` ahead of `0.23` (rejected: keeping the
  epic in `0.24`; enabling `openh264` or shipping a `moq-openh264`/`moq-full`
  Nix output; a callback-style `Output` trait; `hang::play` without decoders).
- **Public index & anti-tamper guardrails:** ✅ Deploy `bench.moq.dev` directly
  from `moq-dev/bench` (static Astro/HTML + R2 artifacts, linked from
  `moq.dev`), refreshed monthly + on-demand on `azure-x64`, enforcing structural
  anti-bypass (`moq-shaper --report` + `verify` + media byte floor),
  runtime-observed `adapter.json` manifests, Clean baseline sanity gates, 3
  deterministic seeds per cell with exclusive host lock, epoch-versioned locked
  profiles/formulas, and full raw evidence published per cell (tracked in
  [moq-dev/bench#1](https://github.com/moq-dev/bench/issues/1)–[moq-dev/bench#6](https://github.com/moq-dev/bench/issues/6)).

Public API: additive (`rs/moq-watch` crate, `kodecs-h264` default software H.264
backend in `moq-video`, `moq` CLI flags, `moq-shaper` flake package). Wire:
none.

## Related

- [Enforce the A/V bufferbloat budgets and the native pulse rows](/quest/0.22.0/audio-bufferbloat-av.md) - internal MoQ-only A/V regression gate
- [Report-only ViSQOL v3 perceptual scoring on real speech and music](/quest/0.22.x/audio-playout-quality/visqol.md) - internal perceptual audio scoring
- [Realtime uplink congestion control](/quest/0.24/quic-realtime.md) - future `gcc`/`scream` native uplink rows for `moq-dev/bench`
