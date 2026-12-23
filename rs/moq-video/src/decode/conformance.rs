//! H.264 conformance decode: bitstreams nothing in this crate produced.
//!
//! Every other decode test here encodes its own input first, so an encoder and a
//! decoder that share a misunderstanding agree with each other and pass. These
//! feed committed libx264 streams to whichever backends open on the host and
//! check the pictures against a reference decode, which no backend in this crate
//! had a hand in.
//!
//! The fixtures in `test_data/` are progressive 8-bit 4:2:0, IPPP (no B-frames,
//! so decode order is presentation order) at 30fps, and were produced with
//! ffmpeg's libx264:
//!
//! ```text
//! gen() { ffmpeg -f lavfi -i "$1" -frames:v "$2" -c:v libx264 \
//!     -profile:v "$3" -bf 0 -g "$4" -pix_fmt yuv420p -f h264 "$5"; }
//! gen "color=c=blue:s=64x64:r=30"   2 baseline 1 idr_64x64_blue_2f.h264
//! gen "testsrc2=s=64x64:r=30"       5 baseline 4 seq_64x64_pattern_5f.h264
//! gen "color=c=yellow:s=64x64:r=30" 5 main     4 main_64x64_yellow_5f.h264
//! gen "testsrc2=s=100x66:r=30"      5 baseline 4 seq_100x66_pattern_5f.h264
//!
//! for f in seq_64x64_pattern_5f seq_100x66_pattern_5f; do
//!     ffmpeg -i $f.h264 -f rawvideo -pix_fmt yuv420p $f.yuv
//! done
//! ```
//!
//! | Fixture | Profile | Pictures | Size | What it is for |
//! |---|---|---|---|---|
//! | `idr_64x64_blue_2f.h264` | Constrained Baseline | 2, both IDR | 64x64 | Intra only, and a saturated color a channel swap or bias cannot survive |
//! | `seq_64x64_pattern_5f.h264` | Constrained Baseline | 5 (I P P P I) | 64x64 | Inter prediction: the picture has to be updated, not repeated |
//! | `main_64x64_yellow_5f.h264` | Main | 5 (I P P P I) | 64x64 | CABAC rather than CAVLC entropy coding |
//! | `seq_100x66_pattern_5f.h264` | Constrained Baseline | 5 (I P P P I) | 100x66 | Non-square and not macroblock-aligned, so the SPS crops 112x80 down and a decoder that ignores that returns the wrong picture |
//!
//! `main_poc0_64x64_pattern_5f.h264` is no conformance fixture: the openh264
//! backend's output-order tests use it. It is kodecs-vaapi's encoder output rather
//! than libx264's, captured from a VA-API encode of a 64x64 test pattern, and
//! it is the one fixture whose SPS rules reordering out with picture order
//! count type 0 and a VUI `max_num_reorder_frames` of 0 rather than with type 2.
//! Main, CABAC, one reference frame, 5 pictures (I P P P P), its parameter sets
//! sent twice ahead of the IDR.
//!
//! `open_gop_64x64_pattern_29f.h264` is no conformance fixture either: the lost-picture tests
//! here and in `moq-transcode` use it, with [`open_gop`] giving its order. Its second GOP opens
//! on a non-IDR I picture with a recovery point, followed by three leading B pictures that
//! reference the GOP before:
//!
//! ```text
//! ffmpeg -f lavfi -i "testsrc2=s=64x64:r=30" -frames:v 48 -c:v libx264 -profile:v high \
//!     -pix_fmt yuv420p -f h264 -x264-params \
//!     "open-gop=1:keyint=16:min-keyint=16:scenecut=0:bframes=3:b-adapt=0:ref=2" out.h264
//! ```
//!
//! cut after its first 29 pictures.
//!
//! Every other fixture ends on an IDR, which is what keeps the picture counts
//! assertable. [`Backend`] has no drain, and a decoder that bumps its DPB only
//! when the buffer fills rather than at the reorder depth the VUI declares would
//! otherwise still be sitting on part of a short stream when it ended. A closing
//! IDR flushes everything before it, so at most the final picture is ever
//! outstanding.
//!
//! Committed rather than generated at test time on purpose. The whole set is
//! under 90 KB, `rs/moq-mux` already carries fMP4 fixtures the same way, and a
//! suite that shells out to ffmpeg either fails or silently skips wherever
//! ffmpeg is absent, which is the failure mode this is meant to close.
//!
//! The two solid-color fixtures need no reference file: every sample of every
//! plane is one known value, asserted exactly. The two pattern fixtures carry
//! the reference decode as raw I420 next to the bitstream. Both comparisons are
//! exact, because 8-bit H.264 decoding is normatively bit-exact: two conforming
//! decoders given the same stream produce the same samples, so a difference is a
//! defect rather than a tolerance to widen.

use bytes::Bytes;
use moq_mux::codec::annexb;
use moq_net::Timestamp;

use super::backend::{self, Backend, Codec};
use super::{Backend as Choice, Config, Decoder};
use crate::Frame;
use crate::frame::I420;

/// The interval between fixture pictures: 30fps, the rate they were generated at.
const FRAME_MICROS: u64 = 33_333;

