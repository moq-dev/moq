use std::time::Duration;

use super::*;
use crate::fake::{self, Media, Server};
use moq_mux::catalog::Stream as _;

/// Real sockets, so a wall-clock bound on every wait instead of paused time.
const WAIT: Duration = Duration::from_secs(10);
/// 30 fps at the RTP video clock.
const FRAME: u32 = 3000;

#[expect(
	clippy::disallowed_methods,
	reason = "the watchdog runs on tokio's host timer: tests that install a manual clock advance the ambient one past it"
)]
async fn within<T>(what: &str, step: impl Future<Output = T>) -> T {
	tokio::time::timeout(WAIT, step)
		.await
		.unwrap_or_else(|_| panic!("{what} timed out"))
}

/// Make the test runtime's clock one only the test moves, so a setup step on a loaded runner
/// never reaches a deadline. Call it before anything reads the clock.
fn manual() -> kio::clock::Installed {
	kio::clock::Manual::new().install(&tokio::runtime::Handle::current())
}

/// A client whose session is placed on its first frame, unless a test waits for sender reports.
fn client(url: Url) -> Client {
	Client::new(url, Config::default()).unwrap().waiting(Duration::ZERO)
}

impl Client {
	/// Wait up to `wait` after the first frame for every stream's sender report.
	fn waiting(mut self, wait: Duration) -> Self {
		self.report_wait = wait;
		self
	}
}

fn broadcast() -> (moq_net::broadcast::Producer, moq_mux::catalog::Producer) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	(broadcast, catalog)
}

/// The first catalog snapshot with `video` video and `audio` audio renditions.
async fn catalog_with(
	catalog: &moq_mux::catalog::Producer,
	video: usize,
	audio: usize,
) -> moq_mux::catalog::hang::Catalog {
	let mut updates = catalog.consume().unwrap();
	within("the catalog", async {
		loop {
			let snapshot = updates
				.next()
				.await
				.expect("catalog update")
				.expect("catalog open")
				.value;
			if snapshot.video.renditions.len() == video && snapshot.audio.renditions.len() == audio {
				return snapshot;
			}
		}
	})
	.await
}

/// Subscribe to `name` from its first group, before it finishes and leaves the broadcast.
async fn subscribe(
	broadcast: &moq_net::broadcast::Producer,
	(name, container): (String, moq_mux::catalog::hang::Wire),
) -> moq_mux::container::Consumer<moq_mux::catalog::hang::Wire> {
	let subscription = moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
		moq_net::track::Start::Live {
			min: None,
			max: Some(Duration::from_secs(60)),
		},
	)]);
	let track = broadcast
		.consume()
		.track(&name)
		.unwrap()
		.subscribe(subscription)
		.await
		.unwrap();
	moq_mux::container::Consumer::new(track, container)
}

/// Every frame left on a track, failing unless it finishes cleanly.
async fn frames(
	mut reader: moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>,
) -> Vec<moq_mux::container::Frame> {
	let mut frames = Vec::new();
	within("the track to finish", async {
		while let Some(read) = reader.read().await.expect("track finishes cleanly") {
			if let moq_mux::container::Read::Frame { frame, .. } = read {
				frames.push(frame);
			}
		}
	})
	.await;
	frames
}

fn video_track(snapshot: &moq_mux::catalog::hang::Catalog) -> (String, moq_mux::catalog::hang::Wire) {
	let (name, config) = snapshot.video.renditions.iter().next().unwrap();
	(name.clone(), config.try_into().unwrap())
}

fn audio_track(snapshot: &moq_mux::catalog::hang::Catalog) -> (String, moq_mux::catalog::hang::Wire) {
	let (name, config) = snapshot.audio.renditions.iter().next().unwrap();
	(name.clone(), config.try_into().unwrap())
}

/// H.264 with the parameter sets only in the SDP, plus AAC: nothing publishes before the
/// first keyframe, which carries the SDP's SPS and PPS in band.
#[tokio::test]
async fn h264_and_aac_start_on_a_keyframe() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }, Media::Aac]).await;
	let (broadcast, mut catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull_finished(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(1000)).await;
	// Both streams' first RTP time captured at one instant, so each lands on its own.
	let captured = ntp(wall_now() - 100_000);
	session.report(0, 1000, captured).await;
	session.report(1, 1000, captured).await;
	// Before the first keyframe: dropped, audio included.
	session.aac(1, 1000, b"early").await;
	session.video(0, 1000, &[fake::H264_SLICE]).await;
	// Only the slice in band; the ingest inserts the SDP's parameter sets.
	session.video(0, 1000 + FRAME, &[fake::H264_IDR]).await;
	session.aac(1, 1000 + 2048, b"audio").await;
	session.video(0, 1000 + 2 * FRAME, &[fake::H264_SLICE]).await;

	let snapshot = catalog_with(&catalog, 1, 1).await;
	let video = snapshot.video.renditions.values().next().unwrap();
	let hang::catalog::VideoCodec::H264(h264) = &video.codec else {
		panic!("expected H.264, got {:?}", video.codec);
	};
	assert!(h264.in_band, "parameter sets ride in band");
	assert_eq!((h264.profile, h264.level), (0x42, 0x0d));
	assert_eq!((video.coded_width, video.coded_height), (Some(320), Some(240)));
	let audio = snapshot.audio.renditions.values().next().unwrap();
	assert!(matches!(audio.codec, hang::catalog::AudioCodec::AAC(_)));
	assert_eq!((audio.sample_rate, audio.channel_count), (48_000, 2));

	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	let audio = subscribe(&broadcast, audio_track(&snapshot)).await;
	session.close().await;
	let (end, finished) = within("the pull", pull).await.unwrap().unwrap();
	assert_eq!(end, End::Closed);
	catalog.finish().unwrap();
	assert_eq!(catalog.snapshot().video.renditions.len(), 1);
	assert_eq!(catalog.snapshot().audio.renditions.len(), 1);
	drop(finished);

	let video = frames(video).await;
	assert_eq!(video.len(), 2, "the slice before the keyframe never publishes");
	assert!(video[0].keyframe);
	assert_eq!(
		video[0].timestamp.as_micros().unwrap(),
		LEAD.as_micros() + 33_333,
		"one frame past the session start, after the lead"
	);
	let sps = [&[0, 0, 0, 1], fake::H264_SPS].concat();
	assert!(
		video[0].payload.windows(sps.len()).any(|window| window == sps),
		"the keyframe carries the SDP's SPS"
	);
	assert!(!video[1].keyframe);

	let audio = frames(audio).await;
	assert_eq!(audio.len(), 1, "audio before the keyframe never publishes");
	assert_eq!(audio[0].payload.as_ref(), b"audio");
	assert_eq!(
		audio[0].timestamp.as_micros().unwrap(),
		LEAD.as_micros() + 42_666,
		"two AAC frames past the session start, after the lead"
	);
}

/// An H.264 recovery point starts the broadcast, though retina flags only an IDR as a
/// keyframe, and it carries the SDP's parameter sets.
#[tokio::test]
async fn h264_starts_on_a_recovery_point() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_SLICE]).await;
	session.video(0, FRAME, &[fake::H264_RECOVERY, fake::H264_SLICE]).await;

	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.video(0, 2 * FRAME, &[fake::H264_SLICE]).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(frames.len(), 2, "the slice before the recovery point never publishes");
	assert!(frames[0].keyframe && !frames[1].keyframe);
	let sps = [&[0, 0, 0, 1], fake::H264_SPS].concat();
	assert!(
		frames[0].payload.windows(sps.len()).any(|window| window == sps),
		"the recovery point carries the SDP's SPS"
	);
	assert!(
		!frames[1].payload.windows(sps.len()).any(|window| window == sps),
		"a delta frame carries no parameter sets"
	);
}

