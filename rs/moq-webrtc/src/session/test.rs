use std::time::{Duration, UNIX_EPOCH};

use str0m::media::Mid;
use str0m::rtp::Ssrc;
use str0m::rtp::rtcp::SenderInfo;

use super::*;

#[kio::test]
async fn media_roles_accept_their_rtp_direction() {
	use str0m::media::Direction::{Inactive, RecvOnly, SendOnly, SendRecv};

	let net = crate::peer::Net::new().await;
	let origin = moq_tokio::origin::spawn();
	let route = origin.route("live", Default::default()).unwrap();
	let mut sink = IngestSink::routed(route.clone(), Default::default()).unwrap();
	sink.catalog.modify(None).unwrap().audio.renditions.insert(
		"opus".into(),
		hang::catalog::AudioConfig::new(hang::catalog::AudioCodec::Opus, 48_000, 2),
	);
	let source = moq_mux::Source::new(origin.consume(), route.broadcast().consume());
	let source = EgressSource::new(source).await.unwrap();
	let rtc = || rtc_config().build(Instant::now().into_std());
	let receiver = Session::ingest(rtc(), net.socket(), sink, None).unwrap();
	let sender = Session::egress(rtc(), net.socket(), source, false).unwrap();

	for (direction, ingest, egress) in [
		(RecvOnly, true, false),
		(SendRecv, true, true),
		(SendOnly, false, true),
		(Inactive, false, false),
	] {
		assert_eq!(receiver.role.accepts(direction), ingest, "{direction:?}");
		assert_eq!(sender.role.accepts(direction), egress, "{direction:?}");
	}
}

#[tokio::test]
async fn dual_stack_client_advertises_both_loopbacks_on_its_port() {
	kio::clock::host_time();
	let socket = bind_udp(Default::default()).unwrap();
	let port = socket.locals()[0].port();
	assert_ne!(port, 0);
	if socket.locals().len() == 2 {
		assert_eq!(
			socket.locals(),
			&[
				SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
				SocketAddr::from((Ipv6Addr::LOCALHOST, port)),
			]
		);
	} else {
		assert_eq!(socket.locals(), &[SocketAddr::from((Ipv4Addr::LOCALHOST, port))]);
	}
}

/// A video line drops its frames until its first keyframe, asking for one at once and then
/// at most once an interval, and forwards everything after it; a line without PLI waits
/// without asking.
#[test]
fn video_waits_for_its_first_keyframe() {
	let mut order = IngestOrder::default();
	let (video, silent) = (Mid::from("1"), Mid::from("2"));
	let t0 = Instant::now();
	order.open(video, true, true, t0);
	order.open(silent, true, false, t0);

	assert_eq!(order.admit(video, false, 0, t0), Admit::Request);
	let early = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL - Duration::from_millis(1));
	assert_eq!(order.admit(video, false, 33_000, early), Admit::Drop);
	let due = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL);
	assert_eq!(order.admit(video, false, 66_000, due), Admit::Request);
	assert_eq!(order.admit(video, true, 100_000, due), Admit::Forward);
	assert_eq!(order.admit(video, false, 133_000, due), Admit::Forward);

	let late = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL * 5);
	assert_eq!(order.admit(silent, false, 0, late), Admit::Drop);
	assert_eq!(order.admit(silent, true, 33_000, late), Admit::Forward);
}
/// A late frame is dropped where it would rewind a published group: audio anything not
/// after its last frame, video anything before its last keyframe. A video delta may still
/// dip below another delta, as a reordered picture does.
#[test]
fn late_frames_are_dropped() {
	let mut order = IngestOrder::default();
	let (audio, video) = (Mid::from("0"), Mid::from("1"));
	let t0 = Instant::now();
	order.open(audio, false, false, t0);
	order.open(video, true, false, t0);

	assert_eq!(order.admit(audio, false, 40_000, t0), Admit::Forward);
	assert_eq!(order.admit(audio, false, 20_000, t0), Admit::Drop);
	assert_eq!(order.admit(audio, false, 40_000, t0), Admit::Drop);
	assert_eq!(order.admit(audio, false, 60_000, t0), Admit::Forward);

	assert_eq!(order.admit(video, true, 100_000, t0), Admit::Forward);
	assert_eq!(order.admit(video, false, 166_000, t0), Admit::Forward);
	assert_eq!(order.admit(video, false, 133_000, t0), Admit::Forward);
	assert_eq!(order.admit(video, false, 66_000, t0), Admit::Drop);
	assert_eq!(order.admit(video, true, 66_000, t0), Admit::Drop);
	assert_eq!(order.admit(video, true, 200_000, t0), Admit::Forward);
	assert_eq!(order.admit(video, false, 166_000, t0), Admit::Drop);
}
/// A socket bound to no address in particular advertises loopback, and one configured to
/// advertise no address in particular is refused.
#[test]
fn advertised_candidates_are_specific() {
	for (local, advertise, expected) in [
		("0.0.0.0:4444", None, Some("127.0.0.1:4444")),
		("[::]:4444", None, Some("[::1]:4444")),
		("127.0.0.1:4444", None, Some("127.0.0.1:4444")),
		("127.0.0.1:4444", Some("0.0.0.0:1000"), None),
	] {
		let advertise: Vec<SocketAddr> = advertise.iter().map(|addr| addr.parse().unwrap()).collect();
		let candidates = advertised_candidates(&advertise, local.parse().unwrap()).ok();
		let expected = expected.map(|addr| vec![addr.parse().unwrap()]);
		assert_eq!(candidates, expected, "{local}");
	}
}