/// What a conforming decoder has to produce from a fixture's pictures.
enum Expect {
	/// A flat picture: every Y sample is `y`, every U `u`, every V `v`.
	Solid { y: u8, u: u8, v: u8 },
	/// ffmpeg's decode of the same bitstream, raw I420 pictures back to back.
	Reference(&'static [u8]),
}

/// One committed bitstream and what it has to decode to.
struct Vector {
	/// The fixture file name, so a failure names the stream.
	name: &'static str,
	/// The Annex-B elementary stream.
	bitstream: &'static [u8],
	width: u32,
	height: u32,
	/// How many pictures the stream codes.
	pictures: usize,
	expect: Expect,
}

const IDR_BLUE: Vector = Vector {
	name: "idr_64x64_blue_2f.h264",
	bitstream: include_bytes!("test_data/idr_64x64_blue_2f.h264"),
	width: 64,
	height: 64,
	pictures: 2,
	// BT.601 limited-range blue. U at 240 and V at 110 are far enough from
	// neutral that a swapped or shifted chroma plane cannot look plausible.
	expect: Expect::Solid { y: 41, u: 240, v: 110 },
};

const SEQ_PATTERN: Vector = Vector {
	name: "seq_64x64_pattern_5f.h264",
	bitstream: include_bytes!("test_data/seq_64x64_pattern_5f.h264"),
	width: 64,
	height: 64,
	pictures: 5,
	expect: Expect::Reference(include_bytes!("test_data/seq_64x64_pattern_5f.yuv")),
};

const MAIN_YELLOW: Vector = Vector {
	name: "main_64x64_yellow_5f.h264",
	bitstream: include_bytes!("test_data/main_64x64_yellow_5f.h264"),
	width: 64,
	height: 64,
	pictures: 5,
	// BT.601 limited-range yellow: bright luma, chroma pulled hard the other way
	// from the blue fixture's, so a stuck plane fails one of the two.
	expect: Expect::Solid { y: 210, u: 16, v: 146 },
};

const NON_SQUARE: Vector = Vector {
	name: "seq_100x66_pattern_5f.h264",
	bitstream: include_bytes!("test_data/seq_100x66_pattern_5f.h264"),
	width: 100,
	height: 66,
	pictures: 5,
	expect: Expect::Reference(include_bytes!("test_data/seq_100x66_pattern_5f.yuv")),
};

const VECTORS: &[&Vector] = &[&IDR_BLUE, &SEQ_PATTERN, &MAIN_YELLOW, &NON_SQUARE];

/// Every H.264 decode backend this build could contain, under the name
/// [`Choice::Named`] selects it by. Platform-gated to what is compiled in; whether
/// one is actually usable is settled at runtime by [`decoders`].
const CANDIDATES: &[&str] = &[
	"openh264",
	"kodecs-h264",
	#[cfg(apple)]
	"videotoolbox",
	#[cfg(target_os = "windows")]
	"mediafoundation",
	#[cfg(target_os = "android")]
	"mediacodec",
	#[cfg(all(target_os = "linux", feature = "vaapi"))]
	"vaapi",
	#[cfg(all(target_os = "linux", feature = "v4l2"))]
	"v4l2",
];

/// Open the decoder without allowing backend fallback.
fn open(name: &str) -> Result<Box<dyn Backend>, crate::Error> {
	let config = Config {
		backend: Choice::Named(name.to_owned()),
		..Config::new()
	};
	backend::open(&Codec::H264.into(), &config)
}

/// The backends that opened on this host.
///
/// The software fallback is compiled in unconditionally and needs nothing from
/// the host, so it is always here; asserting that keeps a suite that self-skips
/// per backend from quietly self-skipping altogether.
fn decoders() -> Vec<&'static str> {
	let open: Vec<&'static str> = CANDIDATES.iter().copied().filter(|name| open(name).is_ok()).collect();
	assert!(
		open.contains(&"kodecs-h264"),
		"the software H.264 decoder would not open"
	);
	#[cfg(feature = "openh264")]
	assert!(open.contains(&"openh264"), "the OpenH264 decoder would not open");
	open
}

/// The NAL unit type, or 0 (unspecified, and neither a slice nor a parameter
/// set) for an empty NAL.
fn nal_type(nal: &Bytes) -> u8 {
	nal.first().map_or(0, |b| b & 0x1f)
}

/// One coded picture, framed the way [`Backend::decode`] wants it.
pub(super) struct AccessUnit {
	pub(super) payload: Bytes,
	/// The picture's place in decoding order, at the fixtures' 30fps.
	pub(super) timestamp: Timestamp,
	pub(super) keyframe: bool,
}

/// Split an Annex-B elementary stream into one access unit per coded picture.
///
/// A slice NAL (1 non-IDR, 5 IDR) opens a new access unit unless the one being
/// built has no slice yet. A parameter set (7 SPS, 8 PPS) after a slice also
/// closes that picture, so repeated parameter sets travel with the following
/// IDR. That is enough for these fixtures: single-slice pictures, no redundant
/// slices, no access unit delimiters.
fn access_units(vector: &Vector) -> Vec<AccessUnit> {
	let units = split(vector.bitstream);
	assert_eq!(
		units.len(),
		vector.pictures,
		"{} splits into {} access units, expected {}",
		vector.name,
		units.len(),
		vector.pictures
	);
	units
}

