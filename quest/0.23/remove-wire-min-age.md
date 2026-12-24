# [M] Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery

## Goal

In `phase = "breaking"` (`0.23`), finish removing `Min Age` and `min`-delay from the wire and public API, and rename the subscriber's live-join `Max Age` (`Subscriber Max Age`) field to **`Max Delay`** so it is never conflated with the publisher's static track retention (`Publisher Max Age` / `Max Age`): delete `[Min Age opt(i)]` and rename subscriber `Max Age` -> `Max Delay` on `moq-lite-08-wip` (`drafts/draft-lcurley-moq-lite.md`, `rs/moq-net`, `js/net` if still present before [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md), and docs) while keeping `Group Order (8)` (`Ascending` / `Descending`) and `Max Delay opt(i)`, delete the deprecated `min` field from `Start::Live { max }`, replace `Delay` (`min`/`max`) with `Delivery { max_delay: Option<Duration>, order: Order }` across `moq-mux`, `js/hang`, `moq-ffi`, `libmoq`, and every language binding (deleting all ad-hoc `Delay -> Order` guessing), and remove `decode::Start::{Oldest, Latest}` across `moq-audio`, `moq-video`, and bindings (closing [#10792](https://github.com/moq-dev/moq/issues/10792)), keeping playout latency purely inside `@moq/watch`, `moq-watch`, decoder output configs, and MKV/FLV `jitter::Buffer`.

Boundaries and non-goals: keep `Group Order (8)` (`Ascending` / `Descending`) on the wire and `Order` in the public API; keep the publisher's static track retention field named `Publisher Max Age` / `Max Age` (`TRACK_INFO` `Publisher Max Age`, `track::Info.max_age`); do not add a 1-bit `Latest` anchor; keep the temporary 2-varint `moq-lite-07` wire codec shim and local-only inbound `min = 0` publisher shim (from [drop-lite-07-min-age](/quest/0.22.0/drop-lite-07-min-age.md)) so `0.22` and `0.23` relays interoperate side-by-side during rollouts (marked for deletion on the next bump after `0.23`). The per-`Min Age` relay join-placement deletion and caller migration happen earlier in [drop-lite-07-min-age](/quest/0.22.0/drop-lite-07-min-age.md).

## Plan

Decided 2026-12-23 (maintainer, updated from PR #13282 after moving `moq-lite-07` `Min Age` removal into `0.22.0`, replacing `Delay` with `Delivery`, and renaming subscriber `Max Age` -> `Max Delay`):

- ✅ Delete `Min Age` completely from `moq-lite-08-wip` and `Start::Live { max }` across `moq-net`, `js/net`, and bindings, keeping `Group Order` (`Ascending` / `Descending`) + `Max Delay` only (rejected: keeping `Min Age` on the wire or in `Start::Live`; adding a 1-bit `Latest` anchor).
- ✅ Rename the subscriber's live-join `Max Age` (`Subscriber Max Age`) field to **`Max Delay`** on `moq-lite-08-wip` across every subscriber reference in `drafts/draft-lcurley-moq-lite.md` (including overview, `#prioritization`, `#expiration`, `#subscribe`, `Anchor::Live`, `Anchor::Joined`, `SUBSCRIBE_UPDATE` `Retune`, and `SUBSCRIBE_OLD`), `rs/moq-net`, `js/net`, and docs, while keeping the publisher's static track retention field named **`Publisher Max Age`** / **`Max Age`** (`TRACK_INFO` `Publisher Max Age`, `track::Info.max_age`) so the two concepts are never conflated (rejected: keeping `Max Age` for both publisher track retention and subscriber live-join staleness).
- ✅ Replace `Delay` (`min`/`max`) with `Delivery { max_delay: Option<Duration>, order: Order }` across `moq-mux`, `js/hang`, `moq-ffi`, `libmoq`, and Python/Go/Swift/Kotlin bindings, eliminating the ad-hoc `Delay -> Order` heuristics in every consumer (rejected: keeping a 1-field `Delay { max }` struct; using `ordered: bool` or `ascending: bool` instead of `Order`).
- ✅ Drop `decode::Start::{Oldest, Latest}` across `moq-audio`, `moq-video`, `moq-ffi`, `libmoq`, and bindings, closing [#10792](https://github.com/moq-dev/moq/issues/10792), since `Delivery.max_delay` directly expresses latest (`Some(0)`), bounded backfill (`Some(d)`), and full history (`None`) (rejected: keeping `decode::Start` as a separate enum alongside `max_delay`).
- ✅ Keep playout latency purely inside `@moq/watch`, `moq-watch`, decoder output configs, and MKV/FLV `jitter::Buffer`, never on the wire or in `Delivery`.

### 1. Specification (`drafts/draft-lcurley-moq-lite.md`, `moq-lite-08-wip`) and docs

Update `drafts/draft-lcurley-moq-lite.md` and `doc/concept/moq-lite.md`:
- Remove `[Min Age opt(i)]` from `Anchor` on `moq-lite-08-wip`: `Anchor Type = 0x3` **Live** carries `Max Delay opt(i)` only.
- Rename every subscriber `Max Age` (`Subscriber Max Age`) reference across `drafts/draft-lcurley-moq-lite.md` (including overview, `#prioritization`, `#expiration`, `#subscribe`, `Anchor::Live`, `Anchor::Joined`, `SUBSCRIBE_UPDATE` `Retune`, and `SUBSCRIBE_OLD`) to **`Max Delay`**, while keeping `TRACK_INFO`'s static track retention field named **`Publisher Max Age`** / **`Max Age`**.
- Define `Live` semantics strictly by `Max Delay`:
  - `Max Delay = 0 ms` (wire `1`): latest group only.
  - `Max Delay > 0`: latest group plus every older group within `Max Delay` of the live edge.
  - `Max Delay` absent (wire `0`): unbounded history / no subscriber expiration (bounded only by `Publisher Max Age`).
- Keep `Group Order (8)` (`0x0` = descending, `0x1` = ascending) in `SUBSCRIBE` `Range` and `SUBSCRIBE_UPDATE` `Retune`.
- Document the 2-varint `moq-lite-07` `Min Age` / `Max Age` layout as a temporary `0.22` -> `0.23` migration shim for deletion on the next bump after `0.23`.

### 2. Wire and `moq-net` / `js/net` API (`Start::Live { max }`)

Update Rust, JS (if hand-written `js/net` and `js/hang` are still present before [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), and every language binding in the same PR (per `AGENTS.md` Cross-Package Sync):
- **`rs/moq-net/src/model/subscription.rs:205-375`**:
  - Replace `Start::Live { min: Option<Duration>, max: Option<Duration> }` with `Start::Live { max: Option<Duration> }` and update doc comments to refer to subscriber `Max Delay` (distinct from publisher `Info::max_age`).
  - Update `Start::LATEST` to `Start::Live { max: Some(Duration::ZERO) }` and remove `Start::within`.
  - Keep `pub enum Order` (`Ascending`, `Descending`), `Range::order`, `Range::with_order`, and `Fill::order`.
- **`rs/moq-net/src/lite/subscribe.rs` and `rs/moq-net/src/lite/version.rs`**:
  - Remove `min` from `lite::Anchor::Live { max }`, omit `Min Age` on `moq-lite-08-wip`, and rename subscriber wire codec fields/docs from `max_age` / `Max Age` to `max_delay` / `Max Delay` (including `SubscribeOld::max_delay`), keeping `Publisher Max Age` (`TRACK_INFO`) unchanged.
  - Keep the clearly marked temporary `moq-lite-07` codec shim and local-only `lite/publisher` inbound `min = 0` shim (from [drop-lite-07-min-age](/quest/0.22.0/drop-lite-07-min-age.md), marked for deletion on the next bump after `0.23`): encode `Min Age = 0 ms` (wire `1`) when `max == Some(Duration::ZERO)` and absent (`0`) otherwise; handle inbound `min = 0, max != 0` locally in `lite/publisher` and discard `min > 0` / `min = None`.
- **`js/net/src/track.ts` and `js/net/src/lite/subscribe.ts`** (if still present):
  - Change `export interface Live { max?: Duration | null }` (drop `min`), rename internal subscriber wire fields/docs (`SubscribeOld.maxDelay`, comments) from `Max Age` / `Subscriber Max Age` to `Max Delay` while keeping `Info.maxAge` (`Publisher Max Age`) unchanged, mirror the `moq-lite-08-wip` / `moq-lite-07` codec shim, keep `Order` / `Range.order` / `Fill.order`, and update `js/net/api/index.api.md`.

### 3. Replace `Delay` with `Delivery { max_delay, order }` and drop `decode::Start`

- **`rs/moq-mux/src/container/consumer.rs` and `rs/moq-mux/src/container/mod.rs`**:
  - Replace `Delay { min, max }` with `Delivery { pub max_delay: Option<Duration>, pub order: moq_net::track::Order }` (defaulting to `max_delay: Some(Duration::ZERO), order: Order::Descending`, with `Delivery::history()` convenience constructor returning `max_delay: None, order: Order::Ascending`, plus `with_max_delay` / `with_order` builders).
  - Because Rust's `moq_net::track::Range.order` is non-optional (`Order`), replace `Delay::subscription(&self, Subscription)` with **`Delivery::range(&self) -> moq_net::track::Range`** and **`Delivery::subscription(&self) -> moq_net::track::Subscription`** (taking no `Subscription` argument; Rust callers chain `.with_priority(...)` / `.with_end(...)` on the built range, leaving any caller-supplied `Range` with its own order untouched), mirror on `Playout`, and **delete `Delay::update` / `Delivery::update`** completely (it only existed to preserve `min` across updates). `Delivery::range()` builds `Start::Live { max: self.max_delay }` when `max_delay.is_some()` and `Start::Oldest` when `max_delay.is_none()`, with `self.order`.
  - In FFI/JS/bindings (`MoqSubscription { delivery, ranges }`, where `MoqRange.order` is optional), apply `delivery.order` only when `ranges` is `None` or `MoqRange.order` is `None`, **never overwriting** an explicit `MoqRange.order` (e.g. `rs/moq-ffi/src/consumer.rs:134`, Python `Range(order=Order.ASCENDING)`, Go `Range`).
  - Delete the ad-hoc `Delay -> Order` inference across `ExportSource::poll_track` (`rs/moq-mux/src/container/source.rs`), `moq-cli` (`rs/moq-cli/src/subscribe.rs`), `moq-gst` (`rs/moq-gst/src/source/imp.rs`), `rs/libmoq/src/consume.rs`, and `rs/moq-ffi/src/media.rs`, and explicitly set `Order::Ascending` in every in-repo history, replay, buffered, and warmup caller (`ExportSource` replay/history, `moq-cli` `--replay` / unbounded history, MKV/FLV release-buffer exports, `@moq/watch` / `moq-watch` buffered/lookahead modes, and `moq-audio`/`moq-video` warmup/history paths) so history readers never stall behind newest-first downloads. Document clearly on `Delivery` / bindings to pair `max_delay = None` with `Order::Ascending` (or use `Delivery::history()`).
  - Keep MKV/FLV release `jitter::Buffer` configured with its own release delay rather than overloading `Delivery`.
- **`rs/moq-audio/src/decode/consumer.rs` and `rs/moq-video/src/decode/consumer.rs`**:
  - Replace `Options::delay: Delay` with `delivery: Delivery`, remove `decode::Start::{Oldest, Latest}` (closing [#10792](https://github.com/moq-dev/moq/issues/10792)), and keep local playout delay strictly inside decoder / player options (`@moq/watch`, `moq-watch`, and binding output configs `MoqAudioDecoderOutput` / `MoqVideoDecoderOutput`).
- **JS and all language bindings (in the same PR)**:
  - Mirror `Delivery { maxDelay, order }` in `js/hang/src/container/consumer.ts` (if still present), `MoqDelivery` (`rs/moq-ffi/src/consumer.rs`), `moq_delivery` (`rs/libmoq/src/api.rs` and generated `moq.h`), Python `Delivery` (`py/moq-rs/moq/_records.py`), Go `Delivery` (`go/wrapper/records.go`), Swift `Delivery` (`swift/Sources/Moq/Aliases.swift`), and Kotlin `Delivery` (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Aliases.kt`), removing `MoqDelay` / `moq_delay` / `Delay` and `decode::Start` across every wrapper and doc.

### 4. Verification

- Wire and mixed-version rollout tests in `rs/moq-net` (and `js/net` if present):
  - `moq-lite-08-wip` `Anchor::Live` encodes `Max Delay` only while keeping `Group Order (8)` (`Ascending` / `Descending`).
  - `0.22` (`moq-lite-07`) <-> `0.23` (`moq-lite-07` shim and `moq-lite-08-wip`) clients and relays interoperate cleanly in both directions.
  - Warm relay join RTT test for `moq-lite-08-wip` in `rs/moq-net/tests/integration/startup_rtts.rs` confirms 0 uplink RTTs.
- Consumer and binding tests:
  - `Delivery { max_delay, order }` unit and integration tests across `moq-mux`, `moq-audio`, `moq-video`, `moq-cli`, `moq-gst`, `js/hang` (if present), `libmoq`, `moq-ffi`, Python, Go, Swift, and Kotlin confirming `max_delay = Some(0)` starts at latest, `Some(d)` backfills within `d`, `None` reads all cached history (verifying [#10792](https://github.com/moq-dev/moq/issues/10792)), Rust `Delivery::range()` / `Delivery::subscription()` build cleanly without clobbering caller-supplied `Range.order`, bindings preserve explicit `MoqRange.order`, and history/replay/warmup callers pass `Order::Ascending`.
- Mark PR title with `!` and list every removed/changed API and migration step under `## Impact` (leaving `MIGRATE.md` edits to the release cut).
- Run `just check`, `just drafts check`, `just test interop --all`, and `just test wire-compat`.

Public API: breaking removal of `Start::Live.min`, replacement of `Delay` with `Delivery { max_delay, order }`, and removal of `decode::Start` across Rust, JS, and bindings (keeping `Order` / `Range.order` / `Fill.order` and `Info.max_age`). Wire: removes `Min Age` from `Anchor::Live` and renames subscriber `Max Age` (`Subscriber Max Age`) to `Max Delay` on `moq-lite-08-wip` (`drafts/draft-lcurley-moq-lite.md`, keeping `Publisher Max Age` unchanged), keeps `Group Order (8)`, and keeps a temporary `moq-lite-07` codec shim.

## Required

- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - introduces the `moq-lite-08-wip` wire version where `Min Age` is removed from `Anchor::Live`
- [Stop using Min Age on moq-lite-07 and delete relay join-placement state](/quest/0.22.0/drop-lite-07-min-age.md) - removes `Min Age` behavior, relay join-placement state, and `min = 0` caller dependencies in `0.22.0`

## Closes

- [#10792](https://github.com/moq-dev/moq/issues/10792)

## Related

- [Fix live-join Delay defaults and superseded join-group startup buffering](/quest/0.22.0/live-join-delay-defaults.md) - `0.22.0` consumer-side fix deprecating `Delay::min` and closing [#13269](https://github.com/moq-dev/moq/issues/13269)
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - may retire hand-written `js/net` and `js/hang` before this quest runs
- [#13239](https://github.com/moq-dev/moq/issues/13239) - warm relay live-join uplink RTT issue resolved by [drop-lite-07-min-age](/quest/0.22.0/drop-lite-07-min-age.md)
- [#13269](https://github.com/moq-dev/moq/issues/13269) - originating live-join frame-drop issue closed by [live-join-delay-defaults](/quest/0.22.0/live-join-delay-defaults.md)
