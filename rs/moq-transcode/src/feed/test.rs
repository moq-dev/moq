use super::*;
use crate::testing::*;
use moq_net::frame::Frame;

/// A feed of a 320x240 avc3 source track named `video`, decoded in software.
fn feed(source: &moq_net::broadcast::Producer) -> Feed {
	video_feed(source, None)
}

/// Split the x264 fixture in moq-video's conformance suite as the importer does.
fn intra_refresh() -> Vec<hang::container::Frame> {
	let data = include_bytes!("../../../moq-video/src/decode/test_data/intra_refresh_64x64_24f.h264");
	let mut split = moq_mux::codec::h264::Split::new();
	let mut units = split.decode(data, None).unwrap();
	units.extend(split.flush(None).unwrap());
	assert_eq!(units.len(), 24);
	units
		.into_iter()
		.enumerate()
		.map(|(index, unit)| {
			assert_eq!(unit.keyframe, index % 8 == 0);
			let place = index / 8 * 8 + [0, 4, 2, 1, 3, 7, 5, 6][index % 8];
			hang::container::Frame {
				timestamp: Timestamp::from_micros(place as u64 * FRAME).unwrap(),
				payload: unit.payload,
			}
		})
		.collect()
}

fn live(config: VideoConfig) -> (moq_net::broadcast::Producer, moq_net::track::Producer, Listener) {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = Feed::new(
		source.consume(),
		"video".into(),
		config,
		VideoOptions {
			decoder: software(&[]).decoder(),
			latest: None,
			decoded: Default::default(),
		},
	);
	(source, track, feed.listen())
}

async fn picture_at(listener: &mut Listener, index: u64) -> bool {
	let Some(Item::Frame { frame, ready }) = listener.recv().await else {
		panic!("missing picture {index}");
	};
	assert_eq!(frame.timestamp, Timestamp::from_micros(index * FRAME).unwrap());
	ready.is_some()
}

const RECOVERY: &[u8] = b"\x00\x00\x01\x06\x06\x01\x51\x80";

#[test]
fn a_refresh_picture_can_start_with_an_intra_slice() {
	// first_mb_in_slice and slice_type are (0, I) then (1, P).
	let intra = b"\x00\x00\x01\x61\xb8";
	let inter = b"\x00\x00\x01\x61\x58";
	let mut tail = h264::Tail::default();
	assert!(!tail.keyframe(&[RECOVERY, intra].concat(), None));
	assert!(!tail.keyframe(&[&intra[..], inter].concat(), None));
	assert!(tail.keyframe(&[RECOVERY, intra, inter].concat(), None));
}

#[tokio::test]
async fn a_pause_after_the_last_picture_keeps_references() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let (_source, track, mut listener) = live(picture(320, 240));
	let mut units = frames(0, 4);
	let mut second = units.split_off(2);
	// Signal a recovery point on a P picture that still needs the preceding group.
	second[0].payload = [RECOVERY, &second[0].payload].concat().into();
	media_group(&track, Open::Append, units).finish_at(2 * FRAME).unwrap();
	assert_eq!(read_group(&mut listener).await, (0, 2, true));
	clock.advance(SUPERSEDED).unwrap();
	tokio::task::yield_now().await;
	media_group(&track, Open::Append, second).finish_at(4 * FRAME).unwrap();
	let _finished = track.finish().unwrap();
	assert_eq!(read_group(&mut listener).await, (2 * FRAME, 2, true));
}

#[tokio::test]
async fn consecutive_intra_refresh_groups_keep_their_tail_pictures() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	for length_prefixed in [false, true] {
		let mut frames = intra_refresh();
		let mut config = moq_mux::codec::h264::config(&frames[0].payload).unwrap();
		if length_prefixed {
			let mut avc1 = moq_mux::codec::h264::Avc1::new();
			for frame in &mut frames {
				frame.payload = avc1.transform(frame.payload.clone()).unwrap().unwrap();
			}
			config.description = Some(avc1.avcc().unwrap().clone());
		}
		let (_source, track, mut listener) = live(config);
		media_group(&track, Open::Append, frames[..8].to_vec())
			.finish_at(8 * FRAME)
			.unwrap();
		assert_eq!(next_seen(&mut listener).await, Seen::Group(0));
		for index in 0..6 {
			assert!(!picture_at(&mut listener, index).await);
		}
		// Each additional submission releases just one cached picture. The P picture
		// opening the second group cannot by itself finish the first.
		let mut second = media_group(&track, Open::Append, vec![frames[8].clone()]);
		assert!(!picture_at(&mut listener, 6).await);
		assert!(listener.receiver.is_empty());
		extend(&mut second, frames[9..16].iter().cloned());
		second.finish_at(16 * FRAME).unwrap();
		assert!(!picture_at(&mut listener, 7).await);
		assert_eq!(next_seen(&mut listener).await, Seen::End(Some(8 * FRAME)));

		media_group(&track, Open::Append, frames[16..].to_vec())
			.finish_at(24 * FRAME)
			.unwrap();
		let _finished = track.finish().unwrap();
		for first in [8, 16] {
			assert_eq!(next_seen(&mut listener).await, Seen::Group(first * FRAME));
			for index in first..first + 8 {
				assert!(picture_at(&mut listener, index).await);
			}
			assert_eq!(next_seen(&mut listener).await, Seen::End(Some((first + 8) * FRAME)));
		}
		assert!(matches!(listener.recv().await, Some(Item::Finished)));
	}
}

