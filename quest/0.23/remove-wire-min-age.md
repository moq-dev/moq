# [M] Replace Delay with Delivery and drop decode::Start across media crates and bindings

## Goal

In `phase = "breaking"` (`0.23`), after [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md) removes `Min Age`, renames subscriber `Max Age` -> `Max Delay`, and collapses `Subscription` to a single range on `moq-lite-08-wip` / `rs/moq-net` / `js/net`, complete the consumer-side migration across `moq-mux`, `moq-audio`, `moq-video`, `js/hang`, `moq-ffi`, `libmoq`, and every language binding: replace `Delay` (`min`/`max`) with `Delivery { max_delay: Option<Duration>, order: Order }` (deleting all ad-hoc `Delay -> Order` guessing), and remove `decode::Start::{Oldest, Latest}` across `moq-audio`, `moq-video`, and bindings (closing [#10792](https://github.com/moq-dev/moq/issues/10792)), keeping playout latency purely inside `@moq/watch`, `moq-watch`, decoder output configs, and MKV/FLV `jitter::Buffer`.

Boundaries and non-goals: `moq-lite-08-wip` wire `Max Delay` (no `Min Age`, no `Range[]`/`Anchor::Live`/`SUBSCRIBE_OLD`) and `moq-lite-07` permanent 2-varint compat are already owned by [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md); keep `Order` (`Ascending` / `Descending`) and `Info.max_age` (`Publisher Max Age`) intact.

## Plan

Decided 2026-12-23 (maintainer, updated from PR #13282 after moving `moq-lite-07` `Min Age` removal into `0.22.0`, replacing `Delay` with `Delivery`, and renaming subscriber `Max Age` -> `Max Delay`):

- ✅ Delete `Min Age` completely from `moq-lite-08-wip` and `Start::Live { max }` across `moq-net`, `js/net`, and bindings, keeping `Group Order` (`Ascending` / `Descending`) + `Max Delay` only (rejected: keeping `Min Age` on the wire or in `Start::Live`; adding a 1-bit `Latest` anchor).
- ✅ Rename the subscriber's live-join `Max Age` (`Subscriber Max Age`) field to **`Max Delay`** on `moq-lite-08-wip` across every subscriber reference in `drafts/draft-lcurley-moq-lite.md` (including overview, `#prioritization`, `#expiration`, `#subscribe`, `Anchor::Live`, `Anchor::Joined`, `SUBSCRIBE_UPDATE` `Retune`, and `SUBSCRIBE_OLD`), `rs/moq-net`, `js/net`, and docs, while keeping the publisher's static track retention field named **`Publisher Max Age`** / **`Max Age`** (`TRACK_INFO` `Publisher Max Age`, `track::Info.max_age`) so the two concepts are never conflated (rejected: keeping `Max Age` for both publisher track retention and subscriber live-join staleness).
- ✅ Replace `Delay` (`min`/`max`) with `Delivery { max_delay: Option<Duration>, order: Order }` across `moq-mux`, `js/hang`, `moq-ffi`, `libmoq`, and Python/Go/Swift/Kotlin bindings, eliminating the ad-hoc `Delay -> Order` heuristics in every consumer (rejected: keeping a 1-field `Delay { max }` struct; using `ordered: bool` or `ascending: bool` instead of `Order`).
- ✅ Drop `decode::Start::{Oldest, Latest}` across `moq-audio`, `moq-video`, `moq-ffi`, `libmoq`, and bindings, closing [#10792](https://github.com/moq-dev/moq/issues/10792), since `Delivery.max_delay` directly expresses latest (`Some(0)`), bounded backfill (`Some(d)`), and full history (`None`) (rejected: keeping `decode::Start` as a separate enum alongside `max_delay`).
- ✅ Keep playout latency purely inside `@moq/watch`, `moq-watch`, decoder output configs, and MKV/FLV `jitter::Buffer`, never on the wire or in `Delivery`.

Decided 2026-12-25 (maintainer, on the closed spike [moq-dev/moq#13991](https://github.com/moq-dev/moq/pull/13991)): ✅ [one-step `Consumer::subscribe`](/quest/0.23/mux-consumer-subscribe.md) builds on this quest's `Delivery` and extends it with `warmup`, single `range`, and `edge`. Land the Rust `Delivery` as `#[non_exhaustive]` with `with_*` builders so those fields stay additive, and leave `Playout` in place for that quest to delete.

Note 2026-12-28 (`moq-net` Rattle redesign): [draft-lcurley-moq-lite](/drafts/draft-lcurley-moq-lite.md), [`rattle/moq_lite08`](/rattle/README.md), [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md), and [cutover-js.md](/quest/0.23/moq-net-redesign/cutover-js.md) already land `moq-lite-08-wip` `Max Delay` (without `Min Age`, `Range[]`, `Anchor::Live`, `Retune`, or `SUBSCRIBE_OLD`) and single-range `Subscription` in `rs/moq-net` and `js/net`, while retaining the 2-varint `moq-lite-07` compat codec permanently. This quest owns ONLY the consumer/binding `Delivery { max_delay, order }` and `decode::Start` migration below.

### 1. Replace `Delay` with `Delivery { max_delay, order }` and drop `decode::Start`

- **`rs/moq-mux/src/container/consumer.rs` and `rs/moq-mux/src/container/mod.rs`**:
  - Replace `Delay { min, max }` with `Delivery { pub max_delay: Option<Duration>, pub order: moq_net::track::Order }` (defaulting to `max_delay: Some(Duration::ZERO), order: Order::Descending`, with `Delivery::history()` convenience constructor returning `max_delay: None, order: Order::Ascending`, plus `with_max_delay` / `with_order` builders).
  - Provide **`Delivery::subscription(&self) -> moq_net::track::Subscription`** building the single-range `Subscription` (`Start::Live { max_delay: self.max_delay }` when `max_delay.is_some()` and `Start::Oldest` when `max_delay.is_none()`, with `self.order`), mirror on `Playout`, and **delete `Delay::update` / `Delivery::update`** completely.
  - In FFI/JS/bindings (`MoqSubscription { delivery, range }`, where `MoqRange.order` is optional), apply `delivery.order` only when `range` is `None` or `MoqRange.order` is `None`, **never overwriting** an explicit `MoqRange.order` (e.g. `rs/moq-ffi/src/consumer.rs`, Python `Range(order=Order.ASCENDING)`, Go `Range`).
  - Delete the ad-hoc `Delay -> Order` inference across `ExportSource::poll_track` (`rs/moq-mux/src/container/source.rs`), `moq-cli` (`rs/moq-cli/src/subscribe.rs`), `moq-gst` (`rs/moq-gst/src/source/imp.rs`), `rs/libmoq/src/consume.rs`, and `rs/moq-ffi/src/media.rs`, and explicitly set `Order::Ascending` in every in-repo history, replay, buffered, and warmup caller (`ExportSource` replay/history, `moq-cli` `--replay` / unbounded history, MKV/FLV release-buffer exports, `@moq/watch` / `moq-watch` buffered/lookahead modes, and `moq-audio`/`moq-video` warmup/history paths) so history readers never stall behind newest-first downloads. Document clearly on `Delivery` / bindings to pair `max_delay = None` with `Order::Ascending` (or use `Delivery::history()`).
  - Keep MKV/FLV release `jitter::Buffer` configured with its own release delay rather than overloading `Delivery`.
- **`rs/moq-audio/src/decode/consumer.rs` and `rs/moq-video/src/decode/consumer.rs`**:
  - Replace `Options::delay: Delay` with `delivery: Delivery`, remove `decode::Start::{Oldest, Latest}` (closing [#10792](https://github.com/moq-dev/moq/issues/10792)), and keep local playout delay strictly inside decoder / player options (`@moq/watch`, `moq-watch`, and binding output configs `MoqAudioDecoderOutput` / `MoqVideoDecoderOutput`).
- **JS and all language bindings (in the same PR)**:
  - Mirror `Delivery { maxDelay, order }` in `js/hang/src/container/consumer.ts`, `MoqDelivery` (`rs/moq-ffi/src/consumer.rs`), `moq_delivery` (`rs/libmoq/src/api.rs` and generated `moq.h`), Python `Delivery` (`py/moq-rs/moq/_records.py`), Go `Delivery` (`go/wrapper/records.go`), Swift `Delivery` (`swift/Sources/Moq/Aliases.swift`), and Kotlin `Delivery` (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Aliases.kt`), removing `MoqDelay` / `moq_delay` / `Delay` and `decode::Start` across every wrapper and doc.

### 2. Verification

- Consumer and binding tests:
  - `Delivery { max_delay, order }` unit and integration tests across `moq-mux`, `moq-audio`, `moq-video`, `moq-cli`, `moq-gst`, `js/hang`, `libmoq`, `moq-ffi`, Python, Go, Swift, and Kotlin confirming `max_delay = Some(0)` starts at latest, `Some(d)` backfills within `d`, `None` reads all cached history (verifying [#10792](https://github.com/moq-dev/moq/issues/10792)), Rust `Delivery::subscription()` builds cleanly, bindings preserve explicit `MoqRange.order`, and history/replay/warmup callers pass `Order::Ascending`.
- Mark PR title with `!` and list every removed/changed API and migration step under `## Impact` (leaving `MIGRATE.md` edits to the release cut).
- Run `just check` and `just test interop --all`.

Public API: breaking replacement of `Delay` with `Delivery { max_delay, order }` and removal of `decode::Start` across Rust media crates, JS (`@moq/hang`), and bindings (keeping `Order` and `Info.max_age`). Wire: none (wire `Max Delay` without `Min Age` lands in [moq-net-redesign](/quest/0.23/moq-net-redesign/README.md)).

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - lands single-range `Subscription` and `Start::Live { max_delay }` in `rs/moq-net`
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - lands single-range `Subscription` and `maxDelay` in `@moq/net` before migrating `js/hang` alongside Rust media crates

## Closes

- [#10792](https://github.com/moq-dev/moq/issues/10792)

## Related

- [Enable kixel-00-wip by default in moq-relay and run mixed-cluster acceptance](/quest/0.23/kixel-net/lite-08-and-defaults.md) - flips `[kixel]` default on independently (no longer owns `moq-lite-08-wip` `Max Delay` wire framing)

- [Subscribe and play a media track in one step](/quest/0.23/mux-consumer-subscribe.md) - extends `Delivery` and removes `Playout`
- [Fix live-join Delay defaults and superseded join-group startup buffering](https://github.com/moq-dev/moq/pull/13477) - `0.22.0` consumer-side fix deprecating `Delay::min` and closing [#13269](https://github.com/moq-dev/moq/issues/13269)
- [#13239](https://github.com/moq-dev/moq/issues/13239) - warm relay live-join uplink RTT issue resolved by [#13632](https://github.com/moq-dev/moq/pull/13632)
- [#13269](https://github.com/moq-dev/moq/issues/13269) - originating live-join frame-drop issue closed by [#13477](https://github.com/moq-dev/moq/pull/13477)
