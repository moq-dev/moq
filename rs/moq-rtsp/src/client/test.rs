use std::time::Duration;

use super::fuzz::ntp;
use super::*;
use crate::fake::{self, Media, Server};
use moq_mux::catalog::Stream as _;

/// Real sockets, so a wall-clock bound on every wait instead of paused time.
const WAIT: Duration = Duration::from_secs(10);
/// 30 fps at the RTP video clock.
const FRAME: u32 = 3000;
const SECOND: u32 = 90_000;

const H264: Media = Media::H264 { sprop: true };
const H265_KEYFRAME: &[&[u8]] = &[fake::H265_VPS, fake::H265_SPS, fake::H265_PPS, fake::H265_IDR];
/// The access unit an [`fake::H264_IDR`] publishes as, with the SDP's parameter sets.
const H264_KEYFRAME: &[&[u8]] = &[fake::H264_SPS, fake::H264_PPS, fake::H264_IDR];
/// A gradual-refresh recovery point (recovery_frame_cnt = 1), which retina calls no random access
/// point but the splitter publishes from.
const REFRESH: &[&[u8]] = &[&[0x06, 0x06, 0x01, 0x40, 0x80], fake::H264_SLICE];
/// The access unit a [`REFRESH`] publishes as, where the splitter inserts the parameter sets.
const REFRESH_PUBLISHED: &[&[u8]] = &[REFRESH[0], fake::H264_SPS, fake::H264_PPS, fake::H264_SLICE];
/// [`fake::H264_SPS`] at another level.
const H264_SPS_CHANGED: &[u8] = &[
	0x67, 0x42, 0xc0, 0x1e, 0xd9, 0x01, 0x41, 0xfb, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00, 0x00, 0x03, 0x03,
	0xc0, 0xf1, 0x42, 0xa4, 0x80,
];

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

/// Pull `client`'s camera into a fresh catalog, returning the broadcast, its catalog, and the pull.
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
		async move { client.pull(&broadcast, &catalog).await.map(|(end, _)| end) }
	});
	(broadcast, catalog, pull)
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

/// The wall time `frame` advertises under the catalog's `sync.clock`, in Unix microseconds.
fn wall_of(snapshot: &moq_mux::catalog::hang::Catalog, frame: &moq_mux::container::Frame) -> i128 {
	let clock = snapshot.sync.clock.expect("the catalog advertises its clock");
	unix_micros(clock.wall_clock(frame.timestamp).unwrap())
}

/// The wall clock now, in Unix microseconds.
fn wall_now() -> i128 {
	unix_micros(kio::clock::wall())
}

/// One thing a scripted camera does: its stream, then its RTP time.
#[derive(Clone, Copy)]
enum Step {
	/// Send an access unit of these NALs.
	Video(usize, u32, &'static [&'static [u8]]),
	/// Send the access unit `audio`.
	Audio(usize, u32),
	/// Report that the RTP time was captured this many milliseconds after the session's start.
	Report(usize, u32, i64),
	/// Report a camera clock never set, whose NTP time is zero.
	Unset(usize, u32),
	/// Lose a packet of the stream.
	Lose(usize),
	/// Let this many milliseconds pass once the catalog lists the session.
	Pass(u64),
}
use Step::*;

