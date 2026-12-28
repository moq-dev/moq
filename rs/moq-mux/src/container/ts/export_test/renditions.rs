//! Renditions that move, fail, or leave the catalog mid-export.

use super::*;

/// Packets whose continuity counter does not follow the last one on their PID, other than
/// those flagging a discontinuity.
fn continuity_errors(frames: &[Frame]) -> usize {
	let mut last = std::collections::HashMap::new();
	let mut errors = 0;
	for packet in frames.iter().flat_map(|f| f.payload.as_chunks::<188>().0.iter()) {
		let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
		// Only a packet carrying payload advances the counter.
		if pid == 0x1fff || packet[3] & 0x10 == 0 {
			continue;
		}
		let counter = packet[3] & 0x0f;
		let flagged = packet[3] & 0x20 != 0 && packet[4] > 0 && packet[5] & 0x80 != 0;
		if let Some(previous) = last.insert(pid, counter)
			&& !flagged
			&& counter != (previous + 1) & 0x0f
		{
			errors += 1;
		}
	}
	errors
}

/// An imported video whose decoder changed keeps its source PID for an export joining afterwards,
/// in both catalog formats: `mpegts.tracks` names the track, which only hang keeps apart from the
/// rendition.
#[tokio::test(start_paused = true)]
async fn an_imported_decoder_change_keeps_the_source_pid() {
	use crate::catalog::CatalogFormat;
	use crate::container::test_util::{IDR, Moving, SPS};

	const PID: u16 = 0x0321;
	let mut mux = crate::container::ts::fixture::Mux::default();
	mux.pat(&[(1, 0x20)]);
	mux.pmt(0x20, 1, PID, &[(StreamType::H264 as u8, PID)], 0);
	let mut ts = mux.bytes();
	for i in 0..60u64 {
		let sps = if i < 30 { SPS } else { Moving::MAIN_SPS };
		let unit: Vec<u8> = [SC, sps, SC, PPS, SC, IDR].concat();
		let pts = 90_000 + i * 3_600;
		ts.extend(crate::container::ts::import::test::video_pes(
			PID, i as u8, pts, None, &unit,
		));
	}

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut import = crate::container::ts::Import::new(broadcast, catalog.reserve());
	import.decode_at(&ts, None).unwrap();
	let _finished = import.finish().unwrap();
	catalog.finish().unwrap();

	let snapshot = catalog.snapshot();
	let (id, config) = snapshot.video.renditions.iter().next().unwrap();
	let track = config.track.as_deref().expect("the decoder change moved the track");
	assert_ne!(track, id);
	assert_eq!(snapshot.ext.mpegts.tracks.keys().collect::<Vec<_>>(), [track]);

	for format in [CatalogFormat::Hang, CatalogFormat::Msf] {
		let source = crate::source::announced(&consumer).await;
		let mut export = open_ts(source, format, RECORDING_MAX_AGE)
			.await
			.unwrap()
			.with_replay()
			.with_tracks([super::super::TrackFilter::Pid(PID)]);
		let (frames, end) = drain_to_end(&mut export).await;
		end.unwrap();
		let bytes: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
		let mut reader = TsPacketReader::new(Cursor::new(bytes));
		let mut pids = Vec::new();
		while let Some(packet) = reader.read_ts_packet().unwrap() {
			if let Some(TsPayload::Pmt(pmt)) = packet.payload {
				pids.extend(pmt.es_info.iter().map(|es| es.elementary_pid.as_u16()));
			}
		}
		assert!(
			!pids.is_empty() && pids.iter().all(|pid| *pid == PID),
			"{format:?}: {pids:?}"
		);
	}
}

