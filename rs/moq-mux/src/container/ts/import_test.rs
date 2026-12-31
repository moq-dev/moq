//! Tests for the MPEG-TS importer.
//!
//! `bbb.ts` is `fmp4/test_data/bbb.mp4` remuxed to MPEG-TS with `ffmpeg -c copy`
//! (H.264 + AAC), so it exercises the real demux -> codec path.

pub(crate) use crate::test_support::ts_import::*;

use bytes::BytesMut;

use kodecs_mpegts::packet::pcr;

#[test]
fn throttles_psi_warnings_once_per_input_even_with_shared_pmts() {
	let logs = super::logs::Logs::capture();
	use super::import::test::{MP2, corrupt, pat_section, pmt_section, psi_packets};
	use kio::clock::{Deadlines, Instant, Manual};
	let clock = Deadlines::with_wall(Instant::ZERO, Manual::WALL_START);
	let _entered = clock.enter();
	let mut pat_cc = 0;
	let mut pmt_cc = 0;
	let pat = pat_section(&[(1, 0x100), (2, 0x100)]);
	let mut data = psi_packets(0, &mut pat_cc, &[], &pat);
	for program in [1, 2] {
		let pmt = pmt_section(program, 0, &[(MP2, 0x60 + program, &[])]);
		data.extend(psi_packets(0x100, &mut pmt_cc, &[], &pmt));
	}
	let bad_pat = corrupt(pat);
	let bad_pmts = corrupt(pmt_section(1, 1, &[])).repeat(3);
	for _ in 0..9 {
		data.extend(psi_packets(0, &mut pat_cc, &[], &bad_pat));
		data.extend(psi_packets(0x100, &mut pmt_cc, &[], &bad_pmts));
	}

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let mut import = super::Import::new(broadcast, catalog.reserve()).with_program(1);
	import.decode_at(&data, None).unwrap();
	assert_eq!(import.stats().crc_error, 36);
	let mut programs = super::Programs::new(
		crate::source::produce_origin(),
		moq_net::Path::from_static("live"),
		Default::default(),
	);
	programs.decode_at(&data, None).unwrap();
	assert_eq!(programs.stats().crc_error, 36);

	clock.advance(Instant::ZERO.saturating_add(std::time::Duration::from_secs(60)));
	let mut more = psi_packets(0, &mut pat_cc, &[], &bad_pat);
	more.extend(psi_packets(0x100, &mut pmt_cc, &[], &bad_pmts));
	import.decode_at(&more, None).unwrap();
	programs.decode_at(&more, None).unwrap();
	assert_eq!(import.stats().crc_error, 40);
	assert_eq!(programs.stats().crc_error, 40);

	logs.assert(|lines| {
		let warnings: Vec<_> = lines
			.iter()
			.filter(|line| line.contains("dropped a PSI section"))
			.collect();
		assert_eq!(warnings.len(), 8);
		// One warning counts every section its packet dropped.
		for (pid, first, recovered) in [
			(0, "errors=1 suppressed=0", "errors=10 suppressed=8"),
			(256, "errors=3 suppressed=0", "errors=30 suppressed=26"),
		] {
			let counts: Vec<_> = warnings
				.iter()
				.filter(|line| line.contains(&format!("pid={pid} ")))
				.collect();
			assert_eq!(counts.len(), 4);
			assert!(counts[..2].iter().all(|line| line.contains(first)));
			assert!(counts[2..].iter().all(|line| line.contains(recovered)));
		}
		Ok(())
	});
}

/// How long a drain waits for the next frame: past the recording delay, the mux-ahead
/// window a multiplex rate adds on top of it, and the clip, so the first frame goes out,
/// and then until output stops.
const DRAIN: std::time::Duration = RECORDING_MAX_AGE
	.saturating_mul(3)
	.saturating_add(std::time::Duration::from_secs(1));

