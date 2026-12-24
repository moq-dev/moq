# [M] Return an error when owed history on a finished track cannot be recovered

## Goal

A `rs/moq-net` reader of a finished track that is still owed history returns an
error instead of a clean `Ok(None)` when recovery fails because either the
serving copy was aborted or a recovery fill was refused with a retryable
stream-only error (`Cancel`, `Internal`, `ControlTimeout`, or `Unroutable`) on
a live session. Readers owed nothing still end cleanly (`Ok(None)`), final
refusals (`Retry::Never`) stay gaps, and a reader draining a finished copy does
not chase another route.

Non-goals: relaxing `a_reader_stays_on_the_copy_its_track_finished_on` to
switch routes after a track's clean end; hand-written `js/net` (retiring in
`0.23` per
[retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md));
wire format or public API changes.

## Plan

Imported 2026-12-22 from
[#13268](https://github.com/moq-dev/moq/issues/13268).

Decided 2026-12-22 (maintainer, `/quest-import` of
[#13268](https://github.com/moq-dev/moq/issues/13268)):
- ✅ Return an error when owed history on a finished track cannot be recovered;
  do not relax `a_reader_stays_on_the_copy_its_track_finished_on` to chase
  another route, leaving resubscription to the caller (rejected: switching a
  finished track's reader onto another route).
- ✅ Error on BOTH an aborted serving copy (`state.outcome.aborted()`) AND
  retryable stream-only fill refusals (`Cancel`, `Internal`, `ControlTimeout`,
  `Unroutable` on a live session) whenever the reader is still owed history on
  a finished track; keep final refusals (`Retry::Never`) as gaps and keep
  readers owed nothing ending cleanly with `Ok(None)` (rejected: erroring only
  on aborted copies).
- ✅ Rust-only (`rs/moq-net`), skipping hand-written `js/net` because `js/net`
  is retiring in `0.23` per
  [retire-js-protocol-port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md),
  consistent with [#13275](https://github.com/moq-dev/moq/issues/13275) and the
  0.22 release audit (rejected: mirroring into hand-written `js/net`).

### Verified root causes on `main`

1. **Swallowed retryable error at `Reader::poll_end`**
   (`rs/moq-net/src/model/resume/reader.rs:1747-1788`):
   - At lines 1758-1761, `Reader::poll_end` only returns `Err(err)` early when
     `!err.retryable()`.
   - At lines 1767-1770, when `self.route.end()` is `Some(Some(Ok(())))` (the
     track declared a clean end), `Some(Some(_))` matches a retryable
     `Some(Some(Err(err)))` from `Cursor::end_read` and turns it into
     `Poll::Ready(Ok(None))`, hiding the failed recovery from the reader.
2. **Dropped fill refusal error in `Miss`**
   (`rs/moq-net/src/model/track/miss.rs:1015-1020`, `2568-2579`):
   - `join.outcome().poll(...)` (`rs/moq-net/src/model/track/fill.rs:324`)
     delivers `Err((refusal.err, refusal.hole))`, but `miss.rs:1015` discards
     the error with `Err(_)` before calling `settle` and `settle_refusal`.
   - `Miss::settle_refusal` (`miss.rs:2568-2579`) only records
     `self.failure = Some(err.clone())` when
     `state.outcome.aborted().filter(|err| err.retryable())` is `Some` and
     `state.data.upstream.anchors.received()` and
     `(state.outcome.cut_off().is_some() || self.holders.overlaps(&groups))`.
     A retryable stream-only fill refusal (`Error::retry()` at
     `rs/moq-net/src/error.rs:507-527`, returning `Retry::Same` or
     `Retry::Reroute` for `Cancel`, `Internal`, `ControlTimeout`, or
     `Unroutable`) on a live session has `state.outcome.aborted() == None`, so
     it falls into `self.give_up(groups, given_up)` and is silently treated as
     a gap. Also verify that an aborted finished copy (where
     `state.outcome.cut_off()` is `None` because the declared end already
     settled before `FinishedServe` at
     `rs/moq-net/src/lite/subscriber.rs:5843-5950` aborted it) records
     `self.failure` across every settlement path (`miss.rs:1017`, `1719`,
     `2409`, `2596`) whenever the reader was owed those groups.
3. **`Cursor::end_read`** (`rs/moq-net/src/model/track/cursor.rs:3392-3401`):
   - Already returns `Err(err.clone())` when `self.misses` holds
     `failure: Some(err)`, and otherwise delegates to
     `self.state.read().read_end(cap)?`
     (`rs/moq-net/src/model/track/state.rs:4479-4484`). Once `Miss` records the
     failure for both aborted copies and retryable fill refusals, `end_read`
     surfaces it for readers owed history while leaving readers owed nothing at
     `Ok(Walked::Ended)`.

### Implementation

1. **Preserve retryable stream-only refusal errors on finished tracks in `Miss`**
   (`rs/moq-net/src/model/track/miss.rs`):
   - Distinguish hole-bearing answers (`Some(Hole::Skip)` and
     `Some(Hole::Drop)`, including `Inner::drop` at
     `rs/moq-net/src/model/track/fill.rs:2316`, which refuses unanswered groups
     with `Error::Dropped` and `Some(Hole::Drop)`) from stream-only refusals
     (`Err((err, None))` at `miss.rs:1015`). Keep any refusal carrying a `Hole`
     (`Hole::Skip` as skip; `Hole::Drop` as gap) settling through
     `give_up_skipped` / `give_up` rather than failing the track, unless the
     copy itself was aborted.
   - Thread the hole-less refusal's `Option<&Error>` from `miss.rs:1015`
     through `settle` / `settle_refusal` (and store it if deferred in
     `self.refused` until the feed gives up at `miss.rs:1719`).
   - In `settle_refusal` (`miss.rs:2568-2579`), record `self.failure` when the
     reader is owed `groups` and either:
     - `state.outcome.aborted()` holds a retryable error on a copy that had
       received anchors, **keeping the existing sparse-key guard**
       (`state.outcome.cut_off().is_some() || self.holders.overlaps(&groups)`,
       so legal numbering gaps on a finished aborted copy with no fill joined
       still become gaps and end cleanly), or
     - the track is finished (its declared end has settled, not a live open
       track) AND the fill was refused without a `Hole` (`hole.is_none()`) with
       a retryable stream-only error (`Cancel`, `Internal`, `ControlTimeout`,
       or `Unroutable` per `rs/moq-net/src/error.rs:507-532`).
   - Keep live (unfinished) tracks on `self.give_up` for stream-only fill
     refusals so an ordered reader on a live track still receives a gap and
     continues cleanly if the track later finishes.
   - Keep final refusals (`Retry::Never`) settling via `self.give_up` so they
     remain gaps, and ensure readers owed nothing never get `self.failure` set.
2. **Propagate `end_read` errors on a finished track in `Reader::poll_end`**
   (`rs/moq-net/src/model/resume/reader.rs:1747-1788`):
   - In the `Some(Some(Ok(())))` arm (`reader.rs:1767-1770`), propagate
     `Some(Some(Err(err)))` as `Poll::Ready(Err(err))` instead of collapsing it
     to `Poll::Ready(Ok(None))` when the serving copy's `done` reports a
     recovery failure.
   - Keep `a_reader_stays_on_the_copy_its_track_finished_on`
     (`rs/moq-net/src/model/resume/test.rs:2491-2510`) intact: clean drains stay
     on the copy the track finished on and return `Ok(None)`.
3. **Model checks**:
   - `Reader::poll_end` is in the coverage tables of both `verify-resume`
     (`rs/moq-net/verify/resume/ResumeReader.tla`) and `verify-failover`
     (`rs/moq-net/verify/failover/FailoverChain.tla`). Run both TLA+ checks
     after editing `poll_end` and keep their specs and invariants aligned.

### Verification

- **Model tests** (`rs/moq-net/src/model/resume/test.rs` and `model/track`
  tests):
  - Aborted finished copy with owed history returns an error.
  - Aborted finished copy without owed history ends cleanly (`Ok(None)`).
  - Retryable stream-only fill refusal (`Cancel`, `Internal`, `ControlTimeout`,
    `Unroutable` on a live session) with owed history on a finished track
    returns an error.
  - Retryable stream-only fill refusal without owed history ends cleanly
    (`Ok(None)`).
  - Final refusal (`Retry::Never`, e.g. `NotFound`) stays a gap rather than
    failing the track.
  - Deliberately dropped fill (`FillGroups` dropped unanswered with
    `Hole::Drop` / `Error::Dropped`, matching
    `a_local_ordered_reader_ends_its_wait_however_a_handler_answers`) on a
    finished track stays a gap and ends cleanly (`Ok(None)`).
  - Live (unfinished) track with a retryable stream-only fill refusal
    (`Cancel` / `Internal`) while the session stays up still reports a gap and
    ends cleanly once the track later finishes.
  - Sparse group numbering gap (e.g. groups `0`, `2`, `4` with no fill joined
    for `1` and `3`) on a finished, aborted copy still ends cleanly
    (`Ok(None)`).
  - Reader owed nothing on a finished track (including
    `a_reader_stays_on_the_copy_its_track_finished_on`) still ends cleanly
    (`Ok(None)`).
- **Relay integration test**: reproduce the issue's sequence (finished track ->
  cache expires groups -> second reader asks from oldest -> upstream group
  streams held back -> upstream session closes) and assert the second reader
  gets an error instead of `Ok(None)`.
- Confirm the new tests fail before the fix and pass after it. If a future
  redesign (such as the closed spike
  [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065)) replaces
  `resume/reader.rs`, its replacement must carry these tests.

Public API: none. Wire: none.

## Closes

- [#13268](https://github.com/moq-dev/moq/issues/13268)

## Related

- [Ship shared-.wasm crate family and retire the JS protocol port](/quest/0.23/rust2-wasm/retire-js-protocol-port.md) - why hand-written `js/net` is skipped
- [moq-dev/moq#13184](https://github.com/moq-dev/moq/pull/13184) - open PR fixing ordered-reader session loss in `rs/moq-net/src/model/resume/`
- [moq-dev/moq#13185](https://github.com/moq-dev/moq/pull/13185) - open PR fixing recovered-group retry in `rs/moq-net/src/model/resume/`
- [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) - closed unmerged metamorphic cache-oracle PR
- [moq-dev/moq#13080](https://github.com/moq-dev/moq/pull/13080) - closed unmerged pool-eviction PR that exposed a second abort trigger for this bug
- [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) - closed unmerged one-logical-track-per-front spike (`switch-fronts.md`); any future replacement of `resume/reader.rs` should carry the new tests
