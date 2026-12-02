# [M] Fix TS export blackout, dead PMT PIDs, and SCTE-35 jitter drops

## Goal

`ts::Export` never hangs audio waiting on a failed video track before `video_out`, withdraws permanently failed track PIDs from the PMT when `Export::survive` keeps the broadcast alive, and keeps `Kind::Verbatim` SCTE-35 cues alive across minor jitter ahead of their splice point.

## Plan

Defects to fix in `rs/moq-mux/src/container/ts/export.rs` (each with a regression test):
1. **Permanent blackout & dead PIDs in PMT** (`leads_video`, `pending` replacement, `Export::survive`): fix `leads_video()` and `pending` replacement waiting forever when video fails before `video_out` is set while audio stays live; when `Export::survive` keeps an export alive after a track fails permanently, withdraw that track's PID from the PMT cleanly at the next PMT version instead of announcing a silent PID.
2. **SCTE-35 cues dropped on minor jitter** (`Kind::Verbatim` / `Push::Late` handling in `export.rs`): stop dropping `Kind::Verbatim` SCTE-35 sections as `Push::Late` under minor jitter when they are still ahead of their splice point (give verbatim/section tracks appropriate `max_age` and placement tolerance).

Public API: none. Wire: none.

## Closes

- [#10045](https://github.com/moq-dev/moq/issues/10045) - dead track PID stays announced in PMT (`moq-net` already removed subscription-level `TooFarBehind`/`Lagged` in `#9579`)
