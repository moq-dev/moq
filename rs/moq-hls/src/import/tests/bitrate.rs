use super::*;

/// A variant's `BANDWIDTH` is its peak segment rate, not the encoder ceiling a Hang `bitrate`
/// declares, so it picks variants and declares nothing: a source the export priced by its size
/// comes back unpriced rather than with that estimate as a ceiling that prunes transcode rungs.
#[tokio::test(start_paused = true)]
async fn a_variant_bandwidth_declares_no_bitrate() {
	for audio in [false, true] {
		let files = Files::new();
		let (group, attribute) = match audio {
			true => (
				"#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"aud.m3u8\"\n",
				",AUDIO=\"aud\"",
			),
			false => ("", ""),
		};
		let master = format!(
			"#EXTM3U\n{group}\
			#EXT-X-STREAM-INF:BANDWIDTH=6000000,AVERAGE-BANDWIDTH=4000000,RESOLUTION=1280x720,CODECS=\"avc1.4d401f\"{attribute}\nhigh.m3u8\n\
			#EXT-X-STREAM-INF:BANDWIDTH=1200000,AVERAGE-BANDWIDTH=800000,RESOLUTION=640x360,CODECS=\"avc1.4d401f\"{attribute}\nlow.m3u8\n"
		);
		let (resource, playlist) = recording(4, false);
		for path in ["high", "low", "aud"] {
			files.write(&format!("{path}.m3u8"), &playlist);
		}
		files.write("media.mp4", resource);
		files.write("master.m3u8", master);
		let (mut import, catalog, _) = import(files.url("master.m3u8"), false);
		import.init().await.unwrap();
		let snapshot = catalog.snapshot();
		let bitrates: Vec<_> = snapshot.video.renditions.values().map(|video| video.bitrate).collect();
		assert_eq!(bitrates, [None, None], "audio group: {audio}");
	}
}
