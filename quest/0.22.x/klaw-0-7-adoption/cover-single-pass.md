# [M] Collapse duplicate .find() model searches into single-pass .cover()

## Goal

Eliminate redundant `klaw` `.find(...)` passes that re-search the same initial state already explored by `.check()` or `.live()` across workspace models, replacing them with single-pass `.cover()`, `.cover_quiet()`, and `.cover_step()` (with `.parallel()` / `.threads(n)` placed before `.cover()` wherever used).

Public API: none. Wire: none.

Non-goals: files already cleaned up in [Migrate workspace model checkers to klaw 0.7](/quest/0.22.x/klaw-0-7.md) (`rs/moq-net/src/model/resume/test/stale_model.rs`, `rs/kixel-net/src/route/relay/tests/copies.rs`, `rs/moq-net/src/lite/subscriber/tests/relay_model.rs`, and `rs/test-env/src/schedule.rs`); standalone `.find()` calls with no paired `.check()`/`.live()` on the same initial state (specifically `rs/moq-net/src/reconnect/model/tests.rs`, which runs a single `.find()` to build a replay starting state).

## Plan

1. **Collapse the 16 duplicate-search files cited in [#14242](https://github.com/moq-dev/moq/issues/14242)**:
   - `Checker` models (12 files):
     - `rs/kixel-net/src/route/node/outbox/tests/model.rs` (two `.find()` passes + `.live()`)
     - `rs/kixel-net/src/route/node/tests/turnover.rs` (two `.find()` passes + `.live()`)
     - `rs/kixel-net/src/route/tests/multicast_search.rs` (`.live()` + multiple `.find()` witnesses)
     - `rs/kuic/src/cid_queue/model.rs` (`.check()` + `.find()`)
     - `rs/kuic/src/connection/paths/model.rs` (`.check()` + `.find()`)
     - `rs/kuic/src/connection/send_buffer/model.rs` (`.check()` + `.find()`)
     - `rs/kuic/src/connection/streams/lease/model.rs` (`.find()` + `.check()`/`.live()` on shared `init`; keep distinct-`Scenario` `.find()` checks separate where they explore different configs)
     - `rs/moq-relay/src/auth/refresh/model.rs` (`.live()` + `.find()` loop)
     - `rs/moq-relay/src/cluster/model.rs` (`.check()` + two `.find()` calls)
     - `rs/moq-uring/src/park/invariants.rs` (`.live()` + `.find()` loop)
     - `rs/moq-webrtc/src/ice/agent/model.rs` (`.live()` + `.find()` loop on `State::new()`)
     - `rs/moq-webrtc/src/server/mux/model.rs` (`.check()` + `.find()` loop on `State::new(Fault::None)`)
   - `Histories` models (4 files):
     - `rs/moq-audio/src/decode/consumer/history.rs` (`lifecycle` `.check()` + `restart_after_plc` `.find()` on `Audio { start: Start::Oldest, codec: Codec::Plc }` at depth 3; and `trimmed_tail_then_fresh_encoder` `.check()` at depth 3 + `.find()` at depth 2, folding into `.cover()` and reading `.witness(...)`)
     - `rs/moq-mux/src/container/consumer/model.rs` (`.check()` loop over `Order`, `warm`, and `Expiry` + five `.find()` calls on the same configs at `DEPTH = 8`)
     - `rs/moq-net/src/lite/accounting_model.rs` (`the_reader_gets_every_start` `.check()` + `narrowing_after_abort_is_reachable` `.find()` on `Session` at depth 3, folding into one test with `.cover()` and `.witness(...)`)
     - `rs/moq-video/src/decode/consumer/test/history.rs` (`.check()` at depth 3 + `.find()` at depth 2 on `video(Start::Oldest)`)
2. **Collapse the 14 additional duplicate-search `Checker` files audited across `rs/`**:
   - `rs/kixel-net/src/route/relay/tests/limits.rs` (`.find()` loop + `.check()`)
   - `rs/kuic/src/connection/streams/model.rs` (`.check()` + `.find()`)
   - `rs/kuic/src/connection/streams/recv/model.rs` (`.check()` + `.find()`)
   - `rs/kuic/src/tests/recovery_model.rs` (`.live()` + `.find()`)
   - `rs/moq-hls/src/export/driver/model.rs` (`.live()` + `.find()` loop)
   - `rs/moq-hls/src/export/grid/model.rs` (`.check()` + `.find()` loop and standalone `.find()` on `Stream::default()`)
   - `rs/moq-hls/src/export/renditions/model.rs` (`.check()` + `.find()`)
   - `rs/moq-hls/src/export/segments/model.rs` (`.check()` + `.find()` loops)
   - `rs/moq-json/src/snapshot/rollover.rs` (`.check()` + `.find()` loop)
   - `rs/moq-json/src/window/rollover.rs` (`.check()` + two `.find()` calls)
   - `rs/moq-net/src/lite/session/tests/lifecycle_model.rs` (`.check()` + `.find()`)
   - `rs/moq-net/src/lite/subscriber/tests/tail_model.rs` (`.check()` + `.find()` loop)
   - `rs/moq-net/src/model/listing/lifecycle_model.rs` (`.live()` + `.find()`)
   - `rs/moq-net/src/transport/open/model.rs` (`send_credit`, `send_credit_live`, and `send_credit_priority` `.live()` + `witnesses` `.find()` on the same `World<2, 3>` configs, using `.cover_quiet()` for the `NeverBlocked` quiet-state witness)
   - Leave `rs/moq-net/src/reconnect/model/tests.rs` as-is (its `.find()` is standalone to reach a `Probing::Signing` replay state, with no paired `.check()`/`.live()`).
3. **Verify**:
   - Place any `.parallel()` / `.threads(n)` call before `.cover()` / `.cover_quiet()` / `.cover_step()`.
   - Record before/after wall-clock runtimes for the converted suites and run `just check` and `just ci`.

## Related

- [#14242](https://github.com/moq-dev/moq/issues/14242)
