//! WHIP/WHEP over seeded UDP. Replay the scheduler and network with KIO_SIM_SEED.
//! Each call includes signaling, ICE/DTLS and teardown. Check the live
//! server's registrations before dropping it so retained_bytes excludes
//! the simulated network's path table and captures only surviving state.
#[path = "../../kuic/benches/simulation/mod.rs"]
mod simulation;

use bytes::Bytes;
use futures_util::future::join_all;
use kio::clock::{self, Instant, sim};
use kuic::sim::{Bottleneck, udp};
use moq_mux::catalog::{self, Stream as _};
use moq_net::{
	Path, Timestamp,
	bandwidth::{Cap, Limit, Rate},
	origin, track,
};
use moq_webrtc::{Server, sim::Peer, whep, whip};
use simulation::Outcomes;
use std::{fmt, net::SocketAddr, time::Duration};
use str0m::{
	Event,
	format::Codec,
	media::{Direction, MediaKind, MediaTime, Mid},
};
use swole::Counter;

#[derive(Clone, Copy, Debug)]
enum Profile {
	Audio,
	Video,
	Capped,
}

#[derive(Clone, Copy)]
enum Work {
	Ingest(Profile),
	View(usize),
	Setup,
}

#[derive(Clone, Copy)]
struct Case {
	seed: u64,
	broadcasts: usize,
	work: Work,
	bloated: bool,
}

impl fmt::Display for Case {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "{}", self.broadcasts)?;
		match self.work {
			Work::Ingest(p) => write!(f, "publishers-{p:?}")?,
			Work::View(n) => write!(f, "broadcasts-{n}viewers")?,
			Work::Setup => write!(f, "offers")?,
		}
		write!(
			f,
			"-{}-seed{}",
			if self.bloated { "bloated" } else { "clean" },
			self.seed
		)
	}
}

fn cases(counts: &[usize], workloads: &[Work]) -> Vec<Case> {
	let seed = simulation::seeds()[0];
	let mut cases = Vec::new();
	for &broadcasts in counts {
		for &work in workloads {
			for bloated in [false, true] {
				cases.push(Case {
					seed,
					broadcasts,
					work,
					bloated,
				});
			}
		}
	}
	cases
}

const AUDIO_FRAMES: usize = 10;
const AUDIO_BYTES: usize = 160;
const VIDEO_FRAMES: usize = 6;
const VIDEO_BYTES: usize = 8000;

impl Case {
	fn video(self) -> bool {
		matches!(self.work, Work::Ingest(Profile::Video | Profile::Capped))
	}

	fn sessions(self) -> usize {
		self.broadcasts
			* match self.work {
				Work::View(n) => n,
				_ => 1,
			}
	}

	fn bytes(self) -> usize {
		let video = if self.video() { VIDEO_FRAMES * VIDEO_BYTES } else { 0 };
		self.sessions() * (AUDIO_FRAMES * AUDIO_BYTES + video)
	}
}

struct Clip {
	epoch: Duration,
	case: Case,
	audio: Vec<Bytes>,
	video: Vec<Bytes>,
}

// 200 ms at 50 Opus packets/s and 30 VP8 frames/s. Each payload identifies
// its ordinal so a duplicate can never stand in for a missing frame.
fn clip(case: Case) -> Clip {
	sim::run_seeded(0, async {});
	// A single encrypted probe proves the answerer also completed DTLS
	// before a setup burst tears down.
	let count = if matches!(case.work, Work::Setup) {
		1
	} else {
		AUDIO_FRAMES
	};
	let audio = (0..count)
		.map(|i| {
			let mut data = vec![i as u8; AUDIO_BYTES];
			data[0] = 0xfc;
			Bytes::from(data)
		})
		.collect();
	let mut video = Vec::new();
	if case.video() {
		for i in 0..VIDEO_FRAMES {
			let mut data = vec![i as u8; VIDEO_BYTES];
			// VP8 keyframe header, 1280 x 720. The gateway only parses headers.
			data[..10].copy_from_slice(&[0x10, 0, 0, 0x9d, 1, 0x2a, 0, 5, 0xd0, 2]);
			video.push(data.into());
		}
	}
	Clip {
		epoch: clock::origin().0 - Instant::ZERO,
		case,
		audio,
		video,
	}
}

