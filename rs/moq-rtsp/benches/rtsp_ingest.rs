//! RTSP camera ingest over TCP interleaved RTP, the transport `moq-rtsp` supports, against the
//! crate's scripted [`fake`](moq_rtsp::fake) cameras on loopback.
//!
//! `rtsp_ingest` sweeps concurrent camera feeds (1, 8, 32) by video frame size (`1k`, `4k`, or
//! `16k` bytes a delta frame, keyframes four times that). Each camera sends four seconds of
//! 30 fps H.264 with a one-second GOP beside 48 kHz AAC, as fast as its socket takes it, then hangs
//! up; each pull publishes into one origin. Every track must carry every frame the camera sent,
//! byte for byte, before a call counts.
//!
//! A camera sends no RTCP sender reports, so a pull holds its first GOP for the report wait before
//! publishing. The runtime's kio clock is a manual one the cameras move past that wait once the
//! pull holds their first GOP, so no call waits on wall time. The cameras and the clients talk
//! over real loopback sockets on a current-thread tokio runtime, each camera's listener bound
//! once, outside the measure.
//!
//! Run with `cargo bench -p moq-rtsp --bench rtsp_ingest`.

#[path = "../../moq-mux/benches/gateway/mod.rs"]
mod gateway;

use std::{fmt, time::Duration};

use futures_util::future::join_all;
use gateway::{Group, Read, Verified, read, verify};
use kio::clock::Instant;
use moq_mux::catalog::Stream as _;
use moq_rtsp::fake::{H264_IDR, H264_PPS, H264_SLICE, H264_SPS, Media, Server};
use moq_rtsp::{Client, Config, End};
use swole::Counter;

/// Every track's first RTP time, as PLAY's `RTP-Info` reports it.
const RTPTIME: u32 = 1000;
/// How long each camera sends.
const SECONDS: u32 = 4;
/// 30 fps at 90 kHz, with a keyframe every second.
const FPS: u32 = 30;
const VIDEO_TICKS: u32 = 90_000 / FPS;
/// AAC-LC at 48 kHz, 1024 samples and about 128 kbps a frame.
const AUDIO_TICKS: u32 = 1024;
const AUDIO_FRAME: usize = 340;
/// How far the cameras move the clock at a time while their first GOP is held: well inside the
/// pull's 10 s stall timeout, and past its 5 s report wait in a few steps.
const STEP: Duration = Duration::from_secs(1);
/// How long a call may take, on the host clock, before it counts as stalled.
const TIMEOUT: Duration = Duration::from_secs(30);
/// The tracks a pull publishes, as [`read`] keys them.
const VIDEO: &str = "video-avc3.42c00d";
const AUDIO: &str = "audio-mp4a.40.2";

#[derive(Clone, Copy)]
struct Case {
	cameras: usize,
	frame: usize,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}cameras-{}k", self.cameras, self.frame / 1000)
	}
}

fn cases() -> Vec<Case> {
	[1, 8, 32]
		.into_iter()
		.flat_map(|cameras| [1_000, 4_000, 16_000].map(|frame| Case { cameras, frame }))
		.collect()
}

