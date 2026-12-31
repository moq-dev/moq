# Migrating moq-video

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Finished encoders return `Hold`

`encode::Producer::finish` and `encode::Publisher::finish` now return
`Result<Option<moq_mux::Hold>, Error>` instead of a `Finished` wrapper. Keep every returned
`Hold` for as long as its track should stay available: dropping it releases the track. `None` means
catalog history owns the track until eviction, so keep the catalog producer alive for that history.
A track with a known end usually returns `None`, but one whose catalog closed or whose rendition was
removed returns a `Hold` too. Read `demand().name()` before
finishing if the current physical track name is needed after the producer is consumed.

### `encode::Producer::finish` takes an end ([#15079](https://github.com/moq-dev/moq/pull/15079))

`encode::Producer::finish(end)` and `encode::Publisher::finish(end)` take an `impl Into<Option<moq_net::Timestamp>>`: the exclusive end of the video, later than every frame, or `None` as before. With one, catalog history keeps the track and `finish` returns no `Hold`.

### `openh264` no longer decodes ([#14783](https://github.com/moq-dev/moq/pull/14783))

`kodecs-h264` is the only software H.264 decoder, whether or not the `openh264`
feature is on. `decode::NAMES` no longer lists `"openh264"`, and
`decode::Backend::Named("openh264")` fails with `Error::UnknownDecoder`. Name the
replacement, or let `Backend::Software` pick it:

```rust
config.backend = decode::Backend::Named("kodecs-h264".into()); // was "openh264"
```

`Backend::Auto` and `Backend::Software` need no code change, but a build that had
the feature on decodes in software differently:

- Decoding starts at an open GOP's keyframe rather than waiting for an IDR.
- An SPS whose level is too low for its picture size, such as 1080p marked level
  3.1, fails to decode, where OpenH264 only warned. Fix the level at the encoder.
- A Main or High stream that declares no reorder depth, in its SPS (VUI
  `max_num_reorder_frames`) or the catalog's `reorder`, is held until the decoded
  picture buffer fills, up to 16 frames, where OpenH264 held one. Declare the depth
  in either place, 0 for a stream without B-frames. Picture order count type 2
  already declares 0.
- A Baseline stream that declares no depth comes out at once in every build. One
  that reorders its P pictures must declare its depth, or it loses the late ones.

The `openh264` feature and `encode::Backend::Named("openh264")` still encode. A
build that enabled the feature only to decode can drop it.

### Rendering uses wgpu 31 ([#14773](https://github.com/moq-dev/moq/pull/14773))

Update applications that use `moq-video`'s `render` feature and expose wgpu
types to use `wgpu = "31"` alongside `moq-video = "0.23"`. Add
`texture_binding_view_dimension: None` to ordinary `TextureDescriptor` values,
replace `TextureFormat::is_srgb()` with `has_srgb_suffix()`, and handle
`Queue::submit` returning `Option<SubmissionIndex>` instead of an index directly.
Only retain imported frame keepalives after a successful `Some(submission)`.

On Linux, remove the removed `Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF` feature
from device requests. wgpu enables the Vulkan DMA-BUF extensions automatically
where the driver supports them. Use `render::output(&device)` to select
`Output::Render` or `Output::Cpu` for decode and capture, and continue using
`render::request_device` when a Vulkan export needs the external semaphore
extension.

### Hardware codec features are opt-in ([#14740](https://github.com/moq-dev/moq/pull/14740))

The `default` feature set is now empty. Add the backend features your build
uses to the dependency, such as `mediacodec`, `nvidia`, `v4l2`, or `vaapi`.
`openh264`, `capture`, `render`, and the other optional features remain
opt-in. Builds that previously relied on the default hardware codecs should
name those features explicitly:

```toml
moq-video = { version = "0.23", features = ["nvidia", "vaapi"] }
```

This keeps device and driver stacks out of consumers that only decode with the
pure-Rust software paths. Existing `default-features = false` declarations can
stay in place while callers migrate to explicit feature lists.