/// An open-GOP CRA starts the broadcast, though retina flags only an IDR as a keyframe and
/// strips the parameter sets it carries. Its leading pictures, displayed before the session
/// started, are dropped rather than taken for a jump.
#[tokio::test]
async fn h265_starts_on_a_cra() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(FRAME)).await;
	session
		.video(
			0,
			FRAME,
			&[fake::H265_VPS, fake::H265_SPS, fake::H265_PPS, fake::H265_CRA],
		)
		.await;

	let snapshot = catalog_with(&catalog, 1, 0).await;
	let video = snapshot.video.renditions.values().next().unwrap();
	assert!(
		matches!(video.codec, hang::catalog::VideoCodec::H265(_)),
		"{:?}",
		video.codec
	);
	assert_eq!((video.coded_width, video.coded_height), (Some(320), Some(240)));

	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.video(0, 0, &[fake::H265_RASL]).await;
	session.video(0, 2 * FRAME, &[fake::H265_TRAIL]).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(frames.len(), 2, "the leading picture never publishes");
	assert!(frames[0].keyframe && !frames[1].keyframe);
	let sps = [&[0, 0, 0, 1], fake::H265_SPS].concat();
	assert!(
		frames[0].payload.windows(sps.len()).any(|window| window == sps),
		"the CRA carries its parameter sets"
	);
}

/// G.711, common on cameras, is skipped with one warning and the broadcast goes on
/// video-only.
#[tokio::test]
#[tracing_test::traced_test]
async fn g711_is_skipped() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }, Media::Pcmu]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	catalog_with(&catalog, 1, 0).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	assert!(logs_contain("audio/pcmu"));
}

#[tokio::test]
async fn no_supported_stream_is_refused() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::Pcmu]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });
	// DESCRIBE only: the client gives up before SETUP, so `accept` never sees a PLAY.
	let _accept = tokio::spawn(async move { server.accept(0).await });
	let err = within("the pull", pull).await.unwrap().unwrap_err();
	assert!(matches!(err, Error::NoSupportedStream(_)), "{err}");
}

/// A camera resetting its RTP clock mid-session ends the pull with `Jumped`, finishing
/// the tracks cleanly with only the frames before the jump.
#[tokio::test]
async fn a_timestamp_jump_ends_the_session() {
	kio::clock::host_time(); // real sockets
	// Parameter sets in band only, as many cameras send them.
	let server = Server::bind(vec![Media::H264 { sprop: false }]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(1000)).await;
	session
		.video(0, 1000, &[fake::H264_SPS, fake::H264_PPS, fake::H264_IDR])
		.await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	session.video(0, 1000 + FRAME, &[fake::H264_SLICE]).await;
	session.video(0, 0x8000_0000, &[fake::H264_IDR]).await;

	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Jumped);
	assert_eq!(frames(video).await.len(), 2);
}

/// Two sessions (a camera's SD and HD URLs) publish renditions of one broadcast. When one
/// session's timeline jumps, the caller ends the broadcast and restarts both under a fresh
/// identity, each new broadcast with its own catalog.
#[tokio::test]
async fn two_sessions_restart_together_on_a_jump() {
	kio::clock::host_time(); // real sockets
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let sd = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let hd = Server::bind(vec![Media::H265]).await;
	let sd_client = client(sd.url());
	let hd_client = client(hd.url());

	let (published_tx, mut published) = tokio::sync::mpsc::unbounded_channel();
	let caller = tokio::spawn({
		let origin = origin.clone();
		async move {
			let mut ends = Vec::new();
			for _ in 0..2 {
				let route = origin
					.route("camera", moq_net::origin::RouteOptions::default())
					.unwrap();
				let broadcast = route.broadcast();
				let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast.clone(), Default::default()).unwrap();
				published_tx
					.send((route.identity(), broadcast.clone(), catalog.clone()))
					.unwrap();
				// The first session to return ends the run. Keep both pull futures and the winner's
				// finished renditions alive while the shared catalog closes.
				let sd_catalog = catalog.clone();
				let hd_catalog = catalog.clone();
				let (end, finished) = {
					let mut sd_pull = std::pin::pin!(sd_client.pull_finished(broadcast, &sd_catalog));
					let mut hd_pull = std::pin::pin!(hd_client.pull_finished(broadcast, &hd_catalog));
					let selected = tokio::select! {
						end = &mut sd_pull => end.unwrap(),
						end = &mut hd_pull => end.unwrap(),
					};
					catalog.finish().unwrap();
					selected
				};
				ends.push(end);
				drop(finished);
				drop(sd_catalog);
				drop(hd_catalog);
				broadcast.close();
			}
			ends
		}
	});

	let mut identities = Vec::new();
	for run in 0..2 {
		let (identity, broadcast, catalog) = within("the broadcast", published.recv()).await.unwrap();
		identities.push(identity);
		let mut sd_session = within("SD PLAY", sd.accept(500)).await;
		let mut hd_session = within("HD PLAY", hd.accept(9000)).await;
		sd_session.video(0, 500, &[fake::H264_IDR]).await;
		hd_session.video(0, 9000, &[fake::H265_IDR]).await;

		let snapshot = catalog_with(&catalog, 2, 0).await;
		if run == 0 {
			let mut readers = Vec::new();
			for (name, config) in &snapshot.video.renditions {
				readers.push(subscribe(&broadcast, (name.clone(), config.try_into().unwrap())).await);
			}
			sd_session.video(0, 500 + FRAME, &[fake::H264_SLICE]).await;
			hd_session.video(0, 0x8000_0000, &[fake::H265_IDR]).await;
			// Both sessions' tracks finish cleanly: the jumped one's and the dropped one's.
			for reader in readers {
				assert!(frames(reader).await[0].keyframe);
			}
		} else {
			sd_session.close().await;
			hd_session.close().await;
		}
	}

	let ends = within("the caller", caller).await.unwrap();
	assert_eq!(ends[0], End::Jumped);
	assert_eq!(ends[1], End::Closed);
	assert_ne!(identities[1], identities[0], "the restart mints a fresh identity");
}

/// Credentials come out of the URL, never reach a log, and still authenticate.
#[tokio::test]
#[tracing_test::traced_test]
async fn credentials_ride_the_userinfo() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }])
		.await
		.with_basic_auth("admin", "p@ss word");
	let mut url = server.url();
	url.set_username("admin").unwrap();
	url.set_password(Some("p%40ss%20word")).unwrap();

	let client = client(url);
	let debug = format!("{client:?}");
	assert!(!debug.contains("admin") && !debug.contains("ss"), "{debug}");
	assert!(client.url.username().is_empty() && client.url.password().is_none());

	let (broadcast, catalog) = broadcast();
	let pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });
	let session = within("PLAY", server.accept(0)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	assert!(logs_contain("RTSP session playing"));
	assert!(!logs_contain("p@ss") && !logs_contain("p%40ss"));
}

/// A camera that keeps the session up but stops sending media ends the pull, so a caller
/// redials it rather than waiting forever, and aborts its tracks.
#[tokio::test]
async fn a_silent_session_stalls() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let mut reader = subscribe(&broadcast, video_track(&snapshot)).await;

	// Just short of the deadline the session is still up, so a frame still publishes.
	clock.advance(super::TIMEOUT - Duration::from_millis(1));
	session.video(0, FRAME, &[fake::H264_SLICE]).await;
	within("both frames", async {
		let mut frames = 0;
		while frames < 2 {
			let read = reader.read().await.unwrap().expect("track open");
			frames += usize::from(matches!(read, moq_mux::container::Read::Frame { .. }));
		}
	})
	.await;

	clock.advance(super::TIMEOUT);
	let err = within("the pull", pull).await.unwrap().unwrap_err();
	assert!(
		matches!(err, Error::Stalled(timeout) if timeout == super::TIMEOUT),
		"{err}"
	);
	// A stall is no end of the camera's content: the track aborts rather than finishing.
	let ended = within("the track to end", async {
		loop {
			match reader.read().await {
				Ok(Some(_)) => continue,
				ended => break ended,
			}
		}
	})
	.await;
	assert!(
		ended.is_err(),
		"a failed pull finished its track: {:?}",
		ended.map(|_| ())
	);
}