/// The output of an export reading the [`Moving`](crate::container::test_util::Moving)
/// rendition's track `a` up to frame `read`, before the catalog moves the rendition to `track`
/// in `broadcast` described by `sps`. Both tracks run on to frame 120 in step, the new one from
/// frame `start`, marked 0xb0 before frame 60, a keyframe two seconds in, and 0xb1 from it.
async fn moved_export(
	(start, read): (u64, u64),
	(track, broadcast, sps): (&str, Option<&str>, &'static [u8]),
) -> Vec<Frame> {
	use crate::container::test_util::{Moving, marked_frame};

	let mut moving = Moving::new();
	let mut export = open_export(moving.source().await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	let write = |moving: &mut Moving, i: u64, mark: u8| {
		moving.a.write(marked_frame(i, mark)).unwrap();
		let next = match broadcast {
			None => &mut moving.b,
			Some(_) => &mut moving.other,
		};
		if i >= start {
			let mark = if i < 60 { 0xb0 } else { 0xb1 };
			next.write(marked_frame(i, mark)).unwrap();
		}
	};
	for i in 0..read {
		write(&mut moving, i, 0xa1);
	}
	let mut frames = drain_frames(&mut export).await;

	moving.point(track, broadcast, sps);
	frames.extend(drain_frames(&mut export).await);
	for i in read..120 {
		write(&mut moving, i, 0xa2);
		frames.extend(drain_frames(&mut export).await);
	}
	match broadcast {
		None => moving.b.finish_in_place().unwrap(),
		Some(_) => moving.other.finish_in_place().unwrap(),
	}
	moving.catalog.finish().unwrap();
	let (rest, end) = drain_to_end(&mut export).await;
	frames.extend(rest);
	end.unwrap();
	frames
}

/// A rendition the catalog moves to another track, in its broadcast or a sibling one, goes on
/// out of the PID the PMT announced, with that track's media and none of the one it left. The
/// continuity counters and the PCR clock run on through the move. Its
/// parameter sets ride in-band, so the new track may carry another SPS.
#[tokio::test(start_paused = true)]
async fn a_moved_rendition_continues_on_its_pid() {
	use crate::container::test_util::{Moving, marks};

	for (track, broadcast, sps) in [("b", None, Moving::MAIN_SPS), ("a", Some("other"), SPS)] {
		let frames = moved_export((60, 45), (track, broadcast, sps)).await;
		let ts: Vec<u8> = frames.iter().flat_map(|f| f.payload.iter().copied()).collect();
		let video = reassemble_video(&ts, StreamType::H264);
		let expected: Vec<u8> = [vec![0xa1; 45], vec![0xb1; 60]].concat();
		assert_eq!(marks(&video), expected, "moved to {track} in {broadcast:?}");
		assert_eq!(
			video.windows(4).any(|w| w == &Moving::MAIN_SPS[..4]),
			sps == Moving::MAIN_SPS,
			"the new track's parameter sets go out in-band"
		);
		assert_eq!(continuity_errors(&frames), 0);
		assert_skip_discontinuity(&frames, 0);
		assert!(
			pmts(&frames).iter().all(|(version, _)| *version == 0),
			"the PMT stays as announced"
		);
	}
}

/// AAC's ADTS headers are written from the announced configuration as its frames go out, so
/// a move to an AAC track configured differently is refused rather than framing the old
/// track's queued frames as the new one's.
#[tokio::test(start_paused = true)]
async fn a_rendition_moved_to_another_aac_configuration_fails() {
	moved_aac_configuration(false).await;
	moved_aac_configuration(true).await;
}

async fn moved_aac_configuration(reselect: bool) {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut old = aac_rendition(&mut broadcast, &mut catalog, "main");
	let track = broadcast
		.create_track("next", hang::container::track_info(hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut next = Producer::new(track, HangWire::legacy(Kind::Data));

	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	let mut language = |code: &str| {
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.get_mut("main").unwrap().lang = Some(code.into());
	};
	if reselect {
		language("eng");
		export = export.with_tracks([super::super::TrackFilter::Language {
			kind: None,
			code: "eng".into(),
		}]);
	}
	for ms in (0..200).step_by(20) {
		write_aac(&mut old, ms);
	}
	if reselect {
		// Switch away and back while the original frames still wait behind the delay.
		poll_frames(&mut export);
		assert!(old.demand().wanted());
		language("fra");
		poll_frames(&mut export);
		assert!(!old.demand().wanted());
	} else {
		assert!(!drain_frames(&mut export).await.is_empty(), "the PMT went out");
	}

	{
		let mut guard = catalog.modify(None).unwrap();
		let config = guard.audio.renditions.get_mut("main").unwrap();
		config.lang = Some("eng".into());
		config.track = Some("next".to_string());
		config.sample_rate = 44_100;
		config.description = Some(Bytes::from_static(&[0x12, 0x10]));
	}
	write_aac(&mut next, 200);
	let err = kio::clock::timeout(DRAIN, async {
		loop {
			if let Err(err) = export.next().await {
				break err;
			}
		}
	})
	.await
	.expect("the export reads the catalog update");
	assert!(err.to_string().contains("'main' moved to a track"), "{err}");
}

/// A track that leaves the catalog after the PMT is read to its own end rather than
/// refused as a layout change. A publisher retires a rendition as its track ends, and
/// that catalog update can land before the track's last frames and its finish do, so
/// this retires the rendition first: the order in which the old check misread a clean
/// end as a removed track.
#[tokio::test(start_paused = true)]
async fn a_track_leaving_the_catalog_is_read_to_its_end() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut kept = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	let mut leaving = aac_rendition(&mut broadcast, &mut catalog, "b.aac");

	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	for ms in (0..200).step_by(20) {
		write_aac(&mut kept, ms);
		write_aac(&mut leaving, ms);
	}
	// The program tables are built from the first frames, without waiting out the delay that
	// would make the rest late.
	let mut frames = poll_frames(&mut export);

	catalog.modify(None).unwrap().audio.renditions.remove("b.aac");
	for ms in (200..300).step_by(20) {
		write_aac(&mut kept, ms);
		write_aac(&mut leaving, ms);
	}
	let _finished = leaving.finish().unwrap();
	for ms in (300..400).step_by(20) {
		write_aac(&mut kept, ms);
	}
	let _finished = kept.finish().unwrap();
	catalog.finish().unwrap();

	let (rest, end) = drain_to_end(&mut export).await;
	end.expect("a track leaving the catalog is not a layout change");
	frames.extend(rest);
	assert_eq!(pes_count(&frames), 20 + 15, "every frame of both tracks went out");
}

/// A rendition whose track fails ends alone while another still reads, and a replacement the
/// publisher lists joins the program, as `moq import capture` publishes a reopened microphone.
#[tokio::test(start_paused = true)]
async fn a_failed_rendition_is_replaced_while_the_rest_plays_on() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let mut kept = aac_rendition(&mut broadcast, &mut catalog, "kept.aac");
	let mut failing = aac_rendition(&mut broadcast, &mut catalog, "0.aac");

	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	for ms in (0..200).step_by(20) {
		write_aac(&mut kept, ms);
		write_aac(&mut failing, ms);
	}
	let mut frames = poll_frames(&mut export);

	// The failed track stays listed while its retained groups drain, as a capture's does.
	drop(failing);
	for ms in (200..300).step_by(20) {
		write_aac(&mut kept, ms);
	}
	frames.extend(poll_frames(&mut export));
	let mut replacement = aac_rendition(&mut broadcast, &mut catalog, "1.aac");
	for ms in (300..400).step_by(20) {
		write_aac(&mut kept, ms);
		write_aac(&mut replacement, ms);
	}
	catalog.modify(None).unwrap().audio.renditions.remove("0.aac");
	let _finished = kept.finish().unwrap();
	let _finished = replacement.finish().unwrap();
	catalog.finish().unwrap();

	let (rest, end) = drain_to_end(&mut export).await;
	end.expect("a failed rendition with others still playing does not end the export");
	frames.extend(rest);
	assert_eq!(
		pes_count(&frames),
		20 + 10 + 5,
		"every frame of all three tracks went out"
	);
}

/// A video that fails before supplying its codec configuration leaves the program to the audio,
/// which plays on without it.
#[tokio::test(start_paused = true)]
async fn a_track_failing_before_its_config_leaves_the_header_to_the_rest() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(&mut broadcast, crate::catalog::Config::default()).unwrap();
	let vtrack = broadcast
		.create_track("0.avc3", hang::container::track_info(hang::catalog::PRIORITY.video))
		.unwrap();
	let mut cfg = VideoConfig::new(H264 {
		profile: 0x42,
		constraints: 0xc0,
		level: 0x1f,
		in_band: true,
	});
	cfg.container = Container::Legacy;
	catalog
		.modify(None)
		.unwrap()
		.video
		.renditions
		.insert("0.avc3".to_string(), cfg);
	let video = Producer::new(vtrack, HangWire::legacy(crate::container::Kind::Data));
	let mut audio = aac_rendition(&mut broadcast, &mut catalog, "0.aac");

	let mut export = open_export(crate::source::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap()
		.with_replay();
	for ms in (0..100).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let mut frames = poll_frames(&mut export);
	assert_eq!(pes_count(&frames), 0, "the program waits on the video's config");

	drop(video);
	for ms in (100..200).step_by(20) {
		write_aac(&mut audio, ms);
	}
	let _finished = audio.finish().unwrap();
	catalog.finish().unwrap();

	let (rest, end) = drain_to_end(&mut export).await;
	end.expect("a video failing before its config does not end the export");
	frames.extend(rest);
	assert_eq!(pes_count(&frames), 10, "every audio frame went out");
	let listed: Vec<_> = pmts(&frames).into_iter().map(|(_, types)| types).collect();
	assert!(!listed.is_empty(), "the program went out");
	assert!(
		listed.iter().all(|types| *types == [StreamType::AdtsAac]),
		"the PMT lists only the audio: {listed:?}"
	);
}

/// A same-PID catalog takeover can park the replacement behind the old track's final zero-delay
/// slot. The old track must be retired, the parked frame muxed, and only then may the export end.
#[tokio::test(start_paused = true)]
async fn zero_delay_same_pid_takeover_flushes_the_parked_replacement() {
	const PID: u16 = 0x101;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut old = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert("a.aac".into(), tscat::Track::new(PID));
	let mut export = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		Duration::ZERO,
	)
	.await
	.unwrap();
	// The first frame builds the PMT and leaves A's final slot open.
	write_aac(&mut old, 0);
	let mut out = poll_frames(&mut export);
	let _old = old.finish().unwrap();

	let track = broadcast
		.create_track("b.aac", hang::container::track_info(::hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut new = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.remove("a.aac");
		let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = Container::Legacy;
		snapshot.audio.renditions.insert("b.aac".into(), config);
		snapshot.ext.mpegts.tracks.remove("a.aac");
		snapshot
			.ext
			.mpegts
			.tracks
			.insert("b.aac".into(), tscat::Track::new(PID));
	}
	write_aac(&mut new, 0);
	let _new = new.finish().unwrap();
	catalog.finish().unwrap();

	let mut ended = false;
	for _ in 0..8 {
		match export.poll_next(&kio::Waiter::noop()) {
			std::task::Poll::Ready(Ok(Some(frame))) => out.push(frame),
			std::task::Poll::Ready(Ok(None)) => {
				ended = true;
				break;
			}
			std::task::Poll::Ready(Err(err)) => panic!("the replacement failed: {err}"),
			std::task::Poll::Pending => panic!("the replacement stalled with a no-op waiter"),
		}
	}
	assert!(ended, "the replacement must end cleanly");
	let starts = out
		.iter()
		.flat_map(|frame| frame.payload.as_chunks::<188>().0)
		.filter(|packet| {
			let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
			pid == PID && packet[1] & 0x40 != 0
		})
		.count();
	assert_eq!(starts, 2, "both same-slot frames must be emitted");
}

/// Each replacement waits its turn on the reused PID. A single forced flush must therefore let
/// `settle` retire and unpark the whole chain, rather than ending after the first takeover.
#[tokio::test(start_paused = true)]
async fn zero_delay_same_pid_takeover_drains_a_chain() {
	const PID: u16 = 0x101;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut old = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert("a.aac".into(), tscat::Track::new(PID));
	let mut export = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		Duration::ZERO,
	)
	.await
	.unwrap();
	write_aac(&mut old, 0);
	let mut out = poll_frames(&mut export);
	let _old = old.finish().unwrap();

	let make = |broadcast: &mut moq_net::broadcast::Producer, name: &str| {
		let track = broadcast
			.create_track(name, hang::container::track_info(::hang::catalog::PRIORITY.audio))
			.unwrap();
		Producer::new(track, HangWire::legacy(crate::container::Kind::Data))
	};
	let mut middle = make(&mut broadcast, "b.aac");
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.remove("a.aac");
		let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = Container::Legacy;
		snapshot.audio.renditions.insert("b.aac".into(), config);
		snapshot.ext.mpegts.tracks.remove("a.aac");
		snapshot
			.ext
			.mpegts
			.tracks
			.insert("b.aac".into(), tscat::Track::new(PID));
	}
	write_aac(&mut middle, 0);
	let _middle = middle.finish().unwrap();
	out.extend(poll_frames(&mut export));

	let mut newest = make(&mut broadcast, "c.aac");
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.remove("b.aac");
		let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = Container::Legacy;
		snapshot.audio.renditions.insert("c.aac".into(), config);
		snapshot.ext.mpegts.tracks.remove("b.aac");
		snapshot
			.ext
			.mpegts
			.tracks
			.insert("c.aac".into(), tscat::Track::new(PID));
	}
	write_aac(&mut newest, 0);
	let _newest = newest.finish().unwrap();
	catalog.finish().unwrap();

	let mut ended = false;
	for _ in 0..12 {
		match export.poll_next(&kio::Waiter::noop()) {
			std::task::Poll::Ready(Ok(Some(frame))) => out.push(frame),
			std::task::Poll::Ready(Ok(None)) => {
				ended = true;
				break;
			}
			std::task::Poll::Ready(Err(err)) => panic!("the replacement chain failed: {err}"),
			std::task::Poll::Pending => panic!("the replacement chain stalled with a no-op waiter"),
		}
	}
	assert!(ended, "the replacement chain must end cleanly");
	let starts = out
		.iter()
		.flat_map(|frame| frame.payload.as_chunks::<188>().0)
		.filter(|packet| {
			let pid = u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2]);
			pid == PID && packet[1] & 0x40 != 0
		})
		.count();
	assert_eq!(starts, 3, "every same-slot replacement must be emitted");
}