enum Step {
	/// The line's frame of a media time in microseconds, arriving this many milliseconds from the
	/// start, lands at this many microseconds on the session timeline.
	Frame(&'static str, i64, u64, u64),
	/// The line's sender reports this wall time for a media time in microseconds.
	#[expect(clippy::disallowed_types, reason = "str0m sender reports carry SystemTime")]
	Report(&'static str, std::time::SystemTime, u64),
}

/// Lines share one timeline whatever their random RTP bases: each starts where its first frame
/// arrived and advances by its own RTP time, until the sender reports of all replace the skew
/// between their first arrivals.
#[test]
fn ingest_clock_shares_one_timeline() {
	use Step::{Frame, Report};
	const A: &str = "0";
	const V: &str = "1";
	const AUDIO: u64 = 1_000_000_000;
	const VIDEO: u64 = 8_000_000_000;
	let captured = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
	// NTP time zero (1900), which a sender without a wall clock may report, and past 2554.
	let ntp_zero = UNIX_EPOCH - Duration::from_secs(2_208_988_800);
	let far = UNIX_EPOCH + Duration::from_secs(18_446_744_074);
	for (case, script) in [
		(
			"a jittered arrival",
			vec![Frame(A, 0, AUDIO, 0), Frame(A, 17, AUDIO + 20_000, 20_000)],
		),
		(
			"a later line",
			vec![
				Frame(A, 0, AUDIO, 0),
				Frame(V, 5, VIDEO, 5_000),
				Frame(V, 38, VIDEO + 33_000, 38_000),
			],
		),
		// The lead pulls the start below zero, where it is clamped, but not what follows.
		(
			"a line read later that arrived earlier",
			vec![
				Frame(A, 0, AUDIO, 0),
				Frame(V, -5, VIDEO, 0),
				Frame(V, 28, VIDEO + 33_000, 28_000),
			],
		),
		(
			"reports of one capture instant",
			vec![
				Frame(A, 0, AUDIO, 0),
				Frame(V, 50, VIDEO, 50_000),
				Frame(A, 1_000, AUDIO + 1_000_000, 1_000_000),
				Frame(V, 1_050, VIDEO + 1_000_000, 1_050_000),
				Report(A, captured, AUDIO + 1_000_000),
				Report(V, captured, VIDEO + 1_000_000),
				Frame(A, 1_020, AUDIO + 1_020_000, 1_070_000),
				Frame(V, 1_070, VIDEO + 1_020_000, 1_070_000),
			],
		),
		(
			"reports outside the wall range",
			vec![
				Frame(A, 0, AUDIO, 0),
				Frame(V, 50, VIDEO, 50_000),
				Report(A, ntp_zero, AUDIO),
				Report(V, far, VIDEO),
				Frame(A, 1_000, AUDIO + 1_000_000, 1_000_000),
				Frame(V, 1_050, VIDEO + 1_000_000, 1_050_000),
			],
		),
	] {
		let mut clock = IngestClock::default();
		let t0 = Instant::now();
		for step in script {
			match step {
				Frame(mid, arrival, media_us, expected) => {
					let offset = Duration::from_millis(arrival.unsigned_abs());
					let arrival = match arrival < 0 {
						true => t0.saturating_sub(offset),
						false => t0.saturating_add(offset),
					};
					let mapped = clock.normalize(mid.into(), arrival, media_us, true);
					assert_eq!(mapped.timestamp_us, expected, "{case}: {mid} at {media_us}");
				}
				Report(mid, time, media_us) => clock.observe(mid.into(), sender_info(1, time, media_us)),
			}
		}
	}
	assert!(SenderAnchor::new(sender_info(1, UNIX_EPOCH, 0)).is_ok());
}

/// Audio and video captured together whose frames arrive this many milliseconds late.
struct Skewed {
	clock: IngestClock,
	start: Instant,
	audio_late: u64,
	video_late: u64,
}

impl Skewed {
	/// Both play a second, video in one group, before the reports name one capture instant for the
	/// media time of a second.
	fn new(audio_late: u64, video_late: u64) -> Self {
		let mut skewed = Self {
			clock: IngestClock::default(),
			start: Instant::now(),
			audio_late,
			video_late,
		};
		for ms in (0..1_000).step_by(20) {
			// The earlier arrival is read first.
			if audio_late < video_late {
				assert!(!skewed.audio(ms).stepped);
			}
			assert!(!skewed.video(ms, ms == 0).stepped);
			if audio_late > video_late {
				assert!(!skewed.audio(ms).stepped);
			}
		}
		let captured = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
		skewed.clock.observe("0".into(), sender_info(1, captured, 1_000_000));
		skewed
			.clock
			.observe("1".into(), sender_info(2, captured, 8_001_000_000));
		skewed
	}

	fn audio(&mut self, ms: u64) -> Mapped {
		let arrival = self.start.saturating_add(Duration::from_millis(ms + self.audio_late));
		self.clock.normalize("0".into(), arrival, ms * 1_000, true)
	}

	fn video(&mut self, ms: u64, keyframe: bool) -> Mapped {
		let arrival = self.start.saturating_add(Duration::from_millis(ms + self.video_late));
		self.clock
			.normalize("1".into(), arrival, 8_000_000_000 + ms * 1_000, keyframe)
	}
}

/// The sender reports step the track that arrived earlier than the other forward, once, by the
/// arrival skew they replace: audio, whose every frame opens a group, takes the step and says
/// so, and video, which may not rewind, stays.
#[test]
fn the_sender_reports_step_the_track_that_arrived_earlier() {
	let mut skewed = Skewed::new(0, 300);
	let audio = skewed.audio(1_000);
	assert!(audio.stepped, "audio takes the step");
	assert_eq!(audio.timestamp_us, 1_300_000);
	let delta = skewed.video(1_000, false);
	assert!(!delta.stepped, "a video delta continues its group");
	assert_eq!(delta.timestamp_us, 1_300_000);
	// Neither steps again.
	for ms in (1_020..2_000).step_by(20) {
		assert!(!skewed.audio(ms).stepped);
		assert!(!skewed.video(ms, false).stepped);
	}
}

/// A video line with its timeline stepping forward keeps it through the deltas of its group and
/// takes it, saying so, at the keyframe that opens the next.
#[test]
fn video_takes_a_step_at_its_next_keyframe() {
	let mut skewed = Skewed::new(300, 0);
	for ms in (1_000..1_200).step_by(40) {
		let delta = skewed.video(ms, false);
		assert!(!delta.stepped, "{ms}");
		assert!(delta.deferred, "{ms}: a deferred step asks for a keyframe");
		assert_eq!(delta.timestamp_us, ms * 1_000, "a delta continues its group");
	}
	let key = skewed.video(1_200, true);
	assert!(key.stepped, "the keyframe takes the step");
	assert!(!key.deferred);
	assert_eq!(key.timestamp_us, 1_500_000);
	let after = skewed.video(1_240, false);
	assert!(!after.stepped && !after.deferred);
}

/// Sender-report corrections stay on the current group offset until a keyframe,
/// while B-frames keep their presentation order and a later correction does not
/// rewind the group behind its keyframe.
#[test]
fn sender_report_steps_preserve_b_frames_and_the_current_group() {
	let mut skewed = Skewed::new(50, 0);
	let p = skewed.video(1_000, false);
	assert!(p.deferred);
	let b_after = skewed.video(1_066, false);
	let b_before = skewed.video(1_033, false);
	assert!(b_before.timestamp_us < b_after.timestamp_us);
	let key = skewed.video(1_200, true);
	assert!(key.stepped);
	let after = skewed.video(1_240, false);
	assert!(after.timestamp_us > key.timestamp_us);

	let captured = UNIX_EPOCH + Duration::from_secs(1_700_000_002);
	skewed
		.clock
		.observe("1".into(), sender_info(2, captured, 8_002_005_000));
	let deferred = skewed.video(1_266, false);
	assert!(!deferred.deferred);
	assert!(deferred.timestamp_us > key.timestamp_us);
	let corrected_key = skewed.video(1_300, true);
	let corrected_delta = skewed.video(1_340, false);
	assert!(corrected_key.timestamp_us > after.timestamp_us);
	assert!(corrected_delta.timestamp_us > corrected_key.timestamp_us);
}

#[test]
fn sender_reports_before_a_keyframe_keep_the_first_gop_on_arrival_offset() {
	let mut clock = IngestClock::default();
	let audio = Mid::from("0");
	let video = Mid::from("1");
	let t0 = Instant::now();
	let base = 8_000_000_000;
	clock.normalize(audio, t0, 1_000_000, true);
	let captured = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
	clock.observe(audio, sender_info(1, captured, 1_000_000));
	clock.observe(video, sender_info(2, captured, base + 2_000_000));

	let key = clock.normalize(
		video,
		t0.saturating_add(Duration::from_millis(300)),
		base + 2_000_000,
		true,
	);
	let p = clock.normalize(
		video,
		t0.saturating_add(Duration::from_millis(301)),
		base + 2_100_000,
		false,
	);
	let b = clock.normalize(
		video,
		t0.saturating_add(Duration::from_millis(302)),
		base + 2_033_000,
		false,
	);
	assert!(p.timestamp_us > key.timestamp_us);
	assert!(b.timestamp_us < p.timestamp_us && b.timestamp_us > key.timestamp_us);
}

/// FFmpeg reports before its first packet, when str0m still counts the RTP ticks as seconds.
/// Reading those would put the tracks years apart.
#[test]
fn a_report_ahead_of_its_media_is_ignored() {
	let mut clock = IngestClock::default();
	let (audio, video) = (Mid::from("0"), Mid::from("1"));
	let t0 = Instant::now();
	let start = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
	// (track, RTP clock rate, first RTP timestamp).
	let tracks = [(audio, 48_000, 1_152_523_129), (video, 90_000, 4_000_000_000)];
	for (mid, _, ticks) in tracks {
		let mut early = sender_info(1, start, 0);
		early.rtp_time = str0m::media::MediaTime::from_secs(ticks);
		clock.observe(mid, early);
	}
	for second in 0..3 {
		for (mid, rate, ticks) in tracks {
			let media_us = ticks * 1_000_000 / rate + second * 1_000_000;
			let arrival = t0.saturating_add(Duration::from_secs(second));
			let mapped = clock.normalize(mid, arrival, media_us, true);
			assert_eq!(mapped.timestamp_us, second * 1_000_000);
			let report = sender_info(1, start + Duration::from_secs(second), media_us);
			clock.observe(mid, report);
		}
	}
}
/// A video line that deferred a step asks for a keyframe at once and then at most once an
/// interval, as long as it negotiated PLI.
#[test]
fn a_deferred_step_asks_for_a_keyframe() {
	let mut order = IngestOrder::default();
	let (video, silent, audio) = (Mid::from("1"), Mid::from("2"), Mid::from("0"));
	let t0 = Instant::now();
	order.open(video, true, true, t0);
	order.open(silent, true, false, t0);
	order.open(audio, false, true, t0);
	for mid in [video, silent] {
		assert_eq!(order.admit(mid, true, 0, t0), Admit::Forward);
	}

	assert!(order.keyframe_due(video, t0));
	let early = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL - Duration::from_millis(1));
	assert!(!order.keyframe_due(video, early));
	assert!(order.keyframe_due(video, t0.saturating_add(KEYFRAME_REQUEST_INTERVAL)));

	let late = t0.saturating_add(KEYFRAME_REQUEST_INTERVAL * 5);
	assert!(!order.keyframe_due(silent, late), "no PLI, no request");
	assert!(!order.keyframe_due(audio, late), "audio opens a group on every frame");
}
/// A reordered picture, which decodes before the one sent ahead of it, lands where its own media
/// time puts it before the reports, and is no step after them.
#[test]
fn a_reordered_picture_is_no_step() {
	let mut clock = IngestClock::default();
	let video = Mid::from("1");
	let t0 = Instant::now();
	let at = |ms: u64| t0.saturating_add(Duration::from_millis(ms));
	let base = 8_000_000_000;
	let times = |clock: &mut IngestClock, frames: [u64; 3]| {
		frames.map(|ms| {
			let mapped = clock.normalize(video, at(ms), base + ms * 1_000, ms == 100);
			assert!(!mapped.stepped);
			mapped.timestamp_us
		})
	};
	assert_eq!(times(&mut clock, [100, 166, 133]), [0, 66_000, 33_000]);
	let report_time = UNIX_EPOCH + Duration::from_secs(1_700_000_001);
	clock.observe(video, sender_info(2, report_time, base + 133_000));
	// With one track the reports change nothing, and a delta keeps its place.
	assert_eq!(times(&mut clock, [200, 266, 233]), [100_000, 166_000, 133_000]);
}
#[expect(clippy::disallowed_types, reason = "str0m sender reports carry SystemTime")]
fn sender_info(ssrc: u32, ntp_time: std::time::SystemTime, rtp_us: u64) -> SenderInfo {
	SenderInfo {
		ssrc: Ssrc::from(ssrc),
		ntp_time,
		rtp_time: str0m::media::MediaTime::from_micros(rtp_us),
		sender_packet_count: 0,
		sender_octet_count: 0,
	}
}
/// A client session whose socket fails to receive ends with that socket's error,
/// not as a lost or closed peer connection.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_failed_socket_ends_the_session_with_its_error() {
	// Connected to a closed loopback port, its next receive reports the ICMP
	// port unreachable for its one send as `ECONNREFUSED`.
	let closed = std::net::UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
	let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
	udp.connect(closed).await.unwrap();
	udp.send(&[0]).await.unwrap();
	let udp = Arc::new(udp);
	let local = udp.local_addr().unwrap();
	let socket = crate::ice::Socket::new(udp.clone(), vec![local], crate::ice::reader(udp)).unwrap();
	let rtc = rtc_config().build(Instant::now().into_std());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let sink = crate::ingest::IngestSink::new(broadcast, catalog);
	let mut session = Session::ingest(rtc, socket, sink, None).unwrap();

	let err = session.run().await.unwrap_err();
	let Error::Io(io) = &err else {
		panic!("expected the socket's error, got {err:?}");
	};
	assert_eq!(io.kind(), std::io::ErrorKind::ConnectionRefused, "{io}");
	assert!(io.raw_os_error().is_some(), "{io}");
}
