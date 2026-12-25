//! FFmpeg's WHIP muxer (`ffmpeg -f whip`) as a publisher.
use super::*;

/// FFmpeg publishes H.264 and Opus over WHIP, and both play from the ingested broadcast.
/// FFmpeg answers the server's ICE checks without XOR-MAPPED-ADDRESS, which str0m alone
/// refuses, so ICE never completes without the agent's repair.
#[tokio::test]
async fn ffmpeg_publishes_over_whip() {
	kio::clock::host_time(); // real sockets and a real process
	let origin = moq_tokio::origin::spawn();
	let gateway = Gateway::new(&origin).await;

	let mut ffmpeg = tokio::process::Command::new("ffmpeg")
		.args(["-hide_banner", "-loglevel", "error", "-nostdin"])
		.args(["-re", "-f", "lavfi", "-i", "testsrc=size=160x120:rate=15"])
		.args(["-re", "-f", "lavfi", "-i", "sine"])
		.args(["-c:v", "libx264", "-profile:v", "baseline", "-pix_fmt", "yuv420p"])
		.args(["-tune", "zerolatency", "-bf", "0", "-g", "15"])
		.args(["-c:a", "libopus", "-ar", "48000", "-ac", "2", "-f", "whip"])
		.arg(gateway.url("whip/ingested").as_str())
		.kill_on_drop(true)
		.spawn()
		.expect("spawn ffmpeg");

	let mut follow = origin.consume().follow("ingested", None).unwrap();
	let ingested = tokio::select! {
		ingested = kio::clock::timeout(TIMEOUT, follow.available()) => ingested,
		status = ffmpeg.wait() => panic!("ffmpeg exited first: {status:?}"),
	};
	let ingested = ingested.expect("nothing ingested in time").unwrap().unwrap();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::new(&ingested, moq_mux::catalog::CatalogFormat::Hang)
		.await
		.expect("ingested catalog track");
	let catalog = loop {
		let catalog = tokio::select! {
			catalog = kio::clock::timeout(TIMEOUT, catalogs.next()) => catalog,
			status = ffmpeg.wait() => panic!("ffmpeg exited first: {status:?}"),
		};
		let catalog = catalog
			.expect("no catalog with both kinds in time")
			.expect("read ingested catalog")
			.expect("ingested catalog ended")
			.value;
		if !catalog.audio.renditions.is_empty() && !catalog.video.renditions.is_empty() {
			break catalog;
		}
	};

	let (name, config) = catalog.video.renditions.iter().next().unwrap();
	let track = ingested.track(name).unwrap().subscribe(None).await.unwrap();
	let mut video = Track::video(track, config).expect("ingested H.264 container");
	let (name, config) = catalog.audio.renditions.iter().next().unwrap();
	let track = ingested.track(name).unwrap().subscribe(None).await.unwrap();
	let mut audio = Track::opus(track, config).expect("ingested Opus container");
	assert!(!video.played().await.expect("the video track ended").is_empty());
	assert!(!audio.played().await.expect("the audio track ended").is_empty());

	ffmpeg.start_kill().unwrap();
}
