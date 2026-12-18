# [XS] Try and promote watch demo thumbnail previews

## Goal

Once stock publishers emit thumbnails, try `watch.html`'s idle thumbnail previews and hover/focus playback out of the box, promote the feature if worth sharing, and delete this quest.

Non-goals: code changes unless testing uncovers a bug (file a follow-up issue if so).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12291](https://github.com/moq-dev/moq/issues/12291)): ✅ plan an `[XS]` `Maintainer (action):` trial and promotion quest gated on [publish-thumbnails](/quest/0.22.x/publish-thumbnails.md) rather than running it before stock publishers emit stills (rejected: unblocked now, Close).

Introduced by [moq-dev/moq#12268](https://github.com/moq-dev/moq/pull/12268). Run `just dev`, publish a camera/screen stream from `publish.html` (or `moq import capture`), open `watch.html`, confirm idle tiles show JPEG stills, hovering or keyboard-focusing plays muted video, moving away refreshes the still, and offscreen tiles fetch nothing. Promote if worth sharing, then delete this quest.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): once [publish-thumbnails](/quest/0.22.x/publish-thumbnails.md) lands, run `just dev`, publish from `publish.html` (or `moq import capture`), open `watch.html`, verify idle thumbnail stills, hover/focus muted playback, post-blur still refresh, and offscreen silence, promote if worth sharing, and confirm so this quest can be deleted.

## Required

- [Publish thumbnails from @moq/publish and moq CLI](/quest/0.22.x/publish-thumbnails.md) - stock publishers emit catalog `thumbnail` renditions by default
- [Watch thumbnail previews and hover playback](/quest/0.22.x/watch-thumbnail-preview.md) - redesigned `@moq/watch` thumbnail preview and `demo/web` hover UI

## Closes

- [#12291](https://github.com/moq-dev/moq/issues/12291)
