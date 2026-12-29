//! A real WebRTC session, ICE, DTLS and SRTP with H.264 and Opus both ways,
//! carried through the binary on a bufferbloated path: every datagram crosses the
//! shaper, and its report counts at least the media the peers sent each way.
#![cfg(unix)]

use std::{
	collections::HashMap,
	io::{BufRead, BufReader},
	net::SocketAddr,
	process::{Child, ChildStdout, Command, Stdio},
	sync::Arc,
	time::Duration,
};

use kio::clock::Instant;
use str0m::{
	Candidate, Event, Input, Output, Rtc, RtcConfig,
	format::Codec,
	media::{Direction, Frequency, MediaKind, MediaTime, Mid},
	net::{Protocol, Receive},
};
use tokio::net::UdpSocket;

const AUDIO_FRAMES: u64 = 50;
const VIDEO_FRAMES: u64 = 30;
/// A keyframe each half second, too big for the shaper's queue, and smaller frames between.
const KEYFRAME_INTERVAL: u64 = 15;
const KEYFRAME_BYTES: usize = 30_000;
const VIDEO_BYTES: usize = 2000;
/// The video each peer sends, which the shaper must carry each way.
const VIDEO_TOTAL: u64 = (VIDEO_FRAMES / KEYFRAME_INTERVAL) * KEYFRAME_BYTES as u64
	+ (VIDEO_FRAMES - VIDEO_FRAMES / KEYFRAME_INTERVAL) * VIDEO_BYTES as u64;

/// The Opus each peer sends: [`AUDIO_FRAMES`] of `bytes`, one per `interval`.
#[derive(Clone, Copy)]
struct Audio {
	bytes: usize,
	interval: Duration,
}

#[tokio::test]
async fn a_webrtc_session_crosses_the_shaper_both_ways() {
	let audio = Audio {
		bytes: 160,
		interval: Duration::from_millis(20),
	};
	cross("paced", audio).await;
}

/// All the audio at once is four times what the shaper's queue holds, and Opus is never
/// resent, so most of it is gone for good, yet the session must still finish.
#[tokio::test]
async fn a_webrtc_session_finishes_when_the_queue_drops_most_audio() {
	let audio = Audio {
		bytes: 1000,
		interval: Duration::ZERO,
	};
	let received = cross("burst", audio).await;
	assert!(
		received.iter().any(|&got| got < AUDIO_FRAMES * 9 / 10),
		"the queue dropped too little audio: {received:?}"
	);
}

/// Run a session through the shaper, returning the audio frames each peer received.
async fn cross(name: &str, opus: Audio) -> [u64; 2] {
	kio::clock::host_time();

	// The answerer's socket, and the shaper in front of it.
	let answerer_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let report = std::env::temp_dir().join(format!("moq-shaper-webrtc-{name}-{}.json", std::process::id()));
	let (mut shaper, shaper_addr) = spawn(answerer_socket.local_addr().unwrap(), &report);

	let now = kio::clock::now();
	let config = || {
		RtcConfig::new()
			.set_crypto_provider(Arc::new(rind_str0m::default_provider()))
			.clear_codecs()
			.enable_opus(true, false)
			.enable_h264(true)
	};
	let offerer_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	let offerer_addr = offerer_socket.local_addr().unwrap();
	let mut offerer = config().build(now.into_std());
	// Both full ICE. The answerer's one candidate is the shaper's address, as a
	// server behind it would advertise.
	let mut answerer = config().build(now.into_std());
	answerer.add_local_candidate(Candidate::host(shaper_addr, "udp").unwrap());

	let mut api = offerer.sdp_api();
	let audio = api.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
	let video = api.add_media(MediaKind::Video, Direction::SendRecv, None, None, None);
	let (offer, pending) = api.apply().unwrap();
	// Added after the offer, so the SDP leaves it out: the answerer learns the
	// offerer only as the peer-reflexive address its checks arrive from, the
	// shaper's, and has no direct path to check.
	offerer.add_local_candidate(Candidate::host(offerer_addr, "udp").unwrap());
	let answer = answerer.sdp_api().accept_offer(offer).unwrap();
	offerer.sdp_api().accept_answer(pending, answer).unwrap();

	let mut peers = [
		Peer::new("offerer", offerer, offerer_socket, offerer_addr),
		Peer::new("answerer", answerer, answerer_socket, shaper_addr),
	];
	let mut bufs = [[0u8; 2000], [0u8; 2000]];

	let deadline = now.saturating_add(Duration::from_secs(30));
	let mut writes: Option<Writes> = None;
	loop {
		let now = kio::clock::now();
		assert!(now < deadline, "the session never finished: {peers:?}");
		for peer in &mut peers {
			peer.rtc.handle_input(Input::Timeout(now.into_std())).unwrap();
		}
		if writes.is_none() && peers.iter().all(|peer| peer.connected) {
			writes = Some(Writes::new(now, opus));
		}
		if let Some(writes) = &mut writes {
			writes.write(now, &mut peers, audio, video);
			// Each kind of media arrived each way, and the shaper has had a moment to read the
			// last of it. How much arrived is up to the overflowing queue: Opus is never resent.
			let landed = |mid| peers.iter().all(|peer| peer.received.contains_key(&mid));
			if writes.done()
				&& landed(audio)
				&& landed(video)
				&& now > writes.last.saturating_add(Duration::from_millis(200))
			{
				break;
			}
		}

		let mut wake = deadline;
		for peer in &mut peers {
			wake = wake.min(peer.drive(shaper_addr, offerer_addr).await);
		}
		if let Some(writes) = &writes {
			wake = wake.min(writes.next());
		}

		let [first, second] = &mut peers;
		let [first_buf, second_buf] = &mut bufs;
		tokio::select! {
			res = first.socket.recv_from(first_buf) => {
				let (len, src) = res.unwrap();
				first.receive(src, &first_buf[..len]);
			}
			res = second.socket.recv_from(second_buf) => {
				let (len, src) = res.unwrap();
				second.receive(src, &second_buf[..len]);
			}
			_ = kio::clock::sleep_until(wake) => {}
		}
	}

	let status = stop(&mut shaper);
	assert!(status.success(), "the shaper's verdict failed");
	let json = read_report(&report);
	assert_eq!(json["seed"], 7);
	let media_bytes = AUDIO_FRAMES * opus.bytes as u64 + VIDEO_TOTAL;
	for dir in ["up", "down"] {
		let counters = &json[dir];
		assert!(counters["bytes"].as_u64().unwrap() >= media_bytes, "{dir}: {counters}");
		assert!(counters["delayed"].as_u64().unwrap() > 0, "{dir}: {counters}");
		assert!(counters["throttled"].as_u64().unwrap() > 0, "{dir}: {counters}");
		assert!(counters["overflowed"].as_u64().unwrap() > 0, "{dir}: {counters}");
	}
	peers.map(|peer| peer.received[&audio])
}

