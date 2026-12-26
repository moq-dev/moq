# [M] Support dynamic Addrs updates on moq-tokio::Connection

## Goal

Allow callers of `moq-tokio`'s reconnecting `Connection` (and mirror the equivalent live target update on `moq_net::Reconnect` and `@moq/net` `Connection` where applicable) to update target `Addrs` in place (such as from DNS/service-discovery refreshes or topology changes) with optional preferred-target failback when a higher-priority address becomes available, so long-lived embedders do not tear down and recreate connections or duplicate supervision tasks when targets change.

Non-goals: replacing `moq-tokio`'s `Client::connect` signature (breaking changes wait for `0.23`), adding a polling DNS loop inside `moq-tokio` (the caller feeds updated `Addrs` from its own discovery source), or exposing dynamic multi-address failback in `moq-ffi` until a binding caller needs it.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Add dynamic `Addrs` updates with optional preferred-target failback in `0.22.x` alongside [Expose retry_from_startup across moq-tokio, moq-ffi, and @moq/net](/quest/0.22.x/reconnect-retry-from-startup.md) so downstream target-supervising loops (`moq-dev/moq.pro` and `kixel-ai/kixel.ai`) can replace outer connection teardown/recreation with in-place target updates (rejected: `retry_from_startup` only; deferring live target updates to `0.23`).

Verified state on `main` (`7ae570519b`):
- `rs/moq-tokio/src/connect.rs:124-156`: `Addrs` is a non-empty ordered list of `Addr` (each optionally pinned to resolved `SocketAddr`s), passed once to `Client::connect(addrs)` and held fixed for the connection's lifetime.
- `rs/moq-net/src/reconnect.rs`: `Reconnect<T: Target>` owns the target list (`targets: Vec<T>`), walks it on dial failures, and already handles smooth handover when switching sessions (as on GOAWAY redirects).
- `rs/moq-tokio/src/connection.rs:1217-1295, 1897-2069`: `Connecting` and `Connection` expose live controls (`tokens()`, `auth()`, `monitor()`, `drain()`), but have no way to update `Addrs` after `connect()`.
- `js/net/src/connection/index.ts` and `js/net/src/connection/reload.ts`: `@moq/net`'s `Connection` already accepts a reactive `url: Getter<URL | undefined>` signal, though switching `url` tears down and starts a fresh sequence rather than supporting ordered fallback lists or smooth handover.

Implementation guidance:
- **Core state machine (`rs/moq-net/src/reconnect.rs`)**:
  - Add an additive method on `Reconnect<T>` (e.g. `set_targets(&mut self, targets: Vec<T>)` or `update_targets(targets, switch_policy)`) that replaces the candidate target list without destroying the `Reconnect` policy, its `auth::Handle`, its `Dials` queue, or its bandwidth `Allocator` reservations.
  - Define exact transition semantics cleanly as an enum (no sentinel values, per `REVIEW.md` -> State):
    - If the currently live session's endpoint is still in `targets` and policy does not require failback to an earlier preferred target, keep the live session undisturbed and use the new `targets` on the next redial.
    - If the currently live session's endpoint was removed from `targets`, or if preferred-target failback is enabled and a strictly higher-priority target was added/changed ahead of the current one, trigger a handover (or smooth redial) to the updated `targets`, reusing `Reconnect`'s existing handover machinery so live subscriptions stay up until the replacement connects (subject to `Handover` window).
    - If currently backing off between failed dials, wake immediately and reset the walk to the new `targets`.
  - Keep `Reconnect`'s state machine deterministic and cover all new transitions in `rs/moq-net/src/reconnect/model.rs` (exhaustive `klaw` model checks) and unit tests.
- **`moq-tokio` surface (`rs/moq-tokio/src/connection.rs`, `rs/moq-tokio/src/connect.rs`, `rs/moq-tokio/src/client.rs`)**:
  - Add `Connection::set_addrs(&self, addrs: impl Into<Addrs>)` and `Connecting::set_addrs(&self, addrs: impl Into<Addrs>)` (and optionally a `watch::Receiver<Addrs>` / builder hook or preferred-target failback toggle on `connect::Config` / `Client`, e.g. `with_failback(bool)` or a typed `TargetSwitch` enum, keeping all additions strictly additive under `just api-diff --deny`).
  - Route `set_addrs` through the connection driver channel into `Reconnect::set_targets`, preserving `Addr::pinned` security invariants (pinned addresses still refuse peer GOAWAY redirects, while local `set_addrs` updates from the caller are authoritative).
  - Verify `just api-diff --deny` stays clean.
- **Cross-package parity check (`js/net/`)**:
  - Check whether `@moq/net` `Connection` needs a matching additive capability or whether its reactive `url: Getter<URL | undefined>` already covers single-URL updates; if adding smooth handover on `url` change or multi-target fallback is cleanly additive without breaking `js/net/api/index.api.md`, mirror the target-update semantics there, otherwise document why browser `Connection` uses reactive `url` signals and keep `js/net` aligned.
- **Tests & docs**:
  - Test live target swap (removed current target hands over smoothly without dropping origin handles), non-disruptive fallback-list update (active session stays untouched), preferred-target failback (switches from fallback back to restored primary), and immediate wakeup from backoff on `set_addrs`.
  - Document in `doc/lib/rs/moq-tokio.md` and `rs/moq-tokio/src/connection.rs`.
- **Downstream follow-ups**:
  - Once released, `moq-dev/moq.pro` (`rs/common/src/dial.rs`) and `kixel-ai/kixel.ai` (`rs/kixel/src/link.rs`) can replace custom target-supervision and failback loops with `Connection::set_addrs`.

Public API: additive (`Reconnect::set_targets`, `Connection::set_addrs`, `Connecting::set_addrs`, and typed failback configuration in `moq-net` / `moq-tokio`). Wire: none.

## Related

- [Expose retry_from_startup across moq-tokio, moq-ffi, and @moq/net](/quest/0.22.x/reconnect-retry-from-startup.md) - companion reconnect primitive for surviving initial dial failures
- [Design moq-tokio Connection live-state monitoring and explicit redial](/quest/0.23/tokio-connection-monitor-live-spike.md) - complementary `0.23` `Connection` control surface
- [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23/reconnect-mode-enum.md) - `0.23` reconnect config cleanup