### `frame::vulkan::Slot::new` and `Slot::publish` are `unsafe` ([#14744](https://github.com/moq-dev/moq/pull/14744))

Wrap each call in `unsafe` and uphold the contract in its `# Safety` section, which is unchanged:

```rust
// SAFETY: the handles are exports of this exact image, which `owner` keeps alive.
let slot = unsafe { Slot::new(handles, image, owner) }?;
// SAFETY: the image was released to VK_QUEUE_FAMILY_EXTERNAL before `ready`.
let (frame, completion) = unsafe { slot.publish(timeline) }?;
```

## 0.22.7 -> 0.22.8

### Default builds fall back to software H.264 decoding ([#12637](https://github.com/moq-dev/moq/pull/12637))

A default build now decodes H.264 through the pure-Rust `kodecs-h264` when no hardware decoder opens, instead of failing.
Software H.264 encoding remains opt-in: enable `features = ["openh264"]` (faster, vendored C++) or `features = ["kodecs-h264-encode"]` (pure Rust, slower).

## 0.1 -> 0.22

### `encode::Producer` is `encode::Publisher`, and `encode::Producer` encodes raw frames ([#4915](https://github.com/moq-dev/moq/pull/4915), [#5715](https://github.com/moq-dev/moq/pull/5715), [#8964](https://github.com/moq-dev/moq/pull/8964))

The 0.1 `encode::Producer`, which published encoded access units, is `encode::Publisher`:

- `Publisher::new(track, reserved, rendition)` takes the track and a `moq_mux::catalog::Reserved` instead of the broadcast and the catalog, so the caller declares the encoder's join interval. `with_track` is gone: create the track yourself, as below.
- `Publisher` has no catalog type parameter (`Producer<E>` was generic); only named types change.
- `publish` takes one `&Encoded`; call it once per access unit.
- `tick`, `idle`, and `observe_lag` are gone: delete the calls, and disable a rendition with `Publisher::set_enabled(false)`.
- `finish(&mut self)` is `finish(self) -> Result<encode::Finished, Error>`; hold the `Finished` while the track should stay published.
- `abort(err)` is gone. Drop the `Publisher` to end the track unfinished; nothing can attach an error to an accepted track any more. Dropping a `Finished` releases a track that already ended cleanly.

```rust
let reserved = catalog.reserve().with_interval(join);
let track = broadcast.unique_track(".avc3", reserved.track_info(hang::catalog::PRIORITY.video));
let publisher = moq_video::encode::Publisher::new(track, reserved, rendition)?;
```

If you ran an `Encoder` or `Sink` by hand and fed its output to the old producer, replace the loop with the new raw-frame producer: `let mut producer = encode::Producer::new(&broadcast, catalog, encode::Options::new(config)).await?;`, then `producer.write(frame).await?` per frame and `let finished = producer.finish().await?;`, holding `finished` while the track should stay published. It opens its own encoder and follows the grant of `Options::bandwidth`, which `Options::new` leaves unlimited, holding the bitrate: set it to the connection's shared allocator to adapt. Its `cut`, `set_bitrate`, and `discontinuity` are `async`.

### Capture takes one `encode::Capture`, and returns a `Publication` and a `Driver` ([#6517](https://github.com/moq-dev/moq/pull/6517), [#7164](https://github.com/moq-dev/moq/pull/7164), [#8269](https://github.com/moq-dev/moq/pull/8269), [#9923](https://github.com/moq-dev/moq/pull/9923))

`publish_capture(broadcast, catalog, capture, encode, clock).await` is `publish_capture(broadcast, catalog, encode::Capture)`, a plain fn returning `Result<(Publication, Driver<E>), Error>`. Run the driver: `let (publication, driver) = publish_capture(..)?; driver.run().await?`. `Publication::state()` and `changed()` report its `Status` (`Waiting`, `Starting`, `Live`, `Failed(Error)`, `Ended`, `Cancelled`); drop the `Driver` to stop.

