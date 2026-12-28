# [M] Redesign HLS shared catalog history and decoupled TS recording export

## Goal

In `0.23.x`, deliver clean replacements for the two additive gateway PRs reverted from `0.22` (`#14478` and `#14384`, split from [cli-unified-metrics-schema](/quest/0.23/cli-unified-metrics-schema.md)):

1. **HLS shared catalog history (`moq-hls`, replacing `#14478`)**: coalesce concurrent in-flight `catalog::History` reads across renditions (like `#14374`'s single-flight pattern) without retaining multi-generation `Search` state on already-joined renditions (eliminating hours-long historical rescan creep, catalog-update livelock in `Step::Since`, and stale `relist` leaks across track switches).
2. **MPEG-TS finished-recording export (`moq-mux`, replacing `#14384`)**: decouple finished-recording pacing from the 3,186-line live `jitter.rs` drift/acquire/shed state machine (no `#[cfg(test)] Playback::First` leaking into prod branching), build on `#14562`'s history reads after a finished live read, and handle relayed closed-catalog live broadcasts accurately (testing over a relay, not only in-process).

Non-goals: grafting recording branches back onto `jitter.rs`'s live drift engine, or shipping breaking `--metrics` CLI schema changes here (owned by [cli-unified-metrics-schema](/quest/0.23/cli-unified-metrics-schema.md) in `0.23.0`).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14478` (`d2014e95b5`) and `#14384` (`7c0e28d268`) cleanly in `0/` (`/quest/0/revert-gateways-cli-and-relay-push.md`) and redesign both cleanly.

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ split the breaking CLI `--metrics` schema ([cli-unified-metrics-schema](/quest/0.23/cli-unified-metrics-schema.md), `#14382`) from these two strictly additive `moq-hls` and `moq-mux` redesigns so `0.23.0` stays lean while these land in `0.23.x`.

Design constraints learned from the reverted `0.22` attempts:

- **`moq-hls` (`#14478`, closing `#14268`)**: only currently-waiting renditions participate in a coalesced scan window `min(newest - reach)`; never let already-settled renditions drag `start` into the past; stamp scan completion from the max catalog timestamp observed (or satisfy the join snapshot that requested the scan) so frequent bitrate updates cannot livelock `Step::Since`; reset `relist` on track identity change and stop running `config_of` past `MAX_CHANGES`.
- **`moq-mux` (`#14384`, closing `#13629`)**: separate a small recording pacer (first-frame anchor, stall-shifting deadlines, no drift steering) from live `Jitter`; wait for `poll_open` + `poll_answered` over a real relay before classifying a closed-catalog track as a recording; re-check `poll_finished`/errors when `poll_pull` returns `Ready(true)`.

Validation:

- Run `just rs fast moq-hls`, `just rs fast moq-mux`, `just rs fast moq-cli`, `just rs hls-conformance`, `just test interop --all`, and `quest gate just ci`.

Public API: additive `moq-hls` catalog history and `moq-mux` TS recording pacing internals. Wire: none.

## Closes

- [#14268](https://github.com/moq-dev/moq/issues/14268)
- [#13629](https://github.com/moq-dev/moq/issues/13629)
