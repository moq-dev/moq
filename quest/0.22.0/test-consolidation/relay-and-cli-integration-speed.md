# [L] Consolidate and speed up moq-relay and moq-cli integration suites

## Goal

Cut ~220-265 slot-seconds per PR across `rs/moq-relay/tests/integration/` (342.5 slot-s outside `auth_lifetime.rs`, 15.2% of the Rust workspace) and `rs/moq-cli/src/integration/` + `rs/moq-cli/src/rtsp/test.rs` (63.7 slot-s outside `adapt.rs`) by collapsing redundant per-test relay/subprocess launches and replacing real wall-clock negative-control sleeps with event checks, while preserving every empirically proven bug-catching contract.

Non-goals: touching `rs/moq-relay/tests/integration/auth_lifetime.rs` or `rs/moq-relay/src/` (owned by [moq-relay](/quest/0.22.0/test-consolidation/moq-relay.md)), `rs/moq-relay/tests/drills.rs`, `rs/moq-cli/src/args.rs` / `publish.rs` / `main.rs` (owned by [hls-kixel-archive-stats-cli](/quest/0.22.0/test-consolidation/hls-kixel-archive-stats-cli.md)), `rs/moq-cli/src/integration/adapt.rs` (owned by [cli-adapt-event-driven](/quest/0.22.0/test-flakes-9/cli-adapt-event-driven.md)), or doing the full Vango `Manual`-clock rewrite (owned by [strict-tests/relay](/quest/0.24/strict-tests/relay.md) and [strict-tests/cli](/quest/0.24/strict-tests/cli.md)).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ consolidate redundant integration startups and cut real wall-clock sleeps in `moq-relay::integration` and `moq-cli` `integration/` + `rtsp` now in `0.22.0` to reclaim ~220-265 slot-s/PR and shrink the `0.24/strict-tests` rewrite surface (rejected: pulling `0.24/strict-tests/{relay,cli}` forward wholesale; deferring until `0.24`).

Measured local baseline (`azure-arm`, `quest gate sh/rs/select.sh test --all`):

- `moq-relay::integration`: 352.87 slot-s across 282 tests (1.25 s/test): `handoff` 66.19s (13), `refusals` 32.07s (12), `shutdown_signal` 27.88s (8), `embed` 22.05s (16), `bitrate_caps` 22.01s (8), `drain_dialed` 20.75s (5), `startup` 14.55s (8), `runtime_workers` 11.41s (5), `peer_limits` 10.80s (6), `tunnels` 9.67s (5), `wire_stats` 7.69s (4), `implementation` 7.21s (2), `tls_metrics` 6.29s (2).
- `moq-cli::bin/moq`: `integration::report` 14.23s (3), `integration::grant` 13.23s (7), `integration::files` 9.01s (2), `integration::identities` 9.5s (3 versions), `integration::listen` 4.32s, `rtsp::test::a_pull_applies_its_live_edge_limit` 7.33s.

Approach:

1. **`rs/moq-relay/tests/integration/`** (-180 to -220 slot-s, ~4.5k LoC):
   - Profile the top modules (`handoff`, `refusals`, `shutdown_signal`, `drain_dialed`, `embed`, `bitrate_caps`, `startup`) first to confirm per-test cost breakdown.
   - Replace real wall-clock negative-control waits with event/barrier checks or shorter bounded drain windows where real time is still needed: `drain_dialed.rs:362` (2 s wait expecting `withdrawn.is_err()`) and `:404` (500 ms wait expecting `early.is_err()`), and `shutdown_signal.rs:34` (`DRAIN_TIMEOUT = 1s` across 8 tests).
   - Consolidate redundant per-case relay and subprocess startups in `refusals.rs` (12 relays), `embed.rs` (16 relays), `startup.rs` (8 `moq-relay` process spawns), `runtime_workers.rs`, `wire_stats.rs`, `tls_metrics.rs`, `egress.rs`, and `implementation.rs` into shared-relay multi-assertion scenarios where each assertion is independent.
   - **Empirical `"good tests"` guardrails (KEEP)**: preserve `cluster_close::a_relay_shutdown_closes_its_cluster_dials` (caught regressions in merge-queue CI and 4 transcript bug sessions), `handoff::a_killed_relay_s_clients_are_reset_by_the_one_it_replaced` (merge-queue CI), `quic_sim::*` (2x Nightly findings), `stats_cache::stats_keep_cache_capacity_under_rejoins`, and `fault_schedules`. Retain hidden deprecated-config refusal checks per [remove-deprecated-apis](/quest/0.23/remove-deprecated-apis.md).
2. **`rs/moq-cli/src/integration/` and `rs/moq-cli/src/rtsp/test.rs`** (-40 to -45 slot-s, ~0.8k LoC):
   - `rs/moq-cli/src/integration/report.rs:14-160`: replace the 5-second wall-clock paced clip (`PACE = 150ms`) + `--linger 2s` (7.17s + 5.37s + 1.70s) with a short clip and short linger (or an in-process `Manual`-clock import/export run) while keeping one subprocess report-framing check.
   - `rs/moq-cli/src/rtsp/test.rs:8-41` (`a_pull_applies_its_live_edge_limit`, 7.33s): replace the 2-second real-time negative-control sleep (`:34`) and 33 ms camera pacing with a fast event/frame-count check.
   - `rs/moq-cli/src/integration/identities.rs` (7.1s across `ietf22`, `lite07`, `lite06`): run the nested-end subprocess check once on `lite07` (protocol-version differences belong in `moq-net` unit/interop tests).
   - Consolidate repetitive subprocess setups in `grant.rs` (13.23s) and `files.rs` (9.01s) without dropping `export::the_same_identity_within_the_follow_continues` (`rs/moq-cli/src/integration/export.rs:539`, caught bugs in 2 transcript sessions).
3. **Validation**: run `just ci` (via `quest gate`), reporting before/after test count, LoC, slot-seconds for `moq-relay::integration` and `moq-cli::bin/moq`, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Consolidate rs/moq-relay cluster, auth, config, and web test bloat](/quest/0.22.0/test-consolidation/moq-relay.md) - sibling quest owning `auth_lifetime.rs` and `rs/moq-relay/src/`
- [Consolidate tests in moq-hls, kixel-net, moq-cli, moq-archive, and moq-stats](/quest/0.22.0/test-consolidation/hls-kixel-archive-stats-cli.md) - sibling quest owning `moq-cli` unit tests
- [Narrow moq-cli adapt link once frames reach open rate](/quest/0.22.0/test-flakes-9/cli-adapt-event-driven.md) - owns `rs/moq-cli/src/integration/adapt.rs`
- [Relay tests stop waiting on real time](/quest/0.24/strict-tests/relay.md) - later full Vango rewrite shrunk by this quest
- [CLI tests stop waiting on real time](/quest/0.24/strict-tests/cli.md) - later full Vango rewrite shrunk by this quest
