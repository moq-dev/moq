# [L] Drop per-group error codes and tombstones in moq-net, @moq/net, and bindings

## Goal

`group::Producer`, `frame::Producer`, and `track::Requests` carry no per-group error codes across Rust (`moq-net`), TypeScript (`@moq/net`), `moq-ffi`, `libmoq`, and all language wrappers; tracks store no arbitrary per-group error tombstones; and `track::Producer` has no `skip_to` or `drop_to` methods.

Non-goals: changing the `moq-lite-07-wip` wire framing (handled in [wire](/quest/m2/group-skip-and-drop/wire.md)); changing Track or Session error codes; changing `FillGroups::drop_groups` (already error-less) or relay `OLD(max_age)` staleness dedup.

## Plan

Follows the settled decisions in the [epic Plan](/quest/m2/group-skip-and-drop/README.md) once [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) lands.

Scope:

1. **Group and frame producer API (Rust `rs/moq-net`, JS `js/net`, `rs/moq-ffi`, `rs/libmoq`, and wrappers in `py/`, `swift/`, `kt/`, `go/`, `dart/`, `cpp/moq/`):**
   - Add `group::Producer::skip(self)` / `GroupProducer.skip()`: permanently skips the group by resetting active readers (with `SKIP`), freeing cached frames, removing the slot, and recording `key..key+1` in the track's boolean `Skips` set.
   - Change `group::Producer::abort(self)` / `GroupProducer.abort()` to take no `err` argument: temporary/retryable teardown that resets active readers of this copy and removes it from cache without creating any track-level error tombstone or marking `SKIP`. Make Rust `Drop` on an unfinished `group::Producer` execute this exact same retryable abort without logging a warning.
   - Change `frame::Producer::abort(self)` / `FrameProducer.abort()` to take no `err` argument (same retryable teardown as Rust `Drop`).
   - Delete `group::Finished::abort` (evicting a finished group is cache policy, not a producer action).
   - Keep crate-internal `group::Handle::abort(err)` (`pub(crate)`) for internal cache/session/relay teardown (`Evicted`, `Old`, `TooFarBehind`, session close).
2. **Track and `Requests` range-drop API (Rust, JS, FFI, and wrappers):**
   - Delete `track::Producer::skip_to` and `track::Producer::drop_to` (added by `#9961`).
   - Keep range `skip_groups(range)` and make `Requests::drop_groups(range)` error-less (meaning non-permanent absent / `NotFound`, matching `FillGroups::drop_groups`).
   - Update downstream callers (`rs/moq-stats`, `rs/moq-archive`, `rs/moq-mux`, `rs/moq-e2ee`, `js/hang`, `js/json`, `js/e2ee`, interop clients, and benches): `moq-stats` re-holds use `Requests::drop_groups(0..first_ms)` instead of `drop_to`, and `moq-archive` uses `group.skip()` / `Requests::drop_groups(range)` instead of per-group `TimestampMismatch`/`NotFound` error codes.
3. **Delete per-group error tombstones in Rust (`rs/moq-net/src/model/`) and JS (`js/net/src/`):**
   - Remove `Fall::Cut`, `Alive::cut: OnceLock<Error>`, `Alive::carries_drop` (and its `SeqCst` fence if no longer needed), `rs/moq-net/src/model/aborts.rs`, `Slot::retired`, `Slot::dropped`, `Slot::cut`, and `Slot::verdict`.
   - Simplify `track::Hole` (`rs/moq-net/src/model/track/hole.rs`) and JS `DropSet` (`js/net/src/drops.ts`) so a track only stores three non-error dispositions: permanent `Skip`, non-permanent `Drop` (absent/`NotFound`, no arbitrary `StreamError`), and budget-scoped `Old { max_age, cap }`.
   - Remove producer-cut forwarding paths from `DropCursor` and `lite/publisher.rs` / `js/net/src/lite/publisher.ts`: `group.abort()` removes the copy from cache like eviction (with `handlers == 0` resolving misses as `Drop`/`NotFound` and `handlers > 0` asking `Requests`), and `group.skip()` records a permanent skip in `Skips`.
   - Keep `StreamError::App(u16)` for Track errors (`track.abort`, `track.fail`, `SUBSCRIBE_END.Error Code`), and keep `resume.rs` failover distinguishing retryable delivery resets (`Evicted`, `Old`, `TooFarBehind`, `DeliveryTimeout`, route loss) from permanent `Skip` and absent `Drop`.

Validation:
- Update Rust, JS, FFI, and binding unit/integration tests and `#9961`'s publisher accounting differential harnesses (`rs/moq-net/tests/integration/publisher_accounting.rs`, `js/net/src/publisher_accounting.test.ts`), including tests that `group.skip()` is permanent across relays and failover while `group.abort()` / `Drop` is retryable and leaves no track-level tombstone.
- Run `just check` and `just test interop --all`.

Public API: breaking in `moq-net`, `@moq/net`, `moq-ffi`, `libmoq`, and language wrappers (include migration notes in PR Impact for `0.22.0`). Wire: none in this quest (all `lite-07` drops still encode on existing `SUBSCRIBE_DROP` using `SKIP`, `OLD(max_age)`, or `NOT_FOUND` until [wire](/quest/m2/group-skip-and-drop/wire.md)).

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - introduces the append-only `Producer` and `Requests` split (plus `skip_to`/`drop_to`) and the differential parity harness this quest reshapes
