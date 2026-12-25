//! Pulls under an [`Export::rate`], as a player sees them on the wire of the simulated network.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use kio::clock::sim;
use moq_net::bandwidth::{Cap, Limit, Rate};

use super::*;
use crate::srt::{Network, SRT_PAYLOAD, Socket};

const LATENCY: Duration = Duration::from_millis(100);
/// One video frame every 40 ms, a group of 25 a second.
const FRAME: Duration = Duration::from_millis(40);
pub(super) const GROUP: u64 = 25;
const SPS: &[u8] = &[0x67, 0x42, 0xc0, 0x1f, 0xde];
const PPS: &[u8] = &[0x68, 0xce, 0x3c, 0x80];

/// The slice of video frame `index`: its number, then filler that never forms a start code.
fn slice(index: u64, size: usize) -> Vec<u8> {
	let nal = if index.is_multiple_of(GROUP) { 0x65 } else { 0x41 };
	let mut slice = vec![nal, 0x80 | (index >> 7) as u8, 0x80 | index as u8];
	slice.resize(size, 0xab);
	slice
}

/// Publish `frames` of H.264 as `live` on `origin` in real time, each as large as `size` says, with
/// an AAC frame of 128 kb/s beside every one, then finish. A `mux_rate` has the export pad to it.
pub(super) async fn publish(origin: origin::Producer, frames: u64, size: impl Fn(u64) -> usize, mux_rate: Option<u64>) {
	use hang::catalog::{AAC, AudioConfig, Container, H264, PRIORITY, VideoConfig};
	use moq_mux::catalog::hang::Wire;
	use moq_mux::container::{Kind, Producer, ts};

	let route = origin.route("live", Default::default()).unwrap();
	let config =
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<ts::Ext>::default());
	let mut catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), config).unwrap();
	let track = |name, priority| {
		let info = hang::container::track_info(priority);
		route.broadcast().create_track(name, info).unwrap()
	};
	let mut video = Producer::new(track("video", PRIORITY.video), Wire::legacy(Kind::Video));
	let mut audio = Producer::new(track("audio", PRIORITY.audio), Wire::legacy(Kind::Audio));
	{
		let mut catalog = catalog.modify(None).unwrap();
		catalog.ext.mpegts.mux_rate = mux_rate;
		let mut config = VideoConfig::new(H264 {
			profile: 0x42,
			constraints: 0xc0,
			level: 0x1f,
			in_band: true,
		});
		config.container = Container::Legacy;
		catalog.video.renditions.insert("video".into(), config);
		let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = Container::Legacy;
		catalog.audio.renditions.insert("audio".into(), config);
	}

	let start = Instant::now();
	for index in 0..frames {
		kio::clock::sleep_until(start.saturating_add(FRAME * index as u32)).await;
		let timestamp = moq_net::Timestamp::from_micros(index * FRAME.as_micros() as u64).unwrap();
		let keyframe = index.is_multiple_of(GROUP);
		if keyframe && index > 0 {
			video.cut(None).unwrap();
		}
		let slice = slice(index, size(index));
		let nals: &[&[u8]] = if keyframe { &[SPS, PPS, &slice] } else { &[&slice] };
		let payload: Vec<u8> = nals.iter().flat_map(|nal| [&[0, 0, 0, 1], *nal].concat()).collect();
		video
			.write(Frame::new(timestamp, payload).with_keyframe(keyframe))
			.unwrap();
		audio
			.write(Frame::new(timestamp, vec![0x21; 340]).with_keyframe(true))
			.unwrap();
		audio.cut(None).unwrap();
	}
	let _finished = (video.finish().unwrap(), audio.finish().unwrap());
	catalog.finish().unwrap();
	kio::clock::sleep(Duration::from_secs(30)).await;
}

/// The whole and cut PES packets in a TS stream, checking that no PID skips a continuity counter.
#[derive(Default)]
struct Demux {
	counters: HashMap<u16, u8>,
	open: BTreeMap<u16, Vec<u8>>,
	/// The video frames that arrived whole, in order.
	video: Vec<u64>,
	audio: usize,
	/// The elementary stream bytes so far.
	media: u64,
	/// Every PCR, in 90 kHz ticks, and how many of them came with media.
	clock: Vec<u64>,
	clocked_media: usize,
}

