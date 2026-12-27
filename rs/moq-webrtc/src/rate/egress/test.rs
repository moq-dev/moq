use std::time::Duration;

use moq_net::bandwidth::{Cap, Rate};

use super::*;

async fn sender() -> Sender {
	let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
	Sender::new(std::sync::Arc::new(udp).into(), None)
}

#[tokio::test]
#[tracing_test::traced_test]
async fn throttles_paced_send_failures() {
	let socket = sender().await;
	let clock = kio::clock::Deadlines::new(Instant::ZERO);
	let _entered = clock.enter();
	let mut viewer = Egress::new(Limit::new(None), Instant::now());
	// The IPv4 socket cannot send to an IPv6 destination.
	for i in 0..10 {
		if i == 9 {
			clock.advance(Instant::ZERO.saturating_add(Duration::from_secs(60)));
		}
		viewer.video.push_back(Packet {
			data: vec![0],
			dst: "[::1]:1".parse().unwrap(),
			ip: None,
			bytes: 1,
			charge: None,
		});
		viewer.flush(&socket).await.unwrap();
	}
	assert!(!viewer.pending());
	logs_assert(|lines| {
		let warnings: Vec<_> = lines.iter().filter(|line| line.contains("send failed")).collect();
		assert_eq!(warnings.len(), 2);
		assert!(warnings[0].contains("failures=1 suppressed=0"));
		assert!(warnings[1].contains("failures=10 suppressed=8"));
		Ok(())
	});
}

#[test]
fn dropped_groups_stay_dropped_until_the_next_boundary() {
	let limit = Limit::new(Cap::new(Rate::from_kbps(8)));
	let mut viewer = Egress::new(limit.clone(), Instant::ZERO);
	let video = "v".into();
	let now = Instant::ZERO;
	assert!(viewer.admit(video, true, 50_000, now));
	viewer.meter.charge(1000, now).unwrap();
	assert!(viewer.admit(video, false, 500, now));
	assert!(!viewer.admit(video, true, 500, now));
	let later = now.saturating_add(Duration::from_secs(1));
	assert!(!viewer.admit(video, false, 100, later));
	assert!(viewer.admit(video, true, 500, later));
	limit.set(Cap::new(Rate::ZERO));
	assert!(!viewer.admit(video, true, 500, later));
	limit.set(None);
	assert!(!viewer.admit(video, false, 500, later));
	assert!(viewer.admit(video, true, 500, later));
}

#[test]
fn every_packet_nacked_spends_only_its_viewers_credit() {
	let rates = [8, 16];
	let mut viewers = rates.map(|kbps| Egress::new(Limit::new(Cap::new(Rate::from_kbps(kbps))), Instant::ZERO));
	let start = Instant::ZERO;
	let mut sent = [0_u64; 2];
	let mut repairs = [0; 2];
	let mut refused = [0; 2];
	// A 100-byte primary every 100 ms consumes all the slower viewer's
	// sustained rate. Both viewers ask for each packet again immediately.
	for tick in 0..100 {
		let at = start.saturating_add(Duration::from_millis(100 * tick));
		for (i, viewer) in viewers.iter_mut().enumerate() {
			viewer.meter.charge(100, at).unwrap();
			sent[i] += 100;
			if viewer.repair(100, at, || Poll::Ready(Ok(()))) {
				repairs[i] += 1;
				sent[i] += 100;
			} else {
				refused[i] += 1;
			}
			assert!(sent[i] * 8 <= rates[i] * (1000 + 100 * tick));
		}
	}
	assert_eq!(repairs, [9, 100]);
	assert_eq!(refused, [91, 0]);
}

fn audio(now: Instant, bytes: usize) -> WriteRequest {
	WriteRequest {
		mid: "audio".into(),
		group: Group::Audio {
			expires: now.saturating_add(Duration::from_millis(100)),
		},
		pt: 111.into(),
		time: str0m::media::MediaTime::from_millis(0),
		payload: vec![1; bytes].into(),
		charge: (Bill::default(), bytes as u64),
	}
}

