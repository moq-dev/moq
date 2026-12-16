use super::*;

#[test]
fn ordered_span_yields() {
	kio::clock::sim::run(async {
		let broadcast = moq_net::broadcast::Info::new().produce();
		let info = moq_net::track::Info::default()
			.with_timescale(moq_net::Timescale::MILLI)
			.with_max_age(hang::container::MAX_AGE);
		let track = broadcast.create_track("video", info).unwrap();
		let last = 4097;
		for start in 0..=last {
			let frame = moq_net::frame::Frame::new(
				moq_net::Timestamp::from_millis(start).unwrap(),
				Bytes::from_static(b"x"),
			);
			track.append_group(frame).unwrap().finish_at(start + 1).unwrap();
		}
		let source = GroupTrack {
			broadcast: broadcast.consume(),
			track: track.consume(),
			timed: true,
		};
		// Exercise both a dense row and a sparse row that skips intervening groups.
		for stride in [1, last as usize] {
			let mut span = source.span(0, last);
			let mut size = Size::default();
			kio::clock::sim::yield_now().await;
			let mut yielded = false;
			for sequence in (0..=last).step_by(stride) {
				let group = std::future::poll_fn(|cx| {
					let result = span.poll_group(&kio::Waiter::new(cx.waker().clone()), sequence, &source.broadcast);
					yielded |= result.is_pending();
					result
				})
				.await
				.unwrap()
				.unwrap();
				assert_eq!(group.start, sequence);
				let mut read = GroupRead::read(&source, group);
				std::future::poll_fn(|cx| {
					read.poll_size(&kio::Waiter::new(cx.waker().clone()), &source.broadcast, &mut size)
				})
				.await
				.unwrap()
				.unwrap();
			}
			assert!(yielded);
			assert_eq!(size.bytes, (0..=last).step_by(stride).count());
		}
	});
}
