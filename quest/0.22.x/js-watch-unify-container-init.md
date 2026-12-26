# [S] Unify container format and CMAF init resolution across @moq/watch probing and decoding

## Goal

Extract one shared internal container-and-description resolver (`js/watch/src/container.ts`) used by all four `@moq/watch` video and audio support-probe and decode paths (`video/{supported,decoder}.ts` and `audio/{supported,decoder}.ts`), collapsing `Video.Decoder`'s duplicated `#runLegacy`/`#runCmaf` methods into one code path and closing the probe-vs-decode drift where a rendition with both `config.description` and a malformed `cmaf` `container.init` passes probing and then fails at decode time. Zero public API or bundle-graph regressions.

Non-goals:

- Changing `@moq/hang/catalog` or `@moq/hang/cmaf` public APIs or container wire formats.
- Eagerly importing `@moq/hang/cmaf`: CMAF must remain dynamically imported (`await import("@moq/hang/cmaf")`) so non-CMAF bundles stay lean.
- Changing Opus rate warnings, Safari `avc3.*` -> `avc1.*` fallback, or audio `decoderDescription` logic.

## Plan

Decided (JS structural simplification audit): ✅ introduce one internal `js/watch/src/container.ts` module exposing `resolveContainer(config, media)` (returning `{ format, description }` or `undefined` / throwing on malformed init) and `resolveDescription(config, media)` (validating CMAF init even when `config.description` is already set) so probe and decode always execute the same container/init logic, and merge `Video.Decoder.#runLegacy` + `#runCmaf` into one `#runTrack` method (rejected: keeping separate probe and decode CMAF/format switches, which already drifted on `config.description` + malformed `container.init`).

### Verified baseline

- Four separate files duplicate `Catalog.containerSupported`, `Catalog.Hex.toBytes(config.description)`, lazy `await import("@moq/hang/cmaf")`, `base64ToBytes(container.init)`, `Cmaf.decodeInitSegment`, and the four-way non-CMAF `Container.{Loc,Raw,Cts,Legacy}.Format` switch:
  - `js/watch/src/video/supported.ts:10-33`
  - `js/watch/src/audio/supported.ts:9-37`
  - `js/watch/src/video/decoder.ts:1138-1192` (which also duplicates `#consume`, `mergeBufferedRanges`, `spread`, `#configure`, and `#pump` across separate `#runLegacy` and `#runCmaf` methods)
  - `js/watch/src/audio/decoder.ts:911-931`
- Both `video/supported.ts:17-29` and `audio/supported.ts:24-36` guard `if (config.description) { ... } else if (config.container.kind === "cmaf") { Cmaf.decodeInitSegment(...) }`. When a catalog supplies both `config.description` and a corrupt `cmaf` `container.init`, probing skips decoding `container.init` and accepts the rendition, after which `video/decoder.ts:1174` / `audio/decoder.ts:917` immediately throws on `Cmaf.decodeInitSegment`.

### Implementation

1. **Create `js/watch/src/container.ts`**:
   - Provide one shared `resolveContainer(config, media, abort?)` returning `{ format: Container.Format; description: Uint8Array | undefined }`:
     - Checks `Catalog.containerSupported(config.container)`.
     - For `container.kind === "cmaf"`, dynamically imports `@moq/hang/cmaf`, checks `abort?.aborted`, decodes `base64ToBytes(container.init)` via `Cmaf.decodeInitSegment`, builds `new Cmaf.Format(init)`, and resolves `description = config.description ? Catalog.Hex.toBytes(config.description) : init.description`.
     - For non-CMAF containers, selects `Container.Loc.Format` (`"video"` for video, `config` for audio), `Raw.Format(config)`, `Cts.Format(config)`, or `Legacy.Format(config)`, with `description = config.description ? Catalog.Hex.toBytes(config.description) : undefined`.
   - Provide a thin probe wrapper `probeDescription(config, media)` (or reuse `resolveContainer` catching malformed CMAF init and warning with the media tag) so `video/supported.ts` and `audio/supported.ts` always validate `container.init` for CMAF tracks even when `config.description` is present.
2. **Collapse duplicated video/audio probe and decode paths**:
   - Update `js/watch/src/video/supported.ts` and `js/watch/src/audio/supported.ts` to call the shared helper, preserving the `avc3.` -> `avc1.` fallback and Opus sample-rate warning.
   - Collapse `Video.Decoder.#runLegacy` and `#runCmaf` (`js/watch/src/video/decoder.ts:1138-1192`) into one unified method calling `resolveContainer`, eliminating the duplicated `#consume`/`buffered`/`spread`/`#configure`/`#pump` wiring.
   - Simplify `Audio.Decoder.#decodeTrack` (`js/watch/src/audio/decoder.ts:911-931`) to call `resolveContainer`.
3. **Verify**:
   - Confirm `sh/api-diff` reports zero public API changes for `@moq/watch`.
   - Add unit tests in `js/watch/src/container.test.ts` (or `supported.test.ts`) proving that a CMAF rendition with both `config.description` and a malformed `container.init` is rejected during `video/supported.ts` and `audio/supported.ts` probing instead of passing probe and crashing decode, and that `@moq/hang/cmaf` remains lazily loaded.
   - Run `just js check`, `just biome`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Lazy-load WebGPU/Player pipelines and add tree-shakeable @moq/watch subpaths](/quest/0.22.x/watch-lazy-subpaths.md) - shares `@moq/watch` lazy-import discipline
