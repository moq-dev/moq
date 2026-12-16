use kio::clock::timeout;
use moq_mux::catalog::hang::Wire;
use moq_mux::catalog::{CatalogFormat, Stream};

/// Build an origin producer, spawning its driver on the ambient runtime.
fn produce_origin() -> moq_net::origin::Producer {
	let (producer, driver) = moq_net::origin::Producer::new(moq_net::origin::Config::default());
	if tokio::runtime::Handle::try_current().is_ok() {
		tokio::spawn(moq_net::clock::run(driver));
	} else {
		// A sync test: nothing polls the driver, and dropping it would tear
		// the origin down, so leak it and rely on the synchronous half.
		std::mem::forget(driver);
	}
	producer
}

use super::*;

/// Real 5s H.264 + AAC capture with SCTE-35 time_signal cues on a
/// CUEI-registered section PID (0x21, stream_type 0x86), the same fixture
/// moq-mux's export tests replay.
const BBB5S: &[u8] = include_bytes!("../../../moq-mux/src/container/ts/test_data/scte35/bbb5s.ts");

/// The PCR a packet's adaptation field carries, in 27 MHz ticks.
fn pcr(pkt: &[u8]) -> Option<u64> {
	if pkt[3] & 0x20 == 0 || pkt[4] < 7 || pkt[5] & 0x10 == 0 {
		return None;
	}
	let base = (u64::from(pkt[6]) << 25)
		| (u64::from(pkt[7]) << 17)
		| (u64::from(pkt[8]) << 9)
		| (u64::from(pkt[9]) << 1)
		| (u64::from(pkt[10]) >> 7);
	Some(base * 300 + ((u64::from(pkt[10] & 0x01) << 8) | u64::from(pkt[11])))
}

/// Each packet of `ts` with the program clock it arrives at, counted from the first PCR.
fn timed(ts: &[u8]) -> impl Iterator<Item = (Duration, &[u8; 188])> {
	let mut first = None;
	let mut now = Duration::ZERO;
	ts.as_chunks::<188>().0.iter().map(move |pkt| {
		if let Some(pcr) = pcr(pkt) {
			let first = *first.get_or_insert(pcr);
			now = Duration::from_nanos((pcr - first) * 1_000 / 27);
		}
		(now, pkt)
	})
}

/// `ts` with the PES on `pid` suppressed from its first PES start at or after `from` to
/// its first at or after `to`, as an encoder whose one input died behind a running mux
/// emits it: the PCR kept in adaptation-only packets, everything else null stuffing, and
/// the counters after the gap renumbered so continuity stays legal. The stimulus the
/// moq-mux TS import tests check is legal.
fn suppress(ts: &[u8], pid: u16, from: Duration, to: Duration) -> Vec<u8> {
	let mut null = [0xff; 188];
	null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);

	let mut out = Vec::with_capacity(ts.len());
	let (mut active, mut done) = (false, false);
	let (mut last_cc, mut dropped) = (0, 0u8);
	for (now, pkt) in timed(ts) {
		let mut pkt = *pkt;
		if (u16::from(pkt[1] & 0x1f) << 8) | u16::from(pkt[2]) == pid {
			if pkt[1] & 0x40 != 0 {
				if !active && !done && now >= from {
					active = true;
				} else if active && now >= to {
					(active, done) = (false, true);
				}
			}
			let payload = pkt[3] & 0x10 != 0;
			if active {
				dropped = (dropped + u8::from(payload)) & 0x0f;
				pkt = match pcr(&pkt) {
					Some(_) => {
						let mut clock = [0xff; 188];
						clock[..6].copy_from_slice(&[0x47, pkt[1] & 0x1f, pkt[2], 0x20 | last_cc, 183, 0x10]);
						clock[6..12].copy_from_slice(&pkt[6..12]);
						clock
					}
					None => null,
				};
			} else {
				pkt[3] = (pkt[3] & 0xf0) | (pkt[3].wrapping_sub(dropped) & 0x0f);
				if payload {
					last_cc = pkt[3] & 0x0f;
				}
			}
		}
		out.extend_from_slice(&pkt);
	}
	assert!(done, "the fixture must resume the PID before it ends");
	out
}

