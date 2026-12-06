# [S] js/net: end unfinished tracks with Unroutable after broadcast close

## Goal

Mirror Rust's broadcast-closed track drop rule from [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) in `js/net`: when a JS `track.Producer` closes unfinished after its parent `broadcast.Producer` has closed, end readers with `StreamError(StreamCode.Unroutable)` instead of `Cancel`, with a unit test covering both before- and after-broadcast-close paths.

Non-goals: changing the error code when a track closes unfinished while its broadcast is still open (`Cancel` stays), changing wire formats, or changing public `@moq/net` method signatures.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10765](https://github.com/moq-dev/moq/issues/10765)): ✅ mirror Rust's `Unroutable` broadcast-closed rule in `js/net` for Cross-Package Sync parity.

Culprit: [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) landed the maintainer decision in Rust (`rs/moq-net/src/model/track.rs:8256`) without porting it to `js/net`.

Guidance:

- Today `js/net/src/track.ts:3745` (`Producer.close()`) always ends an unfinished track with `StreamError(StreamCode.Cancel)`, and `js/net/src/broadcast.ts` (`closeState`) never marks live tracks as broadcast-closed. As a result, a JS publisher closing its broadcast and then its tracks tells a relay to re-ask a source that just went away instead of switching routes.
- Thread the broadcast's closed signal (or state check) into `track.Producer` so an unfinished `close()` checks whether its owning broadcast is already closed: if so, end readers with `StreamError(StreamCode.Unroutable)`; if the broadcast is still open, keep `StreamError(StreamCode.Cancel)`.
- Keep finished tracks (`finish()` / `finishAt()`) draining cleanly regardless of broadcast close, matching Rust.
- Add tests in `js/net/src/track.test.ts` (or `broadcast.test.ts`) verifying: (1) closing a broadcast then closing an unfinished track ends readers with `StreamCode.Unroutable`, (2) closing an unfinished track while the broadcast is open still ends readers with `StreamCode.Cancel`, and (3) a finished track still drains cleanly after broadcast close.

Public API: none (behavior parity fix). Wire: none.

## Closes

- [#10765](https://github.com/moq-dev/moq/issues/10765)

## Related

- [Bring @moq/net direct and relayed gap reporting into parity with Rust](/quest/m3/js-publisher-accounting-parity.md) - sibling `js/net` track lifecycle parity work
