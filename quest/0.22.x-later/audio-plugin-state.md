# [L] moq-audio plugin state and editor window

## Goal

A CLAP or VST3 plugin in a `moq_audio::filter::Chain` can be tuned and keeps
its tuning. The app opens the plugin's own editor window, which runs in that
plugin's `moq-audio-plugin-host` process, so a crashing editor costs only that
filter. It reads the plugin's current state as an opaque blob to save in its
scene file, and a `filter::Plugin` carrying a saved blob loads with it. The
[studio's audio filters](https://github.com/moq-dev/studio/blob/main/quest/m0/audio-filters.md)
save and restore it per source.

Today plugins load with their default parameters only: no saved state and no
editor ([moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026)).

## Plan

Decided 2026-12-08 (maintainer, on [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026)):
the filter chain lands with default parameters only, and plugin state plus an
out-of-process editor window follow here (rejected: an opaque `Plugin::state`
blob in that PR without an editor, since nothing in the studio could make one).

Implementation guidance:

- **State**: CLAP through the `state` extension (`save`/`load` on the main
  thread); VST3 through `IComponent::getState`/`setState` followed by
  `IEditController::setComponentState`, plus the controller's own state. The
  blob tags its standard so a CLAP blob is never handed to a VST3 plugin. Bound
  its size where it crosses the pipe protocol, like the existing hostile-length
  checks. A blob the plugin refuses loads the plugin as `Status::Failed`, as an
  unloadable plugin does today.
- **Editor**: the host process opens the window. CLAP through the `gui`
  extension (floating where the plugin supports it, else embedded in a
  host-created top-level window); VST3 through `IPlugView` attached to a
  host-created native window (Cocoa `NSView`, Win32 `HWND`, X11 window). The
  host's main thread runs that platform's event loop while the editor is open,
  and the audio path stays on its own thread so a busy editor never delays
  blocks. Parameter changes made in the editor reach the audio processor
  through each standard's normal parameter path.
- **Lifecycle**: closing the editor, dropping its handle, or the host dying
  all close the window; a chain rebuild that replaces the plugin closes its
  editor. Reading state from a failed plugin is an error, not a stale blob.
- **Tests**: the existing `test_plugins` example gains a parameter and state
  so round trips are checked against the real host binary on every OS the
  merge queue runs; the editor gets a headless smoke test where a platform
  allows one, and a manual check on each OS otherwise.

Public API: additive in `moq_audio::filter` (`Plugin` is `#[non_exhaustive]`).
Wire: none. moq-ffi does not expose capture, so no binding mirrors it.

## Waiting

- Maintainer: How should the app read a plugin's state and open its editor? The chain is a cheap-to-clone handle configured with `Chain::set(Vec<Filter>)`; plugins run in host processes the chain's runner owns.
  - Methods on `Chain` addressed by the filter's index, `Chain::editor(index) -> Editor` (a handle that closes the window on drop) and `Chain::state(index) -> Result<plugin::State, Error>` (Recommended) - mirrors `Chain::status()`, which is already per index, and needs no new handle type per filter
  - A per-plugin handle returned when the chain is set, carrying `editor()` and `state()` - addresses the plugin directly rather than by position, but changes `Chain::set`'s return type for every filter kind
- moq-dev/moq: [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026) (the filter chain and plugin host) merges; check with `gh pr view 11026 --json state`

