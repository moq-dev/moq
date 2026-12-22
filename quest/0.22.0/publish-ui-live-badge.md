# [S] Show LIVE in moq-publish-ui only when announced, granted, and encoding

## Goal

The `<moq-publish-ui>` status badge reads `LIVE` only when the broadcast is
announced, allowed by the session's publish grant, and encoding without encoder
failure; otherwise it names the blocking reason.

Non-goals: adding a public `publish.out.state` signal, closing the connection
on an ungranted broadcast name, or re-adding `announce="never"` (already
removed in [#6761](https://github.com/moq-dev/moq/pull/6761)).

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of
[#12921](https://github.com/moq-dev/moq/issues/12921)): ✅ derive the badge
status in `<moq-publish-ui>` from existing signals so `LIVE` requires announced
+ granted + encoding, otherwise naming the reason (rejected: adding public
`publish.out.state`; closing the connection).

`js/publish/src/ui/components/status-badge.ts:8-28,46-71` currently reads only
connection status (`url`, `status`) and capture sources/device endings, so it
can display `LIVE` while the broadcast is unannounced, withheld by the grant,
or failing to encode.

- **Announced**: read `publish.broadcast.in.announce` (wired to `#announcing`
  in `js/publish/src/element.ts:313`, driven by `js/publish/src/announce.ts`).
  `announce` only has `"source"` and `"always"`
  (`js/publish/src/element.ts:74,107-111`; do not add `"never"`). While not
  announced (for example while `announce="source"` waits for encoders to
  settle), show a non-live status naming the reason rather than `LIVE`.
- **Grant**: after
  [Withhold broadcasts outside the session publish grant](/quest/0.22.0/grant-withholding.md),
  an ungranted broadcast name no longer closes the connection. Compare
  `publish.broadcast.in.name` against `connection.auth` -> `auth.grant`
  (`grant.publish.matches(name)` when a grant is present; leave protocols or
  states with `grant === undefined` unaffected until a grant arrives). When
  uncovered, show an error state naming the grant refusal, and recover
  reactively if a refreshed grant later covers it.
- **Encoding / encoder errors**: read `publish.video.out.error`
  (`js/publish/src/video/encoder.ts:126`), `publish.audio.out.error`
  (`js/publish/src/audio/encoder.ts:190`), and `out.catalog` on each enabled,
  captured track. A failed codec probe calls `#fail` and leaves `out.error`
  undefined (`js/publish/src/video/encoder.ts:815-817`,
  `js/publish/src/audio/encoder.ts:776-779`), and a suspended audio context
  sets `capture.blocked` (`js/publish/src/audio/encoder.ts:396-401`); both
  still settle the announce gate (`js/publish/src/video/encoder.ts:281-286`,
  `js/publish/src/audio/encoder.ts:396-401`) with `out.catalog === undefined`.
  Require `out.catalog` to be defined (with no `out.error`) on each enabled,
  captured track before reporting `LIVE`, surfacing encoder failure or blocked
  audio capture instead. Under the default `onDemand: "retain"`
  (`js/publish/src/broadcast.ts:104`), `audio.out.active` is `false` when no
  subscriber is attached; do not require `active === true` with zero
  subscribers or a healthy idle publisher will lose `LIVE`.
- **Tests**:
  - Deliberately update `js/publish/src/flow.test.ts:112-119`, which currently
    carves out an accepted `liveBeforeSettled` exception allowing
    `badge.variant === "live"` while `!s.announced` during encoder startup:
    feed announced/grant/encoder state into `deriveStatus` and remove that
    exception so `LiveMeansWatchable` holds unconditionally.
  - Add unit tests for `deriveStatus` / `statusBadge` covering unannounced
    startup, ungranted broadcast name and grant recovery, video/audio encoder
    errors, missing `out.catalog` (failed codec probe or blocked audio
    capture), and healthy `LIVE` / `VIDEO ONLY` / `AUDIO ONLY` states.

Public API: none (UI behavior fix; no new public signal on `MoqPublish`). Wire:
none.

## Required

- [Withhold broadcasts outside the session publish grant](/quest/0.22.0/grant-withholding.md) - ungranted publishes keep the session open, so the badge must check the session grant directly

## Closes

- [#12921](https://github.com/moq-dev/moq/issues/12921)