/// An Opus config comes from the PMT, before any PES, yet the catalog is first published at the
/// first PES, carrying the clock it anchors rather than a provisional one a copy-once reader
/// would keep.
#[tokio::test(start_paused = true)]
async fn opus_catalog_carries_the_anchored_clock() {
	// An hour in, so the anchored clock lands far from the provisional one.
	let data = shift_clock(include_bytes!("test_data/opus.ts"), 3_600 * 90_000);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
	let provisional = catalog.snapshot().sync.clock.expect("a clock");
	let mut clocks = crate::container::test_util::Clocks::subscribe(&consumer).await;
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());

	// Packet by packet, so a snapshot published at the PMT is seen before the PES replaces it.
	let mut published = Vec::new();
	for pkt in data.chunks(188) {
		import.decode_at(pkt, None).unwrap();
		published.extend(clocks.drain());
	}
	let _finished = import.finish().unwrap();
	published.extend(clocks.drain());

	let anchored = catalog.snapshot().sync.clock.expect("a clock");
	assert_ne!(anchored, provisional, "the first PES anchors the clock");
	assert!(!published.is_empty(), "the catalog publishes");
	assert!(published.iter().all(|clock| *clock == Some(anchored)), "{published:?}");
}

/// An import whose every track the catalog retains, with no SI table, leaves nothing to hold: an
/// owner stores each hold until its broadcast closes, so an empty one would leak.
#[tokio::test(start_paused = true)]
async fn a_retained_import_returns_no_hold() {
	let data = include_bytes!("test_data/bbb.ts");
	for partial in [false, true] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let catalog = crate::catalog::Producer::new(&mut broadcast, Default::default()).unwrap();
		let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
		import.decode_at(data, None).unwrap();
		let finished = match partial {
			false => import.finish().unwrap(),
			true => import.finish_partial().unwrap(),
		};
		assert!(finished.hold.is_none(), "partial={partial}");
		let snapshot = catalog.snapshot();
		assert_eq!(
			(snapshot.video.renditions.len(), snapshot.audio.renditions.len()),
			(1, 1),
			"the catalog keeps the finished tracks"
		);
	}
}

#[tokio::test(start_paused = true)]
async fn import_export_import_roundtrip() {
	let data = include_bytes!("test_data/bbb.ts");

	// Import the fixture into a broadcast.
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	let buf = BytesMut::from(&data[..]);
	import.decode_at(&buf, None).unwrap();
	let _finished = import.finish().unwrap();

	// Re-export to TS. `import` and `catalog` stay alive so the exporter can
	// subscribe to the finished, retained tracks.
	let mut exporter =
		crate::container::ts::export_test::open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
			.await
			.unwrap()
			.with_replay();
	let mut out = BytesMut::new();
	while let Ok(res) = kio::clock::timeout(DRAIN, exporter.next()).await {
		match res.expect("exporter error") {
			Some(frame) => out.extend_from_slice(&frame.payload),
			None => break,
		}
	}

	assert!(!out.is_empty(), "exporter produced no TS");
	assert_eq!(out.len() % 188, 0, "exported TS not packet-aligned");

	// The re-exported TS must demux back into the same track layout.
	let roundtrip = import_ts(&out);
	assert_eq!(roundtrip.video.renditions.len(), 1, "round-trip lost the video track");
	assert_eq!(roundtrip.audio.renditions.len(), 1, "round-trip lost the audio track");
}

/// Each packet of `ts` with the program clock it arrives at, counted from the first PCR.
fn timed(ts: &[u8]) -> impl Iterator<Item = (std::time::Duration, &[u8; 188])> {
	let mut first = None;
	let mut now = std::time::Duration::ZERO;
	ts.as_chunks::<188>().0.iter().map(move |pkt| {
		if let Some(pcr) = pcr(pkt) {
			let first = *first.get_or_insert(pcr);
			now = std::time::Duration::from_nanos((pcr - first) * 1_000 / 27);
		}
		(now, pkt)
	})
}

