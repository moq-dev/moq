# [L] Consolidate tests in moq-hls, kixel-net, moq-cli, moq-archive, and moq-stats

## Goal

Cut ~36k LoC of white-box and repetitive unit tests across `rs/moq-hls` (23.9k), `rs/kixel-net` (26.5k), `rs/moq-cli` (10.3k), `rs/moq-archive` (7.1k), and `rs/moq-stats` (6.0k) where `klaw` models, Kani/Agda proofs, conformance tests, or compact table/property suites already prove the behavior.

Non-goals: weakening any `klaw` model, Kani proof, Agda proof (`route-proof`), `hls-conformance`, `hls-player`, `dvr_interop`, or `route-sweep`; deleting MPEG-DASH (owned by [delete-hls-dash](/quest/0.23/delete-hls-dash.md)).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ include the 9-crate wave (split across two PRs) using direct behavioral/property consolidation with zero `cargo-mutants`.

Approach by crate:

1. **`rs/moq-hls`** (-14k LoC from 23,930L):
   - Prune `src/export/mod.rs:1068-6555` (5,488L/123 tests), `src/import.rs:1352-3406` (2,055L/61 tests), and `src/server/include_tests.rs` (1,463L) where the 4 `klaw` models (`grid/model.rs`, `segments/model.rs`, `driver/model.rs`, `renditions/model.rs`), `conformance.rs` (`ffprobe`), and `hls-player` already cover playlist/segment/LL-HLS invariants. Replace remaining unit piles with **1 playlist/discontinuity/LL-HLS behavioral table test**.
2. **`rs/kixel-net`** (-10k LoC from 26,489L):
   - Prune historical topology unit tests in `route/relay/tests.rs` (2,524L), `route/node/tests.rs` (1,700L), `multicast.rs` (1,606L), and `multi.rs` (1,524L) whose invariants are already proved by 28 Kani proofs (`relay/proofs.rs`), 4 `klaw` models (`multicast_search.rs`, `outbox/tests/model.rs`, `turnover.rs`, `copies.rs`), Agda `route-proof`, and `route-sweep`.
   - **Keep** `route/tests/warm.rs` and `route/tests/warmth.rs` (the warm-routing simulator relied on by [cache-routing/select](/quest/0.23/cache-routing/select.md) and documented in `test/route.md:44`), as well as named `route-bench` ignored tests.
3. **`rs/moq-cli`** (-4.5k LoC from 10,274L):
   - Replace `src/args.rs:1649-3946` (2,298L/78 CLI flag tests) with **1 declarative CLI-parse table test**, trim repetitive cases in `src/publish.rs:1724-4052` (2,329L), and consolidate repetitive cases in `src/main.rs:1458-2133` (`mod tests`, 675L) while preserving unique checks for signal-abandon, listener-auth-refusal, and drain.
   - **Keep** `src/main.rs:395-477` (`mod grant_tests`, 82L testing `moq-cli`'s own `check_publish_grant`, including `--program all` refusal) and never touch production CLI code (`src/main.rs:478-1457`).
4. **`rs/moq-archive`** (-4k LoC from 7,137L):
   - Replace repetitive cases in `consumer/tests.rs` (3,369L/83 tests) and `producer/tests.rs` (2,391L/57 tests) with **1 randomized write/read/seek/truncate property test against an in-memory reference model**, alongside the 2 `klaw` models (`consumer/index/model.rs`, `producer/model.rs`) and `dvr_interop`.
   - **Keep** `consumer/tests.rs`'s `end() == None` replay tests (`consumer/tests.rs:409,463`, relied on by [group-finish-end](/quest/0.23/group-finish-end.md)) and any other tests referenced by [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609) or [archive-store-bench](/quest/0.24/archive-store-bench.md).
5. **`rs/moq-stats`** (-3.5k LoC from 5,950L, 1.37× prod):
   - Consolidate `src/produce.rs:2135-4781` (2,647L/51 tests) and `src/aggregate.rs:1439-3465` (2,027L/47 tests) into **1 rollup/monotonicity/wire-snapshot property test**.
6. **30-day empirical `"good tests"` guardrails (KEEP invariants)**:
   - `rs/moq-hls/src/export/mod.rs`: preserve `a_redeclared_interval_renumbers_nothing` (caught real regressions in 3 Queue runs: [51422171901](https://github.com/moq-dev/moq/actions/runs/51422171901), [51422918563](https://github.com/moq-dev/moq/actions/runs/51422918563), [51419431614](https://github.com/moq-dev/moq/actions/runs/51419431614)) and `a_source_without_a_bitrate_advertises_at_least_what_its_segments_needed`.
   - `rs/kixel-net/src/route/{relay,node}/tests.rs`: preserve `a_reshape_*` and `a_named_request_outside_its_tier_*` invariants (caught bugs across 10+ `azure-arm`/`azure-x64` sessions).
   - `rs/moq-stats/src/produce.rs`: preserve `root_views::*` unread-view linger, bounded-closed-row forgetting, and cache-free invariants (caught bugs in `desktop` sessions).
   - `rs/moq-archive/src/consumer/tests.rs`: preserve `dvr_interop` and `rolling_retention_expires_a_pending_get`.
7. **Validation**: run `just ci` and report per-crate before/after test LoC, test count, runtime, and coverage in `## Validation`.

Public API: none. Wire: none.
