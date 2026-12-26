use super::*;

/// A track whose description carries its parameter sets gets its session at
/// open, which is where VideoToolbox answers whether it has a decoder for the
/// stream, and its first keyframe reuses that session.
#[test]
fn a_description_builds_the_session_at_open() {
	// x264's High profile SPS and PPS for a 64x64 picture.
	const SPS: &[u8] = &[
		0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
		0x00, 0x08, 0x3c, 0x48, 0x96, 0x58,
	];
	const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
	let parameter_sets = moq_mux::codec::annexb::build_prefix(&[Bytes::from_static(SPS), Bytes::from_static(PPS)]);
	let stream = Stream {
		parameter_sets: Some(parameter_sets.clone()),
		..Codec::H264.into()
	};

	let mut backend = VideoToolbox::new(&stream).unwrap();
	let opened: *const VTDecompressionSession = &*backend.session.as_ref().expect("no session at open").session;

	let split = Split::new(Codec::H264, parameter_sets).unwrap();
	backend.remember(split.vps, split.sps, split.pps);
	backend.ensure_session().unwrap();
	let session: *const VTDecompressionSession = &*backend.session.as_ref().expect("no session").session;
	assert!(
		ptr::eq(opened, session),
		"the keyframe's parameter sets rebuilt the session"
	);
}

/// Opening says whether VideoToolbox chose hardware, so a software fallback shows in logs.
#[test]
#[tracing_test::traced_test]
fn open_logs_whether_hardware_was_chosen() {
	const SPS: &[u8] = &[
		0x67, 0x64, 0x00, 0x0a, 0xac, 0xd9, 0x44, 0x26, 0xc0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03,
		0x00, 0x08, 0x3c, 0x48, 0x96, 0x58,
	];
	const PPS: &[u8] = &[0x68, 0xeb, 0xe3, 0xcb, 0x22, 0xc0];
	let stream = Stream {
		parameter_sets: Some(moq_mux::codec::annexb::build_prefix(&[
			Bytes::from_static(SPS),
			Bytes::from_static(PPS),
		])),
		..Codec::H264.into()
	};
	VideoToolbox::new(&stream).unwrap();
	assert!(logs_contain("opened video decoder"));
	assert!(
		logs_contain("hardware=Some("),
		"the session did not report hardware use"
	);
}

/// Pictures of a stream with B-frames come out in presentation order, each
/// with its own access unit's timestamp, including those still held for
/// reordering when the stream ends.
#[test]
fn b_frames_come_out_in_presentation_order() {
	let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
	crate::decode::conformance::check_presentation_order(NAME, &mut backend);
}

/// A stream whose SPS rules reordering out, by picture order count type 2
/// (x264's Baseline) or by a VUI depth of 0 (the VA-API encoder's Main),
/// returns each picture from the call that decoded it.
#[test]
fn a_stream_without_reordering_comes_out_as_it_decodes() {
	let fixtures: [(&str, &[u8]); 2] = [
		(
			"seq_64x64_pattern_5f.h264",
			include_bytes!("../../test_data/seq_64x64_pattern_5f.h264"),
		),
		(
			"main_poc0_64x64_pattern_5f.h264",
			include_bytes!("../../test_data/main_poc0_64x64_pattern_5f.h264"),
		),
	];
	for (name, stream) in fixtures {
		let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
		for (index, unit) in crate::decode::conformance::split(stream).into_iter().enumerate() {
			let decoded = backend
				.decode_all(unit.payload, unit.timestamp, unit.keyframe)
				.unwrap_or_else(|e| panic!("{name} failed to decode: {e}"));
			assert_eq!(
				decoded.iter().map(|frame| frame.timestamp).collect::<Vec<_>>(),
				[unit.timestamp],
				"{name}: access unit {index} did not come out as it decoded"
			);
		}
	}
}

/// An unscaled timestamp has no time to order a picture by, so it is
/// refused before VideoToolbox sees the access unit.
#[test]
fn an_unscaled_timestamp_is_refused() {
	let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
	let unit = crate::decode::conformance::split(include_bytes!("../../test_data/seq_64x64_pattern_5f.h264")).remove(0);
	assert!(backend.decode(unit.payload, Timestamp::unscaled(0), true).is_err());
	assert!(backend.session.is_none());
}

