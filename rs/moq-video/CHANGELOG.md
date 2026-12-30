# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `capture::desktop()` lists what a source picker shows, in one call on macOS, Windows, and X11: the displays, the windows, and the apps that own them. Each `Window` says whether it is `minimized` and carries its `placements`: its rectangle clipped to each display it shows on, in that display's pixels. Each `App` has an id that survives a restart: the bundle identifier on macOS, the application user model id or executable path on Windows, and the `WM_CLASS` class on X11.
- `capture::icon(app, size)` returns an app's icon as straight-alpha RGBA scaled to fit `size`, or `None` when the app has none.
- `capture::Watch::desktop` and `capture::Watch::cameras` follow those lists, returning the whole list at once and again on each change, with each item's id unchanged while it stays listed. They hear of changes from the system: window events, display changes, and device notifications on Windows, X11 events, `/dev` and the PipeWire registry for Linux cameras, and AVFoundation for macOS cameras. macOS windows follow `WindowEvents::Relist` (a listing every `RELIST`) or `WindowEvents::Accessibility` (Accessibility notifications, with that permission).
- `Camera::kind` says what kind of camera it is (`CameraKind::BuiltIn`, `External`, `Phone`, or `Virtual`) where the system says, and `None` elsewhere: the device type and transport on macOS, the device container and bus on Windows, and the driver and USB removability on Linux, which a PipeWire node fronting a V4L2 device shares.
- X11 display and window capture honor `Config::width` and `Config::height`. Set `Config::preview` to fit a camera picture inside those bounds without stretching or enlarging it. Ordinary camera captures keep the selected mode. A requested camera frame rate caps delivery in either case. The README lists the cost of a picker preview on each desktop.

### Changed

- [**breaking**] `capture::displays()`, `capture::windows()`, and `capture::apps()` are one `capture::desktop()`, which lists all three as of one moment so every window's app and displays are listed beside it. Migrate by reading `desktop().await?.displays`, `.windows`, or `.apps`.
- [**breaking**] `Window::app` is the owning app's `App::id` rather than its name; find the name in `Desktop::apps`. `App::source` returns `Option<Source>`, `None` where app capture is unsupported (everywhere but macOS), since apps now list on Windows and X11 too.
- [**breaking**] `Display::width` and `Display::height` are the display's own pixels on macOS, where they were points, matching `Placement`.
- [**breaking**] Display ids name a monitor for as long as it stays connected, where they were enumeration indices that a newly connected monitor could reshuffle: the display's UUID on macOS, where the id was `N` or `display:N`, the graphics adapter's device path and the connector's target id on Windows (holding while the monitor sleeps and across reboots, though a monitor moved to another port gets a new id), where it was `display:N`, and `x11:<RandR monitor name>` on X11, where it was `x11:N`. A saved selector in the old form fails with `Error::SourceUnavailable` rather than opening another display; list again (`moq devices`) and save the new id.
- Windows lists minimized windows, and leaves out cloaked and untitled windows and the shell's desktop window. Windows display names are the monitor's name, such as "DELL U2720Q" or "Built-in Display", where they were the GDI device name.
- On a Wayland session, `capture::desktop()`, `capture::icon`, and `Watch::desktop` return `Error::Unsupported`, even with XWayland running: the system picker owns displays and windows there. An explicit `x11:` id still captures an XWayland source.


## [0.22.12](https://github.com/moq-dev/moq/compare/moq-video-v0.22.11...moq-video-v0.22.12) - 2026-12-26

### Added

