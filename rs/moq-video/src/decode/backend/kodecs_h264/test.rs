use super::*;
use crate::decode::conformance::{AccessUnit, BUFFERED_IDR, PARTIAL_P, b_frames, split};

fn at(millis: u64) -> Timestamp {
	Timestamp::from_millis(millis).unwrap()
}

/// I P P P I, one slice each.
fn sequence() -> Vec<AccessUnit> {
	split(include_bytes!("../../test_data/seq_64x64_pattern_5f.h264"))
}

/// Where the second slice of [`BUFFERED_IDR`] starts, start code included.
fn second_slice() -> usize {
	BUFFERED_IDR
		.windows(4)
		.rposition(|window| window == [0, 0, 1, 0x65])
		.unwrap()
}

/// Submits an access unit that costs its picture and nothing else.
fn lose(decoder: &mut KodecsH264, access_unit: impl Into<Bytes>, timestamp: Timestamp, keyframe: bool) {
	let lost = decoder.missing;
	assert!(
		decoder
			.decode_all(access_unit.into(), timestamp, keyframe)
			.unwrap()
			.is_empty()
	);
	assert_eq!(decoder.missing, lost + 1);
}

/// The two-slice keyframe decodes whole, at its own timestamp.
fn recovers(decoder: &mut KodecsH264, timestamp: Timestamp) {
	let mut frames = decoder
		.decode_all(Bytes::from_static(BUFFERED_IDR), timestamp, true)
		.unwrap();
	frames.extend(decoder.flush_all().unwrap());
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, timestamp);
	assert_eq!(decoder.missing, 0);
}

#[test]
fn missing_reference_recovers_at_the_next_keyframe() {
	let units = sequence();
	let mut decoder = KodecsH264::new(None);
	assert_eq!(
		decoder.decode_all(units[0].payload.clone(), at(0), true).unwrap().len(),
		1
	);
	// The first P picture never arrives, so the two behind it have no reference.
	lose(&mut decoder, units[2].payload.clone(), at(2), false);
	lose(&mut decoder, units[3].payload.clone(), at(3), false);
	let frames = decoder.decode_all(units[4].payload.clone(), at(4), true).unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, at(4));
	assert_eq!(decoder.missing, 0);
}

#[test]
fn damaged_later_slice_loses_the_picture() {
	let second = second_slice();
	// Cut in the slice's data, and in its header, which leaves the picture open.
	for end in [BUFFERED_IDR.len() - 4, second + 4] {
		let mut decoder = KodecsH264::new(None);
		lose(&mut decoder, &BUFFERED_IDR[..end], at(1), true);
		lose(&mut decoder, PARTIAL_P, at(2), false);
		recovers(&mut decoder, at(3));
	}
}

/// The decoder learns that a picture's last slice is missing only from the next
/// picture's first slice, which must not cost that picture too.
#[test]
fn missing_last_slice_spares_the_next_picture() {
	let mut decoder = KodecsH264::new(None);
	let partial = Bytes::from_static(&BUFFERED_IDR[..second_slice()]);
	assert!(decoder.decode_all(partial, at(1), true).unwrap().is_empty());
	assert!(
		decoder
			.decode_all(Bytes::from_static(BUFFERED_IDR), at(2), true)
			.unwrap()
			.is_empty()
	);
	assert_eq!(decoder.missing, 1);
	assert!(!decoder.keyframe_lost);
	let frames = decoder.flush_all().unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, at(2));
}

#[test]
fn flush_clears_damage() {
	let second = second_slice();
	for end in [second, second + 4, BUFFERED_IDR.len() - 4] {
		let mut decoder = KodecsH264::new(None);
		let damaged = Bytes::from_static(&BUFFERED_IDR[..end]);
		assert!(decoder.decode_all(damaged, at(1), true).unwrap().is_empty());
		assert!(decoder.flush_all().unwrap().is_empty());
		assert!(decoder.missing > 0);
		recovers(&mut decoder, at(1));
	}
}

