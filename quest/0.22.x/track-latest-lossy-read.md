# [S] Add lossy frame reading to moq_net::track::Ordered and align @moq/net

## Goal

Add an additive lossy frame reader (`poll_read_frame` / `read_frame`) on `moq_net::track::Ordered` in Rust, mirroring `@moq/net`'s `Track.Ordered.readFrame()` and tightening JS/Rust parity around superseded (`Old`) and shed (`Evicted`) groups, so latest-value, snapshot, and token-renewal subscribers in Rust and JS read frames across groups without matching on `StreamError::Old` / `StreamError::Evicted` (`StreamCode.Old` / `StreamCode.Evicted`).

Non-goals: changing `group::Consumer::read_frame` error semantics (strict group readers still see `Old` and `Evicted` as errors), altering `MoqTrackConsumer::read_frame`'s documented first-frame-per-group behavior in `0.22.x`, or changing wire protocol behavior.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Add an additive lossy frame reader on `moq-net`'s track consumer (`track::Ordered`) and align `@moq/net` (`Track.Ordered`) in `0.22.x` so callers reading latest-value/renewal tracks stop matching `StreamError::Old` / `StreamError::Evicted` (`StreamCode.Old` / `StreamCode.Evicted`) for control flow (rejected: adding a `GroupRead::Superseded` enum on `group::Consumer`; dropping).

Verified state on `main` (`7ae570519b`):
- `js/net/src/track.ts:10652-10688, 11006-11016`: `Track.Ordered.readFrame()` already exists in JS, reading frames across groups in key order and returning `{ group: bigint; frame: number; payload: Uint8Array; timestamp?: Time.Timestamp } | undefined` while skipping failed groups and only throwing if the track itself ended with an error.
- `rs/moq-net/src/model/track/ordered.rs`: `track::Ordered` has `poll_next_group` / `poll_next_item` (plus `async` wrappers), but no `poll_read_frame` / `read_frame` method.
- `rs/moq-ffi/src/consumer.rs:676-696, 820-835`: `moq-ffi` had to hand-roll a first-frame-only `poll_read_frame` loop over `Ordered` that drops failed/empty groups.
- Downstream Rust and JS callers (`kixel-ai/kixel.ai` `rs/kixel-fn-node/src/lib.rs:728`, `rs/kixel/tests/common/connector.rs:81`, `moq-dev/studio` `js/join/src/renew.ts:55`, and `moq-dev/hang.live`) manually catch `StreamError::Old` / `StreamError::Evicted` (`StreamCode.Old`) around `recv_group` / `read_frame` loops, violating `AGENTS.md`'s "Never match on errors".

Implementation guidance:
- **Rust (`rs/moq-net/src/model/track/ordered.rs` & `rs/moq-net/src/model/track.rs`)**:
  - Add a public frame record (e.g. `track::OrderedFrame` or `track::Frame` carrying `pub group: u64`, `pub index: usize`, `pub frame: crate::frame::Frame`, mirroring JS's `{ group, frame, payload, timestamp }` cleanly without colliding with `crate::frame::Frame`).
  - Add `Ordered::poll_read_frame(&mut self, waiter: &kio::Waiter) -> Poll<Result<Option<...>>>` (with `#[cfg_attr(feature = "async", kio::wrapper)]` generating `pub async fn read_frame(&mut self)`).
  - Hold the in-progress `group::Consumer` (and its next frame index) on `Ordered` so cancelling a poll preserves cursor state, mirroring `js/net`'s `#frameGroup`:
    - Acquire the next group through `Ordered`'s existing cursor when no group is active; return `Ok(None)` cleanly on track end or `Err(err)` when the track itself ended with an error.
    - Read the next frame from the active group via `group.poll_read_frame(waiter)`.
    - On `Ok(Some(frame))`, return it with its group key and frame index.
    - On `Ok(None)`, drop the exhausted group and loop to the next group.
    - On `Err(_)` from a single group (including `StreamError::Old` / `StreamError::Evicted` when a newer group supersedes or sheds it, or an open group aborted when the track aborts), simply drop the failed group and loop back to `poll_next_group(waiter)`. Do NOT short-circuit by inspecting the track's closed error immediately: `moq-net` guarantees draining consumers still receive any newer already-finished groups before the track's abort error (`rs/moq-net/src/model/track/producer.rs:1430-1433`), so looping to `poll_next_group(waiter)` (as `rs/moq-ffi/src/consumer.rs:686-694` already does) drains finished groups first and surfaces the track error once drained.
  - Check interaction between `poll_read_frame` and `poll_next_group` / `poll_next_item` on the same `Ordered` (document clearly that they share the cursor, dropping or finishing any partially read group cleanly if interleaved).
- **JS (`js/net/src/track.ts`, `js/net/api/index.api.md`)**:
  - Audit and align `Track.Ordered.readFrame()` (`js/net/src/track.ts:10652-10688`) with the Rust drain-before-abort rule: remove the premature `this.#state.closed.peek()` short-circuit on group error so `#readFrame()` drops the failed group and loops back to `this.#nextGroup()`, delivering any newer already-finished groups before throwing the track's abort error, and verify identical semantics for superseded (`StreamCode.Old`), evicted (`StreamCode.Evicted`), empty, and aborted groups vs. track-level aborts, cancellation, and live budget (`Duration.ZERO`).
  - If single-string latest-value readers (such as token renewals or JSON snapshots) benefit from an additive convenience or clearer JSDoc showing `broadcast.track(name).subscribe().ordered().readFrame()`, document it in `js/net/src/track.ts` and `doc/lib/js/net.md` (and check `just api-diff --deny`).
- **Tests & docs**:
  - Add deterministic unit tests in `rs/moq-net/src/model/track/test.rs` and `js/net/src/track.test.ts` covering: multi-frame groups in order, empty groups skipped, a group superseded (`Old`) mid-read seamlessly advancing to the newer group, a shed (`Evicted`) group seamlessly advancing, an aborted open group still draining a newer already-finished group before surfacing the track abort error, and poll/promise cancellation preserving state.
  - Document the pattern in `rs/moq-net/src/model/track/ordered.rs`, `doc/lib/rs/moq-net.md`, and `doc/lib/js/net.md`.
- **Downstream follow-ups**:
  - Once released, `moq-dev/studio` (`js/join/src/renew.ts`), `moq-dev/hang.live`, and `kixel-ai/kixel.ai` (`rs/kixel-fn-node/src/lib.rs`, `rs/kixel/tests/common/connector.rs`) can switch to `ordered().read_frame()` / `ordered().readFrame()` and delete their `StreamError::Old` / `StreamCode.Old` matches.

Public API: additive (`moq_net::track::Ordered::{poll_read_frame, read_frame}` and its frame item type in Rust; verified parity on `@moq/net` `Track.Ordered.readFrame()`). Wire: none.

## Related

- [Expose retry_from_startup across moq-tokio, moq-ffi, and @moq/net](/quest/0.22.x/reconnect-retry-from-startup.md) - sibling `0.22.x` cross-repo ergonomics quest
- [Consolidate URL redaction/JWT helpers and add @moq/auth renew()](/quest/0.22.x/credential-url-redact-and-renew.md) - sibling renewal helper quest (`studio`'s renewal reader combines both)
