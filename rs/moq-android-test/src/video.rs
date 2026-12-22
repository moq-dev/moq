//! moq-video's MediaCodec encoder and decoder, through its public API. An
//! emulator's Codec2 software `c2.android.avc.*` pair is enough.

use moq_net::Timestamp;
use moq_video::decode::{self, Decoder};
use moq_video::encode::{self, Encoded, Encoder, FrameDrops, Qp};
use moq_video::{Frame, FrameRate, I420, Size, Surface};

const MEDIACODEC: &str = "mediacodec";
const OPENH264: &str = "openh264";

fn timestamp(micros: u64) -> Timestamp {
	Timestamp::from_micros(micros).unwrap()
}

/// A 30 fps encoder config of `size` on `backend`.
fn encode_config(size: Size, backend: encode::Backend) -> encode::Config {
	let mut config = encode::Config::new(size.width, size.height, FrameRate::new(30, 1).unwrap());
	config.backend = backend;
	config
}

/// A decoder of `backend` for the Annex-B H.264 the encoders produce, whose
/// parameter sets ride in band.
fn h264_decoder(backend: decode::Backend) -> Decoder {
	let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1e,
	});
	let mut config = decode::Config::new();
	config.backend = backend;
	Decoder::new(&catalog, &config).expect("an H.264 decoder")
}

/// A mid-gray picture of `size` at `index` frames in at 30 fps.
fn gray(index: u64, size: Size) -> Frame {
	let len = (size.width * size.height * 3 / 2) as usize;
	let i420 = I420::new(size, vec![0x80; len]).unwrap();
	Frame::new(timestamp(index * 33_333), Surface::I420(i420))
}

/// Encode `frame` and collect what it readied.
fn encode(encoder: &mut Encoder, frame: &Frame) -> Vec<Encoded> {
	encoder.encode(frame).unwrap();
	drain(encoder)
}

/// Flush and collect the tail a pipelined codec still held.
fn flush(encoder: &mut Encoder) -> Vec<Encoded> {
	encoder.flush().unwrap();
	drain(encoder)
}

fn drain(encoder: &mut Encoder) -> Vec<Encoded> {
	std::iter::from_fn(|| encoder.receive().unwrap()).collect()
}

fn decode(decoder: &mut Decoder, encoded: &Encoded) -> Vec<Frame> {
	decoder
		.decode(&encoded.payload, encoded.timestamp, encoded.keyframe)
		.unwrap();
	std::iter::from_fn(|| decoder.receive().unwrap()).collect()
}

fn decode_flush(decoder: &mut Decoder) -> Vec<Frame> {
	decoder.flush().unwrap();
	std::iter::from_fn(|| decoder.receive().unwrap()).collect()
}

/// Encode `count` gray frames starting at `start` as one group and decode them,
/// flushing both ends after, and assert every encoded picture decoded. Returns
/// how many did and the first, dropping the rest as they come: the decoder
/// stalls once every picture in its queue is held.
fn round_trip(encoder: &mut Encoder, decoder: &mut Decoder, start: u64, count: u64) -> (usize, Option<Frame>) {
	let size = encoder.size();
	encoder.cut().unwrap();
	let mut encoded = Vec::new();
	for index in start..start + count {
		encoded.extend(encode(encoder, &gray(index, size)));
	}
	encoded.extend(flush(encoder));

	let mut decoded = 0;
	let mut first = None;
	let mut keep = |frames: Vec<Frame>| {
		decoded += frames.len();
		for frame in frames {
			first.get_or_insert(frame);
		}
	};
	for unit in &encoded {
		keep(decode(decoder, unit));
	}
	keep(decode_flush(decoder));
	assert_eq!(decoded, encoded.len(), "every encoded picture should decode");
	(decoded, first)
}

/// The read-back of a decoded mid-gray picture is still mid-gray.
fn assert_gray(frame: Frame, size: Size) {
	assert_eq!(frame.size(), size);
	let i420 = frame.surface.into_i420().expect("read back to I420");
	let luma = (size.width * size.height) as usize;
	assert_eq!(i420.data().len(), luma * 3 / 2);
	assert!(
		i420.data()[..luma].iter().all(|byte| byte.abs_diff(0x80) <= 8),
		"the read-back luma plane should still be mid-gray",
	);
}

