---
title: RTSP
description: Pull IP camera streams over RTSP into MoQ without re-encoding
---

# RTSP

`moq import rtsp` pulls an IP camera's H.264 or H.265 video and AAC audio over RTSP (TCP-interleaved RTP) and publishes it to MoQ without re-encoding. Run it on the camera's LAN so the camera needs no inbound port.

```bash
moq --connect https://relay.example.com/anon --broadcast camera.hang \
    import rtsp --connect rtsp://admin:secret@192.168.1.64/stream1
```

- **Codecs**: H.264 and H.265 video, plus AAC audio. Unsupported audio codecs (such as G.711) log a warning and publish video only.
- **Reconnects**: retries with exponential backoff (1s to 30s) on transient disconnects or RTP timeline jumps, publishing each run under a fresh [publisher identity](/concept/moq-lite#publisher-identities) and fresh catalog once the first keyframe arrives.
- **Retention**: `import rtsp` takes no `--linger` (each run closes immediately on disconnect so the next run replaces it cleanly).
- **On-demand pulling**: `moq import rtsp` pulls continuously so the relay has a live catalog ready. To probe once and release the camera between viewers, or to combine a camera's SD and HD RTSP URLs into one multi-rendition broadcast, embed the [`moq-rtsp`](https://docs.rs/moq-rtsp) Rust crate with `Config::on_demand`.

See [IP camera dashboards](/concept/use-case/cameras) for a multi-camera walkthrough.
