# [L] Adopt kodecs-mpegts in moq-mux

## Goal

`moq-mux` delegates its MoQ-independent MPEG-TS engine (packet framing/writing, PSI/SI, PCR/PTS clocks and step detection, TR 101 290 health, T-STD scheduling, Opus-in-TS/SCTE-35/Dolby wrappers, and AVC/HEVC AU/POC timing) to `kodecs-mpegts` from `moq-dev/kodecs`, removing all internal `mpeg2ts` usage across `moq-mux` and `moq-cli` while keeping `moq-mux`'s public API (including the shipped `From<mpeg2ts::Error> for ts::Error` impl until `0.23.0`), MoQ adapters (`catalog.rs`, `follower.rs`, `republish.rs`, `release.rs`, and `Import`/`Programs`/`Export`/`Passthrough`/`si` MoQ shells), audio ES framers, and non-TS containers unchanged.

Non-goals: breaking `moq-mux`'s public API or wire format (removing `From<mpeg2ts::Error>` and the `mpeg2ts` dependency from `rs/moq-mux/Cargo.toml` is deferred to [drop-mpeg2ts](/quest/0.23.0/drop-mpeg2ts.md)); moving `fmp4`, `mkv`, `flv`, or audio ES framers (`moq-mux::codec`) into `kodecs`; moving MoQ broadcast round-trip integration tests out of `moq-mux`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` on moving TS out of `moq-mux` into `moq-dev/kodecs`, revisiting the Nov 2026 non-goal in [moq-dev/moq#10477](https://github.com/moq-dev/moq/pull/10477)):

