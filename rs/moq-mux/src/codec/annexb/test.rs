//! What a track keeps of its parameter sets: bytes up to a limit, and never the frame around them.
//! A config record is held to the same limit.

use super::*;
use crate::codec::h264::{self, Avc1};
use crate::codec::h265::{
	self, Hvc1,
	fixtures::{PPS, SPS, VPS},
};

const H264_SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
const H264_PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];
const H264_IDR: &[u8] = &[0x65, 0x88, 0x84, 0x21];
const H265_IDR: &[u8] = &[0x26, 0x01, 0x80, 0xaa];

fn annexb<T: AsRef<[u8]>>(nals: impl IntoIterator<Item = T>) -> Bytes {
	let nals: Vec<_> = nals
		.into_iter()
		.map(|nal| Bytes::copy_from_slice(nal.as_ref()))
		.collect();
	build_prefix(&nals)
}

/// A NAL of `len` bytes that opens with `header` and the ue(v) `id`, padded with one bits.
fn set(header: &[u8], id: u32, len: usize) -> Vec<u8> {
	let code = id + 1;
	let width = 2 * (32 - code.leading_zeros()) - 1;
	let bits = code << (32 - width) | u32::MAX >> width;
	let mut nal = [header, &bits.to_be_bytes()].concat();
	assert!(len >= nal.len());
	nal.resize(len, 0xff);
	nal
}

fn h265_pps(layer: u8, id: u32, len: usize) -> Vec<u8> {
	set(&[34 << 1 | layer >> 5, (layer & 31) << 3 | 1], id, len)
}

/// Frames whose sets add up to the limit, one H.265 layer each, and a frame passing it by a byte.
fn h265_frames() -> (Vec<Bytes>, Bytes) {
	let base = VPS.len() + SPS.len() + PPS.len() + 20_000;
	let rest = MAX_PARAMETER_SET_BYTES - base - 5 * PARAMETER_SET_OVERHEAD;
	let frames = vec![
		annexb([VPS, SPS, PPS, H265_IDR]),
		annexb([&h265_pps(1, 0, 20_000)[..], H265_IDR]),
		annexb([&h265_pps(2, 0, rest)[..], H265_IDR]),
	];
	(frames, annexb([&h265_pps(2, 0, rest + 1)[..], H265_IDR]))
}

/// The same for H.264, whose SPS and PPS share the limit.
fn h264_frames() -> (Vec<Bytes>, Bytes) {
	let rest = MAX_PARAMETER_SET_BYTES - H264_SPS.len() - 2 * PARAMETER_SET_OVERHEAD;
	let frames = vec![
		annexb([H264_SPS, H264_PPS, H264_IDR]),
		annexb([&set(&[0x68], 0, rest)[..], H264_IDR]),
	];
	(frames, annexb([&set(&[0x68], 0, rest + 1)[..], H264_IDR]))
}

#[track_caller]
fn assert_too_large<T: std::fmt::Debug>(result: Result<T>) {
	let over = MAX_PARAMETER_SET_BYTES + 1;
	assert!(
		matches!(result, Err(Error::ParameterSetsTooLarge(bytes)) if bytes == over),
		"{result:?}"
	);
}

#[test]
fn in_band_keeps_sets_up_to_the_limit() {
	for (codec, (frames, over), idr) in [
		(InBandCodec::H264, h264_frames(), H264_IDR),
		(InBandCodec::H265, h265_frames(), H265_IDR),
	] {
		let mut tx = InBand::new(codec);
		for frame in frames {
			tx.transform(frame, true).unwrap().unwrap();
		}
		let full = tx.transform(annexb([idr]), true).unwrap().unwrap();

		// The refused frame leaves the kept sets as they were.
		assert_too_large(tx.transform(over, true));
		assert_eq!(tx.transform(annexb([idr]), true).unwrap().unwrap(), full);
	}
}

#[test]
fn config_records_keep_sets_up_to_the_limit() {
	let (frames, over) = h264_frames();
	let mut tx = Avc1::new();
	for frame in frames {
		tx.transform(frame).unwrap().unwrap();
	}
	let full = tx.avcc().unwrap().clone();
	assert_too_large(tx.transform(over).map_err(|err| match err {
		h264::Error::Annexb(err) => err,
		err => panic!("{err}"),
	}));
	assert_eq!(tx.avcc(), Some(&full));

	let (frames, over) = h265_frames();
	let mut tx = Hvc1::new();
	for frame in frames {
		tx.transform(frame).unwrap().unwrap();
	}
	let full = tx.hvcc().unwrap().clone();
	assert_too_large(tx.transform(over).map_err(|err| match err {
		h265::Error::Annexb(err) => err,
		err => panic!("{err}"),
	}));
	assert_eq!(tx.hvcc(), Some(&full));
}

