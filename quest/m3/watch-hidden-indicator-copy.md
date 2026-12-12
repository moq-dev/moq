# [XS] @moq/watch: remove developer visible="always" advice from viewer hidden indicator

## Goal

Update `js/watch/src/ui/components/hidden-indicator.ts` so viewers see plain viewer-facing copy when video pauses while the tab is hidden or scrolled off-screen (e.g. "Video paused while hidden" / "Video paused while off-screen"), without showing embedding-developer attribute instructions (`Set visible="always" to keep downloading.`).

Non-goals: changing `<moq-watch>`'s `visible` attribute behavior or default pausing policy.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10749](https://github.com/moq-dev/moq/issues/10749)): ✅ remove the developer-facing `Set visible="always" to keep downloading.` sentence from the viewer hidden indicator.

Guidance:

- In `js/watch/src/ui/components/hidden-indicator.ts:33-35`, replace the developer advice with concise viewer-facing text (e.g. `"Video paused while the tab is hidden."` and `"Video paused while off-screen."`, or `"Paused while hidden"`).
- Ensure `visible="always"` remains clearly documented for developers in `js/watch` / `doc/` (and optionally emit a one-time `console.info` if helpful, though docs alone are enough).
- Update or add a unit test for `hiddenIndicator` asserting the notice text contains no `visible="always"` developer hint.

Public API: none. Wire: none.

## Closes

- [#10749](https://github.com/moq-dev/moq/issues/10749)
