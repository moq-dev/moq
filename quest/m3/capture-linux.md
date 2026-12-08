# [L] Linux capture parity

## Goal

Window capture and system audio work on a Wayland desktop. App capture stays
macOS-only (decided below), which `Source::App` already reports as
`Unsupported` here.

## Plan

X11 answered half of this already: `capture/x11.rs` enumerates monitors and
windows with stable `x11:<id>` selectors, captures either natively, composites
the XFixes cursor, and is the default when no Wayland session is running. So
scripted capture of a chosen monitor *is* expressible on X11, and XWayland
windows are reachable by explicit id even under Wayland.

The portal path is what is left, and it is different in kind rather than merely
unimplemented, because xdg-desktop-portal owns source selection:

- Portal-picked windows reach the CLI: #5089 added
  `capture::Source::Portal(portal::Selection)`, and #5566 sends a bare
  `--window` to the portal (`doc/bin/cli.md`).
- **Display selection stays picker-driven in the CLI.** On Wayland a bare
  `--display` goes to the portal and a non-X11 id is refused. Decided
  2026-10-26 (maintainer): the token becomes persistable (API plus CLI), so a
  previously-approved source is reused without the picker. The API half is
  done: [moq-dev/moq#8562](https://github.com/moq-dev/moq/pull/8562) added
  `Selection::restore_token` and `with_restore_token`
  (`rs/moq-video/src/capture/portal.rs`), which a downstream application
  consumes. What remains is the CLI: nothing in `rs/moq-cli` persists or
  seeds the token, so a new `moq` run still shows the picker.
- **System audio** needs a PipeWire monitor node.
  `moq_audio::capture::Source::System` works on macOS and Windows and returns
  `Unsupported` on Linux. This is independent of the screencast portal.
- **Applications** have no portal concept behind them. Decided 2026-11-15
  (maintainer, /quest-complete, alongside the Windows capture work): ✅ (A) Linux offers
  window capture only: `Source::App` stays macOS-only and fails with its
  reason here, and a listing uses apps only to group windows
  (rejected: (B) build app capture by composing an app's windows). No
  consumer asks for it, and it matches the
  [capture listing](/quest/0.23.0/capture-list.md)'s rule that a listed app must
  not hand out a source that fails at open.
- **Per-app audio** (decided 2026-10-26, maintainer: yes) captures one
  application's output from its PipeWire stream node, so a creator can stream
  a game without their music. Apps are listed from the nodes present, so only
  a running app can be chosen. An app is every stream node with its
  `application.process.id` (one game may open several), mixed together, and
  capture follows nodes as the app opens and closes them, matching the
  Windows process tree and the macOS application. It is the same
  `moq_audio::capture::Source::App`, listed by `capture::apps`, that Windows
  already captures through WASAPI process loopback. Its id is the app
  identity moq-video's listing uses, one that survives a restart, never a
  process id (decided 2026-12-01 on
  [moq-dev/moq#10169](https://github.com/moq-dev/moq/pull/10169)).

## Related

- [A capture listing a picker can draw](/quest/0.23.0/capture-list.md) - lists apps on X11 with the identity an app capture would name, and tells a caller that the picker stands in for a list on Wayland