/// The B-frame fixture's access units: an IDR GOP of 15 pictures, then another.
/// In each GOP's decode order the third and fourth pictures after the IDR are
/// non-reference B-frames, so skipping one leaves the rest decodable.
fn bframes() -> Vec<crate::decode::conformance::AccessUnit> {
	crate::decode::conformance::split(include_bytes!("../../test_data/bframes_64x64_pattern_30f.h264"))
}

/// Decode `unit` stamped at `millis`, returning the timestamps that came out.
fn decode_at(backend: &mut VideoToolbox, unit: &crate::decode::conformance::AccessUnit, millis: u64) -> Vec<u128> {
	backend
		.decode_all(
			unit.payload.clone(),
			Timestamp::from_millis(millis).unwrap(),
			unit.keyframe,
		)
		.unwrap_or_else(|e| panic!("the access unit at {millis}ms failed to decode: {e}"))
		.into_iter()
		.map(|frame| frame.timestamp.as_millis().unwrap())
		.collect()
}

/// Stand in for iOS tearing a hardware decoder down while its app is in the
/// background: the session refuses every later frame with `kVTInvalidSessionErr`.
fn invalidate(backend: &VideoToolbox) {
	unsafe { backend.session.as_ref().expect("no live session").session.invalidate() };
}

/// A session the system invalidates mid-stream hands back the pictures it had
/// decoded, skips delta frames it can no longer decode without failing, and
/// restarts at the next keyframe. Pictures leading that keyframe reference the
/// lost GOP and are skipped, but only until the next uninterrupted keyframe.
#[test]
fn an_invalidated_session_reopens_at_the_next_keyframe() {
	let units = bframes();
	let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
	let mut got = Vec::new();

	got.extend(decode_at(&mut backend, &units[0], 0));
	got.extend(decode_at(&mut backend, &units[1], 10));
	invalidate(&backend);
	// The lost session drains the pictures held for reordering: 0 and 10.
	got.extend(decode_at(&mut backend, &units[2], 11));
	assert_eq!(got, [0, 10], "the pictures from before the loss were not handed back");
	// A delta frame without a keyframe to restart from is skipped, not refused.
	got.extend(decode_at(&mut backend, &units[3], 13));
	assert!(backend.session.is_none(), "a delta frame reopened the session");
	assert_eq!(backend.lost(), 2, "both delta frames were lost");

	// The second GOP restarts decoding at 12. Its non-reference B-frame stamped
	// 9 leads the restart, so it is skipped.
	got.extend(decode_at(&mut backend, &units[15], 12));
	got.extend(decode_at(&mut backend, &units[16], 20));
	got.extend(decode_at(&mut backend, &units[17], 18));
	got.extend(decode_at(&mut backend, &units[18], 9));
	got.extend(decode_at(&mut backend, &units[19], 19));

	// The same GOP again is an uninterrupted boundary, which keeps its leading
	// picture at 99.
	got.extend(decode_at(&mut backend, &units[15], 100));
	got.extend(decode_at(&mut backend, &units[16], 104));
	got.extend(decode_at(&mut backend, &units[17], 102));
	got.extend(decode_at(&mut backend, &units[18], 99));
	got.extend(
		backend
			.flush_all()
			.unwrap()
			.into_iter()
			.map(|frame| frame.timestamp.as_millis().unwrap()),
	);

	assert_eq!(
		&got[..3],
		[0, 10, 12],
		"the restart did not follow the drained pictures"
	);
	assert!(!got.contains(&9), "a leading picture of the restart came out: {got:?}");
	assert!(
		got.contains(&99),
		"a leading picture of a continuous GOP was skipped: {got:?}"
	);
	let mut decoded = got.clone();
	decoded.sort();
	assert_eq!(decoded, [0, 10, 12, 18, 19, 20, 99, 100, 102, 104]);
	assert_eq!(backend.lost(), 2, "a leading picture of the restart is not lost");
}

