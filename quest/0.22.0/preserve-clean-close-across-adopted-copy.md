# [S] Preserve a group's prior clean close across an adopted replacement copy

## Goal

When a group's copy closes cleanly without a declared `GROUP_END` (bare `FIN`) during a route handover and the reader adopts a replacement copy to check for more frames, a replacement that fails or expires without proving any frame at or past the prior close ends the group cleanly at that cursor instead of failing with `Stream(Old)` (or another copy error), in both `rs/moq-net` and `js/net`. If the replacement proves frames exist at or past that cursor (a later start offset past `closed_at`, or any committed or partially arrived frame at or past `closed_at`), any failure or expiry is genuine loss and must still fail so a known-truncated prefix is never passed off as whole. Restore default `max_age = 0` coverage in `reconnect::tests::a_live_subscription_carries_across_a_handover` (if PR [#14315](https://github.com/moq-dev/moq/pull/14315) has landed) and add Rust and JS handover regressions.

Non-goals:
- Skipping replacement adoption after a bare `FIN` (breaks resuming truncated groups that have more frames on the new route).
- Disabling publisher-side staleness resets under `max_age = 0` (`expiry_while_waiting_for_fin` still requires resetting stale in-flight group streams).
- Masking genuine `Stream(Old)` or copy failures for groups that never closed cleanly or that failed after advancing past the prior clean close.
- Public API or wire changes.

## Plan

