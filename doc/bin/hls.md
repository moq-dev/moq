---
title: HLS
description: Serve a MoQ broadcast as HLS, record HLS files, or import a live HLS playlist
---

# HLS

`moq export hls` serves a MoQ broadcast as HLS over HTTP for legacy players, writes HLS recordings to disk, or both. It serves exactly the `--broadcast` you name, not those beneath it. `moq import hls` pulls a live HLS playlist into MoQ.

```bash
# Serve live HLS
#   http://localhost:8089/my-stream.hang/master.m3u8
moq --connect https://relay.example.com/anon --broadcast my-stream.hang export hls --hls-listen '[::]:8089'

# Record HLS to a local directory until the broadcast ends
moq --connect https://relay.example.com/anon --broadcast my-stream.hang export hls --output ./recording

# Import a live HLS playlist into MoQ
moq --connect https://relay.example.com/anon --broadcast my-stream.hang import hls https://example.com/live/master.m3u8
```

Use `--hls-listen` (defaults to `[::]:8089` when `--output` is unset), `--hls-tls-cert`/`--hls-tls-key` (or `--hls-tls-generate`) for HTTPS, `--hls-tls-root` for optional client-cert mTLS, and `--cors-origin` for cross-origin browser playback. Run `moq export hls --help` for all flags.

## How export works

`moq export hls` repackages media tracks into CMAF segments on demand without transcoding (players must support the publisher's codecs):

- **Requires `sync.interval`**: the publisher's catalog must declare its longest GOP (`sync.interval`, set automatically by `moq-mux`, CLI gateways, and `@moq/publish`). An encoder that knows its GOP declares it in the first catalog; an ingest without one measures about the first second, so playlists appear after that. Segments are aligned across every rendition to the smallest multiple of `sync.interval` >= 1 second. If the interval is shorter than a GOP, hls.js drops to a lower rendition when that GOP overruns the grid. Set it to at least the encoder's maximum keyframe interval.
- **On-demand & cache-friendly**: segments stream chunked as parts are produced, overlapping requests share one upstream fetch, and URLs are keyed by stream identity so CDNs in front of `moq export hls` can cache them safely.
- **Window & cache**: `--window` (default `16s`) is the media each live playlist lists. A track whose `--max-age` (`30s` default) can't serve that much lists less, with a warning, so listed segments remain fetchable; for a longer one, raise the publisher's `--max-age` to at least three segment lengths more than `--window`. A live video playlist opens at the first segment the broadcast's audio covers (unless a full window would then list fewer than three), so a new broadcast's first video playlist may wait up to 5 seconds for one. An export that starts after the catalog changed a rendition in place (a resize, or its color) lists only what was published since. A segment that leaves the playlist stays fetchable for its duration plus the playlist's, so a slow player can finish an older playlist, unless `--max-age` expires it first (about 12 seconds after it leaves with the defaults and 2-second segments); for all of it, set `--max-age` to at least twice `--window` plus three segment lengths. The first request for a segment is served from the publisher's cache; the relay's [cache](/bin/relay/config#cache) holds only segments already requested. A window longer than six target durations (each twice the segment length, rounded up to a whole second) lets Low-Latency HLS players that ask for it reload only the recent part of the playlist.
- **Declare a `bitrate`**: `BANDWIDTH` is the rendition's catalog bitrate. Without one it is estimated from the coded size, and never below the peak segment rate already served.
- **Referenced broadcasts**: a catalog may point at tracks in other broadcasts, such as a transcode pointing back at `../source`, or `include` their renditions. Those play under the broadcast you name, without being served over HTTP themselves, as long as they are within the root the `moq` session dialed and it can read them; one it can't reach is left out and logged with its path. If you don't trust the publisher, dial its own root (`--connect https://relay.example.com/<publisher>`), so its catalog can only name its own broadcasts. An included rendition's URLs nest under yours as `<broadcast>/@<token>/include/<hash>/<kind>/<rendition>/@<include-token>/`, where `<hash>` is the first 16 hex digits of the SHA-256 of the include's ID. Included renditions are subscribed to only when a viewer requests them. Up to 16 includes may each be as large as any catalog; more of them share that total evenly, so each of 256 may list 16 renditions, and one over its share is left out and logged.
- **Playlist sizes are limited**: a master playlist lists at most 8 MiB and logs what it leaves out. A media playlist over 64 MiB, such as a days-long recording requested with a long token, answers 400, and any playlist requested with a query over 8,000 bytes answers 414.
- **Low-Latency HLS is opt-in**: live playlists are classic HLS unless you pass `--low-latency`. Then serve over HTTPS with HTTP/2 for Safari, or use hls.js with `lowLatencyMode`. Each part has its own `part/[{generation}.]{tag}.{segment}.{part}.m4s` URL (`{generation}.` is omitted unless an embedder sets a generation) and is cut when requested, so a playlist alone fetches no media. A CDN that shares cached playlists must authorize every request and key by the full query. Keep every GOP within the declared `sync.interval`: after a longer GOP covers a whole segment slot, the next segment's parts are withheld until that segment completes, so low-latency players can stall, and keyframes off the segment grid add delay.
- **A lone frame marks a pause**: from timing alone, a group of one frame with no stated end looks like the marker a publisher writes when it pauses, so audio, `avc1` and `hvc1` leave it unlisted. A publisher that sends one frame per group must state each group's end.
- **Archives**: serve a [broadcast archive](/concept/archives) with no duplicate storage by republishing it via `moq import archive` and pointing `moq export hls` at it. The live playlist covers the last `--window`, at most 256 segments. Add `?start=0` to the master URL to play the whole recording as VOD, or `?start=90&end=120.5` for a range in seconds of media time. The master lists the renditions the recording ended with, so media from before a decoder change that renamed its rendition isn't listed. A finished recording plays past an object its store can't read, as a gap. Once the recording holds the whole range, the master lines its renditions up: one that starts later than the others, because it was added late or its oldest object can't be read, lists gaps up to its first media. hls.js never returns to a rendition once it meets a gap there, unless you set its `errorPenaltyExpireMs` (`10000`, say). One playlist lists up to 131,072 segments (three days at 2 s each); past that, or as many keyframes for video read to list it, the request is refused (400), so ask for shorter ranges. Listing audio, or video whose catalog carries its codec `description` (`avc1`, `hvc1`), downloads no media from the store; other video costs the first frame of each keyframe's group to list, since its resolution can change mid-stream:

```bash
moq --connect https://relay.example.com/anon --broadcast event export archive s3://recordings
moq --connect https://relay.example.com/anon --broadcast event-replay.hang import archive s3://recordings/event/@<token>
moq --connect https://relay.example.com/anon --broadcast event-replay.hang export hls --hls-listen '[::]:8089'
```

## Record

`--output <dir>` writes `master.m3u8`, per-rendition playlists, init segments, and `.m4s` segments into a fresh directory. Combine with `--hls-listen` to serve and record simultaneously. Playlists receive `EXT-X-ENDLIST` only on a clean broadcast finish or publisher replacement.

## Import

`moq import hls` ingests live classic HLS playlists (HTTP(S) URLs or local `.m3u8` paths) with fMP4 segments (H.264, HEVC, AV1, or VP9 video + audio) and follows until `EXT-X-ENDLIST` (VOD playlists that already ended are rejected; LL-HLS parts are not implemented). Pass `--cmaf` to publish fragments as CMAF instead of unwrapping into individual frames.

Embed HLS export/import in Rust with [`moq-hls`](https://docs.rs/moq-hls).