/// A camera that stops sending media but keeps sending RTCP reports still stalls.
#[tokio::test]
async fn rtcp_alone_stalls() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let catalog = catalog.clone();
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	// Published once the frame armed the deadline.
	catalog_with(&catalog, 1, 0).await;
	for _ in 0..4 {
		session.rtcp(0, 0).await;
		// On this current-thread runtime a yield resumes only after the I/O driver polls, so
		// the pull sees the report as readable before the clock moves. Its timeout polls the
		// read before the deadline, so it takes the report even when the deadline is due.
		tokio::task::yield_now().await;
		clock.advance(super::TIMEOUT / 4);
	}
	let err = within("the pull", pull).await.unwrap().unwrap_err();
	assert!(
		matches!(err, Error::Stalled(timeout) if timeout == super::TIMEOUT),
		"{err}"
	);
}

/// A video stream that never sends a keyframe would withhold the catalog while its audio
/// keeps the session alive, so the pull fails rather than idling.
#[tokio::test]
async fn a_stream_without_keyframes_stalls() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }, Media::Aac]).await;
	let (broadcast, catalog) = broadcast();
	let mut client = client(server.url());
	// Lengthened so the clock can run well ahead of the frames read and only the keyframe
	// deadline fires.
	client.timeout = 10 * KEYFRAME_TIMEOUT;
	let mut pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });

	let mut session = within("PLAY", server.accept(0)).await;
	let err = within("the pull", async {
		for frame in 0.. {
			session.video(0, frame * FRAME, &[fake::H264_SLICE]).await;
			session.aac(1, frame * 1600, b"audio").await;
			clock.advance(Duration::from_secs(1));
			tokio::select! {
				result = &mut pull => return result.unwrap().unwrap_err(),
				// A driver turn, so the pull can read what was sent.
				_ = kio::clock::sleep(Duration::ZERO) => {}
			}
		}
		unreachable!()
	})
	.await;
	assert!(
		matches!(err, Error::Stalled(timeout) if timeout == KEYFRAME_TIMEOUT),
		"{err}"
	);
}

/// A camera that answers PLAY and sends nothing fails on a keyframe timeout shorter than
/// the inactivity one, rather than waiting out the longer.
#[tokio::test]
async fn a_silent_camera_stalls_on_the_shorter_keyframe_timeout() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let mut client = client(server.url());
	client.keyframe_timeout = Duration::from_secs(2);
	let mut pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });

	let _session = within("PLAY", server.accept(0)).await;
	// Short of the 10 s inactivity timeout, so only the keyframe deadline can end it.
	let err = within("the pull", async {
		for _ in 0..9 {
			// Driver turns, so the pull reads the PLAY reply and reaches its timed read: on
			// this current-thread runtime a yield resumes only after the I/O driver polls.
			for _ in 0..20 {
				tokio::task::yield_now().await;
			}
			if pull.is_finished() {
				return (&mut pull).await.unwrap().unwrap_err();
			}
			clock.advance(Duration::from_secs(1));
		}
		panic!("the pull outlived its keyframe timeout")
	})
	.await;
	assert!(
		matches!(err, Error::Stalled(timeout) if timeout == Duration::from_secs(2)),
		"{err}"
	);
}

/// A keyframe held while the session waits for sender reports is owed to no keyframe
/// timeout shorter than that wait: it publishes when the wait ends, and only inactivity
/// ends the quiet session after it.
#[tokio::test]
async fn a_keyframe_held_for_reports_satisfies_the_keyframe_timeout() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let mut client = client(server.url()).waiting(super::REPORT_INTERVAL);
	client.keyframe_timeout = Duration::from_secs(2);
	let mut pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	held_past_keyframe_timeout(&clock, &mut pull).await;
}

/// A camera opening on a gradual-refresh recovery point, which retina calls no random access
/// point but the splitter publishes from, holds its keyframe through the report wait too.
#[tokio::test]
async fn a_recovery_point_held_for_reports_satisfies_the_keyframe_timeout() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let mut client = client(server.url()).waiting(super::REPORT_INTERVAL);
	client.keyframe_timeout = Duration::from_secs(2);
	let mut pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });

	let mut session = within("PLAY", server.accept(0)).await;
	// recovery_frame_cnt = 1.
	session
		.video(0, 0, &[&[0x06, 0x06, 0x01, 0x40, 0x80], fake::H264_SLICE])
		.await;
	held_past_keyframe_timeout(&clock, &mut pull).await;
}

/// Run a pull holding a keyframe for sender reports past its 2 s keyframe timeout, asserting
/// only the inactivity timeout ends it.
async fn held_past_keyframe_timeout(clock: &kio::clock::Installed, pull: &mut tokio::task::JoinHandle<Result<End>>) {
	let err = within("the pull", async {
		for second in 0..20 {
			// Driver turns, so the pull reads what was sent and reaches its timed read: on
			// this current-thread runtime a yield resumes only after the I/O driver polls.
			for _ in 0..20 {
				tokio::task::yield_now().await;
			}
			if pull.is_finished() {
				assert!(second >= 10, "ended after {second} s, before the inactivity timeout");
				return pull.await.unwrap().unwrap_err();
			}
			clock.advance(Duration::from_secs(1));
		}
		panic!("the pull outlived its inactivity timeout")
	})
	.await;
	assert!(
		matches!(err, Error::Stalled(timeout) if timeout == super::TIMEOUT),
		"{err}"
	);
}

/// A stream that pauses, such as motion-triggered video beside continuous audio, returns as
/// far ahead as it paused, which continues the timeline rather than jumping it.
#[tokio::test]
async fn a_paused_stream_is_not_a_jump() {
	kio::clock::host_time(); // real RTSP sockets, and the pause is real time
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let mut client = client(server.url());
	client.max_forward = Duration::from_millis(100);
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	// Half a second of silence, well past the 100ms allowance, then the matching timestamp.
	kio::clock::sleep(Duration::from_millis(500)).await;
	session.video(0, 45_000, &[fake::H264_SLICE]).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	assert_eq!(frames(reader).await.len(), 2);
}

/// A lost packet holds the video until the next keyframe rather than publishing pictures
/// whose references never arrived.
#[tokio::test]
async fn packet_loss_waits_for_a_keyframe() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.video(0, FRAME, &[fake::H264_SLICE]).await;
	session.lose(0, 1);
	session.video(0, 3 * FRAME, &[fake::H264_SLICE]).await;
	session.video(0, 4 * FRAME, &[fake::H264_SLICE]).await;
	// A keyframe that itself lost a packet is damaged too.
	session.lose(0, 1);
	session.video(0, 5 * FRAME, &[fake::H264_IDR]).await;
	session.video(0, 6 * FRAME, &[fake::H264_IDR]).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	let keyframes: Vec<bool> = frames.iter().map(|frame| frame.keyframe).collect();
	assert_eq!(
		keyframes,
		[true, false, true],
		"the slices after the loss never publish"
	);
}

/// A first keyframe that lost a packet is damaged, so the track opens on the next one.
#[tokio::test]
async fn a_lossy_first_keyframe_is_dropped() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let client = client(server.url());
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_SLICE]).await;
	session.lose(0, 1);
	session.video(0, 2 * FRAME, &[fake::H264_IDR]).await;
	session.video(0, 3 * FRAME, &[fake::H264_IDR]).await;

	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	let frames = frames(reader).await;
	assert_eq!(frames.len(), 1, "the lossy keyframe never publishes");
	assert_eq!(
		frames[0].timestamp.as_micros().unwrap(),
		LEAD.as_micros() + 100_000,
		"the track opens on the clean keyframe"
	);
}

/// A keyframe that lost a packet during a report wait publishes nothing, so it leaves the clean
/// group held before it to publish.
#[tokio::test]
async fn a_lossy_keyframe_keeps_the_held_group() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));

	let mut session = within("PLAY", server.accept(0)).await;
	let captured = wall_now();
	session.video(0, 0, &[fake::H264_IDR]).await;
	session.video(0, FRAME, &[fake::H264_SLICE]).await;
	session.lose(0, 1);
	session.video(0, 3 * FRAME, &[fake::H264_IDR]).await;
	session.report(0, 0, ntp(captured)).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(
		frames.len(),
		2,
		"the clean group publishes, the lossy keyframe does not"
	);
	assert!(frames[0].keyframe && !frames[1].keyframe);
}

