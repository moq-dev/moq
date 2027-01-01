// The default Linux library has no backlog, so an unconditional expectation fails there.
#![cfg_attr(
	any(
		test,
		apple,
		target_os = "windows",
		all(target_os = "android", feature = "mediacodec"),
		feature = "openh264",
		linux_screen,
		all(
			target_os = "linux",
			any(feature = "nvidia", feature = "v4l2", feature = "render", feature = "vulkan-video")
		)
	),
	expect(
		clippy::undocumented_unsafe_blocks,
		reason = "legacy backlog ratcheted by sh/rs/undocumented-unsafe.allow"
	)
)]

//! Native video capture, encoding, and publishing for Media over QUIC.
//!
//! Counterpart to [`moq-audio`](https://crates.io/crates/moq-audio) for video
//! tracks, and shaped the same way: both split into `capture` / `encode` /
//! `decode` role modules over a shared root [`Error`]. Sits on top of
//! [`moq_mux`] (and the `hang` catalog) and adds the
//! native pieces a desktop/CLI publisher needs.
//!
//! A raw picture is a [`Frame`] wherever it crosses the API: a timestamp and a
//! [`Surface`] holding the pixels. Capture and [`decode`] produce them, [`encode`]
//! consumes them and hands back the compressed [`encode::Encoded`], and [`Size`]
//! names a resolution. Group boundaries are the encoder's business: it places
//! them per [`encode::Config::join`], and [`encode::Encoder::cut`] is there for
//! the rarer case where a caller needs one at a specific frame.
//!
//! - `capture` describes a frame source and grabs frames per platform:
//!   AVFoundation/ScreenCaptureKit on macOS, native V4L2 on Linux, native Media
//!   Foundation (camera) and Windows.Graphics.Capture (display/window) on
//!   Windows 10 2004+, plus portal/PipeWire on Wayland and X11 capture on Linux. Use
//!   `capture::open` for an embeddable raw-frame stream or
//!   `encode::publish_capture` for turnkey publication. Enable `capture-camera`
//!   for cameras, `capture-screen` for displays, windows and apps, or `capture`
//!   for both.
//! - [`encode`] encodes frames with a native backend and publishes them through
//!   the matching `moq_mux::codec` importer, which handles catalog registration
//!   and framing. The codec is chosen via [`encode::Codec`]: H.264 (VideoToolbox /
//!   Media Foundation / NVENC / VAAPI / V4L2, plus opt-in openh264 or kodecs-h264)
//!   or H.265 (VideoToolbox / Media Foundation / NVENC). Entry points:
//!   - `encode::publish_capture` captures a webcam and publishes it (turnkey),
//!     returning a `Publication` handle and the `Driver` that runs it.
//!     The track and catalog are advertised up front (the camera opens at
//!     startup so they can be exact), and by default the camera opens only
//!     while a subscriber is watching. Set `encode::Capture::on_demand` to
//!     `false` to keep it open and encode while nobody is watching. Requires a
//!     capture feature.
//!   - [`encode::Producer`] encodes [`Frame`]s you supply (from capture, a
//!     decoder, or your own pixels via [`Surface::rgba`] or [`I420::from_rgb`]
//!     and its siblings) and publishes them,
//!     following the connection's bandwidth grant between frames when
//!     `encode::Options::bandwidth` carries the connection's allocator (the
//!     default holds the configured bitrate). While nobody subscribes, a
//!     rendition drops writes and closes its encoder, unless
//!     `encode::Options::retain` keeps its recent past for late viewers. The
//!     next viewer starts a fresh group on a keyframe.
//!   - [`encode::Encoder`] encodes without publishing, and
//!     [`encode::Publisher`] publishes frames you encoded yourself.
//! - [`decode`] subscribes to an H.264, H.265, or AV1 track and decodes it to
//!   raw frames with a native backend (VideoToolbox on macOS and iOS, Media Foundation /
//!   DXVA on Windows, NVDEC, VAAPI, or an ARM SoC's V4L2 M2M decoder on Linux,
//!   with kodecs-h264 as the software H.264 fallback).
//!   [`decode::Consumer`] is the mirror of `moq_audio::decode::Consumer`. An
//!   [`decode::Config::output`] picks native surfaces (the default: an NVDEC
//!   frame stays in CUDA memory and feeds [`encode::Encoder::encode`]
//!   zero-copy, a VAAPI frame is a DMA-BUF the renderer imports) or CPU I420;
//!   [`decode::Config::scale_hint`] lets a decoder with a hardware scaler emit
//!   the output size directly.
//! - [`thumbnail::Producer`] publishes a PNG or JPEG of the latest raw frame
//!   when a reader joins or requests a refresh.
//! - [`convert`] downloads readback-capable [`Surface`]s to owned, tightly packed
//!   RGBA pixels for CPU image and UI toolkits, honoring native color metadata.
//!   Vulkan/CUDA surfaces deliberately expose no CPU pixel fallback.
//! - `gpu` reports one Linux GPU's codec sessions, memory, engine load, and health
//!   the same way on NVIDIA, AMD, and Intel, for deciding whether another encode
//!   or decode fits.
//! - `render` draws a [`Frame`] on the GPU and hands back a `wgpu` texture to
//!   present, importing a GPU frame's surface directly where the platform
//!   allows and uploading I420 otherwise. Behind the opt-in `render` feature,
//!   so a codec-only consumer skips the graphics stack.
//!
//! ## API stability
//!
//! The public API is codec-agnostic: no public type, signature, or error
//! variant names a backend (openh264 / VideoToolbox / NVENC / NVDEC / VAAPI / V4L2) or a
//! codec implementation. [`encode::Encoder`] takes a [`Frame`],
//! [`decode::Read::Frame`] and `capture::Stream` carry one (CPU I420 on demand,
//! GPU-resident when hardware decoded). So swapping
//! or bumping any backend crate is not a breaking change for consumers. Config
//! structs are `#[non_exhaustive]`: build them via `default()`/`new()` and set
//! fields, so new options stay additive.
//!
//! The one deliberate exception is [`Surface`], the enum behind every frame.
//! Its variants name platform representations (`CVPixelBuffer`, Direct3D11,
//! CUDA, Vulkan/CUDA, `AHardwareBuffer`) so you can render or re-encode a frame
//! yourself without a CPU round trip, which means a major bump of one of those
//! platform crates is a breaking change here. It is `#[non_exhaustive]` and
//! every variant has a universal fallback in [`Surface::into_i420`] except the
//! explicitly GPU-only `Surface::Vulkan`, so matching stays portable but a
//! CPU-only consumer can receive [`Error::Unsupported`].

#![cfg_attr(
	test,
	expect(
		deprecated,
		reason = "tests end groups without a declared end until 0.23 removes the call"
	)
)]

#[cfg(capture)]
pub mod capture;
pub mod color;
pub mod convert;
pub mod decode;
pub mod encode;
#[cfg(gpu)]
pub mod gpu;
#[cfg(feature = "render")]
pub mod render;
pub mod resize;
pub mod thumbnail;

mod deinterlace;
mod device;
mod error;
pub mod frame;
mod frame_rate;
// Built for host tests too, so the merge gate runs them.
#[cfg(any(test, all(target_os = "android", feature = "mediacodec")))]
mod mediacodec;
mod output;
mod size;
mod worker;

#[cfg(target_os = "windows")]
mod mf;

#[cfg(apple)]
mod vt;

pub use color::Color;
pub use deinterlace::Deinterlace;
pub use device::Device;
pub use error::Error;
#[cfg(target_os = "linux")]
pub use frame::{DmaBuf, DmaBufExport, DmaBufPlane, DrmFormat};
pub use frame::{Frame, I420, Surface};
pub use frame_rate::{FrameRate, FrameRateError, MAX_FRAMES_PER_SECOND};
pub use output::Output;
pub use size::Size;
