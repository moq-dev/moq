use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use kio::clock::Instant;
use moq_net::bandwidth::{Cap, Limit, Rate};
use str0m::media::{Direction, MediaKind};
use str0m::{Candidate, Event};
use tokio::net::UdpSocket;

use crate::{Server, ice, session, whip};

async fn peer(
	direction: Direction,
	before_loss: Option<Arc<AtomicU64>>,
	mixed: bool,
) -> (ice::Agent, str0m::media::Mid, String, str0m::change::SdpPendingOffer) {
	let udp = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
	let local = udp.local_addr().unwrap();
	let mut inbound = ice::reader(udp.clone());
	if let Some(bytes) = before_loss {
		// Hide exactly one primary from str0m. The next sequence number prompts a
		// real encrypted NACK, and only an RTX response can complete the frame.
		let (tx, rx) = tokio::sync::mpsc::channel(ice::INBOX);
		let mut network = std::mem::replace(&mut inbound.packets, rx);
		tokio::spawn(async move {
			let mut seen = 0;
			while let Some(packet) = network.recv().await {
				bytes.fetch_add(packet.data.len() as u64, Relaxed);
				if matches!(packet.data.as_slice(), [128..=191, pt, ..] if !(64..96).contains(&(pt & 127))) {
					seen += 1;
					if seen == 2 {
						continue;
					}
				}
				if tx.send(packet).await.is_err() {
					break;
				}
			}
		});
	}
	let socket = ice::Socket::new(udp, vec![local], inbound).unwrap();
	let mut codecs = vec![str0m::format::Codec::Vp8];
	if mixed {
		codecs.push(str0m::format::Codec::Opus);
	}
	let mut rtc = session::rtc_config_with_codecs(&codecs)
		.set_rtp_mode(direction == Direction::SendOnly)
		.enable_raw_packets(true)
		.build(Instant::now().into_std());
	rtc.add_local_candidate(Candidate::host(local, "udp").unwrap());
	let mut api = rtc.sdp_api();
	let mid = api.add_media(MediaKind::Video, direction, None, None, None);
	if mixed {
		api.add_media(MediaKind::Audio, direction, None, None, None);
	}
	let (offer, pending) = api.apply().unwrap();
	(
		ice::Agent::with_raw_packets(rtc, socket, true).unwrap(),
		mid,
		offer.to_sdp_string(),
		pending,
	)
}

// These tests run on a single-thread runtime so the scoped subscriber also
// observes the spawned server session.
async fn check_logs(buffer: &'static std::sync::Mutex<Vec<u8>>, uncapped: bool, test: impl Future<Output = ()>) {
	let dispatch =
		tracing_test::internal::get_subscriber(tracing_test::internal::MockWriter::new(buffer), "str0m=debug");
	let _guard = tracing::dispatcher::set_default(&dispatch);
	tracing::debug!(target: "str0m", "capture enabled");
	test.await;
	let logs = buffer.lock().unwrap();
	let logs = std::str::from_utf8(&logs).unwrap();
	assert!(logs.contains("capture enabled"));
	assert!(!logs.contains("RawPacket(Rtp"));
	assert_eq!(logs.contains("ICE remote address:"), uncapped);
}

#[tokio::test]
async fn unfinished_whip_packets_spend_credit() {
	static LOGS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
	check_logs(&LOGS, false, send_unfinished_packet(true)).await;
}

async fn send_unfinished_packet(capped: bool) {
	kio::clock::host_time();
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let origin = moq_tokio::origin::spawn();
	let (mut peer, mid, offer, pending) = peer(Direction::SendOnly, None, false).await;
	let mut request = whip::Request::new(&origin, moq_net::Path::from_static("live"), &offer);
	let cap = Cap::new(Rate::from_kbps(1));
	request.rate = capped.then(|| Limit::new(cap));
	request.ingest.linger = Duration::ZERO;
	let response = whip::accept(&server, request).await.unwrap();
	let answer = str0m::change::SdpAnswer::from_sdp_string(&response.answer).unwrap();
	peer.rtc_mut().sdp_api().accept_answer(pending, answer).unwrap();
	let mut session = tokio::spawn(response.run());
	while !matches!(peer.next().await.unwrap(), Event::Connected) {}
	let pt = peer.rtc().codec_config().params()[0].pt();
	// No marker and no first partition. No frame can be charged at depacketization.
	peer.rtc_mut()
		.direct_api()
		.stream_tx_by_mid(mid, None)
		.unwrap()
		.write_rtp(str0m::rtp::RtpWrite::new(
			pt,
			42.into(),
			0,
			Instant::now().into_std(),
			vec![0; 1000],
		));
	peer.close();
	let result = loop {
		tokio::select! {
			result = &mut session => break result.unwrap(),
			event = peer.next() => if event.is_err() { break session.await.unwrap(); }
		}
	};
	if !capped {
		result.unwrap();
		return;
	}
	assert!(
		matches!(result, Err(crate::Error::RateLimited { cap: rate }) if rate == cap.rate),
		"{result:?}"
	);
}

#[tokio::test]
async fn whep_interleaves_audio_while_pacing_an_oversized_frame() {
	static LOGS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
	check_logs(&LOGS, false, view_frame(true, false, Duration::from_millis(20))).await;
}