Build `encode::Capture::default()` and set `capture` (the `capture::Config`), plus `bitrate`, `codec`, `backend`, and `bandwidth`, which were `encode::Options`'s fields (`Options::kind` is `Capture::backend`). There is no `clock`: the driver stamps on `catalog.clock()`.

The capture now encodes while no one watches, keeping the camera open. Set `on_demand = true` for 0.1's behavior of capturing only while subscribed.

### A capture reopened onto a new identity publishes a new track ([#7110](https://github.com/moq-dev/moq/pull/7110))

When a reopened camera or encoder emits a different codec string than the probed rendition, such as a higher level for a larger mode, `encode::Producer` publishes under the next free `<name>/<n>` and finishes the old track.
`Producer::demand` follows the current track, so read it again after `write` rather than holding the first one.

### Codecs split submission from receive ([#8372](https://github.com/moq-dev/moq/pull/8372))

`encode::Encoder::encode`, `decode::Decoder::decode`, and their async `Sink`s' `encode`/`decode` return `Result<(), Error>`; pull outputs with the new `receive` (synchronous on the `Sink`s). `flush` returns `Result<(), Error>`, and `Encoder::finish` and `encode::Sink::finish` are gone:

```rust
encoder.encode(&frame)?;
while let Some(encoded) = encoder.receive()? {
    // publish encoded
}
// At end of stream:
encoder.flush()?;
while let Some(encoded) = encoder.receive()? { /* .. */ }
```

### `Kind` is `Backend`, and errors hold a `String` ([#9923](https://github.com/moq-dev/moq/pull/9923), [#10687](https://github.com/moq-dev/moq/pull/10687))

- `encode::Kind` and `decode::Kind` are `encode::Backend` and `decode::Backend`; `encode::Config::kind` and `decode::Config::kind` are `backend`.
- `Error::Render` and `Error::Codec` hold a `String`, and `From<anyhow::Error>` is gone: replace `?` on an `anyhow::Error` with `.map_err(|err| Error::Codec(format!("{err:#}")))?`. `Error` is `Clone`.
- `Error::InvalidFramerate` is gone; stop matching it.

### The GOP is a join duration ([#8121](https://github.com/moq-dev/moq/pull/8121))

`encode::Gop` and `encode::Config::gop` are gone. `config.gop = Gop::keyframe_every(d, fps)` is `config.join = d`, and `Gop::Keyframe { interval: n }` is `config.join` set to `n` frames as a `Duration`. A zero `join` is refused with `Error::ZeroJoin`, which replaces `Error::InvalidGop`. `config.effective_join()` reads the interval the encoder uses.

### `decode::Options::max_age` is `delay` ([#4917](https://github.com/moq-dev/moq/pull/4917), [#7311](https://github.com/moq-dev/moq/pull/7311))

`decode::Options::max_age: Duration` is `delay: decode::Delay` (`moq_mux::container::Delay`). Replace `max_age: d` with `delay: Delay { min: Some(playout), max: Some(d) }`: `min` is your playout delay, where a cold join starts, and `max` (`None` for no limit) is the old max age. `decode::Consumer::max_delay()` and `set_max_delay()` read and move it while reading.

### Decoded reads carry gaps and encoder ends ([#6475](https://github.com/moq-dev/moq/pull/6475))

`decode::Consumer::read()` returns `decode::Read` events instead of bare frames, the same shape as `moq_audio::decode::Read`: `Frame(frame)`, `Gap { timestamp, duration, .. }` for lost media (`duration` is a `std::time::Duration`), and `End { end, .. }` where the publisher stopped its encoder; `None` still means the track is finished. `Read` and both struct variants are `#[non_exhaustive]`.
Match `decode::Read::Frame(frame)` where you took the frame before, and add a `_ => {}` arm to keep the old behavior.
An `End` now drains the decoder, so the last picture before a pause arrives without waiting for the next one.

### Consumer decoder setup refusals are typed ([#7730](https://github.com/moq-dev/moq/pull/7730))

