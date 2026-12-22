use std::cell::Cell;

use super::*;
use crate::frame::{I420, Surface};

fn config() -> Config {
	Config {
		bitrate: Some(moq_net::bandwidth::Rate::from_bps(3_000_000)),
		..Config::new(320, 240, crate::FrameRate::new(30, 1).unwrap())
	}
}

fn frame(index: u64) -> Frame {
	let size = crate::Size::new(320, 240);
	let luma = (0..(size.width * size.height) as usize)
		.map(|pixel| (pixel as u64 / 17 + index * 29) as u8)
		.collect::<Vec<_>>();
	let chroma = (0..(size.width * size.height / 4) as usize)
		.map(|pixel| (pixel as u64 * 3 + index * 47) as u8)
		.collect::<Vec<_>>();
	let mut data = luma;
	data.extend(&chroma);
	data.extend(&chroma);
	let image = I420::new(size, data).unwrap();
	Frame::new(
		moq_net::Timestamp::from_micros(index * 33_333).unwrap(),
		Surface::I420(image),
	)
}

#[test]
fn bitrate_drop_and_recovery_keep_the_encoder_and_gop() {
	let mut encoder = KodecsH264::open(&config()).unwrap();
	let mut control = KodecsH264::open(&config()).unwrap();
	let encode = |encoder: &mut dyn Backend, frame: &Frame, cut| {
		encoder.encode(frame, cut).unwrap();
		let frames = encoder.receive_all().unwrap();
		assert_eq!(frames.len(), 1);
		assert_eq!(frames[0].keyframe, cut);
		frames[0].payload.len()
	};
	let rate = config().resolved_bitrate().as_bps();
	let mut control_bytes = Vec::new();
	let mut changed_bytes = Vec::new();
	for index in 0..60 {
		let picture = frame(index);
		control_bytes.push(encode(control.as_mut(), &picture, index == 0));
		if index == 5 {
			encoder.set_bitrate(rate).unwrap();
		}
		if index == 15 {
			encoder.set_bitrate(rate / 4).unwrap();
		}
		if index == 45 {
			encoder.set_bitrate(rate).unwrap();
		}
		changed_bytes.push(encode(encoder.as_mut(), &picture, index == 0));
	}
	assert_eq!(
		&changed_bytes[..15],
		&control_bytes[..15],
		"a no-op retune changed output"
	);
	let control_drop: usize = control_bytes[20..40].iter().sum();
	let changed_drop: usize = changed_bytes[20..40].iter().sum();
	assert!(
		changed_drop < control_drop,
		"bitrate drop had no effect: {changed_drop} >= {control_drop}"
	);
	let changed_recovery: usize = changed_bytes[45..60].iter().sum();
	assert!(
		changed_recovery * 20 > changed_drop * 15,
		"bitrate recovery did not produce larger pictures on average"
	);
}

/// Only a frame that takes longer than its interval warns, only the first one does, and timing
/// never changes the output.
#[tracing_test::traced_test]
#[test]
fn falling_behind_real_time_warns_once() {
	const WARNING: &str = "slower than real time";
	let interval = config().framerate.interval();
	let mut encoder = KodecsH264::new(&config()).unwrap();
	let mut control = KodecsH264::new(&config()).unwrap();

	let clock = Cell::new(Instant::now());
	// The clock reads `took` later each time, so that is how long the codec appears to run.
	let encode = |encoder: &mut KodecsH264, index: u64, took: Duration| {
		let now = || clock.replace(clock.get().saturating_add(took));
		encoder.encode_timed(&frame(index), index == 0, now).unwrap();
		let frames = encoder.receive_all().unwrap();
		assert_eq!(frames.len(), 1);
		frames[0].payload.clone()
	};

	let late = interval + Duration::from_nanos(1);
	for (index, took, warnings) in [
		(0, Duration::ZERO, 0),
		(1, interval, 0),
		(2, late, 1),
		(3, interval, 1),
		(4, late * 10, 1),
	] {
		let expected = encode(&mut control, index, Duration::ZERO);
		assert_eq!(encode(&mut encoder, index, took), expected, "frame {index}");
		logs_assert(|lines: &[&str]| {
			let found: Vec<_> = lines.iter().filter(|line| line.contains(WARNING)).collect();
			if found.len() != warnings {
				return Err(format!("frame {index}: expected {warnings} warnings, got {found:?}"));
			}
			for part in [
				"width=320",
				"height=240",
				"smaller size",
				"hardware encoder",
				"`openh264` feature",
			] {
				if let Some(line) = found.iter().find(|line| !line.contains(part)) {
					return Err(format!("warning does not name {part}: {line}"));
				}
			}
			Ok(())
		});
	}
}