/// moq-lite-06 and older deliver no group end, and an untimed track declares one in keys that
/// aren't times. Neither may cost a gradual refresh its references.
#[tokio::test]
async fn a_refresh_continues_groups_without_a_timed_end() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let frames = intra_refresh();
	for untimed in [false, true] {
		let source = moq_net::broadcast::Info::default().produce();
		let info = match untimed {
			true => moq_net::track::Info::default(),
			false => hang::container::track_info(hang::catalog::PRIORITY.video),
		};
		let track = source.create_track("video", info).unwrap();
		let options = VideoOptions {
			decoder: software(&[]).decoder(),
			latest: None,
			decoded: Default::default(),
		};
		let config = moq_mux::codec::h264::config(&frames[0].payload).unwrap();
		let mut listener = Feed::new(source.consume(), "video".into(), config, options).listen();
		let mut previous = None;
		for (key, units) in (0..).zip(frames.chunks(8)) {
			let group = if untimed {
				// The container keeps each time. The transport carries only the group key.
				let mut units = units.iter().map(|unit| {
					let mut buf = bytes::BytesMut::new();
					unit.encode(&mut buf).unwrap();
					Frame::new(Timestamp::unscaled(key), buf.freeze())
				});
				let mut group = track.append_group(units.next().unwrap()).unwrap();
				units.for_each(|unit| group.write_frame(unit).unwrap());
				group
			} else {
				media_group(&track, Open::Append, units.to_vec())
			};
			let end = untimed.then_some(group.start + 1);
			let start = group.start;
			match end {
				Some(end) => group.finish_at(end).unwrap(),
				None => group.finish().unwrap(),
			};
			// Keep up with the live edge. Two pictures of each group wait for the next one.
			let first = key * 8;
			if let Some(end) = previous.replace(end) {
				// Without an end to reach the next start, the feed names the run between them.
				if !untimed {
					let below = (first - 8) * FRAME + 1..first * FRAME;
					assert_eq!(next_seen(&mut listener).await, Seen::Skip(below));
				}
				picture_at(&mut listener, first - 2).await;
				picture_at(&mut listener, first - 1).await;
				assert_eq!(next_seen(&mut listener).await, Seen::End(end));
			}
			assert_eq!(next_seen(&mut listener).await, Seen::Group(start));
			for index in first..first + 6 {
				picture_at(&mut listener, index).await;
			}
		}
		let _finished = track.finish().unwrap();
		picture_at(&mut listener, 22).await;
		picture_at(&mut listener, 23).await;
		assert_eq!(next_seen(&mut listener).await, Seen::End(previous.unwrap()));
	}
}

#[tokio::test]
async fn a_failed_deferred_flush_costs_only_the_older_group() {
	let (sender, mut receiver) = broadcast::channel(CAPACITY);
	let frames = intra_refresh();
	let config = moq_mux::codec::h264::config(&frames[0].payload).unwrap();
	let options = VideoOptions {
		decoder: software(&[]).decoder(),
		latest: None,
		decoded: Default::default(),
	};
	let mut decoder = config.open(&options).await.unwrap();
	for group in 0..2 {
		VideoConfig::start(&mut decoder, group, &sender);
		// Both open on the IDR, so the second drains what the first left buffered.
		for (index, unit) in frames[..8].iter().enumerate() {
			let timestamp = Timestamp::from_micros(unit.timestamp.value() + group * 8 * FRAME).unwrap();
			let frame = moq_mux::container::Frame::new(timestamp, unit.payload.clone()).with_keyframe(index == 0);
			VideoConfig::decode(&mut decoder, frame, false, &sender).await.unwrap();
		}
		VideoConfig::boundary(&mut decoder, Some((group + 1, None)), &sender)
			.await
			.unwrap();
		decoder.fail_flush = group == 0;
	}
	VideoConfig::drain(&mut decoder, &sender).await.unwrap();
	let mut seen = Vec::new();
	let mut pictures = 0;
	while let Ok(item) = receiver.try_recv() {
		match item {
			Item::Frame { .. } => pictures += 1,
			Item::Group(start) => seen.push((Seen::Group(start), std::mem::take(&mut pictures))),
			Item::End(end) => seen.push((Seen::End(end), std::mem::take(&mut pictures))),
			Item::Lost => seen.push((Seen::Lost, std::mem::take(&mut pictures))),
			_ => panic!("unexpected item"),
		}
	}
	assert_eq!(
		seen,
		[
			(Seen::Group(0), 0),
			(Seen::Lost, 6),
			(Seen::Group(1), 0),
			(Seen::End(Some(2)), 8),
		]
	);
}