/// Split an Annex-B elementary stream into access units the way
/// [`access_units`] does, for a stream that is not one of the vectors here.
pub(super) fn split(bitstream: &'static [u8]) -> Vec<AccessUnit> {
	let mut buf = Bytes::from_static(bitstream);
	let mut iter = annexb::NalIterator::new(&mut buf);
	let mut nals: Vec<Bytes> = iter
		.by_ref()
		.map(|nal| nal.expect("fixture is valid Annex-B"))
		.collect();
	// The iterator stops at the last NAL, which no start code follows.
	nals.extend(iter.flush().expect("fixture is valid Annex-B"));

	let is_slice = |nal: &Bytes| matches!(nal_type(nal), 1 | 5);
	let is_parameter_set = |nal: &Bytes| matches!(nal_type(nal), 7 | 8);
	let mut units: Vec<AccessUnit> = Vec::new();
	let mut current: Vec<Bytes> = Vec::new();

	for nal in nals {
		if current.iter().any(is_slice) && (is_slice(&nal) || is_parameter_set(&nal)) {
			units.push(access_unit(&current, units.len()));
			current.clear();
		}
		current.push(nal);
	}
	if current.iter().any(is_slice) {
		units.push(access_unit(&current, units.len()));
	}
	units
}

fn access_unit(nals: &[Bytes], index: usize) -> AccessUnit {
	AccessUnit {
		payload: annexb::build_prefix(nals.iter()),
		timestamp: Timestamp::from_micros(index as u64 * FRAME_MICROS).expect("fixture timestamp"),
		keyframe: nals.iter().any(|nal| nal_type(nal) == 5),
	}
}

#[test]
fn repeated_parameter_sets_start_the_following_access_unit() {
	let units = access_units(&IDR_BLUE);
	let mut payload = units[1].payload.clone();
	let mut iter = annexb::NalIterator::new(&mut payload);
	let mut types: Vec<u8> = iter
		.by_ref()
		.map(|nal| nal_type(&nal.expect("access unit is valid Annex-B")))
		.collect();
	types.extend(iter.flush().expect("access unit is valid Annex-B").iter().map(nal_type));

	assert_eq!(types, [7, 8, 5]);
}

/// Decode a whole fixture with one backend, in stream order.
fn decode(name: &str, vector: &Vector) -> Vec<Frame> {
	let mut decoder = open(name).unwrap_or_else(|e| panic!("open {name}: {e}"));
	let mut decoded = Vec::new();
	for unit in access_units(vector) {
		let frames = decoder
			.decode_all(unit.payload, unit.timestamp, unit.keyframe)
			.unwrap_or_else(|e| panic!("{name} failed to decode {}: {e}", vector.name));
		decoded.extend(frames);
	}
	decoded
}

/// The decoded pictures as tightly-packed I420, with the size each one declares
/// checked against the fixture on the way through.
fn pictures(name: &str, vector: &Vector) -> Vec<I420> {
	let decoded = decode(name, vector);

	assert!(!decoded.is_empty(), "{name} decoded no pictures from {}", vector.name);
	// A decoder whose DPB releases a picture only once a later one needs its slot
	// (VA-API) still holds the last one when the stream ends, and the `Backend`
	// trait has no drain. Every fixture codes at least two pictures, so at least
	// one is always checked.
	assert!(
		decoded.len() <= vector.pictures && vector.pictures - decoded.len() <= 1,
		"{name} returned {} pictures from {}, which codes {}",
		decoded.len(),
		vector.name,
		vector.pictures
	);

	decoded
		.into_iter()
		.enumerate()
		.map(|(i, frame)| {
			// IPPP with no reordering, so pictures come back in the order they were
			// fed, each carrying the timestamp its access unit went in with.
			assert_eq!(
				frame.timestamp.as_micros().unwrap(),
				i as u128 * FRAME_MICROS as u128,
				"{name}: {} picture {i} lost its timestamp",
				vector.name
			);
			let i420 = frame
				.surface
				.to_i420()
				.unwrap_or_else(|e| panic!("{name}: {} picture {i} would not download: {e}", vector.name))
				.into_owned();
			assert_eq!(
				(i420.width(), i420.height()),
				(vector.width, vector.height),
				"{name}: {} picture {i} is the wrong size",
				vector.name
			);
			i420
		})
		.collect()
}

/// Mean absolute error and signed mean bias between two equal-length planes.
///
/// The bias is what catches a decoder that produces a plausible-looking picture
/// with one channel shifted: the error stays small everywhere while the whole
/// plane sits above or below where it should.
fn plane_diff(a: &[u8], b: &[u8]) -> (f64, f64) {
	assert_eq!(a.len(), b.len());
	let n = a.len() as f64;
	let mae = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y) as u64).sum::<u64>() as f64 / n;
	let bias = (a.iter().map(|&x| x as i64).sum::<i64>() - b.iter().map(|&x| x as i64).sum::<i64>()) as f64 / n;
	(mae, bias)
}

/// A one-line per-plane account of how `got` differs from `want`, so a failure
/// says which channel moved and by how much rather than that two buffers are
/// unequal.
fn describe(got: &I420, want: &I420) -> String {
	["Y", "U", "V"]
		.into_iter()
		.zip([(got.y(), want.y()), (got.u(), want.u()), (got.v(), want.v())])
		.map(|(label, (a, b))| {
			let (mae, bias) = plane_diff(a, b);
			format!("{label}: mae {mae:.2}, bias {bias:+.2}")
		})
		.collect::<Vec<_>>()
		.join("; ")
}

/// Check every picture a fixture decodes to against what it has to be, for every
/// backend the host can open.
fn check(vector: &Vector) {
	for name in decoders() {
		check_pictures(name, vector);
	}
}