struct Session {
	peer: Peer,
	audio: Mid,
	video: Option<Mid>,
	id: String,
	task: sim::JoinHandle<moq_webrtc::Result<()>>,
}

impl Session {
	async fn stop(self, server: &Server) {
		assert!(server.terminate(&self.id));
		self.task.await.unwrap().unwrap();
	}
}

fn path(n: usize) -> Path {
	Path::new(&format!("source{n}")).unwrap()
}

async fn connect(network: &udp::Network, server: &Server, origin: &origin::Producer, case: Case, n: usize) -> Session {
	let viewing = matches!(case.work, Work::View(_));
	let video = case.video();
	let socket = network.bind(SocketAddr::from(([10, 1, 0, 1], 0))).unwrap();
	let local = socket.local_addr();
	let remote = server.local_addr();
	for (from, to) in [(local, remote), (remote, local)] {
		network.path(from, to, |path| {
			path.latency = Duration::from_millis(20);
			if case.bloated && (from == remote) == viewing {
				// Serialize a burst into a 100 ms tail-drop queue. Leave headroom
				// above the 248 kB/s A/V or 8 kB/s audio payload rate for SRTP.
				let rate = if video { 360_000 } else { 16_000 };
				path.link.bottleneck = Some(Bottleneck::new(rate, (rate / 10) as u32, false));
				path.link.jitter = Duration::from_micros(100);
			}
		});
	}
	let codecs = &[Codec::Opus, Codec::Vp8][..if video { 2 } else { 1 }];
	let mut peer = Peer::new(socket, codecs);
	let direction = if viewing {
		Direction::RecvOnly
	} else {
		Direction::SendOnly
	};
	let (audio, video, offer, pending) = {
		let mut rtc = peer.rtc();
		let mut api = rtc.sdp_api();
		let audio = api.add_media(MediaKind::Audio, direction, None, None, None);
		let video = video.then(|| api.add_media(MediaKind::Video, direction, None, None, None));
		let (offer, pending) = api.apply().unwrap();
		(audio, video, offer.to_sdp_string(), pending)
	};
	let response = match case.work {
		Work::View(viewers) => whep::accept(server, whep::Request::new(&origin.consume(), path(n / viewers), &offer))
			.await
			.unwrap(),
		_ => {
			let mut request = whip::Request::new(origin, path(n), &offer);
			request.ingest.linger = Duration::ZERO;
			if matches!(case.work, Work::Ingest(Profile::Capped)) {
				request.rate = Some(Limit::new(Cap::new(Rate::from_kbps(3000))));
			}
			whip::accept(server, request).await.unwrap()
		}
	};
	let answer = str0m::change::SdpAnswer::from_sdp_string(&response.answer).unwrap();
	peer.rtc().sdp_api().accept_answer(pending, answer).unwrap();
	let id = response.resource_id.clone();
	let task = sim::spawn(response.run());
	while !matches!(peer.event().await, Event::Connected) {}
	Session {
		peer,
		audio,
		video,
		id,
		task,
	}
}

async fn verify(broadcast: &moq_net::broadcast::Consumer, name: &str, frames: &[Bytes]) {
	let subscription = track::Subscription::default().with_ranges([track::Range::from(track::Start::Oldest)]);
	let mut track = broadcast.track(name).unwrap().subscribe(subscription).await.unwrap();
	let mut previous = None;
	let mut frames = frames.iter();
	loop {
		let mut group = track.recv_group().await.unwrap().unwrap();
		while let Some(frame) = group.read_frame().await.unwrap() {
			let frame = hang::container::Frame::decode(frame.payload).unwrap();
			assert!(previous.is_none_or(|t| frame.timestamp > t));
			previous = Some(frame.timestamp);
			assert_eq!(&frame.payload, frames.next().unwrap());
			if frames.len() == 0 {
				return;
			}
		}
	}
}