/// A keyframe whose own decode finds the session invalidated is decoded again
/// on a new session rather than lost.
#[test]
fn a_keyframe_on_an_invalidated_session_is_retried() {
	let units = bframes();
	let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
	let mut got = decode_at(&mut backend, &units[0], 0);
	invalidate(&backend);
	got.extend(decode_at(&mut backend, &units[15], 15));
	got.extend(decode_at(&mut backend, &units[16], 17));
	got.extend(
		backend
			.flush_all()
			.unwrap()
			.into_iter()
			.map(|frame| frame.timestamp.as_millis().unwrap()),
	);
	assert_eq!(got, [0, 15, 17]);
	assert_eq!(backend.lost(), 0);
}

/// Joining an H.265 open GOP skips the RASL pictures leading its CRA, which reference the GOP
/// before, and loses nothing. Fed the GOP before too, it decodes them.
#[test]
fn an_h265_open_gop_joins_at_its_keyframe() {
	use moq_mux::codec::annexb;

	let mut data = Bytes::from_static(include_bytes!("../../test_data/open_gop.h265"));
	let mut iter = NalIterator::new(&mut data);
	let mut nals: Vec<_> = iter.by_ref().map(|nal| nal.unwrap()).collect();
	nals.extend(iter.flush().unwrap());
	// One slice per picture, after any parameter sets.
	let units: Vec<_> = nals
		.split_inclusive(|nal| (nal[0] >> 1) & 0x3f <= 31)
		.map(annexb::build_prefix)
		.collect();
	// An IDR, the CRA it precedes, that CRA's three leading pictures, and three trailing.
	let millis = [0, 4, 2, 1, 3, 7, 6, 5];
	assert_eq!(units.len(), millis.len());

	for (from, want) in [(0, vec![0, 1, 2, 3, 4, 5, 6, 7]), (1, vec![4, 5, 6, 7])] {
		let mut backend = VideoToolbox::new(&Codec::H265.into()).unwrap();
		let mut got = Vec::new();
		for index in from..units.len() {
			let timestamp = Timestamp::from_millis(millis[index]).unwrap();
			got.extend(backend.decode_all(units[index].clone(), timestamp, index < 2).unwrap());
		}
		got.extend(backend.flush_all().unwrap());
		let got: Vec<_> = got.iter().map(|frame| frame.timestamp.as_millis().unwrap()).collect();
		assert_eq!(got, want);
		assert_eq!(backend.lost(), 0);
	}
}

/// H.264 syntax elements, most significant bit first.
#[derive(Default)]
struct Bits {
	bytes: Vec<u8>,
	len: usize,
}

impl Bits {
	fn bits(&mut self, value: u32, count: u32) {
		for shift in (0..count).rev() {
			if self.len.is_multiple_of(8) {
				self.bytes.push(0);
			}
			*self.bytes.last_mut().unwrap() |= ((value >> shift & 1) as u8) << (7 - self.len % 8);
			self.len += 1;
		}
	}

	/// Exp-Golomb coded values, `ue(v)`.
	fn golomb(&mut self, values: &[u32]) {
		for value in values {
			self.bits(value + 1, 2 * (value + 1).ilog2() + 1);
		}
	}

	/// The NAL unit these make under `header`, with its start code. Nothing here needs escaping.
	fn nal(mut self, header: u8) -> Vec<u8> {
		self.bits(1, 1);
		[&[0, 0, 0, 1, header][..], &self.bytes].concat()
	}
}