#[test]
fn unsupported_stream_fails_until_flushed() {
	// Data partition B, which only the Extended profile codes.
	const PARTITION: &[u8] = b"\0\0\0\x01\x63\x80";
	let mut decoder = KodecsH264::new(None);
	assert!(decoder.decode(Bytes::from_static(PARTITION), at(1), true).is_err());
	assert!(decoder.flush_all().unwrap().is_empty());
	recovers(&mut decoder, at(2));
}

/// Metadata sent without a picture is not a lost one.
#[test]
fn an_access_unit_without_a_slice_loses_nothing() {
	let units = sequence();
	let mut decoder = KodecsH264::new(None);
	let pictures = decoder
		.decode_all(units[0].payload.clone(), units[0].timestamp, true)
		.unwrap();
	assert_eq!(pictures.len(), 1);
	let sei = Bytes::from_static(b"\0\0\0\x01\x06\x05\x01\x00\x80");
	assert!(decoder.decode_all(sei, units[1].timestamp, false).unwrap().is_empty());
	assert_eq!(decoder.lost(), 0);
}

/// A damaged access unit leaves the unfinished picture before it alone, so when that one never
/// finishes either, both are lost, however the decoder finds out.
#[test]
fn an_unfinished_picture_counts_beside_the_damage_after_it() {
	const HEADER: &[u8] = b"\0\0\0\x01\x41";
	let partial = Bytes::from_static(&BUFFERED_IDR[..second_slice()]);
	for next in [None, Some(BUFFERED_IDR)] {
		let mut decoder = KodecsH264::new(None);
		assert!(decoder.decode_all(partial.clone(), at(1), true).unwrap().is_empty());
		assert_eq!(decoder.lost(), 0);
		lose(&mut decoder, HEADER, at(2), false);
		assert_eq!(decoder.lost(), 1);
		if let Some(next) = next {
			decoder.decode_all(Bytes::from_static(next), at(3), true).unwrap();
			assert_eq!(decoder.lost(), 2, "the next picture revealed it");
		}
		let pictures = decoder.flush_all().unwrap().len();
		assert_eq!((pictures, decoder.lost()), (usize::from(next.is_some()), 2));
	}
}

/// Damage past the header drops the unfinished picture before it without saying so.
#[test]
fn an_unfinished_picture_dropped_unannounced_is_counted_by_the_flush() {
	let partial = Bytes::from_static(&BUFFERED_IDR[..second_slice()]);
	let mut decoder = KodecsH264::new(None);
	assert!(decoder.decode_all(partial.clone(), at(1), true).unwrap().is_empty());
	// The start of a picture of its own, cut in its first slice's data.
	let cut = partial.slice(..partial.len() - 4);
	assert!(decoder.decode_all(cut, at(2), true).unwrap().is_empty());
	assert!(decoder.flush_all().unwrap().is_empty());
	assert_eq!(decoder.lost(), 2);
}

/// A picture whose own damage is counted is not counted again when it never finishes.
#[test]
fn a_damaged_unfinished_picture_is_counted_once() {
	let mut decoder = KodecsH264::new(None);
	let damaged = Bytes::from_static(&BUFFERED_IDR[..second_slice() + 4]);
	lose(&mut decoder, damaged, at(1), true);
	assert!(decoder.flush_all().unwrap().is_empty());
	assert_eq!(decoder.lost(), 1);
}

/// The B-frame fixture with the VUI cut from its SPS, so nothing in the stream declares the two
/// pictures it reorders by.
fn undeclared_b_frames() -> Vec<AccessUnit> {
	undeclared(b_frames())
}

/// `units` with the VUI cut from every SPS.
fn undeclared(mut units: Vec<AccessUnit>) -> Vec<AccessUnit> {
	for unit in &mut units {
		let mut input = unit.payload.as_ref();
		let mut payload = Vec::new();
		while let Some(nal) = kodecs_h264::split_annex_b(&mut input, usize::MAX).unwrap() {
			if nal[0] & 0x1f == 7 {
				let mut sps = kodecs_h264::Sps::parse(nal, usize::MAX).unwrap();
				assert!(sps.vui.take().is_some(), "the fixture declares its depth");
				sps.write(nal[0] >> 5, &mut payload).unwrap();
			} else {
				payload.extend_from_slice(&[0, 0, 0, 1]);
				payload.extend_from_slice(nal);
			}
		}
		unit.payload = payload.into();
	}
	units
}

