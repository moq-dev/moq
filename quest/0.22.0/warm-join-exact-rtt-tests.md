# [S] Grade joining an already-live stream on exact round-trip counts

## Goal

Joining an already-live stream is graded on exact round-trip counts in tests (`js/watch/src/playback.test.ts`, and against the Rust `moq-net` relay/server if feasible), so any extra startup round trip fails immediately.

Non-goals: running the catalog-alongside-discovery spike now (held off until [Rename AUTH_OK to AUTH_GRANT and allow unsolicited connection grants in moq-lite-08-wip](/quest/0.23/lite-answer-before-auth-verdict.md) lands and re-measures startup RTTs).

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12924](https://github.com/moq-dev/moq/issues/12924)):
- ✅ Grade joining an already-live stream on exact round-trip counts in tests now, and hold off on the catalog-alongside-discovery spike until [lite-answer-before-auth-verdict](/quest/0.23/lite-answer-before-auth-verdict.md) lands and re-measures (rejected: running the catalog-alongside-discovery spike now; closing).

Verified evidence:
- `js/watch/src/playback.test.ts:31,618-634` starts its publisher 20 ms (`START = 2 * PACKET`) after the viewer connects and asserts loose upper bounds (`connect + catalog <= PACKET + 3 * LINK`, `connect + catalog + arrival <= START + LINK`), so an extra round trip hides in the warmup gap and joining an already-live stream is never graded.
- `js/net/src/origin.ts:3229-3242` (`Origin.request`) waits for covering sessions' initial announcements before resolving.
- Issue #12924 measured startup RTTs only against the JS server, whereas `rs/moq-net/tests/integration/startup_rtts.rs` already grades `moq-lite-07` and IETF startup RTTs on `kio` virtual time.

Guidance:
1. In `js/watch/src/playback.test.ts`, add a warm-join test where the publisher has already announced and published its catalog and live media before the viewer connects on the mock transport (with one-way delay `LINK`), and assert exact round-trip counts on virtual time for `connected`, `catalog` (after discovery), `group` (first media), `decoded`, and `rendered` on `moq-lite-07`.
2. Also add exact warm-join round-trip coverage against the Rust `moq-net` relay/server if feasible (e.g. extending `rs/moq-net/tests/integration/startup_rtts.rs` with a warm broadcast carrying catalog + media on `kio` virtual time, or a deterministic JS-to-Rust-relay harness if available), since the original numbers only tested the JS server.
3. Verify the new tests catch a regression by seeing them fail when an artificial extra round trip is injected (such as delaying discovery or catalog subscription by one RTT).
4. Leave the speculative catalog-alongside-discovery spike out of scope here; once [lite-answer-before-auth-verdict](/quest/0.23/lite-answer-before-auth-verdict.md) lands and re-measures startup RTTs, re-file a follow-up issue if overlapping catalog subscribe with discovery still earns its complexity.
5. Verify with `just test js` (`js/watch/src/playback.test.ts`), `just test rs` (if Rust tests are updated), and `just ci`.

Public API: none. Wire: none.

## Closes

- [#12924](https://github.com/moq-dev/moq/issues/12924)

## Related

- [Rename AUTH_OK to AUTH_GRANT and allow unsolicited connection grants in moq-lite-08-wip](/quest/0.23/lite-answer-before-auth-verdict.md) - shortens discovery itself on `moq-lite-08-wip`; re-measure startup RTTs after it lands before reconsidering the catalog-alongside-discovery spike