`decode::Consumer::new` reports `Error::UnsupportedConfig` for a codec or description this build cannot decode, where `decode::Decoder::new` reports `Error::UnsupportedCodec`. That now includes a missing or malformed avcC or hvcC description (previously `Error::Codec` or `Error::Mux`) and a codec no compiled-in decoder handles (previously `Error::NoDecoder`). A stream every decoder for its codec refuses because the device cannot decode it, such as AV1 on a GPU without AV1 decode or a size past its limits, is a refusal too. `Error::NoDecoder` now means that a decoder for the codec failed to open for another reason, such as a missing driver or no device. Backend faults, scale-hint errors, and subscription failures keep their own errors. A codec worker that cannot start or exits during initialization reports `Error::CodecGone`, like a worker lost after initialization, rather than `Error::Codec`.

### `Encoded` marks keyframes, and `Frame::new` takes the timestamp first ([#4295](https://github.com/moq-dev/moq/pull/4295), [#9923](https://github.com/moq-dev/moq/pull/9923))

`encode::Encoded::new(payload, timestamp)` is `Encoded::new(timestamp, payload, keyframe)`, and the `keyframe` field reads it.
`Frame::new(surface, timestamp)` is `Frame::new(timestamp, surface)`.

### Cargo features ([#5771](https://github.com/moq-dev/moq/pull/5771), [#8851](https://github.com/moq-dev/moq/pull/8851), [#8891](https://github.com/moq-dev/moq/pull/8891))

- The default features are `mediacodec`, `nvidia`, `v4l2`, and `vaapi`. `openh264` is no longer one, so a default build has no software H.264 encoder or decoder and a GPU-less host fails to open one: add `features = ["openh264"]` to keep the fallback. A `default-features = false` build names `v4l2` and `vaapi` as before.
- `dmabuf` is gone: delete it. The DMA-BUF types are always available on Linux.
- `pipewire` drives the portal through ashpd's `async-io` backend. A crate that enables `moq-video/pipewire` and depends on `ashpd` directly must set `ashpd = { version = "0.13", default-features = false, features = ["async-io"] }`, since ashpd's `tokio` and `async-io` backends refuse to build together.

### Crate re-exports are gone ([#8247](https://github.com/moq-dev/moq/pull/8247))

`moq_video::{ndk, objc2_core_foundation, objc2_core_video, windows}` and `moq_video::render::wgpu` are removed. Depend on the crate directly at the version moq's `Cargo.lock` uses (`ndk` 0.9, `objc2-core-foundation`/`objc2-core-video` 0.3, `windows` 0.62, `wgpu` 30).

### Platform frame handles are borrowed pointers ([#10687](https://github.com/moq-dev/moq/pull/10687), [#10746](https://github.com/moq-dev/moq/pull/10746))

Each platform handle is a `NonNull<c_void>` borrowed from the frame, valid while you hold the surface, so a bump of `objc2-core-video`, `windows`, or `ndk` no longer breaks this crate's API:

- `Surface::into_pixel_buffer()` returns the opaque `frame::apple::PixelBuffer` instead of `CFRetained<CVPixelBuffer>`. Read its pointer with `.buffer()` and keep the `PixelBuffer` alive while using it.
- `frame::apple::PixelBuffer::buffer()` returns a `CVPixelBufferRef` instead of `&CVPixelBuffer`: `unsafe { ptr.cast::<CVPixelBuffer>().as_ref() }`.
- `frame::d3d11::Texture::texture()` and `device()` return an `ID3D11Texture2D*` and an `ID3D11Device*`: use `ID3D11Texture2D::from_raw_borrowed(&ptr.as_ptr())`, an `Option<&ID3D11Texture2D>` (likewise `ID3D11Device`), and `.cloned()` it to keep one.
- `frame::android::HardwareBuffer::buffer()` returns an `AHardwareBuffer*` instead of `Result<HardwareBufferRef, Error>`. To keep the allocation past the frame, call `AHardwareBuffer_acquire` on it (and `AHardwareBuffer_release` later). An image without a hardware buffer now fails at decode instead of at `buffer()`.

