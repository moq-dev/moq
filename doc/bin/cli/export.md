---
title: moq export
description: Write a broadcast to stdout, a file, or a gateway
---

# moq export

Filter renditions on `fmp4`, `mp4`, `mkv`, `flv`, `h264`, and `h265` with `--video-name`, `--audio-name`, `--video-codec`, `--audio-codec`, `--video <on|off>`, and `--audio <on|off>`. Cap fragment/cluster duration on `fmp4`, `mp4`, and `mkv` with `--fragment-duration`. For MPEG-TS, use repeatable `--track` selectors (`video`, `audio`, `teletext`, `scte35`, `pid=...`, `lang=...`, `name=...`) and `--mux-rate` for CBR null-packet padding.

```bash
moq ... export --video off fmp4 > audio.mp4
moq ... export --video-name hd --audio off mkv > hd.mkv
moq ... export ts --track video --track audio:lang=eng --track scte35 > feed.ts
moq ... export mp4 --output recording.mp4
moq ... export fmp4 --max-delay 500ms | ffplay -    # live view, instead of from the start
moq ... export mkv --delay 500ms | ffplay -         # the same, paced by a release buffer
moq repair mp4 recording.mp4
```

`export mp4` writes fragmented MP4 while recording so a crash remains playable, then finalizes a standard MP4 index on Ctrl-C or broadcast end (run `moq repair mp4 <file>` to finalize after a crash). See [MPEG-TS export](/bin/ts#export) for TS options.

`flv` and the RTMP exports carry on when a source changes its codec configuration, such as its resolution: the old track ends, and the rendition that starts after it follows under a new sequence header. A change of codec, such as H.264 to HEVC, ends the export with an error, unless the RTMP peer can't play the new codec: then only that medium ends. Media that ends with nothing after it leaves the rest playing.

## Latency

- **`export <fmp4|mp4|h264|h265> --max-delay`** (unset by default): joins live and skips groups that fall further behind than this, such as `500ms`. Without it, the export reads from the start: a whole recording, or a live broadcast from the oldest group still held, skipping only groups older than the publisher's `import --max-age`. It writes every track the catalog listed along the way, each up to where the catalog removed or replaced it. An `fmp4` header names every track up front, so an `fmp4` export of a live broadcast fails if the publisher adds one later; `mp4` records it too.
- **`export ts --delay`** joins live broadcasts at the live edge and paces output `1s` past the largest catalog `delay + jitter` by default (`1s` for `--passthrough`). A finished recording plays from its first frame at real-time pace, waiting through stalls. `--delay 0s` emits immediately from the same starting point.
- **`export <flv|mkv|rtmp> --delay`** joins live and releases frames this far behind source time (`500ms` for `rtmp`). Without it, `mkv` and `flv` read from the start in decode order as fast as media arrives. `--delay 0s` emits immediately from the live edge.
- For paced live `ts`, `flv` or `mkv`, set an explicit delay above the source's `delay + jitter`. If every frame of a track misses it, export fails.
- **`export ts --follow <duration>` / `--stitch`**: waits up to `--follow` for a returning publisher, and with `--stitch` transitions onto a replacement publisher identity as a marked MPEG-TS program switch. A broadcast nested under one still live, such as a transcode under its source, can take 5 s longer to exit.
