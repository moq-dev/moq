---
title: Upgrade
description: Rollout order for breaking releases and links to every package's MIGRATE.md
---

# Upgrade

Every published package maintains a `MIGRATE.md` detailing API and CLI changes per release (newest first). Renamed CLI flags, config keys, and unknown `MOQ_*` environment variables fail loudly at startup naming their replacement.

## Migration guides

- **Binaries:** [moq-relay](https://github.com/moq-dev/moq/blob/main/rs/moq-relay/MIGRATE.md), [moq-cli (`moq`)](https://github.com/moq-dev/moq/blob/main/rs/moq-cli/MIGRATE.md), [moq-gst](https://github.com/moq-dev/moq/blob/main/rs/moq-gst/MIGRATE.md), [obs-moq](https://github.com/moq-dev/obs/blob/main/plugin/MIGRATE.md)
- **Bindings:** [moq-ffi](https://github.com/moq-dev/moq/blob/main/rs/moq-ffi/MIGRATE.md), [libmoq (C)](https://github.com/moq-dev/moq/blob/main/rs/libmoq/MIGRATE.md), [Python](https://github.com/moq-dev/moq/blob/main/py/moq-rs/MIGRATE.md), [Go](https://github.com/moq-dev/moq/blob/main/go/wrapper/MIGRATE.md), [Swift](https://github.com/moq-dev/moq/blob/main/swift/MIGRATE.md), [Kotlin](https://github.com/moq-dev/moq/blob/main/kt/moq/MIGRATE.md), [C++](https://github.com/moq-dev/moq/blob/main/cpp/moq/MIGRATE.md)
- **Rust:** [hang](https://github.com/moq-dev/moq/blob/main/rs/hang/MIGRATE.md), [kio](https://github.com/moq-dev/moq/blob/main/rs/kio/MIGRATE.md), [kio-macros](https://github.com/moq-dev/moq/blob/main/rs/kio/macros/MIGRATE.md), [kixel-net](https://github.com/moq-dev/moq/blob/main/rs/kixel-net/MIGRATE.md), [kodecs-nvenc](https://github.com/moq-dev/kodecs/blob/main/kodecs-nvenc/MIGRATE.md), [kodecs-v4l](https://github.com/moq-dev/kodecs/blob/main/kodecs-v4l/MIGRATE.md), [kodecs-vaapi](https://github.com/moq-dev/kodecs/blob/main/kodecs-vaapi/MIGRATE.md), [kuic-sock](https://github.com/moq-dev/moq/blob/main/rs/kuic-sock/MIGRATE.md), [moq-archive](https://github.com/moq-dev/moq/blob/main/rs/moq-archive/MIGRATE.md), [moq-audio](https://github.com/moq-dev/moq/blob/main/rs/moq-audio/MIGRATE.md), [moq-auth](https://github.com/moq-dev/moq/blob/main/rs/moq-auth/MIGRATE.md), [moq-hls](https://github.com/moq-dev/moq/blob/main/rs/moq-hls/MIGRATE.md), [moq-json](https://github.com/moq-dev/moq/blob/main/rs/moq-json/MIGRATE.md), [moq-msf](https://github.com/moq-dev/moq/blob/main/rs/moq-msf/MIGRATE.md), [moq-mux](https://github.com/moq-dev/moq/blob/main/rs/moq-mux/MIGRATE.md), [moq-net](https://github.com/moq-dev/moq/blob/main/rs/moq-net/MIGRATE.md), [moq-rtmp](https://github.com/moq-dev/moq/blob/main/rs/moq-rtmp/MIGRATE.md), [moq-srt](https://github.com/moq-dev/moq/blob/main/rs/moq-srt/MIGRATE.md), [moq-stats](https://github.com/moq-dev/moq/blob/main/rs/moq-stats/MIGRATE.md), [moq-tokio](https://github.com/moq-dev/moq/blob/main/rs/moq-tokio/MIGRATE.md), [moq-transcode](https://github.com/moq-dev/moq/blob/main/rs/moq-transcode/MIGRATE.md), [moq-uring](https://github.com/moq-dev/moq/blob/main/rs/moq-uring/MIGRATE.md), [moq-video](https://github.com/moq-dev/moq/blob/main/rs/moq-video/MIGRATE.md), [moq-webrtc](https://github.com/moq-dev/moq/blob/main/rs/moq-webrtc/MIGRATE.md), [qmux](https://github.com/moq-dev/moq/blob/main/rs/qmux/MIGRATE.md)
- **JavaScript:** [`@moq/auth`](https://github.com/moq-dev/moq/blob/main/js/auth/MIGRATE.md), [`@moq/clock`](https://github.com/moq-dev/moq/blob/main/js/clock/MIGRATE.md), [`@moq/hang`](https://github.com/moq-dev/moq/blob/main/js/hang/MIGRATE.md), [`@moq/json`](https://github.com/moq-dev/moq/blob/main/js/json/MIGRATE.md), [`@moq/msf`](https://github.com/moq-dev/moq/blob/main/js/msf/MIGRATE.md), [`@moq/net`](https://github.com/moq-dev/moq/blob/main/js/net/MIGRATE.md), [`@moq/publish`](https://github.com/moq-dev/moq/blob/main/js/publish/MIGRATE.md), [`@moq/qmux`](https://github.com/moq-dev/moq/blob/main/js/qmux/MIGRATE.md), [`@moq/room`](https://github.com/moq-dev/moq/blob/main/js/room/MIGRATE.md), [`@moq/signals`](https://github.com/moq-dev/moq/blob/main/js/signals/MIGRATE.md), [`@moq/watch`](https://github.com/moq-dev/moq/blob/main/js/watch/MIGRATE.md)

### Corrections to the 0.22 guides

- [moq-tokio](/lib/rs/moq-tokio) always enables `moq-net/async`. It has no `net` or `async` feature of its own.
- [hang](/lib/rs/hang) caps each encoded catalog at 1 MiB and allows 256 includes and 256 renditions in total across video, audio, text, and thumbnails. The `MAX_RENDITIONS` constant is private. Exceeding it still returns `Error::TooManyRenditions`.

## 0.23 rollout checklist

1. **Upgrade `moq-archive` readers before recorders**: 0.23 recorders write object version 3, which stores every group the source skipped so replays answer it as skipped. Readers need `moq-archive` 0.0.30 or `moq` 0.22.5; older ones refuse version 3 objects. If such a reader still serves a prefix, point the 0.23 recorder at a fresh prefix. Upgraded readers still read version 2 objects, including in a prefix that holds both.
2. **Upgrade grant readers to at least 0.22 before deploying 0.23 writers.** Tokens, key scopes and auth server responses now write `foo` and `""` for the subtrees that 0.22 wrote as `foo/**` and `**`. Earlier readers treat bare prefixes as exact paths. Both 0.22 and 0.23 accept either spelling, so existing tokens and keys still work.
3. **Step every relay through 0.22.4 or later before 0.23.** 0.23 no longer recognizes the connection IDs that 0.22.0 through 0.22.3 issued, so a relay restarted from one of those onto 0.23 with `[listen.reset] secret` cannot reset its old connections, and their clients wait out the idle timeout.
4. **Upgrade relays to at least 0.22 before deploying a 0.23 auth server.** Grants no longer write `"peer": true` beside `link`, so an older relay serves a cluster peer as an ordinary client. `moq auth serve` also refuses the attached credentials that older relays send in the query. 0.23 relays still read `peer` from a 0.22 auth server.

## 0.22 rollout checklist

Older `moq-lite` versions still negotiate during a rolling upgrade, except for the items below:

1. **Upgrade auth servers before relays**: relays now report `webtransport`, `tls`, and `embedded` transports and send their `relay` version ([auth contract](/bin/relay/auth#the-contract)). Send [bitrate caps](/bin/relay/auth#bitrate-caps), `exclude_hidden`, or [`upstream` links](/bin/relay/cluster#upstream-links) only to 0.22+ relays.
2. **Audit exact-only path grants before upgrading verifiers**: grants are now path prefixes (no wildcards in config/CLI; replace `foo/**` with `foo` and `**` with `""`). Previously, a bare `foo` matched only `foo`; in 0.22 it matches `foo` and everything beneath it. Isolate any grant that must stay exact before upgrading verifiers.
3. **Update pinned protocol versions**: `moq-lite-07` is now final and default (replace `moq-lite-07-wip`, keeping `moq-lite-06` in pinned lists while rolling). Dropped `moq-transport` drafts 14–17, 19, and 21 (move pinned peers to 18, 20, 22, or `moq-lite`). WebSocket upgrades require a `qmux-NN` subprotocol.
4. **Upgrade `moq-transport` publishers and subscribers together with their relays**: 0.3.24 and 0.22 negotiate the same drafts but carry timestamps differently (now in Object IDs), so a mixed pair can lose timing or end groups early.
5. **Upgrade HLS exporters and publishers together**: `sync.interval` replaces the old `archive` catalog timeline, and `catalog.json.z` is removed in favor of transport-compressed `catalog.json` (`hang-04` also moves `clock` -> `sync.clock`, `stalled` -> `enabled: false`, and tightens catalog parsing).
6. **Point `moq-archive` v2 writers at a fresh prefix**: 0.22 writes archive format v2 and reads only v2+; keep a v1 reader for old recordings.
7. **Check stricter bounds & defaults**: malformed paths (empty segments, >4096 bytes) now close sessions; client relays cap announcements at 1,000 and paths at 256 KiB (`limits.client`); `moq-lite-07` proxies require `origin::Config::proxy`; authored tracks default to `max_age = 0` and untimed tracks stay untimed over `moq-lite-07` ([subscriptions](/concept/moq-lite#subscriptions)).
8. **Upgrade catalog readers before publishers that need them**: Rust publishers now keep a rendition ID and emit `track != id` with entry `version: 4` when a decoder changes mid-stream, so upgrade catalog readers before publishers that reconfigure mid-stream. Readers also skip the `raw` and `cts` containers and fail on the empty object that now marks a data-track break. The reverse applies to data tracks marked `"compression": "deflate"`: move those publishers to track compression before upgrading readers.
9. **Keep `moq-lite-07` on every hop that needs transport timestamps**: raw tracks and the `raw` and `cts` containers lose theirs across a `moq-lite` 05 or 06 hop. The `legacy`, `loc`, and `cmaf` containers carry their own.
10. **Replace refused credentials**: a released client keeps redialing with an expired or malformed token, because relays now close it with a more specific code.
11. **Renamed crates**: `moq-rtc` -> `moq-webrtc`, `moq-sock` -> `kuic-sock`, `moq-{nvenc,v4l,vaapi}` -> `kodecs-{nvenc,v4l,vaapi}`.

The [unabridged 0.22 notes](https://github.com/moq-dev/moq/blob/6ab68cfb83a5a3f5cd25a007054c67795bdf624b/doc/setup/upgrade.md#022) cover every wire-level change.

## Earlier releases

- **0.14 -> 0.21**: relay auth flags moved to `moq auth serve` (`--auth-url`), token grants moved from `put`/`get` to `publish`/`subscribe` (upgrade verifiers before issuers), gossip mesh (`--cluster-mesh`) was removed, and stats counters were renamed ([Stats](/concept/stats#traffic)).
