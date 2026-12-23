# [L] Remove wire Min Age on moq-lite-08-wip and relay join-placement state

## Goal

Delete `Min Age` completely from the `moq-lite-08-wip` wire format (`drafts/draft-lcurley-moq-lite.md`) and from `Start::Live` across `rs/moq-net`, `js/net` (if still present before [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), and all language bindings in `phase = "breaking"`, keeping `Group Order` (`Ascending` / `Descending`), using strict `Start::Live { max }` (`max = 0` for latest only, no 1-bit `Latest` anchor), deleting the per-`Min Age` relay join-placement state machine so relays fold live subscribers into one upstream range per `(priority, order)` with `max(Max Age)` and serve warm live joins in 0 upstream RTTs (revisiting [#13239](https://github.com/moq-dev/moq/issues/13239)), and keeping playout latency purely inside `@moq/watch` and `moq-audio` / `moq-watch`.

Boundaries and non-goals: keep `Group Order (8)` on the wire and `Order` (`Ascending` / `Descending`) in the public API (do not delete or deprecate `Group Order`); do not add a 1-bit `Latest` anchor type; keep a temporary `moq-lite-07` wire migration shim so `0.22` and `0.23` relays interoperate side-by-side during rollouts (marked for deletion on the next bump after `0.23`).

## Plan

Decided 2026-12-23 (maintainer, post-brainstorm on PR #13282):

- ✅ Delete `Min Age` completely from `moq-lite-08-wip` and from `moq-net` / `js/net` / bindings `Start::Live` (rejected: keeping `Min Age` as a two-tier wire scheduling knob).
- ✅ Keep `Group Order` (`Ascending` = HoLB in order until `max_age` is hit; `Descending` = newest-first + backfill within `max_age`) on both the wire and public API (rejected: removing or deprecating `Group Order`).
- ✅ Use strict `Start::Live { max }` with `max = 0` for latest only and no 1-bit `Latest` anchor: `max = 0` = latest group only; `max > 0` = every group within `max` of the live edge; `max = None` = history / no subscriber expiration. Widening `max` on an unpinned `Live` range via `SUBSCRIBE_UPDATE` continues recovering `SUBSCRIBE_OLD` groups now within `max` (`rs/moq-net/tests/integration/widened_max_age.rs:221`), so callers wanting "start at latest `n`, then keep superseded groups without replaying `< n`" join with `max = 0` and either switch to `Start::Time(n)` (when `max = None`) or retune `max` via `SUBSCRIBE_UPDATE` after `SUBSCRIBE_START` while filtering any re-offered groups `< n` locally (or accept bounded backfill where appropriate).
- ✅ Delete the per-`Min Age` relay join-placement state machine so relays fold all live subscribers into one upstream range per `(priority, order)` with `max(Max Age)` and warm relays serve live joins in 0 upstream RTTs.
- ✅ Keep playout latency purely inside `@moq/watch` and `moq-audio` / `moq-watch` (not on the wire, and not needed in `moq-mux` exports).

### 1. Specification (`drafts/draft-lcurley-moq-lite.md`, `moq-lite-08-wip`)

Update `#subscribe` (`Anchor`, `Live`, and Anchor Resolution & Relay Caching Rules, lines 785-835):
- Remove `[Min Age opt(i)]` from `Anchor` (`Anchor Type = 0x3` **Live** carries `Max Age opt(i)` only).
- Define `Live` semantics strictly by `Max Age`:
  - `Max Age = 0 ms` (wire `1`): latest group only.
  - `Max Age > 0`: latest group plus every older group within `Max Age` of the live edge.
  - `Max Age` absent (wire `0`): unbounded history / no subscriber expiration (bounded only by publisher's `Max Age`).
- Keep `Group Order (8)` (`0x0` = descending, `0x1` = ascending) in `SUBSCRIBE` `Range` and `SUBSCRIBE_UPDATE` `Retune`: `Ascending` delivers in key order (HoLB until `Max Age` expires old groups); `Descending` delivers newest-first with backfill within `Max Age`.
- Simplify Anchor Resolution & Relay Caching Rules: relays no longer track per-`(Min Age, End)` upstream joins; a relay folds live subscribers per `(priority, order)` (and `end`) with `max(Max Age)` and serves a warm live join directly from its open upstream copy in 0 upstream RTTs whenever its held upstream subscription already covers the requested `Max Age`.
- Document the `moq-lite-07` `Min Age` field as a temporary `0.22` -> `0.23` migration shim for deletion on the next bump after `0.23`.

### 2. Wire, public API, and bindings (`rs/moq-net`, `js/net`, `rs/moq-mux`, `js/hang`, bindings)

Update Rust, JS (if hand-written `js/net` and `js/hang` are still present before [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md)), and every language binding in the same PR (per `AGENTS.md` Cross-Package Sync):
- **`rs/moq-net/src/model/subscription.rs:205-375`**:
  - Replace `Start::Live { min: Option<Duration>, max: Option<Duration> }` with `Start::Live { max: Option<Duration> }`.
  - Update `Start::LATEST` (`subscription.rs:296`) to `Start::Live { max: Some(Duration::ZERO) }` and remove `Start::within` (`subscription.rs:308`).
  - Keep `pub enum Order` (`Ascending`, `Descending`), `Range::order`, `Range::with_order`, and `Fill::order`.
  - Simplify `Range::retunes` (`subscription.rs:372`): any two `Start::Live { .. }` ranges with the same `end` retune `max`, `priority`, and `order` in place via `SUBSCRIBE_UPDATE`.
- **`rs/moq-net/src/lite/subscribe.rs:97,506-540` and `rs/moq-net/src/lite/version.rs`**:
  - Remove `min` from `lite::Anchor::Live { max }` and omit `Min Age` on `moq-lite-08-wip`.
  - Add a clearly marked temporary `moq-lite-07` migration shim (for deletion on the next bump after `0.23`):
    - On outbound `moq-lite-07` encode, write `Min Age = 0 ms` (wire `1`) when `max == Some(Duration::ZERO)` so `0.22` peers serve the latest group only, and `Min Age` absent (`0`) otherwise so `Max Age` bounds scope.
    - On inbound `moq-lite-07` decode (`rs/moq-net/src/lite/publisher.rs` and `js/net` if present), handle `Min Age = 0 ms` (wire `1`) specially so `0.22` peers sending `Live { min: 0, max: None }` (`ietf/publisher` `live_join`, `Bounds::legacy` for `lite-01/02`, `moq-stats`, `js/stats`) or `Live { min: 0, max: Some(d > 0) }` (`moq-transcode`, `moq-webrtc`) never replay retained history during rollout: map `(min = 0, max = 0)` to `Start::LATEST`, and for `(min = 0, max != 0)` place locally at the hop's current latest group immediately if held, or attach with `Start::LATEST` until the first group / live edge resolves on a cold copy, then lock the inbound range to `Start::Time(latest)` (when `max = None`) or a locally placed `Joined` (`Joining::At(latest)`) range carrying `max` (when `max = Some(d)`). This stays confined to the temporary `moq-lite-07` shim and needs zero retained per-`(Min Age, End)` upstream join-placement state. For `min = None` or `min > 0` on inbound `moq-lite-07`, drop `min` into `Start::Live { max }`.
- **`js/net/src/track.ts:467-516` and `js/net/src/lite/subscribe.ts:170`** (if still present):
  - Change `export interface Live { max?: Duration | null }` (drop `min`), mirror the `moq-lite-08-wip` / `moq-lite-07` shim in `js/net/src/lite/subscribe.ts`, keep `Order` / `Range.order` / `Fill.order`, and update `js/net/api/index.api.md`.
- **Keep playout latency out of `moq-mux` exports and wire bindings**:
  - Remove `Delay::min` / `Delay::with_min` from `moq_mux::container::Delay` (`rs/moq-mux/src/container/consumer.rs:390-488`), `js/hang/src/container/consumer.ts:20-85` (if still present), `MoqDelay` (`rs/moq-ffi/src/consumer.rs:28-55`), `moq_delay` (`rs/libmoq/src/api.rs:918-965`), Python `Delay` (`py/moq-rs/moq/_records.py:200`), Go `Delay` (`go/wrapper/records.go:79`), Swift `Delay` (`swift/Sources/Moq/Aliases.swift:48`), and Kotlin `Delay` (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/Aliases.kt:256`).
  - Keep playout latency purely inside `@moq/watch` (`js/watch/src/sync.ts`, `audio/decoder.ts`, `video/decoder.ts`), `moq-audio` / `moq-video` decode options and their binding output configs (`MoqAudioDecoderOutput` at `rs/moq-ffi/src/audio.rs:229`, `MoqVideoDecoderOutput` at `rs/moq-ffi/src/video.rs:1013`, plus Python/Go/Swift/Kotlin wrappers carrying local playout delay separately from wire `max`), `moq-watch`, and MKV/FLV release `jitter::Buffer` (taking its own release delay rather than overloading wire `Delay::min`).

### 3. Delete the per-`Min Age` relay join-placement state machine

Delete the upstream per-join tracking machinery in `rs/moq-net` (and mirror in `js/net` if still present):
- **`rs/moq-net/src/model/track/demand/ranges.rs:146,161,174,216,228,272,304,352`**: replace the per-`(min, end)` `joins` map with one folded live range per `(priority, order)` (and `end`) carrying `max(Max Age)`.
- **`rs/moq-net/src/model/subscription.rs:67-93,523-566`**: delete `Subscription::joins` (`Vec<JoinAsk>`) and `JoinAsk`.
- **`rs/moq-net/src/model/subscription/window.rs:97-115,437,704,996,1479-1555`**: delete `Joining::Since`, `Holdings::answers_joins`, `Holdings::answered_join`, and the per-join upstream wait in `Window::place_range`. Keep `Anchor::Joined` (`0x4`) and `Joining::At(group)` intact for route-switch and failover resumes.
- **`rs/moq-net/src/model/track/slot.rs:362-495`**: delete `Holdings::join`'s `Min Age` lookup and `answers_joins` / `answered_join` upstream placement wait.
- **`rs/moq-net/src/model/track/state.rs:160,1985`, `producer.rs:1016`, `upstream.rs:35`, `demand.rs:916`, `subscriber.rs:2093`, `cursor.rs:1671`, `resume/copy.rs:246`, `resume/fold.rs:114-165`**: delete `answers_joins`, `Joining::Since`, and per-join tick tracking.
- **`rs/moq-net/src/lite/subscriber.rs:4115,4216,4245,4494-4685`**: delete `join_ticks`, `join_probes`, `wire_join`, `retain_joins`, and per-join `SUBSCRIBE_UPDATE` probes; simplify `starts_past` (`subscriber.rs:4535`).
- Mirror these deletions in `js/net/src/window.ts` (`Joining`, `answersJoins`, `answeredJoin`, `joins`, `#placeRange`), `js/net/src/demand.ts`, `js/net/src/track.ts`, `js/net/src/lite/subscriber.ts` (`joinTicks`, `joinProbes`, `wireJoin`), and `js/net/src/internal.ts` if still present.
- **0-uplink-RTT warm relay joins ([#13239](https://github.com/moq-dev/moq/issues/13239))**: when a relay already holds an open upstream live subscription covering the downstream subscriber's `Max Age`, serve the new viewer immediately from the held live edge without sending an upstream `SUBSCRIBE_UPDATE` or waiting on `SUBSCRIBE_START`.

### 4. Migrate callers that want "latest `n`, then keep superseded groups"

Update every caller that previously relied on `Start::Live { min: Some(0), max }`, keeping `a_widened_reader_gets_what_was_skipped` (`rs/moq-net/tests/integration/widened_max_age.rs:221`) intact (widening `max` on an unpinned `Live` range continues recovering `SUBSCRIBE_OLD` groups now within `max`):
- **`rs/moq-transcode/src/feed.rs:390-395,413`**: join with `Start::LATEST` (`max = 0`, `Order::Ascending`), retune `max` to `Some(SUPERSEDED)` (`1s`) via `SUBSCRIBE_UPDATE` after `SUBSCRIBE_START` / first group `n` resolves, and drop any re-offered group `< n` locally (preserving the `join` edge freeze at `feed.rs:413` without re-transcoding pre-join groups).
- **`rs/moq-stats/src/consume.rs:45-49` (`OutcomeConsumer`) and `js/stats/src/consumer.ts:209` (`OutcomeReader`)**: join with `Start::LATEST` (`max = 0`, `Order::Ascending`), then once `SUBSCRIBE_START` / first group `n` resolves, replace the range with `Start::Time(n)` (`Order::Ascending`) so pre-join retained history is never replayed and consecutive interval groups never expire.
- **`rs/moq-net/src/ietf/publisher.rs:9745,9779` (`ServeRange::request`, `live_join`) and `js/net/src/ietf/publisher.ts:3184,3200` (`LIVE_JOIN`, `serveRequest`)**: attach initially with `Start::LATEST` (`max = 0`), then once `edge.latest` resolves replace the range with `Start::Time(start_group)` so retained history is never replayed and steady-state `moq-transport` groups never expire.
- **`rs/moq-net/src/lite/publisher.rs:3969-3980` (`Bounds::legacy` for `moq-lite-01/02`)**: attach initially with `Start::LATEST` (`max = 0`), then replace the range with `Start::Time(joined_group)` once the first group / live edge resolves.
- **`rs/moq-webrtc/src/egress.rs:376-378`**: subscribe directly with `Start::Live { max: Some(MAX_DELAY) }` (`100ms`), accepting up to `100ms` bounded backfill on join without adding an extra join RTT.
- **`rs/libmoq/src/consume.rs:911-935`**: keep default raw reads at `Start::LATEST` (`max = 0`); callers specifying `max > 0` accept bounded backfill within `max`, and callers retuning via `moq_consume_raw_update` follow the standard `widened_max_age` contract (with `Start::Time(n)` available when a hard floor is needed).
- **`rs/moq-audio/src/encode/producer.rs:1306` (`replay_budget`) and `js/publish/src/audio/encoder.ts:1508` (`replayBudget`)**: bound retained audio replay by `max` alone.
- **Other `Start::Live` callers**: drop `min` across `rs/moq-audio/src/decode/consumer.rs:83-88`, `rs/moq-video/src/decode/consumer.rs:415-465` (`decode::Start::Latest` joins at `max = playout_delay + warmup` or `Start::LATEST`, then retunes/switches to `Start::Time(join_group)` when wider `max` is requested), `rs/moq-json/src/snapshot/consumer.rs:80,105`, `rs/moq-hls/src/export/rendition.rs:85` (`feed_range`), `rs/moq-mux/src/container/source.rs:163,778`, `rs/moq-watch/src/media.rs:918-921,985-989`, and remaining tests/examples/benchmarks.

### 5. Verification

- Wire, model, and relay tests in `rs/moq-net` (and `js/net` if present):
  - `moq-lite-08-wip` `Anchor::Live` carries `Max Age` only while keeping `Group Order (8)` (`Ascending` HoLB until `max_age`; `Descending` newest-first + backfill within `max_age`).
  - `Start::LATEST` (`max = 0`) delivers latest group only; `SUBSCRIBE_UPDATE` widening `max` on an unpinned `Live` range keeps recovering `SUBSCRIBE_OLD` groups now within `max` (`a_widened_reader_gets_what_was_skipped` at `rs/moq-net/tests/integration/widened_max_age.rs:221`), while `Start::Time(n)` pins a hard floor at `n` and `moq-transcode` drops any re-offered `< n` locally.
  - Relay fan-in folds multiple live subscribers with different `Max Age` budgets into one upstream range per `(priority, order)` carrying `max(Max Age)` with zero per-join `SUBSCRIBE_UPDATE` probes.
  - Warm relay join RTT test in `rs/moq-net/tests/integration/startup_rtts.rs:180` (`lite07_warm_join_through_a_relay` and a new `moq-lite-08-wip` counterpart): confirm warm joins through a `0.23` relay pay **0 uplink RTTs** (`catalog: RTT * 3`, `media: RTT * 4`), while cold joins and joins widening `Max Age` past the relay's upstream budget still query upstream.
  - Mixed-version rollout tests: `0.22` (`moq-lite-07`) <-> `0.23` (`moq-lite-07` shim and `moq-lite-08-wip`) clients and relays interoperate cleanly in both directions, including verifying that `0.22` `moq-transport` (`live_join`), `lite-01/02`, `moq-stats`, and `moq-transcode` sending `Min Age = 0` over `moq-lite-07` to a `0.23` relay start at the latest group without replaying retained history.
  - Caller tests for `moq-transcode`, `moq-stats` / `js/stats`, `ietf/publisher`, `moq-webrtc`, `libmoq`, `moq-audio`/`moq-video` `decode::Start::Latest`, and `replay_budget`.
- Mark PR title with `!` and list every removed/changed API and migration step under `## Impact` (leaving `MIGRATE.md` edits to the release cut).
- Run `just check`, `just drafts check`, `just test interop --all`, and `just test wire-compat`.

Public API: breaking removal of `min` from `Start::Live`, `Delay`, and binding `Delay` types across Rust, JS, and bindings (keeping `Order` / `Range.order` / `Fill.order`). Wire: removes `Min Age` from `Anchor::Live` on `moq-lite-08-wip` (`drafts/draft-lcurley-moq-lite.md`), keeps `Group Order (8)`, and keeps a temporary `moq-lite-07` migration shim.

## Required

- [Add moq-lite-08-wip and enable kixel-00-wip by default in moq-relay](/quest/0.23/kixel-net/lite-08-and-defaults.md) - introduces the `moq-lite-08-wip` wire version where `Min Age` is removed from `Anchor::Live`

## Related

- [Fix live-join Delay defaults and superseded join-group startup buffering](/quest/0.22.0/live-join-delay-defaults.md) - `0.22.0` consumer-side fix that stops sending `min == max` without changing `moq-lite-07`
- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - may retire hand-written `js/net` and `js/hang` before this quest runs
- [#13239](https://github.com/moq-dev/moq/issues/13239) - warm relay live-join uplink RTT issue cleanly resolved by deleting per-join upstream placement
- [#13269](https://github.com/moq-dev/moq/issues/13269) - originating live-join frame-drop issue closed by the `0.22.0` consumer quest
