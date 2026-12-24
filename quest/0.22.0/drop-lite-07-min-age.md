# [L] Stop using Min Age on moq-lite-07 and delete relay join-placement state

## Goal

Stop acting on `Min Age` in `moq-lite-07` on `main` across `rs/moq-net` and `js/net` while keeping the 2-varint `moq-lite-07` wire framing compatible with deployed `0.22.x` peers and preserving `phase = "additive"` (`just api-diff --deny` passes): encode `Min Age = 0 ms` (wire `1`) on outbound `moq-lite-07` only when `max == Some(Duration::ZERO)` and absent (`0`) otherwise, ignore inbound `Min Age` for `min = None` and `min > 0` while confining a ~25-line temporary local-only inbound `min = 0, max != 0` shim to `lite/publisher` so deployed `0.22.0..0.22.4` peers stay rollout-safe, delete the per-`Min Age` relay join-placement state machine so relays fold live subscribers into one upstream range per `(priority, order)` (and `end`) with `max(Max Age)` and serve warm live joins in 0 upstream RTTs (revisiting [#13239](https://github.com/moq-dev/moq/issues/13239)), and migrate in-repo `moq-net` callers that relied on `Live { min: Some(0), max }` in the same PR.

Boundaries and non-goals: keep the 2-varint `moq-lite-07` wire layout (`Min Age opt(i), Max Age opt(i)`) intact so deployed `0.22.x` peers never hit decode errors (actual wire field deletion belongs in [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md) on `moq-lite-08-wip`); do not break public Rust, JS, or binding signatures (`Start::Live { min, max }` keeps its fields until `0.23`, with `min` ignored and documented/deprecated where `just api-diff --deny` allows); keep `Group Order` (`Ascending` / `Descending`) and `Anchor::Joined` (`0x4`) / `Joining::At(group)` for route-switch resumes.

## Plan

Decided 2026-12-23 (maintainer, explicitly authorizing an exception to `0.22.0`'s no-wire-change contract to drop `Min Age` behavior and relay join-placement state on `main` now instead of waiting for `0.23`, superseding PR #13282, revised after `quest advise` on PR #13436):

- ✅ Stop doing `Min Age` on `moq-lite-07` in `0.22.0` (`main`) now, deleting 100% of the per-`Min Age` relay join-placement state machine while keeping a temporary (~25-line) local-only inbound `min == Some(0), max != Some(0)` shim confined to `lite/publisher.rs` / `js/net/src/lite/publisher.ts` for side-by-side `0.22.x` rollout safety and `wire-compat` (marked for deletion when `moq-lite-07` is retired after `0.23`) (rejected: leaving `Min Age` and relay join-placement active until `0.23`; ignoring inbound `min = 0` unconditionally and replaying full history to deployed `0.22.0..0.22.4` `moq-transport`/`moq-stats` peers).
- ✅ Keep `Group Order` (`Ascending` = HoLB in order until `max_age`; `Descending` = newest-first + backfill within `max_age`) on both the wire and public API.
- ✅ Use strict `Max Age` semantics (`max = 0` = latest only; `max > 0` = every group within `max` of the live edge; `max = None` = history / no subscriber expiration), keeping `a_widened_reader_gets_what_was_skipped` (`rs/moq-net/tests/integration/widened_max_age.rs:221`) intact.
- ✅ Delete the per-`Min Age` relay join-placement state machine now so relays fold live subscribers per `(priority, order)` (and `end`) with `max(Max Age)` and serve warm live joins in 0 upstream RTTs.

### 1. Wire codec, local inbound `min = 0` shim, and draft (`rs/moq-net`, `js/net`, `drafts/draft-lcurley-moq-lite.md`)

- **`rs/moq-net/src/lite/subscribe.rs:506-540` and `js/net/src/lite/subscribe.ts`**:
  - Keep reading and writing both `Min Age` and `Max Age` varints on `moq-lite-07` so deployed `0.22.x` peers decode every message cleanly.
  - On outbound `moq-lite-07` `Anchor::Live` encode: write `Min Age = 0 ms` (wire `1`) when `max == Some(Duration::ZERO)` so deployed `0.22` peers serve the latest group only, and `Min Age` absent (`0`) otherwise so `Max Age` governs backfill.
  - On inbound `moq-lite-07` `Anchor::Live` decode: discard `Min Age` for `min = None` and `min > 0` so `Max Age` alone governs delivery.
- **Temporary local-only inbound `min = 0` shim (`rs/moq-net/src/lite/publisher.rs` and `js/net/src/lite/publisher.ts`, marked for deletion on the next bump after `0.23`)**:
  - Confined strictly to the inbound `moq-lite-07` publisher handler (~25 lines, zero relay join-placement state): when a deployed `0.22.0..0.22.4` peer sends `Live { min: Some(0), max }` with `max != Some(0)` (e.g. `0.22.x` `moq-transport` `live_join`, `lite-01/02`, `moq-stats`, or `moq-transcode`), place locally at the hop's current latest group immediately if held, or attach initially with `Start::LATEST` (`max = 0`) on a cold copy until the first group / live edge `n` resolves, then lock the inbound range to `Start::Time(n)` (when `max = None`) or a locally placed `Joined` (`Joining::At(n)`) carrying `max` (when `max = Some(d)`).
  - For `(min = 0, max = 0)`, map directly to `Start::LATEST`. For `min = None` or `min > 0`, drop `min` into `Start::Live { min: None, max }`.
- **`rs/moq-net/src/model/subscription.rs:205-375` and `js/net/src/track.ts`**:
  - Keep `Start::Live { min, max }` signature intact for `phase = "additive"`, ignore `min` in track/window placement and `Range::retunes` (any two `Start::Live` ranges with the same `end` retune `max`, `priority`, and `order` in place via `SUBSCRIBE_UPDATE`), and mark `min` deprecated in docs (and `#[deprecated]` if `just api-diff --deny` accepts field deprecation).
  - Keep `Start::LATEST` with `max: Some(Duration::ZERO)` (which makes it latest-only regardless of `min`).
- **`drafts/draft-lcurley-moq-lite.md`**:
  - Note on `moq-lite-07` that `Min Age` is deprecated in favor of `Max Age` (encoded as `0 ms` only for `Max Age = 0 ms` and absent otherwise for compatibility with `0.22` peers, with full wire removal scheduled for `moq-lite-08-wip` in [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md)).

### 2. Delete the per-`Min Age` relay join-placement state machine

Delete upstream per-join tracking across `rs/moq-net` and `js/net` (keeping `Anchor::Joined` `0x4` and `Joining::At(group)` intact for route-switch/failover resumes and the local `lite/publisher` shim):

- **`rs/moq-net/src/model/track/demand/ranges.rs`**: replace the per-`(min, end)` `joins` map with one folded live range per `(priority, order)` (and `end`) carrying `max(Max Age)`.
- **`rs/moq-net/src/model/subscription.rs`**: delete `Subscription::joins` (`Vec<JoinAsk>`) and `JoinAsk` (internal crate fields).
- **`rs/moq-net/src/model/subscription/window.rs`**: delete `Joining::Since`, `Holdings::answers_joins`, `Holdings::answered_join`, and the per-join upstream wait in `Window::place_range`. Place `Start::Live { max, .. }` purely from `max` (`Some(ZERO)` = latest group only; `Some(d)` = every group within `d` of the live edge; `None` = from oldest).
- **`rs/moq-net/src/model/track/slot.rs`**, **`state.rs`**, **`producer.rs`**, **`upstream.rs`**, **`demand.rs`**, **`subscriber.rs`**, **`cursor.rs`**, **`resume/copy.rs`**, **`resume/fold.rs`**: delete `answers_joins`, `answered_join`, `joins_answered`, `Joining::Since`, and per-join tick tracking.
- **`rs/moq-net/src/lite/subscriber.rs`**: delete `join_ticks`, `join_probes`, `wire_join`, `retain_joins`, and per-join `SUBSCRIBE_UPDATE` probes; simplify `starts_past`. **Mixed `0.22.x` upstream backfill guard**: when a folded `moq-lite-07` live range was initially sent with `Min Age = 0` (because `max == 0`) and a later viewer raises the folded `max` above `0`, retire/replace that range with a fresh `Live` range carrying absent `Min Age` (`0`) instead of retuning in place, so a deployed `0.22.0..0.22.4` upstream (which pinned the `min = 0` range at group `n` and never moves a retuned start backward) still serves backfill `< n`.
- Mirror these deletions (and the `max: 0 -> > 0` range-replace guard on `moq-lite-07`) in `js/net/src/window.ts`, `js/net/src/demand.ts`, `js/net/src/track.ts`, `js/net/src/lite/subscriber.ts`, and `js/net/src/internal.ts`.
- **0-uplink-RTT warm relay joins ([#13239](https://github.com/moq-dev/moq/issues/13239))**: when a relay already holds an open upstream live subscription covering the downstream subscriber's `Max Age`, serve the new viewer immediately from the held live edge without sending an upstream `SUBSCRIBE_UPDATE` or waiting on `SUBSCRIBE_START`.

### 3. Migrate direct `moq-net` callers that relied on `Live { min: Some(0), max }`

Update every direct `moq-net` / `js/net` caller that previously relied on `min: Some(0)` with `max > 0` or `max = None` to suppress pre-join history (all `Delay`-based media and raw SDK callers migrate first in [live-join-delay-defaults](/quest/0.22.0/live-join-delay-defaults.md)), keeping `a_widened_reader_gets_what_was_skipped` (`rs/moq-net/tests/integration/widened_max_age.rs:221`) intact and never widening an unpinned `Live` range where pre-join backlog must not be re-downloaded:

- **`rs/moq-transcode/src/feed.rs`**: join with `Start::LATEST` (`max = 0`, `Order::Ascending`), then once group `n` resolves pin `Start::Time(n)` (switching back to `Start::Live { min: None, max: Some(SUPERSEDED) }` once `live_edge - n > SUPERSEDED` so wire-side `Max Age` resumes without re-downloading `< n`), or accept `SUPERSEDED` (`1s`) bounded backfill directly like `moq-webrtc`.
- **`rs/moq-stats/src/consume.rs` (`OutcomeConsumer`) and `js/stats/src/consumer.ts` (`OutcomeReader`)**: join with `Start::LATEST` (`max = 0`, `Order::Ascending`), then once `SUBSCRIBE_START` / first group `n` resolves replace the range with `Start::Time(n)` (`Order::Ascending`) so pre-join retained history is never replayed and consecutive interval groups never expire.
- **`rs/moq-net/src/ietf/publisher.rs` (`live_join`, `ServeRange::request`) and `js/net/src/ietf/publisher.ts` (`LIVE_JOIN`, `serveRequest`)**: attach initially with `Start::LATEST` (`max = 0`), then once `edge.latest` resolves replace the range with `Start::Time(start_group)` so retained history is never replayed and steady-state `moq-transport` groups never expire.
- **`rs/moq-net/src/lite/publisher.rs` (`Bounds::legacy` for `moq-lite-01/02`)**: attach initially with `Start::LATEST` (`max = 0`), then replace the range with `Start::Time(joined_group)` once the first group / live edge resolves.
- **`rs/moq-webrtc/src/egress.rs`**: subscribe directly with `Start::Live { min: None, max: Some(MAX_DELAY) }` (`100ms`), accepting up to `100ms` bounded backfill on join without an extra join RTT.
- **`rs/moq-audio/src/encode/producer.rs` (`replay_budget`) and `js/publish/src/audio/encoder.ts` (`replayBudget`)**: bound retained audio replay by `max` alone.
- **`rs/moq-bench/src/connection/churn.rs:210` (`lossless`)**: join with `Start::LATEST` (`max = 0`, `Order::Ascending`), then pin `Start::Time(n)` once the first group / live edge resolves so lossless chat benchmark readers do not replay pre-join history.

### 4. Verification

- Wire, model, and relay tests in `rs/moq-net` and `js/net`:
  - Outbound `moq-lite-07` writes `Min Age = 0` only when `max == 0` and absent otherwise; inbound ignores `min = None` and `min > 0`, and the local-only `lite/publisher` `min = 0` shim prevents deployed `0.22.0..0.22.4` `moq-transport`, `lite-01/02`, `moq-stats`, and `moq-transcode` peers from receiving replayed history during rollout.
  - `Start::LATEST` (`max = 0`) delivers latest group only; `SUBSCRIBE_UPDATE` widening `max` on an unpinned `Live` range keeps recovering `SUBSCRIBE_OLD` groups now within `max` (`widened_max_age.rs:221`), while `Start::Time(n)` pins a hard floor at `n`.
  - Relay fan-in folds multiple live subscribers with different `Max Age` budgets into one upstream range per `(priority, order)` carrying `max(Max Age)` with zero per-join `SUBSCRIBE_UPDATE` probes; add a mixed-version test confirming that when Viewer A opens a `max = 0` (`Min Age = 0`) range to a `0.22`-style upstream and Viewer B then joins with `max = 5s`, replacing the range with absent `Min Age` delivers B's backfill `< n`.
  - Warm relay join RTT test in `rs/moq-net/tests/integration/startup_rtts.rs` (`lite07_warm_join_through_a_relay`): confirm warm joins through a relay pay 0 uplink RTTs, while cold joins and joins widening `Max Age` past the relay's upstream budget still query upstream.
  - Caller tests for `moq-transcode`, `moq-stats` / `js/stats`, `ietf/publisher`, `lite-01/02` legacy publisher, `moq-webrtc`, `replay_budget`, and `moq-bench` `lossless`.
- Run `just check`, `just api-diff --deny`, `just drafts check`, `just test interop --all`, and `just test wire-compat`.

Public API: additive / behavior-only (zero breaking Rust, JS, CLI, or binding signature changes; passes `just api-diff --deny`). Wire: `moq-lite-07` 2-varint framing stays unchanged; `Min Age` is deprecated/ignored for `min > 0` with a temporary local-only `min = 0` inbound shim for `0.22.x` rollout compatibility.

## Required

- [Fix live-join Delay defaults and superseded join-group startup buffering](/quest/0.22.0/live-join-delay-defaults.md) - migrates all `Delay`-based media and raw SDK callers off wire `min` before `moq-net` stops honoring `Start::Live.min`

## Related

- [Store largest known position on sealed copies so live joins fetch the missing tail](/quest/0.22.0/sealed-copy-largest-edge.md) - fixes [#13128](https://github.com/moq-dev/moq/issues/13128) without `demand.joins`/`answer_join`
- [Remove wire Min Age on moq-lite-08-wip and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - `0.23` breaking removal of wire `Min Age`, `Start::Live.min`, `Delay`, and `decode::Start`
- [#13239](https://github.com/moq-dev/moq/issues/13239) - warm relay live-join uplink RTT issue resolved by deleting per-join upstream placement
