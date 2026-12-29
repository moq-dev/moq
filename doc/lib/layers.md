---
title: Layers
description: How MoQ's Rust layers map to Python, Go, Kotlin, Swift, C++, and C bindings
---

# Layers

All native bindings mirror Rust's layered architecture. `moq-net` sits at the package root, and each higher layer lives in its own module (`media`, `json`, `audio`, `video`). Type names stay consistent across languages (e.g., Python `moq.json.SnapshotProducer`, Swift `Json.SnapshotProducer`).

Higher layers wrap lower handles rather than adding methods onto broadcasts: pass a broadcast/track into a `media` or `json` producer, and pass a `media.CatalogProducer` into a `video` or `audio` codec producer.

Exceptions:

- **C++** uses a single `moq::` namespace with layer prefixes (`moq::MediaTrackProducer`, `moq::JsonSnapshotProducer`).
- **C (`moq-c`)** uses flat `moq_<layer>_*` prefixes generated from `moq-ffi` (`moq_broadcast_producer`, `moq_media_catalog_producer`, `moq_json_snapshot_producer`, `moq_audio_producer`, `moq_video_producer`); legacy **`libmoq`** groups functions by direction (`moq_publish_*`, `moq_consume_*`, `moq_encode_*`, `moq_decode_*`).
- **TypeScript** is an independent implementation with its own [packages](/lib/js/).

## net

Sessions, origins, routes, claims, broadcasts, tracks, groups, and datagrams (`Client`, `Server`, `Session`, `OriginProducer`, `BroadcastProducer`, `TrackProducer`, `GroupProducer`, and consumers).

| Language | Module | Example |
| --- | --- | --- |
| Rust | [`moq_net`](/lib/rs/moq-net) + `moq_tokio` | `moq_net::broadcast::Producer` |
| Python | `moq` | `moq.BroadcastProducer` |
| Go | `moq.dev/moq` | `moq.BroadcastProducer` |
| Kotlin | `dev.moq` | `dev.moq.BroadcastProducer` |
| Swift | `Moq` | `BroadcastProducer` |
| C++ | `moq::` | `moq::BroadcastProducer` |
| C | `moq-c`: `moq_*`; `libmoq`: `moq_session_*`, `moq_origin_*`, `moq_publish_track_*`, `moq_consume_track_*` | `moq_broadcast_producer` / `moq_publish_track` |

## media

Catalogs, encoded media tracks, and container import/export (wrapping Rust's `hang` + `moq-mux`): `CatalogProducer`, `CatalogConsumer`, `Timebase`, `TrackProducer`, `TrackStreamProducer`, `ContainerProducer`, `TrackConsumer`, `GroupConsumer`.

| Language | Module | Example |
| --- | --- | --- |
| Rust | [`hang`](/lib/rs/hang) + [`moq_mux`](/lib/rs/moq-mux) | `moq_mux::catalog::Producer` |
| Python | `moq.media` | `moq.media.CatalogProducer` |
| Go | `moq.dev/moq/media` | `media.CatalogProducer` |
| Kotlin | `dev.moq.media` | `dev.moq.media.CatalogProducer` |
| Swift | `Media` | `Media.CatalogProducer` |
| C++ | `moq::Media*` | `moq::MediaCatalogProducer` |
| C | `moq-c`: `moq_media_*`; `libmoq`: `moq_publish_{audio,video,media,container,catalog}_*`, `moq_consume_*` | `moq_media_catalog_producer` / `moq_publish_catalog_section` |

## json

JSON tracks as snapshots (with merge-patch deltas), lossless streams, or sliding windows (`SnapshotProducer`, `StreamProducer`, `WindowProducer`, and consumers). Enable `compression` on the underlying track info to compress JSON with DEFLATE.

| Language | Module | Example |
| --- | --- | --- |
| Rust | [`moq_json`](/lib/rs/moq-json) | `moq_json::snapshot::Producer` |
| Python | `moq.json` | `moq.json.SnapshotProducer` |
| Go | `moq.dev/moq/json` | `json.SnapshotProducer` |
| Kotlin | `dev.moq.json` | `dev.moq.json.SnapshotProducer` |
| Swift | `Json` | `Json.SnapshotProducer` |
| C++ | `moq::Json*` | `moq::JsonSnapshotProducer` |
| C | `moq-c`: `moq_json_*`; `libmoq`: `moq_publish_json_*`, `moq_consume_json_*` | `moq_json_snapshot_producer` / `moq_publish_json_snapshot` |

## audio

Raw PCM encoding (`Producer`, `Encoder`) and decoding (`Consumer`).

| Language | Module | Example |
| --- | --- | --- |
| Rust | [`moq_audio`](/lib/rs/moq-audio) | `moq_audio::encode::Producer` |
| Python | `moq.audio` | `moq.audio.Producer` |
| Go | `moq.dev/moq/audio` | `audio.Producer` |
| Kotlin | `dev.moq.audio` | `dev.moq.audio.Producer` |
| Swift | `Audio` | `Audio.Producer` |
| C++ | `moq::Audio*` | `moq::AudioProducer` |
| C | `moq-c`: `moq_audio_*`; `libmoq`: `moq_encode_audio_*`, `moq_decode_audio_*`, `moq_audio_encoder_*` | `moq_audio_producer` / `moq_encode_audio` |

## video

Raw pixel encoding (`Producer`, `Encoder`) and decoding (`Consumer`).

| Language | Module | Example |
| --- | --- | --- |
| Rust | [`moq_video`](/lib/rs/moq-video) | `moq_video::encode::Producer` |
| Python | `moq.video` | `moq.video.Producer` |
| Go | `moq.dev/moq/video` | `video.Producer` |
| Kotlin | `dev.moq.video` | `dev.moq.video.Producer` |
| Swift | `Video` | `Video.Producer` |
| C++ | `moq::Video*` | `moq::VideoProducer` |
| C | `moq-c`: `moq_video_*`; `libmoq`: `moq_encode_video_*`, `moq_decode_video_*`, `moq_video_encoder_*` | `moq_video_producer` / `moq_encode_video` |
