# [M] Probe upstream for live joins on finished relay copies lacking the final group

## Goal

A live join (`Start::Live`) on a finished lite-07 relay copy that lacks the final group waits for upstream's answer and starts where a cold relay would, matching the `AGENTS.md` cache rule (resolve `Live` locally only when held state proves the boundary).

Non-goals: public API or wire changes, or sending upstream requests when the finished copy already holds the final group (or when the track's declared end is 0).

## Plan

Root cause verified on `origin/main` (`96e44f4713`):

- When a bounded subscription receives `SUBSCRIBE_END` and its FIN, `TrackServeRun` calls `serve_loop.serving.finish_shared()` (`rs/moq-net/src/lite/subscriber.rs:6434`, defined at `rs/moq-net/src/model/track/producer.rs:738`), sealing the copy as `Outcome::Sealed`, and transitions to `FinishedServe` (`rs/moq-net/src/lite/subscriber.rs:6440`).
- `TrackState::joins_answered` (`rs/moq-net/src/model/track/state.rs:159`) returns `false` for `Outcome::Sealed(_)` (and for `Outcome::Ending(_)` once `is_complete()` at `:4492` is true). `Holdings::answers_joins` (`rs/moq-net/src/model/track/slot.rs:489`) mirrors it, so `Window::place_range` (`rs/moq-net/src/model/subscription/window.rs:1479`) falls through to local placement from held groups (`Holdings::join` at `slot.rs:366` or `latest` for `min == Some(Duration::ZERO)`), starting at an old group (e.g. 2000 instead of 8000 on a track ending at 8001).
- `FinishedServe::probe` (`rs/moq-net/src/lite/subscriber.rs:5837`) only reads `demand.asks` (time starts), never `demand.joins`.
- `js/net` has the same gap: `timeAnchors(producer).answersJoins` (`js/net/src/track.ts:2577-2578`) turns `false` once `Producer::#complete` (`:4697`) is true or `outcome` is set, `Window::#placeRange` (`js/net/src/window.ts:1439`) falls back to local held groups, and `Subscriber::#serveFinished` (`js/net/src/lite/subscriber.ts:1776`) probes only `requested.asks()`, never `requested.joins()` (`js/net/src/demand.ts:572`).

Implementation guidance:

- **Rust model (`rs/moq-net/src/model/track/`)**:
  - Keep `TrackState::joins_answered` true for a finished/sealed lite-07 copy while it lacks the final group before `TrackState::final_key` (`rs/moq-net/src/model/track/state.rs:4449`) and still has a fill handler (`self.data.fills.read().has_handlers()`). Note that `holds_final` does not exist on `main` (it exists only on draft PR [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828)); implement the final-group check directly on `TrackState` against `main` (including the empty-track case where `final_key() == Some(0)` holds its final boundary without probing).
  - Ensure reader completion/exhaustion checks (alongside `TrackState::awaits_time_answer` at `rs/moq-net/src/model/track/state.rs:4506`) keep a reader waiting while its live join probe is pending, and that `TrackState::join_start` (`:2280`) and `TrackState::fresh_start` (`:2311`) keep deferring to the upstream answer while `joins_answered` holds.
  - Add a join-refusal or handler-departure path (mirroring `Producer::refuse_time` at `rs/moq-net/src/model/track/producer.rs:980` and `TrackState::release_fills`) so a refused probe, departing handler, or closed session resolves or fails the waiting join cleanly and never hangs.
- **Rust subscriber (`rs/moq-net/src/lite/subscriber.rs`, `fills.rs`)**:
  - Carry `demand.joins` into `FinishedServe` (`rs/moq-net/src/lite/subscriber.rs:5811`, `:6438-6449`), add a live-join probe constructor alongside `Recovery::probe` (`rs/moq-net/src/lite/subscriber/fills.rs:810`), probe each waiting join in `FinishedServe::probe`, answer via `track::Producer::answer_join` (`rs/moq-net/src/model/track/producer.rs:997`), and keep `FinishedServe::poll` (`rs/moq-net/src/lite/subscriber.rs:5927`) alive while any join probe is active or reading.
- **JS parity (`js/net/src/`)**:
  - Mirror the sealed-copy final-group and handler check in `timeAnchors(producer).answersJoins` (`js/net/src/track.ts:2577-2578`), keep `Subscriber::#ask` (`:6306`) and `#awaitsTimeAnswer` (`:6323`, or a companion join check) aligned, add join refusal alongside `Demand::refuseTime` (`js/net/src/demand.ts:523`), and probe `requested.joins()` in `Subscriber::#serveFinished` (`js/net/src/lite/subscriber.ts:1776`).
- **Coordination with draft PR [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828)**:
  - Do not wait for `#12828`. If `#12828` lands first, reuse its final-group helper if suitable and remove the oracle's `Report::short` skip in `rs/moq-net/tests/integration/cache_oracle/check.rs`; otherwise `#12828` drops that skip when merging.
- **Verification**:
  - Standalone Rust and JS tests covering:
    1. Sealed copy holding groups 0 and 2000 with declared end 8001, live join `Live { min: 0 }` probes upstream and starts at 8000 (matching a cold relay).
    2. Sealed copy already holding the final group (and a copy with declared end 0) answers locally and sends zero upstream probes.
    3. Refused probe, departed fill handler, or closed session resolves/fails the waiting join without hanging.
  - Once `#12828` lands, verify the cache-transparency oracle passes with the `Report::short` skip removed.

Public API: none. Wire: none.

## Closes

- [#13128](https://github.com/moq-dev/moq/issues/13128)

## Related

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - draft PR [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) found this bug (`Report::short` skip) and adds a `holds_final` helper; coordinate depending on landing order
