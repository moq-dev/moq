# [M] Cut archive objects by size as well as time

## Goal

A recorder holds a few objects of bounded size per track, whatever a publisher's timestamps or compression ratio, and one refused track doesn't end the recording.

## Plan

From the 2026-12-15 security scan (ANT-2026-HMXVOCA9, APKECU5O, EY1NJA93, and the recorder half of 0Q35O6KD), in `rs/moq-archive/src/producer`:

- One cut policy: cut once media time has passed `duration` and the object is large enough or has been open for `flush`, and always at a byte ceiling. Slow PUTs hold back reading. Keep the ceiling internal.
- `superseded` and `retained_skips` keep a start or sequence instead of a full key, and rebuild the key when pruning.
- Decided 2026-12-22 (maintainer): ✅ a track its store refuses ends alone, logged as an error and left without its end marker (rejected: ending the whole recording).
- Decided 2026-12-25 (maintainer, `/quest-plan` resilience & observability audit): ✅ promote this quest from `0.24` to `0.22.x` (`Public API: none`) and keep transient storage retries/timeouts at the caller's `object_store` layer (`RetryConfig` / `ClientOptions::with_timeout`) rather than adding a second retry/async-uploader layer inside `moq-archive` that would conflict with slow PUTs holding back reading (rejected: leaving in `0.24`; adding explicit retry/uploader loops inside `moq-archive`).

Storing compressed slices as received needs an object format version, so it isn't part of this. [#12885](https://github.com/moq-dev/moq/pull/12885) edits this crate. Public API: none.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-HMXVOCA9.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-APKECU5O.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-EY1NJA93.
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-0Q35O6KD.
```
