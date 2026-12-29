---
title: hang
description: Media catalog and container types in Rust
---

# hang

[![crates.io](https://img.shields.io/crates/v/hang)](https://crates.io/crates/hang)
[![docs.rs](https://docs.rs/hang/badge.svg)](https://docs.rs/hang)

Rust types and codecs for the [hang media format](/concept/hang):

- **Catalog**: typed video, audio, text, `thumbnail`, `json`/`binary` data tracks, `sync`, `stats`, `include`, and extensible custom sections. Use `Catalog::subscribe(&broadcast)` (or `catalog::Consumer::new(track, delay)` when syncing catalog updates to delayed playout), and `hang::health` to grade media quality snapshots.
- **Frames & containers**: `container::Frame` for the `legacy` container and `container::track_info` for standard 30s-retained media tracks. Describes H.264, H.265, VP8, VP9, AV1, AAC, Opus, PCM, FLAC, MP3, MP2, AC-3, and E-AC-3.

```bash
cargo add hang
```

`hang` is the data model; use [`moq-mux`](/lib/rs/moq-mux) to import/export containers and read ordered frames, or [`moq-video`](/lib/rs/moq-video) / [`moq-audio`](/lib/rs/moq-audio) for native devices and codecs.

Examples: [`video.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/video.rs), [`subscribe.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/subscribe.rs). API: [docs.rs/hang](https://docs.rs/hang). TypeScript twin: [`@moq/hang`](/lib/js/hang).
