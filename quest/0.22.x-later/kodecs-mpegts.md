# [L] Adopt kodecs-mpegts in moq-mux and drop mpeg2ts

## Goal

`moq-mux` delegates its MoQ-independent MPEG-TS engine (packet framing/writing, PSI/SI, PCR/PTS clocks and step detection, TR 101 290 health, T-STD scheduling, Opus-in-TS/SCTE-35/Dolby wrappers, and AVC/HEVC AU/POC timing) to `kodecs-mpegts` from `moq-dev/kodecs`, and this workspace drops the `mpeg2ts` dependency, while keeping `moq-mux`'s public API, MoQ adapters (`catalog.rs`, `follower.rs`, `republish.rs`, `release.rs`, and `Import`/`Programs`/`Export`/`Passthrough`/`si` MoQ shells), audio ES framers, and non-TS containers unchanged.

Non-goals: breaking `moq-mux`'s public API or wire format; moving `fmp4`, `mkv`, `flv`, or audio ES framers (`moq-mux::codec`) into `kodecs`; moving MoQ broadcast round-trip integration tests out of `moq-mux`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on moving TS out of `moq-mux` into `moq-dev/kodecs`, revisiting the Nov 2026 non-goal in [moq-dev/moq#10477](https://github.com/moq-dev/moq/pull/10477)):

- ✅ Extract the pure MPEG-TS engine sooner in `0.22.x-later` rather than waiting behind `0.24.0` / `ts-simplify-*` (rejected: gating behind `ts-simplify-*` in `0.24.0`; placing in `0.22.x`).
- ✅ Let the six ready-to-merge `m3` TS PRs land on `moq-dev/moq` `main` first ([moq-dev/moq#10979](https://github.com/moq-dev/moq/pull/10979), [moq-dev/moq#10980](https://github.com/moq-dev/moq/pull/10980), [moq-dev/moq#10982](https://github.com/moq-dev/moq/pull/10982), [moq-dev/moq#10985](https://github.com/moq-dev/moq/pull/10985), [moq-dev/moq#10986](https://github.com/moq-dev/moq/pull/10986), [moq-dev/moq#10987](https://github.com/moq-dev/moq/pull/10987)), then migrate `ts-simplify-import` whole ([moq-dev/kodecs#219](https://github.com/moq-dev/kodecs/issues/219)) and the pure-TS halves of `ts-simplify-export` ([moq-dev/kodecs#219](https://github.com/moq-dev/kodecs/issues/219)), `ts-verify/proptest`, `ts-verify/fuzz`, and `prune-tests/moq-mux-ts` ([moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)) to `moq-dev/kodecs` (rejected: leaving `ts-verify`/`prune-tests` unsplit in `moq`; closing the 6 ready `m3` PRs).
- ✅ Name the crate `kodecs-mpegts` (rejected: `kodecs-ts`).
- ✅ Start `kodecs-mpegts` as a fresh crate via `kodecs`'s normal squash merge queue (rejected: `git filter-repo` + admin merge commit).
- ✅ Make `kodecs-mpegts` sans-io with caller-supplied `Instant` and no `kio` dependency, matching `kodecs-srt` (rejected: depending on `kio::clock::Instant` directly).
- ✅ Include TS-spec wrappers (PES, Opus-in-TS, SCTE-35, DVB Dolby) and AVC/HEVC AU/POC timing (`video.rs`/`video_timing.rs`) unconditionally in `kodecs-mpegts`, always depending on `kodecs-h264` and `kodecs-h265` (rejected: gating AVC/HEVC behind an optional Cargo feature; pure container only).

Implementation steps once `kodecs-mpegts 0.1.0` is published on crates.io ([moq-dev/kodecs#218](https://github.com/moq-dev/kodecs/issues/218)):

1. Add `kodecs-mpegts` to workspace `Cargo.toml` and `rs/moq-mux/Cargo.toml` (and `rs/moq-cli/Cargo.toml` where integration tests/examples construct TS packets), and remove `mpeg2ts` from every `Cargo.toml` in the workspace.
2. Rewire `rs/moq-mux/src/container/ts/` onto `kodecs-mpegts`, passing `kio::clock::now()` at the sans-io `Instant` boundary, and delete the extracted pure-TS modules (`psi.rs`, `schedule.rs`, `health.rs`, `mux_rate.rs`, `demux.rs`, `step.rs`, `unclaimed.rs`, `damage.rs`, `video.rs`, `video_timing.rs`, `release_clock.rs` core, and pure-TS helpers in `import.rs`/`export.rs`/`passthrough.rs`/`si.rs`) along with the pure-TS unit tests that moved to `kodecs-mpegts`.
3. Keep `moq-mux`'s public `container::ts` types and behavior unchanged (re-exporting or converting `stats`, `Step`, and `Error` shapes without breaking `phase = "additive"`), and keep the MoQ broadcast round-trip tests and `test/ts/` green.
4. Regenerate `Cargo.lock` and `nix/Cargo.nix`, verify `mpeg2ts` is gone from the workspace dependency graph, and run `just check` plus `moq-mux` / `moq-cli` / `test/ts` suites.

Public API: none (`kodecs-mpegts` is internal to `moq-mux`). Wire: none.

## Waiting

- moq-dev/kodecs: [extract and publish kodecs-mpegts 0.1.0](https://github.com/moq-dev/kodecs/issues/218) after the six ready `m3` TS PRs land on `moq-dev/moq` `main`, checked with `cargo info kodecs-mpegts`

## Related

- [Fix semantic TS import corruption, unbounded SI, and broadcast resilience](/quest/m3/ts-import-bugs/README.md) - ready `m3` PRs land before extraction starts
- [Fix semantic TS export T-STD, table repeat, SCTE-35, and blackout bugs](/quest/m3/ts-export-bugs/README.md) - ready `m3` PRs land before extraction starts
- [TS SI tables repeat on the schedule's grid](/quest/m3/ts-si-grid.md) - ready `m3` PR lands before extraction starts
- [Harden TS passthrough memory, stall shedding, warm stitch, and follower priming](/quest/m3/ts-passthrough-hardening.md) - ready `m3` PR lands before extraction starts
- [Simplify TS export Program handoff and CLI runner](/quest/m4/ts-simplify-export.md) - MoQ/CLI remainder after pure-TS schedule simplification moved to `moq-dev/kodecs#219`
- [Add proptest state-machine verification for jitter](/quest/m3/ts-verify/proptest.md) - MoQ remainder after TS property models moved to `moq-dev/kodecs#220`
- [Fuzz MoQ MPEG-TS catalog, passthrough, MPTS, and export surfaces](/quest/m3/ts-verify/fuzz.md) - MoQ remainder after pure-TS fuzzing moved to `moq-dev/kodecs#220`
- [Prune and consolidate rs/moq-mux and test/ts suites](/quest/m4/prune-tests/moq-mux-ts.md) - MoQ remainder after pure-TS unit tests moved to `moq-dev/kodecs#220`