### Devices are config fields, not environment variables ([#8305](https://github.com/moq-dev/moq/pull/8305), [#8940](https://github.com/moq-dev/moq/pull/8940))

moq-video no longer reads `MOQ_VAAPI_DEVICE`, `MOQ_V4L2_ENCODER`, or `MOQ_V4L2_DECODER`. Set `device: moq_video::Device` on `encode::Config`, `decode::Config`, `resize::Config`, or `encode::Capture`: `Device::Render(path)` for a VA-API render node and `Device::Video(path)` for a V4L2 node. A named node is used even when it fails to open. `resize::Config` is no longer `Copy`. `moq` CLI users are unaffected: its flags still read those variables.

### Capture selections and listings can grow ([#8742](https://github.com/moq-dev/moq/pull/8742), [#8940](https://github.com/moq-dev/moq/pull/8940))

- `capture::Source::Display(None)` is `Source::Display(DisplaySelection::default())`, and `Source::Display(Some(id))` is `Source::Display(DisplaySelection::new(id))`; read the id as `selection.id`.
- `capture::{Camera, Mode, Display, Window, App}` are `#[non_exhaustive]`: build none with a struct literal, and destructure with `..`.
- `capture::Config::cursor: bool` is `capture::Cursor`: `true` is `Cursor::Drawn`, `false` is `Cursor::Hidden`.

### `Source::Display` no longer opens the portal on Wayland ([#6491](https://github.com/moq-dev/moq/pull/6491))

`capture::Source::Display` captures X11 displays only, including XWayland's `x11:` ids.
On Wayland the main display and any non-`x11:` id now fail with `Error::Unsupported` instead of opening the system picker with a selection shared by every publication in the process.
With the `pipewire` feature, pass `Source::Portal(portal::Selection::new(portal::Kind::Screen))` to ask the picker, and keep that selection for the publication's reopens.

### The renderer refuses GPU frames it cannot import ([#6806](https://github.com/moq-dev/moq/pull/6806))