fn check_pictures(name: &str, vector: &Vector) {
	for (i, got) in pictures(name, vector).into_iter().enumerate() {
		match vector.expect {
			Expect::Solid { y, u, v } => {
				for (label, plane, value) in [("Y", got.y(), y), ("U", got.u(), u), ("V", got.v(), v)] {
					if let Some((at, &sample)) = plane.iter().enumerate().find(|&(_, &b)| b != value) {
						panic!(
							"{name}: {} picture {i} {label} sample {at} is {sample}, expected {value}",
							vector.name
						);
					}
				}
			}
			Expect::Reference(reference) => {
				let size = crate::Size::new(vector.width, vector.height);
				let len = I420::len(size).expect("reference size");
				assert_eq!(
					reference.len(),
					len * vector.pictures,
					"the reference decode for {} is not {} pictures of {}x{}",
					vector.name,
					vector.pictures,
					vector.width,
					vector.height
				);
				let want = I420::new(size, reference[i * len..(i + 1) * len].to_vec()).expect("reference picture");
				assert!(
					got.data() == want.data(),
					"{name}: {} picture {i} differs from the reference decode ({})",
					vector.name,
					describe(&got, &want)
				);
			}
		}
	}
}

/// Intra-only decode: two IDR pictures, each with its own parameter sets, and a
/// saturated color that fixes both chroma planes.
#[test]
fn idr_only_baseline() {
	check(&IDR_BLUE);
}

// libx264 black 32x32 at 30 fps, slices=2:bframes=1:b-adapt=0, SEI removed.
// The IDR is held for reordering. The P picture ends after its first slice.
pub(super) const BUFFERED_IDR: &[u8] = b"\
	\x00\x00\x00\x01\x67\x64\x00\x0a\xac\xe4\x25\xb0\x11\x00\x00\x03\
	\x00\x01\x00\x00\x03\x00\x3c\x0f\x12\x25\x12\x00\x00\x00\x01\x68\
	\xeb\xe3\xcb\x22\xc0\x00\x00\x01\x65\x88\x84\x00\xbf\xfe\xf6\xae\
	\xfc\xcb\x2b\x74\x7e\x95\x2f\x81\x00\x00\x01\x65\x62\x21\x00\x2f\
	\xff\xfe\xf6\xae\xfc\xcb\x2b\x74\x7e\x95\x2f\x81";
pub(super) const PARTIAL_P: &[u8] = b"\x00\x00\x00\x01\x41\x9a\x29\xb1\x09\xff\xfe\x70";

#[test]
fn kodecs_h264_retains_timestamp_after_a_bad_trailing_nal() {
	let mut decoder = open("kodecs-h264").unwrap();
	let stamp = Timestamp::from_scale(123, 90_000).unwrap();
	let payload = [BUFFERED_IDR, &[0, 0, 1, 0xff]].concat();
	assert!(decoder.decode_all(payload.into(), stamp, true).unwrap().is_empty());
	let frames = decoder.flush_all().unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, stamp);
}

#[test]
fn kodecs_h264_releases_complete_picture_on_incomplete_flush() {
	let mut decoder = open("kodecs-h264").unwrap();
	let stamp = Timestamp::from_millis(1).unwrap();
	decoder.decode(Bytes::from_static(BUFFERED_IDR), stamp, true).unwrap();
	decoder
		.decode(Bytes::from_static(PARTIAL_P), Timestamp::from_millis(3).unwrap(), false)
		.unwrap();
	assert!(decoder.receive().unwrap().is_none());
	let frames = decoder.flush_all().unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, stamp);
	assert_eq!(decoder.lost(), 1, "the unfinished picture was lost");
}

#[test]
fn kodecs_h264_recovers_picture_and_timestamp_after_truncated_input() {
	let mut decoder = open("kodecs-h264").expect("kodecs-h264 decoder");
	let units = access_units(&IDR_BLUE);
	let truncated = units[0].payload.slice(..units[0].payload.len() - 1);
	let refused = decoder.decode_all(truncated, Timestamp::from_micros(0).unwrap(), true);
	assert!(refused.unwrap().is_empty(), "the truncated slice costs its picture");
	let mut recovered = decoder
		.decode_all(units[1].payload.clone(), Timestamp::from_micros(33_333).unwrap(), true)
		.unwrap();
	recovered.extend(decoder.flush_all().unwrap());
	assert_eq!(recovered.len(), 1);
	assert_eq!(recovered[0].timestamp.as_micros().unwrap(), 33_333);
	let picture = recovered[0].surface.to_i420().unwrap();
	assert_eq!((picture.width(), picture.height()), (64, 64));
	assert!(picture.y().iter().all(|&sample| sample == 41));
	assert!(picture.u().iter().all(|&sample| sample == 240));
	assert!(picture.v().iter().all(|&sample| sample == 110));
}

#[test]
fn kodecs_h264_invalid_header() {
	check_refusal(b"\0\0\0\x01\xff");
}

#[test]
fn kodecs_h264_idr_header_only() {
	check_refusal(b"\0\0\0\x01\x65");
}

#[test]
fn kodecs_h264_invalid_slice_body() {
	check_refusal(b"\0\0\0\x01\x65\x80\x80");
}

