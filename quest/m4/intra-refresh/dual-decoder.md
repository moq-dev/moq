# [M] Measure whether a second intra-refresh decoder pays for itself

## Goal

Measure on a real H.264 intra-refresh stream (from [h264-import](/quest/m4/intra-refresh/h264-import.md) against [catalog-warmup](/quest/m4/intra-refresh/catalog-warmup.md)'s one-decoder baseline) whether a temporary one-sweep second decoder on join/skip improves viewer experience enough to justify its CPU, power, and hardware-decoder memory cost, and then either plan its rollout across `@moq/watch`, `moq_video::decode`, and `moq play` or delete this quest.

Non-goals: verifying single-decoder Firefox/Safari WebCodecs support (moved to [browser-compat](/quest/m4/intra-refresh/browser-compat.md)) or shipping dual-decoder changes before measurements justify them.

## Plan

Decided 2026-11-14 (maintainer, pick on [moq-dev/moq#8764](https://github.com/moq-dev/moq/pull/8764)): one decoder ships ([moq-dev/moq#8857](https://github.com/moq-dev/moq/pull/8857) removed the steady-state dual-decoder pair), and two decoders are revisited only with measurements.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ move the mandatory Firefox/Safari single-decoder check into [browser-compat](/quest/m4/intra-refresh/browser-compat.md), promote [h264-import](/quest/m4/intra-refresh/h264-import.md) from `## Related` to `## Required`, and scope this quest strictly as measurement-first (present measured trade-offs for a maintainer go/no-go before implementing across players).

Measure on a real x264 `--intra-refresh` broadcast from [h264-import](/quest/m4/intra-refresh/h264-import.md):
- How long a skip freezes with one decoder against how long stripes show and how often pictures switch sources with a one-sweep second decoder (running only for one sweep after join/skip rather than steady-state).
- CPU, power, and hardware-decoder memory overhead on desktop and mobile hardware decoders.
- Present the measured results to the maintainer to either plan dual-decoder implementation or delete this quest.

Public API: none (measurement-first). Wire: none.

## Hosts

- linux - Chromium and desktop hardware decoders
- macos - Safari and VideoToolbox

## Required

- [Catalog warmup](/quest/m4/intra-refresh/catalog-warmup.md) - the one-decoder players this measures against
- [H.264 import](/quest/m4/intra-refresh/h264-import.md) - publishes the real `warmup` intra-refresh stream needed for end-to-end measurement

## Related

- [Verify Firefox and Safari warmup compatibility](/quest/m4/intra-refresh/browser-compat.md) - single-decoder browser compatibility check split out of this quest
- [Consumer warmup](/quest/m4/intra-refresh/consumer-warmup.md) - the transcoder decodes history so it never encodes stripes