/// A camera's script, and all it publishes.
struct Case {
	name: &'static str,
	media: &'static [Media],
	/// The RTP time PLAY answers with.
	rtptime: u32,
	/// How long the session waits for sender reports. The clock stands still, so one longer than
	/// zero ends with the script.
	wait: Duration,
	steps: &'static [Step],
	end: End,
	/// When each video frame was captured, in microseconds after the session's start, whether it
	/// is a keyframe, and its NALs.
	video: &'static [(i128, bool, &'static [&'static [u8]])],
	/// When each audio frame was captured.
	audio: &'static [i128],
}

/// An H.264 camera timed on its first frame.
const CASE: Case = Case {
	name: "",
	media: &[H264],
	rtptime: 0,
	wait: Duration::ZERO,
	steps: &[],
	end: End::Closed,
	video: &[],
	audio: &[],
};
/// An H.265 camera whose report wait outlasts its script.
const WAITS: Case = Case {
	media: &[Media::H265],
	wait: REPORT_INTERVAL,
	..CASE
};

impl Case {
	/// Run the script into `catalog` on a [`manual`] clock, so every frame arrives at the start
	/// exactly, and assert what it publishes. Returns the catalog and the first video timestamp.
	async fn check(
		&self,
		clock: &kio::clock::Installed,
		(broadcast, mut catalog): (moq_net::broadcast::Producer, moq_mux::catalog::Producer),
	) -> (moq_mux::catalog::hang::Catalog, Option<moq_net::Timestamp>) {
		let name = self.name;
		let server = Server::bind(self.media.to_vec()).await;
		let client = client(server.url()).waiting(self.wait);
		let pull = tokio::spawn({
			let (broadcast, catalog) = (broadcast.clone(), catalog.clone());
			async move { client.pull(&broadcast, &catalog).await }
		});

		let mut session = within("PLAY", server.accept(self.rtptime)).await;
		let start = wall_now();
		let has = |audio| self.media.iter().any(|media| matches!(media, Media::Aac) == audio);
		let (video, audio) = (usize::from(has(false)), usize::from(has(true)));
		for step in self.steps {
			match *step {
				Pass(ms) => {
					catalog_with(&catalog, video, audio).await;
					clock.advance(Duration::from_millis(ms));
				}
				step => send(&mut session, step, 0, start).await,
			}
		}
		session.close().await;
		let (end, finished) = within(name, pull).await.unwrap().unwrap();
		assert_eq!(end, self.end, "{name}");

		// The finished renditions stay listed, and their tracks readable, past the catalog's end.
		catalog.finish().unwrap();
		let snapshot = catalog.snapshot();
		let listed = (snapshot.video.renditions.len(), snapshot.audio.renditions.len());
		assert_eq!(listed, (video, audio), "{name}");
		let mut readers = [None, None];
		if video > 0 {
			readers[0] = Some(subscribe(&broadcast, video_track(&snapshot)).await);
		}
		if audio > 0 {
			readers[1] = Some(subscribe(&broadcast, audio_track(&snapshot)).await);
		}
		drop(finished);
		let [video, audio] = readers;

		let mut first = None;
		let mut published = Vec::new();
		if let Some(video) = video {
			for frame in frames(video).await {
				first.get_or_insert(frame.timestamp);
				published.push((
					wall_of(&snapshot, &frame) - start,
					frame.keyframe,
					frame.payload.to_vec(),
				));
			}
		}
		let annexb = |nals: &[&[u8]]| nals.iter().flat_map(|nal| [&[0, 0, 0, 1], *nal].concat()).collect();
		let expected: Vec<(i128, bool, Vec<u8>)> = self
			.video
			.iter()
			.map(|&(at, keyframe, nals)| (at, keyframe, annexb(nals)))
			.collect();
		assert_eq!(published, expected, "{name}: video");

		let mut published = Vec::new();
		if let Some(audio) = audio {
			for frame in frames(audio).await {
				assert_eq!(frame.payload.as_ref(), b"audio", "{name}");
				published.push(wall_of(&snapshot, &frame) - start);
			}
		}
		assert_eq!(published, self.audio, "{name}: audio");
		(snapshot, first)
	}
}

/// Send `step`, its RTP time moved `shift` later, in a session that started at `start`.
async fn send(session: &mut fake::Session, step: Step, shift: u32, start: i128) {
	match step {
		Video(track, at, nals) => session.video(track, at + shift, nals).await,
		Audio(track, at) => session.aac(track, at + shift, b"audio").await,
		Report(track, at, ms) => {
			let captured = start + i128::from(ms) * 1000;
			session.report(track, at + shift, ntp(captured)).await;
		}
		Unset(track, at) => session.rtcp(track, at + shift).await,
		Lose(track) => session.lose(track, 1),
		Pass(_) => unreachable!("only a case's own script moves the clock"),
	}
}

/// H.264 with the parameter sets only in the SDP, plus AAC, then H.265: nothing publishes before
/// the first keyframe, and the catalog describes each codec.
#[tokio::test]
async fn the_catalog_describes_each_codec() {
	let clock = manual();
	let (snapshot, first) = Case {
		name: "H.264 and AAC",
		media: &[H264, Media::Aac],
		rtptime: 1000,
		steps: &[
			// Both streams' first RTP time captured at one instant, so each lands on its own.
			Report(0, 1000, -100),
			Report(1, 1000, -100),
			// Before the first keyframe: dropped, audio included.
			Audio(1, 1000),
			Video(0, 1000, &[fake::H264_SLICE]),
			Video(0, 1000 + FRAME, &[fake::H264_IDR]),
			Audio(1, 1000 + 2048),
			Video(0, 1000 + 2 * FRAME, &[fake::H264_SLICE]),
		],
		video: &[(-66_667, true, H264_KEYFRAME), (-33_334, false, &[fake::H264_SLICE])],
		audio: &[-57_334],
		..CASE
	}
	.check(&clock, broadcast())
	.await;
	assert_eq!(
		first.unwrap().as_micros().unwrap(),
		LEAD.as_micros() + 33_333,
		"one frame past the session start, after the lead"
	);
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

	let (snapshot, first) = Case {
		name: "H.265",
		media: &[Media::H265],
		steps: &[Video(0, 0, H265_KEYFRAME)],
		video: &[(0, true, H265_KEYFRAME)],
		..CASE
	}
	.check(&clock, broadcast())
	.await;
	assert_eq!(first.unwrap().as_micros().unwrap(), LEAD.as_micros());
	let video = snapshot.video.renditions.values().next().unwrap();
	assert!(
		matches!(video.codec, hang::catalog::VideoCodec::H265(_)),
		"{:?}",
		video.codec
	);
	assert_eq!((video.coded_width, video.coded_height), (Some(320), Some(240)));
}

#[tokio::test]
#[tracing_test::traced_test]
async fn throttles_repeated_keyframe_waits_after_rtp_loss() {
	let clock = manual();
	let server = Server::bind(vec![H264]).await;
	let mut client = client(server.url());
	// Let a full warning window pass between frames without stalling the camera.
	client.timeout = Duration::from_secs(61);
	let (broadcast, catalog, pull) = pull(client);
	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	let mut reader = subscribe(&broadcast, video_track(&catalog_with(&catalog, 1, 0).await)).await;
	next_frame(&mut reader).await;
	for i in 1..=11 {
		if i >= 10 {
			clock.advance(Duration::from_secs(60));
		}
		let loss = if i == 5 { 500 } else { 2 };
		session.lose(0, loss);
		session.video(0, (2 * i - 1) * FRAME, &[fake::H264_SLICE]).await;
		session.video(0, 2 * i * FRAME, &[fake::H264_IDR]).await;
		// Wait for recovery before moving the clock past the keyframe deadline.
		assert!(next_frame(&mut reader).await.keyframe);
	}
	session.close().await;
	assert_eq!(within("pull", pull).await.unwrap().unwrap(), End::Closed);
	logs_assert(|lines| {
		let warnings: Vec<_> = lines.iter().filter(|line| line.contains("RTP packets lost")).collect();
		assert_eq!(warnings.len(), 3);
		assert!(warnings[0].contains("loss=2 loss_events=1 lost_packets=2 suppressed=0"));
		assert!(warnings[1].contains("loss=2 loss_events=10 lost_packets=518 suppressed=8"));
		assert!(warnings[2].contains("loss=2 loss_events=11 lost_packets=520 suppressed=0"));
		Ok(())
	});
}

/// Which frames publish: video starts on a keyframe, waits for the next after a loss, and ends at
/// a timestamp jump, whether or not it is held for sender reports.
#[tokio::test]
#[tracing_test::traced_test]
async fn video_starts_and_resumes_on_a_keyframe() {
	let clock = manual();
	for case in [
		Case {
			name: "an H.264 recovery point, though retina flags only an IDR",
			steps: &[
				Video(0, 0, &[fake::H264_SLICE]),
				Video(0, FRAME, &[fake::H264_RECOVERY, fake::H264_SLICE]),
				Video(0, 2 * FRAME, &[fake::H264_SLICE]),
			],
			video: &[
				(
					33_333,
					true,
					&[fake::H264_SPS, fake::H264_PPS, fake::H264_RECOVERY, fake::H264_SLICE],
				),
				(66_666, false, &[fake::H264_SLICE]),
			],
			..CASE
		},
		Case {
			name: "a CRA, whose leading picture is dropped rather than taken for a jump",
			media: &[Media::H265],
			rtptime: FRAME,
			steps: &[
				Video(
					0,
					FRAME,
					&[fake::H265_VPS, fake::H265_SPS, fake::H265_PPS, fake::H265_CRA],
				),
				Video(0, 0, &[fake::H265_RASL]),
				Video(0, 2 * FRAME, &[fake::H265_TRAIL]),
			],
			video: &[
				(
					0,
					true,
					&[fake::H265_VPS, fake::H265_SPS, fake::H265_PPS, fake::H265_CRA],
				),
				(33_333, false, &[fake::H265_TRAIL]),
			],
			..CASE
		},
		Case {
			name: "a loss, then a keyframe that lost a packet too",
			steps: &[
				Video(0, 0, &[fake::H264_IDR]),
				Video(0, FRAME, &[fake::H264_SLICE]),
				Lose(0),
				Video(0, 3 * FRAME, &[fake::H264_SLICE]),
				Video(0, 4 * FRAME, &[fake::H264_SLICE]),
				Lose(0),
				Video(0, 5 * FRAME, &[fake::H264_IDR]),
				Video(0, 6 * FRAME, &[fake::H264_IDR]),
			],
			video: &[
				(0, true, H264_KEYFRAME),
				(33_333, false, &[fake::H264_SLICE]),
				(200_000, true, H264_KEYFRAME),
			],
			..CASE
		},
		Case {
			name: "a first keyframe that lost a packet",
			steps: &[
				Video(0, 0, &[fake::H264_SLICE]),
				Lose(0),
				Video(0, 2 * FRAME, &[fake::H264_IDR]),
				Video(0, 3 * FRAME, &[fake::H264_IDR]),
			],
			video: &[(100_000, true, H264_KEYFRAME)],
			..CASE
		},
		Case {
			name: "a clean keyframe replaces the group held before it",
			wait: REPORT_INTERVAL,
			steps: &[
				Video(0, 0, &[fake::H264_IDR]),
				Video(0, FRAME, &[fake::H264_SLICE]),
				Video(0, 2 * FRAME, &[fake::H264_IDR]),
			],
			video: &[(0, true, H264_KEYFRAME)],
			..CASE
		},
		Case {
			name: "a keyframe that lost a packet leaves the clean group held before it",
			wait: REPORT_INTERVAL,
			steps: &[
				Video(0, 0, &[fake::H264_IDR]),
				Video(0, FRAME, &[fake::H264_SLICE]),
				Lose(0),
				Video(0, 3 * FRAME, &[fake::H264_IDR]),
			],
			video: &[(-100_000, true, H264_KEYFRAME), (-66_667, false, &[fake::H264_SLICE])],
			..CASE
		},
		Case {
			name: "a gradual refresh, whole only once complete, leaves the held IDR",
			wait: REPORT_INTERVAL,
			steps: &[Video(0, 0, &[fake::H264_IDR]), Video(0, FRAME, REFRESH)],
			video: &[(-33_333, true, H264_KEYFRAME), (0, true, REFRESH_PUBLISHED)],
			..CASE
		},
		Case {
			name: "a held keyframe keeps its parameter sets when a later frame changes them",
			wait: REPORT_INTERVAL,
			steps: &[
				Video(0, 0, &[fake::H264_IDR]),
				Video(0, FRAME, &[H264_SPS_CHANGED, fake::H264_PPS, fake::H264_SLICE]),
			],
			video: &[
				(-33_333, true, H264_KEYFRAME),
				(0, false, &[H264_SPS_CHANGED, fake::H264_PPS, fake::H264_SLICE]),
			],
			..CASE
		},
		Case {
			name: "a timestamp jump, from a camera with parameter sets in band only",
			media: &[Media::H264 { sprop: false }],
			rtptime: 1000,
			steps: &[
				Video(0, 1000, H264_KEYFRAME),
				Video(0, 1000 + FRAME, &[fake::H264_SLICE]),
				Video(0, 0x8000_0000, &[fake::H264_IDR]),
			],
			end: End::Jumped,
			video: &[(0, true, H264_KEYFRAME), (33_333, false, &[fake::H264_SLICE])],
			..CASE
		},
		Case {
			name: "a timestamp jump while held, whose keyframe replaces nothing",
			wait: REPORT_INTERVAL,
			steps: &[
				Video(0, 0, &[fake::H264_IDR]),
				Video(0, FRAME, &[fake::H264_SLICE]),
				Video(0, 0x8000_0000, &[fake::H264_IDR]),
			],
			end: End::Jumped,
			video: &[(-33_333, true, H264_KEYFRAME), (0, false, &[fake::H264_SLICE])],
			..CASE
		},
	] {
		case.check(&clock, broadcast()).await;
	}
}

/// `sync.clock` places each frame where the camera's sender report says it was captured, or at
/// its arrival when the report is missing or its clock is wrong, and never in the future.
#[tokio::test]
#[tracing_test::traced_test]
async fn frames_are_timed_at_capture_or_arrival() {
	let clock = manual();
	for case in [
		Case {
			name: "no report",
			media: &[Media::H265],
			steps: &[Video(0, 0, H265_KEYFRAME), Video(0, FRAME, &[fake::H265_TRAIL])],
			video: &[(0, true, H265_KEYFRAME), (33_333, false, &[fake::H265_TRAIL])],
			..CASE
		},
		Case {
			name: "audio alone",
			media: &[Media::Aac],
			steps: &[Audio(0, 0)],
			audio: &[0],
			..CASE
		},
		Case {
			name: "a report naming the RTP time a second before the keyframe",
			rtptime: SECOND + 1000,
			steps: &[
				Video(0, SECOND + 1000, H265_KEYFRAME),
				Report(0, 1000, -1300),
				Video(0, SECOND + 1000 + FRAME, &[fake::H265_TRAIL]),
			],
			video: &[(-300_000, true, H265_KEYFRAME), (-266_667, false, &[fake::H265_TRAIL])],
			..WAITS
		},
		Case {
			name: "a capture longer before its arrival than any camera takes",
			steps: &[Video(0, 0, H265_KEYFRAME), Report(0, 0, -6000)],
			video: &[(0, true, H265_KEYFRAME)],
			..WAITS
		},
		Case {
			name: "a camera clock never set",
			steps: &[Video(0, 0, H265_KEYFRAME), Unset(0, 0)],
			video: &[(0, true, H265_KEYFRAME)],
			..WAITS
		},
		Case {
			name: "a camera clock that booted 25 years ago",
			steps: &[Video(0, 0, H265_KEYFRAME), Report(0, 0, -788_918_400_000)],
			video: &[(0, true, H265_KEYFRAME)],
			..WAITS
		},
		Case {
			name: "a camera clock slightly ahead",
			steps: &[Video(0, 0, H265_KEYFRAME), Report(0, 0, 200)],
			video: &[(0, true, H265_KEYFRAME)],
			..WAITS
		},
		Case {
			// retina reads `rtptime` only when playing several streams.
			name: "a group replayed from before rtptime",
			media: &[H264, Media::Aac],
			rtptime: 10 * SECOND,
			steps: &[
				Video(0, 10 * SECOND - 94_500, &[fake::H264_IDR]),
				Video(0, 10 * SECOND - 94_500 + FRAME, &[fake::H264_SLICE]),
				Video(0, 10 * SECOND, &[fake::H264_SLICE]),
				Audio(1, 10 * SECOND),
				Report(0, 10 * SECOND - 94_500, -1050),
				Report(1, 10 * SECOND, 0),
			],
			video: &[
				(-1_050_000, true, H264_KEYFRAME),
				(-1_016_667, false, &[fake::H264_SLICE]),
				(0, false, &[fake::H264_SLICE]),
			],
			audio: &[0],
			..WAITS
		},
		Case {
			name: "a report far from the replayed frames that the live one agrees with",
			steps: &[
				Video(0, 0, H265_KEYFRAME),
				Report(0, 0, -8000),
				Video(0, 8 * SECOND, &[fake::H265_TRAIL]),
			],
			video: &[(-8_000_000, true, H265_KEYFRAME), (0, false, &[fake::H265_TRAIL])],
			..WAITS
		},
		Case {
			name: "a replay on a clock 15 min ahead, whose last frame is a reordered one",
			steps: &[
				Video(0, 0, H265_KEYFRAME),
				Report(0, 0, 900_000),
				Video(0, 9 * FRAME, &[fake::H265_TRAIL]),
				Video(0, 6 * FRAME, &[fake::H265_TRAIL]),
			],
			video: &[
				(-300_000, true, H265_KEYFRAME),
				(0, false, &[fake::H265_TRAIL]),
				(-100_000, false, &[fake::H265_TRAIL]),
			],
			..WAITS
		},
		Case {
			name: "a replay on a clock 3 s fast, plausible until its live frame",
			steps: &[
				Video(0, 0, H265_KEYFRAME),
				Report(0, 0, -1000),
				Video(0, 4 * SECOND, &[fake::H265_TRAIL]),
			],
			video: &[(-4_000_000, true, H265_KEYFRAME), (0, false, &[fake::H265_TRAIL])],
			..WAITS
		},
		Case {
			name: "streams starting a second apart, each counting from its own first packet",
			media: &[Media::H265, Media::Aac],
			steps: &[
				Video(0, 7_000, H265_KEYFRAME),
				Video(0, 7_000 + SECOND, &[fake::H265_TRAIL]),
				Audio(1, 3_000),
				Report(0, 7_000, -1200),
				Report(1, 3_000, -200),
			],
			video: &[
				(-1_200_000, true, H265_KEYFRAME),
				(-200_000, false, &[fake::H265_TRAIL]),
			],
			audio: &[-200_000],
			..WAITS
		},
		Case {
			name: "one clock 15 min fast keeps the streams a second apart",
			media: &[Media::H265, Media::Aac],
			steps: &[
				Video(0, 0, H265_KEYFRAME),
				Audio(1, 0),
				Report(0, 0, 898_700),
				Report(1, 0, 899_700),
			],
			video: &[(-1_000_000, true, H265_KEYFRAME)],
			audio: &[0],
			..WAITS
		},
		Case {
			name: "another stream's wrong clock moves only its own",
			media: &[Media::H265, Media::Aac],
			steps: &[
				Video(0, 0, H265_KEYFRAME),
				Audio(1, 0),
				Report(0, 0, -300),
				Report(1, 0, 900_000),
			],
			video: &[(-300_000, true, H265_KEYFRAME)],
			audio: &[0],
			..WAITS
		},
		Case {
			name: "a stream without a report, first heard after the session is placed",
			media: &[Media::H265, Media::Aac],
			steps: &[Report(0, 0, -300), Video(0, 0, H265_KEYFRAME), Pass(500), Audio(1, 0)],
			video: &[(-300_000, true, H265_KEYFRAME)],
			audio: &[500_000],
			..CASE
		},
	] {
		case.check(&clock, broadcast()).await;
	}
	assert!(logs_contain("sender report far from the frame's arrival"));
}

/// A session on a clock fixed before it is shifted onto that clock, and what was captured before
/// the clock's zero is dropped up to the next keyframe.
#[tokio::test]
async fn a_clock_fixed_before_the_session_is_shifted_onto() {
	let clock = manual();
	const LIVE: Case = Case {
		media: &[Media::H265],
		steps: &[Video(0, 0, H265_KEYFRAME), Video(0, FRAME, &[fake::H265_TRAIL])],
		video: &[(0, true, H265_KEYFRAME), (33_333, false, &[fake::H265_TRAIL])],
		..CASE
	};
	let configured = || Some(moq_mux::Clock::at(kio::clock::now(), kio::clock::wall()).unwrap());
	for (fixed, case) in [
		(
			None,
			Case {
				name: "read before a delayed pull",
				..LIVE
			},
		),
		(
			configured(),
			Case {
				name: "configured",
				..LIVE
			},
		),
		(
			configured(),
			Case {
				name: "configured after the replayed keyframe",
				steps: &[
					Report(0, 0, -4000),
					Video(0, 0, H265_KEYFRAME),
					Video(0, 4 * SECOND, &[fake::H265_TRAIL]),
					Video(0, 4 * SECOND + FRAME, H265_KEYFRAME),
				],
				video: &[(33_333, true, H265_KEYFRAME)],
				..LIVE
			},
		),
	] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let config = match fixed {
			Some(clock) => moq_mux::catalog::Config::default().with_clock(clock),
			None => moq_mux::catalog::Config::default(),
		};
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
		let _fixed = catalog.clock();
		clock.advance(Duration::from_millis(200));
		case.check(&clock, (broadcast, catalog)).await;
	}
}

