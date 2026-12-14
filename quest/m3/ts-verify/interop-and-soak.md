# [M] Add libsrt/GStreamer interop, semantic TS soak, and missing TS harness arms

## Goal

Nightly verifies `moq-srt` against real `libsrt` (`srt-live-transmit` / `ffmpeg srt://`) over `moq-shaper`, checks semantic TS exports with an independent demuxer (`GStreamer tsdemux`) alongside FFmpeg/TSDuck, soaks the semantic `import ts -> relay -> export ts` pipeline in `test/steady`, covers the missing end-to-end TS codec/wrap/capture arms in `test/ts/run.sh`, and eliminates `test/ts/` parser duplication and 20x repeated Python unit-test runs.

## Plan

Audit findings in `test/ts/`, `test/steady/`, `.github/workflows/ts.yml`, and `rs/moq-srt/`:
1. **Real `libsrt` interop**: `moq-srt` currently tests only `srt-tokio` against itself on loopback. Add CI tests driving `moq import srt` and `moq export srt` (both semantic and passthrough) against `srt-live-transmit` or `ffmpeg -f mpegts srt://...` through `moq-shaper` bufferbloat, verifying clean delivery, discontinuity recovery, and zero stalls.
2. **Independent demuxer differential check**: `compliance.py` and `schedule.rs` were both authored here; add a GStreamer (`tsdemux` + `decodebin`) validation check in `test/ts/` so an independent MPEG-TS demuxer validates PAT/PMT, PCR, PES, and A/V sync.
3. **Semantic TS steady soak**: `test/steady` currently soaks `--passthrough` only, while semantic mode holds far more per-stream state (`DecodeClock`, `Schedule`, `si::Capture`, `Health`, `Unclaimed`) and grew 50 MB/h in [moq-dev/moq#9539](https://github.com/moq-dev/moq/issues/9539) before `#9579`. Add a semantic TS soak arm (including periodic PMT revisions and SI updates), grading both jemalloc heap slope and default-allocator VmRSS slope.
4. **Missing `test/ts/run.sh` end-to-end arms**: add E2E round-trip coverage for HEVC (H.265), Opus-in-TS, E-AC-3, demuxed real captures (`kyrion_dirtystart.ts` and `kyrion_mpeg2av_ac3.ts`), and crossing a synthetic 33-bit PCR/PTS wrap (~26.5 h). Also fix `test/ts/compliance.py`'s PMT parsing to track PMT revisions rather than grading only the first PMT.
5. **Test harness cleanup**: factor the 10+ duplicated Python 188-byte TS/PCR/PES/CRC parsers across `test/ts/*.py` into one shared `test/ts/tslib.py`, and move the 11 `*.test.py` unit suites out of `just test ts` into `just test ts-controls` so `.github/workflows/ts.yml` runs them once instead of ~20 times per workflow run.

Public API: none. Wire: none.

## Related

- [Add passthrough mode and single-broadcast listener fixes to moq-srt](/quest/0.22.x/srt-passthrough.md) - exercises SRT passthrough against `libsrt`
- [A nightly soak shows a churning relay stops growing](/quest/0.22.0/relay-soak.md) - shares `test/lib/growth.py` slope judge
- [Prune and consolidate rs/moq-mux and test/ts suites](/quest/0.22.x/prune-tests-moq-mux-ts.md) - complementary test cleanup
