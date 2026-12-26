use super::*;

/// MPEG-TS segments need no `EXT-X-MAP`, so the refusal names the format rather than the tag alone.
#[tokio::test(start_paused = true)]
async fn mpeg_ts_segments_are_refused_by_name() {
	let playlist = "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXTINF:1,\n0.ts\n";
	let files = Files::new();
	files.write("0.ts", [0x47; 188]);
	files.write("media.m3u8", playlist);
	let (mut import, ..) = import(files.url("media.m3u8"), false);

	let error = import.init().await.unwrap_err();
	assert!(matches!(error, Error::MissingMap), "{error:?}");
	let message = error.to_string();
	assert!(
		message.contains("MPEG-TS") && message.contains("only fMP4"),
		"{message}"
	);
}