/// A gradual-refresh recovery point during a report wait leaves the IDR held before it to
/// publish: its pictures are whole only once the refresh completes, which an IDR's are at once.
#[tokio::test]
async fn a_gradual_refresh_keeps_the_held_idr() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));

	let mut session = within("PLAY", server.accept(0)).await;
	let captured = wall_now();
	session.video(0, 0, &[fake::H264_IDR]).await;
	// recovery_frame_cnt = 1.
	session
		.video(0, FRAME, &[&[0x06, 0x06, 0x01, 0x40, 0x80], fake::H264_SLICE])
		.await;
	session.report(0, 0, ntp(captured)).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(frames.len(), 2, "the IDR publishes ahead of the recovery point");
}

/// A camera resetting its RTP clock during a report wait ends the pull with `Jumped`, rather
/// than its new keyframe replacing the group held before it and the wait going on.
#[tokio::test]
async fn a_timestamp_jump_during_the_wait_ends_the_session() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(10 * WAIT));

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	session.video(0, FRAME, &[fake::H264_SLICE]).await;
	session.video(0, 0x8000_0000, &[fake::H264_IDR]).await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Jumped);
	drop((broadcast, catalog));
}

/// The wall time `frame` advertises under the catalog's `sync.clock`, in Unix microseconds.
fn wall_of(snapshot: &moq_mux::catalog::hang::Catalog, frame: &moq_mux::container::Frame) -> i128 {
	let clock = snapshot.sync.clock.expect("the catalog advertises its clock");
	unix_micros(clock.wall_clock(frame.timestamp).unwrap())
}

/// The wall clock now, in Unix microseconds.
fn wall_now() -> i128 {
	unix_micros(kio::clock::wall())
}

/// `unix` microseconds as an NTP timestamp.
fn ntp(unix: i128) -> u64 {
	let secs = (unix.div_euclid(1_000_000) + NTP_UNIX) as u64;
	let frac = ((unix.rem_euclid(1_000_000) as u64) << 32).div_ceil(1_000_000);
	(secs << 32) | frac
}

const H265_KEYFRAME: &[&[u8]] = &[fake::H265_VPS, fake::H265_SPS, fake::H265_PPS, fake::H265_IDR];

/// Pull `server` into a fresh catalog with `client`, returning the broadcast, its catalog, and
/// the pull.
fn pull(
	client: Client,
) -> (
	moq_net::broadcast::Producer,
	moq_mux::catalog::Producer,
	tokio::task::JoinHandle<Result<End>>,
) {
	let (broadcast, catalog) = broadcast();
	let pull = tokio::spawn({
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		async move { client.pull(&broadcast, &catalog).await }
	});
	(broadcast, catalog, pull)
}

/// Without a sender report, `sync.clock` places the session's first frame at its arrival,
/// while its timestamps stay the session's own, moved by the lead.
#[tokio::test]
async fn the_catalog_clock_times_a_frame_at_its_arrival() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()));

	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.video(0, FRAME, &[fake::H265_TRAIL]).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(
		frames[0].timestamp.as_micros().unwrap(),
		LEAD.as_micros(),
		"the session's own timestamps, after the lead"
	);
	let wall = wall_of(&snapshot, &frames[0]);
	assert!(
		(sent..=listed).contains(&wall),
		"the first frame lands {} µs after it was sent, {} µs before the catalog listed it",
		wall - sent,
		listed - wall
	);
	assert_eq!(wall_of(&snapshot, &frames[1]) - wall, 33_333, "one frame later");
}

/// A camera's sender report times the session at capture: `sync.clock` places each frame where
/// the camera's NTP clock says it was taken, not when it arrived. Waiting for the report holds
/// the opening keyframe rather than dropping it.
#[tokio::test]
async fn a_sender_report_times_the_session_at_capture() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let client = client(server.url()).waiting(Duration::from_millis(200));
	let (broadcast, catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(1000)).await;
	session.video(0, 1000, H265_KEYFRAME).await;
	// The camera took the opening keyframe 300 ms before it arrived, on its NTP clock; its
	// report names the RTP time a second earlier.
	let captured = wall_now() - 300_000;
	session
		.report(0, 1000u32.wrapping_sub(90_000), ntp(captured - 1_000_000))
		.await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.video(0, 1000 + FRAME, &[fake::H265_TRAIL]).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(frames.len(), 2, "the keyframe held for the report publishes");
	assert!(frames[0].keyframe);
	assert_eq!(
		frames[0].timestamp.as_micros().unwrap(),
		LEAD.as_micros(),
		"the session's own timestamps, after the lead"
	);
	assert_eq!(
		wall_of(&snapshot, &frames[0]),
		captured,
		"timed at the camera's capture"
	);
	assert_eq!(wall_of(&snapshot, &frames[1]), captured + 33_333);
}

/// A report far from the frame's arrival is a camera clock set wrong: once the wait ends
/// without the arrivals coming to agree with it, the session is timed on arrival.
#[tokio::test]
#[tracing_test::traced_test]
async fn a_sender_report_far_from_arrival_is_ignored() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let client = client(server.url()).waiting(Duration::from_millis(200));
	let (broadcast, catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	// Captured 6 s before its arrival: longer than any camera takes.
	session.report(0, 0, ntp(sent - 6_000_000)).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let wall = wall_of(&snapshot, &frames(reader).await[0]);
	assert!(
		(sent..=listed).contains(&wall),
		"timed {} µs after it was sent",
		wall - sent
	);
	assert!(logs_contain("sender report far from the frame's arrival"));
}

/// A camera whose clock was never set reports NTP time zero, which no later frame brings
/// closer: the stream is timed at its arrivals once the wait is over, as without a report.
#[tokio::test]
async fn a_camera_clock_never_set_is_timed_at_arrival() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let client = client(server.url()).waiting(Duration::from_millis(200));
	let (broadcast, catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	session.rtcp(0, 0).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let wall = wall_of(&snapshot, &frames(reader).await[0]);
	assert!(
		(sent..=listed).contains(&wall),
		"timed {} µs after it was sent",
		wall - sent
	);
}

/// A camera clock that booted at a past date reports captures years before their arrival,
/// further than any replay explains: the stream is timed at its arrivals once the wait is over.
#[tokio::test]
async fn a_camera_clock_in_the_past_is_timed_at_arrival() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let client = client(server.url()).waiting(Duration::from_millis(200));
	let (broadcast, catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	// 2000-01-01, a common default for a camera without NTP.
	session.report(0, 0, ntp(946_684_800_000_000)).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let wall = wall_of(&snapshot, &frames(reader).await[0]);
	assert!(
		(sent..=listed).contains(&wall),
		"timed {} µs after it was sent",
		wall - sent
	);
}

/// Without a report by the end of the wait, the session is timed on its first frame's arrival,
/// every frame held meanwhile included.
#[tokio::test]
async fn the_wait_for_a_report_ends_on_arrival() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H265]).await;
	let wait = Duration::from_millis(200);
	let client = client(server.url()).waiting(wait);
	let (broadcast, catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	kio::clock::sleep(wait).await;
	session.video(0, FRAME, &[fake::H265_TRAIL]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(frames.len(), 2, "the frames held during the wait publish");
	let wall = wall_of(&snapshot, &frames[0]);
	assert!(wall >= sent, "timed {} µs before the first frame was sent", sent - wall);
}

/// A camera without RTCP that falls silent during the report wait is still placed when the wait
/// ends, rather than holding its catalog until a frame that never comes.
#[tokio::test]
async fn a_silent_camera_is_placed_when_the_report_wait_ends() {
	// Real sockets stamp each frame's arrival on the host clock, so the wait runs on it too.
	kio::clock::host_time();
	const REPORT_WAIT: Duration = Duration::from_millis(200);
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(REPORT_WAIT));

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, H265_KEYFRAME).await;
	session.video(0, FRAME, &[fake::H265_TRAIL]).await;
	// Nothing follows, so only the end of the wait can publish the catalog.
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let published = wall_now();
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	assert_eq!(frames.len(), 2, "both held frames publish");
	let arrived = wall_of(&snapshot, &frames[0]);
	assert!(
		published - arrived >= REPORT_WAIT.as_micros() as i128,
		"published {} µs after the first frame arrived, before the wait was over",
		published - arrived
	);
	assert_eq!(wall_of(&snapshot, &frames[1]) - arrived, 33_333, "one frame later");
}

