# [S] Recover payload stalls on standby when readers ask no max age

## Goal

With `origin::Config::standby` enabled, a reader asking no `max_age` (`Subscription::default()`) recovers a live payload stall on the standby route within the 2 s default budget in both Rust `moq-net` and JS `@moq/net`, verified in `route_health.rs` and JS standby tests.

Non-goals: changing `DEFAULT_BUDGET` (2 s), requiring readers to pass an explicit `max_age` to benefit from standbys, or changing cross-identity standby policy.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12378](https://github.com/moq-dev/moq/issues/12378) (found while writing cross-identity standby tests in [PR #12326](https://github.com/moq-dev/moq/pull/12326)).

Repro: in `rs/moq-net/tests/integration/route_health.rs`, changing `subscribe` from `track::Subscription::default().with_max(budget)` to `track::Subscription::default()` makes `route_health::a_standby_recovers_a_payload_stall_within_its_budget` fail with `Upstream: E went 10s without a frame, past its budget 2s` even though `standby::budget(Duration::MAX)` maps to `DEFAULT_BUDGET` (2 s) in both `rs/moq-net/src/model/standby.rs:42-47` and `js/net/src/standby.ts:51-53`.

Approach:
- Trace why a `Subscription::default()` reader fails to trigger standby failover or fails to read the stalled group after failover in `rs/moq-net` (`origin.rs` `poll_budget`, `front.rs`, `standby.rs`, `resume/` switch/recovery) and check the mirrored path in `js/net` (`standby.ts`, `resume.ts`, `origin.ts`).
- Fix the root cause across both Rust `moq-net` and JS `@moq/net` (per `AGENTS.md` cross-package sync) so a reader with no `max_age` still moves to the standby route within `DEFAULT_BUDGET` (2 s) and reads the stalled group cleanly.
- Add regression tests covering `Subscription::default()` (no `max_age`) payload-stall recovery in `rs/moq-net/tests/integration/route_health.rs` and the mirrored JS standby tests (`js/net/src/standby.test.ts` / `js/net/src/resume.test.ts`).

Public API: none (enforces documented `standby::DEFAULT_BUDGET` behavior). Wire: none.

## Closes

- [#12378](https://github.com/moq-dev/moq/issues/12378)