fn check_refusal(corrupt: &'static [u8]) {
	let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let config = Config {
		backend: Choice::Named("kodecs-h264".into()),
		..Config::new()
	};
	let sequence = access_units(&SEQ_PATTERN);
	let [idr, delta, _, _, recovery] = sequence.as_slice() else {
		panic!("fixture split")
	};
	assert!(idr.keyframe && !delta.keyframe && recovery.keyframe);
	let primed = || {
		let mut decoder = Decoder::new(&catalog, &config).unwrap();
		let first = decoder.decode_all(&idr.payload, idr.timestamp, true).unwrap();
		assert_eq!(first.len(), 1);
		decoder
	};
	let control = primed().decode_all(&delta.payload, delta.timestamp, false).unwrap();
	assert_eq!(control.len(), 1);
	assert_eq!(control[0].timestamp, delta.timestamp);

	let mut decoder = primed();
	assert!(
		decoder
			.decode_all(&Bytes::from_static(corrupt), Timestamp::from_micros(1).unwrap(), true)
			.unwrap()
			.is_empty()
	);
	assert!(
		decoder
			.decode_all(&delta.payload, delta.timestamp, false)
			.unwrap()
			.is_empty()
	);
	let frames = decoder.decode_all(&recovery.payload, recovery.timestamp, true).unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, recovery.timestamp);
}

#[test]
fn kodecs_h264_keeps_picture_completed_before_slice_error() {
	let units = access_units(&IDR_BLUE);
	let payload = [units[0].payload.as_ref(), &[0xff]].concat();
	let mut raw = kodecs_h264::Decoder::new();
	let mut input = payload.as_slice();
	while let Some(nal) = kodecs_h264::split_annex_b(&mut input, usize::MAX).unwrap() {
		let result = raw.unit(0).finish_with(nal);
		if input.is_empty() {
			assert!(result.is_err());
		} else {
			result.unwrap();
		}
	}
	assert!(raw.next_picture().is_some());
	let mut decoder = open("kodecs-h264").unwrap();
	let stamp = Timestamp::from_scale(123, 90_000).unwrap();
	let frames = decoder.decode_all(payload.into(), stamp, true).unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, stamp);
	assert!(decoder.flush_all().unwrap().is_empty());
}

/// Inter prediction: three P pictures between the opening and closing IDR, each
/// moving the content, so a decoder that stops applying residuals after the
/// keyframe diverges from the reference.
#[test]
fn multi_frame_baseline() {
	check(&SEQ_PATTERN);
}

/// Main profile, which is CABAC rather than the Baseline fixtures' CAVLC: a
/// different entropy decoder reaching the same pixels.
#[test]
fn main_profile_cabac() {
	check(&MAIN_YELLOW);
}

/// 100x66 codes as 112x80 macroblocks with the SPS cropping the remainder away.
/// A decoder that hands back the coded size, or crops from the wrong edge, fails
/// on the size or on the pixels.
#[test]
fn non_square_cropped() {
	check(&NON_SQUARE);
}

/// Every available backend decoding the same streams has to reach the same
/// samples: 8-bit H.264 decode is normatively exact, so two conforming decoders
/// cannot legitimately disagree. This needs no reference and no encoder, only a
/// second implementation, which is what makes it able to catch a backend whose
/// output is plausible but shifted.
///
/// Self-skips on a host with one usable decoder, which is every CI runner today
/// and any box without a GPU.
#[test]
fn backends_agree() {
	let backends = decoders();
	if backends.len() < 2 {
		return;
	}
	let (anchor, others) = backends.split_first().expect("at least two backends");

	for vector in VECTORS {
		let reference = pictures(anchor, vector);
		for name in others {
			check_agreement(name, anchor, vector, &reference);
		}
	}
}

fn check_agreement(name: &str, anchor: &str, vector: &Vector, reference: &[I420]) {
	for (i, (got, want)) in pictures(name, vector).iter().zip(reference).enumerate() {
		assert!(
			got.data() == want.data(),
			"{name} and {anchor} disagree on {} picture {i} ({})",
			vector.name,
			describe(got, want)
		);
	}
}

/// `bframes_64x64_pattern_30f.h264` (libx264 High, three B-frames with a
/// pyramid, a keyframe every 15) puts each access unit, in decode order, at this
/// place in presentation order. Read off the order `ffprobe -show_frames`
/// returns the pictures in, matched to `ffprobe -show_packets` by byte
/// position.
const BFRAMES_PRESENTATION: [u64; 30] = [
	0, 4, 2, 1, 3, 6, 5, 9, 7, 8, 12, 10, 11, 14, 13, 15, 19, 17, 16, 18, 23, 21, 20, 22, 24, 26, 25, 28, 27, 29,
];

/// Decode the B-frame fixture with `decoder`, each access unit stamped with its
/// presentation time, and check that the pictures come out in presentation
/// order, flush included, each with its own access unit's timestamp.
pub(super) fn check_presentation_order(name: &str, decoder: &mut dyn Backend) {
	let mut units = split(include_bytes!("test_data/bframes_64x64_pattern_30f.h264"));
	assert_eq!(units.len(), BFRAMES_PRESENTATION.len(), "the fixture split wrongly");
	for (unit, place) in units.iter_mut().zip(BFRAMES_PRESENTATION) {
		unit.timestamp = Timestamp::from_micros(place * FRAME_MICROS).expect("fixture timestamp");
	}

	// Only timestamps are kept, so each picture's surface returns to its
	// backend's pool (MediaCodec has a few) as soon as it is read. Timestamps
	// have no total order across scales, so they compare as microseconds.
	let micros = |frames: Vec<Frame>| frames.into_iter().map(|frame| frame.timestamp.as_micros().unwrap());
	let mut got: Vec<u128> = Vec::new();
	for unit in units {
		got.extend(micros(
			decoder
				.decode_all(unit.payload, unit.timestamp, unit.keyframe)
				.unwrap_or_else(|e| panic!("{name} failed to decode: {e}")),
		));
	}
	got.extend(micros(
		decoder
			.flush_all()
			.unwrap_or_else(|e| panic!("{name} failed to flush: {e}")),
	));
	let want: Vec<u128> = (0..BFRAMES_PRESENTATION.len() as u128)
		.map(|place| place * FRAME_MICROS as u128)
		.collect();
	assert_eq!(got, want, "{name} returned pictures out of presentation order");
}