/// One end of the session on its own socket.
struct Peer {
	name: &'static str,
	rtc: Rtc,
	socket: UdpSocket,
	/// The address its SDP candidate names, where its datagrams arrive.
	candidate: SocketAddr,
	connected: bool,
	/// Frames received per media.
	received: HashMap<Mid, u64>,
}

impl std::fmt::Debug for Peer {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(
			f,
			"{}: connected {}, received {:?}",
			self.name, self.connected, self.received
		)
	}
}

impl Peer {
	fn new(name: &'static str, rtc: Rtc, socket: UdpSocket, candidate: SocketAddr) -> Self {
		Self {
			name,
			rtc,
			socket,
			candidate,
			connected: false,
			received: HashMap::new(),
		}
	}

	fn receive(&mut self, src: SocketAddr, data: &[u8]) {
		let receive = Receive::new(Protocol::Udp, src, self.candidate, data).unwrap();
		self.rtc
			.handle_input(Input::Receive(kio::clock::now().into_std(), receive))
			.unwrap();
	}

	/// Send what the peer queued and handle its events, returning when it next wants a timeout.
	async fn drive(&mut self, shaper: SocketAddr, offerer: SocketAddr) -> Instant {
		loop {
			match self.rtc.poll_output().unwrap() {
				Output::Timeout(at) => return Instant::from_std(at),
				Output::Transmit(transmit) => {
					// Nothing goes around the shaper: the offerer only sends to it, and the
					// answerer never to the offerer's own socket.
					match self.name {
						"offerer" => assert_eq!(transmit.destination, shaper),
						_ => assert_ne!(transmit.destination, offerer),
					}
					self.socket
						.send_to(&transmit.contents, transmit.destination)
						.await
						.unwrap();
				}
				Output::Event(Event::Connected) => self.connected = true,
				Output::Event(Event::MediaData(data)) => *self.received.entry(data.mid).or_default() += 1,
				Output::Event(_) => {}
			}
		}
	}
}

/// Paced writes of synthetic Opus and H.264 frames from both peers.
struct Writes {
	start: Instant,
	opus: Audio,
	audio: u64,
	video: u64,
	/// When the last frame went out.
	last: Instant,
}

impl Writes {
	const VIDEO: Duration = Duration::from_millis(33);
	/// How long audio has the path to itself, so a burst of it meets an empty queue that has
	/// drained again by the first keyframe.
	const VIDEO_DELAY: Duration = Duration::from_millis(100);

