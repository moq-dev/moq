---
title: moq-mux
description: Container import, export, and multi-track playback sync in Rust
---

# moq-mux

[![crates.io](https://img.shields.io/crates/v/moq-mux)](https://crates.io/crates/moq-mux)
[![docs.rs](https://docs.rs/moq-mux/badge.svg)](https://docs.rs/moq-mux)

Imports and exports standard media containers to and from [hang](/concept/hang) broadcasts (the engine behind [`moq-cli`](/bin/cli) and the gateways), plus multi-track presentation clock sync (`sync`) for native players.

| Format | Import | Export | Notes |
| --- | --- | --- | --- |
| **fMP4 / CMAF** | yes | yes | Unwraps to `legacy` by default, or passthrough `cmaf` via `with_cmaf`; imports WebVTT (`wvtt`) and TTML (`stpp`) subtitles, exports WebVTT, UTF-8 and transcript cues as `wvtt`. TTML export is excluded. |
| **MP4** | yes | yes | Regular or fragmented MP4 import (with CEA-608 extraction); crash-safe hybrid MP4 recording (`mp4::Export` + `mp4::repair`) includes the same `wvtt` tracks as fMP4 and excludes TTML. |
| **MPEG-TS** | yes | yes | H.264/H.265, AAC/MP2/AC-3/E-AC-3/Opus, SCTE-35, KLV, subtitles, DVB SI, and byte-exact passthrough; see [MPEG-TS](/bin/ts). |
| **FLV / RTMP** | yes | yes | Legacy H.264/AAC/MP3 and Enhanced RTMP (HEVC, AV1, VP9, Opus, AC-3, E-AC-3, multitrack). |
| **Matroska / WebM** | yes | yes | Streaming one-pass import and export. Import holds a video `Block` followed by other `BlockGroup` fields (as ffmpeg writes variable frame rates) until its group ends, up to 32 MiB. |
| **Annex-B** | yes | yes | Raw H.264 and H.265 elementary streams. |
| **WebVTT, SubRip** | no | yes | `container::vtt` and `container::srt` write one text rendition as a sidecar file. `container::text::Decoder` converts `vtt`, `ttml`, `utf8`, and `transcript` frames to the same cues for any exporter. |

Importers populate the `hang` catalog directly from bitstreams, split video groups at keyframes, share one broadcast clock across media and [data tracks](/concept/hang#data-tracks), and open a new track name automatically if a stream's codec config changes. Several importers reading one source timeline (such as HLS variants) need a shared `catalog::Timebase` via `with_timebase`, or each anchors at its own arrival time and drifts out of sync.

The first catalog goes out as soon as the tracks are known, with the `framerate`, `bitrate`, and `jitter` the input declares. For a source that declares too little, `catalog::Config::with_estimate_wait(timeout)` withholds it until each track is measured over its first second or group, whichever is longer; it is off by default because every viewer's start waits with it.

```bash
cargo add moq-mux
```

Each file or stream format is a Cargo feature, all on by default: `flv`, `mkv`, `mp4` (fMP4, MP4, and CMAF tracks), `ts`, and `xml` (TTML). To compile only one, run `cargo add moq-mux --no-default-features -F flv`. Keep `mp4` to read CMAF tracks, since a consumer without it refuses them.

API: [docs.rs/moq-mux](https://docs.rs/moq-mux).
