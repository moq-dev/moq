# [M] Conclude reconnected tracks after withdrawal without waiting on a silent old session

## Goal

After a reconnected publisher finishes a track and withdraws while its old session is silent, readers receive groups arriving on late uni streams (`#13556`) and lagging readers past an unopened reset group (`#13743`) conclude as they would with one session (an end when the broadcast stays open, an error when the broadcast closes) without waiting on the silent old session.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; check both `js/net` and `rs/moq-net` so Rust and JS stay in parity and fix both wherever either shares the bug.

## Plan

Decided 2026-12-24 (maintainer, deliberate exception to the 2026-12-23 `js/net` `[M]` skip policy due to measured user harm):

- ✅ Plan as a `0.22.0` `[M]` quest: reproduce with `holdUnis` and `release` in `js/net/src/reconnect.test.ts`, and check Rust first too (unchecked during triage; if `rs/moq-net` exhibits the same bug, fix both in the same PR) (rejected: skipping `js/net` `[M]` fixes until the `0.23` `rust2-wasm` cutover; fixing JS without checking Rust).

Folded 2026-12-24 from [moq-dev/moq#13743](https://github.com/moq-dev/moq/issues/13743): lagging reader stalling on a silent old session when a hang-up resets a group the reader had not opened yet.

Sequence after [PR #13741](https://github.com/moq-dev/moq/pull/13741) (currently open for `quest/0/finished-track-group-cut.md`, where the maintainer decided to deliver finished groups/frames whole and skip only to avoid blocking in both `rs/moq-net` and `js/net`, touching `silent_hangup.rs` and resume paths); milestone `0` already sorts ahead of `0.22.0`.

### 1. Reproduce `#13556` (late uni streams after withdrawal) in JS and check Rust parity

- Extend the `dial` session helper in `js/net/src/reconnect.test.ts` to expose `holdUnis` and `release` (and `releaseOldestUni` if needed) from `MockTransport` (`js/net/src/mock.ts:422-446`), and add the reproduction from [#13556](https://github.com/moq-dev/moq/issues/13556) over the mocked clock (20 ms one-way latency):
  1. Publisher streams frames 0-6, then the first session goes silent (`silence()`).
  2. Publisher writes frame 7 and redials. On `moq-lite-07`, both `SETUP` (`js/net/src/lite/connection.ts:553`) and the `AnnounceStream` (`js/net/src/lite/announce_stream.ts:62`) are uni streams, and the receiver awaits peer `SETUP` in `#cost()` before accepting claims (`js/net/src/lite/subscriber.ts:621-633`). Let `SETUP` and the `AnnounceStream` open first (arm `holdUnis()` after `SETUP` and the initial announce stream open, or release them via `releaseOldestUni()` before the first group stream opens): because `holdUnis()` stalls only uni streams opened from that point on (`js/net/src/mock.ts:510-514`), the already-open `AnnounceStream` and bidi `SUBSCRIBE` streams still flow while the new session's outgoing group uni streams are held.
  3. Publisher writes frames 8-11, finishes the track (covering both last-group-finished and last-group-left-open cases), closes the track, and withdraws/closes the broadcast (`hangUp()`).
  4. Release the delayed group uni streams (`release`) 1, 3, and 10 trips after the withdrawal.
  Confirm all 6 cases fail before the fix (stalling at `0..6` until the silent session dies, then ending with `7, 8, 9, error` and dropping frames 10-11 instead of delivering `0..11, end`).
- Add the equivalent delayed-group-uni-stream test in `rs/moq-net/tests/integration/silent_hangup.rs` (applying the same rule: let `SETUP` and the `AnnounceStream` open before arming `hold_unis` so only group uni streams are stalled) to check whether `rs/moq-net` exhibits the same stall and frame loss before changing code.

### 2. Reproduce `#13743` (lagging reader with unopened reset group) in Rust and check JS parity

- Add the reproduction from [#13743](https://github.com/moq-dev/moq/issues/13743) in `rs/moq-net/tests/integration/silent_hangup.rs` (20 ms each way, reader with `Start::Live { min: 0, max: None }`):
  1. Publisher writes group 0's first frame, its first session goes silent, and it dials a second session.
  2. Publisher finishes group 0 and starts group 1. Both arrive, while the reader is still on group 0.
  3. Publisher drops group 1's writer unfinished, finishes the track, and closes the broadcast at once.
  4. Reader catches up.
- Observed vs expected behavior across all four cases (the silent old session must match the single-session result instead of hanging for 60 s):

  | | broadcast left open | broadcast closed |
  | --- | --- | --- |
  | only one session | `0 1 fin end` | `0 1 fin error` |
  | old session silent | `0 1 fin end` | `0 1 fin` (hangs) |

- Code context in `rs/moq-net/src/model/resume/`:
  - `copy_finished` (`rs/moq-net/src/model/resume/copy.rs:31`) is currently used only in `rs/moq-net/src/model/resume/recover.rs` (lines `115`, `364`, `397`) for a group the reader had already opened, not when the reader advances past an unopened reset group to track end.
  - `Reader::poll_end` (`rs/moq-net/src/model/resume/reader.rs:1988`) checks only the current route generation (`self.copies.last().filter(|copy| Some(copy.generation) == self.generation)`), so when closing the broadcast falls back to the silent old session, the reader stalls waiting on that silent generation even though the newer copy finished the track.
- Check JS parity in `js/net/src/resume.ts` (`copyFinished` at `:234`, `#end` at `:2501`, noting `#end` inspects replaced copies at `:2533-2540`) with a matching lagging-reader regression case in `js/net/src/reconnect.test.ts`, and fix JS alongside Rust if it reproduces there too.

### 3. Root-cause and fix withdrawal fallback, copy capping, and track-end resolution

- Trace the `#13556` withdrawal handover in `js/net/src/resume.ts` (`#splice` at `:4790`, `sync` at `:882`, `#boundary` at `:1048`, `#cap` at `:1063`, `#observe` at `:1761`, `#delivering` at `:1782`, and `copyFinished` at `:234`), `js/net/src/lite/subscriber.ts` (how broadcast withdrawal interacts with in-flight uni group streams and `SUBSCRIBE` FIN), and `js/net/src/connection/forward.ts` / `js/net/src/origin.ts` (how withdrawing the new session re-selects the silent session's route).
- Specifically verify what happens when the front falls back to the silent old session on withdrawal: because `#info` already recorded the silent session's track info, `#splice` calls `route.serve(source)` immediately (`js/net/src/resume.ts:4794`), and `sync()` caps the replaced new-session copy at `#boundary()` (`#newest`, frame 6's group) before the new session's delayed uni streams have delivered any group (`7..11`) or track end.
- Fix the withdrawal/re-selection and capping logic so a copy whose route withdrew while its accepted subscription still has in-flight uni group streams (or has not yet delivered its groups) is not prematurely capped below groups it is about to deliver, and the reader finishes cleanly with `0..11, end` without waiting on the silent old session to time out.
- Fix `#13743` in `rs/moq-net/src/model/resume/reader.rs` (`poll_end`) and related resume state so a lagging reader whose newer copy finished the track (even when a trailing group was reset unfinished before the reader opened it) concludes as with one session (`end` when the broadcast stays open, `error` when the broadcast closes) without waiting on the silent old session.
- If Step 1 reproduces `#13556` in `rs/moq-net` or Step 2 reproduces `#13743` in `js/net`, apply the matching fix in both implementations in the same PR.

### 4. Verification

- Confirm all 6 new JS `#13556` cases in `js/net/src/reconnect.test.ts` (last group finished vs left open, uni release 1, 3, and 10 trips after withdrawal) fail before the fix and deliver `0..11, end` before `session.die()` after the fix.
- Confirm the new `#13743` lagging-reader regression test in `rs/moq-net/tests/integration/silent_hangup.rs` (all four table cases) and its JS parity test in `js/net/src/reconnect.test.ts` pass before the silent session dies, and keep the `#13556` Rust parity test passing.
- Whenever `rs/moq-net/src/model/resume/` changes, run `verify-failover` (and `verify-resume` if covered functions change).
- Run `just check` and `just api-diff --deny` (and `just test interop --all` if wire/session handling changes).

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13556](https://github.com/moq-dev/moq/issues/13556)
- [#13743](https://github.com/moq-dev/moq/issues/13743)

## Related

- [PR #13555](https://github.com/moq-dev/moq/pull/13555) - added `js/net/src/reconnect.test.ts` and `rs/moq-net/tests/integration/silent_hangup.rs` and surfaced `#13556`
- [PR #13741](https://github.com/moq-dev/moq/pull/13741) - currently open; updates `silent_hangup.rs` and `max: 0` skip semantics in `rs/moq-net` and `js/net`
- [Deliver or report every owed group to JS ordered readers after a reconnect](/quest/0.22.0/js-net-ordered-reconnect-replay.md) - sibling `js/net` reconnect delivery quest
- [Retire hand-written JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - `0.23` cutover; this `0.22.0` fix is an explicit exception due to measured reconnect frame loss
