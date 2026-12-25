---
title: moq-cli
description: All-in-one CLI media router for publishing, playing, converting, transcoding, archiving, and gateways
---

# moq-cli

`moq` connects to a relay (or hosts sessions directly with `--listen`) to ingest media, export to files or gateways, play natively, transcode, archive, inspect relays, and manage auth tokens. Install via `curl -fsSL https://moq.sh | sh` or a package manager; see [Install](/setup/install).

## What it does

| Command | Purpose |
| --- | --- |
| `import <ts\|fmp4\|mp4\|flv\|h264>` | Pipe containers or elementary streams from stdin (e.g., FFmpeg) into MoQ. |
| `import capture` | Capture camera, display, window, or app + microphone and encode natively (`capture` feature). |
| `import raw` | Pace raw Y4M video and/or 48 kHz WAV audio files into the native encoders in real time. |
| `import <rtmp\|srt\|webrtc\|hls\|rtsp>` | Bridge legacy push/pull protocols and IP cameras into MoQ. |
| `import archive <url>` | Serve a recorded archive from S3/GCS/Azure/disk as a broadcast. |
| `export <fmp4\|mkv\|ts\|flv\|h264\|h265>` | Write a broadcast to stdout. |
| `export mp4 --output <file>` | Crash-safe hybrid MP4 recording (finalizes cleanly on exit; repair crashes with `moq repair mp4`). |
| `export <hls\|rtmp\|srt\|webrtc\|archive>` | Serve HLS/DASH, push/serve RTMP/SRT/WebRTC, or record to object storage. |
| `play` | Decode and play with audio in a native window or terminal, or into Y4M and WAV files. |
| `transcode` | Publish an on-demand ABR rendition ladder beside a broadcast. |
| `announced [prefix]` / `fetch <track>` | [Inspect](/bin/inspect) live broadcasts, catalogs, and groups. |
| `auth` | Generate keys, sign/verify JWTs, run `moq auth serve`, and manage relay sessions. |
| `devices` | List available cameras, displays, windows, and audio sources. |

## Grammar

```text
moq <MoQ connection/listen flags> <verb> [options]
```

The MoQ side comes first (`--connect <url>`, `--connect-token <jwt>`, `--broadcast <name>`, or `--listen`). Run `moq <verb> --help` for every flag. With `--listen`, `--listen-timeout` (default `30s`, `none` disables) bounds handshakes, admission, and stalled connections to the certificate endpoint, `--drain-timeout` (default `10s`, `0s` closes immediately) controls GOAWAY shutdown drain, and encoders follow the lowest send estimate among the sessions they publish to so they back off for the most congested subscriber. The startup log has a `listening` line with the bound address for MoQ, then one with `kind="http"` for the certificate endpoint (`/certificate.sha256`); port 0 picks a different port for each.

```bash
# Publish a file via FFmpeg (no re-encoding)
ffmpeg -re -i video.mp4 -c copy -f mpegts -pes_payload_size 0 -muxdelay 0 - | \
    moq --connect https://relay.example.com/anon --broadcast my-stream.hang import ts

# Play it back via FFplay
moq --connect https://relay.example.com/anon --broadcast my-stream.hang export ts | ffplay -

# With an auth token
moq --connect https://relay.example.com/rooms/1 --connect-token "$TOKEN" --broadcast alice.hang import ts
```

## Import

- **Stdin formats (`ts`, `fmp4`, `mp4`, `flv`, `h264`)**: preserve source timestamps and publish as fast as stdin delivers (use `ffmpeg -re` for real-time file playback). Raw `h264` carries no timestamps, so its frames are stamped as they arrive. The wrong container fails at once, naming the `import` format to use instead. Use `import fmp4 --cmaf` to preserve CMAF fragments verbatim. For regular MP4 files with `moov` at the end (>64 MiB), move `moov` first with `ffmpeg -i in.mp4 -c copy -movflags +faststart out.mp4`. See [MPEG-TS](/bin/ts) for TS specifics.
- **RTSP (`import rtsp`)**: pulls H.264/H.265 + AAC from IP cameras over outbound RTSP without re-encoding and reconnects automatically on drops. See [IP camera dashboards](/concept/use-case/cameras).
- **Gateway memory**: each publisher a gateway takes (RTMP, SRT, RTSP, WebRTC, or HLS) holds at most 256 MiB, plus the frame being written, across the newest groups of its tracks. Past that it loses its own cached frames, never another publisher's, and keeps publishing.

