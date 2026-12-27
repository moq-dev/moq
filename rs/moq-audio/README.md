# moq-audio

[![crates.io](https://img.shields.io/crates/v/moq-audio)](https://crates.io/crates/moq-audio)
[![docs.rs](https://docs.rs/moq-audio/badge.svg)](https://docs.rs/moq-audio)

Encode and decode audio tracks, mix streams, or convert raw PCM without opening a device.
For example, convert a stereo pair of signed 16-bit samples to interleaved floats.

```bash
cargo add moq-audio
```

```rust
let pcm = moq_audio::Format::S16.as_interleaved_f32(&[0, 0, 0, 64], 2)?;
assert_eq!(pcm.len(), 2);
```

Enable `capture` for microphones, `playback` for speakers, or `filter` for source filters.
Linux device builds require ALSA development files. Add `pipewire` or `pulseaudio` for
sound server support. Linux system or per-application capture needs both `pipewire`
and `capture`, plus the PipeWire development files.

[Native audio](https://doc.moq.dev/lib/rs/moq-audio) · [API reference](https://docs.rs/moq-audio) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-audio/src/lib.rs)
