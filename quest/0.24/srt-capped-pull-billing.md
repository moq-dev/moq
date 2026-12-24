# [M] Bill only sent media on capped SRT pulls

## Goal

A capped `moq-srt` pull's traffic stats count only media actually handed to the SRT sender, for both remuxed (`ts::Export`) and passthrough (`ts::Release`) exports. Skipped groups and unsent packets are not billed as delivered.

Non-goals: changing `moq_srt::Export::wire` (which already counts socket bytes), changing the bitrate cap or group-skip policy introduced in [moq-dev/moq#13132](https://github.com/moq-dev/moq/pull/13132), or changing billing for other gateways.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ reject the 2026-12-22 AFK plan to add a public per-PID packet-offset `Bill` API on `moq_mux::container::ts::{Export, Release, Follower}` right before `schedule.rs` extracts into `kodecs-mpegts`. Defer until after `kodecs-mpegts` lands (or handle billing cleanly without adding a throwaway public per-PID billing surface to `moq-mux`).

- Avoid adding a public `Bill` extraction API on `moq-mux::container::ts` before `kodecs-mpegts` stabilizes.
- Once `moq-mux`'s TS exporter boundary settles, bill capped SRT pulls for sent packets only and verify against remuxed, passthrough, uncapped, and mid-unit teardown cases.

Public API: none (re-evaluate after `kodecs-mpegts`). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13093](https://github.com/moq-dev/moq/pull/13093) merges to `main` (edits `rs/moq-mux/src/container/ts/export.rs`; check with `gh pr view 13093 -R moq-dev/moq --json state`)

## Closes

- [#13135](https://github.com/moq-dev/moq/issues/13135)

## Related

- [moq-dev/moq#13059](https://github.com/moq-dev/moq/pull/13059) - plans `srt-playback-pacing-and-gso.md`, which touches the same SRT send path and `ts::Export`/`ts::Release`
