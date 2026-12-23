# [S] Audio-only microphone source for moq-publish

## Goal

`<moq-publish source="microphone">` captures and publishes audio only (never constructing or prompting for a camera regardless of `visible` or `idle`), follows existing `muted`/`idle` rules (holding the microphone open with a live audio capture graph and zero transmitted audio while `muted` + `idle="hold"`, and releasing it while `muted` + `idle="release"`), and announces cleanly in default `announce="source"` mode even while muted.

Non-goals: adding a Microphone button to `<moq-publish-ui>`'s source picker, or changing `source="camera"` with `visible="never"` to skip opening the camera (reversing [moq-dev/moq#7157](https://github.com/moq-dev/moq/pull/7157)).

## Plan

Decided 2026-12-22 (afk, /quest-afk):
- ✅ Add `<moq-publish source="microphone">` that captures and publishes audio only, never asks for a camera, follows existing `muted`/`idle` rules, announces cleanly in default mode even while muted (not relying on `announce="always"` due for `0.23` removal), and leaves the publish UI source picker out (rejected: making `visible="never"` skip opening the camera, reversing [moq-dev/moq#7157](https://github.com/moq-dev/moq/pull/7157); closing [#13047](https://github.com/moq-dev/moq/issues/13047) and pointing to the JS library).

Verified state on `main` (`e1ce0fc6b3`):
- `js/publish/src/element.ts:63,101`: `SourceType` is `"camera" | "screen" | "file"` and `parseSource` only accepts those three values.
- `js/publish/src/element.ts:289-296`: with `idle="hold"` (default), `#videoCapture` stays `true` even when `visible="never"` (per [moq-dev/moq#7157](https://github.com/moq-dev/moq/pull/7157)).
- `js/publish/src/element.ts:616-618`: `source === "camera"` constructs both `Source.Camera` and `Source.Microphone`, so an audio-only page using `source="camera" visible="never" idle="hold"` still prompts for a camera.
- `js/publish/src/announce.ts:34-51,67-82`: `Announce.run` gates `audio` on `audioEnabled` (`enabled && !muted`) and `gate()` only latches `source === "camera"` across gaps, so a muted audio-only source never announces in default `announce="source"` mode and would lose its announcement on mute/capture gaps.
- `js/publish/src/audio/encoder.ts:396-401,858-890`: `Audio.Encoder` runs with `enabled: this.#enabled` and `muted: this.controls.audio.muted`; while captured and muted, it resolves its config, lists the audio rendition in the catalog (`settled` becomes `true`), and transmits no audio frames (push-to-talk contract).
- `js/publish/src/ui/components/center.ts:7-11` defines the source picker options (`camera`, `screen`, `file`), `js/publish/src/ui/components/source-tab.ts:88` gates the Devices section on `source === "camera"`, and `js/publish/src/ui/components/status-badge.ts:56-57` already inspects `publish.sources.audio instanceof Microphone` independently of `Camera`.
- `doc/lib/js/publish.md:31-35` and `js/publish/README.md:72-78` document `source`, `muted`, `visible`, `idle`, and `announce`.

Implementation guidance:
- **Element source (`js/publish/src/element.ts`)**:
  - Extend `SourceType` to `"camera" | "microphone" | "screen" | "file"` and accept `"microphone"` in `parseSource` (updating its invalid-attribute error message).
  - Add a `source === "microphone"` branch in `#runSource` that creates only `new Source.Microphone({ enabled: this.#audioCapture, device: { enabled: this.#enabled } })`, sets `this.#sources.audio` and wires `this.#audioSource`, leaves `this.#sources.video` and `this.#videoSource` `undefined` and `#orientation` at `0`, and closes the microphone on cleanup. Never construct or prompt `Source.Camera` regardless of `visible` or `idle`.
  - Keep existing `muted` and `idle` semantics unchanged: `idle="hold"` + `muted="true"` holds the microphone open (`#audioCapture = true`) so `audio.capture.out.root` / `audio.out.root` stays live while `Audio.Encoder` sends no audio; `idle="release"` + `muted="true"` closes the microphone (`#audioCapture = false`) until unmuted.
- **Announce gating (`js/publish/src/announce.ts`, `js/publish/src/element.ts`)**:
  - Update `Announce.run` and `gate()` so `source="microphone"` announces cleanly in default `announce="source"` mode without relying on `announce="always"` (which [js-drop-niche-and-dead-knobs](/quest/0.23/js-drop-niche-and-dead-knobs.md) removes in `0.23`):
    - Treat `"microphone"` as a latching device source alongside `"camera"` so once announced it stays announced across mute, `idle="release"`, device-swap, and retry gaps while `source="microphone"` stays selected and connected.
    - For `"microphone"`, allow initial announcement while `muted="true"` once audio is captured (`props.audio.source !== undefined`, e.g. under `idle="hold"`) and `audio.settled` resolves, since `Audio.Encoder` already publishes its catalog rendition and holds listeners silently while muted. Under `idle="release"` + `muted="true"`, no microphone is captured yet, so wait until capture opens and settles before announcing.
    - Keep `startupError` scoped to `source === "camera"`.
- **UI (`js/publish/src/ui/`)**:
  - Leave the `<moq-publish-ui>` source picker (`js/publish/src/ui/components/center.ts` `OPTIONS`) unchanged (no Microphone picker button).
  - Allow `js/publish/src/ui/components/source-tab.ts:88` to render the Microphone device dropdown when `source === "microphone"` (since `publish.sources.audio` is a `Source.Microphone` and `publish.sources.video` is `undefined`).
- **Docs & API snapshot**:
  - Update `js/publish/api/element.api.md`, `js/publish/README.md`, and `doc/lib/js/publish.md` for `source="microphone"`.
  - Mark the implementation PR with `!` and note the widened `SourceType` union under `## Impact` for `MIGRATE.md` (widening an output union on `MoqPublish.source` and `controls.source` can break exhaustive switches and is classified as breaking by `sh/api-diff/breaks.awk`).
- **Verification**:
  - Extend `js/publish/src/announce.test.ts` and `js/publish/src/flow.test.ts` (BFS over `SourceType` including `"microphone"`) to verify default `announce="source"` behavior for `"microphone"` while muted + held, muted + released, across mute/device-swap gaps, and across source switches.
  - Add unit tests in `js/publish/src/element.test.ts` verifying `source="microphone"` parsing/reflection, zero camera instantiation even with `visible="always"` and `idle="hold"`, live audio capture under `idle="hold"` + `muted="true"`, and release under `idle="release"` + `muted="true"`.

Public API: breaking widening of `SourceType` (`"camera" | "microphone" | "screen" | "file"`) in `@moq/publish/element` (`<moq-publish source="microphone">`, returned by `MoqPublish.source` and held by `controls.source`). Wire: none.

## Related

- [Drop niche and dead knobs from @moq/publish and @moq/qmux](/quest/0.23/js-drop-niche-and-dead-knobs.md) - removes `announce="always"` in `0.23`, so `source="microphone"` must announce cleanly in default mode

## Closes

- [#13047](https://github.com/moq-dev/moq/issues/13047)
