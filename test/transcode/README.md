# Broadcast transcode test

Plays a 28 second clip live into a real ingest, through `moq transcode` and out of a
real gateway, then grades the output with FFmpeg or Chromium.

```bash
just test transcode                 # the three rows without a GPU, as CI runs them
just test transcode ts-ac3          # one row
just test transcode hevc interlaced # the rows that need a GPU
```

| Row | Path | Needs |
| --- | --- | --- |
| `rtmp-whep` | RTMP H.264 + AAC to WHEP Opus, played in Chromium | |
| `whip-hls` | WHIP H.264 + Opus to HLS AAC | |
| `ts-ac3` | MPEG-TS H.264 + AC-3 to Opus and to AAC | |
| `hevc` | MPEG-TS HEVC 1080p60 to H.264 1080p60 and 720p30 | a GPU that decodes H.265 |
| `interlaced` | MPEG-TS H.264 1080i + AC-3 to progressive 720p30 and AAC | an NVIDIA GPU on Linux |

Each clip flashes white and beeps for the first 100 ms of every second.
[`check.py`](check.py) reads the capture with `ffprobe` and `ffmpeg` only, and requires:

- each expected stream once, with its codec, size and frame rate
- at least 8 seconds with no missing frame or audio packet
- sound at most 45 ms ahead of the picture or 125 ms behind it, where ITU-R BT.1359-1 says
  viewers start to notice
- for `interlaced`, no woven fields: the clip's bars only scroll sideways, so rows of a
  progressive picture match. To see the check fail, add `--deinterlace off` to the row.

[`whep-sync.ts`](../interop/clients/js/whep-sync.ts) grades WHEP inside Chromium against the same
limits after 14 seconds. Chromium starts with the sound late and takes ten seconds or so to bring
the picture in line, so until then it allows 246 ms. It plays into Chromium's null audio output,
since a real device's latency delays the sound alone, and runs after the other rows, which would slow it.