/// `frames` gray 64x64 frames, each coded as two fields in access units of their own.
fn field_coded(frames: u32) -> Vec<Bytes> {
	let mut sps = Bits::default();
	sps.bits(77 << 16 | 30, 24); // Main, level 3
	// Id, 4-bit frame_num, order count type 0 with 4-bit lsb, one reference.
	sps.golomb(&[0, 0, 0, 0, 1]);
	sps.bits(0, 1);
	sps.golomb(&[3, 1]); // 4 macroblocks by 2 pairs
	sps.bits(0b0_0_1_0_0, 5); // field coding, no MBAFF, direct_8x8, no cropping or VUI
	let mut pps = Bits::default();
	pps.golomb(&[0, 0]);
	pps.bits(0, 2); // CAVLC
	pps.golomb(&[0, 0, 0]);
	pps.bits(0, 3);
	pps.golomb(&[0, 0, 0]);
	pps.bits(0b100, 3); // slices control deblocking

	let mut units = vec![[sps.nal(0x67), pps.nal(0x68)].concat()];
	for field in 0..2 * frames {
		let idr = field == 0;
		let mut slice = Bits::default();
		slice.golomb(&[0, 7, 0]); // first macroblock, all I, PPS
		slice.bits(field / 2, 4);
		slice.bits(0b10 | (field % 2), 2); // field_pic_flag, bottom_field_flag
		if idr {
			slice.golomb(&[0]);
		}
		slice.bits(field, 4); // pic_order_cnt_lsb
		slice.bits(0, if idr { 2 } else { 1 }); // reference marking
		slice.golomb(&[0, 1]); // QP, no deblocking
		for _ in 0..8 {
			slice.golomb(&[25]); // I_PCM
			slice.len = slice.bytes.len() * 8;
			slice.bytes.extend([0x80; 384]);
			slice.len += 384 * 8;
		}
		let nal = slice.nal(if idr { 0x65 } else { 0x61 });
		if idr {
			units[0].extend(nal);
		} else {
			units.push(nal);
		}
	}
	units.into_iter().map(Bytes::from).collect()
}

/// VideoToolbox returns a picture for each field sent as an access unit of its own, so an access
/// unit it returns none for is a dropped one even when two fields share a frame.
#[test]
fn each_field_of_a_clean_stream_is_a_picture() {
	let units = field_coded(4);
	assert_eq!(units.len(), 8);
	let mut backend = VideoToolbox::new(&Codec::H264.into()).unwrap();
	let mut pictures = 0;
	for (index, unit) in units.iter().enumerate() {
		let timestamp = Timestamp::from_millis(index as u64 * 20).unwrap();
		pictures += backend.decode_all(unit.clone(), timestamp, index == 0).unwrap().len();
	}
	pictures += backend.flush_all().unwrap().len();
	assert_eq!((pictures, backend.lost()), (units.len(), 0));
}

/// A kept parameter set is a copy, so it never holds the access unit it came in. Nothing here
/// opens a session, so no decoder has to accept the sets.
#[test]
fn kept_parameter_sets_release_their_access_unit() {
	let units: [(Codec, &[&[u8]]); 2] = [
		(Codec::H264, &[&[0x67, 0x64], &[0x68, 0xeb], &[0x65, 0x88]]),
		(
			Codec::H265,
			&[&[0x40, 0x01], &[0x42, 0x01], &[0x44, 0x01], &[0x26, 0x01, 0x80]],
		),
	];
	for (codec, nals) in units {
		let nals: Vec<_> = nals.iter().map(|nal| Bytes::copy_from_slice(nal)).collect();
		let unit = moq_mux::codec::annexb::build_prefix(&nals);
		let mut backend = VideoToolbox::new(&codec.into()).unwrap();
		let split = Split::new(codec, unit.clone()).unwrap();
		backend.remember(split.vps, split.sps, split.pps);
		assert_eq!(backend.param_sets().unwrap(), nals[..nals.len() - 1]);
		assert!(unit.is_unique(), "a kept {} set holds its access unit", codec.label());
	}
}

/// A kept parameter set is a copy, so it never holds the access unit it came in. Nothing here
/// opens a session, so no decoder has to accept the sets.
#[test]
fn kept_parameter_sets_release_their_access_unit() {
	let units: [(Codec, &[&[u8]]); 2] = [
		(Codec::H264, &[&[0x67, 0x64], &[0x68, 0xeb], &[0x65, 0x88]]),
		(
			Codec::H265,
			&[&[0x40, 0x01], &[0x42, 0x01], &[0x44, 0x01], &[0x26, 0x01, 0x80]],
		),
	];
	for (codec, nals) in units {
		let nals: Vec<_> = nals.iter().map(|nal| Bytes::copy_from_slice(nal)).collect();
		let unit = moq_mux::codec::annexb::build_prefix(&nals);
		let mut backend = VideoToolbox::new(&codec.into()).unwrap();
		let split = Split::new(codec, unit.clone()).unwrap();
		backend.remember(split.vps, split.sps, split.pps);
		assert_eq!(backend.param_sets().unwrap(), nals[..nals.len() - 1]);
		assert!(unit.is_unique(), "a kept {} set holds its access unit", codec.label());
	}
}
