use crate::*;

#[test]
fn rejected_configs_leave_the_name_and_catalog_unchanged() {
	let origin = u32::try_from(moq_origin_create()).unwrap();
	// SAFETY: The path is a live three-byte string and the options are optional.
	let route = unsafe { moq_origin_route(origin, b"cam".as_ptr().cast(), 3, std::ptr::null()) };
	let route = u32::try_from(route).unwrap();
	let broadcast = u32::try_from(moq_route_broadcast(route)).unwrap();
	let snapshot = || {
		State::lock()
			.publish
			.catalog_snapshot(Id::try_from(broadcast).unwrap())
			.unwrap()
	};

	// SAFETY: The C configs contain only zeroable scalar fields and pointers. All non-null
	// pointers below borrow static byte strings of the indicated lengths.
	unsafe {
		let mut audio = moq_audio_config {
			name: b"main".as_ptr().cast(),
			name_len: 4,
			codec: b"pcm".as_ptr().cast(),
			codec_len: 3,
			sample_rate: 48_000,
			channel_count: 2,
			description: b"x".as_ptr(),
			description_len: 1,
			..std::mem::zeroed()
		};
		assert_eq!(moq_publish_audio_config(broadcast, &audio), MOQ_ERROR_MUX);
		assert!(snapshot().audio.renditions.is_empty());
		assert_eq!(
			moq_publish_catalog_section(broadcast, b"app".as_ptr().cast(), 3, b"{}".as_ptr().cast(), 2),
			0
		);

		audio.description = std::ptr::null();
		audio.description_len = 0;
		assert_eq!(moq_publish_audio_config(broadcast, &audio), 0);
		audio.channel_count = 1;
		assert_eq!(moq_publish_audio_config(broadcast, &audio), MOQ_ERROR_MUX);

		// A video cannot take the published audio's name until the audio is removed.
		let mut video = moq_video_config {
			name: audio.name,
			name_len: audio.name_len,
			codec: b"vp8".as_ptr().cast(),
			codec_len: 3,
			description: b"x".as_ptr(),
			description_len: 1,
			..std::mem::zeroed()
		};
		assert_eq!(moq_publish_video_config(broadcast, &video), MOQ_ERROR_MUX);
		assert!(snapshot().video.renditions.is_empty());
		assert_eq!(snapshot().audio.renditions["main"].channel_count, 2);
		assert_eq!(moq_publish_audio_remove(broadcast, audio.name, audio.name_len), 0);
		video.description = std::ptr::null();
		video.description_len = 0;
		assert_eq!(moq_publish_video_config(broadcast, &video), 0);
		video.description = b"x".as_ptr();
		video.description_len = 1;
		assert_eq!(moq_publish_video_config(broadcast, &video), MOQ_ERROR_MUX);
	}
	assert_eq!(moq_publish_close(broadcast), 0);
	assert_eq!(moq_route_free(route), 0);
	assert_eq!(moq_origin_close(origin), 0);
}
