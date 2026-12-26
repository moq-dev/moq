use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kio::clock::{self, Instant};
use kuic::sim::udp;
use moq_net::bandwidth::{Cap, Limit, Rate};
use str0m::Event;
use str0m::media::{Direction, MediaKind};

use crate::peer::{self, LATENCY, Net, Offer};
use crate::{ice, session, whep, whip};

/// A peer's end of a network that loses its second primary media packet. The next sequence
/// number prompts a real encrypted NACK, and only an RTX response can complete the frame.
struct Lossy {
	udp: Arc<udp::Socket>,
	primaries: AtomicUsize,
	/// The bytes that reached the peer, and those lost on the way.
	bytes: AtomicU64,
}

impl ice::Receive for Lossy {
	async fn receive(&self, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
		loop {
			let (len, from) = self.udp.receive(buf).await?;
			self.bytes.fetch_add(len as u64, Relaxed);
			let primary = matches!(buf[..len], [128..=191, pt, ..] if !(64..96).contains(&(pt & 127)));
			if !primary || self.primaries.fetch_add(1, Relaxed) != 1 {
				return Ok((len, from));
			}
		}
	}
}

/// Run `test` and check what str0m logged of its raw events: nothing of a packet's payload, and
/// the other events only in an `uncapped` session. The simulator runs every task on this
/// thread, so the scoped subscriber also observes the server's session.
async fn check_logs(uncapped: bool, test: impl Future<Output = ()>) {
	let buffer: &'static Mutex<Vec<u8>> = Box::leak(Default::default());
	let dispatch =
		tracing_test::internal::get_subscriber(tracing_test::internal::MockWriter::new(buffer), "str0m=debug");
	// With only one dispatcher registered, a callsite the peer's silenced poll reaches first stays off
	// for the session's too.
	let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
	let _guard = tracing::dispatcher::set_default(&dispatch);
	tracing::debug!(target: "str0m", "capture enabled");
	test.await;
	let logs = buffer.lock().unwrap();
	let logs = std::str::from_utf8(&logs).unwrap();
	assert!(logs.contains("capture enabled"));
	assert!(!logs.contains("RawPacket(Rtp"));
	assert_eq!(logs.contains("ICE nominated send from:"), uncapped);
}

/// A publisher's packet spends its session's credit as it arrives, though its frame never
/// completes. An uncapped session charges nothing and keeps str0m's debug events.
#[kio::test]
async fn unfinished_whip_packets_spend_credit() {
	for cap in [Some(Cap::new(Rate::from_kbps(1))), None] {
		check_logs(cap.is_none(), send_unfinished_packet(cap)).await;
	}
}

async fn send_unfinished_packet(cap: Option<Cap>) {
	let net = Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let config = session::rtc_config_with_codecs(&[str0m::format::Codec::Vp8]).set_rtp_mode(true);
	let (offer, sdp) = Offer::new(config, net.socket(), &[(MediaKind::Video, Direction::SendOnly)]);
	let (mid, sdp) = (offer.mids[0], sdp.to_sdp_string());
	let mut request = whip::Request::new(&origin, moq_net::Path::from_static("live"), &sdp);
	request.rate = cap.map(Limit::new);
	request.ingest.linger = Duration::ZERO;
	let response = whip::accept(&net.server, request).await.unwrap();
	let mut peer = offer.answered(&response);
	let mut session = clock::sim::spawn(response.run());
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
	match cap {
		Some(cap) => assert!(
			matches!(result, Err(crate::Error::RateLimited { cap: rate }) if rate == cap.rate),
			"{result:?}"
		),
		None => result.unwrap(),
	}
}

/// What a viewer's session has to cope with.
#[derive(Clone, Copy, PartialEq)]
enum View {
	Uncapped,
	/// A frame far larger than the burst, which audio has to overtake.
	Audio,
	/// A lost packet, whose repair needs credit too.
	Loss,
}

#[kio::test]
async fn whep_interleaves_audio_while_pacing_an_oversized_frame() {
	check_logs(false, view_frame(View::Audio)).await;
}

#[kio::test]
async fn whep_repairs_a_lost_packet_with_credit() {
	check_logs(false, view_frame(View::Loss)).await;
}

#[kio::test]
async fn uncapped_whep_keeps_debug_events() {
	check_logs(true, view_frame(View::Uncapped)).await;
}

async fn view_frame(view: View) {
	use crate::codec::Bridge;
	let mixed = view == View::Audio;
	let burst = if mixed {
		Duration::from_millis(20)
	} else {
		Duration::from_secs(1)
	};
	let net = Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("live", Default::default()).unwrap();
	let catalog = moq_mux::catalog::Producer::new(&mut route.broadcast().clone(), Default::default()).unwrap();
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

	let udp = Arc::new(net.bind());
	let lossy = Arc::new(Lossy {
		udp: udp.clone(),
		primaries: AtomicUsize::new(if view == View::Loss { 0 } else { 2 }),
		bytes: AtomicU64::default(),
	});
	let mut codecs = vec![str0m::format::Codec::Vp8];
	let mut media = vec![(MediaKind::Video, Direction::RecvOnly)];
	if mixed {
		codecs.push(str0m::format::Codec::Opus);
		media.push((MediaKind::Audio, Direction::RecvOnly));
	}
	let config = session::rtc_config_with_codecs(&codecs);
	let (offer, sdp) = Offer::new(config, peer::socket(&udp, lossy.clone()), &media);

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
	let sdp = sdp.to_sdp_string();
	let mut request = whep::Request::new(&subscriber, moq_net::Path::from_static("live"), &sdp);
	let cap = Cap::new(Rate::from_kbps(800)).with_burst(burst);
	request.rate = (view != View::Uncapped).then(|| Limit::new(cap));
	let response = whep::accept(&net.server, request).await.unwrap();
	let mut peer = offer.answered(&response);
	let before = frames();
	let start = Instant::now();
	let mut session = clock::sim::spawn(response.run());
	let codecs = peer.rtc().codec_config().params();
	let rtx = codecs.iter().find_map(|p| p.resend()).unwrap();
	let audio = codecs.iter().find(|p| p.spec().codec.is_audio()).map(|p| p.pt());
	let mut audio_received = 0;
	let mut offered = 0;
	let mut repair = false;
	let mut received = 0;
	clock::timeout(Duration::from_secs(5), async {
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
						if view != View::Uncapped {
							assert!(
								received as u128 * 8_000_000_000
									<= u128::from(cap.rate.as_bps()) * (start.elapsed() + cap.burst).as_nanos()
							);
						}
					}
				}
				Event::MediaData(data) if data.params.spec().codec.is_video() => {
					assert_eq!(data.data.as_ref(), &payload);
					assert!(received >= payload.len());
					assert_eq!(repair, view == View::Loss);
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
	assert!(session.await.unwrap_err().is_cancelled());
	// Both a lost primary and its repair crossed the sender's socket.
	clock::sleep(LATENCY * 2).await;
	assert_eq!(registry.snapshot().sessions()[0].1.wire_tx, lossy.bytes.load(Relaxed));
}