```bash
moq --connect https://relay.example.com/anon --broadcast camera.hang \
    import rtsp --connect rtsp://admin:secret@192.168.1.64/stream1
```

## Export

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

## Play

Requires the `play` Cargo feature. H.264 falls back to a built-in software decoder without hardware; H.265 and AV1 need hardware, and VP8/VP9 the `vpx` feature:

```bash
moq --connect https://relay.example.com/anon --broadcast my-stream.hang play
moq ... play --delay 500ms                     # fixed playout buffer instead of auto
moq ... play --lookahead 30s                   # play faster-than-real-time bursts (e.g. TTS) from the start
moq ... play --render terminal --audio off     # --render <window|terminal|kitty|halfblock>
moq ... play --video off --metrics play.ndjson # audio only, logging speaker metrics every 250ms
```

`--delay` defaults to `auto` (adaptive [audio jitter](/concept/audio-jitter) buffer); `--stretch` defaults to `200ms` (set `0` to disable time-stretching); `--lookahead` defaults to `0`; keep it there for live streams, and see [Buffered playback](/lib/js/watch#buffered-playback) for what a burst needs to play from its start. `moq play` follows announcements and publisher restarts automatically. Press `q`, `Esc`, or `Ctrl-C` to quit.

Every default build can also play headless into files, with no `play` feature or device:

```bash
moq ... play --output-video out.y4m --output-audio out.wav --metrics play.ndjson
moq ... play --output-audio out.wav --output-audio-channels mono    # stereo by default
```

Files are written at playout pace. A medium without a file is not played. `--metrics` logs a `frame` line per picture with its presentation time and decoded size, plus a final `manifest` of the renditions switched to, their codecs and decoders, the transport used, and the peer's `peer_implementation` when it names one, enough to measure glass-to-glass latency and lip sync. Every time is in microseconds: `wall` and `start` are Unix time, to compare across hosts, and `at` counts from the manifest's `start` on a monotonic clock, to measure pacing. The manifest's `audio` also totals what playout gave up: `underruns` that ran out of audio, `skips` that dropped `trimmed` of it, and how much `accelerated` playback removed to catch up. Silence filling a hole in the media can count in the last two.

Playback switches renditions with bandwidth, but a Y4M file holds one size: the largest rendition the catalog lists at the first picture that bandwidth may switch to (the selection flags and catalog `preference` narrow it), including one the publisher has disabled for now. Pictures of any other size are stretched to it, even from another aspect ratio, so compare a `frame` line's `width` and `height` with the Y4M header to tell a native picture from a scaled one. Capture one rendition alone with `--video-name`.

Playback ends once the broadcast's media ends. If a track is cut short, the files keep what was decoded and `moq play` exits with an error. A publisher that drops without finishing may come back, so `moq play` keeps waiting for it.

## Capture

Capturing devices requires the `capture` Cargo feature (plus `pipewire` on Linux for portal screen/window and per-app audio capture). Uses hardware encoders automatically (add `openh264` or `kodecs-h264-encode` for software H.264 encoding), encoding Opus audio on demand by default (`--audio <on|demand|off>`) and video continuously (`--video <on|demand|off>`):

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang import capture
moq ... import capture --display --system-audio
moq ... import capture --camera 0 --width 1280 --height 720 --fps 30 --bitrate 3000000 --codec h265
moq ... import capture --video demand --rendition sd=0.25 --no-thumbnail
```

Run `moq devices` to list camera, display, window, and app-audio IDs. Repeat `--rendition NAME=SCALE` for simulcast rungs encoded only when watched; `--bitrate`, `--audio-bitrate`, `--hardware`, and `--software` control encoding.

## Raw files

Every default build can pace raw Y4M video and/or WAV audio files into the native encoders without devices; video encoding requires an available hardware encoder or a build with `openh264` or `kodecs-h264-encode`:

```bash
moq ... import raw --video-file in.y4m --audio-file in.wav
moq ... import raw --video-file in.y4m --loop    # publish a clip forever
moq ... import raw --video-file in.y4m --demand  # wait for a subscriber before pacing
```

Y4M must be progressive 8-bit 4:2:0 at an even size, and WAV 48 kHz 16-bit PCM or 32-bit float, mono or stereo. `--audio-kind voice` tunes the audio for speech and sends nothing through its silences; the default `music` codes the whole file. Supports the same `--bitrate`, `--audio-bitrate`, `--codec`, `--rendition`, `--hardware`, and `--software` flags as `import capture`. Unlike a capture, where scaled renditions encode only while watched, every `--rendition` encodes from the start while the connection can fund it, so late viewers can fetch the recent past. With `--demand`, each one encodes only while watched.

## Transcode

Requires the `transcode` Cargo feature. Publishes `<broadcast>/transcode.hang`, which references the source renditions and adds rungs that are encoded only while someone subscribes:

```bash
moq --connect https://relay.example.com/anon --broadcast cam.hang transcode
moq ... transcode --rung 720:2500000 --rung 360:600000 --encoder nvenc --decoder nvdec
moq ... transcode --rung size=720,bitrate=1500000,codec=av1 --rung 360:600000

# HEVC 1080p60 for players that only decode H.264, plus 720p30
moq ... transcode --codec-fallback --rung size=1080,bitrate=8000000,codec=h264 \
    --rung size=720,bitrate=2500000,codec=h264,fps=30

# 1080i with AC-3 to progressive 720p, with AAC and Opus
moq ... transcode --rung 720:2500000 --audio-rung codec=aac --audio-rung codec=opus

# Audio only: no video decoder or encoder is opened
moq ... transcode --no-video-rungs --audio-rung codec=opus,bitrate=32000,layout=mono
```

**Video rungs** (`--rung size:bitrate`, or `size=,bitrate=` with optional `codec=` and `fps=`):

- `size` is the short side, preserving portrait or landscape. Rungs never upscale.
- `codec` is `h264` (the default), `h265` or `av1`. A rung the host can't encode is left out. AV1 encoding, here and in `import capture --codec av1`, needs a Linux VA-API GPU that supports it.
- `--codec-fallback` keeps rungs in a codec other than the source's at any size up to the source's and any bitrate, ranked below the source. Without it, a rung must undercut the source's bitrate when that is known, and a rung at the source's own size is offered only if it does or if it deinterlaces.
- `fps` caps the frame rate by dividing it evenly (60 to 30, 50 to 25). The rung is left out while the source catalog declares no frame rate. Over MPEG-TS, H.264 and H.265 declare one only with their fixed-rate flag set (`hrd=1` in x265), and interlaced H.264 never does. RTMP can also declare one in its metadata.

**Audio rungs** (`--audio-rung codec=opus|aac`, optional `bitrate=` and `layout=mono|stereo`) decode AAC, Opus, AC-3 and E-AC-3 without FFmpeg. Audio wider than stereo is downmixed. A source already in the requested codec serves the target itself, unless it misses the requested layout or bitrate. HLS on Safari and RTMP need `codec=aac`, WebRTC needs `codec=opus`, and none is added by default.

**Deinterlacing** (`--deinterlace auto|off|always`) runs once before scaling and keeps one frame per source frame, so 1080i at 60 fields per second becomes 30 fps without an `fps` cap. Use `always` for combed video marked progressive. On Linux, interlaced H.264 needs NVDEC.

Use `--encoder-sessions N` to cap concurrent encoder sessions on shared GPUs.

To serve the result from a gateway, name the transcoded broadcast. Its references to the source play as long as the session can read the source too:

```bash
moq ... --broadcast cam.hang/transcode.hang export hls --hls-listen 0.0.0.0:8080
# http://localhost:8080/cam.hang/transcode.hang/master.m3u8
```

## Announced

```bash
moq --connect https://relay.example.com/anon announced [prefix] [--json]
```

Follows live announcements over MoQ (updates in place on a TTY; emits `+ path` / `- path` or JSON lines when piped). See [Inspect a relay](/bin/inspect).

## Fetch

```bash
moq --connect https://relay.example.com/anon --broadcast my-stream.hang fetch catalog.json | jq
moq ... fetch video/hd --group 42000 --json
```

Writes one group (latest by default, or `--group <start>`) to stdout.

## Archive

Record broadcasts to `file://`, `s3://`, `gs://`, or `az://` (credentials from `AWS_*`, `GOOGLE_*`, `AZURE_*` env vars) and replay them later as ordinary broadcasts. Requires `moq-lite-07` (the default) for track discovery. See [Archives](/concept/archives).

```bash
# Record everything under `event` (optional DVR pruning with --retention 1h and --retention-grace 30s)
moq --connect https://relay.example.com/anon --broadcast event export archive s3://recordings

# Serve one recorded stream under a new broadcast name (follows live recordings every --refresh, default 1s)
moq --connect https://relay.example.com/anon --broadcast event-replay.hang \
    import archive s3://recordings/event/@<token>
```

Each publisher run records under `<broadcast>/@<token>`, with uppercase letters in `<broadcast>` percent-encoded. Its replay URL is logged at start: pass that to `import archive`.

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

`moq` accepts the same `--cluster-*` flags as `moq-relay`, including `--cluster-lan` for zero-config mDNS meshing on a local network:

```bash
moq --cluster-lan --cluster-lan-secret /etc/moq/cluster.key import capture
```

## Auth

```bash
moq auth generate --algorithm ES384 --out private.jwk --public public.jwk
moq auth public --key private.jwk --out public.jwk
moq auth sign --key private.jwk --root rooms/123 --publish alice.hang --subscribe '' > alice.jwt
moq auth verify --key public.jwk --in alice.jwt
moq auth serve --listen 127.0.0.1:4440 --key-dir keys/ --public-subscribe anon
moq auth sessions --internal-url http://127.0.0.1:9101
moq auth revalidate --internal-url http://127.0.0.1:9101 --prefix demo
```

See [Authentication](/bin/relay/auth).

On `moq-lite-07` (the default), an explicit `import` or `transcode` publish outside the session grant exits non-zero and names the broadcast. Optional viewer feedback from `play --echo` or `export --echo` logs a warning and keeps the operation running when its feedback publish is uncovered.

## Retention and latency

- **`import --max-age`** (default `30s`): how long superseded groups stay fetchable for late joiners and HLS. Above `30s`, the publisher also caches them that long, memory permitting. Does not add playback latency.
- **`import --linger`** (default `30s`): keeps a cleanly finished broadcast announced after EOF so late subscribers can drain the tail (`0s` closes immediately; Ctrl-C ends cleanly without lingering). A gateway lingers after a clean end such as an RTMP unpublish, SRT end, or WHIP `DELETE`; a dropped connection closes the broadcast at once. `import rtsp`, `import archive`, `import capture`, and `import raw --loop` take no linger.
- **`export <fmp4|mp4|h264|h265> --max-delay`** (unset by default): joins live and skips groups that fall further behind than this, such as `500ms`. Without it, the export reads from the start: a whole recording, or a live broadcast from the oldest group still held, skipping only groups older than the publisher's `import --max-age`. It writes every track the catalog listed along the way, each up to where the catalog removed or replaced it. An `fmp4` header names every track up front, so an `fmp4` export of a live broadcast fails if the publisher adds one later; `mp4` records it too.
- **`export <ts|flv|mkv|rtmp> --delay`** (default `1s` for `ts`, past the largest `delay + jitter` the source catalog declares; `500ms` for `rtmp`; unset for `mkv`/`flv`): joins live and releases frames this far behind source time, in decode order; `--delay 0s` emits immediately without deadline drops. Without it, `mkv` and `flv` read the latest catalog's tracks from the start, as fast as the media arrives, with audio and video interleaved in decode order. A `ts`/`flv`/`mkv` export fails if a track's frames all miss the delay, so set it above the source's `delay + jitter`: for HLS segments, a segment's duration plus `500ms`.
- **`export ts --follow <duration>` / `--stitch`**: waits up to `--follow` for a returning publisher, and with `--stitch` transitions onto a replacement publisher identity as a marked MPEG-TS program switch. A broadcast nested under one still live, such as a transcode under its source, can take 5 s longer to exit.

## Reports and feedback

Publish per-rendition stats and solicit viewer feedback over MoQ ([Stats](/concept/stats#media-reports)). A `--listen` publisher's `transport.rate` is the lowest send estimate among its viewers' sessions, and the relay connection's when it also dials one with `--connect`; the other transport fields describe only that connection. With `--echo-path`, viewers need publish access under that path. `--echo-path`, `--echo`, and `export echo` are deprecated: 0.23.0 replaces `.echo` broadcasts with feedback over `LISTEN`/`PUBLISH`.

```bash
moq ... --broadcast event import --report --echo-path viewers ts < feed.ts
moq ... --broadcast event export report       # publisher stats as JSON lines
moq ... --broadcast event export health       # graded health verdicts
moq ... --broadcast event export --echo alice ts > out.ts
moq ... --broadcast viewers export echo       # collect viewer feedback
```

## Debugging

Run with `RUST_LOG=debug` to inspect negotiated versions and subscriptions, or use [Inspect a relay](/bin/inspect) to check what is live on the relay.
