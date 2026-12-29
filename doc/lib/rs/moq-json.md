---
title: moq-json
description: JSON over MoQ tracks as snapshots, append streams, or sliding windows in Rust
---

# moq-json

[![crates.io](https://img.shields.io/crates/v/moq-json)](https://crates.io/crates/moq-json)
[![docs.rs](https://docs.rs/moq-json/badge.svg)](https://docs.rs/moq-json)

JSON over [`moq-net`](/lib/rs/moq-net) tracks in three modes (see [hang data tracks](/concept/hang#data-tracks)):

- **`snapshot`**: lossy latest value using RFC 7396 merge-patch deltas. `next()` yields each state in order (skipping superseded groups); `latest()` jumps to the newest. Set `refresh` on the track (e.g. ratio `8`) and drive `Producer::refresh()` so late joiners get a fresh snapshot.
- **`stream`**: lossless append log in one group (32 MiB retained tail; records over 32 MiB are rejected). A reader that joins after the front was dropped, or falls behind it, fails because the group was evicted, so use `window` for logs that outgrow it.
- **`window`**: bounded sliding window of records that late joiners can enter mid-stream (raw tracks only). The first header delivers its records in one nonempty `Event::Checkpoint { index, records }`. Live appends yield `Event::Push`. A catch-up header reports any `Pop` and `Skip` before batching unseen records in a checkpoint.
- **Codec layer**: `Encoder` and `Decoder` expose the raw JSON/merge-patch framing without binding to a MoQ track.

Each consumer takes a `track::Consumer` and subscribes itself with `consumer::Config::subscription`. Call `update()` to change it and `info()` for the track's properties. A snapshot or window reader whose newest group is lost subscribes again to read the rest of it.

Enable `Compression::Deflate` on the track info for smaller payloads. Every write takes an explicit `Timestamp`, and consumers yield `Timed<T>` (`value` + `at`). Pass `consumer::Config::delay` on a snapshot consumer if syncing updates with delayed media playout. A value that deltas grow past `max_size` (default 32 MiB) costs its group, which is skipped; lower it when the publisher is untrusted.

```bash
cargo add moq-json
```

TypeScript twin: [`@moq/json`](/lib/js/json). API: [docs.rs/moq-json](https://docs.rs/moq-json).