/// Publish each of `passes` on `path` through one connection, one SRT payload (7 packets) at
/// a time, each delivered when its pass's program clock says it is due. A pass starts as the
/// one before ends, whatever its clock reads.
async fn ingest(origin: &moq_net::origin::Producer, path: &str, passes: &[&[u8]]) {
	let mut publisher = Publisher::new(origin, path, Default::default(), Selection::Semantic(None)).unwrap();
	let (mut clock, mut start) = (Duration::ZERO, Duration::ZERO);
	for ts in passes {
		for payload in timed(ts).collect::<Vec<_>>().chunks(7) {
			let due = start + payload[0].0;
			tokio::time::advance(due.saturating_sub(clock)).await;
			clock = clock.max(due);
			let bytes: Vec<u8> = payload.iter().flat_map(|(_, pkt)| pkt.iter().copied()).collect();
			publisher.feed(bytes.into(), None).unwrap();
		}
		start = clock + Duration::from_millis(40);
	}
	drop(publisher.finish(Duration::ZERO).unwrap());
}

/// `ts` with every PCR, PTS and DTS moved by `by` 90 kHz ticks, modulo the 33-bit wrap,
/// and no `discontinuity_indicator`: the same programme from another encoder's clock.
fn shift(ts: &[u8], by: i64) -> Vec<u8> {
	const WRAP: i64 = 1 << 33;
	let mut out = ts.to_vec();
	for pkt in out.as_chunks_mut::<188>().0 {
		if let Some(pcr) = pcr(pkt) {
			let base = (pcr as i64 / 300 + by).rem_euclid(WRAP);
			pkt[6] = (base >> 25) as u8;
			pkt[7] = (base >> 17) as u8;
			pkt[8] = (base >> 9) as u8;
			pkt[9] = (base >> 1) as u8;
			pkt[10] = (pkt[10] & 0x7f) | ((base as u8 & 1) << 7);
		}
		// A PES start's PTS, and DTS after it, when its header fits the packet.
		if pkt[1] & 0x40 == 0 || pkt[3] & 0x10 == 0 {
			continue;
		}
		let start = if pkt[3] & 0x20 != 0 { 5 + usize::from(pkt[4]) } else { 4 };
		if pkt.len() < start + 19 || pkt[start..start + 3] != [0, 0, 1] {
			continue;
		}
		let fields = match pkt[start + 7] >> 6 {
			0b10 => 1,
			0b11 => 2,
			_ => 0,
		};
		for field in 0..fields {
			let f = &mut pkt[start + 9 + 5 * field..start + 14 + 5 * field];
			let t = (i64::from(f[0] >> 1 & 0x07) << 30)
				| (i64::from(f[1]) << 22)
				| (i64::from(f[2] >> 1) << 15)
				| (i64::from(f[3]) << 7)
				| i64::from(f[4] >> 1);
			let t = (t + by).rem_euclid(WRAP);
			f[0] = (f[0] & 0xf1) | ((t >> 29) as u8 & 0x0e);
			f[1] = (t >> 22) as u8;
			f[2] = ((t >> 14) as u8 & 0xfe) | 1;
			f[3] = (t >> 7) as u8;
			f[4] = ((t << 1) as u8 & 0xfe) | 1;
		}
	}
	out
}

/// A source switched between two encoders whose clocks started hours apart, without a
/// `discontinuity_indicator`, either way: the ingest republishes under a new identity on the
/// same connection, and an egress that stitches replacements carries on into it.
#[tokio::test(start_paused = true)]
async fn a_clock_step_republishes_under_a_new_identity() {
	// The issue's step: two encoders started about 4 h 40 m apart.
	const SWITCH: i64 = 16_844 * 90_000 + 45_000;
	for step in [-SWITCH, SWITCH] {
		let origin = produce_origin();
		let options = Options {
			latency: Duration::from_secs(1),
			follow: Duration::from_secs(30),
			stitch: true,
			passthrough: false,
		};
		let consumer = origin.consume();
		let egress = tokio::spawn(async move {
			let mut subscriber = Subscriber::new(&consumer, "ingest", options).await.unwrap().unwrap();
			// The frames each program clock generation carried.
			let mut generations = std::collections::BTreeMap::<u64, usize>::new();
			while let Some(frame) = subscriber.next().await.expect("the egress follows the restart") {
				if !frame.payload.is_empty() {
					*generations.entry(subscriber.discontinuity()).or_default() += 1;
				}
			}
			generations
		});
		let second = shift(BBB5S, step);
		ingest(&origin, "ingest", &[BBB5S, &second]).await;
		let generations = egress.await.unwrap();
		assert!(
			generations.len() >= 2 && generations.values().all(|&frames| frames > 0),
			"{step}: the egress switched programs: {generations:?}"
		);
	}
}