#[tokio::test]
async fn an_aborted_refresh_discards_only_its_own_buffered_pictures() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let frames = intra_refresh();
	let (_source, track, mut listener) = live(moq_mux::codec::h264::config(&frames[0].payload).unwrap());
	media_group(&track, Open::Append, frames[..8].to_vec())
		.finish_at(8 * FRAME)
		.unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(0));
	let second = media_group(&track, Open::Append, vec![frames[8].clone()]);
	for index in 0..7 {
		picture_at(&mut listener, index).await;
	}
	second.abort();
	picture_at(&mut listener, 7).await;
	assert_eq!(next_seen(&mut listener).await, Seen::End(Some(8 * FRAME)));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(8 * FRAME));
	assert!(matches!(listener.recv().await, Some(Item::Lost)));
}

/// A pipeline deeper than the input groups can hold several boundaries at once.
/// A loss of the middle picture is reported alongside the last one at flush.
#[test]
fn short_groups_close_in_submission_order_and_charge_each_loss_once() {
	let (sender, mut receiver) = broadcast::channel::<Item<()>>(CAPACITY);
	let mut tail = h264::Tail::default();
	let at = |n| Timestamp::from_micros(n * FRAME).unwrap();
	for n in 0..3 {
		tail.start(n, 0, &sender);
		tail.submit(at(n));
		tail.defer(Some(n + 1), at(n), 0, &sender);
		tail.reset_input();
	}
	assert!(matches!(receiver.try_recv(), Ok(Item::Group(0))));
	assert!(receiver.is_empty());
	assert_eq!(tail.picture(at(0), None, 1, &sender), Some((false, false)));
	tail.advance(1, &sender);
	assert!(matches!(receiver.try_recv(), Ok(Item::End(Some(1)))));
	assert!(matches!(receiver.try_recv(), Ok(Item::Group(1))));
	assert_eq!(tail.picture(at(2), None, 1, &sender), Some((false, false)));
	assert!(matches!(receiver.try_recv(), Ok(Item::Lost)));
	assert!(matches!(receiver.try_recv(), Ok(Item::Group(2))));
	tail.advance(1, &sender);
	assert!(matches!(receiver.try_recv(), Ok(Item::End(Some(3)))));
	assert!(receiver.is_empty());
	assert_eq!(tail.settled, 1);
}

#[test]
fn an_unreported_drop_costs_only_the_group_missing_a_picture() {
	let (sender, mut receiver) = broadcast::channel::<Item<()>>(CAPACITY);
	let mut tail = h264::Tail::default();
	let at = |n| Timestamp::from_micros(n * FRAME).unwrap();
	tail.start(0, 0, &sender);
	tail.submit(at(0));
	tail.defer(Some(1), at(0), 0, &sender);
	tail.reset_input();
	tail.start(1, 0, &sender);
	tail.submit(at(1));
	// The second group presents, but the first picture never came out.
	assert_eq!(tail.picture(at(1), Some(at(1)), 0, &sender), None);
	assert!(matches!(receiver.try_recv(), Ok(Item::Group(0))));
	assert!(matches!(receiver.try_recv(), Ok(Item::Lost)));
	assert!(matches!(receiver.try_recv(), Ok(Item::Group(1))));
	tail.defer(Some(2), at(1), 0, &sender);
	tail.reset_input();
	assert!(matches!(receiver.try_recv(), Ok(Item::End(Some(2)))));
	// The next IDR triggers a flush. Only now does the hardware count the drop.
	tail.start(2, 0, &sender);
	tail.flushed(1);
	tail.drain(1, false, &sender);
	assert!(tail.can_defer(1 - tail.settled));
}