	fn new(start: Instant, opus: Audio) -> Self {
		Self {
			start,
			opus,
			audio: 0,
			video: 0,
			last: start,
		}
	}

	fn done(&self) -> bool {
		self.audio == AUDIO_FRAMES && self.video == VIDEO_FRAMES
	}

	fn audio_at(&self) -> Instant {
		self.start.saturating_add(self.opus.interval * self.audio as u32)
	}

	fn video_at(&self) -> Instant {
		self.start
			.saturating_add(Self::VIDEO_DELAY + Self::VIDEO * self.video as u32)
	}

	/// When the next frame is due, or far off once every frame went.
	fn next(&self) -> Instant {
		let audio = (self.audio < AUDIO_FRAMES).then(|| self.audio_at());
		let video = (self.video < VIDEO_FRAMES).then(|| self.video_at());
		audio
			.into_iter()
			.chain(video)
			.min()
			.unwrap_or(self.start.saturating_add(Duration::from_secs(3600)))
	}

	fn write(&mut self, now: Instant, peers: &mut [Peer], audio: Mid, video: Mid) {
		while self.audio < AUDIO_FRAMES && self.audio_at() <= now {
			let time = MediaTime::new(960 * self.audio, Frequency::FORTY_EIGHT_KHZ);
			for peer in peers.iter_mut() {
				write(
					&mut peer.rtc,
					audio,
					Codec::Opus,
					now,
					time,
					vec![0xfc; self.opus.bytes],
				);
			}
			self.audio += 1;
			self.last = now;
		}
		while self.video < VIDEO_FRAMES && self.video_at() <= now {
			let time = MediaTime::new(3000 * self.video, Frequency::NINETY_KHZ);
			// One slice in Annex B, IDR or not, whose filler holds no start code.
			let (nal, len) = match self.video % KEYFRAME_INTERVAL {
				0 => (0x65, KEYFRAME_BYTES),
				_ => (0x41, VIDEO_BYTES),
			};
			let mut frame = vec![0, 0, 0, 1, nal];
			frame.resize(len, 0x42);
			for peer in peers.iter_mut() {
				write(&mut peer.rtc, video, Codec::H264, now, time, frame.clone());
			}
			self.video += 1;
			self.last = now;
		}
	}
}

fn write(rtc: &mut Rtc, mid: Mid, codec: Codec, now: Instant, time: MediaTime, data: Vec<u8>) {
	let writer = rtc.writer(mid).unwrap();
	let pt = writer
		.payload_params()
		.find(|params| params.spec().codec == codec)
		.unwrap()
		.pt();
	writer.write(pt, now.into_std(), time, data).unwrap();
}

/// The binary, killed on drop so a failed assertion leaves no process behind.
struct Shaper {
	child: Child,
	/// Held open so its verdict line can print.
	_stdout: BufReader<ChildStdout>,
}

impl Drop for Shaper {
	fn drop(&mut self) {
		// Already gone once `stop` waited on it.
		let _ = self.child.kill();
		let _ = self.child.wait();
	}
}

/// The binary in front of `target` on a delayed path whose rate limit queues each
/// keyframe until its queue overflows, both ways, and its address.
fn spawn(target: SocketAddr, report: &std::path::Path) -> (Shaper, SocketAddr) {
	let mut shaper =
		Command::new(std::env::var_os("CARGO_BIN_EXE_moq-shaper").expect("cargo sets CARGO_BIN_EXE_moq-shaper"))
			.env_remove("KIO_DENY_HOST_TIMERS")
			.env_remove("KIO_DENY_HOST_WALL")
			.args(["--listen", "127.0.0.1:0", "--target", &target.to_string()])
			.args(["--delay", "10ms", "--rate", "2000000", "--queue", "50ms", "--seed", "7"])
			.args(["--report", report.to_str().unwrap()])
			.stdout(Stdio::piped())
			.spawn()
			.unwrap();
	let mut stdout = BufReader::new(shaper.stdout.take().unwrap());
	let mut line = String::new();
	stdout.read_line(&mut line).unwrap();
	let addr = line.split_whitespace().nth(1).unwrap().parse().unwrap();
	(
		Shaper {
			child: shaper,
			_stdout: stdout,
		},
		addr,
	)
}

fn stop(shaper: &mut Shaper) -> std::process::ExitStatus {
	let status = Command::new("kill")
		.args(["-TERM", &shaper.child.id().to_string()])
		.status()
		.unwrap();
	assert!(status.success());
	shaper.child.wait().unwrap()
}

fn read_report(path: &std::path::Path) -> serde_json::Value {
	let written = std::fs::read(path).expect("no report at exit");
	std::fs::remove_file(path).unwrap();
	serde_json::from_slice(&written).unwrap()
}