async fn read(origin: &origin::Producer, n: usize, clip: &Clip) {
	let broadcast = origin.consume().request(path(n).as_str(), None).await.unwrap();
	let mut catalogs = catalog::Consumer::<()>::new(&broadcast, catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	loop {
		let catalog = catalogs.next().await.unwrap().unwrap().value;
		let Some(audio) = catalog.audio.renditions.keys().next() else {
			continue;
		};
		if clip.video.is_empty() {
			verify(&broadcast, audio, &clip.audio).await;
		} else {
			let Some(video) = catalog.video.renditions.keys().next() else {
				continue;
			};
			futures_util::future::join(
				verify(&broadcast, audio, &clip.audio),
				verify(&broadcast, video, &clip.video),
			)
			.await;
		}
		return;
	}
}

async fn publish(session: &mut Session, clip: &Clip, start: Instant) {
	let mut frames = clip
		.audio
		.iter()
		.enumerate()
		.map(|(i, p)| (i as u64 * 20_000, session.audio, Codec::Opus, p))
		.collect::<Vec<_>>();
	if let Some(mid) = session.video {
		frames.extend(
			clip.video
				.iter()
				.enumerate()
				.map(|(i, p)| (i as u64 * 1_000_000 / 30, mid, Codec::Vp8, p)),
		);
		frames.sort_by_key(|f| f.0);
	}
	for (us, mid, codec, payload) in frames {
		let due = start.saturating_add(Duration::from_micros(us));
		loop {
			tokio::select! {
				biased;
				_ = clock::sleep_until(due) => break,
				_ = session.peer.event() => (),
			}
		}
		let mut rtc = session.peer.rtc();
		let pt = rtc
			.codec_config()
			.params()
			.iter()
			.find(|p| p.spec().codec == codec)
			.unwrap()
			.pt();
		rtc.writer(mid)
			.unwrap()
			.write(pt, due.into_std(), MediaTime::from_micros(us), payload.to_vec())
			.unwrap();
	}
	loop {
		session.peer.event().await;
	}
}

// A source releases 100 ms of audio together, like a completed MoQ group.
// Measure from publication of the batch, preserving each packet's 20 ms PTS.
fn batch_time(i: usize) -> Duration {
	Duration::from_millis((i / 5) as u64 * 100)
}

async fn view(session: &mut Session, clip: &Clip, start: Instant) -> Vec<Duration> {
	let mut delivery = Vec::new();
	for (i, expected) in clip.audio.iter().enumerate() {
		loop {
			if let Event::RawPacket(packet) = session.peer.event().await
				&& let str0m::rtp::RawPacket::RtpRx(_, payload) = *packet
			{
				assert_eq!(payload.as_slice(), expected.as_ref());
				delivery.push(start.elapsed() - batch_time(i));
				break;
			}
		}
	}
	delivery
}

async fn scenario(network: udp::Network, clip: &Clip) -> (Outcomes, ()) {
	let case = clip.case;
	let server = Server::simulated(network.bind(SocketAddr::from(([10, 0, 0, 1], 5000))).unwrap()).unwrap();
	let origin = moq_tokio::origin::spawn();
	let mut sources = Vec::new();
	if let Work::View(_) = case.work {
		for n in 0..case.broadcasts {
			let route = origin.route(path(n).as_str(), Default::default()).unwrap();
			let mut broadcast = route.broadcast().clone();
			let catalog = catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
			let track = broadcast.unique_track(".opus", catalog.track_info(hang::catalog::PRIORITY.audio));
			let audio = moq_mux::codec::opus::Import::new(
				track,
				catalog.reserve(),
				moq_mux::codec::opus::Config::new(48000, 2).into(),
			)
			.unwrap();
			sources.push((route, catalog, audio));
		}
	}
	let mut sessions = join_all((0..case.sessions()).map(|n| connect(&network, &server, &origin, case, n))).await;
	let start = Instant::now();
	let mut outcomes = Outcomes::default();
	match case.work {
		Work::Ingest(_) | Work::Setup => {
			join_all(sessions.iter_mut().enumerate().map(async |(n, s)| {
				tokio::select! {
					biased;
					_ = read(&origin,n,clip) => (),
					_ = publish(s,clip,start) => unreachable!(),
				}
			}))
			.await;
		}
		Work::View(_) => {
			let send = async {
				for (i, frame) in clip.audio.iter().enumerate() {
					let us = i as u64 * 20_000;
					clock::sleep_until(start.saturating_add(batch_time(i))).await;
					for (_, _, audio) in &mut sources {
						audio
							.decode(frame.clone(), Some(Timestamp::from_micros(us).unwrap()))
							.unwrap();
					}
				}
			};
			let (_, received) =
				futures_util::future::join(send, join_all(sessions.iter_mut().map(|s| view(s, clip, start)))).await;
			outcomes.delivery = received.into_iter().flatten().collect();
			static RTP: Counter = Counter::new("delivered_rtp");
			RTP.add(outcomes.delivery.len() as u64);
		}
	}
	join_all(sessions.into_iter().map(|s| s.stop(&server))).await;
	server.assert_idle();
	(outcomes, ())
}

fn run(clip: &Clip) {
	simulation::run(clip.case.seed, async move |network| {
		// str0m 0.26 schedules an immediate write at its process epoch (time_tricks.rs).
		// kio's zero predates that by over a century. Start at the runtime origin
		// so media never waits for an unrelated ICE timeout to get packetized.
		sim::advance(clip.epoch).await;
		clock::timeout(Duration::from_secs(30), scenario(network, clip))
			.await
			.expect("gateway stalled")
	})
}

#[swole::bench(args = cases(&[1, 8, 32], &[Profile::Audio, Profile::Video, Profile::Capped].map(Work::Ingest)), setup = clip, bytes = Case::bytes)]
fn whip_ingest(fixture: &Clip) {
	run(fixture)
}

#[swole::bench(args = cases(&[1, 4], &[1, 16, 64].map(Work::View)), setup = clip, items = Case::sessions)]
fn whep_fanout(fixture: &Clip) {
	run(fixture)
}

#[swole::bench(args = cases(&[1, 16, 64], &[Work::Setup]), setup = clip, items = Case::sessions)]
fn session_setup(fixture: &Clip) {
	run(fixture)
}

/// One offer with `lines` audio sections, up to the most a catalog lists, until every one is a
/// rendition.
async fn offer(network: udp::Network, lines: usize) -> (Outcomes, ()) {
	let server = Server::simulated(network.bind(SocketAddr::from(([10, 0, 0, 1], 5000))).unwrap()).unwrap();
	let origin = moq_tokio::origin::spawn();
	let socket = network.bind(SocketAddr::from(([10, 1, 0, 1], 0))).unwrap();
	for (from, to) in [
		(socket.local_addr(), server.local_addr()),
		(server.local_addr(), socket.local_addr()),
	] {
		network.path(from, to, |path| path.latency = Duration::from_millis(20));
	}
	let mut peer = Peer::new(socket, &[Codec::Opus]);
	let (offer, pending) = {
		let mut rtc = peer.rtc();
		let mut api = rtc.sdp_api();
		for _ in 0..lines {
			api.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None);
		}
		let (offer, pending) = api.apply().unwrap();
		(offer.to_sdp_string(), pending)
	};
	let mut request = whip::Request::new(&origin, path(0), &offer);
	request.ingest.linger = Duration::ZERO;
	let response = whip::accept(&server, request).await.unwrap();
	let answer = str0m::change::SdpAnswer::from_sdp_string(&response.answer).unwrap();
	peer.rtc().sdp_api().accept_answer(pending, answer).unwrap();
	let id = response.resource_id.clone();
	let task = sim::spawn(response.run());
	let listed = async {
		let broadcast = origin.consume().request(path(0).as_str(), None).await.unwrap();
		let mut catalogs = catalog::Consumer::<()>::new(&broadcast, catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		while catalogs.next().await.unwrap().unwrap().value.audio.renditions.len() < lines {}
	};
	tokio::select! {
		biased;
		_ = listed => (),
		_ = async { loop { peer.event().await; } } => (),
	}
	assert!(server.terminate(&id));
	task.await.unwrap().unwrap();
	(Outcomes::default(), ())
}

struct Lines {
	lines: usize,
	seed: u64,
	epoch: Duration,
}

fn lines(lines: usize) -> Lines {
	// The first simulated clock fixes the process epoch.
	sim::run_seeded(0, async {});
	Lines {
		lines,
		seed: simulation::seeds()[0],
		epoch: clock::origin().0 - Instant::ZERO,
	}
}

#[swole::bench(args = [1, 16, 256], setup = lines, items = |lines| lines)]
fn offered_lines(fixture: &Lines) {
	simulation::run(fixture.seed, async move |network| {
		sim::advance(fixture.epoch).await;
		clock::timeout(Duration::from_secs(30), offer(network, fixture.lines))
			.await
			.expect("gateway stalled")
	})
}

fn main() {
	swole::main();
}