#[test]
fn two_fields_can_share_a_picture_without_a_catalog_hint() {
	let (sender, mut receiver) = broadcast::channel::<Item<()>>(CAPACITY);
	let mut tail = h264::Tail::default();
	let fields = include_bytes!("../../../moq-video/src/decode/test_data/1080i.h264");
	let first = Timestamp::from_micros(0).unwrap();
	let second = Timestamp::from_micros(FRAME / 2).unwrap();
	tail.start(0, 0, &sender);
	assert!(!tail.keyframe(fields, None));
	tail.submit(first);
	tail.submit(second);
	tail.defer(Some(FRAME), first, 0, &sender);
	tail.reset_input();
	assert_eq!(tail.picture(first, None, 0, &sender), Some((false, false)));
	tail.drain(0, false, &sender);
	assert!(matches!(receiver.try_recv(), Ok(Item::Group(0))));
	assert!(matches!(receiver.try_recv(), Ok(Item::End(Some(FRAME)))));
}

#[test]
fn metadata_alone_owes_no_picture() {
	for (sei, slice, size) in [
		(RECOVERY, &b"\x00\x00\x01\x61\x58"[..], None),
		(&b"\x00\x05\x06\x06\x01\x51\x80"[..], &b"\x00\x02\x61\x58"[..], Some(2)),
	] {
		assert!(!h264::owes_picture(sei, size));
		assert!(h264::owes_picture(slice, size));
		assert!(h264::owes_picture(&[sei, slice].concat(), size));
	}
}

#[tokio::test]
async fn a_pause_skip_or_idr_drains_the_reordered_tail() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let frames = intra_refresh();
	let config = moq_mux::codec::h264::config(&frames[0].payload).unwrap();
	for action in ["pause", "skip", "idr"] {
		let (_source, track, mut listener) = live(config.clone());
		media_group(&track, Open::Append, frames[..8].to_vec())
			.finish_at(8 * FRAME)
			.unwrap();
		assert_eq!(next_seen(&mut listener).await, Seen::Group(0));
		for index in 0..6 {
			picture_at(&mut listener, index).await;
		}
		assert!(listener.receiver.is_empty());
		let mut idr = frames[0].clone();
		idr.timestamp = frames[8].timestamp;
		let _next = match action {
			"pause" => {
				clock.advance(SUPERSEDED).unwrap();
				None
			}
			"skip" => {
				track.requests().skip_groups(8 * FRAME..9 * FRAME);
				None
			}
			_ => Some(media_group(&track, Open::Append, vec![idr])),
		};
		for index in 6..8 {
			picture_at(&mut listener, index).await;
		}
		assert_eq!(next_seen(&mut listener).await, Seen::End(Some(8 * FRAME)), "{action}");
		if action == "idr" {
			assert_eq!(next_seen(&mut listener).await, Seen::Group(8 * FRAME));
		}
	}
}

#[tokio::test]
async fn a_loss_reported_only_at_flush_costs_the_older_group() {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	// First slice only of moq-video's two-slice BUFFERED_IDR. The decoder learns the
	// picture never finished when the next IDR forces a flush.
	let payload = bytes::Bytes::from_static(
		b"\
		\x00\x00\x00\x01\x67\x64\x00\x0a\xac\xe4\x25\xb0\x11\x00\x00\x03\
		\x00\x01\x00\x00\x03\x00\x3c\x0f\x12\x25\x12\x00\x00\x00\x01\x68\
		\xeb\xe3\xcb\x22\xc0\x00\x00\x01\x65\x88\x84\x00\xbf\xfe\xf6\xae\
		\xfc\xcb\x2b\x74\x7e\x95\x2f\x81",
	);
	let partial = hang::container::Frame {
		timestamp: Timestamp::from_micros(0).unwrap(),
		payload,
	};
	let (_source, track, mut listener) = live(moq_mux::codec::h264::config(&partial.payload).unwrap());
	media_group(&track, Open::Append, vec![partial])
		.finish_at(FRAME)
		.unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(0));
	media_group(&track, Open::Append, frames(1, 2))
		.finish_at(3 * FRAME)
		.unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Lost);
	assert_eq!(read_group(&mut listener).await, (FRAME, 2, true));
}

/// Read one group off `listener`: its key, how many frames it carried, and whether it
/// ended whole rather than lost.
async fn read_group(listener: &mut Listener) -> (u64, usize, bool) {
	let Some(Item::Group(key)) = listener.recv().await else {
		panic!("expected a group to start");
	};
	let mut frames = 0;
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { .. } => frames += 1,
			Item::End(_) => return (key, frames, true),
			Item::Lost => return (key, frames, false),
			Item::Skip(_) | Item::Group(_) | Item::Finished => panic!("group {key} never ended"),
		}
	}
}

