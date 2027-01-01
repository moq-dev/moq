# [M] Rewrite moq-shaper, moq-bench, and moq-cli pure cores in native Rattle

## Goal

Move all pure state-machine, impairment, load-generation, media-file parsing, and CLI command/config logic across `rs/moq-shaper` (~4.4k LOC), `rs/moq-bench` (~5.2k LOC), and `rs/moq-cli` (~36.6k LOC - WAV/Y4M/raw parsers, `repair`, `report`, `metrics`, `announced`, `follow`, `fetch`, `subscribe`, `publish`, `archive`, `auth`, `hls`, `rtmp`, `rtsp`, `srt`, `webrtc`, `transcode`, `portal`, and URL/config validation) into proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_shaper`, `rattle/moq_bench`, `rattle/moq_cli_core`), emitting via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`) and leaving only thin OS/CLI/socket shells ahead of [native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md).

Non-goals: replacing `clap`/Tokio OS sockets or compiling standalone Windows/macOS/Linux native Rattle binaries here (owned by [native-cli-bench-shaper-binaries.md](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md) once `kixel-ai/snek#957` and `#961` land); changing `moq` CLI flags, exit codes, or machine-readable JSON output schemas.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ move the pure logic of `rs/moq-shaper`, `rs/moq-bench`, and `rs/moq-cli` into native Rattle in `0.24` so our userspace bufferbloat shaper, benchmark load generator, and CLI parsers/planners are MIR-proven and immediately ready to link into native Rattle executables (rejected: leaving CLI, shaper, and bench entirely in hand-written Rust).

### Steps

1. **`rattle/moq_shaper`:** Implement `#![never_panics]` `#![total]` seeded UDP bufferbloat queue, token-bucket rate limiter, ECN marking, reordering, and bandwidth-schedule state machine in Rattle; prove bounded queue memory and deterministic seeded timing in 64-bit MIR.
2. **`rattle/moq_bench`:** Implement `#![never_panics]` `#![total]` load-profile scheduler, latency histogram/percentile math, and host-metric aggregation in Rattle.
3. **`rattle/moq_cli_core`:** Implement `#![never_panics]` `#![total]` WAV and Y4M header/frame parsers/writers, URL/credential redaction, archive `repair` planner, `report`/`metrics` formatters, and subcommand config validation in Rattle.
4. **Cutover & verification:** Wire std-only `build.rs` (`snek rs emit` + `snek rs materialize` / `snek rs verify-package` for published `moq-cli`) into `rs/moq-shaper`, `rs/moq-bench`, and `rs/moq-cli`, delete superseded hand-written Rust modules, document proven-vs-tested boundaries, upload MIR via `snek upload`, and verify `snek prove --check`, `just rs fast moq-shaper`, `just rs fast moq-bench`, `just rs fast moq-cli`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle shaper/bench/CLI state machines and 64-bit MIR proofs

## Related

- [Compile moq-cli, moq-bench, and moq-shaper as cross-platform native Rattle binaries](/quest/parked/rattle-native-exit/native-cli-bench-shaper-binaries.md) - compiles these Rattle crates into standalone cross-platform native Rattle executables

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
