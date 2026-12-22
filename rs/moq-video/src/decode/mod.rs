//! Subscribe to an H.264, H.265, AV1, VP8, or VP9 track and decode it to raw
//! frames.
//!
//! The decode counterpart to [`encode`](crate::encode), and the mirror of
//! `moq_audio::decode::Consumer`. [`Consumer`] subscribes to a moq-mux video
//! track and hands back [`Read`] events carrying decoded [`Frame`](crate::Frame)s; a native backend does the work
//! (VideoToolbox on macOS and iOS, Media Foundation / DXVA on Windows, NVDEC or VAAPI
//! on Linux, kodecs-h264 or the faster optional OpenH264 as the software fallback
//! for H.264, and libvpx as the optional software decoder for VP8 and VP9).
//!
//! H.264 and H.265 are supported, symmetric with what [`encode`](crate::encode)
//! produces. AV1 is decode-only on NVDEC. H.265 and AV1 are hardware-only (no
//! software fallback). VP8 and VP9 are decode-only and software-only, behind the
//! `vpx` feature, and only in 8-bit 4:2:0 (VP9 profile 0). Any other codec
//! yields [`Error::UnsupportedCodec`](crate::Error).

// Crate-visible so the NVENC encode backend's round-trip test can decode its
// output with the software decoder (an in-crate, ffmpeg-free encode->decode
// check that catches input-pitch corruption).
pub(crate) mod backend;
// H.264 decode against committed libx264 bitstreams, the one place here that
// decodes something no encoder in this crate produced.
#[cfg(test)]
mod conformance;
mod consumer;
mod decoder;
mod pool;
mod sink;
mod vui;

pub use backend::{Codec, NAMES};
pub use consumer::{Consumer, Delay, Options, Prepared, Read, Start};
pub use decoder::{Backend, Config, Decoder};
pub use pool::{Pool, PoolConfig};
pub use sink::Sink;

#[cfg(test)]
mod tests {
	/// Callers (libmoq, moq-transcode) hold these across `.await`s in spawned
	/// tasks and share frames via `Arc` (the transcode fanout), so both must
	/// stay `Send`, and `Frame` and `Consumer` also `Sync`, even when a platform's frame wraps
	/// a GPU handle. Compile-time check; fails per-platform if a variant
	/// regresses.
	#[test]
	fn frame_and_consumer_are_thread_safe() {
		fn assert_send<T: Send>() {}
		fn assert_sync<T: Sync>() {}
		assert_send::<crate::Frame>();
		assert_sync::<crate::Frame>();
		assert_send::<super::Sink>();
		assert_send::<super::Consumer>();
		assert_sync::<super::Consumer>();
	}
}
