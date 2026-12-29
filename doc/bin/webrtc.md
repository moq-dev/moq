---
title: WebRTC
description: WHIP and WHEP gateway between WebRTC and MoQ
---

# WebRTC

`moq import webrtc` and `moq export webrtc` bridge WebRTC clients and MoQ via [WHIP](https://datatracker.ietf.org/doc/html/rfc9725) (publish) and WHEP (play) in either client or server role.

| Command | Role | Flow |
| --- | --- | --- |
| `import webrtc --listen` | WHIP server | Browsers/encoders publish to MoQ |
| `import webrtc --connect <url>` | WHEP client | Pull from a remote WebRTC source |
| `export webrtc --listen` | WHEP server | Serve MoQ to WebRTC players |
| `export webrtc --connect <url>` | WHIP client | Push MoQ to a remote WHIP endpoint |

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang import webrtc --listen '[::]:8080'
moq --connect https://relay.example.com/anon --broadcast cam.hang export webrtc --listen '[::]:8080'
```

Endpoints serve exactly the `--broadcast` you name, at `http://host:8080/<broadcast>`, not those beneath it (put a TLS proxy in front for HTTPS clients; pass `--cors-origin` for cross-origin browsers). Cap concurrent sessions with `--max-sessions` (`MOQ_WEBRTC_MAX_SESSIONS`, answering `503` when full). The listener closes connections past 32 from one address that have not sent a request yet, and all clients of a proxy share its address.

An exported catalog may play tracks from any broadcast within the root the `moq` session dialed that it can read, without serving those over HTTP. If you don't trust the publisher, dial its own root (`--connect https://relay.example.com/<publisher>`), so its catalog can only name its own broadcasts.

- **Codecs**: Opus, H.264, H.265, VP8, VP9, and AV1 in both directions. WHEP plays the best enabled compatible rendition whose broadcast is reachable, falls back when it goes away, and switches up at a keyframe when a better one arrives.
- **Networking**. All sessions share one UDP port (`--udp-bind`, default `[::]:0`). The [ICE-lite](https://datatracker.ietf.org/doc/html/rfc8445#section-2.5) gateway advertises loopback and the host's routed addresses by default, so local Firefox and LAN peers can connect. Use `--udp-bind 127.0.0.1:0` for loopback only (works with Chromium, but Firefox needs a non-loopback address). Behind NAT or on a different interface, repeat `--public-addr <ip:port>` (port `0` reuses the bound port) to advertise addresses your peers can reach.
- **FFmpeg WHIP ingest** (FFmpeg 8+):

```bash
ffmpeg -re -i input.mp4 -c:v libx264 -profile:v baseline -bf 0 -c:a libopus -ar 48000 \
  -f whip http://host:8080/cam.hang
```

- **Reconnects**: each WHIP ingest publishes under a fresh [identity](/concept/moq-lite#publisher-identities); a WHEP export stays pinned to one publisher identity and closes when it leaves so the WebRTC peer can reconnect cleanly.

Embed in Rust with [`moq-webrtc`](https://docs.rs/moq-webrtc).