/// Without a sender report, the session is placed exactly when its wait ends, even if the camera
/// has fallen silent, and what it held is timed at its arrival.
#[tokio::test]
async fn the_wait_for_a_report_ends_at_its_deadline() {
	let clock = manual();
	let server = Server::bind(vec![Media::H265]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()).waiting(REPORT_INTERVAL));
	let mut session = within("PLAY", server.accept(0)).await;
	let arrived = wall_now();
	session.video(0, 0, H265_KEYFRAME).await;
	turns().await;
	clock.advance(REPORT_INTERVAL - Duration::from_millis(1));
	// The wait counts from the first frame, not this one.
	session.video(0, FRAME, &[fake::H265_TRAIL]).await;
	turns().await;
	assert!(
		catalog.snapshot().video.renditions.is_empty(),
		"placed before the wait ended"
	);

	clock.advance(Duration::from_millis(1));
	let snapshot = catalog_with(&catalog, 1, 0).await;
	let reader = subscribe(&broadcast, video_track(&snapshot)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	let frames = frames(reader).await;
	let walls: Vec<_> = frames.iter().map(|frame| wall_of(&snapshot, frame) - arrived).collect();
	assert_eq!(walls, [0, 33_333]);
}

/// Driver turns, so a pull reads what was sent and reaches its timed read: on this current-thread
/// runtime a yield resumes only after the I/O driver polls.
async fn turns() {
	for _ in 0..20 {
		tokio::task::yield_now().await;
	}
}

