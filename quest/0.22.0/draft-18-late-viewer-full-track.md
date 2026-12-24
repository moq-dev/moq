# [S] Deliver every finished group or an error to a late moq-transport-18 full-track viewer

## Goal

A late `moq-transport-18` viewer asking for a whole track gets every finished group or a typed error, and never waits forever.

Non-goals: adding public API for IETF-only features, changing `moq-lite-06` (which is always live-only from the latest group), or expanding IETF compatibility beyond what `moq-net`'s track contract requires.

## Plan

Decided 2026-12-24 (`/quest-import` triage of [#13532](https://github.com/moq-dev/moq/issues/13532)): ✅ fix the late `moq-transport-18` full-track hang rather than keeping the test skip, upholding the contract settled in [#10603](https://github.com/moq-dev/moq/pull/10603) ("every group or an error, never a hang"). Note that [#13368](https://github.com/moq-dev/moq/pull/13368) already tests draft 18, so it is not the missing fix.

### Evidence

- `rs/moq-net/src/recv/tests.rs:241-245` skips `Arrival::History` (`Range::ALL`) for `"moq-transport-18"` alongside `"moq-lite-06"` with a comment linking `#13532`.
- On draft 18, a late full-track subscription involves:
  - Subscription planning and `headless_through` / `fill_largest` / `Fill::Requested` initialization (`rs/moq-net/src/ietf/subscriber.rs:4385-4420`, `:4830-4880`).
  - `start_joining_fetch` (`:5580`) and `JoinFetch` (`:5707`, issuing `FetchType::RelativeJoining { group_offset: 0 }`).
  - `ServeFill` (`:7555-7700`) and `Heading` (`:8912-8965`), which split/hold runs around the subscription's pending head while fetching earlier runs with standalone `FETCH`.
  - Corresponding draft-18 publisher handling in `rs/moq-net/src/ietf/publisher.rs`.

### Implementation

1. **Reproduce**:
   - Temporarily enable `"moq-transport-18"` in `rs/moq-net/src/recv/tests.rs:241-245` (`Arrival::History`) and run the test to observe which middle group is missed and why the reader stalls waiting for it.
2. **Fix the root cause**:
   - Inspect the interaction between `SUBSCRIBE` (`Range::ALL` / group 0), `headless_through`, `start_joining_fetch` / `JoinFetch`, `Heading`, and `ServeFill` / `FetchRun` in `rs/moq-net/src/ietf/subscriber.rs` (and draft-18 `FETCH` / `SUBSCRIBE` serving in `rs/moq-net/src/ietf/publisher.rs`).
   - Fix the gap so a late `moq-transport-18` viewer subscribing to `Range::ALL` receives every finished group (including middle groups between group 0 and `Largest`) or surfaces a typed error, never hanging.
   - If the same draft-18 bug exists in `js/net/src/ietf/`, mirror the fix and test there per Cross-Package Sync.
3. **Verification**:
   - Remove `"moq-transport-18"` from the skip at `rs/moq-net/src/recv/tests.rs:241-245` (leaving only `"moq-lite-06"`).
   - Add a focused regression test in `rs/moq-net` covering late `moq-transport-18` full-track history delivery (and typed error on unrecoverable refusal/loss, never hang).
   - Run `just check` and `just test interop --all`.

Public API: none. Wire: none (draft-18 compatibility fix only).

## Closes

- [#13532](https://github.com/moq-dev/moq/issues/13532)