/// Every backend returns the pictures of a stream with B-frames in presentation
/// order, which is what [`Decoder`](super::Decoder) and its callers rely on.
#[test]
fn b_frames_come_out_in_presentation_order() {
	for name in decoders() {
		let mut decoder = open(name).unwrap_or_else(|e| panic!("open {name}: {e}"));
		check_presentation_order(name, decoder.as_mut());
	}
}

/// Reuse one decoder across every way `units` (a keyframe, then deltas) can arrive damaged,
/// flushing after each as the transcode feed does, and check that `units` then decodes to what a
/// decoder that never saw damage returns. Returns how many damaged units the backend refused.
pub(super) fn check_reset(codec: Codec, config: &Config, units: &[AccessUnit]) -> usize {
	let open = || backend::open(&codec.into(), config).unwrap_or_else(|e| panic!("open {:?}: {e}", config.backend));
	let picture = |frame: Frame| {
		let pixels = frame.surface.to_i420().unwrap().into_owned();
		(frame.timestamp, pixels.width(), pixels.data().to_vec())
	};
	let clean = |decoder: &mut dyn Backend| {
		let mut frames = Vec::new();
		for unit in units {
			frames.extend(decoder.decode_all(unit.payload.clone(), unit.timestamp, unit.keyframe)?);
		}
		frames.extend(decoder.flush_all()?);
		Ok::<_, crate::Error>(frames.into_iter().map(picture).collect::<Vec<_>>())
	};
	let want = clean(open().as_mut()).unwrap();
	assert_eq!(want.len(), units.len(), "the stream lost pictures undamaged");

	let truncated = |payload: &Bytes| payload.slice(..payload.len() / 2);
	let flipped = |payload: &Bytes| {
		let middle = payload.len() / 2;
		let bytes = payload.iter().enumerate();
		bytes
			.map(|(at, byte)| if at < middle { *byte } else { byte ^ 0x5a })
			.collect::<Bytes>()
	};
	let head = |payload: &Bytes| payload.slice(..payload.len().min(6));
	let garbage = |payload: &Bytes| Bytes::from(vec![0xff; payload.len()]);
	let unparsed = |_: &Bytes| Bytes::from_static(b"\0\0\0\x01\xff\0\0\0\x01\x65\x80\x80");
	let damages: [&dyn Fn(&Bytes) -> Bytes; 5] = [&truncated, &flipped, &head, &garbage, &unparsed];

	let mut decoder = open();
	let mut refused = 0;
	for (case, damage) in damages.into_iter().enumerate() {
		for damaged in 0..units.len().min(4) {
			// Later than the clean stream, so a leftover timestamp or picture shows up as one.
			let late = |index: usize| Timestamp::from_micros((1000 + index as u64) * FRAME_MICROS).unwrap();
			for (index, unit) in units[..=damaged].iter().enumerate() {
				let payload = if index == damaged {
					damage(&unit.payload)
				} else {
					unit.payload.clone()
				};
				if decoder.decode(payload, late(index), unit.keyframe).is_err() {
					refused += 1;
				}
			}
			let reset = decoder.flush().and_then(|()| {
				while decoder.receive()?.is_some() {}
				Ok(())
			});
			reset.unwrap_or_else(|e| {
				panic!(
					"{} damage {case} at unit {damaged}: the reset failed: {e}",
					decoder.name()
				)
			});
			let got = clean(decoder.as_mut())
				.unwrap_or_else(|e| panic!("{} damage {case} at unit {damaged}: {e}", decoder.name()));
			let stamps = |pictures: &[(Timestamp, u32, Vec<u8>)]| pictures.iter().map(|p| p.0).collect::<Vec<_>>();
			assert_eq!(
				stamps(&got),
				stamps(&want),
				"{} damage {case} at unit {damaged}",
				decoder.name()
			);
			assert!(
				got == want,
				"{} damage {case} at unit {damaged}: wrong pixels",
				decoder.name()
			);
		}
	}
	refused
}

/// The H.264 streams [`check_reset`] runs: one without reordering, and one whose decoder holds
/// pictures back when the damage arrives.
pub(super) fn check_h264_reset(config: &Config) -> usize {
	let mut reordered = split(include_bytes!("test_data/bframes_64x64_pattern_30f.h264"));
	for (unit, place) in reordered.iter_mut().zip(BFRAMES_PRESENTATION) {
		unit.timestamp = Timestamp::from_micros(place * FRAME_MICROS).expect("fixture timestamp");
	}
	check_reset(Codec::H264, config, &access_units(&SEQ_PATTERN)) + check_reset(Codec::H264, config, &reordered)
}

/// A decoder that met damaged input decodes a clean stream exactly once flushed, so a caller
/// keeps its hardware session across a corrupt group.
#[test]
fn a_flush_recovers_from_damaged_input() {
	for name in decoders() {
		let config = Config {
			backend: Choice::Named(name.to_owned()),
			..Config::new()
		};
		check_h264_reset(&config);
	}
}