/// G.711, common on cameras, is skipped with a warning and the broadcast goes on video-only.
#[tokio::test]
#[tracing_test::traced_test]
async fn g711_is_skipped() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![H264, Media::Pcmu]).await;
	let (_broadcast, catalog, pull) = pull(client(server.url()));
	let mut session = within("PLAY", server.accept(0)).await;
	session.video(0, 0, &[fake::H264_IDR]).await;
	catalog_with(&catalog, 1, 0).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	assert!(logs_contain("audio/pcmu"));
}

/// A camera the client can't pull from is refused before SETUP.
#[tokio::test]
async fn an_unusable_camera_is_refused() {
	kio::clock::host_time(); // real sockets
	let camera = |media| Server::bind(vec![media]);
	let protected = camera(H264).await.with_basic_auth("admin", "secret");
	let mut wrong = protected.url();
	wrong.set_username("admin").unwrap();
	wrong.set_password(Some("wrong")).unwrap();
	let forbidden = camera(H264).await.forbidden();
	let silent = camera(Media::Pcmu).await;
	for (url, server, unauthorized) in [
		(wrong, protected, true),
		(forbidden.url(), forbidden, true),
		(silent.url(), silent, false),
	] {
		let (_broadcast, _catalog, pull) = pull(client(url));
		// The client gives up first, so `accept` never sees a PLAY.
		let _accept = tokio::spawn(async move { server.accept(0).await });
		let err = within("the pull", pull).await.unwrap().unwrap_err();
		match unauthorized {
			true => assert!(matches!(err, Error::Unauthorized(_)), "{err}"),
			false => assert!(matches!(err, Error::NoSupportedStream(_)), "{err}"),
		}
	}
}

