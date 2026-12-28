# [M] Unify moq-json / @moq/json consumers onto Track.Consumer, add window rejoin, and clean up Delay/schema/Timed

## Goal

In Rust (`moq-json`) and JS (`@moq/json`), unify **all three** JSON consumers (`Snapshot`, `Window`, and `Stream`) onto `track::Consumer` / `Track.Consumer`, add bounded lost-group rejoin (`MAX_REJOINS = 8`) to `window::Consumer` / `Window.Consumer` without duplicate records, simplify `Snapshot.Consumer.Delay { min, max }` to a plain `Duration`, add `schema` support to `Window.Producer.Config`, and align `Timed<T>` across Rust and JS.

Boundaries: no wire change; zero public API added to `moq-net` or `@moq/net`; keep decode/refusal errors (`Refused::Frame` / `Refused::Record`) and JS schema errors distinct from transport loss (never rejoin on corrupt frames, and keep JS schema failures terminal); breaking `0.23` (`phase = "breaking"`) constructor and config changes across `moq-json`, `@moq/json`, `moq-ffi` + active wrappers (`py/`, `cpp/`, `c/`; keeping frozen `go/`, `kt/`, `swift/` compiling), and `@moq/room` `Chat.Consumer`.

## Plan

Decided 2026-12-24 (maintainer, [moq-dev/moq#13662](https://github.com/moq-dev/moq/pull/13662)):

- ✅ Move this quest to `0.23` (`phase = "breaking"`) and change `window::Consumer` / `Window.Consumer` to take `track::Consumer` + `window::consumer::Config::subscription` (plus `update()` and `poll_info()` / `info()`, mirroring `snapshot::Consumer`), adding zero public API to `moq-net` / `@moq/net` (rejected: exposing `Subscriber::fork` / `Ordered::fork`, `Control::is_clone`, `window::Consumer::control`, and `rs/moq-ffi` `Join::sync` additively in `0.22.0`; closing [#13522](https://github.com/moq-dev/moq/issues/13522) without window rejoin).

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ expand this `0.23.0` `moq-json` / `@moq/json` pass so **all three** consumers (`Snapshot`, `Window`, and `Stream`) take `track::Consumer` / `Track.Consumer` consistently, drop `Snapshot.Consumer.Delay { min, max }` in favor of a plain `Duration` (matching [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md)), add `schema` validation to `Window.Producer.Config`, and align `Timed<T>` across Rust and JS (rejected: leaving `Stream.Consumer` on `Track.Subscriber` while `Snapshot` and `Window` take `Track.Consumer`, or keeping `{ min, max }` delay wrappers after wire `Min Age` removal).

Follow-up to [moq-dev/moq#13524](https://github.com/moq-dev/moq/pull/13524) (`fix(json): read a lost newest snapshot group again`), which added bounded rejoin (`MAX_REJOINS = 8`) to `snapshot::Consumer`. `window::Producer` (`rs/moq-json/src/window/producer.rs`, `js/json/src/window/producer.ts`) keeps a group open across edits until `refresh` or encoder caps roll it, so when a window reader loses its newest group past the origin's two recovery attempts (or on the first loss off a direct session) or receives a pre-frame-0 gap, `window::Consumer` (`rs/moq-json/src/window/consumer.rs`, `js/json/src/window/consumer.ts`) stalls waiting for the next group.

### Why `Subscriber::update` cannot rejoin

Verified against `rs/moq-net` and `js/net`:

- `Ordered` strictly advances `next_key` / `#nextKey` and `Ordered.at` past every handed-out group or reported gap (`rs/moq-net/src/model/track/ordered.rs:291,453,610`, `rs/moq-net/src/model/track/cursor.rs:4121,4149`, `js/net/src/track.ts:7969,10147,10165,11011`), and `Ordered::update` never rewinds them.
- Even on an arrival-order `Subscriber`, `Subscriber::update` with identical ranges is a no-op in Rust (`rs/moq-net/src/model/track/demand.rs:1326`), updating to empty ranges throws `EMPTY_RANGE` and closes the track in JS (`js/net/src/lite/subscriber.ts:3529`), `Delivered::reopen` (`rs/moq-net/src/model/delivered.rs:325`, `js/net/src/delivered.ts`) only reopens unjudged folded keys rather than handed-out groups (`rs/moq-net/src/model/record.rs:655` `forget_outside` only runs above `delivered.floor()` under settlement in Rust, and JS has no equivalent), arrival-order reads do not surface `Item::Gap` (missing pre-frame-0 losses) and can deliver groups out of key order (which `window::Decoder::apply_header` rejects as `"window header moved backwards"`), and staying on one `Subscriber` neither resets `resume::Recover`'s two-attempt origin budget (`rs/moq-net/src/model/resume/recover.rs:46`, `js/net/src/resume.ts:3953`) nor triggers a fresh miss/fill on the aborted group.

Rejoining therefore requires opening a new sibling `Subscriber` on the same underlying track before closing/dropping the old subscription (so the track stays wanted throughout), just as `snapshot::Consumer` does. Taking `track::Consumer` in `0.23` lets `window::Consumer` own its subscriptions directly without adding any public API to `moq-net` or `@moq/net`.

### 1. `0.23` `moq-json` and `@moq/json` API and shared internals

- **All-three consumer symmetry + Delay/schema/Timed alignment (`rs/moq-json`, `js/json`)**:
  - Migrate `stream::Consumer` (Rust) and `Stream.Consumer` (JS) to also take `track::Consumer` / `Track.Consumer` + `subscription` (with `update()` and `poll_info()` / `info()`), so `Snapshot`, `Window`, and `Stream` share the exact same construction and subscription contract across Rust, JS, and `moq-ffi`.
  - Drop `Snapshot.Consumer.Delay { min, max }` (and Rust `snapshot::consumer::Delay` if still carrying `min`/`max`) in favor of plain `Option<Duration>` / `Duration` max-delay, aligned with [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md).
  - Add optional `schema` to `Window.Producer.Config` in `js/json` (matching `Snapshot.Producer.Config` and `Stream.Producer.Config`).
  - Align `Timed<T>` field names and timestamp types across `rs/moq-json` and `js/json` (`@moq/json`).
- **Rust (`rs/moq-json`)**:
  - Add `pub subscription: moq_net::track::Subscription` (defaulting to `moq_net::track::Subscription::default()`) to `window::consumer::Config`. `window::Decoder::new` continues taking `window::consumer::Config` and ignores the subscription field, mirroring `snapshot::Decoder::new`.
  - Change `window::Consumer::new(track: moq_net::track::Consumer, config: Config) -> Self` to take `moq_net::track::Consumer` instead of `moq_net::track::Subscriber`, subscribing right away via the shared internal `Track::join(&track, config.subscription.clone())`.
  - Add `pub fn update(&mut self, subscription: moq_net::track::Subscription) -> Result<()>` to retune the active subscription (storing the new subscription for subsequent rejoins and forwarding it to `self.track.update(...)`, mirroring `snapshot::Consumer::set_delay`).
  - Add `#[kio::wrapper]` (or `#[cfg_attr(feature = "async", kio::wrapper)]` if landing before [drop-no-async-feature](/quest/0.23/drop-no-async-feature.md)) on `pub fn poll_info(&mut self, waiter: &kio::Waiter) -> Poll<Result<moq_net::track::Info>>` (mirroring `snapshot::Consumer::poll_info`).
  - Extract crate-internal `Track` (`Subscribing | Ordered`) and `MAX_REJOINS = 8` into a shared internal helper used by both `snapshot::Consumer` and `window::Consumer` instead of duplicating them.
- **JS (`js/json`)**:
  - Change `Window.Consumer.Config<T>` in `js/json/src/window/consumer.ts` (and `js/json/api/index.api.md`) to take `track: Pick<Moq.Track.Consumer, "subscribe">` and optional `subscription?: Moq.Track.Subscription` (defaulting to the track's default subscription).
  - Add `update(subscription: Moq.Track.Subscription): void` (storing the updated subscription for subsequent rejoins and forwarding it to `this.#track.update(subscription)` while open) and `async info(): Promise<Moq.Track.Info | undefined>` (mirroring `js/json/src/snapshot/consumer.ts`).
  - Extract package-internal `MAX_REJOINS = 8` and shared `Track` subscription helpers between `js/json/src/snapshot/consumer.ts` and `js/json/src/window/consumer.ts`.

### 2. Rejoin and duplicate-free resumption in `rs/moq-json/src/window/consumer.rs` and `js/json/src/window/consumer.ts`

- Switch `window::Consumer` from `poll_next_group` / `nextGroup()` to `poll_next_item` / `nextItem()` + `tryNextItem()` so both mid-group frame read failures (`lose(group.start)`) and pre-frame-0 gaps (`Item::Gap` -> `lose(range.end.saturating_sub(1))` / `item.end - 1n`) trigger loss tracking.
- Track group progress with a lifecycle enum (no `usize::MAX` sentinel): `Reading { group, frames }` while decoding a group after frame 0, and `Passed(group)` once a group finishes cleanly or refuses a frame.
  - Unlike `snapshot::Decoder`, `window::Decoder::apply_header` (`rs/moq-json/src/window/decoder.rs:173`, `js/json/src/window/decoder.ts:199`) is stateful and monotonic (`offset < self.front || end < delivered` fails with `"window header moved backwards"`), so replaying frame 0 of an already-started group or feeding an older group from a delayed/history rejoin would error.
  - When a group `g` arrives from the track: ignore (and close in JS) any `g.start < reading_group` or `g.start <= passed_group`; if `Reading { group, frames }` matches `g.start == group` with `frames > 0`, keep the existing positioned `Codec` / `#codec` (do not call `Decoder.group()` again), skip the first `frames` frames read from `g`, and resume decoding at frame `frames` (safe because `poll_next` / `#read` always drains `decoder` events before reading the next frame); otherwise open a fresh `Codec` / `Decoder.group()` and decode from frame 0.
- Mirror `snapshot::Consumer`'s `Lost { group, frames, rejoins, waiting }` bound: only rejoin when no ready newer group is already available on the current subscription, `lost.waiting` is true, `lost.rejoins < MAX_REJOINS`, and the track has not ended (or closed in JS). Any newly decoded frame of the lost group resets `rejoins = 0` on a later loss; losing the group again before passing `lost.frames` advances `rejoins` without resetting it.
- Open the sibling `Subscriber` on `self.source` / `this.#source` (`Track::join(&self.source, clamped_sub)` in Rust; `this.#source.subscribe(clampedSub)` in JS) before dropping/closing the old `Ordered` subscription so the track stays wanted throughout; if subscribing fails (refused/closed broadcast) or returns the same subscription, continue reading on the existing subscription.
- Preserve the consumer's current subscription (initial or last `update()`) on rejoin with exact range clamping against `Start` and inclusive `Range::end`:
  - Keep `Start::Live { max }` (once [remove-wire-min-age](/quest/0.23/remove-wire-min-age.md) lands; JS `{ live }`) ranges untouched so delay budgets and refresh ratios work identically to `snapshot::Consumer`.
  - Clamp `Start::Oldest` and `Start::Time(t)` with `t < lost.group` (JS `start === undefined` or `typeof start === "bigint" && start < lost.group`) to `Start::Time(lost.group)` (JS `lost.group`) so history-plus-live readers do not re-fetch already-consumed history on every rejoin.
  - Drop only bounded ranges whose inclusive `end < lost.group` (keeping `end == lost.group`); if no ranges remain, skip rejoining rather than passing empty ranges.
- Preserve the decode-error separation landed in [moq-dev/moq#13683](https://github.com/moq-dev/moq/pull/13683) (closing [moq-dev/moq#13599](https://github.com/moq-dev/moq/issues/13599)): on `Refused::Frame` (or JS frame decode error), clear `group` and `codec`, record `Passed(group)`, and do not call `lose()`, so a corrupt frame never triggers a rejoin loop; `Refused::Record` and JS schema errors remain terminal.

### 3. Caller migrations for `0.23`

- **`rs/moq-ffi/src/json.rs` and language bindings (same PR)**: migrate `MoqJsonWindowConsumer::new` to mirror `MoqJsonSnapshotConsumer::new(broadcast: &MoqBroadcastConsumer, name: String, subscription: Option<MoqSubscription>)` using `broadcast.routed_binding()?` and a `WindowOpening` task polling `poll_info(waiter)` (removing `Join` and the old `track: &MoqTrackConsumer` constructor). Update every language wrapper in the same PR: Python (`py/moq-rs/moq/json.py`), Go (`go/wrapper/json/json.go`), Kotlin (`kt/moq/src/jvmAndAndroidMain/kotlin/dev/moq/json/Tracks.kt`), and Swift (`swift/Sources/Moq/Json.swift`), plus `rs/moq-ffi/src/test.rs`.
- **`rs/libmoq/src/consume.rs:1569`**: simplify to pass `broadcast.track(&name)?` directly into `moq_json::window::Consumer::new` instead of calling `Self::subscribe(&broadcast, &name, None)` first.
- **`js/room/src/chat.ts`**: update `Chat.Consumer` to take `track: Track.Consumer` (and optional `subscription?: Track.Subscription`), change `Chat.Consumer.subscribe(broadcast)` to pass `broadcast.track(TRACK)`, remove `#track`, and have `Chat.Consumer.close()` call `this.#consumer.close()`.
- Update JS tests and API snapshots (`js/json/src/types.test.ts`, `js/json/src/stringify.test.ts`, `js/json/api/index.api.md`, `js/room/api/index.api.md`).

### 4. Verification

- Add deterministic simulated/manual-clock tests mirroring `rs/moq-net-tests/tests/integration/lost_snapshot.rs` and `js/json/src/snapshot/lost-group.test.ts` for `window::Consumer`:
  - Direct session, origin, relay, and relay-upstream repeated losses (including both `Push` and `Pop` ops in one group, compressed and uncompressed) delivering every record once with exact indices and timestamps and opening no extra publisher groups.
  - Pre-frame-0 `Item::Gap` loss triggering rejoin.
  - Always-lost group stopping after `MAX_REJOINS = 8` (9 deliveries on a direct session, 27 through an origin) and resuming on the next publisher group.
  - Long-lived window group surviving sustained loss (150 edits with 2-in-3 lost) without going silent.
  - Delayed live join (`Start::Live { max }`), history (`Start::Oldest` and `Start::Time(0)` / JS `undefined` and `0n`), and inclusive bounded end (`end == lost.group`) rejoins never going backwards, re-fetching older history, dropping the lost group's range, erroring, or duplicating records.
  - `update()` retuning the active subscription and persisting across subsequent rejoins; `poll_info()` / `info()` resolving on the consumer's own subscription.
  - Ended/closed track never rejoining; refused/corrupt frame never rejoining; `Chat.Consumer.close()` closing the active subscription after a rejoin.
- Add `rs/moq-ffi` and wrapper tests covering `MoqJsonWindowConsumer::new(broadcast, name, subscription)` (including routed on-demand binding and rejoin).
- Mark the implementation PR title with `!` and document breaking API migrations under `## Impact` (leaving `MIGRATE.md` edits to the release cut).
- Run `just ci` and `just test interop --all`.

## Closes

- [#13522](https://github.com/moq-dev/moq/issues/13522)

## Related

- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - narrows `Start::Live` to `{ max }` in `0.23` (the live-anchor clamping branch in `window::Consumer` follows it)
- [Atomic Checkpoint variant on Window Event across moq-json and @moq/json](/quest/0.23/json-window-checkpoint-event.md) - edits the same Rust and JS window consumer and decoder files in `0.23`
