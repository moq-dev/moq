# [M] Keep semantic MPEG-TS export PCR byte-position accuracy across outage recovery

## Goal

Semantic MPEG-TS export in `rs/moq-mux` keeps PCR byte-position accuracy across multi-second subscriber-outage recovery so `just test ts --hrd --bitrate 9950000 --duration 36 --rtt 100ms --outage 9s --delay 5.75s` (and at 2 s delay) passes `pcrverify` (±500 ns) without weakening the check.

## Plan

Imported 2026-12-20 from [#12650](https://github.com/moq-dev/moq/issues/12650).

Observed: running `just test ts --hrd --bitrate 9950000 --duration 36 --rtt 100ms --outage 9s --delay 5.75s` (seed 1; also fails at `--delay 2s`) passes whole-group loss checks but exceeds `pcrverify`'s ±500 ns accuracy limit across both base (38 intervals) and ascending (12 intervals) egress orders. This affects semantic remuxing (`rs/moq-mux/src/container/ts/export.rs` and `schedule.rs`), independent of passthrough or stitching.

Steps:
- Reproduce with the exact `--hrd --outage 9s` harness command and isolate how PCR timestamps and emitted TS byte positions drift across multi-second gap recovery in `rs/moq-mux/src/container/ts/schedule.rs` and `export.rs`.
- Fix the PCR scheduling / byte-position accounting across outage recovery without weakening `pcrverify` or relaxing HRD checks.
- Add a focused unit/integration regression test covering multi-second outage recovery PCR accuracy, and verify both `--delay 5.75s` and `--delay 2s` pass.
- Upstream carry-forward: [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) must carry this fix upstream into `moq-dev/kodecs` (`kodecs-mpegts`) during its sync audit before deleting the local pure-TS modules.

Public API: none. Wire: none.

## Related

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - must carry this pure-TS PCR scheduling fix upstream to `kodecs-mpegts` before deleting local modules

## Closes

- [#12650](https://github.com/moq-dev/moq/issues/12650)