/// Two sessions (a camera's SD and HD URLs) publish renditions of one broadcast. When one
/// session's timeline jumps, the caller ends the broadcast and restarts both under a fresh
/// identity, each new broadcast with its own catalog.
#[tokio::test]
async fn two_sessions_restart_together_on_a_jump() {
	kio::clock::host_time(); // real sockets
	let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let sd = Server::bind(vec![H264]).await;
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
					let mut sd_pull = std::pin::pin!(sd_client.pull(broadcast, &sd_catalog));
					let mut hd_pull = std::pin::pin!(hd_client.pull(broadcast, &hd_catalog));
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

#[test]
fn client_debug_omits_credentials_even_in_embedded_urls() {
	for (url, expected) in [
		(
			"rtsp://u:pw@[::1]:8554/live?token=a,https://secret/k#hidden",
			"rtsp://[::1]:8554",
		),
		("rtsp://cam/a,foo,rtsp://user:pass@cam/b", "rtsp://cam"),
		("rtsp://cam/a;rtsp://user:pass@cam/b#hidden", "rtsp://cam"),
		("rtsp://cam/user=admin&password=secret&channel=1", "rtsp://cam"),
		("rtsp://cam/proxy/rtsp%3A%2F%2Fuser%3Apass%40cam%2Fb", "rtsp://cam"),
	] {
		let client = client(url.parse().unwrap());
		assert_eq!(format!("{client:?}"), format!("Client {{ url: {expected:?}, .. }}"));
	}
}

/// Credentials come out of the URL, never reach a log, and still authenticate.
#[tokio::test]
#[tracing_test::traced_test]
async fn credentials_ride_the_userinfo() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![H264]).await.with_basic_auth("admin", "p@ss word");
	let mut url = server.url();
	url.set_username("admin").unwrap();
	url.set_password(Some("p%40ss%20word")).unwrap();
	url.set_path("/live,foo,rtsp://nested:private@cam/b");
	url.set_query(Some("token=secret,https://hidden/k"));

	let client = client(url);
	let debug = format!("{client:?}");
	assert!(!debug.contains("admin") && !debug.contains("ss"), "{debug}");
	assert!(client.url.username().is_empty() && client.url.password().is_none());

	let (_broadcast, _catalog, pull) = pull(client);
	let session = within("PLAY", server.accept(0)).await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Closed);
	assert!(logs_contain("RTSP session playing"));
	assert!(!logs_contain("p@ss") && !logs_contain("p%40ss"));
	assert!(!logs_contain("private") && !logs_contain("secret") && !logs_contain("hidden"));
}

