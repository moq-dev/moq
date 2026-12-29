---
title: moq-audio
description: Native audio capture, filters, codecs, echo cancellation, and playback in Rust
---

# moq-audio

[![crates.io](https://img.shields.io/crates/v/moq-audio)](https://crates.io/crates/moq-audio)
[![docs.rs](https://docs.rs/moq-audio/badge.svg)](https://docs.rs/moq-audio)

Native audio capture, processing, encoding/decoding, mixing, and synchronized playback (used by `moq import capture` and `moq play`).

| Module | Role |
| --- | --- |
| `capture` | Microphones (CoreAudio, WASAPI, ALSA/PipeWire), and system or per-app audio (macOS, Windows, Linux PipeWire). |
| `encode` | Opus (voice or music), raw PCM, and AAC-LC (AudioToolbox on Apple, Media Foundation on Windows, software elsewhere). |
| `decode` | Opus, PCM, AAC-LC, HE-AAC signaled in the AudioSpecificConfig, AC-3/E-AC-3 (plus MP3 and FLAC via AudioToolbox on Apple). |
| `playback` & `playout` | Non-blocking output mixer with click-free ramps and [audio jitter](/concept/audio-jitter) playout synced to video. |
| `filter` & `aec` | Noise suppression (WebRTC + RNNoise), gate, compressor, limiter, ducking (`filter` feature), and WebRTC acoustic echo cancellation. |
| `bus` | Multi-mix audio routing with metering and mix-minus. |

- **On-demand encoding by default**: `encode::Capture` buffers up to 30s of raw PCM while unwatched and encodes on demand when a subscriber joins (`on_demand: false` encodes continuously). Voice captures silence-gate automatically so players render comfort noise during pauses.
- **Grouping**: Opus packs 20 ms packets into ~100 ms groups by default (`encode::Options::join`) to keep relay stream counts low while streaming packets immediately.

```bash
cargo add moq-audio --features capture,playback   # Linux requires libasound headers
cargo add moq-audio --features filter,pipewire    # optional filters & Linux PipeWire
cargo add moq-audio --features filter,pulseaudio  # optional filters & Linux PulseAudio
```

Pair with [`moq-video`](/lib/rs/moq-video). API: [docs.rs/moq-audio](https://docs.rs/moq-audio).