/// A picture carries the exact timestamp its access unit went in with, on a
/// timescale whose ticks are not whole microseconds. A backend whose codec holds
/// microseconds has to give back the instant it was handed, not a truncation of
/// it, or a frame on a 90 kHz or nanosecond track lands below its group's start.
#[test]
fn timestamps_keep_their_scale() {
	for name in decoders() {
		check_timestamps(name);
	}
}

fn check_timestamps(name: &str) {
	let ninety_khz = moq_net::Timescale::new(90_000).unwrap();
	let nanos = moq_net::Timescale::new(1_000_000_000).unwrap();
	// Each tick is off the microsecond grid at its scale, as a real one is.
	let scales = [(ninety_khz, 3003, 1), (nanos, 33_333_333, 1)];

	for (scale, step, offset) in scales {
		let mut decoder = open(name).unwrap_or_else(|e| panic!("open {name}: {e}"));
		let mut sent = Vec::new();
		let mut got = Vec::new();
		for (i, unit) in access_units(&SEQ_PATTERN).into_iter().enumerate() {
			let timestamp = Timestamp::new(i as u64 * step + offset, scale).unwrap();
			assert_ne!(
				Timestamp::from_micros(timestamp.as_micros().unwrap() as u64).unwrap(),
				timestamp,
				"the fixture timestamp must not be a whole microsecond"
			);
			sent.push(timestamp);
			let frames = decoder
				.decode_all(unit.payload, timestamp, unit.keyframe)
				.unwrap_or_else(|e| panic!("{name} failed to decode: {e}"));
			got.extend(frames.into_iter().map(|frame| frame.timestamp));
		}

		// The tail the group's end drains, which is what a transcode reads next.
		let tail = decoder
			.flush_all()
			.unwrap_or_else(|e| panic!("{name} failed to flush: {e}"));
		got.extend(tail.into_iter().map(|frame| frame.timestamp));

		// IPPP with no reordering, so pictures come back in the order they were
		// fed, every one of them once the drain has run.
		assert_eq!(got, sent, "{name} changed a timestamp at {scale:?}");
	}
}

#[cfg(all(target_os = "linux", feature = "nvidia", feature = "openh264"))]
mod nvidia {
	use super::*;

	#[test]
	#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
	fn nvdec_matches_h264_references() {
		for vector in VECTORS {
			check_pictures("nvdec", vector);
			check_agreement("nvdec", "openh264", vector, &pictures("openh264", vector));
		}
	}

	/// NVDEC skips a damaged access unit without an error, and the leading pictures of an open GOP
	/// it starts at too, which are not lost.
	#[test]
	#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
	fn nvdec_accounts_for_every_access_unit() {
		check_losses("nvdec");
		let [first, second] = open_gop();
		let mut decoder = open("nvdec").unwrap();
		for (units, from) in [(&second, 16), (&first, 0), (&second, 16)] {
			let to = from + 13;
			assert_eq!(places(decoder.as_mut(), units), (from..to).collect::<Vec<u128>>());
			assert_eq!(decoder.undecoded(), 0);
		}
	}

	#[test]
	#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
	fn nvdec_keeps_timestamp_scale() {
		check_timestamps("nvdec");
	}

	#[test]
	#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
	fn nvdec_flush_recovers_from_damaged_input() {
		let config = Config {
			backend: Choice::Named("nvdec".to_owned()),
			..Config::new()
		};
		check_h264_reset(&config);
	}

	#[test]
	#[ignore = "requires NVIDIA NVDEC; run just rs nvidia"]
	fn nvdec_b_frames_come_out_in_presentation_order() {
		let mut decoder = open("nvdec").unwrap_or_else(|e| panic!("open nvdec: {e}"));
		check_presentation_order("nvdec", decoder.as_mut());
	}
}

/// The open-GOP fixture's two GOPs, each access unit stamped with its presentation time: an IDR
/// GOP presenting 0 to 12, then one whose I picture presents at 16 and is followed by the
/// leading pictures 14, 13 and 15.
fn open_gop() -> [Vec<AccessUnit>; 2] {
	let mut units = split(include_bytes!("test_data/open_gop_64x64_pattern_29f.h264"));
	assert_eq!(units.len(), 29, "the fixture split wrongly");
	for (index, unit) in units.iter_mut().enumerate() {
		// Each mini-GOP of four codes its last picture first, then the middle one.
		let place = index.checked_sub(1).map_or(0, |at| at / 4 * 4 + [4, 2, 1, 3][at % 4]);
		unit.timestamp = Timestamp::from_micros(place as u64 * FRAME_MICROS).unwrap();
		unit.keyframe = index == 0 || index == 13;
	}
	let second = units.split_off(13);
	[units, second]
}

/// Decode `units` and the tail, returning the places the pictures present at.
fn places(decoder: &mut dyn Backend, units: &[AccessUnit]) -> Vec<u128> {
	let mut frames = Vec::new();
	for unit in units {
		frames.extend(
			decoder
				.decode_all(unit.payload.clone(), unit.timestamp, unit.keyframe)
				.unwrap(),
		);
	}
	frames.extend(decoder.flush_all().unwrap());
	let place = |frame: &Frame| frame.timestamp.as_micros().unwrap() / u128::from(FRAME_MICROS);
	frames.iter().map(place).collect()
}

