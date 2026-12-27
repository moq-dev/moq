# [M] Redesign HLS catalog history, TS recording export, and unified CLI metrics in 0.23

## Goal

In `0.23`, deliver clean replacements for the three gateway/CLI PRs reverted from `0.22` (`#14478`, `#14384`, and `#14382`):

1. **HLS shared catalog history (`moq-hls`)**: coalesce concurrent in-flight `catalog::History` reads across renditions (like `#14374`'s single-flight pattern) without retaining multi-generation `Search` state on already-joined renditions (eliminating hours-long historical rescan creep, catalog-update livelock, and stale `relist` leaks across track switches).
2. **MPEG-TS finished-recording export (`moq-mux`)**: decouple finished-recording pacing from the 3,186-line live `jitter.rs` drift/acquire/shed state machine (no `#[cfg(test)] Playback::First` leaking into prod branching), build on `/quest/0.22.0/history-after-live-edge-read.md`, and handle relayed closed-catalog live broadcasts accurately (testing over a relay, not only in-process).
3. **Unified CLI `--metrics` schema (`moq-cli`)**: unify the divergent `--metrics` NDJSON schemas (`play/headless.rs` camelCase vs `play/file.rs` snake_case) before adding any `import` timing output (or keep one-off benchmark timestamps inside `bench/` rather than shipped CLI flags).

Non-goals: grafting recording branches back onto `jitter.rs`'s live drift engine or adding a third incompatible NDJSON schema.

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert `#14478`, `#14384`, and `#14382` cleanly in `0/` (`/quest/0/revert-gateways-cli-and-relay-push.md`) and redesign all three in `0.23`.

Design constraints learned from the reverted `0.22` attempts:

- **`moq-hls` (`#14478`)**: only currently-waiting renditions participate in a coalesced scan window `min(newest - reach)`; never let already-settled renditions drag `start` into the past; stamp scan completion from the max catalog timestamp observed (or satisfy the join snapshot that requested the scan) so frequent bitrate updates cannot livelock `Step::Since`; reset `relist` on track identity change and stop running `config_of` past `MAX_CHANGES`.
- **`moq-mux` (`#14384`)**: separate a small recording pacer (first-frame anchor, stall-shifting deadlines, no drift steering) from live `Jitter`; wait for `poll_open` + `poll_answered` over a real relay before classifying a closed-catalog track as a recording; re-check `poll_finished`/errors when `poll_pull` returns `Ready(true)`.
- **`moq-cli` (`#14382`)**: design one versioned, nested NDJSON metrics schema shared across `play` and (if warranted) `import`, following `AGENTS.md` CLI/output conventions.

Validation:

- Run `just rs fast moq-hls`, `just rs fast moq-mux`, `just rs fast moq-cli`, `just rs hls-conformance`, `just test interop --all`, and `quest gate just ci`.

Public API: `0.23` unified `moq-cli --metrics` schema (breaking for existing `--metrics` consumers). Wire: none.

## Related

- [Revert #14478, #14384, #14382, and #14439](/quest/0/revert-gateways-cli-and-relay-push.md) - reverts `#14478`, `#14384`, and `#14382` before `0.22` release
- [Allow independent Range::ALL history reads after a finished Start::LATEST read](/quest/0.22.0/history-after-live-edge-read.md) - prerequisite `moq-net` history read fix