/// An empty replacement still needs the old tail to flush, but has no parked media that can
/// prevent the normal SI tail and EOF sequence.
#[tokio::test(start_paused = true)]
async fn zero_delay_empty_same_pid_replacement_ends_after_the_old_tail() {
	const PID: u16 = 0x101;
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut old = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert("a.aac".into(), tscat::Track::new(PID));
	let mut export = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		Duration::ZERO,
	)
	.await
	.unwrap();
	write_aac(&mut old, 0);
	let mut out = poll_frames(&mut export);
	let _old = old.finish().unwrap();
	let track = broadcast
		.create_track("b.aac", hang::container::track_info(::hang::catalog::PRIORITY.audio))
		.unwrap();
	let empty = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.remove("a.aac");
		let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = Container::Legacy;
		snapshot.audio.renditions.insert("b.aac".into(), config);
		snapshot.ext.mpegts.tracks.remove("a.aac");
		snapshot
			.ext
			.mpegts
			.tracks
			.insert("b.aac".into(), tscat::Track::new(PID));
	}
	let _empty = empty.finish().unwrap();
	catalog.finish().unwrap();
	let mut ended = false;
	for _ in 0..8 {
		match export.poll_next(&kio::Waiter::noop()) {
			std::task::Poll::Ready(Ok(Some(frame))) => out.push(frame),
			std::task::Poll::Ready(Ok(None)) => {
				ended = true;
				break;
			}
			std::task::Poll::Ready(Err(err)) => panic!("the empty replacement failed: {err}"),
			std::task::Poll::Pending => panic!("the empty replacement stalled with a no-op waiter"),
		}
	}
	assert!(ended, "an empty replacement must end cleanly");
	assert!(!out.is_empty(), "the old tail and SI must still be emitted");
}

