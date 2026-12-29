use super::*;

/// Publish the groups starting at `seconds`, each holding one keyframe, ending all but `stuck`.
fn write_groups(
	track: &moq_net::track::Producer,
	keyframe: fn(u64) -> moq_mux::container::Frame,
	seconds: impl IntoIterator<Item = u64>,
	stuck: u64,
) -> Option<moq_net::group::Producer> {
	let mut open = None;
	for second in seconds {
		let frame = keyframe(second * 1_000_000);
		let frame = hang::container::Frame {
			timestamp: frame.timestamp,
			payload: frame.payload,
		};
		let mut payload = bytes::BytesMut::new();
		frame.encode(&mut payload).unwrap();
		let group = track
			.append_group(moq_net::frame::Frame::new(frame.timestamp, payload.freeze()))
			.unwrap();
		if second == stuck {
			open = Some(group);
		} else {
			group.finish().unwrap();
		}
	}
	open
}

fn segments(playlist: &str) -> usize {
	playlist.lines().filter(|line| line.starts_with("seg/")).count()
}

/// The first playlist of a cold rendition lists the whole backlog, not the segments read by the
/// time the first of them was: hls.js runs out of a shorter one before it reloads.
#[tokio::test(start_paused = true)]
async fn a_cold_playlist_lists_the_whole_backlog() {
	for config in [Default::default(), low_latency()] {
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).unwrap();
		let (_catalog, _, track, _media) = publish_video(&mut broadcast.broadcast().clone(), video_config(), timed());
		let open = write_groups(&track, |micros| vp8_frame(micros, true), [0, 2, 4, 6, 8, 10], 4).unwrap();

		let app = Server::spawned(origin.consume(), config).router();
		let request = tokio::spawn(oneshot_body(app, format!("/live/@{AT}/video/video0/media.m3u8")));
		// Segment 0 is listed by now, and the open group holds up the rest.
		kio::clock::sleep(READY_TIMEOUT / 5).await;
		assert!(!request.is_finished(), "answered from part of the backlog");
		open.finish().unwrap();
		let (status, playlist) = request.await.unwrap();
		assert_eq!(status, StatusCode::OK);
		assert_eq!(segments(&playlist), 5, "{playlist}");
	}
}

/// A backlog that stalls answers what it listed rather than nothing, also when its init is only in the media.
#[tokio::test(start_paused = true)]
async fn a_stalled_backlog_still_answers() {
	type Keyframe = fn(u64) -> moq_mux::container::Frame;
	let inline = hang::catalog::VideoConfig::new("avc3.42c01f".parse::<hang::catalog::VideoCodec>().unwrap());
	let codecs: [(_, Keyframe); 2] = [
		(video_config(), |micros| vp8_frame(micros, true)),
		(inline, |micros| avc3_frame(micros, true)),
	];
	for ((video, keyframe), config) in codecs
		.iter()
		.flat_map(|codec| [(codec, Default::default()), (codec, low_latency())])
	{
		let origin = moq_tokio::origin::spawn();
		let broadcast = origin.route("live", run()).unwrap();
		let (_catalog, _, track, _media) = publish_video(&mut broadcast.broadcast().clone(), video.clone(), timed());
		let _open = write_groups(&track, *keyframe, [0, 2, 4, 6, 8, 10], 4).unwrap();

		let app = Server::spawned(origin.consume(), config).router();
		let start = kio::clock::now();
		let (status, playlist) = oneshot_body(app, format!("/live/@{AT}/video/video0/media.m3u8")).await;
		assert_eq!(status, StatusCode::OK);
		assert!((1..5).contains(&segments(&playlist)), "{playlist}");
		assert!(start.elapsed() < READY_TIMEOUT * 2);
	}
}

async fn oneshot_body(app: axum::Router, uri: String) -> (StatusCode, String) {
	let response = oneshot(app, &uri).await;
	let status = response.status();
	let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
	(status, String::from_utf8(body.to_vec()).unwrap())
}