/// A camera that keeps the session up but stops sending media ends the pull, so a caller
/// redials it rather than waiting forever, and aborts its tracks.
#[tokio::test]
async fn a_silent_session_stalls() {
	let clock = manual();
	let server = Server::bind(vec![H264]).await;
	let (broadcast, catalog, pull) = pull(client(server.url()));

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

/// A camera that keeps the session up without what a deadline waits for ends the pull at that
/// deadline, and no earlier.
#[tokio::test]
async fn a_stuck_camera_stalls_at_its_deadline() {
	const SHORT: Duration = Duration::from_secs(2);
	let clock = manual();
	// What the camera opens with, then sends every second.
	for (name, keyframe, wait, opening, every, deadline) in [
		(
			"RTCP alone",
			KEYFRAME_TIMEOUT,
			Duration::ZERO,
			&[Video(0, 0, &[fake::H264_IDR])][..],
			&[Unset(0, 0)][..],
			TIMEOUT,
		),
		(
			"no keyframe",
			KEYFRAME_TIMEOUT,
			Duration::ZERO,
			&[],
			&[Video(0, 0, &[fake::H264_SLICE]), Audio(1, 0)],
			KEYFRAME_TIMEOUT,
		),
		(
			"no keyframe since a loss",
			KEYFRAME_TIMEOUT,
			Duration::ZERO,
			&[Video(0, 0, &[fake::H264_IDR]), Lose(0)],
			&[Video(0, FRAME, &[fake::H264_SLICE])],
			KEYFRAME_TIMEOUT,
		),
		(
			"nothing, on a short keyframe timeout",
			SHORT,
			Duration::ZERO,
			&[],
			&[],
			SHORT,
		),
		// A keyframe held for sender reports owes nothing to a timeout shorter than that wait.
		(
			"one held keyframe",
			SHORT,
			REPORT_INTERVAL,
			&[Video(0, 0, &[fake::H264_IDR])],
			&[],
			TIMEOUT,
		),
		(
			"one held gradual refresh",
			SHORT,
			REPORT_INTERVAL,
			&[Video(0, 0, REFRESH)],
			&[],
			TIMEOUT,
		),
	] {
		let server = Server::bind(vec![H264, Media::Aac]).await;
		let mut client = client(server.url()).waiting(wait);
		client.keyframe_timeout = keyframe;
		let (_broadcast, _catalog, pull) = pull(client);
		let mut session = within("PLAY", server.accept(0)).await;
		for step in opening {
			send(&mut session, *step, 0, 0).await;
		}
		let mut elapsed = Duration::ZERO;
		loop {
			for step in every {
				send(&mut session, *step, elapsed.as_secs() as u32 * FRAME, 0).await;
			}
			turns().await;
			if pull.is_finished() {
				break;
			}
			assert!(elapsed <= deadline + SHORT, "{name}: outlived its deadline");
			clock.advance(Duration::from_secs(1));
			elapsed += Duration::from_secs(1);
		}
		assert!(elapsed >= deadline, "{name}: ended after {elapsed:?}");
		let err = pull.await.unwrap().unwrap_err();
		assert!(
			matches!(err, Error::Stalled(timeout) if timeout == deadline),
			"{name}: {err}"
		);
	}
}

/// Two sessions sharing one catalog each land where their camera captured them, so their
/// renditions line up by wall time though each counts from its own PLAY, even when the second
/// opens on a capture before the one the first placed the clock on.
#[tokio::test]
async fn two_sessions_sharing_a_catalog_each_land_at_capture() {
	let clock = manual();
	let first = Server::bind(vec![Media::H265]).await;
	let second = Server::bind(vec![H264]).await;
	let (broadcast, catalog) = broadcast();
	let pulls = [&first, &second].map(|server| {
		let (client, broadcast, catalog) = (client(server.url()), broadcast.clone(), catalog.clone());
		tokio::spawn(async move { client.pull(&broadcast, &catalog).await })
	});

	let captured = wall_now() - 300_000;
	let mut a = within("PLAY", first.accept(0)).await;
	a.report(0, 0, ntp(captured)).await;
	a.video(0, 0, H265_KEYFRAME).await;
	catalog_with(&catalog, 1, 0).await;
	clock.advance(Duration::from_millis(200));

	// Captured 20 ms before the first camera's keyframe, at its own RTP time zero.
	let mut b = within("PLAY", second.accept(0)).await;
	b.report(0, 0, ntp(captured - 20_000)).await;
	b.video(0, 0, &[fake::H264_IDR]).await;
	let snapshot = catalog_with(&catalog, 2, 0).await;
	let mut readers = Vec::new();
	for (name, config) in &snapshot.video.renditions {
		readers.push(subscribe(&broadcast, (name.clone(), config.try_into().unwrap())).await);
	}
	a.close().await;
	b.close().await;
	for pull in pulls {
		let (end, _) = within("the pull", pull).await.unwrap().unwrap();
		assert_eq!(end, End::Closed);
	}

	let mut walls = Vec::new();
	for reader in readers {
		walls.push(wall_of(&snapshot, &frames(reader).await[0]) - captured);
	}
	walls.sort();
	assert_eq!(walls, [-20_000, 0]);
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

#[tokio::test]
async fn a_continuous_pull_never_sends_teardown() {
	kio::clock::host_time(); // real sockets
	let server = Server::bind(vec![H264]).await;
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
	let url = format!(
		"rtsp://{}/user:private@cam/live?token=s3cret",
		listener.local_addr().unwrap()
	);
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
async fn an_error_never_shows_a_camera_path_or_query() {
	kio::clock::host_time(); // real sockets
	// retina quotes the URL it dialed.
	let err =
		describe_error("RTSP/1.0 200 OK\r\nCSeq: 1\r\nContent-Type: text/html\r\nContent-Length: 0\r\n\r\n").await;
	assert!(err.contains("rtsp://127.0.0.1:"), "{err}");
	assert!(err.contains(" has unexpected content type text/html"), "{err}");
	for leak in ["private", "/live", "s3cret"] {
		assert!(!err.contains(leak), "{err}");
	}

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

/// Probe `server` on demand with `steps`, through the TEARDOWN that leaves the camera idle.
async fn probed(
	server: &Server,
	steps: &[Step],
) -> (
	moq_net::broadcast::Producer,
	moq_mux::catalog::hang::Catalog,
	tokio::task::JoinHandle<Result<End>>,
) {
	let (broadcast, catalog, pull) = pull(on_demand(server));
	let mut probe = within("probe", server.accept(0)).await;
	for step in steps {
		send(&mut probe, *step, 0, 0).await;
	}
	within("probe TEARDOWN", probe.teardown).await.unwrap();
	assert!(!pull.is_finished(), "the probe ended the pull");
	let audio = server.media.iter().filter(|media| matches!(media, Media::Aac)).count();
	let snapshot = catalog_with(&catalog, server.media.len() - audio, audio).await;
	(broadcast, snapshot, pull)
}

#[tokio::test]
async fn on_demand_resumes_on_the_same_clock_and_waits_for_the_last_reader() {
	let clock = manual();
	let server = Server::bind(vec![H264, Media::Aac]).await;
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
	let (broadcast, snapshot, pull) = probed(&server, &[Video(0, 0, H264_KEYFRAME)]).await;
	let reader = live(&broadcast, video_track(&snapshot)).await;
	let mut session = within("resume", server.accept(0)).await;
	session
		.video(0, 0, &[H264_SPS_CHANGED, fake::H264_PPS, fake::H264_IDR])
		.await;
	session.close().await;
	assert_eq!(within("the pull", pull).await.unwrap().unwrap(), End::Jumped);
	assert!(frames(reader).await.is_empty());
}

#[tokio::test]
async fn on_demand_changed_codec_ends_before_play() {
	kio::clock::host_time();
	let mut server = Server::bind(vec![Media::H265]).await;
	let (broadcast, snapshot, pull) = probed(&server, &[Video(0, 0, H265_KEYFRAME)]).await;
	server.media = vec![H264];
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
	let (broadcast, snapshot, pull) = probed(&server, &[Audio(0, 0)]).await;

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
	let first = wall_now();
	let (broadcast, snapshot, pull) = probed(&server, &[Video(0, 0, H265_KEYFRAME)]).await;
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
	let server = Server::bind(vec![H264, Media::H265]).await;
	let steps = [Video(0, 0, &[fake::H264_IDR]), Video(1, 0, H265_KEYFRAME)];
	let (broadcast, _snapshot, pull) = probed(&server, &steps).await;
	broadcast.close();
	assert_eq!(within("idle pull", pull).await.unwrap().unwrap(), End::Closed);
}

/// Compare the aggregate with every transition between reader sets, including handoffs
/// where the last reader of one track leaves as a reader of another arrives.
#[test]
fn demand_follows_the_union_of_media_subscriptions() {
	use futures_util::FutureExt;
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
	let server = Server::bind(vec![H264]).await;
	// The SDP's SPS is provisional: the probe's keyframe brings its own.
	let steps = [
		Video(0, 0, &[fake::H264_SLICE]),
		Video(0, FRAME, &[H264_SPS_CHANGED, fake::H264_PPS, fake::H264_IDR]),
	];
	let (broadcast, snapshot, pull) = probed(&server, &steps).await;
	clock.advance(Duration::from_secs(1));
	let mut video = live(&broadcast, video_track(&snapshot)).await;
	let mut session = within("resume", server.accept(0)).await;
	for step in steps {
		send(&mut session, step, 0, 0).await;
	}
	assert!(next_frame(&mut video).await.keyframe);
	drop(video);
	broadcast.close();
	assert_eq!(
		within("closing the broadcast", pull).await.unwrap().unwrap(),
		End::Closed
	);
}