- `render::Importer` hands back a frame's planes as `wgpu` textures to sample in a pass of your own, so an application compositing many videos draws them in one submission with no RGBA texture, submission, or completion thread per video. `Imported` carries the `planes`, their `Layout` and `Color`, and a `Keepalive` that `Importer::retain` holds until a submission finishes. Each video keeps its own `Upload` for CPU frames, and `render::Conversion` exports the YUV to RGB math as a uniform and a WGSL function. `Renderer` is built on it and starts its completion thread only once a frame needs one ([#13819](https://github.com/moq-dev/moq/issues/13819)).
- `capture::Cursor::Separate` leaves the mouse cursor out of the frames of a screen, window, or application capture and reports it beside them, so a viewer can draw the pointer without waiting for a frame. `capture::Stream::cursor` returns a `capture::cursor::Consumer` with the current shape, hotspot, and position in frame pixels, on the frames' timeline, and waits for each change. It works on Windows, macOS, X11, and Wayland desktops whose portal offers the metadata cursor mode (GNOME and KDE); elsewhere `capture::open` fails with `Error::Unsupported` and the reason. `encode::publish_capture` refuses it.
- `capture::Source::PortalSession` captures a stream on an XDG portal session the caller already started, such as a RemoteDesktop session, so one consent dialog covers seeing and controlling the screen. The caller describes the stream with `capture::portal::Stream`, implements `capture::portal::Remote` to open a PipeWire remote for each open, and keeps the session and its restore token. `Config::cursor` must match the session's cursor mode, or the open is `Error::Unsupported`. `capture::Stream::portal` reports the portal's description of any portal capture: its `mapping_id`, `position`, and `size` where the portal sent them.
- `frame::cuda::Frame::copy_to_device` copies a decoded NV12 frame into caller-owned CUDA memory at the caller's pitch, on the caller's stream, and returns once the copy has completed. It refuses a `Destination` too short or too narrow for the frame. `device_ordinal` names the frame's device.
- `encode::Rendition` builds without the `capture` feature, with `config` and `track` deriving a scaled rendition's encoder config and track name from the source's. `encode::Options::retain` keeps encoding an unwatched rendition, as an always-on capture does for its recent past, though a simulcast rung only while its grant funds it ([#13006](https://github.com/moq-dev/moq/issues/13006)), and `encode::Producer::name` reports the open encoder backend.
- `gpu::Monitor` reports one Linux GPU's codec sessions, memory, video engine load, model, and health the same way on NVIDIA, AMD, and Intel, keyed by the `frame::vulkan::Device` an external surface names. A value the driver does not report is `None`.

- *(video)* import planar GPU frames through a shared render::Importer ([#13961](https://github.com/moq-dev/moq/pull/13961))
- *(video)* reuse a buffer across CPU readbacks with Pending::wait_into ([#13957](https://github.com/moq-dev/moq/pull/13957))
- *(moq-video)* report the capture's cursor beside its frames ([#13509](https://github.com/moq-dev/moq/pull/13509))
- *(video)* report GPU capacity and health ([#13388](https://github.com/moq-dev/moq/pull/13388))
- *(video)* capture from the caller's portal session ([#13508](https://github.com/moq-dev/moq/pull/13508))
- *(moq-video)* adopt kodecs-vaapi 0.7's frame, encode and probe APIs ([#13506](https://github.com/moq-dev/moq/pull/13506))
- *(video)* encode H.264 on multiple threads with kodecs-h264 ([#13420](https://github.com/moq-dev/moq/pull/13420))
- *(video,cli)* retain unwatched simulcast rungs while funded ([#13333](https://github.com/moq-dev/moq/pull/13333))
- *(video)* name the driver's minimum when a picture is too small to encode ([#13121](https://github.com/moq-dev/moq/pull/13121))
- *(video)* warn once when kodecs-h264 encodes slower than real time ([#13088](https://github.com/moq-dev/moq/pull/13088))
- *(mux)* declare static jitter, framerate, and bitrate in the first catalog ([#12862](https://github.com/moq-dev/moq/pull/12862))
- *(video)* encode AV1 through VA-API ([#12846](https://github.com/moq-dev/moq/pull/12846))
- *(moq-video)* copy CUDA frames into caller-owned memory ([#13038](https://github.com/moq-dev/moq/pull/13038))
- *(publish)* serve JPEG thumbnails on demand from browser capture and moq CLI ([#12707](https://github.com/moq-dev/moq/pull/12707))
- *(moq-video)* add pure-Rust H.264 encoding and decoding with kodecs-h264 ([#12637](https://github.com/moq-dev/moq/pull/12637))

### Fixed

- The `kodecs-h264` decoder returns at most one picture per access unit and stops decoding one once a second picture comes out of it, counting each extra that comes out as lost. It used to queue every picture, so a publisher could make a viewer hold hundreds of full-size pictures with one frame of a few kilobytes ([#14160](https://github.com/moq-dev/moq/issues/14160)).
- `render::Renderer` refuses a CPU frame or output larger than the device's `max_texture_dimension_2d` with `Error::Unsupported`. wgpu used to panic, so a publisher could end a viewer's process with one oversized stream.
- An encoder opened mid-stream, such as a transcode rung's for a new viewer or a fetched group, no longer shows as a quality jump at the group boundary on OpenH264, NVENC (H.264 and H.265), and AMD VA-API (H.264 and H.265). Its rate control used to size the opening keyframe blind, up to 16 VMAF points below a running encoder's. It now codes the first picture once and discards it before the opening keyframe, which adds 5 ms at 240p and 32 ms at 720p on an Arm server's OpenH264 and up to 7 ms on a GPU. Intel VA-API and the other backends open as before.
- A portal capture of a virtual output on KDE, such as a headless KWin's, keeps the output's size. KWin resizes a virtual output to the size its consumer names, and the capture named 1920x1080.
- A PipeWire capture whose screen or camera is gone fails instead of being linked to another video source, such as a webcam in a screen's place.
- A VA-API encode that fails is an error instead of sending every later DMA-BUF of its format and modifier through the CPU; only a buffer the driver refuses does that. A failed scale likewise no longer rules out the next buffer like it.
- A decode that fails still delivers the pictures that came due before it, which `decode::Consumer` and `decode::Sink` hand over right away. VA-API used to drop them, along with the rest of a batch in which one picture did not download.
- NVDEC pictures still held for reordering when the stream changes size keep their own size and pixels. The new sequence used to replace the decoder before they were copied out, so they came back at the new size with the wrong picture ([#13292](https://github.com/moq-dev/moq/issues/13292)).

- *(video)* bound kodecs-h264 to one picture per access unit ([#14197](https://github.com/moq-dev/moq/pull/14197))
- *(video)* export textures in an explicit BT.601 or BT.709 color ([#14195](https://github.com/moq-dev/moq/pull/14195))
- *(video)* always drain CUDA before releasing a slot, and open NVENC converters lazily ([#14118](https://github.com/moq-dev/moq/pull/14118))
- *(video,audio)* disable default features on Apple objc2 bindings ([#14107](https://github.com/moq-dev/moq/pull/14107))
- *(video)* compile only the platform's own wgpu backend ([#14066](https://github.com/moq-dev/moq/pull/14066))
- *(audio)* start automatic playout at 40 ms and honor short fixed delays for pulled PCM ([#13912](https://github.com/moq-dev/moq/pull/13912))
- *(transcode)* give live and fetched open-GOP groups the same pictures ([#13904](https://github.com/moq-dev/moq/pull/13904))
- *(video)* declare the color space in Media Foundation H.264 SPS ([#13866](https://github.com/moq-dev/moq/pull/13866))
- *(video)* copy the parameter sets the VideoToolbox decoder keeps ([#13756](https://github.com/moq-dev/moq/pull/13756))
- *(video)* tear down the codec thread when an open is cancelled ([#13692](https://github.com/moq-dev/moq/pull/13692))
- *(mux,watch)* start live joins on a whole group that has time to arrive ([#13477](https://github.com/moq-dev/moq/pull/13477))
- *(video)* give up on MediaCodec only once it goes silent ([#13593](https://github.com/moq-dev/moq/pull/13593))
- *(moq-video)* decode NVDEC through kodecs-nvenc's safe decoder ([#13480](https://github.com/moq-dev/moq/pull/13480))
- *(moq-video)* pass the catalog's reorder depth to kodecs-h264 ([#13446](https://github.com/moq-dev/moq/pull/13446))
- *(moq-transcode)* abort transcoded groups that lost a picture ([#13191](https://github.com/moq-dev/moq/pull/13191))
- *(moq-video)* skip damaged V4L2 camera frames ([#13423](https://github.com/moq-dev/moq/pull/13423))
- *(transcode)* reset the decoder after a corrupt group instead of reopening it ([#13086](https://github.com/moq-dev/moq/pull/13086))
- *(video,cli,docs)* gate kodecs-h264 encode, split import raw, and clean up docs ([#13278](https://github.com/moq-dev/moq/pull/13278))
- *(ci)* repair the Nightly lint, capture, Windows and TSan media jobs ([#13156](https://github.com/moq-dev/moq/pull/13156))
- *(watch)* ease native video onto higher playout delays ([#12998](https://github.com/moq-dev/moq/pull/12998))
- *(moq-video)* carry on past damaged pictures in kodecs-h264 ([#13089](https://github.com/moq-dev/moq/pull/13089))
- *(video)* stop encoding unwatched simulcast rungs in Producer::write ([#12860](https://github.com/moq-dev/moq/pull/12860))
- *(moq-video)* shut down the Media Foundation encoder before releasing it ([#12996](https://github.com/moq-dev/moq/pull/12996))
- *(video)* correct stale dead_code expectations in backend tests ([#12963](https://github.com/moq-dev/moq/pull/12963))
- *(moq-video)* wait for MediaCodec input buffers instead of dropping frames ([#12798](https://github.com/moq-dev/moq/pull/12798))
- *(video)* confirm WGC window resizes against the live capture item ([#12755](https://github.com/moq-dev/moq/pull/12755))

### Other

- *(deps)* trim tokio/full and replace futures with futures-util ([#14207](https://github.com/moq-dev/moq/pull/14207))
- Keep catalog rendition ID and move track on mid-recording decoder changes in Rust importers ([#13992](https://github.com/moq-dev/moq/pull/13992))
- Consolidate tests in moq-audio, moq-video, moq-transcode, and moq-gst ([#13932](https://github.com/moq-dev/moq/pull/13932))
- *(video)* precompile nv12.wgsl and drop naga from vulkan-video ([#13939](https://github.com/moq-dev/moq/pull/13939))
- Stop using Min Age on moq-lite-07 and delete relay join-placement state ([#13632](https://github.com/moq-dev/moq/pull/13632))
- *(video)* run the MediaCodec encoder's unit tests in the merge gate ([#13690](https://github.com/moq-dev/moq/pull/13690))
- On-demand encoding does not pop between GoPs ([#13566](https://github.com/moq-dev/moq/pull/13566))
- Deprecate end-less group finish and write_frame across timed tracks ([#12885](https://github.com/moq-dev/moq/pull/12885))
- *(moq-video)* submit synthetic WGC frames and verify decoded color on Windows ([#11806](https://github.com/moq-dev/moq/pull/11806))
- *(moq-video)* close the kodecs API audit ([#13549](https://github.com/moq-dev/moq/pull/13549))
- *(moq-video)* adopt kodecs-v4l's safe V4L2 APIs ([#13483](https://github.com/moq-dev/moq/pull/13483))
- *(moq-video)* encode NVENC through kodecs-nvenc 0.6's safe encoder ([#13422](https://github.com/moq-dev/moq/pull/13422))
- *(moq-video)* note the default software H.264 fallback in the migration guides ([#13107](https://github.com/moq-dev/moq/pull/13107))
- *(moq-video)* run the WGC cursor and color tests on a 1024x768 desktop ([#12836](https://github.com/moq-dev/moq/pull/12836))
- *(video)* read thumbnail orientation without cloning the catalog ([#12815](https://github.com/moq-dev/moq/pull/12815))
- Static Hang catalogs and eager hinted sync.interval in moq-mux and @moq/publish ([#12313](https://github.com/moq-dev/moq/pull/12313))
- Add device-independent headless Y4M/WAV I/O and listener bandwidth adaptation to moq CLI ([#12736](https://github.com/moq-dev/moq/pull/12736))
- Enable clippy::allow_attributes across the Rust workspace ([#12704](https://github.com/moq-dev/moq/pull/12704))
- trim unused media and routing code and enforce Fallow checks ([#12768](https://github.com/moq-dev/moq/pull/12768))
- *(deps)* refresh Cargo dependencies and preserve the mDNS API ([#12697](https://github.com/moq-dev/moq/pull/12697))
- *(media)* replay audio and video decode lifecycles with klaw ([#12723](https://github.com/moq-dev/moq/pull/12723))
- Cooperatively stop moq import on Ctrl-C/SIGTERM and finish active tracks ([#12496](https://github.com/moq-dev/moq/pull/12496))

### Changed

- The `render` feature compiles only the platform's own `wgpu` backend: Metal on Apple platforms, DX12 on Windows, and Vulkan elsewhere. It used to enable every default `wgpu` feature, so no application could leave out GL or the unused shader writers. An application that turns off `wgpu`'s default features and draws through another backend now enables it on its own `wgpu` dependency, such as `gles` ([#14048](https://github.com/moq-dev/moq/issues/14048)).
- `encode::Producer::write` closes the encoder of a simulcast rung (`Options::lower`) while nobody watches it, as `capture` does, instead of encoding every frame its grant funds. The rung stays advertised, follows its grant without an encoder, and reopens on a keyframe for its next viewer, unless `Options::retain` keeps it encoding ([#12782](https://github.com/moq-dev/moq/issues/12782)).

## [0.22.11](https://github.com/moq-dev/moq/compare/moq-video-v0.22.10...moq-video-v0.22.11) - 2026-12-26

### Other

- updated the following local packages: hang, moq-mux

## [0.22.10](https://github.com/moq-dev/moq/compare/moq-video-v0.22.9...moq-video-v0.22.10) - 2026-12-25

### Fixed

- *(video)* copy the parameter sets the VideoToolbox decoder keeps

## [0.22.9](https://github.com/moq-dev/moq/compare/moq-video-v0.22.8...moq-video-v0.22.9) - 2026-12-24

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.22.8](https://github.com/moq-dev/moq/compare/moq-video-v0.22.7...moq-video-v0.22.8) - 2026-12-24

### Other

- updated the following local packages: kio, moq-net, hang, moq-mux

## [0.22.7](https://github.com/moq-dev/moq/compare/moq-video-v0.22.6...moq-video-v0.22.7) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.6](https://github.com/moq-dev/moq/compare/moq-video-v0.22.5...moq-video-v0.22.6) - 2026-12-22

### Other

- updated the following local packages: moq-mux

## [0.22.5](https://github.com/moq-dev/moq/compare/moq-video-v0.22.4...moq-video-v0.22.5) - 2026-12-20

### Fixed

- The VideoToolbox decoder returns pictures in presentation order. It used to return them in decode order, so a stream with B-frames played out of order on macOS and iOS. VideoToolbox hands each picture back as it decodes, so the backend now holds pictures as deep as the SPS lets the stream reorder (none for a stream that cannot), releases them by timestamp, and returns the rest at a flush. A catalog `reorder` bounds that depth, which keeps VideoToolbox's own H.264 (whose SPS declares no depth, inferring the whole buffer) from being held back. It refuses an unscaled timestamp, which has no time to order by.
- On macOS and iOS, `decode::Sink` and `encode::Sink` run the codec on their own thread, as on other platforms, so several VideoToolbox decodes or encodes no longer starve the executor that drives them ([#10335](https://github.com/moq-dev/moq/issues/10335)). The executor's share of a 1080p60 picture fell from 72-555 µs to 17-37 µs on an M4. Dropping a `decode::Sink` there returns at once, and the codec tears down on its own thread. Dropping an `encode::Sink` still waits for its teardown, so an encoder-session budget stays exact. Apple sinks now refuse every call after a cancelled one, as other platforms already did.

### Added

- `decode::Consumer::delay()` reports the target estimated from encoded arrivals. A latest join reaches back by this target, normally 100 ms at startup. Set `decode::Options::estimate` to false to use the requested minimum alone. A minimum beyond the track's maximum age is refused.

- `encode::Config::frame_drops` decides whether rate control may drop a frame to hold the cap: `FrameDrops::Allowed` (the default) keeps each backend's behavior, and `FrameDrops::Never` codes every frame, letting the stream run over the cap while a scene needs more than the cap at the coarsest quantizer `Config::qp` allows. `Never` is a guarantee: openh264 turns its frame skipping off, VideoToolbox keeps its average bitrate and leaves off the data-rate limit it drops frames to hold (measured rather than documented, and it keeps any `Qp::max` ceiling, which an M5 Pro never dropped a frame under), V4L2 disables the driver's frame-skip mode, and VA-API and NVENC never drop. A backend that cannot confirm it refuses to open: Media Foundation and MediaCodec always, and V4L2 on a driver without a frame-skip control. `Backend::Auto` then falls past it (to openh264 on Android), `Backend::Hardware` fails when no hardware confirms, and a named backend fails with the reason. `encode::Applied::frame_drops` reports what the backend rules out, `Never` from VA-API and NVENC whatever was asked.

### Changed

- The Windows Media Foundation encoder names the hardware MFT it opened in its `opened encoder` log, in `encode::Applied::controls`, and in an activation failure, so a host with more than one GPU shows whose encoder ran.

## [0.22.4](https://github.com/moq-dev/moq/compare/moq-video-v0.22.3...moq-video-v0.22.4) - 2026-12-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.22.3](https://github.com/moq-dev/moq/compare/moq-video-v0.22.2...moq-video-v0.22.3) - 2026-12-11

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.22.2](https://github.com/moq-dev/moq/compare/moq-video-v0.22.1...moq-video-v0.22.2) - 2026-12-08

### Other

- updated the following local packages: moq-net, hang, kio, moq-mux

## [0.22.1](https://github.com/moq-dev/moq/compare/moq-video-v0.22.0...moq-video-v0.22.1) - 2026-12-07

### Other

- updated the following local packages: moq-mux

## [0.22.0](https://github.com/moq-dev/moq/compare/moq-video-v0.1.25...moq-video-v0.22.0) - 2026-12-06

### Added

- `decode::Consumer::from_binding` subscribes to a rendition through a `moq_mux::Binding`, which follows a cold on-demand claim onto the job it started.

### Fixed

- The openh264 decoder outputs a Main or High H.264 picture as soon as it decodes when the SPS rules reordering out (picture order count type 2, or a VUI `max_num_reorder_frames` of 0). openh264 used to hold each such picture until the next access unit arrived, a frame interval of decode latency (50 ms at 20 fps) for streams from hardware encoders such as VA-API.
- The VA-API backend no longer holds every H.264 picture until the next access unit arrives: a stream without B-frames comes out as it decodes, which took a frame interval off decode latency (100 ms at 10 fps).
- NVIDIA transcodes no longer serialize the whole GPU: NVDEC skips the multi-millisecond decoder-caps query when a flush's new parser keeps the decoder, decoded frames reuse pooled device memory instead of a `cuMemAlloc` and `cuMemFree` each, and each NVENC session scales CUDA frames into one input it registers once and reuses one output bitstream, where it used to allocate, register, and free all of them per frame.
- A V4L2 camera that opens and never delivers a frame no longer blocks its capture thread forever: reads time out after a second, so dropping the `capture::Stream` stops the thread and closes the device promptly.
- The PipeWire camera listing hides nodes that offer no format the backend converts, such as an IR camera with only GREY, as the V4L2 listing already does.
- `capture::cameras()` lists a webcam once with the `pipewire` feature: the dedupe read `api.v4l2.path`, which a PipeWire registry global lacks, and now reads `object.path`.
- A PipeWire camera that another client already runs opens and captures, sharing that client's mode, where it used to time out waiting for a format or a frame.
- The `pipewire` feature builds next to GUI toolkits that use ashpd's `async-io` backend, such as GPUI. moq-video now uses that backend too, since ashpd refuses to build with both. The portal calls still work under tokio, because zbus runs the D-Bus connection on its own thread.
- On Windows, resizing a GPU frame along one axis only, such as 1920x1080 to 640x1080, scales on the CPU. The Direct3D 11 video processor corrupted those on an NVIDIA RTX 500: a doubled first row, or a wrong picture when only the height changed.
- Windows Graphics Capture (WGC) no longer crashes on a later capture after a refused attempt. A hidden or minimized window returns `Error::SourceUnavailable` before the first frame and pauses an established capture. Closing the window ends capture with `Error::SourceUnavailable` ([#10168](https://github.com/moq-dev/moq/pull/10168)).
- For static content, WGC repeats the last frame every 250 ms or at the configured frame interval, whichever is longer ([#8973](https://github.com/moq-dev/moq/pull/8973)).
- The Media Foundation encoder rejects unsupported frame sizes when it opens, so `Backend::Auto` can try another encoder before the first frame ([#10565](https://github.com/moq-dev/moq/pull/10565)).
- Windows capture devices are listed on a fresh thread so WASAPI audio enumeration can no longer leave the thread in a COM mode that prevents Media Foundation from listing cameras ([#10566](https://github.com/moq-dev/moq/pull/10566)).
- Windows display and window capture (WGC) honors `capture::Config::width` and `height`, as ScreenCaptureKit does: it scales on the GPU while it converts to NV12, where it used to convert every frame at the full screen size and leave the scaling to the caller.
- The Media Foundation encoder hands out each access unit as it is encoded: after a frame goes in, `encode` waits for that frame's output, unless the MFT already asks for more input. It used to collect only output already queued when the frame went in, so every frame came out a frame interval late (50 ms at 20 fps on an NVIDIA RTX 500). An MFT that asks for the next frame before handing this one out, because it holds a frame for the next one or takes several inputs ahead, hands it out with a later call, without the encode call waiting for it.

### Added

- `encode::Config::qp` bounds the quantizer the rate control may pick on every encoder backend, through `encode::Qp { min, max }`. The floor (`min`) defaults to each backend's own and lets the rate control code finer when the cap allows; the ceiling (`max`) is unset by default, and a frame the cap cannot code that finely spends past the cap instead of blurring, except that openh264 both skips frames and runs somewhat over the cap (12% over it on noise at QP 34) and VideoToolbox may drop frames. openh264 refuses a ceiling below 12, the finest it codes, VA-API a ceiling of 0, and Media Foundation a bound the caller set outside the range its encoder advertises, all at open. A ceiling below a backend's floor lowers it, except where the backend cannot hold the ceiling. A ceiling keeps a still screen sharp across keyframes: at 640x360, QP 34 took VA-API's second keyframe of a still, detailed picture from 12 KB to 87 KB on an Intel Meteor Lake iGPU, and Media Foundation's from 11 KB at 13 dB PSNR to 89 KB at 29 dB on an NVIDIA RTX 500. openh264, VideoToolbox, Media Foundation, NVENC, VA-API, and V4L2 apply the bounds, and MediaCodec requests them (Android 12 and later). `Applied`'s controls name the bounds that took effect.
- `capture::portal::Selection::restore_token` watches the portal restore token (`RestoreTokenConsumer::changed` reports the latest token, or `None` once cleared, coalescing changes in between), and `with_restore_token` seeds one, so a caller can persist a screen-cast grant across processes and skip the picker on a compositor that keeps grants. `RestoreToken` redacts itself in `Debug` output.
- `encode::Config::resize` scales a frame at another size inside the encoder, so a `Sink` does it on its own thread rather than the caller's.
- `decode::Consumer::arrival` reports when the access unit behind the latest picture read landed in the cache, the video counterpart of `moq_audio::decode::Consumer::arrival`. Pictures a decoder reorders or holds back keep their own access unit's arrival, so a player can tell network delay from decode delay.
- The listing types derive `PartialEq` and `Eq`.

### Changed

- [**breaking**] `encode::Kind` and `decode::Kind` are now `encode::Backend` and `decode::Backend`, as in `moq-audio`, and the `encode::Config`, `decode::Config`, and `encode::Capture` field `kind` is now `backend`.
- [**breaking**] `Error::Render` and `Error::Codec` carry the message as a `String`, and `Error` no longer converts from `anyhow::Error`, so `anyhow` is out of the public API.
- [**breaking**] `decode::Read` and its `Gap` and `End` variants are `#[non_exhaustive]`, and `Read::Gap::duration` is a `std::time::Duration`.
- [**breaking**] `Frame::new` takes `(timestamp, surface)` and `encode::Encoded::new` takes `(timestamp, payload, keyframe)`, in field order.
- `decode::Consumer::options`, `max_delay`, and `set_max_delay` match `moq_audio::decode::Consumer`: a player moves the subscription's max delay mid-stream.
- The ScreenCast portal grant now lasts until the user revokes it (`PersistMode::ExplicitlyRevoked`) instead of ending with the process, so a persisted restore token can skip the picker in a later process on a compositor that keeps grants.
- With the `pipewire` feature, `capture::cameras()` lists a webcam that a PipeWire node fronts as `pipewire:<node name>`, ahead of the V4L2 devices, instead of as `/dev/videoN`, since PipeWire shares the camera while V4L2 holds it exclusively. A `/dev/videoN` id still opens V4L2.
- With the `pipewire` feature, `Source::Camera(None)` opens PipeWire's default camera outside a sandbox when PipeWire lists a camera, and `/dev/video0` otherwise.
- [**breaking**] `encode::Producer::new` and `with_track` take a `moq_mux::catalog::Reserved` instead of the catalog, so a caller declares the encoder's GOP with `reserve().with_timeline_hint(gop)`.
- [**breaking**] `encode::Config`, `decode::Config`, `resize::Config`, and `encode::Capture` pick hardware with one `device: Device` field, present on every platform and feature set, in place of the `cfg`-gated `vaapi` and `v4l2` paths. `Device::Render` also places NVENC and NVDEC on the NVIDIA GPU behind the node, where they used to open CUDA device 0, and a named node steers automatic backend selection to the backends that drive it.
- [**breaking**] `capture::Config::cursor` is a `capture::Cursor` (`Drawn`, the default, or `Hidden`) instead of a bool, and `capture::Mode` is `#[non_exhaustive]`.
- The Media Foundation encoder runs peak-constrained VBR with the bitrate as its peak where the hardware MFT lists that mode, and CBR at the bitrate otherwise, with a quantizer floor and a three-frame buffer where the MFT supports them, so a calm scene can spend less than the cap. `Applied::controls` reports which it got, and a rate change the MFT refuses is an error.
- Reads H.264 with kodecs-h264 0.3, now MIT OR Apache-2.0, and drives VA-API with kodecs-vaapi 0.3. The VA-API H.264 decoder refuses the slices of a sequence outside progressive 8-bit 4:2:0, or beyond its level's limits, and resumes at a sequence it decodes, and a malformed NAL unit fails its access unit instead of ending it early. The VA-API encoder's rate controller picks quantizers from 24 to 51 unless `Config::qp` moves them. The VA-API H.264 encoder refuses a frame outside the driver's size limits by name, and picks a higher level for a frame too wide or tall for the one its area fits.

## [0.1.25](https://github.com/moq-dev/moq/compare/moq-video-v0.1.24...moq-video-v0.1.25) - 2026-12-01

### Other

- updated the following local packages: moq-nvenc, moq-v4l

## [0.1.24](https://github.com/moq-dev/moq/compare/moq-video-v0.1.23...moq-video-v0.1.24) - 2026-11-23

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.23](https://github.com/moq-dev/moq/compare/moq-video-v0.1.22...moq-video-v0.1.23) - 2026-11-11

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.22](https://github.com/moq-dev/moq/compare/moq-video-v0.1.21...moq-video-v0.1.22) - 2026-11-08

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.21](https://github.com/moq-dev/moq/compare/moq-video-v0.1.20...moq-video-v0.1.21) - 2026-11-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.20](https://github.com/moq-dev/moq/compare/moq-video-v0.1.19...moq-video-v0.1.20) - 2026-11-03

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.19](https://github.com/moq-dev/moq/compare/moq-video-v0.1.18...moq-video-v0.1.19) - 2026-11-03

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.1.18](https://github.com/moq-dev/moq/compare/moq-video-v0.1.17...moq-video-v0.1.18) - 2026-10-30

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.1.17](https://github.com/moq-dev/moq/compare/moq-video-v0.1.16...moq-video-v0.1.17) - 2026-10-28

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.16](https://github.com/moq-dev/moq/compare/moq-video-v0.1.15...moq-video-v0.1.16) - 2026-10-22

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.1.15](https://github.com/moq-dev/moq/compare/moq-video-v0.1.14...moq-video-v0.1.15) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.14](https://github.com/moq-dev/moq/compare/moq-video-v0.1.13...moq-video-v0.1.14) - 2026-10-16

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.13](https://github.com/moq-dev/moq/compare/moq-video-v0.1.12...moq-video-v0.1.13) - 2026-10-14

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.12](https://github.com/moq-dev/moq/compare/moq-video-v0.1.11...moq-video-v0.1.12) - 2026-10-13

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.11](https://github.com/moq-dev/moq/compare/moq-video-v0.1.10...moq-video-v0.1.11) - 2026-10-11

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.10](https://github.com/moq-dev/moq/compare/moq-video-v0.1.9...moq-video-v0.1.10) - 2026-10-05

### Other

- updated the following local packages: moq-net, hang, moq-mux

## [0.1.9](https://github.com/moq-dev/moq/compare/moq-video-v0.1.8...moq-video-v0.1.9) - 2026-10-03

### Added

- *(video)* capture Windows displays and windows with WGC ([#4665](https://github.com/moq-dev/moq/pull/4665))

## [0.1.8](https://github.com/moq-dev/moq/compare/moq-video-v0.1.7...moq-video-v0.1.8) - 2026-09-30

### Fixed

- *(video)* list V4L2 cameras once with PipeWire ([#4488](https://github.com/moq-dev/moq/pull/4488))
- *(video)* guard portal sessions during negotiation ([#4492](https://github.com/moq-dev/moq/pull/4492))
- *(video)* re-anchor native capture above its last timestamp ([#4418](https://github.com/moq-dev/moq/pull/4418))

### Other

- compile the Windows, macOS, and OBS plugin code on every PR ([#4370](https://github.com/moq-dev/moq/pull/4370))

## [0.1.7](https://github.com/moq-dev/moq/compare/moq-video-v0.1.6...moq-video-v0.1.7) - 2026-09-27

### Fixed

- *(video)* keep the CUDA context alive until the NVDEC decoder is destroyed ([#4290](https://github.com/moq-dev/moq/pull/4290))

## [0.1.6](https://github.com/moq-dev/moq/compare/moq-video-v0.1.5...moq-video-v0.1.6) - 2026-09-26

### Added

- *(moq-mux)* catalog delay measures cross-rendition encoder lateness ([#4170](https://github.com/moq-dev/moq/pull/4170))

### Other

- rename CLAUDE.md to AGENTS.md ([#4235](https://github.com/moq-dev/moq/pull/4235))

## [0.1.5](https://github.com/moq-dev/moq/compare/moq-video-v0.1.4...moq-video-v0.1.5) - 2026-09-26

### Fixed

- *(nvenc)* commit rate changes and cleanup only once the driver accepts ([#4146](https://github.com/moq-dev/moq/pull/4146))

## [0.1.4](https://github.com/moq-dev/moq/compare/moq-video-v0.1.3...moq-video-v0.1.4) - 2026-09-25

### Other

- *(capture)* drive native capture through clock edge cases in CI ([#4125](https://github.com/moq-dev/moq/pull/4125))

## [0.1.3](https://github.com/moq-dev/moq/compare/moq-video-v0.1.2...moq-video-v0.1.3) - 2026-09-25

### Added

- *(mux)* measure encoder flush jitter per rendition ([#3940](https://github.com/moq-dev/moq/pull/3940))

## [0.1.2](https://github.com/moq-dev/moq/compare/moq-video-v0.1.1...moq-video-v0.1.2) - 2026-09-25

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.1.1](https://github.com/moq-dev/moq/compare/moq-video-v0.1.0...moq-video-v0.1.1) - 2026-09-24

### Added

- *(moq-video)* one VAAPI render node for encode, decode and resize ([#4023](https://github.com/moq-dev/moq/pull/4023))

## [0.0.27](https://github.com/moq-dev/moq/compare/moq-video-v0.0.26...moq-video-v0.0.27) - 2026-09-23

### Fixed

- *(ci)* repair nightly builds hidden behind the first failure ([#3956](https://github.com/moq-dev/moq/pull/3956))

## [0.0.26](https://github.com/moq-dev/moq/compare/moq-video-v0.0.25...moq-video-v0.0.26) - 2026-09-23

### Added

- *(video)* fork v4l in-tree with checked-in V4L2 bindings ([#3867](https://github.com/moq-dev/moq/pull/3867))
- *(video)* GPU color conversion and NVENC for imported Vulkan frames ([#3869](https://github.com/moq-dev/moq/pull/3869))
- *(video)* [**breaking**] type the group configuration and make cut fallible ([#3876](https://github.com/moq-dev/moq/pull/3876))
- preserve video capture timing ([#3849](https://github.com/moq-dev/moq/pull/3849))
- *(video)* import retained Vulkan images into CUDA ([#3836](https://github.com/moq-dev/moq/pull/3836))
- *(net)* [**breaking**] simplify origin scoping ([#3804](https://github.com/moq-dev/moq/pull/3804))
- *(hang)* [**breaking**] unify catalog APIs ([#3813](https://github.com/moq-dev/moq/pull/3813))
- *(net)* [**breaking**] slim the moq-net public surface ([#3779](https://github.com/moq-dev/moq/pull/3779))
- *(net)* [**breaking**] announce prefixes on every wire; consumers read paths ([#3770](https://github.com/moq-dev/moq/pull/3770))
- [**breaking**] borrow publisher finish so abort can still run ([#3714](https://github.com/moq-dev/moq/pull/3714))
- *(hang)* [**breaking**] timelines only move forward ([#3711](https://github.com/moq-dev/moq/pull/3711))

### Fixed

- *(video)* compile the macOS capture backends after the Frame reshape ([#3877](https://github.com/moq-dev/moq/pull/3877))
- *(nvenc)* [**breaking**] make driver loading fallible ([#3838](https://github.com/moq-dev/moq/pull/3838))
- *(video)* convert CUDA device UUID bytes portably ([#3861](https://github.com/moq-dev/moq/pull/3861))
- *(nvenc)* [**breaking**] retain resources through completion ([#3835](https://github.com/moq-dev/moq/pull/3835))
- *(video)* [**breaking**] confine synchronous codecs to their thread ([#3837](https://github.com/moq-dev/moq/pull/3837))
- *(moq-audio,moq-video)* build capture and Android again, and gate both on PRs ([#3850](https://github.com/moq-dev/moq/pull/3850))
- *(net)* drop origin source track when last reader leaves

### Other

- *(rs)* read constant-size chunks with as_chunks ([#3899](https://github.com/moq-dev/moq/pull/3899))
- *(deps)* bump the cargo group with 3 updates ([#3905](https://github.com/moq-dev/moq/pull/3905))
- *(video)* validate the GPU conversion and NVENC path on NVIDIA hardware ([#3890](https://github.com/moq-dev/moq/pull/3890))
- *(quest)* complete the media release review ([#3878](https://github.com/moq-dev/moq/pull/3878))
- *(video)* [**breaking**] separate decoder output from subscription policy ([#3875](https://github.com/moq-dev/moq/pull/3875))
- Unify mux track and rendition ownership ([#3857](https://github.com/moq-dev/moq/pull/3857))
- Make media backends optional ([#3839](https://github.com/moq-dev/moq/pull/3839))
- *(video)* [**breaking**] type frame conversions ([#3846](https://github.com/moq-dev/moq/pull/3846))
- *(mux)* [**breaking**] share media rate policy ([#3840](https://github.com/moq-dev/moq/pull/3840))
- *(net)* [**breaking**] return the next deadline from driver polls ([#3828](https://github.com/moq-dev/moq/pull/3828))
- *(net)* [**breaking**] drive time and cache cleanup explicitly ([#3825](https://github.com/moq-dev/moq/pull/3825))
- Merge origin/main into dev
- Merge remote-tracking branch 'origin/main' into merge-main-into-dev-20260914

### Added

- Import retained Vulkan RGBA8 slots into CUDA with explicit timeline synchronization.
- `frame::cuda::Converter` converts imported Vulkan RGBA8/BGRA8 frames to NV12 on the GPU from a
  bounded buffer pool, and `cuda::Frame::resize` scales them there; `vulkan::Image::bgra8` declares
  the other channel order.

### Changed

- [**breaking**] OpenH264 is now the default `openh264` feature, rendering is
  opt-in, and the deprecated `nvenc` and `nvdec` feature aliases are removed.
- [**breaking**] `encode::Producer::finish` borrows (`&mut self`) instead of consuming, so a later
  `abort(self)` can still run after a clean end.
- [**breaking**] Frame resize and RGB/BGRA conversion each have one configured
  operation: `resize(size, config)`, `to_rgba(config)`, and `to_bgra(config)`.
- [**breaking**] `Surface::into_i420` returns typed `I420`, preserving its size,
  color, and allocation. Use `I420::into_data` to extract packed bytes.
- [**breaking**] `I420::new` and `I420::len` take `Size`; `Frame` and
  `encode::Encoded` are non-exhaustive and remain constructible through `new`.
- [**breaking**] `decode::Config` describes only the decoder: `kind`, a
  native-or-CPU `output`, and a best-effort `scale_hint`. `decode::Consumer`
  takes `decode::Options`, which carries the subscription's `start` and
  `max_age` beside the decoder config. `gpu_frames` and
  `resize::Acceleration` are replaced by `moq_video::Output`, which
  `resize::Config::output` shares.
- [**breaking**] `encode::Config::gop` is the non-exhaustive `encode::Gop`
  enum (`Gop::Keyframe { interval }`, `Gop::keyframe_every(duration, rate)`)
  instead of a bare `u32`; an interval of 0 is refused with `Error::InvalidGop`.
- [**breaking**] `Encoder::keyframe` and `Sink::keyframe` are `cut()` and
  return `Result`; a backend that cannot force a group boundary refuses at
  open with `Error::CutUnsupported`.
- [**breaking**] Frame rates are the reduced rational `moq_video::Rate`
  (`encode::Config::new(width, height, rate)`, `capture::Config::framerate`),
  and capture reads return timestamped `Frame`s stamped before queue
  replacement rather than bare `Surface`s.
- [**breaking**] `encode::rate::{Policy, Control}` moved to `moq_mux::rate`.
- [**breaking**] The synchronous `encode::Encoder` and `decode::Decoder` are
  `!Send` and `!Sync`; the async `Sink` and `Consumer` stay `Send` and own
  codec execution.
- [**breaking**] `RateError` is non-exhaustive.

## [0.0.25](https://github.com/moq-dev/moq/compare/moq-video-v0.0.24...moq-video-v0.0.25) - 2026-09-17

### Other

- updated the following local packages: moq-net, moq-mux, hang

## [0.0.24](https://github.com/moq-dev/moq/compare/moq-video-v0.0.23...moq-video-v0.0.24) - 2026-09-13

### Added

- *(moq-video)* convert a surface by reference, and to BGRA ([#3593](https://github.com/moq-dev/moq/pull/3593))
- *(moq-video)* list the modes a V4L2 camera reports ([#3569](https://github.com/moq-dev/moq/pull/3569))

### Fixed

- *(moq-video)* cap NVENC keyframes with a single-frame VBV ([#3609](https://github.com/moq-dev/moq/pull/3609))
- *(moq-video)* report backend selection, and name every backend publicly ([#3567](https://github.com/moq-dev/moq/pull/3567))
- *(moq-video)* stop a dead codec session and a failed flush from spinning a reader ([#3568](https://github.com/moq-dev/moq/pull/3568))
- *(moq-video,moq-audio)* open a decoder at the live edge ([#3565](https://github.com/moq-dev/moq/pull/3565))

### Other

- *(moq-video)* decode H.264 bitstreams this crate did not produce ([#3570](https://github.com/moq-dev/moq/pull/3570))

### Added

- *(moq-video)* `Surface::to_bgra` and `to_bgra_with`, the same conversion as
  `to_rgba` with red and blue exchanged, for the toolkits that want that order
- *(moq-video)* `Surface::to_rgba` and `to_rgba_with`, which borrow the surface
  where `into_rgba` consumed it
- *(moq-video)* `Surface::to_i420` is public, the borrowing counterpart to
  `into_i420`

### Fixed

- `encode::Producer` carries a rendition's `label` into the catalog. It copied the config into hints
  field by field and had no case for the new field.

## [0.0.23](https://github.com/moq-dev/moq/compare/moq-video-v0.0.22...moq-video-v0.0.23) - 2026-09-09

### Added

- *(moq-video)* add the VAAPI H.264 decoder and import its pictures zero-copy ([#3331](https://github.com/moq-dev/moq/pull/3331))
- *(moq-video)* add the Android MediaCodec encoder and decoder ([#3354](https://github.com/moq-dev/moq/pull/3354))
- *(moq-video)* add the V4L2 stateful M2M hardware encoder and decoder ([#3332](https://github.com/moq-dev/moq/pull/3332))
- *(audio,video)* compile the device, render, and VAAPI code by default ([#3353](https://github.com/moq-dev/moq/pull/3353))

### Fixed

- *(moq-video)* pick the V4L2 mode nearest the requested resolution ([#3355](https://github.com/moq-dev/moq/pull/3355))
- *(moq-video)* stop openh264 leaking its picture pool, and survive a lost picture ([#3357](https://github.com/moq-dev/moq/pull/3357))
- *(rs)* compile the lib tests at --no-default-features ([#3397](https://github.com/moq-dev/moq/pull/3397))
- *(moq-audio)* treat a media gap as a hole rather than a splice ([#3386](https://github.com/moq-dev/moq/pull/3386))
- *(moq-video)* end the stream when an AVFoundation camera goes away ([#3382](https://github.com/moq-dev/moq/pull/3382))
- *(moq-video)* decode an avc1 track with no avcC as Annex-B ([#3388](https://github.com/moq-dev/moq/pull/3388))
- *(video)* hold window capture through a minimize and settle a resize ([#3374](https://github.com/moq-dev/moq/pull/3374))
- *(moq-video)* name the libspa transfer functions older headers lack ([#3387](https://github.com/moq-dev/moq/pull/3387))
- *(moq-video)* print GPU-composited windows instead of copying a black DC ([#3370](https://github.com/moq-dev/moq/pull/3370))
- *(moq-video)* compile the Windows test target, and gate it nightly ([#3391](https://github.com/moq-dev/moq/pull/3391))
- *(moq-video)* end X11 window capture when the window is destroyed ([#3383](https://github.com/moq-dev/moq/pull/3383))

### Other

- make the agent guides minimal and situational ([#3469](https://github.com/moq-dev/moq/pull/3469))
- take every feature that needs a library or libclang at build time off the defaults ([#3464](https://github.com/moq-dev/moq/pull/3464))
- *(moq-audio,moq-cli)* assert publish_capture stays Send off macOS ([#3433](https://github.com/moq-dev/moq/pull/3433))

## [0.0.22](https://github.com/moq-dev/moq/compare/moq-video-v0.0.21...moq-video-v0.0.22) - 2026-09-02

### Fixed

- *(video)* compile the PipeWire render test ([#3341](https://github.com/moq-dev/moq/pull/3341))

## [0.0.21](https://github.com/moq-dev/moq/compare/moq-video-v0.0.20...moq-video-v0.0.21) - 2026-09-01

### Added

- *(video)* complete native screen capture ([#3244](https://github.com/moq-dev/moq/pull/3244))
- *(video)* add packed RGBA surface exit ([#3236](https://github.com/moq-dev/moq/pull/3236))

### Fixed

- *(moq-video)* mark capture idle gaps ([#3214](https://github.com/moq-dev/moq/pull/3214))

### Other

- *(video)* exercise PipeWire DMA-BUF rendering ([#3228](https://github.com/moq-dev/moq/pull/3228))
- *(rs)* point shared dependencies at [workspace.dependencies] ([#3098](https://github.com/moq-dev/moq/pull/3098))

## [0.0.20](https://github.com/moq-dev/moq/compare/moq-video-v0.0.19...moq-video-v0.0.20) - 2026-08-26

### Added

- *(moq-gst)* select media container for sink pads ([#2997](https://github.com/moq-dev/moq/pull/2997))

### Fixed

- *(video)* warn when Auto selects software encoding ([#3054](https://github.com/moq-dev/moq/pull/3054))

## [0.0.19](https://github.com/moq-dev/moq/compare/moq-video-v0.0.18...moq-video-v0.0.19) - 2026-08-24

### Added

- *(moq-ffi)* expose raw video track demand ([#3013](https://github.com/moq-dev/moq/pull/3013))

## [0.0.18](https://github.com/moq-dev/moq/compare/moq-video-v0.0.17...moq-video-v0.0.18) - 2026-08-20

### Added

- *(video)* give the bindings the NVIDIA codecs, and warn when Auto falls to software ([#2950](https://github.com/moq-dev/moq/pull/2950))
- *(video)* render PipeWire DMA-BUF frames ([#2839](https://github.com/moq-dev/moq/pull/2839))

### Fixed

- *(video)* validate PipeWire chunk ranges and accept NV12 ([#2871](https://github.com/moq-dev/moq/pull/2871))

## [0.0.17](https://github.com/moq-dev/moq/compare/moq-video-v0.0.16...moq-video-v0.0.17) - 2026-08-14

### Added

- *(libmoq)* declare the catalog container for manually authored renditions ([#2805](https://github.com/moq-dev/moq/pull/2805))

## [0.0.16](https://github.com/moq-dev/moq/compare/moq-video-v0.0.15...moq-video-v0.0.16) - 2026-08-13

### Added

- *(moq-video)* advertise the catalog rendition before the first keyframe ([#2768](https://github.com/moq-dev/moq/pull/2768))

### Fixed

- *(release)* repair native package releases ([#2731](https://github.com/moq-dev/moq/pull/2731))
- *(moq-ffi)* support iOS simulator builds ([#2710](https://github.com/moq-dev/moq/pull/2710))

## [0.0.15](https://github.com/moq-dev/moq/compare/moq-video-v0.0.14...moq-video-v0.0.15) - 2026-08-07

### Added

- *(cli)* add moq play ([#2697](https://github.com/moq-dev/moq/pull/2697))

## [0.0.14](https://github.com/moq-dev/moq/compare/moq-video-v0.0.13...moq-video-v0.0.14) - 2026-08-06

### Added

- *(hang)* declare a configurable 30s retention on media tracks, and fix relayed cache misses ([#2615](https://github.com/moq-dev/moq/pull/2615))

### Fixed

- *(libmoq)* unbreak the Linux C link list, and make VAAPI opt-in ([#2669](https://github.com/moq-dev/moq/pull/2669))

## [0.0.13](https://github.com/moq-dev/moq/compare/moq-video-v0.0.12...moq-video-v0.0.13) - 2026-08-05

### Added

- *(bindings)* publish raw video with a native encoder ([#2608](https://github.com/moq-dev/moq/pull/2608))
- *(moq-video)* resize Direct3D11 textures on the GPU ([#2601](https://github.com/moq-dev/moq/pull/2601))

### Fixed

- *(moq-video)* reject unrepresentable sizes, and unbreak the macOS build ([#2648](https://github.com/moq-dev/moq/pull/2648))
- *(moq-video)* unbreak the d3d11-resize-probe example on Windows ([#2638](https://github.com/moq-dev/moq/pull/2638))

## [0.0.12](https://github.com/moq-dev/moq/compare/moq-video-v0.0.11...moq-video-v0.0.12) - 2026-08-03

### Fixed

- *(moq-video)* keep Media Foundation decoded frames on the GPU, and stop losing frames at group boundaries ([#2584](https://github.com/moq-dev/moq/pull/2584))

## [0.0.11](https://github.com/moq-dev/moq/compare/moq-video-v0.0.10...moq-video-v0.0.11) - 2026-07-29

### Added

- *(moq-video)* render decoded frames on the GPU, and carry color spaces end to end ([#2552](https://github.com/moq-dev/moq/pull/2552))

## [0.0.10](https://github.com/moq-dev/moq/compare/moq-video-v0.0.9...moq-video-v0.0.10) - 2026-07-25

### Added

- *(moq-video)* resize pixel buffers on hardware ([#2512](https://github.com/moq-dev/moq/pull/2512))

### Other

- *(deps)* bump the cargo group across 1 directory with 2 updates ([#2455](https://github.com/moq-dev/moq/pull/2455))
- *(moq-video)* [**breaking**] one raw Frame type, and carry timestamps through encode ([#2503](https://github.com/moq-dev/moq/pull/2503))

## [0.0.9](https://github.com/moq-dev/moq/compare/moq-video-v0.0.8...moq-video-v0.0.9) - 2026-07-24

### Added

- *(capture)* enumerate Linux and Windows sources ([#2486](https://github.com/moq-dev/moq/pull/2486))
- *(moq-mux,moq-boy)* mark discontinuities, and never time a sample across one ([#2475](https://github.com/moq-dev/moq/pull/2475))

### Other

- *(moq-video)* bump moq-vaapi to 0.0.3 (dlopen libva) ([#2465](https://github.com/moq-dev/moq/pull/2465))

### Added

- List V4L2 and Media Foundation cameras on Linux and Windows, and list DXGI
  displays on Windows, using identifiers accepted by `capture::Source`.

## [0.0.8](https://github.com/moq-dev/moq/compare/moq-video-v0.0.7...moq-video-v0.0.8) - 2026-07-23

### Other

- *(rust)* pin the toolchain and correct the MSRV claims ([#2462](https://github.com/moq-dev/moq/pull/2462))

## [0.0.7](https://github.com/moq-dev/moq/compare/moq-video-v0.0.6...moq-video-v0.0.7) - 2026-07-22

### Added

- *(moq-video)* [**breaking**] adapt the encoder bitrate to the congestion-control estimate ([#2303](https://github.com/moq-dev/moq/pull/2303))
- *(capture)* macOS window/app/system-audio sources and device enumeration ([#2293](https://github.com/moq-dev/moq/pull/2293))
- *(moq-video)* PipeWire screen capture on Linux ([#2238](https://github.com/moq-dev/moq/pull/2238))
- *(moq-transcode)* decode once per source, GPU resize fanout, and a moq transcode verb ([#2158](https://github.com/moq-dev/moq/pull/2158))
- *(moq-video)* NVDEC hardware decode, zero-copy NVDEC -> NVENC transcode ([#2145](https://github.com/moq-dev/moq/pull/2145))
- moq-transcode, just-in-time transcoding for hang broadcasts (NVENC-capable) ([#2140](https://github.com/moq-dev/moq/pull/2140))
- *(moq-mux,moq-ffi)* catalog init from hints and configs ([#2102](https://github.com/moq-dev/moq/pull/2102))
- *(moq-net)* require broadcast close() + propagate real errors on abrupt teardown ([#2087](https://github.com/moq-dev/moq/pull/2087)) ([#2108](https://github.com/moq-dev/moq/pull/2108))
- *(moq-mux)* gate initial catalog publish until reserved tracks resolve ([#2072](https://github.com/moq-dev/moq/pull/2072))
- *(moq-video)* H.265 hardware decode on macOS (VideoToolbox) ([#1859](https://github.com/moq-dev/moq/pull/1859))
- *(moq-video)* opt-out nvenc/vaapi features (default-on) + correct libva docs ([#1860](https://github.com/moq-dev/moq/pull/1860))
- *(moq-video)* H.265 decode + Media Foundation HEVC backend ([#1854](https://github.com/moq-dev/moq/pull/1854))
- *(moq-video)* Windows screen capture via DXGI Desktop Duplication ([#1855](https://github.com/moq-dev/moq/pull/1855))
- *(moq-video)* H.264 hardware decode on Windows via Media Foundation ([#1853](https://github.com/moq-dev/moq/pull/1853))
- *(moq-video)* [**breaking**] make hardware encoders always-on (openh264 stays the software fallback) ([#1819](https://github.com/moq-dev/moq/pull/1819))
- *(moq-video)* NVENC H.265 encode + refresh README ([#1840](https://github.com/moq-dev/moq/pull/1840))
- *(moq-video,libmoq)* native H.264 decode (drop ffmpeg dependency) ([#1796](https://github.com/moq-dev/moq/pull/1796))
- *(moq-video)* H.265 (VideoToolbox) encode ([#1802](https://github.com/moq-dev/moq/pull/1802))
- *(moq-video)* replace cros-codecs git dep with the published moq-vaapi crate ([#1757](https://github.com/moq-dev/moq/pull/1757))

### Fixed

- [**breaking**] correct catalog, timeline, token, and teardown contracts found in API review ([#2439](https://github.com/moq-dev/moq/pull/2439))
- *(moq-video)* mark the macOS Surface Sync so moq-transcode compiles ([#2225](https://github.com/moq-dev/moq/pull/2225))
- *(moq-video)* make decode Frame/Consumer Send on macOS ([#2162](https://github.com/moq-dev/moq/pull/2162))
- *(moq-video, moq-audio)* threading/correctness fixes + dedicated capture encode thread ([#2038](https://github.com/moq-dev/moq/pull/2038))
- *(moq-video, moq-audio)* non-contiguous VT output, blocking mic prompt, DXVA NV12 offset ([#2034](https://github.com/moq-dev/moq/pull/2034))
- *(moq-video)* make NVENC encode correct on hardware (forced IDR, in-band param sets, pitched input) ([#1997](https://github.com/moq-dev/moq/pull/1997))
- *(moq-video)* request camera access before capture on macOS ([#1803](https://github.com/moq-dev/moq/pull/1803))

### Other

- compile doc examples across the workspace ([#2421](https://github.com/moq-dev/moq/pull/2421))
- *(audio)* [**breaking**] align the moq-audio capture/encode surface with moq-video ([#2350](https://github.com/moq-dev/moq/pull/2350))
- align media docs and priorities ([#2336](https://github.com/moq-dev/moq/pull/2336))
- add NVDEC AV1 decode support ([#2178](https://github.com/moq-dev/moq/pull/2178))
- carry moq-video decode timestamps as moq_net::Timestamp ([#2146](https://github.com/moq-dev/moq/pull/2146))
- Factor stats snapshot types
- *(moq-net)* split flat type names into role modules ([#2070](https://github.com/moq-dev/moq/pull/2070))
- *(moq-video)* vendor NVENC fork in-tree as moq-nvenc ([#2042](https://github.com/moq-dev/moq/pull/2042))
- Merge main into dev
- Merge main into dev
- *(moq-net)* make request_broadcast/subscribe/fetch_group infallible ([#1890](https://github.com/moq-dev/moq/pull/1890))
- *(moq-video, moq-audio)* make device capture async (fixes Ctrl+C shutdown hang) ([#1807](https://github.com/moq-dev/moq/pull/1807))
- decouple importers from the catalog, split byte-parsing into per-codec splitters, and make importers pure frame publishers ([#1749](https://github.com/moq-dev/moq/pull/1749))
- Merge origin/main into dev
- *(moq-video)* cover the Windows hardware encoder ([#1740](https://github.com/moq-dev/moq/pull/1740))
- Merge remote-tracking branch 'origin/dev' into claude/epic-hamilton-e9edf7
- Merge branch 'main' into dev

### Added

- `decode::Frame::resize(width, height)`: a scaled copy of a decoded frame,
  preserving the timestamp. A CUDA frame (NVDEC output) resizes on the GPU with
  a box-filter kernel (vendored PTX, JIT-compiled by the driver; no CUDA
  toolkit needed to build) and stays in device memory; CPU frames resize with a
  SIMD bilinear convolution. Fans one decoded stream out to several sizes, e.g.
  a transcode ladder sharing one decoder.

- H.264 / H.265 hardware decode on Linux via NVIDIA NVDEC, behind the
  default-on `nvdec` feature. Decoded frames stay in CUDA device memory and
  feed the NVENC encoder zero-copy through the new
  `encode::Encoder::encode(frame)` entry point; `decode::Config::resize` scales
  in the decoder for free. Like NVENC, everything is dlopen'd at runtime, so a
  driverless host falls back to the next decoder.
- AV1 hardware decode on Linux via NVDEC for 8-bit 4:2:0 sources. AV1 is
  decode-only and emits the same CUDA NV12 frame type as H.264/H.265, so it can
  feed existing NVENC H.264/H.265 transcode output.
- `decode::Frame` pixels are now private: `into_i420()` returns the packed
  I420 bytes (downloading a GPU frame), replacing the public `data` field, and
  each frame's `timestamp_us` now rides the decoder (correct across reordering)
  instead of echoing the input.
- `decode::Decoder::new` takes the full `decode::Config` instead of just the
  `Kind`, so decoder knobs (like `resize`) stay additive.

- `decode::Decoder` is public: the payload-in, frames-out layer under
  `decode::Consumer`, for callers that don't read from a plain track
  subscription (e.g. a transcoder decoding individually fetched groups).
- `encode::Encoder::encode_i420`: encode a tightly-packed I420 frame directly,
  the zero-conversion input path for callers that already hold I420 (decoder
  output), alongside the existing `encode_rgba`.
- Native H.264 decode: a `decode` module mirroring `encode`, with a
  `decode::Consumer` (the counterpart to `moq-audio`'s `AudioConsumer`) that
  subscribes to an H.264 track and returns raw I420 frames. Backends are
  VideoToolbox (macOS) and openh264 (portable software fallback); no ffmpeg.
- H.264 hardware decode on Windows via Media Foundation. The Microsoft decoder
  MFT runs synchronously with a Direct3D11 device bound to it, so the decode
  happens on the GPU through DXVA (NVDEC / Intel / AMD); output textures are
  downloaded to I420. Requires a GPU: a GPU-less host falls back to openh264.
- Windows screen capture (`capture::Source::Display`) via DXGI Desktop
  Duplication. Duplicates a monitor on a Direct3D11 device, copies each desktop
  frame to a staging texture, and converts BGRA to I420. Whole-monitor capture;
  select one with a bare index or `display:{index}`. The read loop paces to the
  target frame rate and re-emits the last frame while the screen is static.
- H.265 decode: the `decode` module now handles H.265 tracks (hvc1 and hev1)
  alongside H.264, sharing the same length-prefixed -> Annex-B front end.
  VideoToolbox (macOS) and Media Foundation (Windows, DXVA) decode it on
  hardware, pulling VPS/SPS/PPS out of each keyframe to build the format
  description. There is no software H.265 decoder, so H.265 has no fallback below
  the hardware path. The macOS VideoToolbox path is verified by an end-to-end
  HEVC encode -> decode round-trip on Apple silicon; the Windows path is
  unverified on hardware (the test box had no HEVC decoder MFT installed).
- H.265 encode via the NVENC backend (Linux, `nvenc` feature). The codec is
  selected by `encode::Codec`; the NVENC HEVC path shares the H.264 preset / GOP
  / rate-control setup and emits Annex-B with inline VPS/SPS/PPS.
- NVENC H.264/H.265 encode verified end-to-end on a Linux + NVIDIA box (RTX 30
  series), which fixed three correctness bugs the software-only path had hidden:
  a forced keyframe now emits an IDR (via the `FORCEIDR` picture flag, since
  picture-type decision makes NVENC ignore `pictureType`); every IDR, not just
  the first, carries inline SPS/PPS (VPS too for HEVC) so a mid-stream subscriber
  can join at any keyframe (`repeatSPSPPS` + `idrPeriod`); and the input frame is
  copied at NVENC's real buffer pitch (e.g. 512 for a 320-wide buffer) instead of
  a flat copy that sheared the image, which also drops the former width-multiple-
  of-64 restriction. Requires a matching `moq-nvenc` change
  (`force_idr` flag + pitched `BufferLock::write_rows`).

## [0.0.6](https://github.com/moq-dev/moq/compare/moq-video-v0.0.5...moq-video-v0.0.6) - 2026-06-30

### Other

- Backport moq-mux to main (adapted to main's moq-net, no wire/API breaks) ([#1918](https://github.com/moq-dev/moq/pull/1918))

## [0.0.5](https://github.com/moq-dev/moq/compare/moq-video-v0.0.4...moq-video-v0.0.5) - 2026-06-23

### Added

- *(catalog)* expose untyped catalog extensions via moq-ffi and libmoq ([#1886](https://github.com/moq-dev/moq/pull/1886))

## [0.0.4](https://github.com/moq-dev/moq/compare/moq-video-v0.0.3...moq-video-v0.0.4) - 2026-06-16

### Other

- *(moq-cli)* remove the capture feature ([#1728](https://github.com/moq-dev/moq/pull/1728))

## [0.0.3](https://github.com/moq-dev/moq/compare/moq-video-v0.0.2...moq-video-v0.0.3) - 2026-06-10

### Added

- *(moq-video,moq-cli)* webcam capture and publish ([#1669](https://github.com/moq-dev/moq/pull/1669))

### Added

- Webcam capture via libavdevice, hardware-preferred H.264 encoding via ffmpeg
  (`encode::Encoder`), and an `encode::Producer` / `encode::publish_capture`
  pipeline that publishes through `moq_mux::codec::h264::Import`. Wired into
  `moq-cli` as the `capture` publish subcommand (behind the `capture` feature).
- `encode::publish_capture` encodes on demand: the track/catalog are advertised
  up front but the camera opens only while a subscriber is watching (mirroring
  `moq-boy`'s `TrackProducer::used()` / `unused()` gating) and is released when idle.

## [0.0.2](https://github.com/moq-dev/moq/compare/moq-codec-v0.0.1...moq-codec-v0.0.2) - 2026-04-03

### Other

- Add moq-relay release workflow and Nix cache configuration ([#1178](https://github.com/moq-dev/moq/pull/1178))