/// One payload-only TS packet carrying a complete PSI section (PUSI + pointer_field
/// 0), padded to 188 with stuffing.
fn psi_packet(pid: u16, section: &[u8]) -> Vec<u8> {
	let mut p = vec![0x47, 0x40 | (pid >> 8) as u8, pid as u8, 0x10, 0x00];
	p.extend_from_slice(section);
	p.resize(188, 0xff);
	p
}

/// Append the CRC-32/MPEG-2 the PSI parser checks (poly 0x04c11db7, init all-ones,
/// unreflected, no final xor) over everything written so far.
fn seal(mut section: Vec<u8>) -> Vec<u8> {
	let mut crc = 0xffff_ffffu32;
	for byte in &section {
		crc ^= u32::from(*byte) << 24;
		for _ in 0..8 {
			crc = if crc & 0x8000_0000 != 0 {
				(crc << 1) ^ 0x04c1_1db7
			} else {
				crc << 1
			};
		}
	}
	section.extend_from_slice(&crc.to_be_bytes());
	section
}

/// A PAT listing each `(program_number, pmt_pid)`.
fn pat(programs: &[(u16, u16)]) -> Vec<u8> {
	let len = 9 + 4 * programs.len();
	let mut s = vec![0x00, 0xb0, len as u8, 0x00, 0x01, 0xc1, 0x00, 0x00];
	for &(program, pmt_pid) in programs {
		s.extend_from_slice(&program.to_be_bytes());
		s.extend_from_slice(&[0xe0 | (pmt_pid >> 8) as u8, pmt_pid as u8]);
	}
	seal(s)
}

/// A PMT for `program` declaring a single elementary stream of `stream_type` on `es_pid`.
fn pmt(program: u16, stream_type: u8, es_pid: u16) -> Vec<u8> {
	let mut s = vec![0x02, 0xb0, 0x12];
	s.extend_from_slice(&program.to_be_bytes());
	s.extend_from_slice(&[0xc1, 0x00, 0x00]);
	s.extend_from_slice(&[0xe0 | (es_pid >> 8) as u8, es_pid as u8]);
	s.extend_from_slice(&[0xf0, 0x00]);
	s.extend_from_slice(&[stream_type, 0xe0 | (es_pid >> 8) as u8, es_pid as u8, 0xf0, 0x00]);
	seal(s)
}

/// One TS packet carrying a whole private PES with a PTS, stuffed in its adaptation field
/// so the PES ends exactly at its declared length.
fn pes_packet(pid: u16, pts: u64) -> Vec<u8> {
	let mut pes = vec![0x00, 0x00, 0x01, 0xbd, 0x00, 10, 0x80, 0x80, 0x05];
	pes.extend_from_slice(&[
		0x21 | (((pts >> 30) & 0x07) << 1) as u8,
		(pts >> 22) as u8,
		0x01 | (((pts >> 15) & 0x7f) << 1) as u8,
		(pts >> 7) as u8,
		0x01 | ((pts & 0x7f) << 1) as u8,
	]);
	pes.extend_from_slice(&[0xde, 0xad]);
	let stuffing = 188 - 4 - pes.len();
	let mut p = vec![
		0x47,
		0x40 | (pid >> 8) as u8,
		pid as u8,
		0x30,
		(stuffing - 1) as u8,
		0x00,
	];
	p.resize(4 + stuffing, 0xff);
	p.extend_from_slice(&pes);
	p
}

