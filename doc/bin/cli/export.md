---
title: moq export
description: Write a broadcast to stdout, a file, or a gateway
---

# moq export

Filter renditions on `fmp4`, `mp4`, `mkv`, `flv`, `h264`, and `h265` with `--video-name`, `--audio-name`, `--video-codec <h264|h265|vp8|vp9|av1>`, `--audio-codec <aac|opus|pcm>`, `--video <on|off>`, and `--audio <on|off>`. Audio exports include automatically selectable renditions by default. Repeat `--audio-name` to select named audio, including renditions marked opt-in. Pass `--catalog-format <hang|msf>` to override catalog auto-detection, `--metrics <path>` to write an NDJSON session summary, and `--fragment-duration` to cap fragment/cluster duration on `fmp4`, `mp4`, and `mkv`. For MPEG-TS track selection, mux rate, passthrough, and RTP options, see [MPEG-TS export](/bin/ts#export).

```bash
moq ... export --video off fmp4 > audio.mp4
moq ... export --video-name hd --audio off mkv > hd.mkv
moq ... export ts --track video --track audio:lang=eng --track scte35 > feed.ts
moq ... export mp4 --output recording.mp4
moq ... export fmp4 --max-delay 500ms | ffplay -    # live view, instead of from the start
moq ... export mkv --delay 500ms | ffplay -         # the same, paced by a release buffer
moq repair mp4 recording.mp4
moq ... export --text-name captions.en vtt > captions.vtt
moq ... export subrip > captions.srt
```

`export mp4` writes fragmented MP4 while recording so a crash remains playable, then finalizes a standard MP4 index on Ctrl-C or broadcast end (run `moq repair mp4 <file>` to finalize after a crash). See [MPEG-TS export](/bin/ts#export) for TS options.

`flv` and the RTMP exports carry on when a source changes its codec configuration, such as its resolution: the old track ends, and the rendition that starts after it follows under a new sequence header. A change of codec, such as H.264 to HEVC, ends the export with an error, unless the RTMP peer can't play the new codec: then only that medium ends. Media that ends with nothing after it leaves the rest playing.

`vtt` and `subrip` write one text rendition (captions, subtitles, or a transcript) as a WebVTT or SubRip sidecar; `subrip` spells out its name because `srt` is the [SRT transport](/bin/srt). `--text-name` picks the rendition, by default the first the catalog lists in a supported format (`vtt`, `ttml`, `utf8`, or `transcript`). Cues are written in start order, each once every cue starting before it is final, so a transcript writes only its final segments. A `utf8` cue ends at the next one, or where the publisher says its media ends; one still showing when media is lost, or when the track ends, without such an end is dropped.

`mkv` includes every supported text rendition by default. Use `--text-name` to select one. With subtitles the output is Matroska. UTF-8 captions use `S_TEXT/UTF8` and the other formats use `S_TEXT/WEBVTT`.

## Latency

- **`export <fmp4|mp4|h264|h265|vtt|subrip> --max-delay`** (unset by default): joins live and skips groups that fall further behind than this, such as `500ms`. Without it, the export reads from the start: a whole recording, or a live broadcast from the oldest group still held, skipping only groups older than the publisher's `import --max-age`. It writes every track the catalog listed along the way, each up to where the catalog removed or replaced it. An `fmp4` header names every track up front, so an `fmp4` export of a live broadcast fails if the publisher adds one later; `mp4` records it too.
- **`export <ts|flv|mkv|rtmp> --delay`** (default `1s` for `ts` and `500ms` for `rtmp`, each past the largest `delay + jitter` the source catalog declares; unset for `mkv`/`flv`): joins live and releases frames this far behind source time, in decode order; `--delay 0s` emits immediately without deadline drops. Without it, `mkv` and `flv` read the latest catalog's tracks from the start, as fast as the media arrives, with audio and video interleaved in decode order. A `ts`/`flv`/`mkv`/`rtmp` export fails if a track's frames all miss the delay, so set it above the source's `delay + jitter`: for HLS segments, a segment's duration plus `500ms`.
- **`export ts --follow <duration>` / `--stitch`**: waits up to `--follow` for a returning publisher, and with `--stitch` transitions onto a replacement publisher identity as a marked MPEG-TS program switch (see [MPEG-TS](/bin/ts#export)). A broadcast nested under one still live, such as a transcode under its source, can take 5 s longer to exit.
