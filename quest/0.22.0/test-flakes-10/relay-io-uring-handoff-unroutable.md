# [M] Fix an io_uring handoff feed becoming unroutable

## Goal

`handoff::sessions_that_stay_on_an_io_uring_relay_keep_the_cluster` in `rs/moq-relay/tests/integration/handoff.rs` keeps the `inward` and `outward` feeds readable across a relay takeover, fixing the route or handoff ordering that once returned `unroutable` instead of the next group on a loaded host. The regression remains deterministic and still fails when the cluster route really disappears.

Non-goals: adding retries or sleeps around `Feed::reads`; raising a timeout; skipping the io_uring test; weakening the feed or handoff assertions; changing public APIs or wire behavior.

## Hosts

- linux - `handoff.rs` is gated by `#![cfg(target_os = "linux")]`, and the handoff socket uses Linux socket handoff and reuseport steering.
- x86_64 - `rs/moq-relay/build.rs` sets `cfg(uring)` for this architecture, and the report is from a loaded x86-64 host.
- aarch64 - `rs/moq-relay/build.rs` also enables io_uring here. The `rs uring` batch in `.github/workflows/suite-tests.yml` inherits that workflow's current `ubuntu-24.04-arm` runner because it has no per-batch override.

`build.rs` also declares riscv64, loongarch64, and powerpc64 io_uring-capable. The regression must remain valid on both the reported x86-64 host and the ARM CI lane.

## Plan

Imported 2026-12-26 from [moq-dev/moq#14270](https://github.com/moq-dev/moq/issues/14270). The sibling tunnel failure in [moq-dev/moq#13968](https://github.com/moq-dev/moq/issues/13968) is closed, but this issue is the non-tunnel session case and owns this quest.

### Code context

- `rs/moq-relay/tests/integration/handoff.rs:1-6` limits this integration file to Linux. `:39-44` declares `Backend::Uring`, and the two io_uring tests at `:494-508` are compiled only with `#[cfg(uring)]` and call `crate::runtime_uring::supported()` before running.
- `rs/moq-relay/tests/integration/handoff.rs:370-391` has `Feed::reads` publish one finished group and loop on `recv_group`. The reported panic at `:381` is the inward reader receiving `unroutable` before the group arrives.
- `rs/moq-relay/tests/integration/handoff.rs:518-628` opts into `kio::clock::host_time()` for real sockets, starts the old relay, peer, publisher, and subscriber, then starts the replacement relay and waits for the peer to leave the old session before reading both feeds again.
- `rs/moq-relay/tests/integration/handoff.rs:550-553` gives the dialing peer a 200 ms `connect.goaway.handover`, so a replacement route delayed past that cap exposes the withdrawal race instead of waiting indefinitely.
- `rs/moq-relay/src/handoff.rs:598-655` starts the predecessor link without waiting, and `took` waits on the link's completion signal before sending `TOOK`. `rs/moq-relay/src/cluster/beside.rs` drops that signal after `session.poll_synced` reports the beside session ready and keeps the link while the old relay drains.

### Approach

1. **Reproduce without loading the host**: run the focused io_uring test on a Linux x86-64 host and the Tokio session sibling. Add temporary route and handoff tracing around `Feed::reads`, the old and new origin route updates, `Handoff::link` and `took`, and `Cluster::link_beside`'s sync signal. Use a targeted yield or delayed route-propagation hook in the test harness to widen the handoff window, never host-wide CPU load. If the focused test no longer reproduces on `main`, identify the fixing change and delete this child instead of changing a passing test.
2. **Pin down the route gap**: establish whether the old relay withdraws the session's route before the beside link has installed it, whether `poll_synced` fires before the relevant route is present, or whether the io_uring worker loses a route update while the socket generation changes. Capture the route identity, hop, and withdrawal or reannounce ordering for the `inward` feed and distinguish a real `StreamError::Unroutable` from a reader that merely needs to wait for a pending update.
3. **Fix the responsible ordering or delivery path**: do not wait for the inward route before sending `TOOK`, because that route cannot reach the successor until the peer receives GOAWAY and reconnects. Instead, fix the path established by step 2. Hold the replacement route's propagation from the peer to the new relay and through the beside link, let the peer's old session close at its existing 200 ms cap, and assert that the current code loses `inward`. The production fix must retain or atomically transfer that route across the handoff gap once the peer reconnects, without extending the cap or accepting a self-route. If the trace instead shows an io_uring update is dropped, repair that delivery path. Preserve the existing behavior where a route that truly ends remains an error. Keep the handoff link alive until the old sessions have left, as the current `Beside` lifecycle requires.
4. **Lock in the regression**: retain the Linux and `#[cfg(uring)]` gates, run the same `keeps_the_cluster(Backend::Uring, [false, false])` topology through the delayed route propagation and cap schedule, and exercise the Tokio sibling with that schedule. `Feed::reads` must fail before the fix when the replacement route is withheld, pass after the fix when the peer reconnects, and still panic on a separate schedule where the route genuinely ends.

Public API: none. Wire: none.

## Closes

- [#14270](https://github.com/moq-dev/moq/issues/14270)
