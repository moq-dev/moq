# [M] Rewrite moq-rtmp, moq-rtsp, and moq-srt bridge state machines in native Rattle

## Goal

Move the MoQ-bridge session, track-mapping, timestamp/pacing, and error/reconnect state machines across `rs/moq-rtmp` (~8.5k LOC), `rs/moq-rtsp` (~4.5k LOC), and `rs/moq-srt` (~10.6k LOC) into small, proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_rtmp`, `rattle/moq_rtsp`, `rattle/moq_srt`) over `moq-dev/kodecs`'s native-Rattle `kodecs-rtmp`, `kodecs-rtsp`, and `kodecs-srt` engines, emitting via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`) and leaving only thin TCP/UDP/TLS socket loops until native Rattle sockets replace Tokio.

Non-goals: duplicating RTMP, RTSP, or SRT wire parsers owned by `moq-dev/kodecs`; replacing Tokio TCP/UDP/TLS sockets here (handled in [native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md)); changing published public APIs or RTMP/RTSP/SRT wire behavior.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ rewrite the thin MoQ bridge state machines in `rs/moq-{rtmp,rtsp,srt}` in native Rattle over `kodecs-{rtmp,rtsp,srt}` so all three contribution/distribution gateways carry zero hand-written Rust protocol logic (rejected: keeping `rs/moq-{rtmp,rtsp,srt}` bridges in Rust because `kodecs-*` already owns the wire codecs).

### Steps

1. **Build and prove `rattle/moq_rtmp`, `rattle/moq_rtsp`, and `rattle/moq_srt`:**
   - Consume `kodecs-{rtmp,rtsp,srt}` (via `[external]` Rattle deps once exposed by `moq-dev/kodecs`, else clean sans-IO event adapters) and move stream/track lifecycle, multitrack ID mapping (`0.23.x/rtmp-multitrack-ids.md`), RTCP SR wall-clock/Opus placement (`0.23.x/kodecs-rtsp.md`), SRT bidirectional session/capped-pull billing/GSO pacing decisions (`0.24/srt-*.md`), and credential/URL redaction into `#![never_panics]` `#![total]` native Rattle with bounded queues proven in 64-bit MIR.
   - Upload MIR via `snek upload`.
2. **Cut `rs/moq-{rtmp,rtsp,srt}` over and delete hand-written Rust bridge logic:**
   - Add std-only zero-`build-dep` `build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`) to each crate, route their bridge logic through the Rattle cores, and delete the superseded Rust state machines.
   - Document proven-vs-tested trust boundaries in each crate's `README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-rtmp`, `just rs fast moq-rtsp`, `just rs fast moq-srt`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle gateway state machines and 64-bit MIR proofs

## Required

- [Adopt kodecs-rtsp to replace retina in moq-rtsp](/quest/0.23.x/kodecs-rtsp.md) - prerequisite `kodecs-rtsp` adoption retiring `retina` before rewriting the `moq-rtsp` bridge in Rattle

## Related

- [Compile moq-cli, moq-bench, and moq-shaper as cross-platform native Rattle binaries](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md) - replaces remaining Tokio socket loops in gateways

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
