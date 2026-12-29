# Migrating moq-transcode

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### `openh264` no longer decodes sources ([#14783](https://github.com/moq-dev/moq/pull/14783))

Without a hardware decoder, H.264 sources now decode through `kodecs-h264` even
with the `openh264` feature on, which still encodes. If you set `Config::decoder`'s
backend to `Named("openh264")`, use `Software` or `Named("kodecs-h264")`. Open-GOP
sources no longer need the decoder named to be transcoded.

### Hardware codec features are opt-in ([#14740](https://github.com/moq-dev/moq/pull/14740))

The `default` feature set is now empty. Add the backend features your build
uses to the dependency, such as `nvidia` or `v4l2`, and add the matching
`moq-video` features when depending on that crate directly. `openh264`, the
software fallback, remains opt-in:

```toml
moq-transcode = { version = "0.23", features = ["nvidia", "vaapi"] }
```

Existing `default-features = false` declarations can stay in place while
callers migrate to explicit feature lists. This keeps hardware codec stacks
out of consumers that do not use native transcoding.

## 0.22.7 -> 0.22.8

### Default builds fall back to software H.264 decoding ([#12637](https://github.com/moq-dev/moq/pull/12637))

A default build on a host without a hardware decoder now decodes H.264 through the pure-Rust `kodecs-h264`, instead of failing.
Software H.264 encoding remains opt-in: add `features = ["openh264"]` (faster) or `features = ["kodecs-h264-encode"]` (pure Rust, slower) on a GPU-less host.

## 0.1 -> 0.22

### `Config` nests codec settings by role ([#8305](https://github.com/moq-dev/moq/pull/8305), [#8940](https://github.com/moq-dev/moq/pull/8940), [#9923](https://github.com/moq-dev/moq/pull/9923), [#10687](https://github.com/moq-dev/moq/pull/10687))

`Config::decoder` and `Config::encoder` are role structs, `moq_transcode::Decoder` and `moq_transcode::Encoder` (both `#[non_exhaustive]`, built from `Default`), instead of a `moq_video` `Kind`:

- `config.decoder = kind` is `config.decoder.backend = moq_video::decode::Backend::..`, and `config.encoder = kind` is `config.encoder.backend = moq_video::encode::Backend::..`.
- The VA-API render node and V4L2 nodes, which moq-video read from `MOQ_VAAPI_DEVICE`, `MOQ_V4L2_DECODER`, and `MOQ_V4L2_ENCODER`, are `config.decoder.device` and `config.encoder.device` (`moq_video::Device::Render(path)` or `Device::Video(path)`). moq-video no longer reads the environment.
- `Config::resize` is gone: `config.resize.output = x` is `config.output = x`. The scaler runs on the encoder's device, `config.encoder.device`.

```rust
let mut config = moq_transcode::Config::default();
config.decoder.backend = moq_video::decode::Backend::Auto;
config.encoder.device = moq_video::Device::Render("/dev/dri/renderD128".into());
config.output = moq_video::Output::Cpu;
```

### `moq_net::Path` has no lifetime

`Config::source` is an `Option<moq_net::path::Relative>`: build it with `Relative::new(".")?` instead of `RelativeOwned::from(..)`. See moq-net's migration for the rest.

### Ladder resolution names its short side ([#6624](https://github.com/moq-dev/moq/pull/6624), [#9923](https://github.com/moq-dev/moq/pull/9923))

`Rung::height` is `short_side`, and `Rung::new` takes the shorter coded dimension, not always the height.
The scalar fields in `ladder::Error::Empty` and `Unordered` are `short_side` and `below_short_side`.
For landscape output the value is unchanged; for portrait output it is the width, and the other dimension follows the source aspect ratio.
`ladder::Error`'s `bitrate` and `below_bitrate` fields are `moq_net::bandwidth::Rate` instead of `u64`; read `.as_bps()`.

### OpenH264 is opt-in ([#5771](https://github.com/moq-dev/moq/pull/5771))

The default features are `nvidia`, `v4l2`, and `vaapi`, without `openh264`, so a GPU-less host has no H.264 encoder or decoder.
Add `features = ["openh264"]` to keep the software fallback.

### Rendition updates and framerates ([#6653](https://github.com/moq-dev/moq/pull/6653), [#9923](https://github.com/moq-dev/moq/pull/9923))

`active::Update` is `#[non_exhaustive]`: destructure it with `..`.
`active::Rendition::framerate()` returns `Option<moq_video::FrameRate>` (was `moq_video::Rate`).

### `Config` and `Transcoder` are no longer unwind-safe ([#8725](https://github.com/moq-dev/moq/pull/8725))

`Config` and `Transcoder` are no longer `UnwindSafe` or `RefUnwindSafe`, since `Config::sessions` is shared between clones.
Wrap a closure that captures one in `std::panic::AssertUnwindSafe` before `catch_unwind`.
