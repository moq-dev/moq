# [S] js/net: end unfinished tracks with Unroutable after broadcast close

## Goal

Mirror Rust's broadcast-closed track drop rule from [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) in `js/net`: when a JS `track.Producer` closes unfinished after its parent `broadcast.Producer` has closed, end readers with `StreamError(StreamCode.Unroutable)` instead of `Cancel`, with a unit test covering both before- and after-broadcast-close paths.

Non-goals: changing the error code when a track closes unfinished while its broadcast is still open (JS keeps `StreamCode.Cancel` where Rust maps `Error::Dropped` to `StreamError::Internal`; relays retry both the same way, and unifying those codes is out of scope here), changing wire formats, or changing public `@moq/net` method signatures.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10765](https://github.com/moq-dev/moq/issues/10765)): ✅ mirror Rust's `Unroutable` broadcast-closed rule in `js/net` for Cross-Package Sync parity.

Culprit: [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) landed the maintainer decision in Rust (`rs/moq-net/src/model/track.rs:8256`) without porting it to `js/net`.

Guidance:

- Today `js/net/src/track.ts:3745` (`Producer.close()`) always ends an unfinished track with `StreamError(StreamCode.Cancel)`, and `js/net/src/broadcast.ts` (`closeState`) never marks live tracks as broadcast-closed. As a result, a JS publisher closing its broadcast and then its tracks tells a relay to re-ask a source that just went away instead of switching routes.
- Reuse `broadcast.ts`'s existing synchronous close hook (`hooks.onClosed` / `state.closed` at `js/net/src/broadcast.ts:206,495-499`, already used by `origin.ts:1786`) when a track is created or inserted so no duplicate signal or back-reference is needed; mark the track broadcast-closed on broadcast close (and clean up the listener on track release) so an unfinished `track.Producer.close()` ends readers with `StreamError(StreamCode.Unroutable)`.
- Keep finished tracks (`finish()` / `finishAt()`) draining cleanly regardless of broadcast close, matching Rust.
- Add tests in `js/net/src/track.test.ts` (or `broadcast.test.ts`) verifying: (1) closing a broadcast then closing an unfinished track ends readers with `StreamCode.Unroutable`, (2) closing an unfinished track while the broadcast is open still ends readers with `StreamCode.Cancel` (preserving existing JS open-broadcast behavior), and (3) a finished track still drains cleanly after broadcast close.

Public API: none (behavior parity fix). Wire: none.

## Closes

- [#10765](https://github.com/moq-dev/moq/issues/10765)

## Related

- [Bring @moq/net direct and relayed gap reporting into parity with Rust](/quest/0.22.0/js-publisher-accounting-parity.md) - sibling `js/net` track lifecycle parity work
