# [XS] Try and promote rewinding a live stream into its archive

## Goal

Manually verify `@moq/watch` rewinding a live broadcast past its cache and into an archive (`mode="dvr"`, `archive="<archive broadcast>"`, `el.seek(...)`, and returning with `el.mode = "live"`), checking all pass/fail criteria from [moq-dev/moq#13395](https://github.com/moq-dev/moq/issues/13395). If any check fails, file a bug and hold promotion; otherwise promote the feature ("instant replay without a separate VOD pipeline") and delete this quest.

Non-goals: adding a scrub bar UI; adding new archive features.

## Plan

Imported 2026-12-23 from [moq-dev/moq#13395](https://github.com/moq-dev/moq/issues/13395) (user-facing launch follow-up for [moq-dev/moq#13386](https://github.com/moq-dev/moq/pull/13386)).

Decided 2026-12-23 (maintainer, Wave 17):
- ✅ Track manual verification and promotion as a try-it quest following [try-capture-app-audio-macos](/quest/0.22.x/try-capture-app-audio-macos.md) and [try-text-export](/quest/0.23/try-text-export.md), gated on [moq-dev/moq#13386](https://github.com/moq-dev/moq/pull/13386) merging and the maintainer running the trial steps.

### Trial steps

Start `just dev` (which serves `bbb.hang` on `http://localhost:4443` by default), then:

1. Record the live broadcast:
   `moq --connect http://localhost:4443 --broadcast bbb.hang export archive file:///tmp/recordings`
2. Replay the archive under another name using the URL step 1 logs:
   `moq --connect http://localhost:4443 --broadcast bbb-archive.hang import archive <url>`
3. Open a page with `<moq-watch url="http://localhost:4443" name="bbb.hang" archive="bbb-archive.hang" mode="dvr"><canvas></canvas></moq-watch>` and seek from the browser console using `el.seek(Clock.wall().sub(Clock.Duration.secs(...)))` and `el.mode = "live"`. On a fresh `just dev` session, let the recording run past the live broadcast's cache window and seek just past that cache duration rather than waiting an hour for `Clock.Duration.secs(3600)`.

### Pass/fail checklist

- Seeking within the live cache plays from `bbb.hang` without switching to the archive.
- Seeking past the live cache switches to `bbb-archive.hang` (`el.out.broadcast` switches to the archive) and plays archived video and audio.
- Returning to live (`el.mode = "live"`) resumes cleanly at the live edge without duplicated or rewound media.
- Audio stays in sync with video across cache seeks, archive seeks, and return to live.
- Separate live and archive media timelines align cleanly via `sync.clock`.

If any item fails, file a GitHub issue with the observed behavior and keep promotion on hold; otherwise promote archive rewind and delete this quest.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): run the archive-rewind trial steps and decide on promotion. Verify by checking off the maintainer's confirmation here and deleting this quest (or filing a bug if a check fails).

## Required

- [Diagnose and fix DVR startup hang on the first frame](/quest/0.22.0/watch-dvr-startup-hang.md) - fix the intermittent first-frame DVR startup hang before verifying and promoting archive rewind

## Closes

- [#13395](https://github.com/moq-dev/moq/issues/13395)

## Related

- [moq-dev/moq#13386](https://github.com/moq-dev/moq/pull/13386) - implements rewinding past the live cache into an archive in `@moq/watch`
- [Try and promote per-app audio capture on macOS](/quest/0.22.x/try-capture-app-audio-macos.md) - precedent for a try-and-promote quest
- [Try and promote text export (WebVTT/SubRip and HLS subtitles)](/quest/0.23/try-text-export.md) - precedent for a try-and-promote quest