/// What came of a stream opened with a catalog `reorder`.
struct Reordered {
	/// The pictures' times, in the order they came out.
	times: Vec<u128>,
	/// The most pictures left held after an access unit.
	held: usize,
	lost: u64,
}

fn decode_with(reorder: Option<u8>, units: &[AccessUnit]) -> Reordered {
	let stream = Stream {
		reorder,
		..Codec::H264.into()
	};
	decode_stream(&stream, units)
}

fn decode_stream(stream: &Stream, units: &[AccessUnit]) -> Reordered {
	let mut decoder = KodecsH264::open(stream, &Config::new()).unwrap();
	let micros = |frame: Frame| frame.timestamp.as_micros().unwrap();
	let mut times = Vec::new();
	let mut held = 0;
	for (index, unit) in units.iter().enumerate() {
		let frames = decoder.decode_all(unit.payload.clone(), unit.timestamp, unit.keyframe);
		times.extend(frames.unwrap().into_iter().map(micros));
		held = held.max(index + 1 - times.len() - decoder.lost() as usize);
	}
	times.extend(decoder.flush_all().unwrap().into_iter().map(micros));
	Reordered {
		times,
		held,
		lost: decoder.lost(),
	}
}

fn presentation(units: &[AccessUnit]) -> Vec<u128> {
	let mut times: Vec<_> = units.iter().map(|unit| unit.timestamp.as_micros().unwrap()).collect();
	times.sort_unstable();
	times
}

/// Without a depth in the SPS, the catalog's keeps pictures from waiting for the buffer to fill.
#[test]
fn the_catalog_depth_bounds_an_undeclared_stream() {
	let units = undeclared_b_frames();
	let filled = decode_with(None, &units);
	assert!(filled.held > 2, "held only {} without a depth", filled.held);
	let bounded = decode_with(Some(2), &units);
	assert_eq!(bounded.held, 2);
	for decoded in [filled, bounded] {
		assert_eq!(decoded.times, presentation(&units));
		assert_eq!(decoded.lost, 0);
	}
}

/// Baseline rarely reorders, so its pictures come out at once when nothing declares a depth.
/// A catalog that does declare one is still believed. The fixture's SPS says Main, but it has only
/// I and P slices.
#[test]
fn undeclared_baseline_is_not_held_back() {
	let [_, pattern] = unreordered();
	let units = undeclared(pattern);
	for (h264_profile, reorder, held) in [
		(Some(66), None, 0),
		(Some(66), Some(2), 2),
		(Some(77), None, units.len()),
	] {
		let stream = Stream {
			h264_profile,
			reorder,
			..Codec::H264.into()
		};
		let decoded = decode_stream(&stream, &units);
		assert_eq!(decoded.times, presentation(&units));
		assert_eq!((decoded.held, decoded.lost), (held, 0), "{h264_profile:?} {reorder:?}");
	}
}

/// The depth the SPS declares wins over a catalog that disagrees.
#[test]
fn the_declared_depth_wins_over_the_catalog() {
	let units = b_frames();
	for reorder in [Some(0), Some(16)] {
		let decoded = decode_with(reorder, &units);
		assert_eq!(decoded.times, presentation(&units));
		assert_eq!((decoded.held, decoded.lost), (2, 0));
	}
}

/// A catalog depth below the true one costs only the pictures that come too late to present, not
/// the ones that reference them.
#[test]
fn a_catalog_depth_too_low_loses_only_late_pictures() {
	let units = undeclared_b_frames();
	let mut punctual: Vec<u128> = Vec::new();
	for unit in &units {
		let time = unit.timestamp.as_micros().unwrap();
		if punctual.last().is_none_or(|last| time > *last) {
			punctual.push(time);
		}
	}
	let decoded = decode_with(Some(0), &units);
	assert_eq!(decoded.times, punctual);
	assert_eq!(decoded.lost as usize, units.len() - punctual.len());
}