/// A two-program multiplex, each program carrying one private PES stream (carried
/// verbatim) and its first PES plus a PCR window on each program's clock:
/// program 1's on PID 0x101, program 2's on 0x201.
fn two_programs() -> Bytes {
	let mut ts = psi_packet(0x0000, &pat(&[(1, 0x0100), (2, 0x0200)]));
	ts.extend_from_slice(&psi_packet(0x0100, &pmt(1, 0x06, 0x0101)));
	ts.extend_from_slice(&psi_packet(0x0200, &pmt(2, 0x06, 0x0201)));
	ts.extend_from_slice(&pes_packet(0x0101, 90_000));
	ts.extend_from_slice(&pes_packet(0x0201, 90_000));
	// A clock for each program.
	for index in 0..=8u64 {
		let base = index * 22_500;
		for pid in [0x0101u16, 0x0201] {
			let mut packet = vec![0x47, (pid >> 8) as u8, pid as u8, 0x20, 183, 0x10];
			packet.extend_from_slice(&[
				(base >> 25) as u8,
				(base >> 17) as u8,
				(base >> 9) as u8,
				(base >> 1) as u8,
				((base & 1) as u8) << 7 | 0x7e,
				0,
			]);
			packet.resize(188, 0xff);
			ts.extend_from_slice(&packet);
		}
	}
	ts.into()
}

/// The PAT program number and the stream PIDs the catalog at `path` records, once it is
/// announced.
async fn program(origin: &moq_net::origin::Producer, path: &str) -> (u16, Vec<u16>) {
	let consumer = origin.consume();
	let broadcast = consumer.follow(path, None).unwrap().available().await.unwrap().unwrap();
	let mut catalog = moq_mux::catalog::Consumer::<ts::Ext>::new(&broadcast, CatalogFormat::Hang)
		.await
		.unwrap();
	let snapshot = timeout(Duration::from_secs(5), catalog.next())
		.await
		.expect("catalog timed out")
		.unwrap()
		.expect("a catalog")
		.value;
	let program = snapshot.ext.mpegts.program.as_ref().expect("the PAT identity");
	let pids = snapshot.ext.mpegts.tracks.values().map(|track| track.pid).collect();
	(program.program_number, pids)
}

/// Without a selection, a multiplex is refused rather than merged onto one broadcast.
#[tokio::test(start_paused = true)]
async fn publisher_refuses_a_multiplex() {
	let origin = produce_origin();
	let mut publisher = Publisher::new(&origin, "ingest", Default::default(), Selection::Semantic(None)).unwrap();
	let err = publisher.feed(two_programs(), None).unwrap_err();
	let crate::Error::Mux(moq_mux::Error::Ts(ts::Error::MultiplePrograms { programs })) = &err else {
		panic!("a multiplex refusal: {err}");
	};
	assert_eq!(programs, &[1, 2]);
}

/// A caller reconnecting under the same stream id while its stale connection is
/// still open restarts the broadcast once the reconnect's catalog is out: each connection
/// is its own identity, so a fresh request reaches the reconnect, while the stale viewer
/// stays on the old one until it leaves.
#[tokio::test(start_paused = true)]
async fn a_reconnect_replaces_the_stale_connection() {
	let origin = produce_origin();
	let consumer = origin.consume();
	let mut stale_publisher = Publisher::new(&origin, "ingest", Default::default(), Selection::Semantic(None)).unwrap();
	stale_publisher.feed(Bytes::from_static(BBB5S), None).unwrap();
	let stale = consumer.request("ingest", None).await.unwrap();
	let mut catalog = stale
		.track(hang::Catalog::DEFAULT_NAME)
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();

	let mut fresh = Publisher::new(&origin, "ingest", Default::default(), Selection::Semantic(None)).unwrap();
	// Hidden until its catalog goes out, so a request still reaches the stale connection.
	assert!(consumer.request("ingest", None).await.unwrap().is_clone(&stale));
	fresh.feed(Bytes::from_static(BBB5S), None).unwrap();
	let stale_viewer = kio::clock::timeout(Duration::from_secs(1), async {
		loop {
			match catalog.recv_group().await {
				Ok(Some(_)) => continue,
				other => return other.map(|_| ()),
			}
		}
	})
	.await;
	assert!(stale_viewer.is_err(), "the stale viewer ended: {stale_viewer:?}");
	let fresh = consumer.request("ingest", None).await.unwrap();
	assert!(!fresh.is_clone(&stale), "viewers reach the reconnected caller");
}