impl Demux {
	fn push(&mut self, payload: &[u8], size: &impl Fn(u64) -> usize) {
		for packet in payload.as_chunks::<188>().0 {
			let pid = u16::from_be_bytes([packet[1] & 0x1f, packet[2]]);
			// The export's tables, and null packets.
			if pid <= 0x1000 || pid == 0x1fff {
				continue;
			}
			let counter = packet[3] & 0x0f;
			let media = packet[3] & 0x10 != 0;
			if packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x10 != 0 {
				let base = u32::from_be_bytes([packet[6], packet[7], packet[8], packet[9]]);
				self.clock.push(u64::from(base) << 1 | u64::from(packet[10] >> 7));
				self.clocked_media += usize::from(media);
			}
			if !media {
				// ISO 13818-1 2.4.3.3: the counter doesn't advance without a payload.
				if let Some(last) = self.counters.get(&pid) {
					assert_eq!(counter, *last, "PID {pid:#x} counts a packet without a payload");
				}
				continue;
			}
			if let Some(last) = self.counters.insert(pid, counter) {
				assert_eq!(counter, (last + 1) & 0x0f, "PID {pid:#x} shows a loss");
			}
			let field = if packet[3] & 0x20 != 0 {
				1 + usize::from(packet[4])
			} else {
				0
			};
			let mut payload = &packet[4 + field..];
			if packet[1] & 0x40 != 0 {
				self.close(pid, size);
				self.open.insert(pid, payload.to_vec());
				payload = &payload[9 + usize::from(payload[8])..];
			} else {
				self.open
					.get_mut(&pid)
					.expect("a unit in progress")
					.extend_from_slice(payload);
			}
			self.media += payload.len() as u64;
		}
	}

	/// End the unit in progress on `pid`, which must be whole.
	fn close(&mut self, pid: u16, size: &impl Fn(u64) -> usize) {
		let Some(unit) = self.open.remove(&pid) else { return };
		if unit[3] != 0xe0 {
			let len = usize::from(u16::from_be_bytes([unit[4], unit[5]]));
			assert_eq!(unit.len(), 6 + len, "an audio PES was cut");
			self.audio += 1;
			return;
		}
		let at = unit
			.windows(5)
			.position(|bytes| bytes == [0, 0, 1, 0x65, bytes[4]] || bytes == [0, 0, 1, 0x41, bytes[4]])
			.expect("a slice");
		let index = u64::from(unit[at + 4] & 0x7f) << 7 | u64::from(unit[at + 5] & 0x7f);
		assert!(
			unit[at + 3..] == slice(index, size(index)),
			"video frame {index} was cut"
		);
		self.video.push(index);
	}

	fn finish(&mut self, size: &impl Fn(u64) -> usize) {
		while let Some(&pid) = self.open.keys().next() {
			self.close(pid, size);
		}
	}

	/// The groups that arrived, each of which must be whole.
	fn groups(&self, frames: u64) -> Vec<u64> {
		let mut groups = Vec::new();
		let mut video = &self.video[..];
		while let Some(first) = video.first() {
			let group = first / GROUP;
			let whole: Vec<u64> = (group * GROUP..frames.min((group + 1) * GROUP)).collect();
			assert!(video.starts_with(&whole), "group {group} is not whole: {video:?}");
			video = &video[whole.len()..];
			groups.push(group);
		}
		groups
	}
}

/// The payload of every data packet a server sent, and when, retransmissions included.
type Sent = Arc<Mutex<Vec<(Instant, Bytes)>>>;

