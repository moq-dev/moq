# [M] Make @moq/watch and @moq/publish overlays usable by keyboard

## Goal

Every control in both `@moq/watch` and `@moq/publish` overlays works by keyboard
and announces its state, through one shared tabs-and-dialog helper in private
`@moq/ui`.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ consolidate both settings
panels into one shared tabs-and-dialog helper in private `@moq/ui` and fix
keyboard navigation, focus management, hide-timer keyboard activity,
focus-preserving list updates, and state announcements together (rejected:
patching `js/watch/src/ui/components/settings-panel.ts` and
`js/publish/src/ui/components/settings-panel.ts` independently; leaving `js/ui`
without unit tests).

- **Shared tabs-and-dialog helper in `@moq/ui`** (`js/ui/src/`, exported from
  `js/ui/src/index.ts`):
  - Replace the duplicated dialog, header, tab strip, tabpanel, and open/close
    wiring in `js/watch/src/ui/components/settings-panel.ts` and
    `js/publish/src/ui/components/settings-panel.ts` with one helper used by
    both overlays.
  - **Roving tabindex and arrow keys**: inactive tabs currently get
    `tabIndex = -1` (`js/watch/src/ui/components/settings-panel.ts:69`,
    `js/publish/src/ui/components/settings-panel.ts:54`) with no keyboard
    handler, leaving Captions, Latency, and Stats unreachable. Handle
    `ArrowLeft`, `ArrowRight` (wrapping across tabs), `Home`, and `End` on the
    `tablist`, moving focus to and activating the target tab.
  - **Closed panel out of tab order and AT**: both `panel.css` files
    (`js/watch/src/ui/styles/panel.css:19-21`,
    `js/publish/src/ui/styles/panel.css:19-21`) hide `.panel` only with
    `opacity: 0; pointer-events: none` while JS toggles only `aria-hidden`
    (`js/watch/src/ui/components/settings-panel.ts:89-93`,
    `js/publish/src/ui/components/settings-panel.ts:67-71`), keeping the close
    button and active tab in the tab order while closed. Set `panel.inert = !open`
    alongside `aria-hidden` so closed descendants are neither focusable nor
    exposed to assistive tech.
  - **Escape and focus management**: move focus into the dialog when it opens
    (e.g. active tab or close button), close on `Escape` (stopping propagation),
    and return focus to the element that opened the dialog when it closes while
    focus is inside the panel.
- **Keep controls visible during keyboard use**:
  - `js/watch/src/ui/element.ts:26,196-210` and
    `js/publish/src/ui/element.ts:20,136-150` auto-hide the chrome after 2.8 s
    (`HIDE`) and re-arm on `pointermove`, `pointerdown`, and `focusin`, but not
    on `keydown` (so adjusting a focused volume slider or button hides the bar
    mid-use). Re-arm `activity` on `keydown` (and avoid hiding via `pointerleave`
    while keyboard focus is inside the overlay chrome).
  - Ensure keyboard focus remains visibly styled across controls (note
    `js/watch/src/ui/styles/controls.css:35` clears `outline` on
    `.volume-track`).
- **Preserve focus in dynamic lists**:
  - `js/watch/src/ui/components/quality.ts:61` and
    `js/watch/src/ui/components/captions.ts:51` call `container.replaceChildren()`
    on every selection or ABR change, destroying the focused row button. Reuse
    and update existing rows in place by key (or restore focus to the matching
    button when the rendition set itself changes), preserving PR #12988's
    same-size rendition titles.
- **Announce state for screen readers**:
  - `js/watch/src/ui/components/buffering-indicator.ts:4-17` lacks a role and
    label; add `role="status"`, `aria-live="polite"`, and an accessible label
    matching `offline-indicator.ts` and `refused-indicator.ts`.
  - Expose pressed/selected state on stateful controls that currently communicate
    only via CSS classes or decorative checkmarks: quality and caption rows
    (`quality.ts`, `captions.ts`), latency preset chips (`latency.ts`), and
    publish source buttons (`source-tab.ts`), and associate the Camera and
    Microphone `<select>` elements in `source-tab.ts:49-53` with their labels.

Verify with unit tests in `js/ui` covering the shared tabs-and-dialog helper
(arrow/Home/End roving tabindex, `Escape`, focus enter/return, `inert` when
closed), unit tests in `js/watch` and `js/publish` using a `Manual` clock for
the hide timer on `keydown`, focus stability across quality/caption updates, and
state/role attributes (reusing PR #12988's `fake-dom.test-util.ts` where
helpful), plus browser keyboard checks in the Playwright `ui-dom` and
`publish-ui` suites.

Public API: none (`@moq/ui` is private and bundled into `@moq/watch` and
`@moq/publish`). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#12988](https://github.com/moq-dev/moq/pull/12988) merges (edits `js/watch/src/ui/components/quality.ts`, `js/watch/src/ui/element.ts`, `js/ui/src/index.ts`, and adds `fake-dom.test-util.ts`); check with `gh pr view 12988 -R moq-dev/moq`

## Closes

- [#12925](https://github.com/moq-dev/moq/issues/12925)
