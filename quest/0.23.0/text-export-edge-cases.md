# [M] Fix verified WebVTT and SubRip text-export bugs in moq-mux and moq-hls

## Goal

Fix the six verified text-export bugs in `moq-mux` and `moq-hls` left from the WebVTT/SubRip export review ([moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828)): fMP4 `wvtt` `FrameEnd` settlement, MKV open-cluster flush when media ends while text stays live, HLS text horizon-clamp discontinuity/reset, HLS `set_generation`/`restart` `text::Watch` index reset, `Cue::overlaps` empty-span guard + >32,767 ms MKV test, and ending held `utf8` cues on `Cut`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10965](https://github.com/moq-dev/moq/issues/10965)):
- ✅ Scope this quest to the 6 verified real bugs below and close `#10965` once they land, dropping the speculative out-of-order `TextConfig::jitter` watermark rewrite and rendition-swap cue merging (no in-tree producer emits out-of-order text cues; live text-only HLS listing is already tracked in [moq-dev/moq#10852](https://github.com/moq-dev/moq/issues/10852)) (rejected: fixing all 15+ review notes across 5 components; closing without fixing the 6 real bugs).
- ✅ On a `Cut` (dropped group), end any held `utf8` cue at a known media-time boundary strictly after `held.start` (preserving already-delivered cue text without bridging across missing media) and omit the held cue when no strictly-later media timestamp is available (rejected: unconditionally dropping held `utf8` cues even when a later media boundary is known).

Implementation guidance:
1. **fMP4 `wvtt` `FrameEnd` stall (`rs/moq-mux/src/container/fmp4/wvtt.rs:112-129`, `rs/moq-mux/src/container/text/decode.rs:132-140`)**: `Decoder::end(end)` completes a held `utf8` cue without advancing `self.latest`, leaving `Writer::next(false)`'s `settled` stuck at the old frame start until another text frame arrives. Advance `self.latest` on `end()` so completed samples emit immediately.
2. **MKV open-cluster wedge while live text stays open (`rs/moq-mux/src/container/mkv/export.rs:732`)**: End-of-stream flush currently checks `self.tracks.values().all(MkvTrack::finished)`, holding the final open media cluster while a sparse/quiet live text track remains open. Flush the open media cluster once media tracks finish.
3. **HLS text horizon clamp discontinuity (`rs/moq-hls/src/export/rendition/text.rs:280-284`, `rs/moq-hls/src/export/segments.rs:289-314`)**: Clamping `self.next = horizon.saturating_sub(MAX_SEGMENTS)` jumps segment numbers forward without marking `self.broken = true` or clearing `self.live`, while `segments::Producer::push` only clears on backward jumps (`row.segment <= back.segment`). Reset/mark discontinuity on forward horizon clamps.
4. **HLS `set_generation` / `Rendition::restart` `text::Watch` reset (`rs/moq-hls/src/export/rendition.rs:1285-1298`, `text.rs`)**: `restart()` clears `self.live` and bumps `run.epoch`, while `text::Watch` retains its `Index` (decoder, groups, cursor), risking cues spanning the restart leaking into the new generation. Reset `text::Watch`'s `Index` on restart/generation change.
5. **`Cue::overlaps` empty-span guard and >32,767 ms MKV test (`rs/moq-mux/src/container/text/mod.rs:91`, `mkv/export.rs`)**: Guard `from < to` in `Cue::overlaps` so empty spans like `1..1` inside `0..2` return `false`, and extend `reconfigured_zero_duration_keeps_the_frame_behind_a_cue` (currently 500 ms) to test a gap > 32,767 ms (i16 relative timestamp overflow).
6. **Held `utf8` cue across `Cut` (`rs/moq-mux/src/container/text/decode.rs:125-140`, `reader.rs:94`, `mkv/export.rs:335`)**: `Decoder::end(end)` emits a cue only when `end > held.start` (`decode.rs:139`), and when an in-order durationless `utf8` cue is followed directly by a `Cut`, `self.latest` equals `held.start` while `Cut` carries only a local observation instant (not a media timestamp). Clear `Format::Utf8(held)` on `Cut`: if the exporter has a known media-time boundary strictly after `held.start` on the same timeline (such as an available media/segment end), finalize the cue at that boundary; when no strictly-later media timestamp is available, omit/drop the held cue rather than bridging it across missing media, and document that contract clearly.

Add focused regression tests for each of the 6 fixes across `rs/moq-mux` and `rs/moq-hls`. The cited paths and lines are from [moq-dev/moq#10828](https://github.com/moq-dev/moq/pull/10828)'s exporter, which `main` reverted; map each fix onto the re-landed code.

Public API: none. Wire: none.

## Required

- [Re-land WebVTT and SubRip text export](/quest/0.23.0/text-export.md) - restores the fMP4 `wvtt` writer and HLS text rendition these fixes target (reverted from `main`)

## Closes

- [#10965](https://github.com/moq-dev/moq/issues/10965)

## Related

- [moq-dev/moq#10852](https://github.com/moq-dev/moq/issues/10852) - live text-only HLS playlist listing