/// `Program::One` publishes the chosen program alone on the ingest's path.
#[tokio::test(start_paused = true)]
async fn publisher_imports_one_program() {
	let origin = produce_origin();
	let mut publisher = Publisher::new(
		&origin,
		"ingest",
		Default::default(),
		Selection::Semantic(Some(Program::One(2))),
	)
	.unwrap();
	publisher.feed(two_programs(), None).unwrap();
	assert_eq!(program(&origin, "ingest").await, (2, vec![0x0201]));
}

/// `Program::All` publishes each program as its own broadcast under the ingest's path.
#[tokio::test(start_paused = true)]
async fn publisher_imports_every_program() {
	let origin = produce_origin();
	let mut publisher = Publisher::new(
		&origin,
		"ingest",
		Default::default(),
		Selection::Semantic(Some(Program::All)),
	)
	.unwrap();
	publisher.feed(two_programs(), None).unwrap();
	assert_eq!(program(&origin, "ingest/1").await, (1, vec![0x0101]));
	assert_eq!(program(&origin, "ingest/2").await, (2, vec![0x0201]));
	assert!(
		matches!(
			origin.consume().request("ingest", None).await,
			Err(moq_net::Error::Stream(moq_net::StreamError::Unroutable))
		),
		"nothing is published on the bare path"
	);
	drop(publisher.finish(Duration::ZERO).unwrap());
}

