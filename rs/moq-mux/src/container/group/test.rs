use super::GroupConsumer;
use crate::catalog::hang::Wire as Hang;
use crate::container::{Kind, loc};
use moq_net::{Timescale, Timestamp, frame::Frame as WireFrame};

#[kio::test]
async fn the_last_picture_wins_a_tie_across_loc_scales() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(
			"media",
			moq_net::track::Info::default().with_timescale(Timescale::MILLI),
		)
		.unwrap();
	let at = Timestamp::from_millis(1).unwrap();
	let picture = |value, scale| {
		let mut frame = loc::Frame::new(value, bytes::Bytes::from_static(b"x"));
		frame.timescale = Some(scale);
		WireFrame::new(at, loc::encode(&frame).unwrap())
	};
	let mut group = track.append_group(picture(1_000_000, Timescale::NANO)).unwrap();
	group.write_frame(picture(1, Timescale::MILLI)).unwrap();
	let mut reader = GroupConsumer::new(group.consume(), Hang::loc(Kind::Video));
	group.finish_at(2).unwrap();
	assert_eq!(reader.read().await.unwrap().unwrap().duration, None);
	assert_eq!(
		reader
			.read()
			.await
			.unwrap()
			.unwrap()
			.duration
			.unwrap()
			.as_micros()
			.unwrap(),
		1000
	);
}

#[kio::test]
async fn decode_end_does_not_time_a_cts_tail() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(
			"media",
			moq_net::track::Info::default().with_timescale(Timescale::MILLI),
		)
		.unwrap();
	let group = track
		.append_group(WireFrame::new(Timestamp::from_millis(100).unwrap(), &[40u8, 1][..]))
		.unwrap();
	let mut reader = GroupConsumer::new(group.consume(), Hang::cts(Kind::Video));
	group.finish_at(160).unwrap();
	assert_eq!(reader.read().await.unwrap().unwrap().duration, None);
}

#[kio::test]
async fn a_suffix_does_not_establish_the_last_picture_in_presentation_order() {
	let broadcast = moq_net::broadcast::Info::new().produce();
	let track = broadcast
		.create_track(
			"media",
			moq_net::track::Info::default().with_timescale(Timescale::MILLI),
		)
		.unwrap();
	let picture = |dts, pts| {
		let mut picture = loc::Frame::new(pts, bytes::Bytes::from_static(b"x"));
		picture.timescale = Some(Timescale::MILLI);
		WireFrame::new(Timestamp::from_millis(dts).unwrap(), loc::encode(&picture).unwrap())
	};
	let mut group = track.append_group(picture(0, 0)).unwrap();
	group.write_frame(picture(1, 200)).unwrap();
	group.write_frame(picture(2, 100)).unwrap();
	let mut reader = GroupConsumer::new(group.consume().with_range(2..), Hang::loc(Kind::Video));
	group.finish_at(250).unwrap();
	assert_eq!(reader.read().await.unwrap().unwrap().duration, None);
}
