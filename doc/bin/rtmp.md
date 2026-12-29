---
title: RTMP
description: RTMP and Enhanced RTMP ingest, playback, and restreaming
---

# RTMP

`moq import rtmp` accepts RTMP/E-RTMP pushes (OBS, FFmpeg, hardware encoders) or pulls from an RTMP server; `moq export rtmp` serves RTMP players (VLC, ffplay) or restreams to destinations like Twitch. Supports legacy RTMP (H.264, AAC, MP3) and Enhanced RTMP (HEVC, AV1, VP9, Opus, AC-3, E-AC-3, multitrack).

```bash
# Accept an OBS/FFmpeg push (server: rtmp://host:1935/live, any stream key)
moq --connect https://relay.example.com/anon --broadcast live.hang import rtmp --listen '[::]:1935'

# Pull from a remote RTMP server (URL must be rtmp[s]://host[:port]/<app>/<key>)
moq --connect https://relay.example.com/anon --broadcast live.hang import rtmp --connect 'rtmp://origin.example.com/live/<key>'

# Serve a MoQ broadcast to RTMP players
moq --connect https://relay.example.com/anon --broadcast live.hang export rtmp --listen '[::]:1935'
ffplay rtmp://localhost:1935/live

# Restream to Twitch (supports rtmp:// and rtmps://)
moq --connect https://relay.example.com/anon --broadcast live.hang export rtmp --connect 'rtmp://live.twitch.tv/app/<key>'
```

- **Auth & multi-tenancy**: the CLI listener bridges a single `--broadcast` and is unauthenticated (firewall it). For stream-key auth and multi-tenant routing, embed the [`moq-rtmp`](https://docs.rs/moq-rtmp) Rust crate (which also supports RTMPS listening).
- **Untrusted publishers**: an exported catalog may play tracks from any broadcast within the root the `moq` session dialed that it can read. If you don't trust the publisher, dial its own root (`--connect https://relay.example.com/<publisher>`), so its catalog can only name its own broadcasts.
- **Reconnects**: each push mints a fresh [publisher identity](/concept/moq-lite#publisher-identities), replacing a stale push immediately so viewers restart cleanly.
- **Catalog hints**: an `onMetaData` sent before the first decoder configuration fills the framerate and bitrates the stream itself leaves out of the first catalog, and its `videodatarate` outranks the rate the video stream declares.
- **Latency & selection**: `export rtmp` releases frames in decode order, `--delay` behind the source (`0` sends immediately). By default it is `500ms` past the largest `delay + jitter` the source catalog declares, so sources that arrive in bursts (HLS segments, one fMP4 fragment per GOP) export whole. An export fails if a track's frames all miss an explicit `--delay`. It picks the best compatible enabled rendition (or all enabled renditions for Enhanced RTMP multitrack players).