`render::Renderer::render` no longer downloads a GPU surface it cannot import; it returns an error naming the cause and the fix.
`render::Config::zero_copy` is gone, along with the retry-and-retire fallback behind it.
CPU frames (`Surface::I420`) upload as before.
Decode and capture with `render::output(&device)` (`decode::Config::output`, `capture::Config::output`) to receive only frames the renderer on that device draws.
It picks `Output::Render`, which keeps the surfaces this platform imports on the GPU and downloads the rest, for a device that can import, and `Output::Cpu` for one that cannot (wgpu's GL backend, or a Linux device without DMA-BUF import).
Either errors on a surface with no download, such as a non-NV12 pixel buffer.
On Linux, open the device with `wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF` where the adapter has it, or `render::output` picks the CPU.
To force the CPU path that `zero_copy: false` gave, decode or capture with `Output::Cpu`.

### Native frame imports use platform and format roles

`frame::macos` is `frame::apple`.
`frame::vulkan::Channels` is `Format`. `Image` exposes `device`, `memory`, `size`, `allocation_size`, and `format` as fields; replace `device_uuid()` with `device.device_uuid`, `size()` with `size`, `allocation_size()` with `allocation_size`, and `channels()` with `format`.
Construct `Handles { memory, timeline }` directly instead of calling `Handles::new`.

### External Vulkan inputs ([#4136](https://github.com/moq-dev/moq/pull/4136), [#4975](https://github.com/moq-dev/moq/pull/4975), [#6517](https://github.com/moq-dev/moq/pull/6517))

On Linux, `Surface::Vulkan` no longer requires the `nvidia` feature.
`frame::vulkan::Importer`, `ImportError`, and `frame::cuda::Converter` are gone; `Surface::Cuda` stays for NVDEC output, and `frame::cuda::Frame::resize` is private (resize through `Frame::resize`).
Replace `Importer::new` and `import` with `frame::vulkan::Slot::new(frame::vulkan::Handles { memory, timeline }, image, owner)`, which takes exported handles, an `Image`, and a producer guard.
Bind eager open to an external device with `encode::Config::input`; an unsupported device is refused instead of falling back to software.

### `Rate` is `FrameRate` ([#6653](https://github.com/moq-dev/moq/pull/6653))

`Rate` and `RateError` are `FrameRate` and `FrameRateError`, the name the bindings already use.
Rename the imports; the methods and error variants are unchanged.

### `Color` is a struct of matrix, range, primaries and transfer ([#5808](https://github.com/moq-dev/moq/pull/5808))

The four variants become constants plus a range, and the new `color` module holds `Matrix`, `Range`, `Primaries` and `Transfer`.
`Bt601Limited` is `Color::BT601`, `Bt709Limited` is `Color::BT709`, and the `Full` variants set `range: Range::Full`, as in `Color { range: Range::Full, ..Color::BT709 }`.
Match on the field you need instead of the variant, such as `color.matrix == Matrix::Bt709`.
BT.601 now names its primaries (SMPTE 170M), and BT.2020 with PQ or HLG is representable.

### `Encoder::encode` refuses a frame in another space ([#5808](https://github.com/moq-dev/moq/pull/5808))

Decoded and resized frames now report their source's space from `Surface::color`, and `Encoder::encode` fails with `Error::ColorMismatch` when a frame's space differs from the one the encoder signals, rather than mislabelling it.
Set `encode::Config::color` to the first frame's `frame.surface.color()`, and reopen the encoder when the space changes.

### Capture advertises refresh

Capture tracks now advertise `refresh: Some(2)` when every backend the selection may open honors a cut, and the driver forces a keyframe when `Demand::wanted` passes the largest group.

### `Surface::to_bgra` is gone ([#8461](https://github.com/moq-dev/moq/pull/8461))

`Surface::to_bgra` and `convert::Bgra` are removed. Use `to_rgba` and swap the red and blue bytes.

### Retired packages

The GPU and capture crates moved to [moq-dev/kodecs](https://github.com/moq-dev/kodecs) and get no 0.22 release here.

#### moq-nvenc is now kodecs-nvenc ([#10055](https://github.com/moq-dev/moq/pull/10055), [#9363](https://github.com/moq-dev/moq/pull/9363), [#8693](https://github.com/moq-dev/moq/pull/8693), [#8461](https://github.com/moq-dev/moq/pull/8461))

Replace `moq-nvenc = "0.1"` with `kodecs-nvenc = "0.1"` and `moq_nvenc::` with `kodecs_nvenc::` ([its guide](https://github.com/moq-dev/kodecs/blob/main/kodecs-nvenc/MIGRATE.md)). Against `moq-nvenc` 0.1.2, `kodecs-nvenc` 0.1.0 also:

- Binds sessions and their buffers to one thread: `Buffer`, `Bitstream`, `RegisteredResource`, and `Submission` are no longer `Send`. Create the `Session` and its buffers on the thread that encodes with them.
- Makes `Session::register_cuda_resource` `unsafe` (the caller vouches that `pitch` is the row stride in bytes and that the allocation covers every plane of the session's format at that stride, e.g. 1.5 × `pitch` × height for NV12), and has `Session::encode_picture` and `end_of_stream` take `&mut self`; `encode_picture`'s error is `Rejected<I>`, which hands back `.input` and `.output` to retry after `EncoderBusy`. Encoding after `end_of_stream` fails with `ErrorKind::InvalidCall`.
- No longer maps a resource when registering it: call `RegisteredResource::map()` before each `encode_picture` and pass the returned `MappedResource`; it unmaps when `Submission::finish` hands it back and it drops. Write the allocation only while it is unmapped.
- Drops Windows: it no longer loads `nvEncodeAPI64.dll` or `nvcuvid.dll`, and loading fails there with `LoadError`, as on macOS.

#### moq-v4l is now kodecs-v4l ([#10052](https://github.com/moq-dev/moq/pull/10052), [#7459](https://github.com/moq-dev/moq/pull/7459), [#9366](https://github.com/moq-dev/moq/pull/9366))

Replace `moq-v4l = "0.1"` with `kodecs-v4l = "0.1"` and `moq_v4l::` with `kodecs_v4l::` ([its guide](https://github.com/moq-dev/kodecs/blob/main/kodecs-v4l/MIGRATE.md)). Against `moq-v4l` 0.1.0, `kodecs-v4l` 0.1.0 also:

- Removes `control`, `Control`, `Device::{query_controls, control, set_control, set_controls}`, and the empty `v4l2::videodev` module. Use the raw `v4l2` ioctl layer for controls.
- Spells `buffer::Type::VbiCaputre` as `VbiCapture` (still value 4).
- Returns `io::Result<OwnedFd>` from `v4l2::open` and removes `v4l2::close`: keep the `OwnedFd`, drop it to close, and pass `fd.as_raw_fd()` to `ioctl` and `mmap`.
- Drops `io::mmap::Stream`'s lifetime parameter: write `Stream` for `Stream<'_>` or `Stream<'static>`. Output mmap streams now stream, and `with_buffers` fails on zero buffers.

#### moq-vaapi is now kodecs-vaapi ([#10406](https://github.com/moq-dev/moq/pull/10406), [#8235](https://github.com/moq-dev/moq/pull/8235), [#8921](https://github.com/moq-dev/moq/pull/8921), [#9367](https://github.com/moq-dev/moq/pull/9367))

Replace `moq-vaapi = "0.2"` with `kodecs-vaapi = "0.3"` and `moq_vaapi::` with `kodecs_vaapi::`. Against `moq-vaapi` 0.2.1, `kodecs-vaapi` 0.3 also ([its guide](https://github.com/moq-dev/kodecs/blob/main/kodecs-vaapi/MIGRATE.md)):

- Exports only the H.264 and H.265 `encode`, `decode`, `vpp`, and `dmabuf` drivers and the types they take. Everything else leaves the public API; there is no replacement in this crate, so depend on a libva bindings crate directly for raw access:
  - `color::{Color, Matrix}` is `kodecs_vaapi::{Color, Matrix}`, and `codec::Codec` is `kodecs_vaapi::Codec`.
  - The raw libva bindings (`VA*`, `_VA*`, and `VA_*` constants) are gone, except `VAEntrypoint`, `VAImage`, `VAImageFormat`, `VAProfile`, and the `VA_FOURCC_*`/`VA_RT_FORMAT_*` constants moq-video uses. Name `VAImage` and `VAImageFormat`, not `_VAImage` and `_VAImageFormat`.
  - `buffer`, `bitstream_utils`, `codec::{h264, h265}`, `Context`, `Config`, `Picture`, `GenericValue`, `MemoryType`, `SurfaceMemoryDescriptor`, `Resolution`, and the `dmabuf::drm` fourccs are gone, as are the AV1, VP8, VP9, MPEG-2, and JPEG buffer types.
  - `Display::{handle, get_config_attributes, create_context, create_config}` and `Surface::{id, as_id_vec, query_status, query_error}` are private.
- Logs through `tracing` instead of `log`.
- Takes `&mut Surface` in `Image::derive_from`, and drops `Picture::derive_image`: pass `&mut surface`, or use `Image::create_from` from a shared borrow.
- No longer implements `AsMut<[u8]>` for `Image`. To upload, write through `ImageMut`: `let mut image = ImageMut::create_uninitialized(&mut surface, format)?;`, write `image.as_mut()`, then `image.put()?`. Dropping it without `put` discards the writes, and its bytes start unspecified.
- Makes `encode::Config` `#[non_exhaustive]`: keep building it with `Config::new(width, height, framerate, bitrate, gop)`, then assign the fields you change, such as `config.codec` and the `config.qp` range. `gop` is a `NonZeroU32`.
- Fails `Encoder::new` for an odd or zero width or height.
