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

/// An undeclared rendition advertises the peak rate of the whole segments served: a smaller segment,
/// served again, never lowers it, and one a break cut short counts over the whole segment length.
#[tokio::test(start_paused = true)]
async fn an_undeclared_bandwidth_floors_at_the_peak_segment_served() {
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	let broadcast = moq_net::broadcast::Info::new().produce();
	let source = moq_mux::Source::new(origin.consume(), broadcast.consume());
	let renditions = renditions::Producer::spawned(Duration::from_secs(30));
	let config = AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2);
	let interval = Duration::from_secs(1);
	let rendition = Rendition::audio("audio".into(), &config, &source, interval, None, renditions.fanout()).unwrap();
	assert_eq!(rendition.segment, interval);
	assert_eq!(rendition.bandwidth(), DEFAULT_AUDIO_BITRATE, "nothing served yet");

	// 1 Mb/s, then 4 Mb/s, then the 1 Mb/s segment again.
	for bytes in [125_000, 500_000, 125_000] {
		rendition.serve(bytes, interval);
	}
	assert_eq!(rendition.bandwidth(), 4_000_000);

	// 600 kB in a tenth of a segment counts as 4.8 Mb/s, not 48.
	rendition.serve(600_000, interval / 10);
	assert_eq!(rendition.bandwidth(), 4_800_000);
	drop(driver);
}