/// A finished ingest stays servable, its catalog included, for the linger, so a
/// subscriber arriving after the end still learns what the tracks were.
#[tokio::test(start_paused = true)]
async fn a_finished_ingest_serves_its_catalog_for_the_linger() {
	let origin = produce_origin();
	let linger = Duration::from_secs(3);
	let mut publisher = Publisher::new(&origin, "live/cam0", Default::default(), Selection::Semantic(None)).unwrap();
	publisher.feed(Bytes::from_static(BBB5S), None).unwrap();

	let consumer = origin.consume();
	let broadcast = consumer
		.follow("live/cam0", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let start = kio::clock::now();
	let wait = tokio::spawn(publisher.finish(linger).unwrap().wait());
	kio::clock::sleep(linger / 2).await;
	let mut catalog = broadcast.track("catalog.json").unwrap().subscribe(None).await.unwrap();
	assert!(
		catalog.recv_group().await.unwrap().is_some(),
		"the late subscriber reads the catalog"
	);

	wait.await.unwrap();
	assert_eq!(start.elapsed(), linger);
	assert!(broadcast.is_closed());
}

/// The max age the caller configured has to reach the media tracks the TS importer
/// mints off the PMT, not stop at the catalog producer it was set on.
#[tokio::test(start_paused = true)]
async fn publisher_declares_the_configured_max_age() {
	let origin = produce_origin();
	let mut publisher = Publisher::new(
		&origin,
		"live/cam0",
		moq_mux::catalog::Config::default().with_max_age(Duration::from_secs(3)),
		Selection::Semantic(None),
	)
	.unwrap();

	publisher.feed(Bytes::from_static(BBB5S), None).unwrap();

	let consumer = origin.consume();
	let broadcast = consumer
		.follow("live/cam0", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();
	let catalog = hang::catalog::Catalog::<ts::Ext>::subscribe(&broadcast)
		.await
		.unwrap()
		.next()
		.await
		.unwrap()
		.expect("a catalog")
		.value;
	let (name, _) = catalog.video.renditions.iter().next().expect("a video rendition");
	let info = broadcast.track(name.as_str()).unwrap().info().await.unwrap();
	assert_eq!(info.max_age, Some(Duration::from_secs(3)));
}

/// A video PID that goes silent behind a running mux is logged against its ingest path,
/// and neither the same feed intact nor the audio that kept delivering is.
#[tokio::test(start_paused = true)]
async fn publisher_reports_a_silent_pid() {
	const VIDEO: u16 = 0x100;
	// `moq-mux` logs the report, and `traced_test` keeps only this crate's lines. The
	// current-thread runtime runs the ingest on this thread, where this subscriber is.
	#[derive(Clone, Default)]
	struct Logs(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
	impl std::io::Write for Logs {
		fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
			self.0.lock().unwrap().write(buf)
		}
		fn flush(&mut self) -> std::io::Result<()> {
			Ok(())
		}
	}
	let logs = Logs::default();
	let writer = logs.clone();
	let subscriber = tracing_subscriber::fmt()
		.with_max_level(tracing::Level::INFO)
		.with_ansi(false)
		.with_writer(move || writer.clone())
		.finish();
	let _guard = tracing::subscriber::set_default(subscriber);
	// With one dispatcher registered, tracing caches each callsite's interest from the
	// first thread to hit it, so a parallel test without a subscriber could disable the
	// ingest span for good. A second one leaves every thread to ask its own subscriber.
	let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());

	let origin = produce_origin();
	ingest(&origin, "intact", &[BBB5S]).await;
	let stimulus = suppress(BBB5S, VIDEO, Duration::from_millis(1500), Duration::from_millis(3500));
	ingest(&origin, "silent", &[&stimulus]).await;

	let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
	let stopped: Vec<_> = logs
		.lines()
		.filter(|line| line.contains("stopped delivering access units"))
		.collect();
	let reported = |path: &str, pid: u16| {
		stopped
			.iter()
			.any(|line| line.contains(&format!("path={path}")) && line.contains(&format!("pid={pid} ")))
	};
	assert!(
		reported("silent", VIDEO),
		"the silent video PID was not reported: {stopped:?}"
	);
	assert!(
		!reported("intact", VIDEO),
		"the intact feed's video was reported: {stopped:?}"
	);
	assert!(
		!reported("silent", 0x101) && !reported("intact", 0x101),
		"the audio kept delivering: {stopped:?}"
	);
}

/// SRT is a contribution protocol, so SCTE-35 cues survive ingest and egress.
#[tokio::test(start_paused = true)]
async fn publisher_preserves_scte35_cues() {
	let origin = produce_origin();
	let mut publisher = Publisher::new(&origin, "ingest", Default::default(), Selection::Semantic(None)).unwrap();
	// Announced once its catalog goes out.
	publisher.feed(bytes::Bytes::from_static(BBB5S), None).unwrap();

	let consumer = origin.consume();
	let broadcast = consumer
		.follow("ingest", None)
		.unwrap()
		.available()
		.await
		.unwrap()
		.unwrap();

	let mut catalog = moq_mux::catalog::Consumer::<ts::Ext>::new(&broadcast, CatalogFormat::Hang)
		.await
		.unwrap();
	let name = loop {
		let snapshot = timeout(Duration::from_secs(5), catalog.next())
			.await
			.expect("no catalog snapshot carried the cue track")
			.unwrap()
			.expect("the catalog ended without the cue track")
			.value;
		if let Some((name, track)) = snapshot.ext.mpegts.tracks.iter().find(|(_, track)| {
			track
				.verbatim
				.as_ref()
				.is_some_and(|verbatim| verbatim.stream_type == 0x86)
		}) {
			assert_eq!(track.pid, 0x21, "the cue PID is preserved");
			assert_eq!(
				track.verbatim.as_ref().unwrap().framing,
				ts::Framing::Section,
				"SCTE-35 is section-framed"
			);
			break name.clone();
		}
	};

	let track = broadcast.track(name.as_str()).unwrap().subscribe(None).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(track, Wire::legacy(moq_mux::container::Kind::Data));
	let cue = timeout(Duration::from_secs(5), next_frame(&mut reader))
		.await
		.expect("cue read timed out")
		.expect("a published cue section");
	let expected_cue = cue.payload;
	assert_eq!(expected_cue[0], 0xFC, "a verbatim splice_info_section (table_id 0xFC)");

	// The egress joins the clip's last group, read at once and two seconds long, once it has
	// waited a mux-rate window on a catalog that records no rate. Under a shorter delay the
	// keyframe is stale by then, and the egress waits on the next one.
	let options = Options {
		latency: Duration::from_secs(5),
		..Default::default()
	};
	let mut subscriber = Subscriber::new(&origin.consume(), "ingest", options)
		.await
		.unwrap()
		.expect("the ingest broadcast is available for SRT egress");
	let mut output = Vec::new();
	// The still-open ingest keeps sending PCRs after the last cue.
	let _ = timeout(Duration::from_secs(10), async {
		while let Some(frame) = subscriber.next().await.expect("SRT egress failed") {
			output.extend_from_slice(&frame.payload);
		}
	})
	.await;
	drop(publisher.finish(Duration::ZERO).unwrap());

	let mut roundtrip = moq_net::broadcast::Info::new().produce();
	let roundtrip_consumer = roundtrip.consume();
	let roundtrip_catalog = moq_mux::catalog::Producer::new(
		&mut roundtrip,
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<ts::Ext>::default()),
	)
	.unwrap();
	let mut roundtrip_import = ts::Import::new(roundtrip, roundtrip_catalog.reserve());
	roundtrip_import.decode_at(&output, None).unwrap();
	let _finished = roundtrip_import.finish().unwrap();

	let snapshot = roundtrip_catalog.snapshot();
	let (name, _) = snapshot
		.ext
		.mpegts
		.tracks
		.iter()
		.find(|(_, track)| {
			track
				.verbatim
				.as_ref()
				.is_some_and(|verbatim| verbatim.stream_type == 0x86)
		})
		.expect("SRT egress preserves the SCTE-35 track");
	let track = roundtrip_consumer.track(name).unwrap().subscribe(None).await.unwrap();
	let mut reader = moq_mux::container::Consumer::new(track, Wire::legacy(moq_mux::container::Kind::Data));
	let cue = timeout(Duration::from_secs(5), next_frame(&mut reader))
		.await
		.expect("round-trip cue read timed out")
		.expect("SRT egress preserves a cue section");
	assert_eq!(cue.payload[0], 0xFC, "the round-trip cue is a splice_info_section");
	assert_eq!(
		cue.payload, expected_cue,
		"SRT egress preserves the complete cue section"
	);
}