/// A session ending during its report wait still publishes the frames it held.
#[tokio::test]
async fn a_session_ending_during_its_report_wait_publishes_what_it_held() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let client = client(server.url()).waiting(10 * WAIT);
	let (broadcast, _catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(0)).await;
	// Read from before the end, as no catalog lists the track until the session is placed:
	// `0.hev1` is the first name `unique_track` mints for H.265 on a fresh broadcast.
	let reader = subscribe(
		&broadcast,
		(
			"0.hev1".to_string(),
			moq_mux::catalog::hang::Wire::legacy(moq_mux::container::Kind::Video),
		),
	)
	.await;
	session.video(0, 0, H265_KEYFRAME).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	assert_eq!(frames(reader).await.len(), 1, "the held keyframe publishes");
}

/// A held keyframe publishes under the parameter sets it arrived with, even when a frame after
/// it changes them before the session is placed.
#[tokio::test]
async fn a_held_keyframe_keeps_its_parameter_sets() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let client = client(server.url()).waiting(Duration::from_millis(200));
	let (broadcast, catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	// The next frame brings a new SPS, at another level, while the keyframe is still held.
	let mut changed = fake::H264_SPS.to_vec();
	changed[3] = 0x1e;
	session
		.video(0, FRAME, &[&changed, fake::H264_PPS, fake::H264_SLICE])
		.await;
	session.report(0, 0, ntp(wall_now() - 300_000)).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let frames = frames(reader).await;
	let contains = |payload: &[u8], sps: &[u8]| {
		let sps = [&[0, 0, 0, 1], sps].concat();
		payload.windows(sps.len()).any(|window| window == sps)
	};
	assert!(
		contains(&frames[0].payload, fake::H264_SPS),
		"the keyframe keeps the SDP's SPS"
	);
	assert!(
		!contains(&frames[0].payload, &changed),
		"not the SPS a later frame brought"
	);
}

/// AAC alone lists its rendition before any frame, yet the catalog still waits for the
/// session to be placed.
#[tokio::test]
async fn an_audio_only_session_is_timed_on_its_first_frame() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::Aac]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()));

	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	session.aac(0, 0, b"audio").await;
	let snapshot = catalog_with(&catalog, 0, 1).await;
	let listed = wall_now();
	let reader = subscribe(&broadcast, audio_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let wall = wall_of(&snapshot, &frames(reader).await[0]);
	assert!(
		(sent..=listed).contains(&wall),
		"timed {} µs after it was sent",
		wall - sent
	);
}

/// A camera clock slightly ahead of this host's says a frame was captured after it arrived:
/// the session is timed at its arrival rather than in the future.
#[tokio::test]
async fn a_camera_clock_slightly_ahead_is_timed_at_arrival() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let client = client(server.url()).waiting(Duration::from_millis(200));
	let (broadcast, catalog, pull) = pull(client);

	let mut session = within("PLAY", server.accept(0)).await;
	let sent = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	session.report(0, 0, ntp(wall_now() + 200_000)).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let wall = wall_of(&snapshot, &frames(reader).await[0]);
	assert!(
		(sent..=listed).contains(&wall),
		"timed {} µs after it was sent",
		wall - sent
	);
}

/// A clock fixed before the session, by a catalog published or read before the pull or by
/// [`Config::with_clock`](moq_mux::catalog::Config::with_clock), is shifted onto: the frames
/// land at their arrival on it, not ten seconds or more before it.
#[tokio::test]
async fn a_clock_fixed_before_the_session_is_shifted_onto() {
	kio::clock::host_time(); // real RTSP sockets, and the delay is real time
	for fixed in ["read before a delayed pull", "configured"] {
		let server = Server::bind(vec![Media::H265]).await;
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = match fixed {
			"configured" => moq_mux::catalog::Config::default().with_clock(moq_mux::Clock::new()),
			_ => moq_mux::catalog::Config::default(),
		};
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
		let _fixed = catalog.clock();
		kio::clock::sleep(Duration::from_millis(200)).await;
		let pull = tokio::spawn({
			let (broadcast, catalog, client) = (broadcast.clone(), catalog.clone(), client(server.url()));
			async move { client.pull(&broadcast, &catalog).await }
		});

		let mut session = within("PLAY", server.accept(0)).await;
		let sent = wall_now();
		session.video(0, 0, H265_KEYFRAME).await;
		let snapshot = catalog_with(&catalog, 1, 0).await;
		let listed = wall_now();
		let reader = subscribe(&broadcast, video_track(&snapshot)).await;
		session.video(0, FRAME, &[fake::H265_TRAIL]).await;
		session.close().await;
		assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

		let frames = frames(reader).await;
		let wall = wall_of(&snapshot, &frames[0]);
		assert!(
			(sent..=listed).contains(&wall),
			"{fixed}: the first frame lands {} µs after it was sent, {} µs before the catalog listed it",
			wall - sent,
			listed - wall
		);
		// The shift rounds down to a whole 90 kHz tick.
		let step = wall_of(&snapshot, &frames[1]) - wall;
		assert!((33_322..=33_345).contains(&step), "{fixed}: one frame later, {step} µs");
	}
}

/// Two sessions sharing one catalog each land where their camera captured them, so their
/// renditions line up by wall time though each counts from its own PLAY, even when the second
/// opens on a capture before the one the first placed the clock on.
#[tokio::test]
async fn two_sessions_sharing_a_catalog_each_land_at_capture() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let first = Server::bind(vec![Media::H265]).await;
	let second = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let spawn = |client: Client| {
		let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
		tokio::spawn(async move { client.pull(&broadcast, &catalog).await })
	};
	let pulls = [
		spawn(client(first.url()).waiting(Duration::from_millis(200))),
		spawn(client(second.url()).waiting(Duration::from_millis(200))),
	];

	let mut a = within("PLAY", first.accept(0)).await;
	let captured = wall_now() - 300_000;
	a.video(0, 0, H265_KEYFRAME).await;
	a.report(0, 0, ntp(captured)).await;
	catalog_with(&catalog, 1, 0).await;
	kio::clock::sleep(Duration::from_millis(200)).await;

	// Captured 20 ms before the first camera's keyframe, at its own RTP time zero.
	let mut b = within("PLAY", second.accept(0)).await;
	b.video(0, 0, &[fake::H264_IDR]).await;
	b.report(0, 0, ntp(captured - 20_000)).await;
	let snapshot = catalog_with(&catalog, 2, 0).await;
	let mut readers = Vec::new();
	for (name, config) in &snapshot.video.renditions {
		readers.push(subscribe(&broadcast, (name.clone(), config.try_into().unwrap())).await);
	}
	a.close().await;
	b.close().await;
	for pull in pulls {
		assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	}

	let mut walls = Vec::new();
	for reader in readers {
		walls.push(wall_of(&snapshot, &frames(reader).await[0]));
	}
	walls.sort();
	assert_eq!(walls[1], captured, "the first session places the clock at its capture");
	// The second shifts onto it, rounded down to a whole 90 kHz tick.
	let apart = walls[1] - walls[0];
	assert!((20_000..=20_011).contains(&apart), "{apart} µs apart");
}

/// Video held after a loss still has to see a keyframe in time, or the pull fails rather
/// than leaving the broadcast frozen.
#[tokio::test]
async fn held_video_without_a_keyframe_stalls() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog) = broadcast();
	let mut client = client(server.url());
	// Lengthened so the clock can run well ahead of the frames read and only the keyframe
	// deadline fires.
	client.timeout = 10 * KEYFRAME_TIMEOUT;
	let mut pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });

	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	session.lose(0, 1);
	let err = within("the pull", async {
		for frame in 2.. {
			session.video(0, frame * FRAME, &[fake::H264_SLICE]).await;
			clock.advance(Duration::from_secs(1));
			tokio::select! {
				result = &mut pull => return result.unwrap().unwrap_err(),
				// A driver turn, so the pull can read what was sent.
				_ = kio::clock::sleep(Duration::ZERO) => {}
			}
		}
		unreachable!()
	})
	.await;
	assert!(
		matches!(err, Error::Stalled(timeout) if timeout == KEYFRAME_TIMEOUT),
		"{err}"
	);
}