/// Encode with MediaCodec and decode it back: the only way to see the decoder's
/// surface output produce a frame at all. A decoded picture stays in its
/// `HardwareBuffer`, survives the read-back every CPU consumer takes, and a
/// flushed decoder takes the next stream.
pub fn round_trip_through_mediacodec() {
	let size = Size::new(320, 240);
	let mut encoder = Encoder::new(&encode_config(size, encode::Backend::Named(MEDIACODEC.into()))).unwrap();
	let mut decoder = h264_decoder(decode::Backend::Named(MEDIACODEC.into()));
	assert_eq!(decoder.name(), MEDIACODEC);

	let (decoded, first) = round_trip(&mut encoder, &mut decoder, 0, 30);
	assert!(decoded > 0, "nothing encoded");
	let frame = first.expect("at least one decoded frame");
	assert!(
		matches!(frame.surface, Surface::HardwareBuffer(_)),
		"a decoded picture should stay in its hardware buffer",
	);
	assert_gray(frame, size);

	let (decoded, _) = round_trip(&mut encoder, &mut decoder, 30, 1);
	assert_eq!(decoded, 1, "a flushed decoder should take the next stream");
}

/// One frame per group, each into an encoder that just started or was just
/// flushed, so it lands before the codec may have handed out an input buffer
/// and must not be dropped for that. Every group opens with a keyframe carrying
/// its own parameter sets, which a joining decoder needs.
pub fn keyframe_carries_parameter_sets() {
	let size = Size::new(320, 240);
	let mut encoder = Encoder::new(&encode_config(size, encode::Backend::Named(MEDIACODEC.into()))).unwrap();
	for index in 0..3 {
		encoder.cut().unwrap();
		let mut encoded = encode(&mut encoder, &gray(index, size));
		encoded.extend(flush(&mut encoder));

		let [unit] = encoded.as_slice() else {
			panic!("group {index} encoded {} pictures from one frame", encoded.len());
		};
		assert_eq!(unit.timestamp, timestamp(index * 33_333));
		assert!(unit.keyframe, "group {index} opens with a keyframe");
		moq_mux::codec::h264::config(&unit.payload).expect("a keyframe carrying its own parameter sets");
	}
}

/// A decoder flushed through end of stream decodes every picture of each group
/// fed after it. OpenH264 encodes, so only MediaCodec's decoder is under test.
pub fn decodes_again_after_a_flush() {
	let size = Size::new(320, 240);
	let mut encoder = Encoder::new(&encode_config(size, encode::Backend::Software)).unwrap();
	let mut decoder = h264_decoder(decode::Backend::Named(MEDIACODEC.into()));

	for group in [0..1, 1..6, 6..7, 7..37u64] {
		encoder.cut().unwrap();
		let mut encoded: Vec<Encoded> = group
			.clone()
			.flat_map(|index| encode(&mut encoder, &gray(index, size)))
			.collect();
		encoded.extend(flush(&mut encoder));

		// Only the timestamps are kept: the decoder stalls once every picture in
		// its queue is held.
		let mut decoded = Vec::new();
		for unit in &encoded {
			decoded.extend(decode(&mut decoder, unit).iter().map(|frame| frame.timestamp));
		}
		decoded.extend(decode_flush(&mut decoder).iter().map(|frame| frame.timestamp));

		let expected: Vec<_> = group.clone().map(|index| timestamp(index * 33_333)).collect();
		assert_eq!(decoded, expected, "the pictures of group {group:?}");
	}
}

/// Feed faster than the encoder drains. A large picture keeps input buffers
/// busy longer, but software codecs and older devices may only open smaller ones.
pub fn burst_preserves_frames_and_cut() {
	let (mut encoder, size) = [(3840, 2160), (1920, 1080), (1280, 720), (320, 240)]
		.into_iter()
		.find_map(|(width, height)| {
			let size = Size::new(width, height);
			let mut config = encode_config(size, encode::Backend::Named(MEDIACODEC.into()));
			config.join = std::time::Duration::from_secs(10);
			Encoder::new(&config).ok().map(|encoder| (encoder, size))
		})
		.expect("an H.264 encoder");
	let mut frame = gray(0, size);
	let mut expected = Vec::new();
	let mut output = Vec::new();
	const CUT: usize = 4;
	for index in 0..16 {
		if index == CUT {
			encoder.cut().unwrap();
		}
		// The two frames straddling the cut share a source timestamp. Only the
		// codec's sample time can distinguish them.
		let tick = if index == CUT { index - 1 } else { index };
		frame.timestamp = timestamp(tick as u64 * 33_333);
		expected.push(frame.timestamp);
		output.extend(encode(&mut encoder, &frame));
	}
	output.extend(flush(&mut encoder));
	assert_eq!(output.iter().map(|unit| unit.timestamp).collect::<Vec<_>>(), expected);
	assert!(output[0].keyframe);
	assert!(
		output[CUT..].iter().any(|unit| unit.keyframe),
		"an earlier IDR cannot satisfy the cut"
	);
}