Imported 2026-12-26 from [#14364](https://github.com/moq-dev/moq/issues/14364). Surfaced by open PR [#14315](https://github.com/moq-dev/moq/pull/14315), whose `reconnect/tests.rs` worked around the failure with `.with_max_age(None)` and `.with_max(None)`.

### Root cause

Both Rust and JS already end a bare-`FIN` group cleanly "where it closed" when no replacement is found or when waiting for a replacement outlasts the drift budget, but both forget that prior clean close the moment a replacement copy is adopted:

- **Rust** (`rs/moq-net/src/model/group/consumer.rs`):
  - `Carry` (`:71-106`) tracks `recover`, `ride`, `finishing`, `deferred`, `failed`, and `unread`, with no record of a prior clean close.
  - `poll_resumed` (`:605-760`) checks `let closed = short && !past;` (`:709`) and falls back to `self.let_go(); return res;` when `self.replacement(cause, waiter)` returns `Err` (`:726-729`) or expires while `Pending` (`:737-754`), but loses `closed` at `self.adopt(replacement)` (`:757`, `:891-905`).
  - Once the replacement copy is adopted, if the publisher resets it as stale (`Stream(Old)` under default `max_age = 0`) or it stalls and hits `poll_expiry` (`:637`, `if self.expired { return res; }`), `poll_resumed` returns `Err(Stream(Old))` instead of clean `Ok(None)`.
- **JS** (`js/net/src/group.ts`):
  - `Consumer` (`:1478-1540`) sets `#ended = true` in `#end()` (`:1841-1853`) only when `#continues` / `#resume({ kind: "closed" })` gives up before adopting.
  - Once `#resume` (`:2059-2111`) calls `#adopt` (`:2109`, `:2128-2169`), `#state` switches to the replacement copy. If that copy then fails (`#readFrame` `:2428-2441`, `#resume` `:2077-2080`, `readable` `:2345`) or expires (`#expire` / `#stale` `:1959-1977`), the consumer fails with the replacement's error instead of ending cleanly.

### Approach

Keep Rust and JS in sync in the same PR (cross-package sync):

1. **Rust (`rs/moq-net/src/model/group/consumer.rs`)**:
   - Model the prior clean-close lifecycle as one enum on `Carry` (cloned in `Carry::clone`, e.g. `Closed { Pending(usize), Final(usize) }`, included in `resumes()`): enter `Pending(index)` when adopting a replacement on `Cause::Closed` with `closed == true` (`short && !past`), and preserve `Pending(index)` across chained re-adoptions (`A -> B -> C`) only while no replacement has proven any frame at or past `index`.
   - Drop `Pending(closed_at)` as soon as any adopted replacement proves frames exist at or past `closed_at`: either it starts past `closed_at` (`offset > closed_at`, returning `Lagged`), it holds any committed or partially arrived frame at or past `closed_at` (`state.next_index > closed_at`), or it delivers a valid frame at `closed_at` (`Poll::Ready(Ok(Some(_)))` in `poll_resumed`, after the `self.adopted` sparse check). Once `Pending` is cleared, any failure or expiry is genuine loss and must fail.
   - When the replacement fails or expires while `Pending(closed_at)` still holds AND the current copy proves no frame at or past `closed_at` (`state.offset <= closed_at && state.next_index <= closed_at`) (covering `!recover.wants(...)`, `self.replacement(...)` returning a non-`Lagged` `Err`, `Poll::Pending` + expired, and `self.expired` at `:637` after `poll_expiry`, while avoiding setting terminal `self.expired = true` / `delivery.stale_under` / `stats.stale` when `Pending(closed_at)` rescues the read), transition to `Final(closed_at)`, drop `carry.recover` (`let_go()`), release track demand (`expiry.ended()`), and return `Poll::Ready(Ok(None))` (so `poll_finished` returns `Ok(position)`).
   - Once in `Final(closed_at)`, every subsequent `read_frame`, `next_frame`, `read_batch`, or `poll_finished` call (including on clones) returns `Ok(None)` / `Ok(position)` cleanly without re-reading the failed replacement's `Outcome::Aborted`.
   - Keep `closed_past()` failure semantics intact when copy A never closed cleanly at `index`.

2. **JS (`js/net/src/group.ts`)**:
   - Replace `#ended: boolean` on `Consumer` with a single union field mirroring the Rust enum (e.g. `#close?: { kind: "pending"; at: number } | { kind: "final" }`), eliminating impossible combined states per `AGENTS.md` / `REVIEW.md`.
   - Enter `{ kind: "pending", at: index }` when `#resume({ kind: "closed" }, ...)` adopts a replacement copy at `this.#index()` (only when `this.#delivered <= this.#state.total.peek()`), preserving it across chained re-adoptions only while no replacement proves frames at or past `at`.
   - Clear `{ kind: "pending", at }` (returning to `undefined`, open) as soon as a replacement proves frames exist at or past `at`: `#adopt` encounters `next.index > index` (later start: keep failing with `cannot resume at frame ${index}` rather than rescuing), the replacement already holds any committed or in-flight frame at or past `at` (`this.#state.frameCount > at` or `this.#state.offset > at`), or `#readBufferedFrame` (`:2207-2273`) delivers a frame/header at `index >= at`.
   - When the replacement fails (`closed instanceof Error` with no further recovery, or `#resume` rejecting on `cause.kind === "failed"`) or expires (`#expire` / `#stale` in `#readFrame` and `readable`) while `#close?.kind === "pending"` AND the replacement proves no frame at or past `#close.at` (`this.#state.offset <= at && this.#state.frameCount <= at`), transition `#close` to `{ kind: "final" }`, clear `#recover`, call `#abandon()` and `#refresh()`, and end cleanly instead of calling `#fail(...)` or throwing.
   - Ensure `#close?.kind === "final"` takes precedence over the failed replacement's `#state.closed` error across `#makeClosed`, `#done`, `#failed`, `done`, `tryReadFrame`, `readable`, and `#readFrame` so `group.closed`, `group.done`, and subsequent reads all report a clean close (`null` / `undefined`).

3. **Tests and verification**:
   - **Rust unit/model tests** (`rs/moq-net`):
     - Copy A delivers frames and closes with bare `FIN` (no `GROUP_END`), route hands over, copy B is adopted and reset with `Stream(Old)` with no frame at/past `closed_at` (and a second case where copy B stalls and expires under the reader's drift budget) -> reader ends cleanly with all frames from A; subsequent `read_frame` and `poll_finished` calls (and clones) also return clean EOF.
     - Copy A closes with bare `FIN`, copy B is adopted and delivers a frame past `closed_at`, and *then* fails/resets `Old` -> reader MUST fail with that error (genuine loss).
     - Copy A closes with bare `FIN` at frame 3, copy B starts at frame 5 (`offset > closed_at`, `Lagged`) -> reader MUST fail, never returning clean EOF.
     - Copy A closes with bare `FIN` at frame 3, copy B has frame 3 committed or partially arrived (`next_index > closed_at`) and then resets/evicts before delivery -> reader MUST fail, never passing a truncated prefix off as whole.
     - Copy A never closed cleanly (stalled/aborted), copy B is adopted and resets `Old` -> reader MUST fail with `Stream(Old)` (genuine `Old` detection preserved).
     - Chained handover `A (bare FIN) -> B (adopted, fails with no frame past closed_at) -> C (adopted, fails)` ends cleanly, and `A (bare FIN) -> B (adopted, fails) -> C (adopted, delivers extra frame then finishes)` delivers the extra frame.
   - **Reconnect simulation & real-transport witness**:
     - If [#14315](https://github.com/moq-dev/moq/pull/14315) has landed (`rs/moq-net/src/reconnect/tests.rs:297-312, 2058-2075`), restore `Default::default()` subscription and default `max_age` in `a_live_subscription_carries_across_a_handover` (or add a default-budget permutation alongside unlimited) covering all 4 `(fallback, uplink)` pairs under `KIO_SIM_SEED=1` and a multi-seed sweep, and verify over a real transport (`qmux` / `moq-tokio` relay path) as well as simulation.
   - **JS tests** (`js/net`):
     - Add matching handover regressions in `js/net/src/group.test.ts` / `resume.test.ts` covering: bare-`FIN` copy A -> adopted copy B reset `Old` with no frame past `at` -> clean end (`readFrame`, `closed`, `done`); adopted copy B expiring on stall -> clean end; adopted copy B starting past `at` (`next.index > index`) -> throws; adopted copy B resetting after partially receiving frame `at` -> throws; adopted copy B delivering a frame past `at` then failing -> throws; non-closed copy A -> adopted copy B reset `Old` -> throws `Old`.
   - Run `just ci`, `just test interop --all`, `just api-diff --deny --changed=origin/main`, the resumed reader checks (`rs/moq-net/verify/README.md`), and `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`, updating the model or its sync commit if the new clean-close transition requires it, since `Consumer::poll_resumed` is in its coverage table).

Public API: none. Wire: none.

## Closes

- [#14364](https://github.com/moq-dev/moq/issues/14364)

## Related

- [Stop Writer::drop from resetting cleanly finished streams on real transports](/quest/0.22.0/writer-finish-drop-reset.md) - open PR [#14315](https://github.com/moq-dev/moq/pull/14315) surfaced this handover failure and worked around it in `rs/moq-net/src/reconnect/tests.rs`
