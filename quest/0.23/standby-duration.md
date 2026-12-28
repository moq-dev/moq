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

Implement against the redesigned `rattle/health_monitor` + `moq_net::origin::Config` + `moq-relay` + `moq-cli` + `@moq/net` surface (carrying over the settled rules from the held PR [moq-dev/moq#12550](https://github.com/moq-dev/moq/pull/12550), whose legacy `model/rival.rs` and `js/net/src/rival.ts` edits are superseded by [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) and [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md)), deleting this quest file (`/quest/0.23/standby-duration.md`) in that PR:

- **Wire the constant optional standby duration into `rattle/health_monitor` and `origin::Config`:**
  - Make `standby` private on `origin::Config`, configured via `with_standby(Duration) -> Result<Self, Error>` (rejecting `Duration::ZERO` everywhere across Rust, `moq-relay`/`moq-cli`, and `@moq/net`) and read via `standby() -> Option<Duration>`, passing the constant duration into `HealthMonitor` with zero dynamic budget-change machinery.
  - **Preserve the 2 s minimum wait for a route to answer:** in `rattle/health_monitor` (and `@moq/net`), keep the 2 s floor (`max(timeout * 2, 2s)`) so a `100ms` standby setting does not skip healthy distant routes.
  - **Fix the bare `--cluster-standby` flag** in the CLI example at
    `doc/setup/redundancy.md:81` (pass a duration, e.g. `--cluster-standby 2s`).
  - **Fix the JS doc example's missing `Duration` import** in `doc/lib/js/net.md`
    (use `Moq.Clock.Duration.secs(2)` to match `import * as Moq from "@moq/net"`
    and the rest of the page).
  - Mark the PR title breaking (`!`) with migration notes and close/supersede held PR `#12550` cleanly once merged.

Public API: breaking change to `moq_net::origin::Config::standby`,
`moq_relay::cluster::Config::standby` (`--cluster-standby`, `MOQ_CLUSTER_STANDBY`,
`cluster.standby`), and `@moq/net` `Origin.ProducerOptions.standby` (from boolean
to optional duration, unset = off, zero rejected). Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - replaces `rival.rs` / `standby.rs` with `rattle/health_monitor` so standby duration lands once
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - lands redesigned `js/net` before wiring `Origin.ProducerOptions.standby`

## Related

- [moq-dev/moq#12550](https://github.com/moq-dev/moq/pull/12550) - held PR that implements and deletes this quest
