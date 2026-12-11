# [XS] @moq/publish: fit source picker in narrow players and hide Screen without getDisplayMedia

## Goal

Make `<moq-publish-ui>`'s source picker (`js/publish/src/ui/components/center.ts` and `js/publish/src/ui/styles/controls.css`) fit cleanly inside narrow 16:9 players (~330 px wide, such as phones at 390 px with card padding) without clipping behind the control bar or overlapping status text, and render the **Screen** option only when `navigator.mediaDevices?.getDisplayMedia` is available.

Non-goals: redesigning desktop picker aesthetics beyond responsive sizing, or adding new source types.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10748](https://github.com/moq-dev/moq/issues/10748)): ✅ fix the narrow-player source picker overflow/overlap and hide Screen when `getDisplayMedia` is unavailable.

Guidance:

- Feature-detect `typeof navigator !== "undefined" && typeof navigator.mediaDevices?.getDisplayMedia === "function"` in `js/publish/src/ui/components/center.ts` when building the picker buttons, so iOS Safari and Android Chrome do not show a Screen button that can only fail.
- Update `.picker`, `.picker-options`, and `.picker-option` layout in `js/publish/src/ui/styles/controls.css` (e.g. container queries or responsive flex/compact sizing + reserving space above the control bar) so the heading, buttons, and status/control bar never overlap or clip even in a ~330 px wide 16:9 player.
- Add a unit test in `js/publish/src/` verifying Screen is omitted when `navigator.mediaDevices?.getDisplayMedia` is missing and shown when present, and visually verify the layout in a narrow 16:9 viewport.

Public API: none. Wire: none.

## Closes

- [#10748](https://github.com/moq-dev/moq/issues/10748)

## Related

- [@moq/publish: fail Camera cleanly and release mic when no video device exists](/quest/0.22.0/publish-camera-no-video.md) - touches the same source picker component
