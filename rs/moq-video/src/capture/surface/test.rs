use super::*;
use crate::capture::channel::captured_at;
use objc2_core_media::{CMSampleTimingInfo, CMVideoFormatDescriptionCreateForImageBuffer, kCMTimeInvalid};
use std::ptr::{self, NonNull};

#[test]
fn host_pts_across_timescales() {
	let now = Instant::ZERO.saturating_add(Duration::from_secs(1));
	let host = host_time(unsafe { CMTime::new(10_040_000_000, 1_000_000_000) });
	let mut pts = unsafe { CMTime::new(6_000, 600) };
	pts.flags |= CMTimeFlags::HasBeenRounded;
	assert_eq!(now - captured_at(host_time(pts), host, now), Duration::from_millis(40));

	for flags in [
		CMTimeFlags::empty(),
		CMTimeFlags::Valid | CMTimeFlags::Indefinite,
		CMTimeFlags::Valid | CMTimeFlags::PositiveInfinity,
		CMTimeFlags::Valid | CMTimeFlags::NegativeInfinity,
	] {
		assert_eq!(captured_at(host_time(CMTime { flags, ..pts }), host, now), now);
	}
	for invalid in [
		CMTime { timescale: 0, ..pts },
		CMTime { timescale: -1, ..pts },
		CMTime { value: -1, ..pts },
		CMTime { value: i64::MAX, ..pts },
		CMTime { epoch: 1, ..pts },
	] {
		assert_eq!(host_time(invalid), None);
	}
}

/// Exercise the same Core Media accessors as all three delegates without a
/// camera or screen-recording permission.
#[test]
fn image_sample_keeps_its_capture_time() {
	let pixel = crate::frame::apple::nv12_surface(&crate::frame::I420 {
		width: 16,
		height: 16,
		data: vec![128; 16 * 16 * 3 / 2],
		color: None,
	});
	// SAFETY: the image and timing stay alive through creation. Each successful
	// Create call returns one retained reference in its out parameter.
	let sample = unsafe {
		let mut format = ptr::null();
		assert_eq!(
			CMVideoFormatDescriptionCreateForImageBuffer(None, &pixel.buffer, NonNull::from(&mut format)),
			0
		);
		let format = CFRetained::from_raw(NonNull::new(format.cast_mut()).unwrap());
		let mut timing = CMSampleTimingInfo {
			presentationTimeStamp: CMClock::host_time_clock().time().subtract(CMTime::new(40, 1000)),
			duration: kCMTimeInvalid,
			decodeTimeStamp: kCMTimeInvalid,
		};
		let mut sample = ptr::null_mut();
		assert_eq!(
			CMSampleBuffer::create_ready_with_image_buffer(
				None,
				&pixel.buffer,
				&format,
				NonNull::from(&mut timing),
				NonNull::from(&mut sample),
			),
			0
		);
		CFRetained::from_raw(NonNull::new(sample).unwrap())
	};
	let (_, captured) = surface_frame(&sample).unwrap();
	assert!(captured.elapsed() >= Duration::from_millis(40));
}
