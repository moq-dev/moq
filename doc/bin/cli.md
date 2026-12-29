---
title: moq-cli
description: All-in-one CLI media router for publishing, playing, converting, transcoding, archiving, and gateways
---

# moq-cli

`moq` connects to a relay (or hosts sessions directly with `--listen`) to ingest media, export to files or gateways, play natively, transcode, archive, inspect relays, and manage auth tokens. Install via `curl -fsSL https://moq.sh | sh` or a package manager; see [Install](/setup/install).

## What it does

| Command | Purpose |
| --- | --- |
| <a id="import"></a><a id="raw-files"></a>[`import`](/bin/cli/import) | Publish containers or elementary streams from stdin (e.g., FFmpeg), raw Y4M and WAV files, an RTSP camera, or a generated test pattern. |
| <a id="capture"></a>[`import capture`, `devices`](/bin/cli/capture) | Capture a camera, display, window, or app with its audio and encode natively (`capture` feature). |
| <a id="export"></a><a id="retention-and-latency"></a>[`export`, `repair mp4`](/bin/cli/export) | Write a broadcast to stdout as fMP4, MKV, TS, FLV, H.264, or H.265, to a crash-safe MP4 recording, or its text as WebVTT or SubRip. |
| `import` and `export` for [RTMP](/bin/rtmp), [SRT](/bin/srt), [RTSP](/bin/rtsp) (`import` only), [WebRTC](/bin/webrtc), and [HLS](/bin/hls) | Bridge legacy push and pull protocols into and out of MoQ. |
| <a id="play"></a>[`play`](/bin/cli/play) | Play in a terminal, into Y4M and WAV files, or in a native window with sound (`play` feature). |
| <a id="transcode"></a>[`transcode`](/bin/cli/transcode) | Publish an on-demand ABR rendition ladder beside a broadcast. |
| <a id="archive"></a>[`export archive`, `import archive`](/bin/cli/archive) | Record broadcasts to S3, GCS, Azure, or disk, and serve the recordings. |
| <a id="announced"></a><a id="fetch"></a>[`announced`, `fetch`](/bin/inspect) | Inspect live broadcasts, catalogs, and groups. |
| <a id="reports-and-feedback"></a>[`export report`, `export health`, `export echo`](/bin/cli/reports) | Publish per-rendition stats and collect viewer feedback. |
| <a id="auth"></a>[`auth`](/bin/cli/auth) | Generate keys, sign and verify JWTs, run `moq auth serve`, and manage relay sessions. |
| `completion` | Print or install shell completion scripts (`bash`, `elvish`, `fish`, `nu`, `powershell`, `zsh`). |

## Grammar

```text
moq <MoQ connection/listen flags> <verb> [options]
```

The MoQ side comes first (`--connect <url>`, `--connect-token <jwt>`, `--broadcast <name>`, or `--listen`). Run `moq <verb> --help` for every flag. A bare boolean flag such as `--listen-tcp-tls` turns it on, and `=false` turns one off, as in `--quic-gso=false`.

`--listen` serves QUIC on UDP and WebSocket fallback on TCP (and requires `--auth-url` or `--auth-public`). Add `--listen-tcp-bind` or `--listen-unix-bind` for QMux over TCP or Unix sockets. With `--listen-tls-cert` and `--listen-tls-key`, clients use HTTPS and `wss://`. With `--listen-tls-generate`, clients can fetch `/certificate.sha256` over HTTP to pin the QUIC certificate or connect over `ws://`. Port 0 allocates each port independently. Look for the MoQ address in the first `listening` line and the web address under `kind="http"` or `kind="https"`.

`import`, `export`, and `play` all accept `--metrics <path>` to write a shared versioned NDJSON session summary (see [`moq play`](/bin/cli/play) for the schema).

`--listen-timeout` (default `30s`, `none` disables) bounds handshakes, admission, and stalled HTTP connections. `--drain-timeout` (default `10s`, `0s` closes immediately) controls GOAWAY shutdown drain. Encoders follow the best connection among the viewers reading their media, so a slow viewer affects only itself and the bitrate drops once every viewer is slow. With `--connect` too, they follow the relay connection instead while anyone watches through the relay.

```bash
# Publish a file via FFmpeg (no re-encoding)
ffmpeg -re -i video.mp4 -c copy -f mpegts -pes_payload_size 0 -muxdelay 0 - | \
    moq --connect https://relay.example.com/anon --broadcast my-stream.hang import ts

# Play it back via FFplay
moq --connect https://relay.example.com/anon --broadcast my-stream.hang export ts | ffplay -

# With an auth token
moq --connect https://relay.example.com/rooms/1 --connect-token "$TOKEN" --broadcast alice.hang import ts
```

## Multiple stages

Separate stages with `--` to share one relay connection and in-process origin:

```bash
moq --connect https://relay.example.com/anon \
    import --broadcast event.hang srt --listen 0.0.0.0:9000 \
    -- export --broadcast event.hang hls --hls-listen 0.0.0.0:8080 \
    -- export --broadcast event.hang archive file:///recordings
```

## Publisher runs

Each run of `moq` mints a fresh random [publisher identity](/concept/moq-lite#publisher-identities) and keeps it across relay reconnects. Restarting the process publishes a new identity so viewers switch cleanly. So does each new ingest session of a gateway, such as an RTSP redial or a returning RTMP publisher: `export ts` needs `--stitch` as well as `--follow` to carry on across one. See [Redundant ingest](/setup/redundancy) for multi-publisher setups.

## Cluster

`moq` accepts the same `--cluster-*` flags as `moq-relay`, including `--cluster-lan` for zero-config mDNS meshing on a local network (keep `--cluster-lan-secret` for relays only; see [LAN discovery](/bin/relay/cluster#lan-discovery)):

```bash
moq --cluster-lan import capture
```

## Debugging

Run with `RUST_LOG=debug` to inspect negotiated versions and subscriptions, or use [Inspect a relay](/bin/inspect) to check what is live on the relay.