fn concat(units: &[AccessUnit]) -> Bytes {
	units.iter().flat_map(|unit| unit.payload.iter().copied()).collect()
}

/// An access unit of many coded pictures yields its first, and decoding stops at the second.
#[test]
fn an_access_unit_yields_one_picture() {
	let units = sequence();
	let mut decoder = KodecsH264::new(None);
	let frames = decoder.decode_all(concat(&units), at(0), true).unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(frames[0].timestamp, at(0));
	assert_eq!(decoder.lost(), 1, "decoding stopped at the second picture");

	for (index, unit) in units.iter().enumerate() {
		let timestamp = at(1 + index as u64);
		let frames = decoder
			.decode_all(unit.payload.clone(), timestamp, unit.keyframe)
			.unwrap();
		assert_eq!(frames.len(), 1);
		assert_eq!(frames[0].timestamp, timestamp);
	}
	assert!(decoder.flush_all().unwrap().is_empty());
	assert_eq!(decoder.lost(), 1);
}

/// Extra pictures held for reordering are dropped when they come out during a later access unit
/// or the flush.
#[test]
fn an_access_unit_yields_one_picture_despite_reordering() {
	let units = b_frames();
	let whole = decode_with(None, &units);
	assert_eq!((whole.times, whole.lost), (presentation(&units), 0));

	let mut decoder = KodecsH264::new(None);
	let mut frames = decoder.decode_all(concat(&units), at(0), true).unwrap();
	assert_eq!(frames.len(), 1);
	assert_eq!(decoder.lost(), 1, "decoding stopped at the second picture");

	let later = |unit: &AccessUnit| Timestamp::from_micros(unit.timestamp.as_micros().unwrap() as u64 + 1000).unwrap();
	for unit in &units {
		frames.extend(
			decoder
				.decode_all(unit.payload.clone(), later(unit), unit.keyframe)
				.unwrap(),
		);
	}
	frames.extend(decoder.flush_all().unwrap());
	let times: Vec<_> = frames
		.iter()
		.map(|frame| frame.timestamp.as_micros().unwrap())
		.collect();
	let mut want: Vec<_> = units.iter().map(|unit| later(unit).as_micros().unwrap()).collect();
	want.push(0);
	want.sort_unstable();
	assert_eq!(times, want);
	assert!(decoder.lost() > 1, "the held extras were dropped");
}

/// A slice NAL unit holding an IDR picture of one flat macroblock, for the parameter sets in
/// [`redundant_slices_are_not_another_picture`].
fn flat_idr(redundant: bool) -> Vec<u8> {
	let bits = [
		"1",                                 // first_mb_in_slice: 0
		"0001000",                           // slice_type: 7, I
		"1",                                 // pic_parameter_set_id: 0
		"0000",                              // frame_num
		"1",                                 // idr_pic_id: 0
		if redundant { "010" } else { "1" }, // redundant_pic_cnt
		"00",                                // no_output_of_prior_pics_flag, long_term_reference_flag
		"1",                                 // slice_qp_delta: 0
		"00100",                             // mb_type: 3, I_16x16 predicting DC, no AC or chroma coefficients
		"1",                                 // intra_chroma_pred_mode: 0, DC
		"1",                                 // mb_qp_delta: 0
		"1",                                 // coeff_token: no DC coefficients
		"1",                                 // rbsp_stop_one_bit
	]
	.concat();
	let mut nal = vec![0, 0, 0, 1, 0x65];
	nal.extend(
		bits.as_bytes()
			.chunks(8)
			.map(|byte| (0..8).fold(0, |value, bit| value << 1 | u8::from(byte.get(bit) == Some(&b'1')))),
	);
	nal
}

