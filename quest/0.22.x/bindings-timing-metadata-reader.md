# [M] Add timing-only metadata reader to libmoq and moq-ffi bindings

## Goal

`libmoq`, `moq-ffi`, and every language wrapper (Python, Swift, Kotlin, Go, plus generated C/C++) offer an additive timing-only metadata reader whose frame `size` is optional (excluding `moq-hls`, already handled in [moq-dev/moq#12405](https://github.com/moq-dev/moq/pull/12405)), so binding metadata readers never silently pull full media payloads once `moq-lite-08-wip` becomes a default.

## Plan

Decided 2026-12-22 (afk, /quest-afk):
- ✅ Add an additive timing-only metadata reader with optional frame `size` in `0.22.x` across `libmoq`, `moq-ffi`, and every language wrapper, leaving the breaking `meta(name)` / `timestamps(name)` consolidation out of `0.22.x` as an open `0.23` API question (rejected: folding into `lite-08-and-defaults`; waiting for `0.23` `ffi-exporter`; also planning a breaking `meta(name)` rename in `0.23`).

Context: [moq-dev/moq#12414](https://github.com/moq-dev/moq/pull/12414) omits frame sizes from `moq-lite-08-wip` metadata and adds `broadcast.timestamps(name)` + `meta::Group::next_frame` -> `meta::Frame { size: Option<u64>, timestamp }` in Rust and JS, while keeping `broadcast.meta(name)` / `next_header` returning exact sizes (which downloads full media payloads and wakes lazy encoders over a `moq-lite-08-wip` hop). Today `rs/moq-ffi/src/consumer.rs:482` (`subscribe_meta`), `rs/moq-ffi/src/media.rs:288` (`MoqFrameHeader { size: u64, ... }`), `rs/libmoq/src/consume.rs:1163,1190` (`meta_track` / `run_meta`), and `rs/libmoq/src/api.rs:692` (`moq_header { size: u64, ... }`) expose only the exact-size reader.

Guidance:

1. **Once [moq-dev/moq#12414](https://github.com/moq-dev/moq/pull/12414) merges, mirror its timing reader in `rs/moq-ffi` (additive)**:
   - Keep `MoqBroadcastConsumer::subscribe_meta`, `MoqMetaConsumer`, `MoqMetaGroup::next_header`, and `MoqFrameHeader` unchanged so `just api-diff --deny` stays strictly additive (`phase = "additive"`).
   - Add `MoqMetaFrame { pub size: Option<u64>, pub timestamp: MoqTimestamp }` alongside `MoqFrameHeader` in `rs/moq-ffi/src/media.rs:288`.
   - Add dedicated timing consumer/group handles `MoqTimestampsConsumer` and `MoqTimestampsGroup` (wrapping `moq_net::meta::Subscriber` and `moq_net::meta::Group`, mirroring `MoqMetaConsumer`/`MoqMetaGroup` at `rs/moq-ffi/src/consumer.rs:888-984`), and `MoqBroadcastConsumer::subscribe_timestamps(name: String, subscription: Option<MoqSubscription>) -> Result<Arc<MoqTimestampsConsumer>, MoqError>` beside `subscribe_meta` (`rs/moq-ffi/src/consumer.rs:482`), calling `broadcast.timestamps(&name)`.
   - Expose `MoqTimestampsGroup::next_frame(&self) -> Result<Option<MoqMetaFrame>, MoqError>` calling `group.poll_next_frame(waiter)` (which returns `size: None` over `moq-lite-08-wip` and `Some(size)` when sizes are present), omitting `next_header` on `MoqTimestampsGroup` so calling `next_header` on a timing-only subscription is unrepresentable in the bindings.
2. **Update every `moq-ffi` language wrapper together** (per `AGENTS.md` Cross-Package Sync):
   - Give each wrapper dedicated `TimestampsConsumer` and `TimestampsGroup` types whose default iteration yields `MetaFrame`, leaving `MetaConsumer` / `MetaGroup` / `FrameHeader` untouched:
     - **Python** (`py/moq-rs/moq/_records.py`, `py/moq-rs/moq/subscribe.py`, `py/moq-rs/moq/__init__.py`, `py/moq-rs/README.md`, `py/moq-rs/tests/test_local.py`): export `MetaFrame(size: int | None, timestamp: Timestamp)`, `TimestampsConsumer(_Stream[TimestampsGroup])`, `TimestampsGroup(_Stream[MetaFrame])` with `next_frame()`, and `BroadcastConsumer.subscribe_timestamps`.
     - **Swift** (`swift/Sources/Moq/Aliases.swift`, `swift/Sources/Moq/Broadcast.swift`, `swift/Sources/Moq/Track.swift`, `swift/Tests/MoqTests/SmokeTests.swift`): export `typealias MetaFrame = MoqFFI.MoqMetaFrame`, `TimestampsConsumer: AsyncSequence` (`Element = TimestampsGroup`), `TimestampsGroup: AsyncSequence` (`Element = MetaFrame`) with `nextFrame()`, and `BroadcastConsumer.subscribeTimestamps(name:subscription:)`.
     - **Kotlin** (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Aliases.kt`, `kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Flows.kt`, `kt/moq/src/jvmAndAndroidTest/kotlin/dev/moq/SmokeTest.kt`): export `typealias MetaFrame = uniffi.moq.MoqMetaFrame`, `typealias TimestampsConsumer = uniffi.moq.MoqTimestampsConsumer`, and `typealias TimestampsGroup = uniffi.moq.MoqTimestampsGroup` (satisfying `SmokeTest.kt`'s alias coverage), plus `TimestampsConsumer.groupsAsArrived(): Flow<TimestampsGroup>` and `TimestampsGroup.frames(): Flow<MetaFrame>`.
     - **Go** (`go/wrapper/records.go`, `go/wrapper/subscribe.go`, `go/wrapper/moq_test.go`): export `type MetaFrame = ffi.MoqMetaFrame`, `TimestampsConsumer` (`RecvGroup`, `GroupsAsArrived`, `Info`, `Update`, `Cancel`), `TimestampsGroup` (`Start`, `NextFrame`, `All` yielding `*MetaFrame`, `Cancel`), and `BroadcastConsumer.SubscribeTimestamps`.
     - **C++ and generated C**: regenerate from `moq-ffi` so generated bindings expose the new record and handles.
3. **Add the additive C ABI timing reader to `rs/libmoq`**:
   - Keep `moq_header`, `moq_meta_read`, and `moq_consume_meta*` untouched (`rs/libmoq/src/api.rs:686-696,762-772,5342-5386`).
   - Add `#[repr(C)]` `moq_meta_frame` (carrying `group: u64`, `frame: u64`, `size: u64`, `has_size: bool` (never a sentinel value), and `timestamp: moq_timestamp`), `moq_timestamps_read` (reusing `moq_raw_read_kind` and `moq_raw_gap`), `moq_timestamps_callback`, and `moq_consume_timestamps` / `moq_consume_timestamps_update` / `moq_consume_timestamps_cancel` backed by `broadcast.timestamps(&name)` and `group.poll_next_frame(waiter)` (`rs/libmoq/src/consume.rs:1163,1190-1280`, `rs/libmoq/src/ffi.rs:33`).
   - Document the new functions in `rs/libmoq/README.md` and `doc/lib/c/index.md`.
4. **Open `0.23` API question (out of scope for `0.22.x`)**:
   - In `0.23` (`phase = "breaking"`), consider whether to make `meta(name)` itself the optional-size timing reader and drop `timestamps(name)` / `next_header` across Rust, JS, `libmoq`, and the `rust2-ffi` bindings so the cheap timing read is the default. Keep that breaking consolidation out of `0.22.x`.
5. **Verification**:
   - Add unit tests in `rs/libmoq/src/test.rs`, `rs/moq-ffi/src/test.rs`, Python, Swift, Kotlin, and Go covering timing-only reads (including default group/frame iteration in every wrapper) both when sizes are known (`moq-lite-07` / local) and when sizes are absent (`moq-lite-08-wip`, confirming `size` is `None` / `has_size == false` without pulling payloads), while `subscribe_meta` / `moq_consume_meta` remain unchanged.
   - Run `just check`, `just api-diff --deny`, and `just test interop --all`.

Public API: additive (new timing-only metadata reader methods and optional-size frame types in `libmoq`, `moq-ffi`, Python, Swift, Kotlin, Go, and generated C/C++; existing `subscribe_meta` / `moq_consume_meta` remain unchanged). Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/12414 to merge - introduces `broadcast.timestamps(name)` and `meta::Group::next_frame` / `meta::Frame` in `moq-net`, whose exact API shape the bindings mirror

## Closes

- [#13046](https://github.com/moq-dev/moq/issues/13046)

## Related

- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - requires this quest before making `moq-lite-08-wip` a default
- [Switch moq's bindings to rust2's exporter](/quest/0.23/ffi-exporter.md) - `0.23` breaking binding release where any `meta(name)` / `timestamps(name)` consolidation would be evaluated
- [Serve metadata readers from the payload copy on lite-07 hops](/quest/parked/meta-reuse.md) - related metadata subscription reuse on `moq-lite-07`