/// A backend able to start at an open GOP loses nothing by starting there: its leading pictures
/// reference a GOP a new or flushed decoder never held, so they are skipped rather than lost.
///
/// OpenH264 starts only at an IDR, so it loses the whole GOP and says so. A flush leaves
/// kodecs-h264 its references, so it decodes the leading pictures too.
#[test]
fn an_open_gop_loses_only_what_a_backend_cannot_start_at() {
	let [first, second] = open_gop();
	let clean: Vec<u128> = (0..13).collect();
	let led: Vec<u128> = (13..29).collect();
	let started: Vec<u128> = (16..29).collect();
	for name in decoders() {
		let (new, flushed) = match name {
			"openh264" => (&[][..], &[][..]),
			"kodecs-h264" => (&started[..], &led[..]),
			#[cfg(apple)]
			"videotoolbox" => (&started[..], &started[..]),
			// Its driver's to say.
			_ => continue,
		};
		let mut decoder = open(name).unwrap();
		assert_eq!(places(decoder.as_mut(), &second), new, "{name}, new");
		assert_eq!(decoder.lost(), if new.is_empty() { 16 } else { 0 }, "{name}, new");

		let mut decoder = open(name).unwrap();
		assert_eq!(places(decoder.as_mut(), &first), clean, "{name}");
		assert_eq!(decoder.lost(), 0, "{name}");
		assert_eq!(places(decoder.as_mut(), &second), flushed, "{name}, flushed");
		assert_eq!(
			decoder.lost(),
			if flushed.is_empty() { 16 } else { 0 },
			"{name}, flushed"
		);
	}
}

#[test]
fn a_lost_picture_is_never_silent() {
	for name in decoders() {
		check_losses(name);
	}
}

/// A clean stream counts nothing. Every access unit that does not become a picture is counted or
/// refused, whatever the damage. The count only grows: neither the recovery at the next keyframe
/// nor a flush resets it.
fn check_losses(name: &str) {
	type Damage = fn(&Bytes) -> Bytes;
	let truncated = |payload: &Bytes| payload.slice(..payload.len() - payload.len() / 4);
	let garbage = |payload: &Bytes| Bytes::from(vec![0xff; payload.len()]);
	let header = |_: &Bytes| Bytes::from_static(b"\0\0\0\x01\x65\x80\x80");
	let damages: [(&str, Damage); 3] = [("truncated", truncated), ("garbage", garbage), ("header", header)];
	let streams = [
		split(SEQ_PATTERN.bitstream),
		split(MAIN_YELLOW.bitstream),
		split(include_bytes!("test_data/bframes_64x64_pattern_30f.h264")),
	];

	for (index, units) in streams.iter().enumerate() {
		let mut decoder = open(name).unwrap();
		assert_eq!(places(decoder.as_mut(), units).len(), units.len(), "{name} {index}");
		assert_eq!(decoder.lost(), 0, "{name} lost a picture of clean stream {index}");
		assert_eq!(
			decoder.undecoded(),
			0,
			"{name} left one of clean stream {index} undecoded"
		);

		for (what, damage) in damages {
			for at in [0, 2] {
				let case = format!("{name} stream {index} {what} at {at}");
				let mut decoder = open(name).unwrap();
				let mut before = 0;
				let (mut out, mut refused) = (0, 0);
				for (place, unit) in units.iter().enumerate() {
					let payload = if place == at {
						damage(&unit.payload)
					} else {
						unit.payload.clone()
					};
					match decoder.decode_all(payload, unit.timestamp, unit.keyframe) {
						Ok(frames) => out += frames.len(),
						Err(_) => refused += 1,
					}
					assert!(decoder.lost() >= before, "{case}: the count went back");
					before = decoder.lost();
				}
				out += decoder.flush_all().unwrap().len();
				let lost = decoder.lost();
				assert!(lost >= before, "{case}: the flush reset the count");
				// Hardware may conceal the damage and still show the picture.
				let conceals = !matches!(name, "openh264" | "kodecs-h264" | "videotoolbox");
				assert!(conceals || out < units.len(), "{case}: nothing was damaged");
				let undecoded = decoder.undecoded();
				assert_eq!(out as u64 + refused + lost + undecoded, units.len() as u64, "{case}");

				// The next stream recovers, and adds nothing to the count.
				assert_eq!(places(decoder.as_mut(), units).len(), units.len(), "{case}");
				assert_eq!(decoder.lost(), lost, "{case}: the recovery changed the count");
				assert_eq!(decoder.undecoded(), 0, "{case}: the recovery left one undecoded");
			}
		}
	}

	// Metadata sent as a unit of its own never held a picture, so none is lost with it.
	let units = &streams[0];
	let config = Config {
		backend: Choice::Named(name.to_owned()),
		..Config::new()
	};
	let catalog = hang::catalog::VideoConfig::new(hang::catalog::H264 {
		in_band: true,
		profile: 0x42,
		constraints: 0,
		level: 30,
	});
	let mut decoder = super::decoder::Decoder::new(&catalog, &config).unwrap();
	let mut out = 0;
	for (place, unit) in units.iter().enumerate() {
		decoder.decode(&unit.payload, unit.timestamp, unit.keyframe).unwrap();
		if place == 0 {
			let sei = Bytes::from_static(b"\0\0\0\x01\x06\x05\x01\x00\x80");
			decoder.decode(&sei, Timestamp::from_micros(1).unwrap(), false).unwrap();
		}
		out += std::iter::from_fn(|| decoder.receive().unwrap()).count();
	}
	decoder.flush().unwrap();
	out += std::iter::from_fn(|| decoder.receive().unwrap()).count();
	assert_eq!(
		(out, decoder.lost()),
		(units.len(), 0),
		"{name}: metadata alone was lost"
	);
}
