# [M] Deliver every group of a finished track whole under any task order

## Goal

A finished track delivers every finished group whole regardless of async task poll order, both with a single live session and while an old session stays silent after a reconnect.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; preserve [PR #13555](https://github.com/moq-dev/moq/pull/13555)'s guarantee that a finished track ends without waiting for a silent session; check `js/net` parity and fix both languages if `js/net` shares the bug.

## Plan

Nightly's `rs sweep` lane (2026-12-24 run [51604982895](https://github.com/moq-dev/moq/actions/runs/51604982895/job/159502792136), a release-check suite member per [release checks](/quest/0.24/release-checks.md)) fails in `rs/moq-net/tests/integration/silent_hangup.rs`, added by [PR #13555](https://github.com/moq-dev/moq/pull/13555).

### 1. Reproduce the failing seeds

Confirm both reported failures reproduce before changing code:

- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1 just rs test -p moq-net --features moq-net/async -E 'test(=silent_hangup::a_finished_track_ends_with_no_other_session)'` (`rs/moq-net/tests/integration/silent_hangup.rs:146`): every seed from 1 to 8 fails on `Case { redial: false, whole: true, close: Some(1) }` with `left: ["0", "cut", "2", "3", "fin", "end"]` instead of `["0", "1", "fin", "2", "3", "fin", "end"]`.
- `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=4294419240106350769 just rs test -p moq-net --features moq-net/async -E 'test(=silent_hangup::a_finished_track_ends_while_an_old_session_is_silent)'` (`rs/moq-net/tests/integration/silent_hangup.rs:140`): fails on `redial: true, close: None`.

### 2. Trace and fix the root cause

- Inspect [PR #13555](https://github.com/moq-dev/moq/pull/13555)'s finished-route refusal rule in `rs/moq-net/src/model/resume/copy.rs:31-33` (`copy_finished`) and `rs/moq-net/src/model/resume/recover.rs:113-118`, `:362-367`, and `:388-401` (`Recover::wants` and `Recover::poll`), where a serving route that finished the track ends a failed group when its fetch is refused.
- In `hang_up` (`rs/moq-net/tests/integration/silent_hangup.rs:101-116`), group 0 (`frame(0)`, `frame(1)`) is finished 5 trips (100 ms) before `audio.finish()` and `route.broadcast().close()`, so group 0 should never arrive cut. Trace how randomized task ordering causes group 0 to lose frame 1 or enter recovery, and how the finished-route refusal rule (or surrounding stream/group completion ordering) cuts group 0 short instead of delivering it whole.
- Fix the root cause so finished groups arrive whole under every task schedule while keeping [PR #13555](https://github.com/moq-dev/moq/pull/13555)'s fix that a finished track ends without waiting on a silent old session. Never mask the failure with sleeps, retries, timeouts, or looser assertions.

### 3. Check JS parity and failover model

- Check the JS mirror in `js/net/src/resume.ts` (`copyFinished` at `:236`, finished-route recovery handling at `:4144` and `:4264`) and `js/net/src/reconnect.test.ts` to verify whether `js/net` shares the same premature-cut bug; if so, fix `js/net` in the same PR. Note the related JS issue [#13670](https://github.com/moq-dev/moq/issues/13670) (`js/net` losing a group's end when a second route ends and its broadcast closes).
- If failover or recovery state transitions in `rs/moq-net/src/model/resume/` change, run the `verify-failover` TLA+ model check (`rs/moq-net/verify/failover/FailoverChain.tla`) and keep the model in sync.

### 4. Add regression tests and verify

- Add a small deterministic regression test in `rs/moq-net` (and `js/net/src/reconnect.test.ts` if JS is also fixed) that drives the exact interleaving deterministically and fails before the fix.
- Verify seeds 1 through 8 on `silent_hangup::a_finished_track_ends_with_no_other_session`, seed `4294419240106350769` on `silent_hangup::a_finished_track_ends_while_an_old_session_is_silent`, and a fresh random-schedule sweep of `silent_hangup` all pass.
- Run `just ci` and `just api-diff --deny` (and `just test interop --all` if wire or session handling changes).

Public API: none (behavior-only bug fix). Wire: none.

## Closes

- [#13667](https://github.com/moq-dev/moq/issues/13667)

## Related

- [PR #13555](https://github.com/moq-dev/moq/pull/13555) - added `silent_hangup.rs` and the finished-route refusal rule in `rs/moq-net` and `js/net`
- [#13670](https://github.com/moq-dev/moq/issues/13670) - related `js/net` issue where a reader loses a group end when a second route ends and its broadcast closes
- [Deliver groups arriving after a reconnected publisher withdraws while its old session is silent](/quest/0.22.0/js-net-reconnect-late-uni-withdrawal.md) - sibling reconnect/withdrawal quest touching `silent_hangup.rs` and `reconnect.test.ts`