/// A server that opens on the group it buffered before PLAY replays frames from before its
/// `rtptime`: the session starts on that replayed keyframe, timed at its capture, rather than
/// failing.
#[tokio::test]
async fn frames_replayed_from_before_rtptime_publish() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	// retina reads `rtptime` only when playing several streams.
	let server = Server::bind(vec![Media::H264 { sprop: true }, Media::Aac]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));

	// The live start, 1.05 s after the keyframe the server replays first.
	let live = 10 * 90_000;
	let replayed = live - 94_500;
	let mut session = within("PLAY", server.accept(live)).await;
	// The replayed keyframe was captured 1.05 s before the live start, which is now.
	let captured = wall_now() - 1_050_000;
	session.video(0, replayed, &[fake::H264_IDR]).await;
	session.video(0, replayed + FRAME, &[fake::H264_SLICE]).await;
	session.video(0, live, &[fake::H264_SLICE]).await;
	session.aac(1, live, b"audio").await;
	session.report(0, replayed, ntp(captured)).await;
	session.report(1, live, ntp(captured + 1_050_000)).await;
	let snapshot = catalog_with(&catalog, 1, 1).await;
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	let audio = subscribe(&broadcast, audio_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let video = frames(video).await;
	assert_eq!(video.len(), 3, "the replayed group publishes, then the live frames");
	assert!(video[0].keyframe);
	assert_eq!(wall_of(&snapshot, &video[0]), captured, "timed at its capture");
	let audio = frames(audio).await;
	assert_eq!(wall_of(&snapshot, &audio[0]), captured + 1_050_000);
}

/// A report arriving partway through a replayed group, before any live frame, looks far from
/// the replayed frames' arrivals: the session waits for the live frames to agree with it
/// instead of timing the stream on the replay's arrival, seconds late.
#[tokio::test]
async fn a_report_during_a_replay_waits_for_the_live_frames() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));

	let mut session = within("PLAY", server.accept(0)).await;
	// The replayed keyframe was captured 8 s ago, and the live frame is now.
	let captured = wall_now() - 8_000_000;
	session.video(0, 0, H265_KEYFRAME).await;
	session.report(0, 0, ntp(captured)).await;
	session.video(0, 8 * 90_000, &[fake::H265_TRAIL]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let video = frames(video).await;
	assert_eq!(wall_of(&snapshot, &video[0]), captured, "timed at its capture");
	assert_eq!(wall_of(&snapshot, &video[1]), captured + 8_000_000);
}

/// A replayed group arrives faster than the live pace, so its first frames look captured as they
/// arrived: with a report too far off to time it, the stream waits out the report interval and
/// is timed on its live frames, or every frame would land after it arrived.
#[tokio::test]
async fn a_replay_with_a_wrong_camera_clock_publishes_nothing_in_the_future() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(500)));

	let mut session = within("PLAY", server.accept(0)).await;
	// The replayed keyframe was captured 300 ms before the live start, which is now.
	let live = 27_000;
	let sent = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	session.video(0, FRAME, &[fake::H265_TRAIL]).await;
	// A camera clock 15 min ahead.
	session.report(0, 0, ntp(sent + 900_000_000)).await;
	session.video(0, live, &[fake::H265_TRAIL]).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let listed = wall_now();
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let video = frames(video).await;
	assert_eq!(video.len(), 3, "the replayed group publishes, then the live frame");
	for frame in &video {
		let wall = wall_of(&snapshot, frame);
		assert!(
			wall <= listed,
			"timed {} µs after the catalog was listed",
			wall - listed
		);
	}
}

mod replay_clock;

fn test_stream() -> Stream {
	let (broadcast, catalog) = broadcast();
	let track = broadcast.unique_track(".aac", catalog.track_info(hang::catalog::PRIORITY.audio));
	let config = aac::config(fake::AAC_CONFIG).unwrap();
	Stream::new(
		Track::Aac {
			import: Box::new(aac::Import::new(track, catalog.reserve(), config).unwrap()),
			join: moq_mux::container::Join::default(),
		},
		None,
	)
}

/// The same replay, on exact arrivals: a report too far off to time the stream settles nothing,
/// so the replay alone can't place it, and the live frame's arrival puts the replayed keyframe
/// exactly as far before it as their timestamps are apart.
#[test]
fn a_replay_with_a_wrong_camera_clock_is_placed_on_its_live_frames() {
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let mut stream = test_stream();
	let at = kio::clock::Instant::ZERO;
	let rate = 90_000;
	let start: i128 = 1_800_000_000_000_000;
	// The replayed keyframe and the next frame, 40 ms later, arrive together.
	stream.arrived(0, rate, start, at);
	stream.arrived(3_600, rate, start + 1_000, at.saturating_add(Duration::from_millis(1)));
	// A camera clock 15 min ahead.
	stream.report(start + 900_000_000);

	// The first live frame, captured 300 ms after the replayed keyframe, arrives 5 ms later.
	stream.arrived(27_000, rate, start + 5_000, at.saturating_add(Duration::from_millis(5)));
	assert_eq!(stream.place(0), Some(start + 5_000 - 300_000));
}

/// Two streams whose first packets came a second apart each count from their own: each lands
/// where its own sender report says it was captured.
#[tokio::test]
async fn streams_starting_apart_are_placed_apart() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265, Media::Aac]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(Duration::from_millis(200)));

	let mut session = within("PLAY", server.accept(0)).await;
	let captured = wall_now() - 1_200_000;
	session.video(0, 7_000, H265_KEYFRAME).await;
	session.video(0, 7_000 + 90_000, &[fake::H265_TRAIL]).await;
	// The audio's first packet, a second into the video, reads zero like the video's.
	session.aac(1, 3_000, b"audio").await;
	session.report(0, 7_000, ntp(captured)).await;
	session.report(1, 3_000, ntp(captured + 1_000_000)).await;
	let snapshot = catalog_with(&catalog, 1, 1).await;
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	let audio = subscribe(&broadcast, audio_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);

	let video = frames(video).await;
	let audio = frames(audio).await;
	assert_eq!(wall_of(&snapshot, &video[0]), captured);
	assert_eq!(wall_of(&snapshot, &video[1]), captured + 1_000_000);
	assert_eq!(
		wall_of(&snapshot, &audio[0]),
		captured + 1_000_000,
		"the audio lands with the video captured beside it"
	);
}

/// A stream without a sender report of its own is placed at its own arrivals, not at another
/// stream's report or at the session's start.
#[tokio::test]
async fn a_stream_without_a_report_is_placed_at_its_arrival() {
	kio::clock::host_time(); // real RTSP sockets, and the report wait is real time
	let server = Server::bind(vec![Media::H265, Media::Aac]).await;
	let wait = Duration::from_millis(200);
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(wait));

	let mut session = within("PLAY", server.accept(0)).await;
	let captured = wall_now() - 300_000;
	session.video(0, 0, H265_KEYFRAME).await;
	session.report(0, 0, ntp(captured)).await;
	kio::clock::sleep(wait).await;
	// Well after the video's, though both streams' first packets read zero.
	let sent = wall_now();
	session.aac(1, 0, b"audio").await;
	let snapshot = catalog_with(&catalog, 1, 1).await;
	let video = subscribe(&broadcast, video_track(&snapshot)).await;
	let audio = subscribe(&broadcast, audio_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	let ended = wall_now();

	assert_eq!(wall_of(&snapshot, &frames(video).await[0]), captured);
	let wall = wall_of(&snapshot, &frames(audio).await[0]);
	assert!(
		(sent..=ended).contains(&wall),
		"the audio lands {} µs after it was sent, {} µs before the session ended",
		wall - sent,
		ended - wall
	);
}