/// The next frame, passing over gaps and ends.
async fn next_frame(reader: &mut moq_mux::container::Consumer<Wire>) -> Option<moq_mux::container::Frame> {
	loop {
		match reader.read().await.unwrap()? {
			moq_mux::container::Read::Frame { frame, .. } => return Some(frame),
			_ => continue,
		}
	}
}

/// The first clock packet opens the group. Repeat the tables inside it so a
/// viewer joining there can discover the clock without the acquisition prefix.
#[tokio::test(start_paused = true)]
async fn passthrough_keeps_both_programs_and_their_pids() {
	let origin = produce_origin();
	let mut publisher = Publisher::new(&origin, "ingest", Default::default(), Selection::Passthrough).unwrap();
	let input = two_programs();
	let mut group = input[5 * 188..7 * 188].to_vec();
	group[5] |= 0x40;
	group.extend_from_slice(&input[..5 * 188]);
	group.extend_from_slice(&input[7 * 188..13 * 188]);
	publisher.feed(input.slice(..5 * 188), None).unwrap();
	assert!(origin.consume().request("ingest", None).await.is_err());
	publisher.feed(Bytes::copy_from_slice(&group), None).unwrap();
	let _finished = publisher.finish(Duration::from_secs(5)).unwrap();
	let options = Options {
		passthrough: true,
		latency: Duration::from_secs(1),
		..Default::default()
	};
	let mut subscriber = Subscriber::new(&origin.consume(), "ingest", options)
		.await
		.unwrap()
		.unwrap();
	let mut output = Vec::new();
	while let Some(frame) = subscriber.next().await.unwrap() {
		output.extend_from_slice(&frame.payload);
	}
	assert_eq!(output, group);
}