/// The splitters keep sets across keyframes, and take them from an init, under the same limit. What
/// they refuse is dropped whole, so the next picture comes out as if it had never been there.
#[test]
fn splitters_keep_sets_up_to_the_limit() {
	#[track_caller]
	fn assert_refused(result: crate::Result<Vec<crate::container::Frame>>) {
		assert_too_large(result.map_err(|err| match err {
			crate::Error::Annexb(err) => err,
			err => panic!("{err}"),
		}));
	}

	let pts = moq_net::Timestamp::from_micros(0).unwrap();
	macro_rules! check {
		($split:ty, $frames:expr) => {{
			let (frames, over) = $frames;
			let kept = |split: &$split| {
				let cost = |nal: &Bytes| nal.len() + PARAMETER_SET_OVERHEAD;
				split.params().nals().map(cost).sum::<usize>()
			};
			let next = |split: &mut $split| {
				let mut out = split.decode(&frames[0], pts).unwrap();
				out.extend(split.flush(pts).unwrap());
				assert_eq!(out.len(), 1);
				out.remove(0).payload
			};
			let decoded = || {
				let mut split = <$split>::new();
				for frame in &frames {
					split.decode(frame, pts).unwrap();
					assert_eq!(split.flush(pts).unwrap().len(), 1);
				}
				assert_eq!(kept(&split), MAX_PARAMETER_SET_BYTES);
				split
			};
			let clean = next(&mut decoded());

			let mut split = decoded();
			assert_refused(split.decode(&over, pts).and_then(|_| split.flush(pts)));
			assert_eq!(kept(&split), MAX_PARAMETER_SET_BYTES);
			assert_eq!(next(&mut split), clean);

			// An init with a picture, and one with only the sets.
			for over in [&over[..], &over[..over.len() - START_CODE.len() - H264_IDR.len()]] {
				let mut split = <$split>::new();
				for frame in &frames {
					split.initialize(frame).unwrap();
				}
				assert_eq!(kept(&split), MAX_PARAMETER_SET_BYTES);
				assert_refused(split.initialize(over));
				assert_eq!(kept(&split), MAX_PARAMETER_SET_BYTES);
				assert_eq!(next(&mut split), clean);
			}
		}};
	}
	check!(h264::Split, h264_frames());
	check!(h265::Split, h265_frames());
}

/// Each set counts its overhead beside its bytes.
#[test]
fn every_set_counts_its_overhead() {
	let mut tx = InBand::new(InBandCodec::H265);
	tx.transform(annexb([VPS, SPS, PPS, H265_IDR]), true).unwrap().unwrap();
	let mut layers = (1..=17).map(|layer| {
		let frame = annexb((0..64).map(|id| h265_pps(layer, id, 6)).chain([H265_IDR.to_vec()]));
		tx.transform(frame, true)
	});
	assert!(layers.by_ref().take(14).all(|result| result.is_ok()));
	assert!(matches!(layers.next(), Some(Err(Error::ParameterSetsTooLarge(_)))));
}

/// Every id H.264 has, at several times the size an encoder gives a set.
#[test]
fn every_h264_id_fits() {
	let sps = (0..32).map(|id| set(&[0x67, 0x42, 0xc0, 0x1f], id, 160));
	let pps = (0..256).map(|id| set(&[0x68], id, 160));
	let frame = annexb(sps.chain(pps).chain([H264_IDR.to_vec()]));
	let mut tx = InBand::new(InBandCodec::H264);
	tx.transform(frame, true).unwrap().unwrap();
	let bare = tx.transform(annexb([H264_IDR]), true).unwrap().unwrap();
	assert_eq!(bare.len(), 288 * (4 + 160) + 4 + H264_IDR.len());
}

/// A kept set is a copy, so the frame it came in is freed with its last reader.
#[test]
fn kept_sets_release_their_frame() {
	let h264 = annexb([H264_SPS, H264_PPS, H264_IDR]);
	let h265 = annexb([VPS, SPS, PPS, H265_IDR]);

	let (mut avc1, mut hvc1) = (Avc1::new(), Hvc1::new());
	let mut in_band = [InBand::new(InBandCodec::H264), InBand::new(InBandCodec::H265)];
	avc1.transform(h264.clone()).unwrap().unwrap();
	in_band[0].transform(h264.clone(), true).unwrap().unwrap();
	hvc1.transform(h265.clone()).unwrap().unwrap();
	in_band[1].transform(h265.clone(), true).unwrap().unwrap();

	assert!(avc1.avcc().is_some() && hvc1.hvcc().is_some());
	assert!(h264.is_unique(), "a kept H.264 set holds its frame");
	assert!(h265.is_unique(), "a kept H.265 set holds its frame");
}