#[tokio::test]
async fn whep_repairs_a_lost_packet_with_credit() {
	static LOGS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
	check_logs(&LOGS, false, view_frame(true, true, Duration::from_secs(1))).await;
}

#[tokio::test]
async fn uncapped_whip_keeps_debug_events() {
	static LOGS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
	check_logs(&LOGS, true, send_unfinished_packet(false)).await;
}

#[tokio::test]
async fn uncapped_whep_keeps_debug_events() {
	static LOGS: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
	check_logs(&LOGS, true, view_frame(false, false, Duration::from_secs(1))).await;
}

async fn view_frame(capped: bool, lose_second: bool, burst: Duration) {
	use crate::codec::Bridge;
	kio::clock::host_time();
	let server = Server::bind("127.0.0.1:0".parse().unwrap(), Default::default())
		.await
		.unwrap();
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("live", Default::default()).unwrap();
	let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
	let mixed = capped && !lose_second;
	let mut opus =
		mixed.then(|| crate::codec::opus::Bridge::new(route.broadcast().clone(), catalog.clone(), 48000, 2).unwrap());
	let mut vp8 = crate::codec::vp8::Bridge::new(route.broadcast().clone(), catalog).unwrap();
	let mut payload = vec![0; 20_000];
	payload[..10].copy_from_slice(&[0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]);
	vp8.push(crate::codec::Frame {
		timestamp_us: 0,
		payload: payload.clone().into(),
	})
	.unwrap();
	let before_loss = lose_second.then(|| Arc::new(AtomicU64::default()));
	let (mut peer, _, offer, pending) = peer(Direction::RecvOnly, before_loss.clone(), mixed).await;
	let registry = moq_net::stats::Registry::new(moq_net::stats::Config::new());
	let stats = registry
		.tier(Default::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
	let subscriber = origin.consume().with_stats(stats);
	let frames = || {
		registry
			.snapshot()
			.traffic()
			.into_iter()
			.map(|(_, _, t)| t.frames)
			.sum::<u64>()
	};
	let mut request = crate::whep::Request::new(&subscriber, moq_net::Path::from_static("live"), &offer);
	let cap = Cap::new(Rate::from_kbps(800)).with_burst(burst);
	request.rate = capped.then(|| Limit::new(cap));
	let response = crate::whep::accept(&server, request).await.unwrap();
	let answer = str0m::change::SdpAnswer::from_sdp_string(&response.answer).unwrap();
	peer.rtc_mut().sdp_api().accept_answer(pending, answer).unwrap();
	let before = frames();
	let start = Instant::now();
	let mut session = tokio::spawn(response.run());
	let codecs = peer.rtc().codec_config().params();
	let rtx = codecs.iter().find_map(|p| p.resend()).unwrap();
	let audio = codecs.iter().find(|p| p.spec().codec.is_audio()).map(|p| p.pt());
	let mut audio_received = 0;
	let mut offered = 0;
	let mut repair = false;
	let mut received = 0;
	kio::clock::timeout(Duration::from_secs(5), async {
		loop {
			let event = tokio::select! {
				event = peer.next() => event.unwrap(),
				result = &mut session => panic!("unexpected viewer end {result:?}"),
			};
			match event {
				Event::RawPacket(packet) => {
					if let str0m::rtp::RawPacket::RtpRx(header, data) = *packet {
						let is_rtx = header.payload_type == rtx;
						repair |= is_rtx;
						if received == 0 && mixed {
							assert_eq!(frames(), before, "partially sent frame already billed");
						}
						if Some(header.payload_type) == audio {
							audio_received += 1;
						} else if let Some(opus) = &mut opus
							&& offered < 3
						{
							// Publish only after video has started draining. A single
							// frame queue would hold every Opus packet past expiry.
							opus.push(crate::codec::Frame {
								timestamp_us: offered * 20_000,
								payload: bytes::Bytes::from_static(&[0xf8, 0xff, 0xfe]),
							})
							.unwrap();
							offered += 1;
						}
						received += data.len() - if is_rtx { 2 } else { 0 };
						assert!(
							received as u128 * 8_000_000_000
								<= u128::from(cap.rate.as_bps()) * (start.elapsed() + cap.burst).as_nanos()
						);
					}
				}
				Event::MediaData(data) if data.params.spec().codec.is_video() => {
					assert_eq!(data.data.as_ref(), &payload);
					assert!(received >= payload.len());
					assert_eq!(repair, lose_second);
					if mixed {
						assert_eq!(offered, 3);
					}
					assert_eq!(audio_received, offered);
					assert_eq!(frames(), before + 1 + offered);
					break;
				}
				_ => {}
			}
		}
	})
	.await
	.expect("oversized frame stalled");
	session.abort();
	if let Some(bytes) = before_loss {
		// Both the lost primary and its repair crossed the sender's socket.
		assert!(session.await.unwrap_err().is_cancelled());
		peer.drain_loopback(server.mux().socket().udp()).await;
		assert_eq!(registry.snapshot().sessions()[0].1.wire_tx, bytes.load(Relaxed));
	}
}