/// A session whose report wait is over is placed at its deadline: the pull wakes for it, with
/// no frame arriving to end the wait.
#[tokio::test]
async fn a_wait_expires_at_its_deadline() {
	let clock = manual();
	let (broadcast, catalog) = broadcast();
	let track = broadcast.unique_track(".aac", catalog.track_info(hang::catalog::PRIORITY.audio));
	let config = aac::config(fake::AAC_CONFIG).unwrap();
	let mut ingest = Ingest {
		streams: vec![Some(Stream::new(
			Track::Aac {
				import: Box::new(aac::Import::new(track, catalog.reserve(), config).unwrap()),
				join: moq_mux::container::Join::default(),
			},
			None,
		))],
		video: false,
		started: false,
		max_forward: MAX_FORWARD,
		timebase: catalog.timebase(),
		catalog: catalog.clone(),
		timing: Timing::Waiting(Box::new(Waiting {
			gate: catalog.reserve(),
			wait: REPORT_INTERVAL,
			since: None,
			held: Vec::new(),
			bytes: 0,
		})),
	};
	assert_eq!(ingest.timing.due(), None, "nothing held, nothing to wake for");
	assert!(!ingest.ready(true), "nothing held, nothing to place");

	let first = kio::clock::now();
	let Timing::Waiting(waiting) = &mut ingest.timing else {
		unreachable!()
	};
	waiting.since = Some(first);
	assert_eq!(ingest.timing.due(), Some(first.saturating_add(REPORT_INTERVAL)));
	assert!(!ingest.ready(false), "waiting for the stream's report");

	clock.advance(REPORT_INTERVAL);
	assert!(ingest.ready(false), "the wait is over");
}

#[tokio::test]
async fn wrong_credentials_are_unauthorized() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }])
		.await
		.with_basic_auth("admin", "secret");
	let mut url = server.url();
	url.set_username("admin").unwrap();
	url.set_password(Some("wrong")).unwrap();

	let client = client(url);
	let (broadcast, catalog) = broadcast();
	let pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });
	let _accept = tokio::spawn(async move { server.accept(0).await });
	let err = within("the pull", pull).await.unwrap().unwrap_err();
	assert!(matches!(err, Error::Unauthorized(_)), "{err}");
}

#[tokio::test]
async fn forbidden_is_unauthorized() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await.forbidden();
	let client = client(server.url());
	let (broadcast, catalog) = broadcast();
	let pull = tokio::spawn(async move { client.pull(&broadcast, &catalog).await });
	let _accept = tokio::spawn(async move { server.accept(0).await });
	let err = within("the pull", pull).await.unwrap().unwrap_err();
	assert!(matches!(err, Error::Unauthorized(_)), "{err}");
}

#[tokio::test]
async fn a_continuous_pull_never_sends_teardown() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (_broadcast, _catalog, pull) = pull(client(server.url()));
	let session = within("the session", server.accept(0)).await;
	pull.abort();
	// Resolves once the client hangs up: an error unless it sent a TEARDOWN first.
	assert!(within("the hangup", session.teardown).await.is_err());
}

/// The error of a pull whose DESCRIBE a camera answers with `response`, then hangs up.
async fn describe_error(response: impl AsRef<[u8]>) -> String {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};

	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("rtsp://{}/live?token=s3cret", listener.local_addr().unwrap());
	let (_broadcast, _catalog, pull) = pull(client(url.parse().unwrap()));
	let (mut socket, _) = within("the dial", listener.accept()).await.unwrap();
	// The client sends nothing past the DESCRIBE until it is answered.
	let mut request = Vec::new();
	while !request.ends_with(b"\r\n\r\n") {
		request.push(within("the DESCRIBE", socket.read_u8()).await.unwrap());
	}
	socket.write_all(response.as_ref()).await.unwrap();
	socket.shutdown().await.unwrap();
	within("the pull", pull).await.unwrap().unwrap_err().to_string()
}

#[tokio::test]
async fn an_error_never_shows_a_query() {
	kio::clock::host_time(); // real sockets
	// retina quotes the URL it dialed.
	let err =
		describe_error("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\r\n").await;
	assert!(err.contains("/live has unexpected content type text/html"), "{err}");
	assert!(!err.contains("s3cret"), "{err}");

	// retina dumps the bytes of a message cut short, `?token=s3cret` starting its second row.
	let err = describe_error("RTSP/1.0 200 OK\r\nContent-Base: rtsp://cam/live/aa?token=s3cret").await;
	assert!(err.contains("Incomplete RTSP message"), "{err}");
	for leak in ["s3cret", "token", "73 33 63"] {
		assert!(!err.contains(leak), "{err}");
	}
}

#[tokio::test]
async fn an_error_never_shows_a_malformed_sdp() {
	kio::clock::host_time(); // real sockets
	// The parser quotes a bad version, and retina the whole body.
	for (body, reason) in [
		("v=pr1vate\r\ns=s3cret\r\n", "Invalid version at line 1"),
		(
			"v=0\r\ns=s3cret\r\n\r\nconn: s3cret\r\nm=pr1vate\r\n",
			"Missing field Media port in line 5",
		),
	] {
		let err = describe_error(format!(
			"RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{body}",
			body.len()
		))
		.await;
		assert!(
			err.contains(&format!("Unable to parse SDP: {reason}\n\nconn: ")),
			"{err}"
		);
		for leak in ["pr1vate", "s3cret", "v=", "s="] {
			assert!(!err.contains(leak), "{err}");
		}
	}
}

#[test]
fn only_rtsp_urls_are_accepted() {
	assert!(matches!(
		Client::new("http://camera/stream".parse().unwrap(), Config::default()),
		Err(Error::InvalidUrl(_))
	));
}

fn on_demand(server: &Server) -> Client {
	let config = Config {
		on_demand: true,
		..Default::default()
	};
	Client::new(server.url(), config).unwrap().waiting(Duration::ZERO)
}

async fn live(
	broadcast: &moq_net::broadcast::Producer,
	(name, container): (String, moq_mux::catalog::hang::Wire),
) -> moq_mux::container::Consumer<moq_mux::catalog::hang::Wire> {
	let track = broadcast.consume().track(&name).unwrap().subscribe(None).await.unwrap();
	moq_mux::container::Consumer::new(track, container)
}

async fn next_frame(
	reader: &mut moq_mux::container::Consumer<moq_mux::catalog::hang::Wire>,
) -> moq_mux::container::Frame {
	within("a live frame", async {
		loop {
			if let moq_mux::container::Read::Frame { frame, .. } = reader.read().await.unwrap().expect("track open") {
				return frame;
			}
		}
	})
	.await
}

#[tokio::test]
async fn on_demand_resumes_on_the_same_clock_and_waits_for_the_last_reader() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }, Media::Aac]).await;
	let (broadcast, catalog, pull) = pull(on_demand(&server));
	let updates = broadcast
		.consume()
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	let mut probe = within("probe", server.accept(0)).await;
	probe.video(0, 0, &[fake::H264_IDR]).await;
	let snapshot = catalog_with(&catalog, 1, 1).await;
	within("probe TEARDOWN", probe.teardown).await.unwrap();
	assert!(broadcast.demand().wanted(), "catalog is still subscribed");

	clock.advance(2 * TIMEOUT);
	let mut audio = live(&broadcast, audio_track(&snapshot)).await;
	let mut session = within("audio demand", server.accept(100)).await;
	let captured = wall_now() - 500_000;
	session.report(0, 100, ntp(captured)).await;
	session.report(1, 100, ntp(captured)).await;
	let mut video = live(&broadcast, video_track(&snapshot)).await;
	session.video(0, 100, &[fake::H264_SLICE]).await;
	session.aac(1, 100, b"early").await;
	session.video(0, 100 + FRAME, &[fake::H264_IDR]).await;
	session.aac(1, 100 + 2048, b"resumed").await;
	let first = next_frame(&mut video).await;
	assert!(first.keyframe);
	assert_eq!(wall_of(&snapshot, &first), captured + 33_333);
	assert_eq!(next_frame(&mut audio).await.payload.as_ref(), b"resumed");

	drop(audio);
	session.video(0, 100 + 2 * FRAME, &[fake::H264_SLICE]).await;
	assert!(!next_frame(&mut video).await.keyframe);
	drop(video);
	within("last viewer TEARDOWN", session.teardown).await.unwrap();

	clock.advance(2 * TIMEOUT);
	let mut video = live(&broadcast, video_track(&snapshot)).await;
	let mut session = within("video demand", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	let next = next_frame(&mut video).await;
	assert!(next.keyframe && wall_of(&snapshot, &next) > wall_of(&snapshot, &first));
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	assert!(frames(video).await.is_empty());
	drop(updates);
}

