---
title: RTMP
description: RTMP and enhanced RTMP ingest and playback
---

# RTMP

`moq import rtmp` accepts pushes from OBS, FFmpeg, and hardware encoders;
`moq export rtmp` serves plays to VLC, ffplay, and mpv, or pushes to a remote
RTMP server such as Twitch. Both legacy RTMP (H.264, AAC, MP3) and enhanced
RTMP (HEVC, AV1, VP9, Opus, AC-3, E-AC-3, multitrack) work in each direction.

```bash
# Accept an OBS push and publish it to a relay.
# In OBS: server rtmp://host:1935/live, any stream key.
moq --rtmp-connect https://relay.example.com/anon --broadcast live.hang import rtmp --rtmp-listen '[::]:1935'

# Serve the broadcast to RTMP players
moq --connect https://relay.example.com/anon --broadcast live.hang export rtmp --rtmp-listen '[::]:1935'
ffplay rtmp://localhost:1935/live

# Restream to Twitch
moq --connect https://relay.example.com/anon --broadcast live.hang export rtmp --rtmp-connect 'rtmp://live.twitch.tv/app/<key>'
```

A listener bridges exactly one `--broadcast` and ignores the RTMP app and
stream key, so multi-tenant routing by key belongs in your own program using
the [`moq-rtmp`](https://docs.rs/moq-rtmp) library, which hands you each
publish or play request to accept, map to a path, or reject. The CLI listener
is unauthenticated; firewall it.

Each push or pull is its own broadcast, under a fresh
[identity](/concept/moq-lite#publisher-identities): an encoder that reconnects while
its stale connection is still open replaces it at once. Viewers see the
broadcast restart and their next subscribe reaches the new push, while what
they already read from the stale push stays until they drop it or it closes. Import publishes the encoder's own timestamps
and anchors the catalog clock on the first frame, so it names the wall time the
push arrived. A group starting before the previous group's start, such as an
encoder restarting its timestamps mid-push, ends that push with an error.
Each RTMP connection carries one publish or play; start a new connection to
start another. Handshakes have a five-second budget, requests have fifteen
seconds, and an ingest with no audio or video packets for thirty seconds ends.

Egress uses `--delay` (default 500 ms) for both the FLV release delay and
the stalled-group budget. Frames go out in decode order; a late video frame
is dropped and video resumes at the next keyframe. Zero releases available
frames immediately without deadline drops.

Disabled renditions (catalog `enabled: false`) are skipped. A player that
advertises enhanced-RTMP multitrack receives every enabled rendition.
Any other player receives one video rendition, the largest picture (then
highest bitrate) in a codec it advertised, and one audio rendition, the highest
bitrate (then sample rate, then channels) in a codec it advertised. A push
carries the best of each.

Implemented in pure Rust (no librtmp). `--rtmp-connect` dials `rtmp://` or
`rtmps://` (port 443 by default, trusting the system's root certificates), and
advertises a `tcUrl` of the URL's scheme, host, port, and app, never the stream
key. `--rtmp-listen` speaks plaintext `rtmp://` only; the library adds RTMPS on the
same port when the embedder supplies a TLS config, and can refuse plaintext
there. FLAC enhanced-audio payloads are dropped because the FLV import does not
map them. MP3 works in both legacy and enhanced audio tags.