#[tokio::test]
async fn the_reported_join_can_be_ahead_of_local_frames() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut pictures = frames(0, 5);
	let rest = pictures.split_off(1);
	let mut writer = media_group(&track, Open::Append, pictures);
	let mut group = writer.consume();
	let subscriber = Groups::Independent(Box::new(track.subscribe(None)));
	let feed = feed(&source);
	let inner = &feed.inner;
	let container = moq_mux::catalog::hang::Wire::try_from(&inner.config).unwrap();
	let mut decoder = inner.config.open(&inner.decoder).await.unwrap();
	let (sender, mut receiver) = broadcast::channel(CAPACITY);
	VideoConfig::start(&mut decoder, 0, &sender);
	assert!(matches!(receiver.try_recv(), Ok(Item::Group(0))));
	let mut skips = Skips::default();
	// The publisher reported frame 2, but only frame 0 has arrived here.
	let decoding = decode_group::<VideoConfig>(
		&container,
		&mut decoder,
		&mut group,
		Position::new(0, 2),
		&mut skips,
		&subscriber,
		&sender,
	);
	tokio::pin!(decoding);
	assert!(futures_util::poll!(&mut decoding).is_pending());
	extend(&mut writer, rest);
	writer.finish().unwrap();
	assert!(matches!(decoding.await, Decoded::Whole));
	for index in 0..5 {
		let Item::Frame { ready, .. } = receiver.try_recv().unwrap() else {
			panic!("expected picture")
		};
		assert_eq!(ready.is_some(), index > 2);
	}
}

/// A cold start decodes the cached current group as fast as the decoder runs, while a rung
/// reads nothing until its encoder opens. A whole GOP waits for it rather than lagging it
/// out of the very group a viewer joined on.
#[tokio::test]
async fn a_cold_start_keeps_a_whole_cached_gop_for_a_slow_rung() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	// Reads nothing until the decode is through the burst, as a rung opening its encoder.
	let mut slow = feed.listen();
	// Reads eagerly, which tells when that is.
	let mut eager = feed.listen();

	// Two seconds at 30 fps, cached whole by the time the feed reads it.
	let group = media_group(&track, Open::Append, frames(0, 60));
	group.finish().unwrap();

	assert_eq!(read_group(&mut eager).await, (0, 60, true));
	assert_eq!(read_group(&mut slow).await, (0, 60, true), "the slow rung lost the GOP");
}

/// A cold start decodes from the latest group, however recent the cached ones below it, and
/// keeps every later one until a budget from the live edge no longer reaches below the join.
#[tokio::test(start_paused = true)]
async fn a_cold_start_never_decodes_below_its_join() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let group = |first: u64| {
		let group = media_group(&track, Open::Append, frames(first, 2));
		group.finish_at((first + 2) * FRAME).unwrap();
	};
	let asked = || track.subscription().expect("the feed's subscription").ranges.to_vec();
	// Each a fraction of the budget behind the next.
	for first in [0, 2, 4] {
		group(first);
	}
	let feed = feed(&source);
	let mut listener = feed.listen();
	assert_eq!(read_group(&mut listener).await, (4 * FRAME, 2, true));
	assert_eq!(asked(), asking(Start::Time(4 * FRAME)).ranges.to_vec());

	group(6);
	assert_eq!(read_group(&mut listener).await, (6 * FRAME, 2, true));
	assert_eq!(asked(), asking(Start::Time(4 * FRAME)).ranges.to_vec());

	tokio::time::advance(SUPERSEDED).await;
	for first in [8, 10] {
		group(first);
		assert_eq!(read_group(&mut listener).await, (first * FRAME, 2, true));
		let budgeted = Start::Live {
			min: None,
			max: Some(SUPERSEDED),
		};
		assert_eq!(asked(), asking(budgeted).ranges.to_vec());
	}
}

/// A decoder that fell behind rejoins near the live edge rather than decoding every group that landed
/// meanwhile: it passes over the ones superseded for longer than the budget.
#[tokio::test(start_paused = true)]
async fn an_overloaded_feed_passes_over_what_was_superseded() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	// Just over a second each, at 30 fps.
	const LONG: u64 = 31;
	let group = |index: u64| {
		let group = media_group(&track, Open::Append, frames(index * LONG, 2));
		group.finish_at((index + 1) * LONG * FRAME).unwrap();
	};
	let feed = feed(&source);
	let mut listener = feed.listen();
	group(0);
	assert_eq!(read_group(&mut listener).await, (0, 2, true));
	tokio::time::advance(SUPERSEDED).await;
	group(1);
	assert_eq!(read_group(&mut listener).await, (LONG * FRAME, 2, true));

	for index in 2..=6 {
		group(index);
	}
	// Group 5 ends where the newest begins.
	for index in [5, 6] {
		assert_eq!(read_group(&mut listener).await, (index * LONG * FRAME, 2, true));
	}
}