#[tokio::test]
async fn on_demand_changed_in_band_parameters_finish_without_publishing() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H264 { sprop: false }]).await;
	let (broadcast, catalog, pull) = pull(on_demand(&server));
	let mut probe = within("probe", server.accept(0)).await;
	probe
		.video(0, 0, &[fake::H264_SPS, fake::H264_PPS, fake::H264_IDR])
		.await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	within("probe TEARDOWN", probe.teardown).await.unwrap();
	let reader = live(&broadcast, video_track(&snapshot)).await;
	let mut session = within("resume", server.accept(0)).await;
	let mut changed = fake::H264_SPS.to_vec();
	changed[3] = 0x1e;
	session.video(0, 0, &[&changed, fake::H264_PPS, fake::H264_IDR]).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Jumped);
	assert!(frames(reader).await.is_empty());
}

#[tokio::test]
async fn on_demand_changed_codec_ends_before_play() {
	kio::clock::host_time();
	let mut server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(on_demand(&server));
	let mut probe = within("probe", server.accept(0)).await;
	probe.video(0, 0, H265_KEYFRAME).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	within("probe TEARDOWN", probe.teardown).await.unwrap();
	server.media = vec![Media::H264 { sprop: true }];
	server.describe = fake::describe(&server.media);
	let reader = live(&broadcast, video_track(&snapshot)).await;
	assert!(within("DESCRIBE only", server.negotiate(0)).await.is_none());
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Jumped);
	assert!(frames(reader).await.is_empty());
}

/// A short-lived reader can leave during DESCRIBE or before a single media packet.
#[tokio::test]
async fn on_demand_cancels_a_silent_resume_and_can_resume_again() {
	use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
	kio::clock::host_time();
	let server = Server::bind(vec![Media::Aac]).await;
	let (broadcast, catalog, pull) = pull(on_demand(&server));
	let mut probe = within("probe", server.accept(0)).await;
	probe.aac(0, 0, b"probe").await;
	let snapshot = catalog_with(&catalog, 0, 1).await;
	within("probe TEARDOWN", probe.teardown).await.unwrap();

	let audio = live(&broadcast, audio_track(&snapshot)).await;
	let (socket, _) = within("redial", server.listener.accept()).await.unwrap();
	let mut read = BufReader::new(socket);
	let mut request = String::new();
	within("DESCRIBE", read.read_line(&mut request)).await.unwrap();
	assert!(request.starts_with("DESCRIBE "));
	drop(audio);
	within("canceled DESCRIBE", read.read_to_end(&mut Vec::new()))
		.await
		.unwrap();

	let audio = live(&broadcast, audio_track(&snapshot)).await;
	let session = within("silent session", server.accept(0)).await;
	drop(audio);
	within("silent session TEARDOWN", session.teardown).await.unwrap();

	let mut audio = live(&broadcast, audio_track(&snapshot)).await;
	let mut session = within("audio-only resume", server.accept(0)).await;
	session.aac(0, 0, b"new").await;
	let frame = next_frame(&mut audio).await;
	assert!(frame.keyframe);
	assert_eq!(frame.payload.as_ref(), b"new");
	drop(audio);
	broadcast.close();
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
}

/// A replay at PLAY may start before the discontinuity. Only a new keyframe can reopen it.
#[tokio::test]
async fn on_demand_skips_a_replayed_gop_and_waits_for_a_fresh_keyframe() {
	let clock = manual();
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(on_demand(&server));
	let mut probe = within("probe", server.accept(0)).await;
	let first = wall_now();
	probe.video(0, 0, H265_KEYFRAME).await;
	let snapshot = catalog_with(&catalog, 1, 0).await;
	within("probe TEARDOWN", probe.teardown).await.unwrap();
	clock.advance(Duration::from_secs(1));

	let mut video = live(&broadcast, video_track(&snapshot)).await;
	let mut session = within("replay", server.accept(0)).await;
	session.report(0, 0, ntp(first - 500_000)).await;
	session.video(0, 0, H265_KEYFRAME).await;
	session.video(0, 60_000, &[fake::H265_TRAIL]).await;
	session.video(0, 90_000, &[fake::H265_CRA]).await;
	let frame = next_frame(&mut video).await;
	assert!(frame.keyframe);
	assert_eq!(wall_of(&snapshot, &frame), first + 500_000);
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
}

#[tokio::test]
async fn on_demand_probe_waits_for_all_renditions_and_idle_ends_with_the_broadcast() {
	kio::clock::host_time();
	let server = Server::bind(vec![Media::H264 { sprop: true }, Media::H265]).await;
	let (broadcast, catalog, pull) = pull(on_demand(&server));
	let mut probe = within("probe", server.accept(0)).await;
	probe.video(0, 0, &[fake::H264_IDR]).await;
	probe.video(1, 0, H265_KEYFRAME).await;
	catalog_with(&catalog, 2, 0).await;
	within("probe TEARDOWN", probe.teardown).await.unwrap();
	broadcast.close();
	assert_eq!(within("idle pull", pull).await.unwrap().unwrap(), End::Closed);
}

/// Compare the aggregate with every transition between reader sets, including handoffs
/// where the last reader of one track leaves as a reader of another arrives.
#[test]
fn demand_follows_the_union_of_media_subscriptions() {
	use futures::FutureExt;
	let _clock = kio::clock::Deadlines::with_wall(kio::clock::Instant::ZERO, kio::clock::Manual::WALL_START).enter();
	let (broadcast, _catalog) = broadcast();
	let tracks = ["a", "b", "c"].map(|name| broadcast.create_track(name, None).unwrap());
	let mut demand = Demand(tracks.iter().map(|track| track.demand()).collect());
	for from in 0..8 {
		for to in 0..8 {
			let mut readers = [None, None, None];
			for mask in [from, to] {
				for (index, reader) in readers.iter_mut().enumerate() {
					if mask & (1 << index) == 0 {
						*reader = None;
					} else {
						reader.get_or_insert_with(|| tracks[index].subscribe(None));
					}
				}
				demand.until(mask != 0).now_or_never().expect("current demand").unwrap();
				assert!(demand.until(mask == 0).now_or_never().is_none());
			}
		}
	}
}

#[tokio::test]
async fn on_demand_compares_published_keyframes_even_with_stale_sdp() {
	let clock = manual();
	let server = Server::bind(vec![Media::H264 { sprop: true }]).await;
	let (broadcast, catalog, pull) = pull(on_demand(&server));
	let mut sps = fake::H264_SPS.to_vec();
	sps[3] = 0x1e;
	let mut probe = within("probe", server.accept(0)).await;
	probe.video(0, 0, &[fake::H264_SLICE]).await;
	probe.video(0, FRAME, &[&sps, fake::H264_PPS, fake::H264_IDR]).await;
	within("probe TEARDOWN", probe.teardown).await.unwrap();
	assert!(!pull.is_finished(), "provisional SDP is not the probe's keyframe");
	let snapshot = catalog_with(&catalog, 1, 0).await;
	clock.advance(Duration::from_secs(1));
	let mut video = live(&broadcast, video_track(&snapshot)).await;
	let mut session = within("resume", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_SLICE]).await;
	session.video(0, FRAME, &[&sps, fake::H264_PPS, fake::H264_IDR]).await;
	assert!(next_frame(&mut video).await.keyframe);
	drop(video);
	broadcast.close();
	assert_eq!(
		within("closing the broadcast", pull).await.unwrap().unwrap(),
		End::Closed
	);
}
