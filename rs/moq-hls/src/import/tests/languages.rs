use super::*;

const LADDER: &str = r#"#EXT-X-STREAM-INF:BANDWIDTH=100000,RESOLUTION=640x360,CODECS="avc1.4d401f",AUDIO="aud"
low.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=500000,RESOLUTION=1280x720,CODECS="avc1.4d401f",AUDIO="aud"
high.m3u8
"#;

#[tokio::test(start_paused = true)]
async fn muxed_audio_comes_from_the_top_variant_only() {
	for ladder in [LADDER.to_owned(), LADDER.replace(",AUDIO=\"aud\"", "")] {
		let hls = discover(&format!("#EXTM3U\n{ladder}")).await;
		assert_eq!(hls.video.len(), 2);
		assert!(hls.video[0].playlist.path().ends_with("/high.m3u8"));
		assert!(hls.video[0].select.has_video() && hls.video[0].select.has_audio());
		assert!(hls.audio.is_empty());
		assert!(!hls.video[1].select.has_audio());
	}
}

#[tokio::test(start_paused = true)]
async fn mixed_group_publishes_each_source_once() {
	let files = Files::new();
	let master = format!(
		r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="other",NAME="Ignored",URI="unused.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Commentary",LANGUAGE="en",URI="alt.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Alias",URI="./es.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Español",LANGUAGE="es-419",DEFAULT=YES,URI="es.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="English",LANGUAGE="en"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Other"
{LADDER}"#
	);
	let (resource, playlist) = recording(4, false);
	for path in ["high", "low", "es", "alt"] {
		files.write(&format!("{path}.m3u8"), &playlist);
	}
	files.write("media.mp4", resource);
	files.write("master.m3u8", master);
	let (mut import, catalog, _) = import(files.url("master.m3u8"), false);
	import.init().await.unwrap();
	assert!(import.audio[0].playlist.path().ends_with("/es.m3u8"));
	let snapshot = catalog.snapshot();
	assert_eq!(snapshot.video.renditions.len(), 2);
	let mut audio: Vec<_> = snapshot
		.audio
		.renditions
		.values()
		.map(|a| (a.label.as_deref(), a.lang.as_deref()))
		.collect();
	audio.sort();
	assert_eq!(
		audio,
		[
			(Some("Commentary"), Some("en")),
			(Some("English"), Some("en")),
			(Some("Español"), Some("es-419"))
		]
	);

	let origin = moq_tokio::origin::spawn();
	let source = moq_mux::Source::new(origin.consume(), import.sink.broadcast.consume());
	let broadcaster = crate::export::Broadcaster::spawned(source, Default::default());
	let _finished = import.finish().unwrap();
	kio::clock::timeout(Duration::from_secs(5), broadcaster.advertised())
		.await
		.unwrap();
	let output = broadcaster.master_playlist(None);
	let parsed = m3u8_rs::parse_master_playlist_res(output.as_bytes()).unwrap();
	let mut exported: Vec<_> = parsed
		.alternatives
		.iter()
		.map(|entry| (Some(entry.name.as_str()), entry.language.as_deref()))
		.collect();
	exported.sort();
	assert_eq!(exported, audio, "{output}");
	assert_eq!(parsed.alternatives.iter().filter(|entry| entry.autoselect).count(), 2);
	assert!(
		parsed
			.alternatives
			.iter()
			.any(|entry| entry.default && entry.autoselect)
	);
}

#[tokio::test(start_paused = true)]
async fn separate_group_omits_empty_metadata_and_drops_muxed_audio() {
	let hls = discover(&format!(
		r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="",LANGUAGE="",URI="one.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aud",NAME="Deutsch",LANGUAGE="de",DEFAULT=YES,URI="two.m3u8"
{LADDER}"#
	))
	.await;
	assert_eq!(hls.audio.len(), 2);
	assert!(
		hls.video
			.iter()
			.all(|track| track.select.has_video() && !track.select.has_audio())
	);
	assert!(
		hls.audio
			.iter()
			.all(|track| track.select.has_audio() && !track.select.has_video())
	);
	assert_eq!(hls.audio[0].audio_lang.as_deref(), Some("de"));
	assert_eq!(hls.audio[1].audio_lang, None);
	assert_eq!(hls.audio[1].audio_label, None);
}