#[test]
fn depleted_video_credit_delays_audio_before_packetization() {
	let now = Instant::ZERO;
	let mut viewer = Egress::new(Limit::new(Cap::new(Rate::from_kbps(8))), now);
	viewer.meter.charge(1000, now).unwrap();
	viewer.offer_audio(audio(now, 80), now);
	assert!(viewer.take_ready_audio(now).is_none());
	let due = now.saturating_add(Duration::from_millis(80));
	assert!(!viewer.repair(1, due, || Poll::Ready(Ok(()))));
	assert!(viewer.take_ready_audio(due).is_some());
}

#[tokio::test(start_paused = true)]
async fn idle_viewer_earns_credit_after_unpause() {
	let socket = sender().await;
	let limit = Limit::new(Cap::new(Rate::ZERO));
	let mut viewer = Egress::new(limit.clone(), Instant::now());
	limit.set(Cap::new(Rate::from_kbps(8)));
	viewer.flush(&socket).await.unwrap();
	tokio::time::advance(Duration::from_secs(1)).await;
	assert!(viewer.admit("v".into(), true, 1000, Instant::now()));
}

#[tokio::test(start_paused = true)]
async fn only_sent_frames_are_billed() {
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("live", Default::default()).unwrap();
	let _track = route
		.broadcast()
		.create_track(
			"audio",
			moq_net::track::Info::default().with_timescale(moq_net::Timescale::MILLI),
		)
		.unwrap();
	let stats = moq_net::stats::Registry::new(Default::default());
	let session = stats
		.tier(Default::default())
		.session(moq_net::stats::SessionInfo::new(moq_net::Path::from_static("viewer")));
	let consumer = origin.consume().with_stats(session);
	let broadcast = consumer.request("live", None).await.unwrap();
	let bill = broadcast.track("audio").unwrap().subscribe(None).await.unwrap().bill();
	let billed = || {
		stats
			.snapshot()
			.traffic()
			.into_iter()
			.map(|(_, _, t)| t.bytes)
			.sum::<u64>()
	};
	let socket = sender().await;
	socket.udp().writable().await.unwrap();
	let now = Instant::now();
	let limit = Limit::new(Cap::new(Rate::from_kbps(8)));
	let mut viewer = Egress::new(limit.clone(), now);
	let packet = |dst| Packet {
		data: vec![1],
		dst,
		ip: None,
		charge: None,
		bytes: 1,
	};
	let local = socket.udp().local_addr().unwrap();

	// Credit was available at packetization, but expiry or a pause won before UDP.
	for pause in [false, true] {
		let now = Instant::now();
		let mut request = audio(now, 1);
		request.charge = (bill.clone(), 1);
		viewer.offer_audio(request, now);
		let request = viewer.take_ready_audio(now).unwrap();
		let AudioLane::Queued { packets, .. } = &mut viewer.audio else {
			unreachable!()
		};
		packets.push_back(packet(local));
		viewer.packetized(request.group, Some(request.charge));
		if pause {
			limit.set(Cap::new(Rate::ZERO));
		} else {
			tokio::time::advance(Duration::from_millis(100)).await;
		}
		viewer.flush(&socket).await.unwrap();
		assert!(!viewer.pending());
		assert_eq!(billed(), 0);
	}
	limit.set(None);
	// A v4 socket cannot send to a v6 destination. The following frame still flows.
	for dst in ["[::1]:1".parse().unwrap(), local] {
		viewer.video.push_back(packet(dst));
		if dst != local {
			viewer.video.push_back(packet(local));
		}
		viewer.packetized(Group::Video { start: true }, Some((bill.clone(), 1)));
		while viewer.pending() {
			viewer.flush(&socket).await.unwrap();
		}
		assert_eq!(billed(), u64::from(dst == local));
	}
	assert_eq!(socket.udp().recv(&mut [0]).await.unwrap(), 1);
}

