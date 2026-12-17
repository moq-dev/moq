use super::*;

/// A ladder without audio: each variant's peak `BANDWIDTH` is its video's alone, so the catalog
/// declares it, rather than the `AVERAGE-BANDWIDTH` that picks variants. Once the variants name an
/// audio group, the peak counts that audio too, so the catalog declares nothing and leaves a
/// consumer to price the picture.
#[tokio::test(start_paused = true)]
async fn a_video_only_variant_declares_its_peak_bandwidth() {
	for audio in [false, true] {
		let dir = tempfile::tempdir().unwrap();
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
			std::fs::write(dir.path().join(format!("{path}.m3u8")), &playlist).unwrap();
		}
		let (mut import, catalog) = write_import(dir.path(), &resource, &master);
		import.init().await.unwrap();
		let snapshot = catalog.snapshot();
		let mut bitrates: Vec<_> = snapshot.video.renditions.values().map(|video| video.bitrate).collect();
		bitrates.sort();
		let expected = match audio {
			true => vec![None, None],
			false => vec![Some(1_200_000), Some(6_000_000)],
		};
		assert_eq!(bitrates, expected, "audio group: {audio}");
	}
}

/// Only a variant whose `CODECS` lists video alone, with no audio group, prices its video.
#[test]
fn only_a_video_only_peak_prices_the_video() {
	let master = parse_master(
		b"#EXTM3U\n\
		#EXT-X-STREAM-INF:BANDWIDTH=3000000,CODECS=\"avc1.4d401f\"\nvideo.m3u8\n\
		#EXT-X-STREAM-INF:BANDWIDTH=3000000,CODECS=\"avc1.4d401f,mp4a.40.2\"\nmuxed.m3u8\n\
		#EXT-X-STREAM-INF:BANDWIDTH=3000000\nunlabelled.m3u8\n\
		#EXT-X-STREAM-INF:BANDWIDTH=0,CODECS=\"hvc1.1.6.L93.B0\"\nzero.m3u8\n",
	)
	.unwrap();
	let peaks: Vec<_> = master.variants.iter().map(video_only_peak).collect();
	assert_eq!(peaks, [Some(3_000_000), None, None, None]);
}