/// A delayed export cannot force the parked takeover out early. It remains pending until its
/// media clock reaches the old slot, then drains the replacement and ends.
#[tokio::test(start_paused = true)]
async fn delayed_same_pid_takeover_waits_for_the_clock() {
	use std::task::Poll;
	const PID: u16 = 0x101;
	let delay = Duration::from_millis(500);
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = crate::catalog::Producer::new(
		&mut broadcast,
		crate::catalog::Config::default().with_catalog(crate::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut old = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	catalog
		.modify(None)
		.unwrap()
		.ext
		.mpegts
		.tracks
		.insert("a.aac".into(), tscat::Track::new(PID));
	let mut export = open_ts(
		crate::source::announced(&consumer).await,
		crate::catalog::CatalogFormat::Hang,
		delay,
	)
	.await
	.unwrap();
	write_aac(&mut old, 0);
	assert!(matches!(export.poll_next(&kio::Waiter::noop()), Poll::Pending));
	let _old = old.finish().unwrap();
	let track = broadcast
		.create_track("b.aac", hang::container::track_info(::hang::catalog::PRIORITY.audio))
		.unwrap();
	let mut new = Producer::new(track, HangWire::legacy(crate::container::Kind::Data));
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.audio.renditions.remove("a.aac");
		let mut config = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		config.description = Some(Bytes::from_static(&[0x11, 0x90]));
		config.container = Container::Legacy;
		snapshot.audio.renditions.insert("b.aac".into(), config);
		snapshot.ext.mpegts.tracks.remove("a.aac");
		snapshot
			.ext
			.mpegts
			.tracks
			.insert("b.aac".into(), tscat::Track::new(PID));
	}
	write_aac(&mut new, 0);
	let _new = new.finish().unwrap();
	catalog.finish().unwrap();
	assert!(matches!(export.poll_next(&kio::Waiter::noop()), Poll::Pending));
	let start = kio::clock::now();
	let first = export.next().await.unwrap().expect("the delayed tail");
	assert!(
		start.elapsed() >= delay / 2,
		"the delayed export emitted before its clock: {first:?}"
	);
	while export.next().await.unwrap().is_some() {}
}
