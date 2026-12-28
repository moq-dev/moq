# [S] Unify moq-cli --metrics JSON schema across commands

## Goal

Define and ship one shared, consistent JSON `--metrics` schema and flush lifecycle across `moq play`, `moq import`, and `moq export` subcommands (replacing the reverted `0.22` attempt `#14382`), using `#[serde(rename_all = "camelCase")]`, unified session/transport/media blocks, and guaranteed final flushing on clean exit or Ctrl-C without duplicating ad-hoc per-command JSON layouts.

Non-goals: HLS single-flight catalog history (`#14268`) or decoupled TS recording export (`#13629`), which are strictly additive and split into [hls-history-and-ts-recording](/quest/0.23.x/hls-history-and-ts-recording.md), or wiring `congestion_control` stats (tracked in [report-congestion-controller](/quest/0.24/report-congestion-controller.md)).

## Plan

Decided 2026-12-27 (`#14382` revert) and split 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ keep the breaking CLI `--metrics` schema unification here in `0.23.0` (`Closes: #13881`) and move the strictly additive HLS catalog history (`#14268`) and TS recording pacer (`#13629`) to [hls-history-and-ts-recording](/quest/0.23.x/hls-history-and-ts-recording.md).

Design constraints learned from `#14382`:

- Unify the divergent `--metrics` NDJSON schemas (`play/headless.rs` camelCase vs `play/file.rs` snake_case) into one versioned, nested NDJSON metrics schema following `AGENTS.md` CLI/output conventions before adding any `import` timing output (or keep one-off benchmark timestamps inside `bench/` rather than shipped CLI flags).
- Keep `test/audio-quality/clients/js/src/schema.ts` and harness readers synced with the `moq play` metrics schema, leaving `congestion_control` to [report-congestion-controller](/quest/0.24/report-congestion-controller.md).
- Guarantee final summary flush on clean EOF, error exit, and signal shutdown without blocking exit indefinitely.
- Mark the PR title with `!`, document the breaking `--metrics` schema changes under `## Impact` for `MIGRATE.md`, and run `just rs fast moq-cli` and `quest gate just ci`.

Public API: breaking unified `moq-cli --metrics` JSON schema. Wire: none.

## Closes

- [#13881](https://github.com/moq-dev/moq/issues/13881)

## Related

- [Report active QUIC congestion controller in session stats and CLI metrics](/quest/0.24/report-congestion-controller.md) - adds optional `congestionControl` to this schema
- [Redesign HLS shared catalog history and decoupled TS recording export](/quest/0.23.x/hls-history-and-ts-recording.md) - additive HLS/TS work split out of this quest
