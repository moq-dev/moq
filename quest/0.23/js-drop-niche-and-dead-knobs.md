# [S] Drop niche and dead knobs from @moq/publish and @moq/qmux

## Goal

Remove dead or unjustified opt-in knobs in `@moq/publish` and `@moq/qmux`: `OpusConfig.{packetlossperc, useinbandfec}`, `<moq-publish announce="always">` (`AnnounceMode`), unreachable `MoqPublish.#flip`, and `@moq/qmux`'s three fixed-value W3C datagram compatibility properties (`incomingMaxAge`, `outgoingMaxAge`, `outgoingHighWaterMark`).

Non-goals: removing `<moq-publish preview="encoded">` (already owned by `/quest/0.23/delete-preview-transcode.md`), or removing `BroadcastInput.flip` / `Preview.RendererInput.flip` from the JS API.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Drop all four in `0.23`: `OpusConfig.{packetlossperc, useinbandfec}`, `<moq-publish announce="always">`, dead `MoqPublish.#flip`, and `@moq/qmux`'s fixed-value W3C datagram compatibility properties (rejected: keeping W3C setters; keeping `announce="always"`).

Steps:
- `js/publish/src/audio/encoder.ts`: drop `packetlossperc` and `useinbandfec` from `OpusConfig` (MoQ delivers frames over reliable QUIC streams, never RTP-style partial loss), and remove their controls/bindings from `demo/web/src/publish.ts` and `demo/web/src/publish.html`.
- `js/publish/src/element.ts`: remove `announce` from `OBSERVED`, drop `AnnounceMode` / `controls.announce` / `"always"` handling (always wait for live source and settled encoder configs before announcing, matching the existing `"source"` default), and delete the unexposed dead `#flip` signal (lines 240–241) and its wiring.
- `js/qmux/src/session.ts`: delete the fixed-value W3C compatibility properties `incomingMaxAge`, `outgoingMaxAge`, and `outgoingHighWaterMark` (lines 192–198, 276–301, which expose getters and accept only `null`/`null`/`1024` while throwing `NotSupportedError` on any other value), and document those former fixed defaults in the migration note.
- Update docs, API snapshots (`api/index.api.md`), and tests in `js/publish` and `js/qmux`.
- Mark PR with `!` and document removals under `## Impact` for `MIGRATE.md`. Note `@moq/qmux` is an off-minor `version.json` exemption and takes its own minor bump on the breaking cut.

Public API: breaking removals in `@moq/publish` and `@moq/qmux`. Wire: none.

## Related

- [Delete preview-transcode.ts and encoded preview mode from @moq/publish](/quest/0.23/delete-preview-transcode.md) - sibling `@moq/publish` 0.23 cleanup