- ✅ Extract the pure MPEG-TS engine sooner in `0.22.x-later` rather than waiting behind `0.24.0` / `ts-simplify-*` (rejected: gating behind `ts-simplify-*` in `0.24.0`; placing in `0.22.x`).
- ✅ Let the six ready-to-merge `m3` TS PRs land on `moq-dev/moq` `main` first ([moq-dev/moq#10979](https://github.com/moq-dev/moq/pull/10979), [moq-dev/moq#10980](https://github.com/moq-dev/moq/pull/10980), [moq-dev/moq#10982](https://github.com/moq-dev/moq/pull/10982), [moq-dev/moq#10985](https://github.com/moq-dev/moq/pull/10985), [moq-dev/moq#10986](https://github.com/moq-dev/moq/pull/10986), [moq-dev/moq#10987](https://github.com/moq-dev/moq/pull/10987)), then migrate pure-TS engine refactoring (`ts-simplify-import` core and `ts-simplify-export` schedule core, [moq-dev/kodecs#219](https://github.com/moq-dev/kodecs/issues/219)) and pure-TS verification/unit tests (`ts-verify/proptest`, `ts-verify/fuzz`, and `prune-tests/moq-mux-ts` pure-TS halves, [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)) to `moq-dev/kodecs`, keeping the MoQ-side shell cleanups and integration tests in `moq-dev/moq` (rejected: leaving `ts-verify`/`prune-tests` unsplit in `moq`; closing the 6 ready `m3` PRs).
- ✅ Name the crate `kodecs-mpegts` (rejected: `kodecs-ts`).
- ✅ Start `kodecs-mpegts` as a fresh crate via `kodecs`'s normal squash merge queue (rejected: `git filter-repo` + admin merge commit).
- ✅ Make `kodecs-mpegts` sans-io with caller-supplied `Instant` and no `kio` dependency, matching `kodecs-srt` (rejected: depending on `kio::clock::Instant` directly).
- ✅ Include TS-spec wrappers (PES, Opus-in-TS, SCTE-35, DVB Dolby) and AVC/HEVC AU/POC timing (`video.rs`/`video_timing.rs`) unconditionally in `kodecs-mpegts`, always depending on `kodecs-h264` and `kodecs-h265` (rejected: gating AVC/HEVC behind an optional Cargo feature; pure container only).

Implementation steps once `kodecs-mpegts 0.1.0` is published on crates.io ([moq-dev/kodecs#218](https://github.com/moq-dev/kodecs/issues/218)):

1. **Sync audit before deleting local copies**: read the `moq-dev/moq` extraction commit SHA recorded on [moq-dev/kodecs#218](https://github.com/moq-dev/kodecs/issues/218) and confirm (a) all six ready `m3` PRs (`#10979`, `#10980`, `#10982`, `#10985`, `#10986`, `#10987`) are ancestors of that SHA, and (b) `git log <extraction-sha>..HEAD -- rs/moq-mux/src/container/ts/` has no unported fixes to extracted modules (`schedule.rs`, `psi.rs`, `mux_rate.rs`, `health.rs`, `demux.rs`, `step.rs`, `video.rs`, `video_timing.rs`, etc.). If any commit modified those modules after the snapshot, port it to `kodecs-mpegts` and bump first; never silently drop an intervening fix.
2. Add `kodecs-mpegts` to workspace `Cargo.toml`, `rs/moq-mux/Cargo.toml`, and `rs/moq-cli/Cargo.toml` (for integration tests/examples constructing TS packets). Remove `mpeg2ts` from `rs/moq-cli/Cargo.toml` and every internal `moq-mux` module, test, bench, and example, keeping `mpeg2ts` in `rs/moq-mux/Cargo.toml` solely for the shipped `impl From<mpeg2ts::Error> for ts::Error` in `rs/moq-mux/src/container/ts/error.rs` until [drop-mpeg2ts](/quest/0.23.0/drop-mpeg2ts.md).
3. Rewire `rs/moq-mux/src/container/ts/` onto `kodecs-mpegts`, passing `kio::clock::now()` at the sans-io `Instant` boundary, and delete the extracted pure-TS modules (`psi.rs`, `schedule.rs`, `health.rs`, `mux_rate.rs`, `demux.rs`, `step.rs`, `unclaimed.rs`, `damage.rs`, `video.rs`, `video_timing.rs`, `release_clock.rs` core, and pure-TS helpers in `import.rs`/`export.rs`/`passthrough.rs`/`si.rs`) along with the pure-TS unit tests that moved to `kodecs-mpegts`.
4. Keep `kodecs-mpegts` strictly internal to `moq-mux`: convert `kodecs-mpegts` types into `moq-mux`-owned `stats`, `Step`, and `Error` types rather than re-exporting them, so future `kodecs-mpegts` `0.x` bumps never break `moq-mux` semver during `phase = "additive"`. Keep MoQ broadcast round-trip tests and `test/ts/` green.
5. Regenerate `Cargo.lock` and `nix/Cargo.nix`, run `just check` (including `just api-diff --deny`) plus `moq-mux`, `moq-cli`, and `test/ts` suites.

Public API: none (`kodecs-mpegts` is internal to `moq-mux`; `From<mpeg2ts::Error>` stays until `0.23.0`). Wire: none.

## Waiting

- moq-dev/kodecs: [extract and publish kodecs-mpegts 0.1.0](https://github.com/moq-dev/kodecs/issues/218) recording the `moq-dev/moq` snapshot commit SHA after the six ready `m3` TS PRs land on `main`; verify publication with `cargo info kodecs-mpegts` and check ancestry of those six PRs

## Related

- [Drop mpeg2ts dependency and From impl from moq-mux](/quest/0.23.0/drop-mpeg2ts.md) - removes the remaining `mpeg2ts` dependency and public `From<mpeg2ts::Error>` impl in `phase = "api"`
- [Fix semantic TS import corruption, unbounded SI, and broadcast resilience](/quest/m3/ts-import-bugs/README.md) - ready `m3` PRs land before extraction starts
- [Fix semantic TS export T-STD, table repeat, SCTE-35, and blackout bugs](/quest/m3/ts-export-bugs/README.md) - ready `m3` PRs land before extraction starts
- [TS SI tables repeat on the schedule's grid](/quest/m3/ts-si-grid.md) - ready `m3` PR lands before extraction starts
- Harden TS passthrough memory, stall shedding, warm stitch, and follower priming (ts-passthrough-hardening, landed in #10986) - ready `m3` PR lands before extraction starts
- [Simplify TS import shell clocks, multiplex health wiring, and modules](/quest/m4/ts-simplify-import.md) - MoQ shell remainder after pure-TS clock/health consolidation moves to `moq-dev/kodecs#219`
- [Simplify TS export Program handoff and CLI runner](/quest/m4/ts-simplify-export.md) - MoQ/CLI remainder after pure-TS schedule simplification moves to `moq-dev/kodecs#219`
- [Add proptest state-machine verification for jitter](/quest/m3/ts-verify/proptest.md) - MoQ remainder after TS property models move to `moq-dev/kodecs#220`
- [Fuzz MoQ MPEG-TS catalog, passthrough, MPTS, and export surfaces](/quest/m3/ts-verify/fuzz.md) - MoQ remainder after pure-TS fuzzing moves to `moq-dev/kodecs#220`
- [Prune and consolidate rs/moq-mux and test/ts suites](/quest/m4/prune-tests/moq-mux-ts.md) - MoQ remainder after pure-TS unit tests move to `moq-dev/kodecs#220`