/// The pictures after a flush still encode, and the group cut after it opens
/// with a keyframe, whether the flush drained a held frame through end of
/// stream, reopening the codec, or found nothing held and skipped it.
pub fn encodes_again_after_a_flush() {
	let size = Size::new(320, 240);
	let mut encoder = Encoder::new(&encode_config(size, encode::Backend::Named(MEDIACODEC.into()))).unwrap();
	// Each run is a group, cut at its first frame, as a publisher flushing at
	// group boundaries does.
	let mut run = |frames: std::ops::Range<u64>| {
		encoder.cut().unwrap();
		let mut encoded: Vec<Encoded> = frames
			.flat_map(|index| encode(&mut encoder, &gray(index, size)))
			.collect();
		encoded.extend(flush(&mut encoder));
		encoded
	};

	// A codec stuck at end of stream encodes nothing after the flush.
	assert!(!run(0..5).is_empty(), "nothing encoded before the flush");
	let after = run(5..10);
	let first = after.first().expect("nothing encoded after the flush");
	assert!(first.keyframe, "the group after a flush opens with a keyframe");
	assert!(after.iter().all(|unit| unit.timestamp >= timestamp(5 * 33_333)));
}

/// The encoder asks MediaCodec for a QP ceiling when the config sets one. The
/// second keyframe's size is reported rather than asserted: the bounds are
/// requests a codec may ignore.
pub fn qp_ceiling_is_requested() {
	let at = |qp| {
		let mut config = encode_config(Size::new(640, 360), encode::Backend::Named(MEDIACODEC.into()));
		config.qp = qp;
		config
	};
	let (held, _) = still_keyframe(&at(Qp::default()));
	let (sharp, controls) = still_keyframe(&at(Qp::default().with_max(34)));
	assert!(controls.contains("QP ceiling 34 requested"), "{controls}");
	eprintln!("second keyframe: {held} bytes without a ceiling, {sharp} with QP 34 requested");
}

/// The size of the second keyframe of a still, detailed picture at a 1 s join,
/// and the controls the encoder applied. A copy of moq-video's crate-private
/// `encode::backend::tests::still_keyframe`; keep the two measuring alike.
fn still_keyframe(config: &encode::Config) -> (usize, String) {
	let mut config = config.clone();
	config.join = std::time::Duration::from_secs(1);
	let mut encoder = Encoder::new(&config).unwrap();
	let controls = encoder.applied().controls;
	let size = config.size();
	let (w, h) = (size.width as usize, size.height as usize);
	let mut rgba = vec![255u8; w * h * 4];
	for y in 0..h {
		for x in 0..w {
			if y % 14 < 10 && x % 8 < 6 && (x / 8 * 31 + y / 14 * 17 + x % 8 * 3 + y % 14 * 5) % 7 < 3 {
				rgba[(y * w + x) * 4..][..3].fill(30);
			}
		}
	}
	for index in 0..45u64 {
		let frame = Frame::new(timestamp(index * 33_333), Surface::rgba(&rgba, size).unwrap());
		for unit in encode(&mut encoder, &frame) {
			if unit.keyframe && unit.timestamp > Timestamp::ZERO {
				return (unit.payload.len(), controls);
			}
		}
	}
	panic!("no second keyframe in 45 frames at a 1 s join");
}

/// MediaCodec refuses `FrameDrops::Never`, so `Auto` opens OpenH264 instead and
/// `Hardware` fails naming the refusal.
pub fn ruling_out_frame_drops_falls_past_mediacodec() {
	let never = |backend| {
		let mut config = encode_config(Size::new(320, 240), backend);
		config.frame_drops = FrameDrops::Never;
		config
	};
	let encoder = Encoder::new(&never(encode::Backend::Auto)).unwrap();
	assert_eq!(encoder.name(), OPENH264);
	assert_eq!(encoder.applied().frame_drops, FrameDrops::Never);

	let Err(err) = Encoder::new(&never(encode::Backend::Hardware)) else {
		panic!("expected a refusal, opened an encoder");
	};
	let reason = err.to_string();
	assert!(reason.contains("mediacodec cannot rule out frame drops"), "{reason}");
}

/// With OpenH264 compiled in beside MediaCodec, automatic selection opens
/// MediaCodec to encode and to decode.
pub fn auto_prefers_mediacodec_over_openh264() {
	let size = Size::new(320, 240);
	// The fallback opens here, so passing it over below is selection's choice.
	let software = Encoder::new(&encode_config(size, encode::Backend::Software)).unwrap();
	assert_eq!(software.name(), OPENH264);

	let mut encoder = Encoder::new(&encode_config(size, encode::Backend::Auto)).unwrap();
	assert_eq!(encoder.name(), MEDIACODEC);
	let mut decoder = h264_decoder(decode::Backend::Auto);
	assert_eq!(decoder.name(), MEDIACODEC);

	let (decoded, first) = round_trip(&mut encoder, &mut decoder, 0, 10);
	assert!(decoded > 0, "nothing encoded");
	assert_gray(first.expect("at least one decoded frame"), size);
}
