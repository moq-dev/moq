# [M] Spike: Stateful Monitor watch cursors, atomic Connection::live snapshot, and Connection::redial in moq-tokio

## Goal

Implement as a spike in `0.23` and evaluate after implementation whether three targeted cleanups on `moq_tokio::Connection` and `Monitor`, while **keeping `Connecting` intact** (PR [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979) deliberately added `Connecting` so callers cannot skip `.established().await` and silently miss bad URLs or refused credentials), eliminate real misuse and downstream wrapper boilerplate:

1. Replace raw `u64` revision tokens on `Monitor::state_changed(after: u64)` and `Monitor::lifecycle_changed(after: u64)` (where passing `revision` to `lifecycle_changed` or `lifecycle_revision` to `state_changed` silently stalls or spin-loops) with stateful watch cursor handles (`monitor.watch()` / `monitor.lifecycle()`).
2. Replace `Connection`'s six separate racing `Option` getters (`version()`, `transport()`, `observed_address()`, `peer_identity()`, `draining()`, `consume_broadcast()`) with an atomic `connection.live() -> Option<Live>` snapshot read under one lock.
3. Add `Connection::redial()` so callers can trigger an immediate wake/redial on network change without tearing down and rebuilding the `Connection` (eliminating manual redial wrappers in downstreams such as `kixel-ai/code` and `moq-dev/studio`).

Because this is an **API-shape spike**, build the full change in a draft PR, evaluate the real before/after diff and ergonomics across workspace callers (`moq-relay`, `moq-cli`, `moq-gst`, `moq-ffi`, `moq-tokio` tests), and pause for a maintainer keep/revise/drop verdict before merging (never auto-merge).

Non-goals: removing `Connecting` (preserving PR [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979)), updating retiring hand-written `js/net` ([retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), or duplicating [reconnect-mode-enum](/quest/0.23/reconnect-mode-enum.md).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` API & boundary redesign audit):

- ✅ Keep `Connecting` as-is (do not revert PR [moq-dev/moq#9979](https://github.com/moq-dev/moq/pull/9979)) and spike `Monitor` stateful watch cursors + atomic `Connection::live()` snapshot + `Connection::redial()` in `0.23`, skipping retiring hand-written `js/net` (rejected: removing `Connecting`; skipping `redial()`; dropping the cleanup altogether).
- ✅ Treat this API shape as a spike and evaluate whether the real implementation is a clear net improvement before merging or dropping.

Steps:

1. **Stateful `Monitor` watch cursors (`rs/moq-tokio/src/connection.rs`)**:
   - Replace `state_changed(after: u64)` / `lifecycle_changed(after: u64)` and public `Observation::{revision, lifecycle_revision}` tokens with cursor handles (e.g., `Monitor::watch(&self)` and `Monitor::lifecycle(&self)`, or `Monitor` holding its own cursor with `.changed().await` / `.poll_changed(waiter)` alongside `.current()`), matching `Monitor::presence_changed(&mut self)` which already tracks its cursor internally.
   - Verify no caller can mix full-state vs lifecycle-only cursors or forget to advance the token.
2. **Atomic `Connection::live() -> Option<Live>` (`rs/moq-tokio/src/connection.rs`)**:
   - Group the live-session properties (`version`, `transport`, `observed_address`, `peer_identity`, `draining`, `consume_broadcast`, `stats`) onto a `Live` handle snapshotted under one lock from `Connection::live(&self) -> Option<Live>`, removing the 6+ individually locking `Option` getters on `Connection` (and unifying with `Monitor::snapshot()` where it overlaps).
3. **`Connection::redial(&self)` (`rs/moq-tokio/src/connection.rs`, `rs/moq-net/src/reconnect.rs`)**:
   - Wire a wake/redial signal into the reconnect loop so a caller observing a network change or fresh credential can interrupt backoff (or force a replacement dial) immediately without dropping `Connection`, checking TLA+ / `klaw` reconnect invariants.
4. **Migrate workspace callers and verify**:
   - Update `moq-relay`, `moq-cli`, `moq-gst`, `moq-ffi`, `libmoq`, and `moq-tokio` tests/examples.
   - Run `just check` and `just test interop --all` if `moq-ffi` changes.
5. **Post-implementation evaluation (required before merging)**:
   - Report in the draft PR: net LOC delta, before/after diffs of real monitor/connection callers, whether `Connection::live()` feels ergonomic or adds ceremony for single-field reads (`conn.live().map(|l| l.version())`), and whether `redial()` integrates cleanly with the reconnect state machine.
   - Add a `Maintainer:` decision under PR `## Waiting` (keep all / keep a subset / revise / drop and close). Do not merge until the maintainer signs off on the implemented shape.

Public API: breaking in `moq-tokio` (and additive `redial()` in `moq-net`/`moq-tokio`; spike in `0.23`, evaluated by maintainer before merging or closing). Wire: none.

## Related

- [Replace reconnect::Config.once with an explicit Mode enum](/quest/0.23/reconnect-mode-enum.md) - sibling `0.23` reconnect config cleanup
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - retires hand-written `js/net` in `0.23`
- [Read reconnect policy state from a snapshot](/quest/0.24/connect-policy-state.md) - internal reconnect policy cleanup