/// What the feed says around a source's groups, its frames left out.
#[derive(Debug, PartialEq)]
enum Seen {
	Skip(std::ops::Range<u64>),
	Group(u64),
	End(Option<u64>),
	Lost,
}

/// The next item that isn't a frame.
async fn next_seen(listener: &mut Listener) -> Seen {
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { .. } => {}
			Item::Skip(groups) => return Seen::Skip(groups),
			Item::Group(key) => return Seen::Group(key),
			Item::End(end) => return Seen::End(end),
			Item::Lost => return Seen::Lost,
			Item::Finished => panic!("the source ended"),
		}
	}
}

/// The starts a source skips between its media-timed groups reach every listener ahead of the
/// group above them, across a pause past a whole group's End and past a lost group too.
#[tokio::test]
async fn the_source_skips_reach_the_listeners() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	let mut listener = feed.listen();
	let mut demand = track.demand();
	while !demand.wanted_changed().await.unwrap() {}
	// Held, so a group can be created without skipping below it, and a skip can land late.
	let requests = track.requests();

	// Two frames, then a pause: the group ends whole well before the next one starts.
	let first = media_group(&track, Open::Append, frames(0, 2));
	first.finish_at(2 * FRAME).unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(0));
	assert_eq!(next_seen(&mut listener).await, Seen::End(Some(2 * FRAME)));

	// Appending says nothing starts since the previous group, which the feed names in full.
	let lost = media_group(&track, Open::Append, frames(60, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(1..60 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(60 * FRAME));
	lost.abort();
	assert_eq!(next_seen(&mut listener).await, Seen::Lost);

	let last = media_group(&track, Open::Append, frames(150, 2));
	last.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(60 * FRAME + 1..150 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(150 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// A group the source created without skipping below it may still have neighbors there.
	let unproven = media_group(&track, Open::Create(&requests), frames(200, 2));
	unproven.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Group(200 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// A skip landing after the group above it, while the source pauses, is named at once.
	requests.skip_groups(150 * FRAME + 1..200 * FRAME);
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(150 * FRAME + 1..200 * FRAME));
	let next = media_group(&track, Open::Append, frames(250, 2));
	next.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(200 * FRAME + 1..250 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(250 * FRAME));
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));

	// One landing while the group above it is still arriving is named with its next frame,
	// not held until a group that may never come.
	let mut open = media_group(&track, Open::Create(&requests), frames(300, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Group(300 * FRAME));
	requests.skip_groups(250 * FRAME + 1..300 * FRAME);
	extend(&mut open, frames(302, 2));
	assert_eq!(next_seen(&mut listener).await, Seen::Skip(250 * FRAME + 1..300 * FRAME));
	open.finish().unwrap();
	assert_eq!(next_seen(&mut listener).await, Seen::End(None));
}

/// A source packet that fails to decode costs its own group: every listener hears it lost,
/// and the next group decodes whole on the reset decoder rather than the feed dying with it.
#[tokio::test]
async fn a_corrupt_packet_costs_only_its_group() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let feed = feed(&source);
	let mut listener = feed.listen();

	let mut corrupt = media_group(&track, Open::Append, frames(0, 2));
	// A truncated container timestamp: no hang frame at all.
	corrupt
		.write_frame(Frame::new(
			moq_net::Timestamp::from_micros(66_666).unwrap(),
			&[0xffu8][..],
		))
		.unwrap();
	extend(&mut corrupt, frames(3, 2));
	corrupt.finish().unwrap();
	let (key, _, whole) = read_group(&mut listener).await;
	assert_eq!((key, whole), (0, false), "the corrupt group ended whole");

	let clean = media_group(&track, Open::Append, frames(5, 2));
	clean.finish().unwrap();
	// The append skips the starts between, which the feed names ahead of the group.
	assert!(matches!(listener.recv().await, Some(Item::Skip(range)) if range.end == 5 * FRAME));
	assert_eq!(read_group(&mut listener).await, (5 * FRAME, 2, true));
}

/// A pull handle's demand rides the listeners' decode rather than opening its own: it reads the
/// very pictures they do. Alone it keeps the source subscribed and decoding with no queue behind
/// it, and dropping it lets the source go.
#[tokio::test]
async fn a_demand_shares_the_listeners_decode() {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let slot = decoded::Producer::default();
	let mut pull = slot.consume();
	let writer = slot.writer();
	let feed = video_feed(&source, Some(writer.clone()));
	let wanted = track.demand();

	// The slot holds the feed's demand while the handle is open.
	writer.bind(&feed);
	crate::rung::until_wanted(&wanted, true).await.unwrap();
	let mut listener = feed.listen();
	media_group(&track, Open::Append, frames(0, 3)).finish().unwrap();
	let mut listened = Vec::new();
	loop {
		match listener.recv().await.expect("the feed died") {
			Item::Frame { frame, .. } => listened.push(frame),
			Item::End(_) => break,
			Item::Group(_) | Item::Skip(_) => {}
			Item::Lost | Item::Finished => panic!("the group never ended"),
		}
	}
	assert_eq!(listened.len(), 3);
	let pulled = pull.next().await.unwrap();
	assert!(
		listened.iter().any(|frame| Arc::ptr_eq(frame, &pulled)),
		"the pull handle decoded on its own"
	);

	// The demand alone keeps decoding once the listener goes.
	drop(listener);
	media_group(&track, Open::Append, frames(3, 3)).finish().unwrap();
	while pull.next().await.unwrap().timestamp.as_micros().unwrap() != 5 * FRAME as u128 {}

	drop(pull);
	crate::rung::until_wanted(&wanted, false).await.unwrap();
}

/// A session that fails, here on a source track that does not exist yet, leaves the pull hold in
/// place, and [`Feed::revive`] starts a fresh one once there is something to read.
#[tokio::test]
async fn a_revived_feed_restarts_a_failed_session() {
	let source = moq_net::broadcast::Info::default().produce();
	let slot = decoded::Producer::default();
	let mut pull = slot.consume();
	let writer = slot.writer();
	let feed = video_feed(&source, Some(writer.clone()));
	writer.bind(&feed);
	// Attached to the session the hold started, so it sees that session die.
	let mut failed = feed.listen();
	assert!(failed.recv().await.is_none(), "the session outlived a missing track");
	drop(failed);

	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	feed.revive();
	crate::rung::until_wanted(&track.demand(), true).await.unwrap();
	media_group(&track, Open::Append, frames(0, 3)).finish().unwrap();
	while pull.next().await.unwrap().timestamp.as_micros().unwrap() != 2 * FRAME as u128 {}
}

/// A source whose packets script its decoder, which hands back which opened decoder took each.
#[derive(Clone)]
struct Scripted {
	config: hang::catalog::VideoConfig,
	log: Arc<Mutex<Vec<Call>>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
	Open,
	Reset,
}

struct ScriptedDecoder {
	id: usize,
	log: Arc<Mutex<Vec<Call>>>,
	/// Every later packet fails, though a reset says it worked.
	wedged: bool,
	/// A reset fails too.
	dead: bool,
	/// Packets dropped without failing.
	dropped: u64,
}

const GOOD: &[u8] = b"good";
const CORRUPT: &[u8] = b"corrupt";
/// Decodes to nothing, without failing.
const DROPPED: &[u8] = b"dropped";
const WEDGE: &[u8] = b"wedge";
const KILL: &[u8] = b"kill";
/// No hang frame at all, which fails before any decoder sees it.
const UNPARSED: &[u8] = b"unparsed";

fn broken() -> Error {
	moq_net::TimeOverflow.into()
}

impl Source for Scripted {
	type Options = ();
	type Decoder = ScriptedDecoder;
	type Frame = usize;
	const CONTINUOUS: bool = false;

	fn wire(&self) -> Result<moq_mux::catalog::hang::Wire, Error> {
		self.config.wire()
	}

	async fn open(&self, _: &()) -> Result<ScriptedDecoder, Error> {
		let mut log = self.log.lock().unwrap();
		log.push(Call::Open);
		Ok(ScriptedDecoder {
			id: log.iter().filter(|call| **call == Call::Open).count(),
			log: self.log.clone(),
			wedged: false,
			dead: false,
			dropped: 0,
		})
	}

	async fn decode(
		decoder: &mut ScriptedDecoder,
		frame: moq_mux::container::Frame,
		_: bool,
		sender: &broadcast::Sender<Item<usize>>,
	) -> Result<(), Error> {
		decoder.wedged |= frame.payload == WEDGE;
		decoder.dead |= frame.payload == KILL;
		if !decoder.wedged && frame.payload == DROPPED {
			decoder.dropped += 1;
			return Ok(());
		}
		if decoder.wedged || frame.payload != GOOD {
			return Err(broken());
		}
		let _ = sender.send(Item::Frame {
			frame: decoder.id,
			ready: None,
		});
		Ok(())
	}

	async fn boundary(
		_: &mut ScriptedDecoder,
		_: Option<(u64, Option<moq_net::Timestamp>)>,
		_: &broadcast::Sender<Item<usize>>,
	) -> Result<(), Error> {
		Ok(())
	}

	async fn lost(decoder: &mut ScriptedDecoder, _: &broadcast::Sender<Item<usize>>) -> Result<(), Error> {
		decoder.log.lock().unwrap().push(Call::Reset);
		if decoder.dead { Err(broken()) } else { Ok(()) }
	}

	fn dropped(decoder: &ScriptedDecoder) -> u64 {
		decoder.dropped
	}
}

/// Feed each group of packets, returning per group which decoder took each packet that decoded
/// and whether the group ended whole, and every open and reset the feed asked for.
async fn scripted(groups: &[&[&[u8]]]) -> (Vec<(Vec<usize>, bool)>, Vec<Call>) {
	let source = moq_net::broadcast::Info::default().produce();
	let track = source
		.create_track("video", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let log = Arc::new(Mutex::new(Vec::new()));
	let config = Scripted {
		config: hang::catalog::VideoConfig::new(hang::catalog::VideoCodec::VP8),
		log: log.clone(),
	};
	let mut listener = Feed::new(source.consume(), "video".into(), config, ()).listen();

	let mut seen = Vec::new();
	let mut index = 0;
	for packets in groups {
		let mut group: Option<moq_net::group::Producer> = None;
		for payload in *packets {
			let timestamp = moq_net::Timestamp::from_micros(index * FRAME).unwrap();
			index += 1;
			let mut buf = bytes::BytesMut::new();
			if *payload == UNPARSED {
				buf.extend_from_slice(&[0xff]);
			} else {
				let payload = bytes::Bytes::copy_from_slice(payload);
				hang::container::Frame { timestamp, payload }.encode(&mut buf).unwrap();
			}
			let frame = Frame::new(timestamp, buf.freeze());
			match &mut group {
				Some(group) => group.write_frame(frame).unwrap(),
				None => group = Some(track.append_group(frame).unwrap()),
			}
		}
		group.unwrap().finish().unwrap();

		let mut decoders = Vec::new();
		let whole = loop {
			match listener.recv().await.expect("the feed died") {
				Item::Frame { frame, .. } => decoders.push(frame),
				Item::End(_) => break true,
				Item::Lost => break false,
				Item::Group(_) | Item::Skip(_) => {}
				Item::Finished => panic!("the source ended"),
			}
		};
		seen.push((decoders, whole));
	}
	let log = log.lock().unwrap().clone();
	(seen, log)
}

/// A group that fails to parse or decode, or loses a packet silently, is lost, and the next decodes on the same decoder,
/// reset only when it took some of the lost one.
#[tokio::test]
async fn a_corrupt_group_keeps_its_decoder() {
	let clean = (vec![1, 1], true);
	assert_eq!(
		scripted(&[&[UNPARSED], &[GOOD, GOOD]]).await,
		(vec![(vec![], false), clean.clone()], vec![Call::Open]),
		"no packet reached the decoder"
	);
	assert_eq!(
		scripted(&[&[GOOD, UNPARSED, GOOD], &[GOOD, GOOD]]).await,
		(vec![(vec![1], false), clean.clone()], vec![Call::Open, Call::Reset]),
		"the group failed to parse part way"
	);
	assert_eq!(
		scripted(&[&[GOOD, CORRUPT, GOOD], &[GOOD, GOOD], &[CORRUPT], &[GOOD, GOOD]]).await,
		(
			vec![(vec![1], false), clean.clone(), (vec![], false), clean.clone()],
			vec![Call::Open, Call::Reset, Call::Reset]
		),
		"the decoder refused a packet"
	);
	assert_eq!(
		scripted(&[&[GOOD, DROPPED, GOOD], &[GOOD, GOOD], &[DROPPED], &[GOOD, GOOD]]).await,
		(
			vec![(vec![1, 1], false), clean.clone(), (vec![], false), clean],
			vec![Call::Open, Call::Reset, Call::Reset]
		),
		"the decoder dropped a packet without failing"
	);
}

/// A decoder whose reset fails is replaced, and so is one whose reset did not help: it fails the
/// next group it takes too.
#[tokio::test]
async fn a_decoder_that_cannot_be_reset_is_replaced() {
	assert_eq!(
		scripted(&[&[KILL], &[GOOD]]).await,
		(
			vec![(vec![], false), (vec![2], true)],
			vec![Call::Open, Call::Reset, Call::Open]
		),
		"the reset failed"
	);
	assert_eq!(
		scripted(&[&[WEDGE], &[UNPARSED], &[GOOD], &[GOOD]]).await,
		(
			vec![(vec![], false), (vec![], false), (vec![], false), (vec![2], true)],
			vec![Call::Open, Call::Reset, Call::Open]
		),
		"the reset did not help"
	);
}
