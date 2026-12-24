# [M] Deliver groups arriving after a reconnected publisher withdraws while its old session is silent

## Goal

Groups arriving after a reconnected publisher withdraws are still delivered without waiting on a silent old session.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; check both `js/net` and `rs/moq-net` so Rust and JS stay in parity and fix both if Rust shares the bug.

## Plan

Decided 2026-12-24 (maintainer, deliberate exception to the 2026-12-23 `js/net` `[M]` skip policy due to measured user harm):

- ✅ Plan as a `0.22.0` `[M]` quest: reproduce with `holdUnis` and `release` in `js/net/src/reconnect.test.ts`, and check Rust first too (unchecked during triage; if `rs/moq-net` exhibits the same bug, fix both in the same PR) (rejected: skipping `js/net` `[M]` fixes until the `0.23` `rust2-wasm` cutover; fixing JS without checking Rust).

### 1. Reproduce in JS and check Rust parity first

- Extend the `dial` session helper in `js/net/src/reconnect.test.ts` to expose `holdUnis` and `release` (and `releaseOldestUni` if needed) from `MockTransport` (`js/net/src/mock.ts:422-446`), and add the reproduction from [#13556](https://github.com/moq-dev/moq/issues/13556) over the mocked clock (20 ms one-way latency):
  1. Publisher streams frames 0-6, then the first session goes silent (`silence()`).
  2. Publisher writes frame 7 and redials. On `moq-lite-07`, both `SETUP` (`js/net/src/lite/connection.ts:553`) and the `AnnounceStream` (`js/net/src/lite/announce_stream.ts:62`) are uni streams, and the receiver awaits peer `SETUP` in `#cost()` before accepting claims (`js/net/src/lite/subscriber.ts:621-633`). Let `SETUP` and the `AnnounceStream` open first (arm `holdUnis()` after `SETUP` and the initial announce stream open, or release them via `releaseOldestUni()` before the first group stream opens): because `holdUnis()` stalls only uni streams opened from that point on (`js/net/src/mock.ts:510-514`), the already-open `AnnounceStream` and bidi `SUBSCRIBE` streams still flow while the new session's outgoing group uni streams are held.
  3. Publisher writes frames 8-11, finishes the track (covering both last-group-finished and last-group-left-open cases), closes the track, and withdraws/closes the broadcast (`hangUp()`).
  4. Release the delayed group uni streams (`release`) 1, 3, and 10 trips after the withdrawal.
  Confirm all 6 cases fail before the fix (stalling at `0..6` until the silent session dies, then ending with `7, 8, 9, error` and dropping frames 10-11 instead of delivering `0..11, end`).
- Add the equivalent delayed-group-uni-stream test in `rs/moq-net/tests/integration/silent_hangup.rs` (applying the same rule: let `SETUP` and the `AnnounceStream` open before arming `hold_unis` so only group uni streams are stalled) to check whether `rs/moq-net` exhibits the same stall and frame loss before changing code.

### 2. Root-cause and fix withdrawal fallback and copy capping

- Trace the withdrawal handover in `js/net/src/resume.ts` (`#splice` at `:4790`, `sync` at `:882`, `#boundary` at `:1048`, `#cap` at `:1063`, `#observe` at `:1761`, `#delivering` at `:1782`, and `copyFinished` at `:236`), `js/net/src/lite/subscriber.ts` (how broadcast withdrawal interacts with in-flight uni group streams and `SUBSCRIBE` FIN), and `js/net/src/connection/forward.ts` / `js/net/src/origin.ts` (how withdrawing the new session re-selects the silent session's route).
- Specifically verify what happens when the front falls back to the silent old session on withdrawal: because `#info` already recorded the silent session's track info, `#splice` calls `route.serve(source)` immediately (`js/net/src/resume.ts:4794`), and `sync()` caps the replaced new-session copy at `#boundary()` (`#newest`, frame 6's group) before the new session's delayed uni streams have delivered any group (`7..11`) or track end.
- Fix the withdrawal/re-selection and capping logic so a copy whose route withdrew while its accepted subscription still has in-flight uni group streams (or has not yet delivered its groups) is not prematurely capped below groups it is about to deliver, and the reader finishes cleanly with `0..11, end` without waiting on the silent old session to time out.
- If Step 1 reproduces the same bug in `rs/moq-net`, apply the matching fix in `rs/moq-net/src/model/resume/` (and re-run `verify-failover` / `verify-resume` if covered functions change).

### 3. Verification

- Confirm all 6 new JS cases in `js/net/src/reconnect.test.ts` (last group finished vs left open, uni release 1, 3, and 10 trips after withdrawal) fail before the fix and deliver `0..11, end` before `session.die()` after the fix.
- Keep the Rust parity test in `rs/moq-net/tests/integration/silent_hangup.rs` passing (verifying Rust either already passes or is fixed alongside JS).
- Run `just check` and `just api-diff --deny` (and `just test interop --all` if wire/session handling changes).

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13556](https://github.com/moq-dev/moq/issues/13556)

## Related

- [PR #13555](https://github.com/moq-dev/moq/pull/13555) - added `js/net/src/reconnect.test.ts` and `rs/moq-net/tests/integration/silent_hangup.rs` and surfaced `#13556`
- [Deliver or report every owed group to JS ordered readers after a reconnect](/quest/0.22.0/js-net-ordered-reconnect-replay.md) - sibling `js/net` reconnect delivery quest
- [Retire hand-written JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - `0.23` cutover; this `0.22.0` fix is an explicit exception due to measured reconnect frame loss