/// `ts` with the PES on `pid` suppressed from its first PES start at or after `from` to its
/// first at or after `to`, as an encoder whose one input died behind a running mux emits it.
///
/// A suppressed packet that carried the PCR keeps it in an adaptation-only packet, every
/// other one becomes null stuffing so the mux rate holds, and the counters after the gap are
/// renumbered so continuity stays legal.
fn suppress(ts: &[u8], pid: u16, from: std::time::Duration, to: std::time::Duration) -> Vec<u8> {
	let mut null = [0xff; 188];
	null[..4].copy_from_slice(&[0x47, 0x1f, 0xff, 0x10]);

	let mut out = Vec::with_capacity(ts.len());
	let (mut active, mut done) = (false, false);
	let (mut last_cc, mut dropped) = (0, 0u8);
	for (now, pkt) in timed(ts) {
		let mut pkt = *pkt;
		if packet_pid(&pkt) == pid {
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

/// What #3489 measured before MoQ saw the stimulus: the same packets and PCRs as `ts`, and
/// not one continuity error the fixture didn't already have.
fn assert_legal(ts: &[u8], stimulus: &[u8]) {
	assert_eq!(ts.len(), stimulus.len(), "the mux rate moved");
	let clocks = |ts: &[u8]| ts.as_chunks::<188>().0.iter().filter_map(pcr).collect::<Vec<_>>();
	assert_eq!(clocks(ts), clocks(stimulus), "a PCR went missing");
	let errors = |ts: &[u8]| {
		let mut last = std::collections::HashMap::new();
		let mut errors = std::collections::BTreeMap::<u16, usize>::new();
		for pkt in ts.as_chunks::<188>().0 {
			let pid = packet_pid(pkt);
			if pid == 0x1fff || pkt[3] & 0x10 == 0 {
				continue;
			}
			let cc = pkt[3] & 0x0f;
			if last.insert(pid, cc).is_some_and(|previous| cc != (previous + 1) & 0x0f) {
				*errors.entry(pid).or_default() += 1;
			}
		}
		errors
	};
	assert_eq!(errors(ts), errors(stimulus), "the stimulus broke continuity");
}

/// Import `ts` with an `mpegts` catalog, snapshotting the stats once the program clock
/// reaches each of `at`, and once more at the end of the input.
fn sample(ts: &[u8], at: &[std::time::Duration]) -> Vec<crate::container::ts::stats::Snapshot> {
	let _clock = crate::clock::mock();
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let _catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default()
			.with_catalog(crate::catalog::hang::Catalog::<crate::container::ts::Ext>::default()),
	)
	.unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, _catalog.reserve());

	let mut samples = Vec::new();
	let mut done = 0;
	for &at in at {
		let end = 188
			* timed(ts)
				.position(|(now, _)| now >= at)
				.expect("the fixture reaches it");
		import.decode_at(&ts[done..end], None).unwrap();
		samples.push(import.stats());
		done = end;
	}
	import.decode_at(&ts[done..], None).unwrap();
	samples.push(import.stats());
	samples
}

/// #3489's stimulus: `pid` goes quiet between `from` and `to` while its PCR and continuity stay
/// legal. Its row stops counting and its silence grows with the program clock, where the
/// unmodified fixture keeps counting; `peer` keeps delivering throughout; and the row counts
/// again once the PID returns.
fn assert_stalls(fixture: &[u8], pid: u16, track: &str, peer: u16, from: f64, to: f64) {
	use std::time::Duration;

	let stimulus = suppress(fixture, pid, Duration::from_secs_f64(from), Duration::from_secs_f64(to));
	assert_legal(fixture, &stimulus);

	let at = [Duration::from_secs_f64(from + 0.4), Duration::from_secs_f64(to - 0.2)];
	let control = sample(fixture, &at);
	assert!(
		control[1].streams[&pid].units > control[0].streams[&pid].units,
		"the unmodified fixture delivers on {pid:#x} across the window"
	);

	let samples = sample(&stimulus, &at);
	let [early, late, end] = [&samples[0], &samples[1], &samples[2]].map(|s| s.streams[&pid].clone());
	assert_eq!(early.track, track);
	assert!(early.units > 0, "{pid:#x} delivered before it went quiet");
	assert_eq!(late.units, early.units, "{pid:#x} stopped counting");

	let (early_quiet, late_quiet) = (early.quiet.unwrap(), late.quiet.unwrap());
	assert!(
		early_quiet >= Duration::from_millis(350),
		"{pid:#x} has been quiet since the window opened: {early_quiet:?}"
	);
	let grew = late_quiet - early_quiet;
	let elapsed = at[1] - at[0];
	assert!(
		grew.abs_diff(elapsed) <= Duration::from_millis(50),
		"the silence grows with the program clock: {grew:?} over {elapsed:?}"
	);

	let (peer_early, peer_late) = (&samples[0].streams[&peer], &samples[1].streams[&peer]);
	assert!(peer_late.units > peer_early.units, "{peer:#x} kept delivering");
	assert!(
		peer_late.quiet.unwrap() < Duration::from_millis(200),
		"{peer:#x} is not quiet: {:?}",
		peer_late.quiet
	);

	assert!(end.units > late.units, "{pid:#x} counts again once it returns");
	assert!(end.quiet.unwrap() < late_quiet, "{pid:#x} is no longer as quiet");
}

/// Video carrying the program's PCR, the layout #3489 measured: the suppressed PID still
/// drives the clock its own silence is measured on.
#[test]
fn import_reports_a_silent_video_pid() {
	let data = include_bytes!("test_data/scte35/bbb5s.ts");
	assert_stalls(data, 0x100, ".hev1", 0x101, 1.5, 3.5);
}

/// One of two MP2 programs goes quiet behind a dedicated PCR PID.
#[test]
fn import_reports_a_silent_audio_pid() {
	let data = include_bytes!("test_data/scte35/kyrion_dirtystart.ts");
	assert_stalls(data, 0x101, ".mp2", 0x102, 1.5, 3.5);
}

/// SCTE-35 is sparse, so its row reports the silence and leaves the verdict to the caller.
#[test]
fn import_reports_a_silent_scte35_pid() {
	let data = include_bytes!("test_data/scte35/kyrion_dirtystart.ts");
	assert_stalls(data, 0x14d, ".ts", 0x100, 2.5, 3.5);
}

/// Every PID reports a row: each elementary stream the importer carries, decoded, whole PES
/// (MPEG-2 video among them) and sections alike, has delivered, and each PID no table claims
/// (an ATSC capture's CAT, PSIP base PID and its private PIDs) counts what it dropped. An SI
/// PID has a row only for the sections it sent before the program clock could place them, as
/// ffmpeg leads with its SDT.
#[test]
fn import_reports_every_elementary_stream() {
	for (data, rows) in [
		(
			&include_bytes!("test_data/kyrion_mpeg2av_ac3.ts")[..],
			&[
				(0x0001, ""),
				(0x100, ".ts"),
				(0x101, ".ac3"),
				(0x102, ".mp2"),
				(0x14d, ".ts"),
				(0x1fd0, ""),
				(0x1fd1, ""),
				(0x1ffb, ""),
			][..],
		),
		(
			&include_bytes!("test_data/scte35/bbb5s.ts")[..],
			&[(0x11, ".si"), (0x21, ".ts"), (0x100, ".hev1"), (0x101, ".opus")][..],
		),
	] {
		let mut stats = sample(data, &[]).pop().unwrap();
		let tracks: Vec<(u16, &str)> = stats.streams.iter().map(|(&pid, s)| (pid, s.track.as_str())).collect();
		assert_eq!(tracks, rows);
		if let Some(sdt) = stats.streams.remove(&0x11) {
			assert_eq!((sdt.units, sdt.unplaced), (0, 1), "{sdt:?}");
		}
		for (pid, stream) in &stats.streams {
			if stream.track.is_empty() {
				assert_eq!(stream.class, super::stats::Class::Data, "{pid:#x}: {stream:?}");
				assert!(stream.refused > 0 && stream.units == 0, "{pid:#x}: {stream:?}");
				continue;
			}
			assert!(stream.units > 0, "{pid:#x} delivered nothing: {stream:?}");
			assert!(stream.quiet.is_some(), "{pid:#x} has no program clock: {stream:?}");
		}
	}
}
