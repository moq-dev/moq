# [M] Add Max Delay to moq-lite-08-wip datagram subscriptions

## Goal

On `moq-lite-08-wip` (and `kixel-00-wip` MoQ links, which share its data-plane framing), `DATAGRAMS` and `DATAGRAMS_UPDATE` carry a `Max Delay` field (`opt(i)`, milliseconds) settable on `datagram::Consumer` in `rs/moq-net` and mirrored on `Datagram.Consumer` in `js/net` (if hand-written `js/net` is still present before [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), publishers enforce that bound on queued datagrams through `DatagramSend`, and relays aggregate and ask upstream for the largest `Max Delay` their live consumers want.

Boundaries and non-goals: leave `moq-lite-07` frozen without a `Max Delay` field (mixed `moq-lite-07` and `moq-lite-08-wip` consumers coexist through a relay); leave `moq-transport` unchanged; do not add new functions to `rs/libmoq` (frozen to bug fixes only per [c-retire](/quest/0.24/c-retire.md)); defer `moq-ffi` and Python/Go/Swift/Kotlin wrapper setters until a binding user needs them (updating `moq-ffi` and every wrapper together per `AGENTS.md` when requested); keep publisher track retention named `Publisher Max Age` / `Max Age` so subscriber `Max Delay` is never conflated with it.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` triage of [#13580](https://github.com/moq-dev/moq/issues/13580)):

- ✅ Add **`Max Delay`** (`opt(i)`, milliseconds: `0` = absent/unlimited, `value + 1` = `value` ms) to `DATAGRAMS` and `DATAGRAMS_UPDATE` on `moq-lite-08-wip` (and `kixel-00-wip` MoQ links) in `drafts/draft-lcurley-moq-lite.md`, matching [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md) (rejected: naming the field `Max Age`; modifying frozen `moq-lite-07`).
- ✅ Expose `max_delay()` and `set_max_delay(Option<Duration>)` on `datagram::Consumer` (and aggregate `max_delay()` on `datagram::Producer` and `datagram::Request`) in `rs/moq-net`, mirroring `priority()` / `set_priority(i8)` at `rs/moq-net/src/model/datagram.rs:836-853`, and mirror `maxDelay` / `setMaxDelay` in `js/net` if still present (rejected: changing `broadcast.datagrams(...)` to take an options struct; adding `libmoq` or `moq-ffi` bindings in this quest).
- ✅ Have relays aggregate and propagate the largest `Max Delay` requested by their live active consumers upstream (where `None` / unlimited is larger than any finite duration) and wire `DatagramServe` in `rs/moq-net/src/lite/publisher.rs:3281-3351` into `DatagramTerms` / `DatagramSend` (rejected: forwarding only the narrowest bound; leaving `DatagramServe` hardcoded to `None`).

### 1. Specification (`drafts/draft-lcurley-moq-lite.md` and `doc/concept/moq-lite.md`)

- Add `Max Delay opt(i)` (in milliseconds: `0` = absent/unlimited, `value + 1` = `value` ms, matching `opt(i)` in `#varint` and `SUBSCRIBE` `Anchor::Live`) after `Subscriber Priority (8)` in both `DATAGRAMS` (`drafts/draft-lcurley-moq-lite.md:958-970`) and `DATAGRAMS_UPDATE` (`drafts/draft-lcurley-moq-lite.md:972-978`) on `moq-lite-08-wip` (and `kixel-00-wip` MoQ data-plane streams, which inherit `moq-lite-08-wip` framing).
- Update the Datagrams Stream overview (`drafts/draft-lcurley-moq-lite.md:242`), `#expiration`, `#datagrams-message`, and `doc/concept/moq-lite.md` to state:
  - `Max Delay` is the subscriber's queueing delay allowance in milliseconds; absent (`0`) or `0 ms` (wire `1`) means unlimited (no datagram queueing deadline, matching `SUBSCRIBE` where `Max Delay = 0` bounds groups alone so reusing it never silences a datagram track).
  - A publisher with a finite nonzero `Max Delay` MAY drop a queued datagram once it would wait in the queue longer than `Max Delay`, on top of the path's own one-way propagation delay (matching `DatagramSend::deadline` at `rs/moq-net/src/lite/publisher.rs:3218-3231`, so a path whose one-way delay exceeds `Max Delay` still delivers unqueued datagrams).
  - A relay requests upstream the largest `Max Delay` among its live consumers (unlimited if any consumer omits it or asks for `0 ms`) while enforcing each downstream consumer's own `Max Delay` on that consumer's hop.
  - `moq-lite-07` carries no `Max Delay` on `DATAGRAMS` or `DATAGRAMS_UPDATE`.

### 2. Rust model and wire (`rs/moq-net`)

- **Model (`rs/moq-net/src/model/datagram.rs`)**:
  - Replace `State::priorities: super::slots::Slots<Option<i8>>` (`rs/moq-net/src/model/datagram.rs:179`) with `consumers: super::slots::Slots<Option<Demand>>`, where `pub(crate) struct Demand { pub priority: i8, pub max_delay: Option<Duration> }` (`Default` has `priority: DEFAULT_PRIORITY`, `max_delay: None`), keeping `None` for passive observers (`Consumer::observe`).
  - Compute aggregate `State::demand(&self) -> Option<Demand>`: returns `None` when no active consumers exist; otherwise highest `priority` and largest `max_delay` across active consumers, where `None` (unlimited) dominates any finite `Some(d)` (for example `[Some(100ms), Some(500ms)] -> Some(500ms)` and `[Some(100ms), None] -> None`).
  - Add on `datagram::Consumer` (mirroring `priority` / `set_priority` at `rs/moq-net/src/model/datagram.rs:836-853`):
    - `pub fn max_delay(&self) -> Option<Duration>` (returns `None` by default or when ended).
    - `pub fn set_max_delay(&mut self, max_delay: Option<Duration>)` (normalizes `Some(Duration::ZERO)` to `None` so reusing a `SUBSCRIBE` zero bound never silences a datagram track or causes relay aggregation to narrow unlimited to a peer's finite bound; updates the slot's `max_delay`, preserving its priority and activating `reading` on a passive/lookup slot just as `set_priority` does; update `set_priority` so it preserves any already-set `max_delay`).
    - Preserve both `priority` and `max_delay` in `Consumer::clone` (`rs/moq-net/src/model/datagram.rs:869`).
  - Add `pub fn max_delay(&self) -> Option<Duration>` on `datagram::Producer` and `datagram::Request` (returning `None` when no consumers are active or any active consumer is unlimited), plus `pub(crate) fn demand(&self) -> Option<Demand>` on `Request` and `pub(crate) fn poll_demand(&self, waiter: &kio::Waiter, last: Option<Demand>) -> Poll<Option<Demand>>` on `Producer` so `lite::Subscriber` watches priority and max delay together without conflating "no active consumers" (`None`) and "active consumer with unlimited max delay" (`Some(Demand { max_delay: None, .. })`).
- **Wire codec (`rs/moq-net/src/lite/version.rs`, `rs/moq-net/src/lite/datagram.rs`, `rs/moq-net/src/fuzz.rs`)**:
  - Add `Version::has_datagram_max_delay(self) -> bool` in `rs/moq-net/src/lite/version.rs`, returning `false` for `Lite01..=Lite07` and `true` for `Lite08` and `Kixel` (so `moq-lite-07` remains frozen while `moq-lite-08-wip` edge sessions and `kixel-00-wip` relay links both carry `Max Delay`).
  - Add `pub max_delay: Option<Duration>` to `lite::Datagrams` (`rs/moq-net/src/lite/datagram.rs:106-170`) and `lite::DatagramsUpdate` (`rs/moq-net/src/lite/datagram.rs:173-196`).
  - When `version.has_datagram_max_delay()`, encode `Max Delay opt(i)` in whole milliseconds rounded up (matching `Anchor::Live` `wire_millis` in `rs/moq-net/src/lite/subscribe.rs:541` so sub-millisecond nonzero values round up to `1 ms` and `Duration::MAX` saturates cleanly instead of failing with `EncodeError::TooLarge`, while `None` or `Some(Duration::ZERO)` encodes as `0`), and decode via `r.varint_opt()?.filter(|&ms| ms > 0).map(Duration::from_millis)` so both wire `0` and wire `1` (`0 ms`) decode to `None`. On `Lite07`, omit the field on encode and decode `max_delay: None`.
  - Update codec fuzz coverage in `rs/moq-net/src/fuzz.rs` for `lite::Datagrams` and `lite::DatagramsUpdate`.
- **Publisher (`rs/moq-net/src/lite/publisher.rs`)**:
  - Update `DatagramServe` (`rs/moq-net/src/lite/publisher.rs:3281-3351`): call `consumer.set_max_delay(msg.max_delay)` in `start` and `consumer.set_max_delay(update.max_delay)` in `update`, remove the hardcoded `None`, and pass `msg.max_delay` / `update.max_delay` through the existing `DatagramTerms::new(priority, max_delay)` (keeping its `max_delay.filter(|max| !max.is_zero())` safeguard at `rs/moq-net/src/lite/publisher.rs:3137-3142`) into `DatagramSend` and `send.steer(self.terms)`.
  - In `SubscribeServe::datagrams` / `SubscribeServe::update` (`Self::Datagrams`, `rs/moq-net/src/lite/publisher.rs:2599, 3407`) and `LegacyDatagrams` (`rs/moq-net/src/lite/publisher.rs:3047, 3070`, when `self.demand`), also call `consumer.set_max_delay(terms.max_delay)` so a relay bridging a `moq-lite-05/06` downstream subscriber to a `moq-lite-08-wip` / `kixel-00-wip` upstream propagates its bound too.
- **Subscriber (`rs/moq-net/src/lite/subscriber.rs`)**:
  - Update `DatagramServe` (`rs/moq-net/src/lite/subscriber.rs:3644-4000`) to read the initial `Demand` from `request.demand()` in `DatagramState::Open`, send `max_delay` on `lite::Datagrams`, and in `DatagramState::Live` watch `producer.poll_demand(...)` to send `lite::DatagramsUpdate { priority, max_delay }` whenever the wire-visible demand changes.
  - On `moq-lite-07` (`!version.has_datagram_max_delay()`), compare only `priority` when deciding whether to send `DATAGRAMS_UPDATE` so `max_delay`-only changes never emit redundant wire updates.

### 3. JavaScript (`js/net`, if still present before `retire-js-protocol-port`)

- **Model (`js/net/src/datagram.ts`, `js/net/api/index.api.md`)**:
  - Add `get maxDelay(): Duration | null` (default `null`) and `setMaxDelay(value: Duration | null): void` on `Datagram.Consumer` (mirroring `priority` / `setPriority` at `js/net/src/datagram.ts:352-363`, validating non-null values with `Duration.is` and `wireMillis` from `js/net/src/internal.ts:81`, normalizing `Duration.ZERO` to `null` to match Rust, and preserving `maxDelay` across `clone()`).
  - Track `{ priority: number; maxDelay: Duration | null } | undefined` per consumer in `State.consumers`, aggregate highest `priority` and largest `maxDelay` (`null` dominates any finite `Duration`), expose `get maxDelay(): Getter<Duration | null>` on `Datagram.Producer` and `Datagram.Request` (comparing `Duration` by value so equal durations do not fire spurious updates), and update `js/net/api/index.api.md`.
- **Wire and session (`js/net/src/lite/version.ts`, `js/net/src/lite/datagram.ts`, `js/net/src/lite/subscriber.ts`, `js/net/src/lite/publisher.ts`)**:
  - Add `hasDatagramMaxDelay(version)` (`false` for `DRAFT_01..=DRAFT_07`, `true` for `DRAFT_08`+) and add `maxDelay?: Duration | null` to `Datagrams` and `DatagramsUpdate` encoded/decoded via `Duration.encodeOptional` / `Duration.decodeOptional` (`js/net/src/lite/duration.ts`, normalizing `0 ms` / wire `1` to `null` to match Rust).
  - In `js/net/src/lite/subscriber.ts:1278-1325`, send `maxDelay` in `Datagrams` and watch both `producer.priority` and `producer.maxDelay` to emit `DatagramsUpdate` on `DRAFT_08`+ (skipping `maxDelay`-only updates on `DRAFT_07`).
  - In `js/net/src/lite/publisher.ts:3422-3465`, apply `track.setMaxDelay(msg.maxDelay)` on `Datagrams` and on `DatagramsUpdate` so JS relays propagate the largest `maxDelay` upstream, and in `#runDatagrams` (`js/net/src/lite/publisher.ts:3530-3580`) drop a datagram waiting on `writer.ready` once its age exceeds the consumer's `maxDelay` (in addition to the 20 ms local buffer `MAX_AGE`).

### 4. Verification

- **Model unit tests (`rs/moq-net/src/model/datagram/tests.rs` and `js/net/src/datagram.test.ts`)**: `max_delay()` / `set_max_delay()`, `Some(Duration::ZERO)` normalizing to `None`, `clone()` preservation, passive observer activation, and multi-consumer aggregation (`[Some(100ms), Some(500ms)] -> Some(500ms)`, `[Some(100ms), None] -> None`, `[Some(0ms), Some(500ms)] -> None`, and narrowing back when the widest consumer leaves or lowers its bound).
- **Wire codec tests (`rs/moq-net/src/lite/datagram/test.rs` and `js/net/src/lite/datagram.test.ts`)**: `Datagrams` and `DatagramsUpdate` roundtrips on `Lite08` and `Kixel` (`None`, `Some(500ms)`, sub-ms rounding up, `Duration::MAX`, wire `1` (`0 ms`) decoding to `None`), and confirmation that `Lite07` omits `Max Delay` on encode and decodes `None`.
- **Publisher, subscriber, and relay tests (`rs/moq-net/src/lite/publisher/serve_group_test.rs`, `rs/moq-net/src/lite/subscriber/tests.rs`, `js/net/src/lite/datagram-tracks.test.ts`)**:
  - `DatagramServe` passes initial and updated `max_delay` (with `None` and `Some(Duration::ZERO)` yielding no deadline) into `DatagramSend::deadline` / `send_datagram_by`.
  - Multi-hop relay (including over `kixel-00-wip` and mixed `moq-lite-07` + `moq-lite-08-wip` downstream consumers) requests the largest `Max Delay` upstream, sends `DATAGRAMS_UPDATE` as consumers join/update/leave, and enforces each downstream consumer's own `Max Delay` on its hop.
  - `moq-lite-07` sessions emit no spurious `DATAGRAMS_UPDATE` when only `max_delay` changes.
- **Bufferbloat delivery check (`rs/moq-tokio/tests/integration/datagram_delivery.rs`)**: extend `benchmark_datagram_delivery` to run `moq-lite-08-wip` on `under_max_delay` and `over_max_delay` using `datagrams.set_max_delay(Some(MAX_DELAY))` directly (no dummy stream track subscription), confirming `p99` stays bounded on the 4 Mbit/s -> 2 Mbit/s bufferbloated link while the loopback viewer loses zero datagrams.
- Run `just check`, `just drafts check`, and `just test interop --all`.

Public API: additive `max_delay()` / `set_max_delay(Option<Duration>)` on `moq_net::datagram::Consumer` and `max_delay()` on `Producer` / `Request` (mirrored as `maxDelay` / `setMaxDelay` on `Datagram.Consumer` and `maxDelay` on `Producer` / `Request` in `@moq/net` if hand-written `js/net` is still present). Wire: adds `Max Delay opt(i)` to `DATAGRAMS` and `DATAGRAMS_UPDATE` on `moq-lite-08-wip` (`drafts/draft-lcurley-moq-lite.md`) and `kixel-00-wip` MoQ links, leaving `moq-lite-07` unchanged.

## Required

- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - introduces the `moq-lite-08-wip` wire version and Kixel link data-plane framing where `DATAGRAMS` and `DATAGRAMS_UPDATE` carry `Max Delay`
- [Per-stream and per-datagram deadlines](/quest/0.22.x/quic-deadline.md) - brings back `DatagramTerms`, `DatagramSend::deadline` and `send_datagram_by`, which this quest feeds from `DATAGRAMS` `Max Delay`; [#13507](https://github.com/moq-dev/moq/pull/13507) added them and was reverted, and the `publisher.rs` lines cited above are from before the revert

## Closes

- [#13580](https://github.com/moq-dev/moq/issues/13580)

## Related

- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - renames subscriber `Max Age` to `Max Delay` on `moq-lite-08-wip` `SUBSCRIBE` and `Anchor::Live`
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - may retire hand-written `js/net` before this quest runs
- [Retire the hand-written libmoq crate](/quest/0.24/c-retire.md) - freezes `libmoq` to bug fixes only
