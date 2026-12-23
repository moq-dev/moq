# [M] Read LL-HLS open timed segments through one open-ended subscription

## Goal

On timed tracks in `moq-hls`, cutting an open LL-HLS segment reads its groups through one open-ended upstream subscription per open segment (dropped once the segment is cut) rather than issuing a separate `fetch_group` per group, so upstream `SUBSCRIBE` counts stay O(segments) instead of O(groups) and playlists stay on time even when RTT exceeds the audio group length.

Non-goals: changing part length, segment bytes, or playlist format; sharing a single long-lived subscription across an entire rendition; wire or public API changes.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` on [moq-dev/moq#13219](https://github.com/moq-dev/moq/issues/13219)): ✅ for timed tracks, use one open-ended subscription per open segment (dropped once cut) rather than per-group `fetch_group`, and accept `200` in `a_disconnected_sibling_publisher_ends_the_playlist` where the segment is now cached (rejected: one subscription per rendition; keeping `404` in that test; closing `#13219`).

Culprit PR: [moq-dev/moq#12733](https://github.com/moq-dev/moq/pull/12733) (`53db03708c`, not yet on `release`; gated via `## Required` on [Cut an on-demand patch release](/quest/0.22.0/release/cut.md) so the next patch cut does not publish this regression).

### Root cause on `origin/main`

On a timed track, the exporter's own rendition subscription carries frame metadata only, so group payloads are not cached:

- The part index cuts the open segment in the background (`rs/moq-hls/src/export/rendition/parts.rs:257`, calling `rendition.parts_unmetered(&id)`).
- `Fetching` assigns `Plan::Open { .. } => None` for `span` (`rs/moq-hls/src/export/rendition.rs:2809-2819`), unlike `Plan::Row(_)` and `Plan::Cut(_)` which create a shared `source.span(first, last)` at `:2816`.
- With `span == None`, each group falls through to `GroupRead::lookup(source, sequence)` (`rs/moq-hls/src/export/rendition.rs:2872-2873`), which calls `self.track.fetch_group(sequence, None)` on `self.timed == true` (`:4794-4799`), paying one upstream round trip per group sequentially.
- A plain playlist GET waits until the newest listed segment is fully cut (`rs/moq-hls/src/export/rendition/parts.rs:179-188`), up to the 5 s `READY_TIMEOUT` (`rs/moq-hls/src/server/routes.rs:245`), so once RTT exceeds the audio group length (for example 100 ms default audio at 150 ms RTT, or 20 ms groups at 50 ms RTT), playlists fall seconds behind.

### Approach

- In `rs/moq-hls/src/export/rendition.rs:2809-2819`, for `Plan::Open { .. }` on timed tracks (check whether untimed tracks should stay unchanged or share the same path cleanly without regressing), create one open-ended ascending subscription starting at the open segment's first group with no end bound, and drop it as soon as the segment finishes cutting or is abandoned.
- Keep the subscription unmetered (matching `parts_unmetered` at `rs/moq-hls/src/export/rendition.rs:2239` and `parts.rs:257`) and without a live expiry budget (matching `GroupTrack::span` at `:4779-4790`) so an open segment never expires a group while waiting out a gap.
- Guard every edge case of switching from per-group `fetch_group` to an open-ended span:
  - **Never read past segment end:** stop consuming once `plan.poll_group` yields `Next::Done` and drop the open-ended subscription promptly so it does not keep pulling subsequent segments' groups upstream.
  - **Gap blocking ordered read:** ensure a missing/skipped group in an ascending subscription surfaces cleanly instead of wedging the open segment cutter.
  - **Clean `Open` -> `Row` transition:** when a listed row takes over from an open segment (or cuts short / resets / publisher takeover), drop or transition the open subscription cleanly without leaking upstream demand or corrupting segment bytes.
- Update `a_disconnected_sibling_publisher_ends_the_playlist` (`rs/moq-hls/tests/integration/server.rs:361,417`, `Tail::assert_cached_only` at `:226-231`) to expect `200` for the segment that is now legitimately cached by the open-segment subscription, while keeping coverage that an uncached segment still returns `404` if tested elsewhere or via an earlier cold segment.

### Verification

- Add a regression test (based on the repro in [moq-dev/moq#13219](https://github.com/moq-dev/moq/issues/13219)) asserting that upstream fetch/subscribe counts stay bounded by segment count rather than growing with group count, swept across RTTs (0 ms, 50 ms, 150 ms) and group lengths (20 ms, 100 ms), and asserting playlists stay timely without hitting `READY_TIMEOUT`.
- Add integration/unit tests covering: late-arriving group inside an open segment, a gap/skip in the open segment, segment reset/cut-short, publisher takeover while an open segment is cutting, and confirming the open-ended subscription is dropped once the segment ends (no reads past segment end).
- Run `cargo test -p moq-hls` and verify all tests pass, including the updated `a_disconnected_sibling_publisher_ends_the_playlist`.

Public API: none. Wire: none.

## Closes

- [#13219](https://github.com/moq-dev/moq/issues/13219)

## Related

- [moq-dev/moq#13148](https://github.com/moq-dev/moq/pull/13148) - LL-HLS final playlist parts and nightly hls.js playback
- [moq-dev/moq#13207](https://github.com/moq-dev/moq/pull/13207) - stops sparse-key upstream fetches on moq-lite-05/06 copies