/// A deterministic payload of `size` bytes for frame `index` of `camera`, never zero, so no run
/// of a NAL reads as a start code or needs emulation prevention.
fn payload(camera: usize, index: u64, size: usize) -> impl Iterator<Item = u8> {
	let mut state = (camera as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ index.wrapping_add(1);
	(0..size).map(move |_| {
		state ^= state << 13;
		state ^= state >> 7;
		state ^= state << 17;
		state as u8 | 1
	})
}

/// One access unit a camera sends.
enum Unit {
	/// One NAL on the video track, a keyframe if it starts a GOP.
	Video { rtptime: u32, nal: Vec<u8>, key: bool },
	/// One AAC access unit on the audio track.
	Audio { rtptime: u32, unit: Vec<u8> },
}

/// What a camera sends, in order.
struct Camera {
	units: Vec<Unit>,
}

impl Camera {
	/// Script camera `camera` of `case`: a real slice header on each NAL, then filler the ingest
	/// never decodes, interleaved with the audio by presentation time.
	fn new(case: Case, camera: usize) -> Self {
		let video = (0..SECONDS * FPS).map(|index| {
			let key = index % FPS == 0;
			let (header, size) = match key {
				true => (H264_IDR, case.frame * 4),
				false => (H264_SLICE, case.frame),
			};
			let mut nal = header.to_vec();
			nal.extend(payload(camera, u64::from(index), size - header.len()));
			Unit::Video {
				rtptime: RTPTIME + index * VIDEO_TICKS,
				nal,
				key,
			}
		});
		let audio = (0..SECONDS * 48_000 / AUDIO_TICKS).map(|index| Unit::Audio {
			rtptime: RTPTIME + index * AUDIO_TICKS,
			unit: payload(camera, u64::from(index) | 1 << 32, AUDIO_FRAME).collect(),
		});
		let mut units: Vec<Unit> = video.chain(audio).collect();
		// Stable, so video leads audio at a shared instant.
		units.sort_by_key(|unit| match unit {
			Unit::Video { rtptime, .. } => u64::from(rtptime - RTPTIME) * 48_000,
			Unit::Audio { rtptime, .. } => u64::from(rtptime - RTPTIME) * 90_000,
		});
		Self { units }
	}

	/// The groups a pull must publish: one video group a GOP, each keyframe led by the SDP's
	/// parameter sets, every NAL in Annex B; and every AAC unit in order, cut where `received`'s
	/// audio groups are, since the pull cuts those on its own join grid.
	fn expected(&self, received: &Read) -> Read {
		let start = Instant::now();
		let mut video: Vec<(Group, Instant)> = Vec::new();
		let mut audio = Vec::new();
		for unit in &self.units {
			match unit {
				Unit::Video { nal, key, .. } => {
					if *key {
						video.push((Group::new(), start));
					}
					let mut frame = Vec::new();
					if *key {
						for params in [H264_SPS, H264_PPS] {
							frame.extend_from_slice(&[0, 0, 0, 1]);
							frame.extend_from_slice(params);
						}
					}
					frame.extend_from_slice(&[0, 0, 0, 1]);
					frame.extend_from_slice(nal);
					video.last_mut().expect("a keyframe first").0.push(&frame);
				}
				Unit::Audio { unit, .. } => audio.push(unit),
			}
		}
		let mut units = audio.into_iter();
		let mut cut: Vec<(Group, Instant)> = received
			.get(AUDIO)
			.into_iter()
			.flatten()
			.map(|(group, _)| {
				let mut copy = Group::new();
				for unit in units.by_ref().take(group.frames) {
					copy.push(unit);
				}
				(copy, start)
			})
			.collect();
		// Units past the last received group, so a short copy fails as one.
		if units.len() > 0 {
			let mut rest = Group::new();
			units.for_each(|unit| rest.push(unit));
			cut.push((rest, start));
		}
		[(VIDEO.to_string(), video), (AUDIO.to_string(), cut)]
			.into_iter()
			.collect()
	}
}

/// Send `camera` on `server`'s next session, moving `clock` past the pull's report wait once it
/// holds the first GOP, then hang up.
async fn send(
	server: &Server,
	camera: &Camera,
	broadcast: moq_net::broadcast::Consumer,
	clock: &kio::clock::Installed,
) {
	let mut session = server.accept(RTPTIME).await;
	let second = camera
		.units
		.iter()
		.enumerate()
		.skip(1)
		.find(|(_, unit)| matches!(unit, Unit::Video { key: true, .. }))
		.map_or(camera.units.len(), |(index, _)| index);
	for (index, unit) in camera.units.iter().enumerate() {
		if index == second {
			// The next keyframe would replace the held GOP, so wait for it to publish first.
			let listed = async {
				let mut catalog =
					moq_mux::catalog::Consumer::<()>::new(&broadcast, moq_mux::catalog::CatalogFormat::Hang)
						.await
						.expect("catalog");
				loop {
					let catalog = catalog.next().await.expect("catalog").expect("a catalog").value;
					if !catalog.video.renditions.is_empty() && !catalog.audio.renditions.is_empty() {
						break;
					}
				}
			};
			let advance = async {
				loop {
					// Driver turns, so the pull reads what was sent: on this current-thread runtime
					// a yield resumes only after the I/O driver polls.
					for _ in 0..20 {
						tokio::task::yield_now().await;
					}
					clock.advance(STEP);
				}
			};
			tokio::select! {
				() = listed => {}
				() = advance => unreachable!(),
			}
		}
		match unit {
			Unit::Video { rtptime, nal, .. } => session.video(0, *rtptime, &[nal]).await,
			Unit::Audio { rtptime, unit } => session.aac(1, *rtptime, unit).await,
		}
	}
	session.close().await;
}

struct Fixture {
	runtime: tokio::runtime::Runtime,
	clock: kio::clock::Installed,
	cameras: Vec<(Server, Camera)>,
}

fn setup(case: Case) -> Fixture {
	let runtime = tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.expect("runtime");
	let clock = kio::clock::Manual::new().install(runtime.handle());
	let cameras = runtime.block_on(async {
		let mut cameras = Vec::new();
		for index in 0..case.cameras {
			let server = Server::bind(vec![Media::H264 { sprop: true }, Media::Aac]).await;
			cameras.push((server, Camera::new(case, index)));
		}
		cameras
	});
	Fixture {
		runtime,
		clock,
		cameras,
	}
}

#[swole::bench(args = cases(), setup = setup)]
fn rtsp_ingest(fixture: &Fixture) {
	static DELIVERED: Counter = Counter::new("delivered_groups");
	fixture.runtime.block_on(async {
		let (origin, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
		let driver = tokio::spawn(moq_net::clock::run(driver));
		let pulls = fixture.cameras.iter().enumerate().map(|(index, (server, camera))| {
			let origin = origin.clone();
			async move {
				let path = moq_net::Path::new(&format!("camera{index}")).expect("path");
				let route = origin.route(path.as_str(), Default::default()).expect("route");
				let mut broadcast = route.broadcast().clone();
				let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).expect("catalog");
				route.announce().expect("announce");
				let client = Client::new(server.url(), Config::default()).expect("client");
				let (pulled, (), received) = futures_util::future::join3(
					client.pull(&broadcast, &catalog),
					send(server, camera, broadcast.consume(), &fixture.clock),
					read::<()>(origin.consume(), path),
				)
				.await;
				let (end, _) = pulled.expect("pull");
				assert_eq!(end, End::Closed);
				(camera.expected(&received), received)
			}
		});
		#[expect(
			clippy::disallowed_methods,
			reason = "a stall bound on the host clock, since the ambient one only moves when the cameras move it"
		)]
		let reads = tokio::time::timeout(TIMEOUT, join_all(pulls))
			.await
			.expect("the pulls stalled");
		driver.abort();
		let mut verified = Verified::default();
		for (index, (expected, received)) in reads.iter().enumerate() {
			verify(&format!("camera {index}"), expected, received, &mut verified);
		}
		assert_eq!(verified.joined_late, 0, "a pull dropped its first groups");
		DELIVERED.add(verified.delivery.len() as u64);
	})
}

fn main() {
	swole::main();
}