/// Redundant slices also start at the first macroblock, but the decoder skips them.
#[test]
fn redundant_slices_are_not_another_picture() {
	let units = sequence();
	let mut input = units[0].payload.as_ref();
	let nal = kodecs_h264::split_annex_b(&mut input, usize::MAX).unwrap().unwrap();
	let mut sps = kodecs_h264::Sps::parse(nal, usize::MAX).unwrap();
	(sps.id, sps.width_mbs, sps.height_mbs, sps.crop, sps.vui) = (0, 1, 1, None, None);
	sps.log2_max_frame_num = 4;
	sps.pic_order_cnt = kodecs_h264::PicOrderCnt::Decode;
	let mut parameters = Vec::new();
	sps.write(3, &mut parameters).unwrap();
	// PPS 0: CAVLC, with redundant_pic_cnt_present_flag its only flag set.
	parameters.extend_from_slice(b"\0\0\0\x01\x68\xce\x39\x80");
	let payload: Bytes = [parameters, flat_idr(false), flat_idr(true), flat_idr(true)]
		.concat()
		.into();
	let mut decoder = KodecsH264::new(None);
	for time in [at(0), at(1)] {
		let frames = decoder.decode_all(payload.clone(), time, true).unwrap();
		assert_eq!(frames.len(), 1);
		assert_eq!(frames[0].timestamp, time);
	}
	assert!(decoder.flush_all().unwrap().is_empty());
	assert_eq!(decoder.lost(), 0);
}

/// Streams whose SPS rules reordering out, by picture order count type 2 and by a VUI bound of 0.
fn unreordered() -> [Vec<AccessUnit>; 2] {
	[
		split(include_bytes!("../../test_data/main_64x64_yellow_5f.h264")),
		split(include_bytes!("../../test_data/main_poc0_64x64_pattern_5f.h264")),
	]
}

#[test]
fn a_stream_without_reordering_is_not_held_back() {
	for units in unreordered() {
		let mut decoder = KodecsH264::new(None);
		for unit in units {
			let frames = decoder.decode_all(unit.payload, unit.timestamp, unit.keyframe).unwrap();
			let timestamps: Vec<_> = frames.iter().map(|frame| frame.timestamp).collect();
			assert_eq!(timestamps, [unit.timestamp]);
		}
		assert!(decoder.flush_all().unwrap().is_empty());
	}
}

/// A stream may change its sequence, its picture size and whether it reorders without a flush.
#[test]
fn a_new_sequence_keeps_every_picture() {
	let [yellow, pattern] = unreordered();
	let small = || split(include_bytes!("../../test_data/seq_100x66_pattern_5f.h264"));
	let micros = |timestamp: Timestamp| timestamp.as_micros().unwrap() as u64;
	let pixels = |frame: &Frame| (frame.size(), frame.surface.to_i420().unwrap().data().to_vec());

	let mut decoder = KodecsH264::new(None);
	let (mut got, mut want) = (Vec::new(), Vec::new());
	let mut offset = 0;
	for units in [b_frames(), pattern, small(), b_frames(), yellow, small()] {
		let mut alone = KodecsH264::new(None);
		let mut expected = Vec::new();
		for unit in units {
			expected.extend(
				alone
					.decode_all(unit.payload.clone(), unit.timestamp, unit.keyframe)
					.unwrap(),
			);
			let timestamp = Timestamp::from_micros(offset + micros(unit.timestamp)).unwrap();
			got.extend(decoder.decode_all(unit.payload, timestamp, unit.keyframe).unwrap());
		}
		expected.extend(alone.flush_all().unwrap());
		for frame in &expected {
			want.push((offset + micros(frame.timestamp), pixels(frame)));
		}
		offset += 2_000_000;
	}
	got.extend(decoder.flush_all().unwrap());
	let got: Vec<_> = got
		.iter()
		.map(|frame| (micros(frame.timestamp), pixels(frame)))
		.collect();
	assert_eq!(got.len(), want.len());
	assert!(got == want, "a picture changed");
	assert_eq!(decoder.lost(), 0);
}
