use super::*;
use kodecs_h264::{Level, PicOrderCnt, Profile, Restriction, Sps, SpsBuilder, Timing, Vui};
use proptest::prelude::*;

fn empty_vui() -> Vui {
	Vui {
		aspect_ratio: None,
		overscan_appropriate: None,
		video_signal: None,
		chroma_loc: None,
		timing: None,
		nal_hrd: None,
		vcl_hrd: None,
		low_delay_hrd: false,
		pic_struct_present: false,
		restriction: None,
	}
}

fn annexb(sps: &Sps) -> Bytes {
	let mut bytes = Vec::new();
	sps.write(3, &mut bytes).unwrap();
	bytes.into()
}

proptest! {
	#[test]
	fn only_adds_the_restriction(
		id in 0..32u8,
		refs in 0..=16u8,
		width in 1..960u32,
		height in 1..540u32,
		timing in proptest::option::of((1..=1001u32, 1..=120000u32, any::<bool>())),
		padding in 0..8usize,
	) {
		let mut builder = SpsBuilder::new(Profile::High, Level::L6_2)
			.id(id)
			.resolution(width * 2, height * 2)
			.pic_order_cnt(PicOrderCnt::Decode)
			.max_num_ref_frames(refs);
		if let Some((num_units_in_tick, time_scale, fixed_frame_rate)) = timing {
			builder = builder.vui(Vui {
				timing: Some(Timing { num_units_in_tick, time_scale, fixed_frame_rate }),
				..empty_vui()
			});
		}
		let mut expected = builder.build().unwrap();
		let mut payload: Bytes = [annexb(&expected).as_ref(), &vec![0; padding]].concat().into();
		declare(&mut payload);
		expected.vui.get_or_insert_with(empty_vui).restriction = Some(Restriction {
			motion_vectors_over_pic_boundaries: true,
			max_bytes_per_pic_denom: 2,
			max_bits_per_mb_denom: 1,
			log2_max_mv_length_horizontal: 15,
			log2_max_mv_length_vertical: 15,
			max_num_reorder_frames: 0,
			max_dec_frame_buffering: refs.max(1),
		});
		prop_assert_eq!(Sps::parse(&payload[4..], usize::MAX).unwrap(), expected);
		let once = payload.clone();
		declare(&mut payload);
		prop_assert_eq!(payload, once);
	}
}

#[test]
fn respects_picture_order_and_uncropped_dpb_limit() {
	// At level 1, 11x9 macroblocks fit four pictures, even with a crop.
	let builder = SpsBuilder::new(Profile::Baseline, Level::L1).resolution(174, 142);
	for poc in [
		PicOrderCnt::Lsb { log2_max_lsb: 4 },
		PicOrderCnt::Cycle {
			delta_always_zero: true,
			offset_for_non_ref_pic: 0,
			offset_for_top_to_bottom_field: 0,
			offset_for_ref_frame: Vec::new(),
		},
		PicOrderCnt::Decode,
	] {
		for refs in [4, 5] {
			let sps = builder
				.clone()
				.pic_order_cnt(poc.clone())
				.max_num_ref_frames(refs)
				.build()
				.unwrap();
			let original = annexb(&sps);
			let mut payload = original.clone();
			declare(&mut payload);
			assert_eq!(payload != original, poc == PicOrderCnt::Decode && refs == 4);
		}
	}
}

#[tokio::test(start_paused = true)]
async fn decoder_hint_survives_reinjection_without_binding_the_catalog() {
	use crate::codec::h264::{Import, Split, fixtures, sps_reorder};
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog: crate::catalog::Producer = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let track = broadcast
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let subscriber = track.subscribe(moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::ALL]));
	let mut import = Import::new(track, catalog.reserve(), Default::default()).unwrap();
	let mut split = Split::new();
	let sps = SpsBuilder::new(Profile::Main, Level::L4)
		.resolution(640, 360)
		.pic_order_cnt(PicOrderCnt::Decode)
		.build()
		.unwrap();
	let idr = &[0, 0, 1, 0x65, 0x88, 0x84, 0x21];
	let first = [annexb(&sps).as_ref(), &[0, 0, 1], fixtures::PPS, idr].concat();
	for (ms, data) in [(0, first.as_slice()), (40, idr.as_slice())] {
		let pts = moq_net::Timestamp::from_millis(ms).unwrap();
		import.decode(split.decode(data, pts).unwrap()).unwrap();
		import.decode(split.flush(pts).unwrap()).unwrap();
	}
	let config = catalog.snapshot().video.renditions["video"].clone();
	assert_eq!(config.reorder, None);
	let mut media = crate::container::Consumer::new(subscriber, crate::catalog::hang::Wire::try_from(&config).unwrap());
	let _finished = import.finish().unwrap();
	for _ in 0..2 {
		let frame = media.read_frame().await.unwrap().unwrap();
		let mut data = frame.payload.as_ref();
		let nal = kodecs_h264::split_annex_b(&mut data, usize::MAX).unwrap().unwrap();
		assert_eq!(sps_reorder(nal).unwrap().depth, 0);
	}
}
