# [M] Make standby failover timeout an optional duration

## Goal

Standby failover is one optional duration across Rust (`moq-net`), JS (`@moq/net`),
the relay (`moq-relay`), and the CLI (`moq-cli`). Unset means off, zero is rejected
everywhere, and standby lag, rival silence, sweep, and backoff timing no longer
depend on readers' `max_age`.

## Plan

Decided 2026-12-21 (maintainer, [moq-dev/moq#12550#issuecomment-7933992680](https://github.com/moq-dev/moq/pull/12550#issuecomment-7933992680)):

- ✅ Hold [moq-dev/moq#12550](https://github.com/moq-dev/moq/pull/12550) for the
  `0.23` breaking phase because the boolean `standby` shipped on 2026-12-20 in
  `moq-net 0.22.4`, `moq-relay 0.22.4`, and `@moq/net 0.22.2` (rejected: breaking
  the published API during `0.22` additive phase).
- ✅ Rust `moq-net` refuses a zero duration in the setter: `standby` becomes
  private on `origin::Config`, set through
  `with_standby(Duration) -> Result<Self, Error>` and read through
  `standby() -> Option<Duration>`, so `origin::Producer::new` stays infallible
  (rejected: a public field with a fallible `origin::Producer::new`, which its
  150+ call sites would have to handle; a public field that panics on zero).

Rebuild and land this quest through the held PR
[moq-dev/moq#12550](https://github.com/moq-dev/moq/pull/12550), deleting this
quest file (`/quest/0.23/standby-duration.md`) in that PR:

- **Rebase/rebuild on `standby-deadline.md`:** [standby-deadline](/quest/0.22.0/standby-deadline.md)
  lands first in `0.22`, and the held branch (`t3/9fd19958`) is rebuilt on top of
  it. Once the standby timeout is constant for the life of the origin, remove the
  dynamic budget-change handling (`DEFAULT_BUDGET`, `budget()`, `Feed::update()`,
  `TrackWeak::poll_budget`, and their JS equivalents) while keeping
  `standby-deadline.md`'s real-frame-delivery and debt-free deadline logic.
- **Fixes the held branch still needs:**
  - **Restore the 2 s minimum wait for a route to answer:** in `rival::setup`
    (`rs/moq-net/src/model/rival.rs` and `js/net/src/rival.ts`), keep the 2 s
    floor (`max(timeout * 2, 2s)`). The held branch changed `setup` to
    `timeout * 2`, so a `100ms` setting allows only `200ms` and skips healthy
    distant routes.
  - **Treat zero as an error everywhere:** `moq-relay`/`moq-cli` (`0s`) and
    `@moq/net` (`<= 0` throws `RangeError`) already reject zero, while Rust
    `moq-net` reads `Some(Duration::ZERO)` as off in `OriginState::new`. Reject
    zero in `with_standby` instead.
  - **Fix the bare `--cluster-standby` flag** in the CLI example at
    `doc/setup/redundancy.md:81` (pass a duration, e.g. `--cluster-standby 2s`).
  - **Fix the JS doc example's missing `Duration` import** in `doc/lib/js/net.md`
    (use `Moq.Clock.Duration.secs(2)` to match `import * as Moq from "@moq/net"`
    and the rest of the page).
  - **Correct PR #12550's description and metadata:** remove the claim that
    `standby` is unreleased (it shipped on 2026-12-20 in `moq-net 0.22.4`,
    `moq-relay 0.22.4`, and `@moq/net 0.22.2`), mark the PR title breaking (`!`)
    with migration notes, drop the obsolete edit to the deleted
    `quest/0.22.x/route-health/README.md`, and delete this quest file in that PR.

Public API: breaking change to `moq_net::origin::Config::standby`,
`moq_relay::cluster::Config::standby` (`--cluster-standby`, `MOQ_CLUSTER_STANDBY`,
`cluster.standby`), and `@moq/net` `Origin.ProducerOptions.standby` (from boolean
to optional duration, unset = off, zero rejected). Wire: none.

## Required

- [standby-deadline](/quest/0.22.0/standby-deadline.md) - lands first in `0.22`, and the held branch is rebuilt on top of it

## Related

- [moq-dev/moq#12550](https://github.com/moq-dev/moq/pull/12550) - held PR that implements and deletes this quest