/// An avcC of one SPS and the PPS given, without the High profile's extension.
fn avcc(pps: &[&[u8]]) -> Vec<u8> {
	let mut out = vec![1, 0x42, 0xc0, 0x1f, 0xff, 0xe1];
	let count = [u8::try_from(pps.len()).unwrap()];
	for (count, nals) in [(&[][..], &[H264_SPS][..]), (&count[..], pps)] {
		out.extend_from_slice(count);
		for nal in nals {
			out.extend_from_slice(&u16::try_from(nal.len()).unwrap().to_be_bytes());
			out.extend_from_slice(nal);
		}
	}
	out
}

/// An hvcC of one VPS, one SPS and the PPS given.
fn hvcc(pps: &[&[u8]]) -> Vec<u8> {
	let mut out = h265::fixtures::hvcc()[..22].to_vec();
	out.push(3);
	for (nal_type, nals) in [(32, &[VPS][..]), (33, &[SPS]), (34, pps)] {
		out.push(0x80 | nal_type);
		out.extend_from_slice(&u16::try_from(nals.len()).unwrap().to_be_bytes());
		for nal in nals {
			out.extend_from_slice(&u16::try_from(nal.len()).unwrap().to_be_bytes());
			out.extend_from_slice(nal);
		}
	}
	out
}

/// An avcC and an hvcC whose sets add up to the limit, and each with one byte more.
pub(crate) fn records() -> [(InBandCodec, Vec<u8>, Vec<u8>); 2] {
	let pps = |sets: &[&[u8]]| {
		let others: usize = sets.iter().map(|set| set.len() + PARAMETER_SET_OVERHEAD).sum();
		vec![0xff; MAX_PARAMETER_SET_BYTES - others - PARAMETER_SET_OVERHEAD + 1]
	};
	let (h264, h265) = (pps(&[H264_SPS]), pps(&[VPS, SPS]));
	[
		(InBandCodec::H264, avcc(&[&h264[1..]]), avcc(&[&h264])),
		(InBandCodec::H265, hvcc(&[&h265[1..]]), hvcc(&[&h265])),
	]
}

/// Every parser of a config record holds it to the limit of the sets a track keeps.
#[test]
fn parsed_records_hold_sets_up_to_the_limit() {
	let [(_, avcc, avcc_over), (_, hvcc, hvcc_over)] = records();
	h264::Avcc::parse(&avcc).unwrap();
	h264::avcc_params(&avcc).unwrap();
	h265::Hvcc::parse(&hvcc).unwrap();
	h265::hvcc_params(&hvcc).unwrap();

	for refused in [
		h264::Avcc::parse(&avcc_over).map(drop),
		h264::avcc_params(&avcc_over).map(drop),
	] {
		assert_too_large(refused.map_err(|err| match err {
			h264::Error::Annexb(err) => err,
			err => panic!("{err}"),
		}));
	}
	for refused in [
		h265::Hvcc::parse(&hvcc_over).map(drop),
		h265::hvcc_params(&hvcc_over).map(drop),
	] {
		assert_too_large(refused.map_err(|err| match err {
			h265::Error::Annexb(err) => err,
			err => panic!("{err}"),
		}));
	}
}

/// Empty NAL units count their overhead, wherever a record lists them.
#[test]
fn a_record_of_many_empty_sets_is_refused() {
	let empty = [&[][..]; 1024];
	// 64 KiB holds 1024 at 64 bytes each, less a few for the VPS and SPS.
	InBandCodec::H265.check_record(&hvcc(&empty[4..])).unwrap();
	assert!(InBandCodec::H265.check_record(&hvcc(&empty)).is_err());

	// An avcC counts too few to pass on overhead alone, so its extension's SPS pass on bytes.
	let mut high = avcc(&[H264_PPS]);
	high.extend_from_slice(&[0xfd, 0xf8, 0xf8, 1]);
	InBandCodec::H264.check_record(&high).unwrap();
	high.extend_from_slice(&u16::MAX.to_be_bytes());
	high.resize(high.len() + usize::from(u16::MAX), 0xff);
	assert!(InBandCodec::H264.check_record(&high).is_err());
}

/// Bytes past the last set count too, as an export or import may keep the whole record.
#[test]
fn a_record_padded_past_the_limit_is_refused() {
	for (codec, mut record) in [
		(InBandCodec::H264, avcc(&[H264_PPS])),
		(InBandCodec::H265, hvcc(&[PPS])),
	] {
		record.resize(MAX_PARAMETER_SET_BYTES, 0);
		codec.check_record(&record).unwrap();
		record.push(0);
		assert!(codec.check_record(&record).is_err());
	}
}

/// A malformed record is its parser's to report, at any point it ends.
#[test]
fn a_truncated_record_passes_the_limit() {
	for (codec, record, _) in records() {
		for len in (0..60).chain([record.len() - 1]) {
			codec.check_record(&record[..len]).unwrap();
		}
	}
}
