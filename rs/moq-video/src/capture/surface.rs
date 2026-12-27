//! Zero-copy video samples from AVFoundation, ScreenCaptureKit and ReplayKit.

use std::time::Duration;

use kio::clock::Instant;
use objc2_core_foundation::CFRetained;
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::{CVImageBuffer, CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};

use crate::frame::Surface;
use crate::frame::apple::PixelBuffer;

/// Extract the pixel buffer together with its presentation time on the host clock.
pub(super) fn surface_frame(sample_buffer: &CMSampleBuffer) -> Option<(Surface, Instant)> {
	let image: CFRetained<CVImageBuffer> = unsafe { sample_buffer.image_buffer() }?;
	// CVImageBufferRef and CVPixelBufferRef are the same object for video; the
	// retain carries over with the reinterpret.
	let pixel: CFRetained<CVPixelBuffer> = unsafe { CFRetained::from_raw(CFRetained::into_raw(image).cast()) };
	let width = CVPixelBufferGetWidth(&pixel) as u32;
	let height = CVPixelBufferGetHeight(&pixel) as u32;
	let surface = Surface::PixelBuffer(PixelBuffer::new(pixel, width, height));
	// SAFETY: the sample is live throughout the callback. Core Media's host
	// clock is always available and uses the same timebase as the video PTS.
	let pts = unsafe { sample_buffer.presentation_time_stamp() };
	let host = unsafe { CMClock::host_time_clock().time() };
	let now = Instant::now();
	Some((
		surface,
		super::channel::captured_at(host_time(pts), host_time(host), now),
	))
}

/// A numeric time in the host clock's epoch. Scale before dividing so that
/// camera and host clocks with different timescales keep nanosecond precision.
fn host_time(time: CMTime) -> Option<Duration> {
	if time.epoch != 0
		|| time.timescale <= 0
		|| !time.flags.contains(CMTimeFlags::Valid)
		|| time.flags.intersects(CMTimeFlags::ImpliedValueFlagsMask)
	{
		return None;
	}
	let nanos = u128::try_from(time.value).ok()? * 1_000_000_000 / time.timescale as u128;
	Some(Duration::from_nanos(nanos.try_into().ok()?))
}

#[cfg(test)]
mod test;
