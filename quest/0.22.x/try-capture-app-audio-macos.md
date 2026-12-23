# [XS] Try and promote per-app audio capture on macOS

## Goal

Verify `--app-audio` and `capture::Source::App` on macOS with real audio on a
Mac whose terminal has Screen Recording permission, checking all four behaviors
from [moq-dev/moq#13392](https://github.com/moq-dev/moq/issues/13392):

1. `moq devices` lists two audio-playing applications (including a browser)
   under "Audio applications", and a minimized one stays listed.
2. `moq ... import capture --app-audio <bundle id>` carries only the chosen
   application, including the browser's helper processes.
3. Opening capture while the application is silent succeeds rather than failing
   after 5 seconds (`FIRST_BUFFER_TIMEOUT`).
4. Quitting the application ends the capture, and relaunching it within the
   retry window resumes.

If silent-open or browser helper audio fails, file a bug and do not promote;
otherwise promote the feature and delete this quest.

Non-goals: Core Audio process taps; excluding apps from display capture
([Leaving apps out of a display capture](/quest/0.23/capture-exclude.md)).

## Plan

Imported 2026-12-23 from
[moq-dev/moq#13392](https://github.com/moq-dev/moq/issues/13392) (user-facing
launch follow-up for
[moq-dev/moq#13381](https://github.com/moq-dev/moq/pull/13381)).

Decided 2026-12-23 (maintainer, `/quest-import` of
[#13392](https://github.com/moq-dev/moq/issues/13392)):
- Plan a macOS verification and promotion quest following the
  [try-text-export](/quest/0.23/try-text-export.md) precedent, gated on
  [moq-dev/moq#13381](https://github.com/moq-dev/moq/pull/13381) merging and
  Screen Recording permission being granted to the terminal on `mini`.

Watch two risks when verifying on real audio:
- **Silent-open timeout**: `rs/moq-audio/src/capture/screencapture.rs` waits up
  to `FIRST_BUFFER_TIMEOUT` (5 s, `screencapture.rs:48,95-104` on `main`, kept
  for `Capture::open` in `#13381`) for the first audio `CMSampleBuffer`. If
  ScreenCaptureKit delivers no silent buffers when a targeted app is quiet,
  opening while silent will time out after 5 s.
- **Browser helper processes**: `#13381` builds the `SCContentFilter` from
  `SCShareableContent::applications` matching the chosen bundle identifier.
  Confirm that browser audio played by separate helper processes is captured
  rather than dropped.

On a permitted Mac, play audio in two apps (one a browser), run the four checks
above, and record the outcome. If silent-open or helper audio fails, file a
GitHub issue with the observed behavior and keep promotion on hold; otherwise
promote per-app audio ("stream a game without your music") and delete this
quest.

Public API: none. Wire: none.

## Hosts

- macos - needs ScreenCaptureKit and a Mac with Screen Recording permission

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/13381 to merge (ships `--app-audio` and `capture::Source::App` on macOS). Check via `gh pr view -R moq-dev/moq 13381 --json state,mergedAt`.
- Maintainer (action): grant Screen Recording permission to the terminal on `mini` (or run the four checks on a permitted Mac) and confirm whether to promote per-app audio. Verify by checking off the maintainer's confirmation here and deleting this quest (or filing a bug if silent-open or browser helper audio fails).

## Closes

- [#13392](https://github.com/moq-dev/moq/issues/13392)

## Related

- [moq-dev/moq#13381](https://github.com/moq-dev/moq/pull/13381) - implements `--app-audio` and `capture::Source::App` on macOS
- [Leaving apps out of a display capture](/quest/0.23/capture-exclude.md) - display-side `SCContentFilter` exclusion (non-goal here)
- [Try and promote text export (WebVTT/SubRip and HLS subtitles)](/quest/0.23/try-text-export.md) - precedent for a try-and-promote quest