/// Relay a caller to `server` over `socket`, reporting every data packet the server sends lost as
/// soon as it arrives and keeping the caller's acknowledgements from it.
async fn lose_everything(socket: Socket, server: SocketAddr, sent: Sent) {
	let mut buffer = vec![0; 2048];
	let mut caller = None;
	// The server's SRT socket ID, which the caller addresses once connected.
	let mut id = None;
	while let Ok(Some((len, from, _))) = socket.recv_from(&mut buffer).await {
		let datagram = &buffer[..len];
		let kind = u16::from_be_bytes([datagram[0], datagram[1]]);
		if from != server {
			caller = Some(from);
			// An acknowledgement (2) or loss report (3).
			if matches!(kind, 0x8002 | 0x8003) {
				id = Some([datagram[12], datagram[13], datagram[14], datagram[15]]);
			} else {
				let _ = socket.send_to(datagram, server, None).await;
			}
			continue;
		}
		let _ = socket.send_to(datagram, caller.expect("a caller"), None).await;
		if kind & 0x8000 != 0 {
			continue;
		}
		let payload = Bytes::copy_from_slice(&datagram[16..]);
		sent.lock().unwrap().push((Instant::now(), payload));
		if let Some(id) = id {
			let mut report = vec![0x80, 3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
			report.extend_from_slice(&id);
			report.extend_from_slice(&datagram[..4]);
			let _ = socket.send_to(&report, server, None).await;
		}
	}
}

/// The elementary stream bytes in `payload`, whatever order it arrives in.
fn media(payload: &[u8]) -> u64 {
	let mut demux = Demux::default();
	for packet in payload.as_chunks::<188>().0 {
		// Each on its own, so repairs show no continuity errors.
		demux.counters.clear();
		let pid = u16::from_be_bytes([packet[1] & 0x1f, packet[2]]);
		demux.open.clear();
		demux.open.insert(pid, Vec::new());
		if packet[1] & 0x40 != 0 {
			demux.open.clear();
		}
		demux.push(packet, &|_| 0);
	}
	demux.media
}

/// `sent` never runs past `cap` plus its burst, counted from `start`.
fn within(cap: Cap, start: Instant, sent: &[(Instant, Bytes)]) -> u64 {
	let mut total = 0;
	for (at, payload) in sent {
		total += media(payload);
		let elapsed = at.saturating_duration_since(start) + cap.burst;
		let most = u128::from(cap.rate.as_bps()) * elapsed.as_nanos() / 8_000_000_000;
		assert!(
			u128::from(total) <= most,
			"{total} bytes after {elapsed:?} with the burst, past {most}"
		);
	}
	total
}

pub(super) fn host(network: &kuic::sim::udp::Network, last: u8) -> crate::sim::Host {
	crate::sim::Host {
		network: network.clone(),
		bind: (std::net::Ipv4Addr::new(10, 0, 0, last), 9000).into(),
	}
}

/// An SRT listener on the port of a QUIC listener at `addr` on `network`, which holds the port
/// while it lives.
async fn shared_port(network: &kuic::sim::udp::Network, addr: SocketAddr) -> (Server, moq_tokio::Listener) {
	let demux = moq_tokio::quic::demux::Demux::default();
	let mut config = moq_tokio::server::Config::default();
	config.listen.bind = Some(moq_tokio::listen::Bind::Addr(addr));
	config.listen.tls.generate = vec!["localhost".into()];
	config.demux = demux.clone();
	config.sim = Some(moq_tokio::quic::driver::sim::Network::from_udp(network.clone()).host(addr.ip()));
	let listener = config.init().unwrap().listen().await.unwrap();
	let config = Config {
		latency: LATENCY,
		..Config::default()
	};
	let server = Server::feed(demux.srt().unwrap(), config).unwrap();
	assert_eq!(server.local_addr(), addr);
	(server, listener)
}

/// Accept every play of `live` from `consumer`, the nth caller under the nth rate, whichever order
/// they arrive in: a caller names its own as its resource.
async fn serve(mut server: Server, consumer: origin::Consumer, rates: Vec<Option<Limit>>) {
	let mut plays = futures::stream::FuturesUnordered::new();
	loop {
		tokio::select! {
			request = server.accept() => {
				let Some(Request::Play(play)) = request else { panic!("expected a play") };
				let rate = rates[play.resource().parse::<usize>().unwrap()].clone();
				let consumer = consumer.clone();
				plays.push(async move {
					let mut export = Export::new(&consumer, moq_net::Path::from_static("live"));
					export.rate = rate;
					play.accept(export).await
				});
			}
			Some(played) = plays.next() => played.unwrap(),
		}
	}
}

/// What a player received: each payload with its origin time, and when its connection opened.
struct Played {
	start: Instant,
	received: Vec<(Instant, Bytes)>,
}

/// Play `resource` from `server` to the end.
async fn play(network: &Network, server: SocketAddr, resource: usize) -> Played {
	let dial = kodecs_srt::Dial {
		remote: server,
		local: None,
		stream_id: Some(format!("#!::r={resource},m=request").parse().unwrap()),
		encryption: None,
	};
	let mut player = crate::srt::call(network, dial, options(LATENCY).unwrap())
		.await
		.unwrap();
	let start = Instant::now();
	let mut received = Vec::new();
	while let Some(payload) = player.recv().await {
		received.push(payload);
	}
	Played { start, received }
}

/// Play `frames` of video on the simulated network, muxed at `mux_rate` and under `rate` if any.
fn simulate(
	frames: u64,
	size: impl Fn(u64) -> usize + Clone + 'static,
	mux_rate: Option<u64>,
	rate: Option<Limit>,
) -> Played {
	sim::run_seeded(1, async move {
		let network = kuic::sim::udp::Network::new(1);
		let (origin, driver) = origin::Producer::new(origin::Config::default());
		drop(sim::spawn(moq_net::clock::run(driver)));
		let listening = host(&network, 1);
		let addr = listening.bind;
		let config = Config {
			latency: LATENCY,
			sim: Some(listening),
		};
		let server = Server::bind(addr, config).await.unwrap();
		let consumer = origin.consume();
		let player = Network::Sim(host(&network, 2));
		tokio::select! {
			() = serve(server, consumer, vec![rate]) => unreachable!(),
			() = publish(origin, frames, size, mux_rate) => panic!("the player never ended"),
			played = play(&player, addr, 0) => played,
		}
	})
}

/// The audio frames of `frames` a player waiting for the broadcast hears: each is its own group,
/// and the play joins at the second, whose arrival shows the broadcast is live.
fn heard(frames: u64) -> u64 {
	frames - 1
}

/// Payloads whole and in order, as [`Demux`] checks.
fn demux(played: &Played, size: impl Fn(u64) -> usize) -> Demux {
	let mut demux = Demux::default();
	for (_, payload) in &played.received {
		demux.push(payload, &size);
	}
	demux.finish(&size);
	demux
}

/// A pull at twice its cap stays under the cap plus its burst, by skipping whole groups. Every
/// group that starts arrives whole, the first frame of the first being larger than the burst, and
/// audio and the clock play on throughout, though a constant multiplex rate puts the clock on the
/// video's own packets.
#[test]
fn a_capped_pull_skips_whole_groups() {
	const FRAMES: u64 = 10 * GROUP;
	// A 60 kB frame, then 2 Mb/s.
	let size = |index| if index == 0 { 60_000 } else { 10_000 };
	let cap = Cap::new(Rate::from_mbps(1)).with_burst(Duration::from_millis(200));
	assert!(size(0) as u64 * 8 > cap.rate.as_bps() / 5);
	for mux_rate in [None, Some(4_000_000)] {
		let played = simulate(FRAMES, size, mux_rate, Some(Limit::new(cap)));
		// The receiver's own copy of the send times.
		within(cap, played.start, &played.received);

		let demux = demux(&played, size);
		let groups = demux.groups(FRAMES);
		assert_eq!(groups[0], 0, "the frame larger than the burst never arrived");
		assert!((3..8).contains(&groups.len()), "{groups:?}");
		assert_eq!(demux.audio as u64, heard(FRAMES), "audio went missing");
		let uncapped = self::demux(&simulate(FRAMES, size, mux_rate, None), size);
		if mux_rate.is_none() {
			assert_eq!(demux.clock, uncapped.clock, "a PCR went missing at {mux_rate:?}");
		} else {
			assert_eq!(
				demux.clock.len(),
				uncapped.clock.len(),
				"a PCR went missing at {mux_rate:?}"
			);
			assert!(demux.clock.last().unwrap().abs_diff(*uncapped.clock.last().unwrap()) <= 3_000);
		}
		assert_eq!(
			uncapped.clocked_media > 0,
			mux_rate.is_some(),
			"the clock rides elsewhere"
		);
	}
}

/// A cap above the media changes nothing: the same bytes at the same times as with none.
#[test]
fn a_pull_under_its_cap_is_unchanged() {
	const FRAMES: u64 = 3 * GROUP;
	let size = |index: u64| if index.is_multiple_of(GROUP) { 40_000 } else { 6_000 };
	let play = |mux_rate, rate| {
		let played = simulate(FRAMES, size, mux_rate, rate);
		let start = played.start;
		let relative = played.received.into_iter();
		relative
			.map(|(at, payload)| (at.saturating_duration_since(start), payload))
			.collect::<Vec<_>>()
	};
	for mux_rate in [None, Some(3_000_000)] {
		let uncapped = play(mux_rate, None);
		assert!(uncapped.len() > 200);
		if mux_rate.is_some() {
			assert!(
				uncapped
					.iter()
					.flat_map(|(_, payload)| payload.as_chunks::<188>().0)
					.any(|packet| { u16::from_be_bytes([packet[1] & 0x1f, packet[2]]) == 0x1fff })
			);
		}
		for rate in [Limit::default(), Limit::new(Cap::new(Rate::from_mbps(4)))] {
			assert!(
				play(mux_rate, Some(rate.clone())) == uncapped,
				"{rate:?} changed the output"
			);
		}
	}
}

/// Two players that each report every packet lost, for as long as ten bursts, pull no more than
/// their own cap plus its burst, retransmissions included.
#[test]
fn a_player_reporting_everything_lost_stays_under_its_cap() {
	const FRAMES: u64 = 10 * GROUP;
	let caps = [500, 3_000].map(|kbps| Cap::new(Rate::from_kbps(kbps)));
	let sent: [Sent; 2] = Default::default();
	let logs = sent.clone();
	let start = sim::run_seeded(1, async move {
		let network = kuic::sim::udp::Network::new(1);
		let (origin, driver) = origin::Producer::new(origin::Config::default());
		drop(sim::spawn(moq_net::clock::run(driver)));
		let listening = host(&network, 1);
		let addr = listening.bind;
		let config = Config {
			latency: LATENCY,
			sim: Some(listening),
		};
		let server = Server::bind(addr, config).await.unwrap();
		let start = Instant::now();
		for (i, sent) in logs.into_iter().enumerate() {
			let relay = host(&network, 10 + i as u8);
			let relayed = relay.bind;
			let socket = Network::Sim(relay.clone()).bind(relayed).await.unwrap();
			drop(sim::spawn(lose_everything(socket, addr, sent)));
			let player = Network::Sim(host(&network, 20 + i as u8));
			drop(sim::spawn(async move { play(&player, relayed, i).await }));
		}
		let rates = caps.map(|cap| Some(Limit::new(cap))).to_vec();
		let consumer = origin.consume();
		tokio::select! {
			() = serve(server, consumer, rates) => unreachable!(),
			() = publish(origin, FRAMES, |_| 5_000, None) => panic!("published for good"),
			() = kio::clock::sleep(FRAME * FRAMES as u32) => {}
		}
		start
	});
	for (cap, sent) in caps.into_iter().zip(sent) {
		let sent = sent.lock().unwrap();
		let total = within(cap, start, &sent);
		let mut seen = std::collections::HashSet::new();
		let repairs = sent.iter().filter(|(_, payload)| !seen.insert(payload.clone())).count();
		assert!(repairs > 100, "only {repairs} retransmissions");
		// The losses would have it send without end, so what it sent is near the cap.
		let whole = cap.rate.as_bps() / 8 * 10;
		assert!(total > whole / 2, "{total} of {whole} bytes");
	}
}

/// On the port shared with QUIC, a player reporting everything lost stays under its cap while
/// another on the same socket gets the whole broadcast as it airs.
#[test]
fn a_capped_pull_on_the_quic_port_delays_no_other() {
	const FRAMES: u64 = 2 * GROUP;
	let size = |_| 8_000;
	let cap = Cap::new(Rate::from_kbps(200)).with_burst(Duration::from_millis(200));
	let sent = Sent::default();
	let log = sent.clone();
	let (start, played) = sim::run_seeded(1, async move {
		let network = kuic::sim::udp::Network::new(1);
		let (origin, driver) = origin::Producer::new(origin::Config::default());
		drop(sim::spawn(moq_net::clock::run(driver)));
		let quic = host(&network, 1).bind;
		let (server, _listener) = shared_port(&network, quic).await;
		let start = Instant::now();
		let relay = host(&network, 10);
		let relayed = relay.bind;
		let socket = Network::Sim(relay).bind(relayed).await.unwrap();
		let consumer = origin.consume();
		let players = [20, 21].map(|last| Network::Sim(host(&network, last)));
		let capped = play(&players[0], relayed, 0);
		let free = play(&players[1], quic, 1);
		let played = tokio::select! {
			() = serve(server, consumer, vec![Some(Limit::new(cap)), None]) => unreachable!(),
			() = lose_everything(socket, quic, log) => panic!("the relay failed"),
			() = publish(origin, FRAMES, size, None) => panic!("published for good"),
			// It has eight seconds of its first group to pace, long after the other has everything.
			_ = capped => panic!("the capped pull kept up"),
			played = free => played,
		};
		(start, played)
	});
	let sent = sent.lock().unwrap();
	assert!(within(cap, start, &sent) > 0);
	assert!(
		sent.iter()
			.all(|(_, payload)| payload.len() <= crate::srt::SHARED_PAYLOAD)
	);
	let demux = demux(&played, size);
	assert_eq!(demux.groups(FRAMES), [0, 1]);
	assert_eq!(demux.audio as u64, heard(FRAMES));
}

/// A capped passthrough multiplex stays under its cap, whole TS packets counted, and what goes
/// out goes out verbatim.
#[tokio::test(start_paused = true)]
async fn a_capped_passthrough_drops_packets_and_rewrites_none() {
	const CLIP: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/bbb5s_cbr.ts");
	let (origin, driver) = origin::Producer::new(origin::Config::default());
	tokio::spawn(moq_net::clock::run(driver));
	let mut publisher =
		crate::ts::Publisher::new(&origin, "live", Default::default(), ImportMode::Passthrough).unwrap();
	let import = async move {
		// This 400 kbit/s capture carries 25 TS packets per 94 ms.
		for chunk in CLIP.chunks(25 * 188) {
			publisher.feed(Bytes::from_static(chunk), None).unwrap();
			kio::clock::sleep(Duration::from_millis(94)).await;
		}
		let _finished = publisher.finish(Duration::from_secs(30)).unwrap();
		std::future::pending::<()>().await
	};
	let consumer = origin.consume();
	let cap = Cap::new(Rate::from_kbps(200)).with_burst(Duration::from_millis(500));
	let mut export = Export::new(&consumer, moq_net::Path::from_static("live"));
	export.passthrough = true;
	export.rate = Some(Limit::new(cap));
	let (tx, mut rx) = tokio::sync::mpsc::channel(1);
	let start = Instant::now();
	let export = forward(
		export,
		Join::Live,
		LATENCY,
		SRT_PAYLOAD,
		Credit::default(),
		tx,
		std::future::pending(),
	);
	let receive = async {
		let mut received = Vec::new();
		while let Some((_, payload)) = rx.recv().await {
			received.extend_from_slice(&payload);
			let most = cap.rate.as_bps() as f64 / 8.0 * (start.elapsed() + cap.burst).as_secs_f64();
			assert!(received.len() as f64 <= most, "{} bytes past {most}", received.len());
		}
		received
	};
	let received = tokio::select! {
		() = import => unreachable!(),
		(result, received) = async { tokio::join!(export, receive) } => {
			result.unwrap();
			received
		}
	};
	assert!(received.len() > CLIP.len() / 5, "only {} bytes", received.len());
	assert!(received.len() < CLIP.len() * 9 / 10, "nothing was skipped");
	// A subsequence of the packets that went in.
	let mut source = CLIP.as_chunks::<188>().0.iter();
	for packet in received.as_chunks::<188>().0 {
		assert!(source.any(|sent| sent == packet), "a packet was rewritten or reordered");
	}
}
