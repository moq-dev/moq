# [S] Report and retire hls.js low-latency final-segment freeze workaround

## Goal

Report the `hls.js` low-latency final-segment freeze upstream as an issue on `video-dev/hls.js`, wait for an upstream fix and release, bump the `hls.js` pin in `test/video/package.json`, and remove the `onwaiting` workaround in `test/video/ll-hls.browser.ts` so `just test hls-player` (`player::low_latency`) requires `video.onended` without stalling in the final segment.

Non-goals: opening an upstream PR in `video-dev/hls.js`, adding a server-side workaround in `moq-hls`, or vendoring/patching `hls.js`.

## Plan

Imported 2026-12-22 from [#13151](https://github.com/moq-dev/moq/issues/13151).

Decided 2026-12-22 (maintainer, `/quest-import` of [#13151](https://github.com/moq-dev/moq/issues/13151)): ✅ report upstream to `video-dev/hls.js` as an issue only (prefill the issue draft in Chrome via `agent-browser` without submitting so the maintainer can review and post it), then wait for an upstream fix and release, bump `hls.js` in `test/video/package.json`, and remove [#13148](https://github.com/moq-dev/moq/pull/13148)'s `onwaiting` exception in `test/video/ll-hls.browser.ts` so `ended` is required (rejected: submitting an upstream PR; closing [#13151](https://github.com/moq-dev/moq/issues/13151)).

Verified root cause and upstream context:

- In `video-dev/hls.js` `src/controller/base-stream-controller.ts` (`getFragmentAtPosition`, `v1.7.5` line 1983, `master` line 1986, checked 2026-12-22), the `!levelDetails.live ||` clause treats a partially loaded segment as finished as soon as `EXT-X-ENDLIST` flips `levelDetails.live` to `false`. Parts published together with `EXT-X-ENDLIST` are never requested, `_streamEnded` stays `false`, and playback stalls (`bufferStalledError`) short of the end instead of firing `ended`.
- Related closed upstream history: [video-dev/hls.js#4463](https://github.com/video-dev/hls.js/issues/4463) and [video-dev/hls.js#4516](https://github.com/video-dev/hls.js/pull/4516).
- `test/video/package.json:19` pins `"hls.js": "1.7.5"`.
- [#13148](https://github.com/moq-dev/moq/pull/13148) adds `test/video/ll-hls.browser.ts` with a `video.onwaiting` exception resolving `done` when `details?.live === false && last && video.currentTime >= last.start` rather than requiring `video.onended`.

Implementation steps (once the upstream fix is released and [#13148](https://github.com/moq-dev/moq/pull/13148) has merged):

1. Bump `"hls.js"` in `test/video/package.json` (and lockfile) to the first release past `1.7.5` containing the fix.
2. Remove the final-segment `details?.live === false` exception from `video.onwaiting` in `test/video/ll-hls.browser.ts` so `video.onended` is required and any post-start `waiting` event fails the test.

Verification:

- Verify `just test hls-player` (`player::low_latency`) fails on `hls.js` `1.7.5` once the `onwaiting` exception is removed, and passes through `video.onended` on the bumped `hls.js` release.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#13148](https://github.com/moq-dev/moq/pull/13148) merges to `main`, landing `test/video/ll-hls.browser.ts` and `player::low_latency` (check with `gh pr view 13148 -R moq-dev/moq --json state`)
- Maintainer (action): Review the draft below (an agent can prefill [bug.yaml](https://github.com/video-dev/hls.js/issues/new?template=bug.yaml) in Chrome via `agent-browser` without submitting, after re-checking `CONTRIBUTING.md` and open issues per [upstream-reports](/quest/0.24/upstream-reports.md); no AI/LLM ban was present in `video-dev/hls.js` on 2026-12-22), attach debug console output if requested by the template, submit it on `video-dev/hls.js`, and record the posted upstream issue URL here.

  **Title:** LL-HLS playback freezes in the final segment instead of firing `ended` when `EXT-X-ENDLIST` arrives with remaining parts

  Version: `v1.7.5` (also present on `master` as of 2026-12-22). Browser / OS: Chromium (via Playwright) on Linux. Configuration: `{}` (default `lowLatencyMode: true`; with `{ "lowLatencyMode": false }` the same stream plays to `ended`).

  Steps to reproduce: (1) Play a live LL-HLS stream using byte-range `EXT-X-PART` parts with default `new Hls()` (`lowLatencyMode: true`). (2) Begin loading parts of the final media segment while the playlist is still live. (3) End the broadcast so the final media playlist includes the remaining `EXT-X-PART` entries for that final segment together with `#EXT-X-ENDLIST`.

  Expected behaviour: `hls.js` loads the remaining unloaded parts of the final segment, buffers them, and fires `ended`.

  Actual behaviour: Once `EXT-X-ENDLIST` flips `levelDetails.live` to `false`, `hls.js` requests no further parts of the final segment, `_streamEnded` stays `false`, and playback stalls (`bufferStalledError`) short of the end instead of firing `ended`.

  Root cause: In `src/controller/base-stream-controller.ts` (`getFragmentAtPosition`, `v1.7.5` line 1983, `master` line 1986), `!levelDetails.live ||` treats `frag === fragPrevious` as finished as soon as the playlist is no longer live, skipping the `!partList.some((part) => part.fragment.sn === fragSn && !part.loaded && !part.gap)` check. Prior related context: [video-dev/hls.js#4463](https://github.com/video-dev/hls.js/issues/4463) and [video-dev/hls.js#4516](https://github.com/video-dev/hls.js/pull/4516). Dropping `!levelDetails.live ||` lets unloaded parts of the final segment finish loading before ending.

- video-dev/hls.js: a release past `1.7.5` fixes the `!levelDetails.live ||` final-segment check in `getFragmentAtPosition` (check `npm view hls.js version` and the filed upstream issue)

## Closes

- [#13151](https://github.com/moq-dev/moq/issues/13151)

## Related

- [Add nightly Chrome LL-HLS playback test with hls.js](/quest/0.22.x/ll-hls/hlsjs-nightly.md) - [#13148](https://github.com/moq-dev/moq/pull/13148) adds `test/video/ll-hls.browser.ts` and its `onwaiting` workaround
- [Report approved upstream bugs](/quest/0.24/upstream-reports.md) - upstream bug-reporting conventions and approval policy