#[test]
fn repair_spends_only_credit_beyond_the_head() {
	let now = Instant::ZERO;
	let limit = Limit::new(Cap::new(Rate::from_kbps(8)));
	let mut viewer = Egress::new(limit.clone(), now);
	viewer.video.push_back(Packet {
		data: vec![],
		dst: "127.0.0.1:1".parse().unwrap(),
		ip: None,
		charge: None,
		bytes: 600,
	});
	assert!(!viewer.repair(401, now, || Poll::Ready(Ok(()))));
	assert!(!viewer.repair(400, now, || Poll::Pending));
	assert!(viewer.repair(400, now, || Poll::Ready(Ok(()))));
	assert!(!viewer.repair(1, now, || Poll::Ready(Ok(()))));
	viewer.meter.charge(600, now).unwrap();
	limit.set(None);
	assert!(viewer.repair(1000, now, || Poll::Ready(Ok(()))));
}

#[test]
fn paused_audio_is_skipped_before_packetization() {
	let mut viewer = Egress::new(Limit::new(Cap::new(Rate::ZERO)), Instant::ZERO);
	viewer.offer_audio(audio(Instant::ZERO, 100), Instant::ZERO);
	assert!(!viewer.pending());
}

#[tokio::test(start_paused = true)]
async fn underfunded_audio_expires_and_stale_writes_are_skipped() {
	let socket = sender().await;
	let now = Instant::now();
	let limit = Limit::new(Cap::new(Rate::from_kbps(8)));
	let mut viewer = Egress::new(limit.clone(), now);
	viewer.meter.charge(1000, now).unwrap();
	let expires = now.saturating_add(Duration::from_millis(100));
	viewer.offer_audio(audio(now, 200), now);
	viewer.flush(&socket).await.unwrap();
	assert_eq!(Instant::now(), expires);
	assert!(!viewer.pending());
	assert_eq!(viewer.meter.pacer().unwrap().available(expires), 100);
	limit.set(None);
	viewer.offer_audio(audio(now, 200), expires);
	assert!(!viewer.pending());
}

#[test]
fn rtp_padding_and_repair_headers_are_not_media() {
	assert_eq!(payload_size(&[42, 0, 2], true, false), Ok(1));
	assert_eq!(payload_size(&[0, 42, 1, 2, 1], true, true), Ok(2));
	assert_eq!(payload_size(&[0, 2], true, true), Ok(0));
	for payload in [&[][..], &[0], &[2]] {
		assert!(payload_size(payload, true, false).is_err());
	}
}

#[tokio::test(start_paused = true)]
async fn oversized_opus_preempts_without_starving_video() {
	let socket = sender().await;
	socket.udp().writable().await.unwrap();
	let packet = |bytes| Packet {
		data: vec![1; bytes],
		dst: socket.udp().local_addr().unwrap(),
		ip: None,
		charge: None,
		bytes: bytes as u64,
	};
	let start = Instant::now();
	let cap = Cap::new(Rate::from_kbps(256)).with_burst(Duration::from_millis(4));
	let mut viewer = Egress::new(Limit::new(cap), start);
	viewer.video.push_back(packet(1100));
	let at = |ms| start.saturating_add(Duration::from_millis(ms));
	for ms in [0, 20, 40] {
		tokio::time::advance(at(ms).saturating_duration_since(Instant::now())).await;
		let now = Instant::now();
		viewer.offer_audio(audio(now, 160), now);
		assert!(viewer.take_ready_audio(now).is_none());
		viewer.flush(&socket).await.unwrap();
		let request = viewer.take_ready_audio(Instant::now()).unwrap();
		let AudioLane::Queued { packets, .. } = &mut viewer.audio else {
			unreachable!()
		};
		packets.push_back(packet(160));
		viewer.packetized(request.group, None);
		viewer.flush(&socket).await.unwrap();
		assert!(viewer.audio_idle());
		// Start or resume earning the video excess between Opus arrivals.
		assert!(viewer.ready_at(1100, Instant::now()).unwrap() > at(ms));
	}
	// 1,580 bytes less the 128-byte burst at 32 bytes/ms takes 45.375 ms.
	viewer.flush(&socket).await.unwrap();
	assert!(Instant::now() >= start.saturating_add(Duration::from_micros(45_375)));
	assert!(Instant::now() < at(60));
	viewer.flush(&socket).await.unwrap();
	assert!(!viewer.pending());
}
