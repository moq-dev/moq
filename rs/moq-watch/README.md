# moq-watch

[![crates.io](https://img.shields.io/crates/v/moq-watch)](https://crates.io/crates/moq-watch)
[![docs.rs](https://docs.rs/moq-watch/badge.svg)](https://docs.rs/moq-watch)

Follow a MoQ broadcast across restarts and play its audio and video on a shared clock.
Given an origin consumer, start the player on Tokio and read decoded pictures.

```bash
cargo add moq-watch moq-net
cargo add tokio --features macros,rt-multi-thread
```

```rust
let path = moq_net::Path::new("room/alice.hang")?;
let config = moq_watch::Config::new(moq_watch::audio::Output::Pcm(Default::default()));
let (player, driver) = moq_watch::Player::new(origin, path, config)?;
tokio::spawn(driver.run());
let mut frames = player.frames();
while let Some(frame) = frames.next().await {
    println!("Picture at {:?}", frame.timestamp);
}
```

Pull audio with `player.pcm()` or enable `speaker` for device output. A pure-Rust H.264 decoder
is built in. Enable `mediacodec`, `nvidia`, `v4l2`, or `vaapi` for hardware decoding,
`openh264` for faster software H.264, or `vpx` for VP8/VP9 with system libvpx.

[Native playback](https://doc.moq.dev/concept/audio-jitter) · [API reference](https://docs.rs/moq-watch) · [Source](https://github.com/moq-dev/moq/blob/main/rs/moq-watch/src/lib.rs)
