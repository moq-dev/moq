//! Tests for the MPEG-TS exporter.
//!
//! AAC audio is framed as ADTS (MP2/AC-3 pass through as whole frames); video
//! is normalized to length-prefixed NALU by
//! `ExportSource` and rewritten to Annex-B by the muxer (re-injecting the
//! parameter sets on keyframes). These build a synthetic broadcast, export to
//! TS, and re-parse with the test reader in `support/ts_reader.rs`.

use crate::support::PCR_INTERVAL;
use crate::support::ts_export::*;
use crate::support::ts_fixture::length_prefixed;
use ::hang::catalog::{AAC, AudioConfig, Container, H264, VideoConfig};
use bytes::{Bytes, BytesMut};
use moq_mux::catalog::hang::Wire as HangWire;
use moq_mux::container::ts::Export;
use moq_mux::container::{Frame, Producer, ts as tscat};
use moq_net::Timestamp;
use std::time::Duration;

/// A timeline that starts before its zero backs the PCR off through the 33-bit wrap instead
/// of saturating at zero: the grid step stays uniform from the very first slot (saturation
/// would emit 0 then 0 again).
#[tokio::test(start_paused = true)]
async fn export_pcr_wraps_below_zero_at_start() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

	let track = broadcast
		.create_track(
			broadcast.unique_name(".aac"),
			hang::container::track_info(::hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	{
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.name().to_string(), cfg);
	}
	let mut producer = Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data));
	// One group, so the exporter joining at the live edge reads it from the frame decoding at
	// zero, whose last byte has to arrive a drain before then, in the slot before slot 0.
	for i in 0..4u64 {
		producer
			.write({
				let mut value = Frame::new(
					Timestamp::from_micros(i * 20_000).unwrap(),
					Bytes::from_static(&[0x01, 0x02, 0x03, 0x04]),
				);
				value.keyframe = i == 0;
				value
			})
			.unwrap();
	}
	let _finished = producer.finish().unwrap();

	let mut exporter = open_export(crate::support::announced(&consumer).await, RECORDING_MAX_AGE)
		.await
		.unwrap();
	// Every slot up to the last decode time, the clock laying them out at theirs.
	let mut frames = Vec::new();
	while let Ok(Ok(Some(frame))) = kio::clock::timeout(DRAIN, exporter.next()).await {
		let clock = exporter.clock().unwrap().as_micros().unwrap() as i128;
		frames.push((frame, clock));
	}
	// The clock runs its origin ahead of the stamps, which a frame past the media's zero shows.
	let (last, clock) = frames.last().unwrap();
	let stamp = last.timestamp.as_micros().unwrap() as i128;
	assert!(stamp > 0, "the output reaches past the media's zero");
	let origin = clock - stamp;

	// A slot's clock packets lead the frame carrying that slot's bytes, and the
	// frame's clock is the slot boundary so the caller's pacer delivers the clock at the
	// time it asserts; its stamp is that time, or the media's zero for a slot before it.
	let mut pcrs: Vec<u64> = Vec::new();
	for (i, (frame, clock)) in frames.iter().enumerate() {
		assert_packet_aligned(&frame.payload);
		let mut head = None;
		for packet in frame.payload.chunks(188) {
			// adaptation-field-only packets (adaptation_field_control == 0b10) are the clock.
			if packet[3] & 0x30 != 0x20 {
				break;
			}
			assert_eq!(packet[5], 0x10, "PCR_flag alone, at {i}");
			// The six reserved bits between base and extension are ones (ISO 13818-1);
			// the crate's serializer writes zeros here, which is why the packet is
			// laid out by hand.
			assert_eq!(packet[10] & 0x7e, 0x7e, "reserved bits must be ones, at {i}");
			let base = (u64::from(packet[6]) << 25)
				| (u64::from(packet[7]) << 17)
				| (u64::from(packet[8]) << 9)
				| (u64::from(packet[9]) << 1)
				| u64::from(packet[10] >> 7);
			pcrs.push(base);
			head = Some(base);
		}
		// The frame is paced at the slot its last leading clock asserts (plus the
		// slot of slack), which is the newest slot that has begun by then.
		let Some(base) = head else { continue };
		let media = clock - origin;
		assert_eq!(
			frame.timestamp.as_micros().unwrap() as i128,
			media.max(0),
			"stamp at {i}"
		);
		let slot_ticks = media.div_euclid(25_000) * 25_000 * 90 / 1_000;
		let asserted = (slot_ticks as u64).wrapping_sub(2250) & WIRE;
		assert_eq!(base, asserted, "pacing off value, at {i}");
	}

	const WIRE: u64 = (1 << 33) - 1;
	assert!(pcrs.len() >= 2, "expected at least two grid slots, got {pcrs:?}");
	// The slot before slot 0 minus one 2250-tick slot, mod 2^33.
	assert_eq!(
		pcrs[0],
		WIRE - 4499,
		"the slot before 0 backs off through the wrap: {pcrs:?}"
	);
	// Every step is exactly one 25 ms slot (2250 ticks) in the circular clock.
	for (i, w) in pcrs.windows(2).enumerate() {
		assert_eq!(w[1].wrapping_sub(w[0]) & WIRE, 2250, "step off the grid at {i}: {w:?}");
	}
}

/// A description-less catalog selects ADTS, so raw AAC is refused before it can be mislabeled.
#[tokio::test(start_paused = true)]
async fn description_less_aac_refuses_raw_payloads() {
	for (profile, channel_count, refusal) in [(2, 7, "ADTS header truncated"), (5, 2, "ADTS header truncated")] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();

		let track = broadcast
			.create_track(
				broadcast.unique_name(".aac"),
				hang::container::track_info(::hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		let mut cfg = AudioConfig::new(AAC { profile }, 48_000, channel_count);
		cfg.container = Container::Legacy;
		catalog
			.modify(None)
			.unwrap()
			.audio
			.renditions
			.insert(track.name().to_string(), cfg);

		let mut producer = Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data));
		producer
			.write({
				let mut value = Frame::new(Timestamp::from_millis(0).unwrap(), Bytes::from_static(&[0x01, 0x02]));
				value.keyframe = true;
				value
			})
			.unwrap();
		let _finished = producer.finish().unwrap();

		let mut exporter = open_export(crate::support::announced(&consumer).await, std::time::Duration::ZERO)
			.await
			.unwrap();
		let err = loop {
			match kio::clock::timeout(DRAIN, exporter.next()).await {
				Ok(Ok(Some(_))) => continue,
				Ok(Ok(None)) => panic!("export completed; expected a refusal naming {refusal}"),
				Ok(Err(e)) => break e,
				Err(_) => panic!("export neither errored nor completed"),
			}
		};
		assert!(err.to_string().contains(refusal), "expected {refusal}, got: {err}");
	}
}

/// An SI PID that equals the PMT PID would interleave tables with the program map.
#[tokio::test(start_paused = true)]
async fn export_rejects_si_pid_on_the_pmt() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = moq_mux::catalog::Producer::new(
		&mut broadcast,
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let track = broadcast
		.create_track(
			broadcast.unique_name(".aac"),
			hang::container::track_info(::hang::catalog::PRIORITY.audio),
		)
		.unwrap();
	let name = track.name().to_string();
	{
		let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
		cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
		cfg.container = Container::Legacy;
		let mut guard = catalog.modify(None).unwrap();
		guard.audio.renditions.insert(name, cfg);
		guard.ext.mpegts.program = Some({
			let mut value = tscat::Program::default();
			value.transport_stream_id = 1;
			value.program_number = 1;
			value.pmt_pid = 0x1000;
			value
		});
		guard.ext.mpegts.si.entry(0x1000).or_default().insert(0x42, {
			let mut value = tscat::SiEntry::default();
			value.track = "si".to_string();
			value.interval = Some(Duration::from_secs(2));
			value
		});
	}
	let _producer = Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data));

	let mut exporter = open_ts(
		crate::support::announced(&consumer).await,
		moq_mux::catalog::CatalogFormat::Hang,
		RECORDING_MAX_AGE,
	)
	.await
	.unwrap();
	let err = exporter
		.next()
		.await
		.expect_err("an SI PID on the PMT must fail the export");
	assert!(
		err.to_string().contains("mpegts.si PID"),
		"expected a PID collision, got {err}"
	);
}

/// An SI PID that equals an elementary-stream PID would interleave tables with media.
#[tokio::test(start_paused = true)]
async fn export_rejects_si_pid_on_an_elementary_stream() {
	for pid in [1, 0x0f, 0x101] {
		let mut broadcast = moq_net::broadcast::Info::new().produce();
		let consumer = broadcast.consume();
		let mut catalog = moq_mux::catalog::Producer::new(
			&mut broadcast,
			moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<tscat::Ext>::default()),
		)
		.unwrap();

		let track = broadcast
			.create_track(
				broadcast.unique_name(".aac"),
				hang::container::track_info(::hang::catalog::PRIORITY.audio),
			)
			.unwrap();
		let name = track.name().to_string();
		{
			let mut cfg = AudioConfig::new(AAC { profile: 2 }, 48_000, 2);
			cfg.description = Some(Bytes::from_static(&[0x11, 0x90]));
			cfg.container = Container::Legacy;
			let mut guard = catalog.modify(None).unwrap();
			guard.audio.renditions.insert(name.clone(), cfg);
			guard.ext.mpegts.tracks.insert(name, tscat::Track::new(pid));
			guard.ext.mpegts.si.entry(pid).or_default().insert(0x42, {
				let mut value = tscat::SiEntry::default();
				value.track = "si".to_string();
				value.interval = Some(Duration::from_secs(2));
				value
			});
		}
		let _producer = Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data));

		let mut exporter = open_ts(
			crate::support::announced(&consumer).await,
			moq_mux::catalog::CatalogFormat::Hang,
			RECORDING_MAX_AGE,
		)
		.await
		.unwrap();
		let err = exporter
			.next()
			.await
			.expect_err("an SI PID on an elementary stream must fail the export");
		assert!(
			err.to_string().contains("mpegts.si PID"),
			"expected a PID collision, got {err}"
		);
	}
}

/// A selected service the SDT does not list gets no SDT actual rather than a
/// fabricated one, and a table filtered to nothing gets no catalog entry.
#[tokio::test(start_paused = true)]
async fn a_selection_missing_from_the_sdt_carries_none() {
	let mut rig = si_rig_selecting(3);
	rig.import
		.decode_at(&BytesMut::from(&two_service_si()[..]), None)
		.unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	assert!(si.contains_key(&0x0010), "the NIT was captured (control)");
	assert!(!si.contains_key(&0x0011), "no SDT entry: {si:?}");
	assert!(!si.contains_key(&0x0012), "no EIT entry: {si:?}");
}

/// A next-version section (current_next_indicator clear) describes a future state
/// and is dropped: only what is currently in force is carried. The current NIT is
/// the positive control proving the pipeline ran; a lone dropped packet would pass
/// vacuously, since sync lock needs a second packet before anything routes.
#[tokio::test(start_paused = true)]
async fn next_version_sections_are_dropped() {
	let mut next = make_long_section(0x42, 1, 3, 0, 0, &[0xaa; 4]);
	next[5] &= !0x01;
	let nit = make_long_section(0x40, 1, 0, 0, 0, &[0xbb; 4]);

	let mut input = si_packet(0x0011, &next);
	input.extend_from_slice(&si_packet_cc(0x0011, &next, 1));
	input.extend_from_slice(&si_packet(0x0010, &nit));
	input.extend_from_slice(&si_packet_cc(0x0010, &nit, 1));
	let mut rig = si_rig();
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	assert!(si.contains_key(&0x0010), "the current NIT was captured (control)");
	assert!(!si.contains_key(&0x0011), "a next-version section creates no entry");
}

/// Dropping the importer must remove the advertised SI entries from the catalog:
/// a map naming dropped tracks would strand every later exporter on subscriptions
/// that can never deliver.
#[tokio::test(start_paused = true)]
async fn dropping_the_import_removes_si_catalog_entries() {
	let sdt = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 4]);
	// Twice: sync lock needs a second packet before the first routes at all.
	let mut input = si_packet(0x0011, &sdt);
	input.extend_from_slice(&si_packet_cc(0x0011, &sdt, 1));
	let mut rig = si_rig();
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	assert!(
		!rig.catalog.snapshot().ext.mpegts.si.is_empty(),
		"the SDT entry was advertised"
	);

	drop(rig.import);
	assert!(
		rig.catalog.snapshot().ext.mpegts.si.is_empty(),
		"the drop removed the advertised entries"
	);
}

/// A byte-identical short-form repetition is not a change: the latest-value slot
/// only cuts a group when the bytes actually differ.
#[tokio::test(start_paused = true)]
async fn short_form_repetition_cuts_no_group() {
	let tdt = make_short_section(0x70, &[0xc0, 0x79, 0x12, 0x34, 0x56]);

	let mut rig = si_rig();
	let mut input = si_packet(0x0014, &tdt);
	input.extend_from_slice(&si_packet_cc(0x0014, &tdt, 1));
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	rig.import
		.decode_at(&BytesMut::from(&si_packet_cc(0x0014, &tdt, 2)[..]), None)
		.unwrap();
	let _finished = rig.import.finish().unwrap();

	let si = rig.catalog.snapshot().ext.mpegts.si.clone();
	// The one group is stamped on the program clock, the PCR at 40 ms.
	let (start, _) = newest_si_group(&rig.consumer, &si[&0x0014][&0x70].track).await;
	assert_eq!(start, 40, "a repetition cut no further group");
}

/// SI never gates output: an advertised entry whose track resolves but never
/// delivers a snapshot (a stale announce) must not hold the programme dark.
/// Media flows immediately and the entry simply emits nothing.
#[tokio::test(start_paused = true)]
async fn stale_si_entry_does_not_block_output() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = moq_mux::catalog::Producer::new(
		&mut broadcast,
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	// A track that exists (the subscription resolves) but never produces a group.
	let ghost = broadcast.create_track("ghost.si", timed()).unwrap();

	let avcc = crate::support::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(::hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let name = track.name().to_string();
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description = Some(avcc);
		guard.video.renditions.insert(name.clone(), cfg);
		guard.ext.mpegts.si.entry(0x0011).or_default().insert(0x42, {
			let mut value = tscat::SiEntry::default();
			value.track = "ghost.si".to_string();
			value.interval = Some(Duration::from_secs(2));
			value
		});
	}

	let mut producer = Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data));
	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 64));
	producer
		.write({
			let mut value = Frame::new(Timestamp::ZERO, length_prefixed(&[&idr]));
			value.keyframe = true;
			value
		})
		.unwrap();
	producer.cut(None).unwrap();
	let _finished = producer.finish().unwrap();

	let mut exporter = open_ts(
		crate::support::announced(&consumer).await,
		moq_mux::catalog::CatalogFormat::Hang,
		std::time::Duration::ZERO,
	)
	.await
	.unwrap();
	// The timeout distinguishes "produced output promptly" from "held dark";
	// under paused time a wedged exporter would hit it instantly.
	let frame = kio::clock::timeout(DRAIN, exporter.next())
		.await
		.expect("a stale SI entry must not hold output dark")
		.unwrap()
		.expect("a muxed frame");
	assert!(!frame.payload.is_empty());
	assert!(
		!frame
			.payload
			.as_chunks::<188>()
			.0
			.iter()
			.any(|p| ((((p[1] & 0x1f) as u16) << 8) | p[2] as u16) == 0x0011),
		"nothing was emitted for the undelivered entry"
	);
	drop(ghost);
}

/// One untimed 720p High keyframe behind a 100 ms delay, then silence from a source that stays
/// open, as a static screen share's encoder sends nothing: the decode clock holding it for the
/// level's five pictures finds it overdue on its own timer, so it goes out rather than waiting
/// for pictures that never come.
#[tokio::test(start_paused = true)]
async fn untimed_keyframe_held_for_reordering_goes_out_through_silence() {
	let (mut export, mut video, _keep) = untimed_live(Duration::from_millis(100)).await;
	video.write(untimed_frame(60_000_000, 0)).unwrap();
	let mut bytes = Vec::new();
	let pictures = until_pictures(&mut export, &mut bytes, 1, Duration::from_secs(10))
		.await
		.expect("the keyframe went out through the silence");
	assert_eq!(pictures.len(), 1);
}

/// An SI revision that lands after the final media frame still reaches the TS:
/// emission rides media frames, so end of stream flushes every entry's current
/// sections in one trailing frame before yielding `None`.
#[tokio::test(start_paused = true)]
async fn si_revision_after_final_media_frame_is_flushed() {
	let sdt_v1 = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 8]);
	let sdt_v2 = make_long_section(0x42, 1, 1, 0, 0, &[0xbb; 8]);

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = moq_mux::catalog::Producer::new(
		&mut broadcast,
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();

	let mut si_track = broadcast.create_track("0x0011-0x42.si", timed()).unwrap();
	write_si(&mut si_track, Bytes::from(sdt_v1.clone()));

	let avcc = crate::support::build_avcc(&[Bytes::from_static(SPS)], &[Bytes::from_static(PPS)]).unwrap();
	let track = broadcast
		.create_track(
			broadcast.unique_name(".avc1"),
			hang::container::track_info(::hang::catalog::PRIORITY.video),
		)
		.unwrap();
	let name = track.name().to_string();
	{
		let mut guard = catalog.modify(None).unwrap();
		let mut cfg = VideoConfig::new(H264 {
			profile: 0x64,
			constraints: 0,
			level: 0x1f,
			in_band: false,
		});
		cfg.container = Container::Legacy;
		cfg.description = Some(avcc);
		guard.video.renditions.insert(name.clone(), cfg);
		guard.ext.mpegts.si.entry(0x0011).or_default().insert(0x42, {
			let mut value = tscat::SiEntry::default();
			value.track = "0x0011-0x42.si".to_string();
			value.interval = Some(Duration::from_secs(2));
			value
		});
	}

	let mut producer = Producer::new(track, HangWire::legacy(moq_mux::container::Kind::Data));
	let mut idr = vec![0x65u8];
	idr.extend(std::iter::repeat_n(0xAB, 64));
	producer
		.write({
			let mut value = Frame::new(Timestamp::from_millis(13).unwrap(), length_prefixed(&[&idr]));
			value.keyframe = true;
			value
		})
		.unwrap();
	producer.cut(None).unwrap();
	let _finished = producer.finish().unwrap();

	let mut exporter = open_ts(
		crate::support::announced(&consumer).await,
		moq_mux::catalog::CatalogFormat::Hang,
		std::time::Duration::ZERO,
	)
	.await
	.unwrap();
	// v1 goes out with the media frame's slices, once the export's PCR interval is out.
	let contains = |haystack: &[u8], needle: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);
	let last_slot = loop {
		let frame = kio::clock::timeout(DRAIN, exporter.next())
			.await
			.expect("v1 goes out (control)")
			.unwrap()
			.expect("v1 goes out (control)");
		if contains(&frame.payload, &sdt_v1) {
			break frame.timestamp;
		}
	};

	// The revision lands after the last media frame; only the trailing flush can
	// carry it. Closing the catalog lets the exporter reach end of stream.
	write_si(&mut si_track, Bytes::from(sdt_v2.clone()));
	catalog.finish().unwrap();

	let tail = kio::clock::timeout(DRAIN, exporter.next())
		.await
		.expect("a trailing SI frame rather than an immediate end")
		.unwrap()
		.expect("the trailing SI frame");
	assert_packet_aligned(&tail.payload);
	assert_eq!(tail.timestamp, last_slot);
	assert!(
		contains(&tail.payload, &sdt_v2),
		"the trailing flush carries the revision"
	);
	let end = kio::clock::timeout(DRAIN, exporter.next())
		.await
		.expect("the stream ends after the flush")
		.unwrap();
	assert!(end.is_none(), "end of stream after the trailing flush");
}

/// Two captures overlapping on one broadcast (a supervisor restarting its
/// importer before the old one is dropped) contend for the same `(PID, table_id)`
/// key: the newer one wins the catalog mapping under a fallback track name, and
/// the older one's teardown must not strip it, since the survivor never
/// re-advertises.
#[tokio::test(start_paused = true)]
async fn overlapping_capture_teardown_keeps_the_survivors_mapping() {
	let sdt = make_long_section(0x42, 1, 0, 0, 0, &[0xaa; 4]);
	let mut input = si_clock(1);
	input.extend_from_slice(&si_packet(0x0011, &sdt));
	input.extend_from_slice(&si_packet_cc(0x0011, &sdt, 1));

	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let _consumer = broadcast.consume();
	let catalog = moq_mux::catalog::Producer::new(
		&mut broadcast,
		moq_mux::catalog::Config::default().with_catalog(moq_mux::catalog::hang::Catalog::<tscat::Ext>::default()),
	)
	.unwrap();
	let mut old = moq_mux::container::ts::Import::new(broadcast.clone(), catalog.reserve());
	old.decode_at(&BytesMut::from(&input[..]), None).unwrap();

	// The replacement importer captures the same table; its deterministic track
	// name is taken, so it advertises under a fallback name, overwriting the key.
	let mut new = moq_mux::container::ts::Import::new(broadcast, catalog.reserve());
	new.decode_at(&BytesMut::from(&input[..]), None).unwrap();
	let survivor = catalog.snapshot().ext.mpegts.si[&0x0011][&0x42].track.clone();
	assert_ne!(survivor, "0x0011-0x42.si", "the replacement fell back to a unique name");

	drop(old);
	assert_eq!(
		catalog.snapshot().ext.mpegts.si[&0x0011][&0x42].track,
		survivor,
		"the old capture's teardown left the survivor's mapping in place"
	);
}

/// The cut debounce runs on the host clock, so a revision publishes even when no
/// media ever advances a PTS (an audio-only or SI-only input). The paused tokio
/// clock steps over the debounce window; media timestamps stay pinned at zero
/// throughout, which is exactly the case a media-clock debounce wedges on.
#[tokio::test(start_paused = true)]
async fn debounce_opens_without_a_media_clock() {
	let sdt = |version: u8, fill: u8| make_long_section(0x42, 1, version, 0, 0, &[fill; 4]);
	let mut rig = si_rig();

	let mut input = si_packet(0x0011, &sdt(0, 0xaa));
	input.extend_from_slice(&si_packet_cc(0x0011, &sdt(0, 0xaa), 1));
	rig.import.decode_at(&BytesMut::from(&input[..]), None).unwrap();

	let name = rig.catalog.snapshot().ext.mpegts.si[&0x0011][&0x42].track.clone();
	let mut track = rig.consumer.track(&name).unwrap().subscribe(None).await.unwrap();
	// Snapshots are stamped on the program clock, the PCR at 40 ms.
	assert_eq!(
		track.largest().await.map(|position| position.group),
		Some(40),
		"the first snapshot cut immediately"
	);

	// A revision inside the window is coalesced...
	rig.import
		.decode_at(&BytesMut::from(&si_packet_cc(0x0011, &sdt(1, 0xbb), 2)[..]), None)
		.unwrap();
	assert!(
		track.poll_largest(&kio::Waiter::noop()).is_pending(),
		"a revision inside the window is held"
	);

	// ...and publishes once the window passes on the host clock, no finish, no PTS.
	tokio::time::advance(Duration::from_millis(1200)).await;
	rig.import
		.decode_at(&BytesMut::from(&si_packet_cc(0x0011, &sdt(1, 0xbb), 3)[..]), None)
		.unwrap();
	assert_eq!(
		track.largest().await.map(|position| position.group),
		Some(41),
		"the held revision cut after the window"
	);
}

/// #2984: a TS byte stream carries no per-frame timing, so the slices have to go out at the
/// times they assert, not as fast as frames arrive. With a delay the export hands each slice
/// over at its time on its own clock, however the frames arrive: here a second at a time.
#[tokio::test(start_paused = true)]
async fn slices_go_out_on_the_clock() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let consumer = broadcast.consume();
	let mut catalog = moq_mux::catalog::Producer::new(&mut broadcast, moq_mux::catalog::Config::default()).unwrap();
	let mut audio = aac_rendition(&mut broadcast, &mut catalog, "a.aac");
	let mut export = open_export(crate::support::announced(&consumer).await, Duration::from_millis(1_500))
		.await
		.unwrap();
	let writer = tokio::spawn(async move {
		for second in 0..4 {
			for ms in (0..1_000).step_by(20) {
				write_aac(&mut audio, second * 1_000 + ms);
			}
			kio::clock::sleep(Duration::from_secs(1)).await;
		}
		let _finished = audio.finish().unwrap();
		(broadcast, catalog)
	});
	let mut handed = Vec::new();
	while let Ok(Ok(Some(_))) = kio::clock::timeout(Duration::from_secs(5), export.next()).await {
		handed.push(kio::clock::now());
	}
	writer.await.unwrap();
	assert!(handed.len() > 100, "too few slices to judge: {}", handed.len());
	// Each slice follows the last by a slot, give or take the clock steering toward the
	// source's, through to the end of the broadcast.
	for w in handed.windows(2) {
		let step = w[1] - w[0];
		assert!(
			step.abs_diff(PCR_INTERVAL) < Duration::from_micros(100),
			"a slice went out {step:?} after the last"
		);
	}
}

/// An export that joins once the import has measured a variable rate reads zero in the first
/// catalog, which is no rate to pad to.
#[tokio::test(start_paused = true)]
async fn a_late_join_of_a_variable_rate_source_is_unpadded() {
	let data = include_bytes!("../../src/container/ts/test_data/scte35/bbb5s.ts");
	let mut joined = Joined::new(data, data.len() * 3 / 5 / 188 * 188).await;
	let catalog = joined.catalog.snapshot();
	assert_eq!(catalog.ext.mpegts.mux_rate, Some(0));
	joined.run(30).await;
	let first = joined.first.expect("the export started");
	assert!(first < Duration::from_secs(1), "started {first:?} in");
	assert_eq!(Clocked::of(&joined.out).nulls, 0);
}

/// A rate given on the command line stands in for the one being measured.
#[tokio::test(start_paused = true)]
async fn export_with_a_rate_override_does_not_wait() {
	let mut joined = Joined::new(
		include_bytes!("../../src/container/ts/test_data/bbb5s_cbr.ts"),
		188 * 100,
	)
	.await;
	joined.export = joined.export.with_mux_rate(2_000_000).unwrap();
	joined.run(30).await;
	let first = joined.first.expect("an export with a rate override started");
	assert!(first < STEP * 5, "the export started {first:?} in");
}

/// A program replacing one that declined its rate over the video's HRD goes out unpadded too,
/// rather than ending the output, whether its catalog has yet to record the rate or already does.
#[tokio::test(start_paused = true)]
async fn a_stitched_replacement_of_an_output_that_declined_its_rate_stays_unpadded() {
	use std::task::Poll;
	const SWITCH: u64 = 4_000;
	const RATE: u64 = 2_000_000;
	for recorded in [None, Some(RATE)] {
		let origin = crate::support::produce_origin();
		let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
		let mut legs = vec![HrdLeg::new(&origin, route(), None)];
		let source = crate::support::resolved(&origin, "live").await;
		let stream = source
			.catalog::<tscat::Ext>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut follower = moq_mux::container::ts::Follower::new(
			Export::new(source, stream)
				.with_delay(moq_mux::container::export::Delay::Fixed(Duration::from_millis(500)))
				.unwrap(),
		)
		.unwrap()
		.with_stitch(true)
		.with_follow(Duration::from_secs(10));
		let start = kio::clock::now();
		let mut out = Vec::new();
		let mut switched = 0;
		for ms in (0..9_000).step_by(20) {
			kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms))).await;
			match ms {
				2_000 => legs[0].catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(RATE),
				SWITCH => legs.push(HrdLeg::new(&origin, route(), recorded)),
				// As the restarted import measures it.
				6_000 => legs[1].catalog.modify(None).unwrap().ext.mpegts.mux_rate = Some(RATE),
				_ => {}
			}
			for leg in &mut legs {
				leg.write(ms);
			}
			tokio::task::yield_now().await;
			loop {
				match follower.poll_next(&kio::Waiter::noop()) {
					Poll::Ready(Ok(Some(frame))) => {
						switched += usize::from(follower.export().discontinuity() == 1 && ms >= 7_000);
						out.extend_from_slice(&frame.payload);
					}
					Poll::Ready(end) => panic!("recorded {recorded:?}, at {ms} ms: {end:?}"),
					Poll::Pending => break,
				}
			}
		}
		assert!(switched > 0, "recorded {recorded:?}: the replacement did not carry on");
		assert_eq!(Clocked::of(&out).nulls, 0, "recorded {recorded:?}");
	}
}

/// A track its publisher dropped unfinished says the publisher left: the follower waits out the
/// follow for a return, then fails with that cause.
#[tokio::test(start_paused = true)]
async fn a_follower_waits_out_the_follow_on_a_dropped_track() {
	let origin = crate::support::produce_origin();
	let (broadcast, mut catalog) = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let track = aac_rendition(&mut broadcast.broadcast().clone(), &mut catalog, "a.aac");
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow);
	assert!(
		kio::clock::timeout(Duration::from_secs(1), follower.next())
			.await
			.is_err(),
		"nothing to mux yet"
	);

	drop(track);
	let start = kio::clock::now();
	let end = follower.next().await;
	assert!(
		matches!(&end, Err(moq_mux::Error::Moq(moq_net::Error::Dropped))),
		"{end:?}"
	);
	assert_eq!(start.elapsed(), follow);
}

/// A return of the same identity whose catalog subscription is answered but never delivers a
/// snapshot is awaited past the follow, and once it fails too, it was no return: the export
/// ends as it did before it.
#[tokio::test(start_paused = true)]
async fn a_follower_awaits_a_return_catalog_until_it_fails() {
	let origin = crate::support::produce_origin();
	let identity = moq_net::Identity::random();
	let first = publish_bare(&origin, Some(&identity));
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow);
	finish(first);
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "following");

	let second = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(identity, 0),
		)
		.unwrap();
	let silent = second
		.broadcast()
		.create_track(hang::Catalog::DEFAULT_NAME, None)
		.unwrap();
	assert!(
		waits(&mut follower, follow * 3).await,
		"awaiting the return's catalog past the follow"
	);

	drop(silent);
	let end = kio::clock::timeout(Duration::from_secs(1), follower.next())
		.await
		.expect("the failed return ends the wait");
	assert!(matches!(end, Ok(None)), "the original clean end: {end:?}");
	drop(second);
}

/// A return that goes again before its catalog resolves is no return yet: the follower keeps
/// following, and with nothing else back it yields the original clean end at the deadline.
#[tokio::test(start_paused = true)]
async fn a_follower_keeps_following_when_a_return_goes_before_it_resolves() {
	let origin = crate::support::produce_origin();
	let identity = moq_net::Identity::random();
	let first = publish_bare(&origin, Some(&identity));
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow);
	let start = kio::clock::now();
	finish(first);
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "following");

	// Back, but its catalog request is never answered before it goes again.
	let second = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(identity, 0),
		)
		.unwrap();
	let unanswered = second.broadcast().requests();
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"resolving the return"
	);
	drop((second, unanswered));

	let end = kio::clock::timeout(follow * 3, follower.next())
		.await
		.expect("the follow bounds the wait");
	assert!(matches!(end, Ok(None)), "the original clean end: {end:?}");
	assert_eq!(start.elapsed(), follow);
}

/// A return that stays announced but refuses its catalog fails the follower only once the
/// follow runs out, with that refusal rather than the original clean end.
#[tokio::test(start_paused = true)]
async fn a_follower_reports_a_refused_return_at_the_follow() {
	let origin = crate::support::produce_origin();
	let identity = moq_net::Identity::random();
	let first = publish_bare(&origin, Some(&identity));
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow);
	let start = kio::clock::now();
	finish(first);

	assert!(waits(&mut follower, Duration::from_secs(1)).await, "following");
	let _refusing = publish_refusing(&origin, &identity);
	let end = kio::clock::timeout(follow * 3, follower.next())
		.await
		.expect("the follow bounds the wait");
	assert!(
		matches!(
			end,
			Err(moq_mux::Error::Moq(moq_net::Error::Stream(
				moq_net::StreamError::NotFound
			)))
		),
		"the refusal surfaces at the follow: {end:?}"
	);
	assert_eq!(start.elapsed(), follow);
}

/// A stitch that fails to resolve while a return is still awaiting its catalog goes back to
/// that return, which ending before its first snapshot never resumed: the export ends as it did
/// before it, at the original follow.
#[tokio::test(start_paused = true)]
async fn a_follower_keeps_a_return_awaiting_its_catalog_when_a_stitch_goes() {
	let origin = crate::support::produce_origin();
	let identity = moq_net::Identity::random();
	let first = publish_bare(&origin, Some(&identity));
	let follow = Duration::from_secs(10);
	let mut follower = follower(&origin).await.with_follow(follow).with_stitch(true);
	let start = kio::clock::now();
	finish(first);
	assert!(waits(&mut follower, Duration::from_secs(1)).await, "following");

	// Back, with a catalog yet to deliver its first snapshot.
	let second = publish_bare(&origin, Some(&identity));
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"awaiting the return's catalog"
	);

	// Replaced, but the replacement's catalog request is never answered before it goes.
	let third = origin
		.route(
			"live",
			moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0),
		)
		.unwrap();
	let unanswered = third.broadcast().requests();
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"resolving the replacement"
	);
	drop((third, unanswered));

	finish(second);
	let end = follower.next().await;
	assert!(matches!(end, Ok(None)), "{end:?}");
	assert_eq!(start.elapsed(), follow);
}

/// A broadcast that ends cleanly with only a route that refuses its catalog left covering the
/// path ends the export cleanly once the follow runs out, stitching or not.
#[tokio::test(start_paused = true)]
async fn a_follower_ends_cleanly_under_a_route_that_refuses_its_catalog() {
	for stitch in [false, true] {
		for follow in [Duration::ZERO, Duration::from_secs(10)] {
			let origin = crate::support::produce_origin();
			let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
			let mut follower = follower(&origin).await.with_follow(follow).with_stitch(stitch);
			let _parent = publish_refusing(&origin, &moq_net::Identity::random());
			// Let it take the path first, since a zero follow looks no further than the end.
			assert!(waits(&mut follower, Duration::from_secs(1)).await, "still exporting");
			finish(first);

			let start = kio::clock::now();
			let end = kio::clock::timeout(follow * 3 + Duration::from_secs(1), follower.next())
				.await
				.expect("the follow bounds the wait");
			assert!(matches!(end, Ok(None)), "stitch {stitch}, follow {follow:?}: {end:?}");
			assert!(start.elapsed() >= follow && start.elapsed() < follow + Duration::from_secs(1));
		}
	}
}

/// A route that refuses its catalog does not hide a real replacement that follows it.
#[tokio::test(start_paused = true)]
async fn a_follower_fails_on_a_replacement_after_a_route_that_refuses_its_catalog() {
	let origin = crate::support::produce_origin();
	let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let mut follower = follower(&origin).await.with_follow(Duration::from_secs(10));
	finish(first);
	let _parent = publish_refusing(&origin, &moq_net::Identity::random());
	assert!(waits(&mut follower, Duration::from_secs(2)).await, "following");

	let _second = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let err = kio::clock::timeout(Duration::from_secs(1), follower.next())
		.await
		.expect("no wait for a return")
		.expect_err("a replacement fails the follower");
	assert!(matches!(err, moq_mux::Error::Replaced(_)), "{err}");
}

/// A covering route that never answers for its catalog, as a parent's over a lite-07 relay, keeps
/// an ended export no longer than the probe's bound, or than the follow if that is longer.
#[tokio::test(start_paused = true)]
async fn a_follower_gives_up_on_a_silent_route() {
	for stitch in [false, true] {
		for (follow, bound) in [(0, 5), (3, 5), (60, 60)] {
			let origin = crate::support::produce_origin();
			let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
			let mut follower = follower(&origin)
				.await
				.with_follow(Duration::from_secs(follow))
				.with_stitch(stitch);
			let (_parent, _unanswered) = publish_silent(&origin);
			// Let it take the path first, since a zero follow looks no further than the end.
			assert!(waits(&mut follower, Duration::from_secs(1)).await, "still exporting");
			finish(first);

			let start = kio::clock::now();
			let end = kio::clock::timeout(Duration::from_secs(300), follower.next())
				.await
				.expect("a silent route must not keep the export");
			assert!(matches!(end, Ok(None)), "stitch {stitch}, follow {follow}: {end:?}");
			assert_eq!(
				start.elapsed(),
				Duration::from_secs(bound),
				"stitch {stitch}, follow {follow}"
			);
		}
	}
}

/// Silent routes taking the path from each other share one bound, so their changes never keep an
/// ended export alive, nor end it sooner: a costlier one takes over only once the last one left,
/// when its catalog subscription may fail first.
#[tokio::test(start_paused = true)]
async fn a_follower_gives_up_on_changing_silent_routes() {
	for (stitch, step) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
		let origin = crate::support::produce_origin();
		let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
		let mut follower = follower(&origin).await.with_stitch(stitch);
		// At the same cost it takes the path from the live route.
		let mut cost = 0;
		let mut silent = publish_silent_at(&origin, cost);
		assert!(waits(&mut follower, Duration::from_secs(1)).await, "still exporting");
		finish(first);
		let changing = async {
			loop {
				kio::clock::sleep(Duration::from_secs(3)).await;
				// Announced before the last one goes, so the path is never unserved.
				cost += step;
				silent = publish_silent_at(&origin, cost);
			}
		};
		let start = kio::clock::now();
		let end = tokio::select! {
			end = kio::clock::timeout(Duration::from_secs(60), follower.next()) => end.expect("one bound for them all"),
			() = changing => unreachable!(),
		};
		assert!(matches!(end, Ok(None)), "stitch {stitch}, step {step}: {end:?}");
		assert_eq!(start.elapsed(), Duration::from_secs(5), "stitch {stitch}, step {step}");
	}
}

/// The export's own identity winning the path back from a cheaper route that went is no
/// replacement: its end ends the export cleanly, without stitching.
#[tokio::test(start_paused = true)]
async fn a_follower_takes_its_own_identity_winning_back_for_no_replacement() {
	let origin = crate::support::produce_origin();
	let route = |cost: u64| moq_net::origin::RouteOptions::default().with_cost(cost);

	// The export resolves its own identity.
	let served = origin
		.route("pool/job", moq_net::origin::RouteOptions::hidden().with_cost(5))
		.unwrap();
	let mut catalog =
		moq_mux::catalog::Producer::<()>::new(&mut served.broadcast().clone(), Default::default()).unwrap();
	served.announce().unwrap();
	let source = crate::support::resolved(&origin, "pool/job").await;
	let mut follower =
		moq_mux::container::ts::Follower::new(open_export(source, std::time::Duration::ZERO).await.unwrap()).unwrap();

	// A cheaper route takes the path for a while, then goes.
	let cheaper = origin.route("pool/job", route(1)).unwrap();
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"still on its own identity"
	);
	drop(cheaper);
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"its own identity wins back"
	);

	catalog.finish().unwrap();
	let end = kio::clock::timeout(Duration::from_secs(10), follower.next())
		.await
		.expect("its own end ends the export");
	assert!(matches!(end, Ok(None)), "{end:?}");
}

/// Without stitching, another identity taking the path fails the follower once the export
/// ends, however long the follow.
#[tokio::test(start_paused = true)]
async fn a_follower_fails_on_a_replacement_without_stitch() {
	let origin = crate::support::produce_origin();
	let first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let mut follower = follower(&origin).await.with_follow(Duration::from_secs(10));
	finish(first);
	let _second = publish_bare(&origin, Some(&moq_net::Identity::random()));

	let start = kio::clock::now();
	let err = follower.next().await.expect_err("a replacement fails the follower");
	assert!(matches!(err, moq_mux::Error::Replaced(_)), "{err}");
	assert!(start.elapsed() < Duration::from_secs(1), "no wait for a return");
}

/// An unnamed route has no identity to match, so even its own return is a replacement.
#[tokio::test(start_paused = true)]
async fn a_follower_takes_an_unnamed_return_as_a_replacement() {
	let origin = crate::support::produce_origin();
	let first = publish_bare(&origin, None);
	let mut follower = follower(&origin).await.with_follow(Duration::from_secs(10));
	finish(first);
	let _second = publish_bare(&origin, None);

	let err = follower.next().await.expect_err("an unnamed return fails the follower");
	assert!(matches!(err, moq_mux::Error::Replaced(_)), "{err}");
}

/// A broader prefix starting, restarting, and ending while the exact route still serves the
/// path changes nothing: the request resolves through the exact route, so none of it is a
/// replacement, and the export ends cleanly with its own broadcast.
#[tokio::test(start_paused = true)]
async fn a_follower_ignores_a_covering_prefix_while_the_exact_route_serves() {
	let origin = crate::support::produce_origin();
	let route = |identity| moq_net::origin::RouteOptions::default().with_identity(identity, 0);
	let exact = origin.route("pool/job", route(moq_net::Identity::random())).unwrap();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut exact.broadcast().clone(), Default::default()).unwrap();
	let source = crate::support::resolved(&origin, "pool/job").await;
	let mut follower =
		moq_mux::container::ts::Follower::new(open_export(source, std::time::Duration::ZERO).await.unwrap()).unwrap();
	let quiet = Duration::from_secs(1);

	let pool = origin.claim("pool", moq_net::origin::RouteOptions::default()).unwrap();
	assert!(waits(&mut follower, quiet).await, "a start");
	drop(pool);
	let pool = origin.claim("pool", moq_net::origin::RouteOptions::default()).unwrap();
	assert!(waits(&mut follower, quiet).await, "a restart");
	drop(pool);
	assert!(waits(&mut follower, quiet).await, "an end");

	finish((exact, catalog));
	let end = follower.next().await;
	assert!(matches!(end, Ok(None)), "no replacement: {end:?}");
}

/// A replacement whose catalog closes before its first snapshot fails the stitch, rather than
/// ending the export cleanly.
#[tokio::test(start_paused = true)]
async fn a_midstream_stitch_catalog_closed_without_a_snapshot_fails() {
	let origin = crate::support::produce_origin();
	let _first = publish_bare(&origin, Some(&moq_net::Identity::random()));
	let mut follower = follower(&origin)
		.await
		.with_stitch(true)
		.with_follow(Duration::from_secs(10));

	let (_second, mut catalog) = publish_bare(&origin, Some(&moq_net::Identity::random()));
	assert!(
		waits(&mut follower, Duration::from_secs(1)).await,
		"awaiting the replacement's catalog"
	);

	catalog.finish().unwrap();
	drop(catalog);
	let end = kio::clock::timeout(Duration::from_secs(30), follower.next())
		.await
		.expect("the closed catalog ends the export");
	let err = end.expect_err("a replacement without a catalog fails");
	assert!(err.to_string().contains("catalog"), "{err}");
}

/// Both identities keep sending while the replacement acquires an unrelated clock.
/// A healthy old leg feeds beyond the route switch, and no output slot is lost.
#[tokio::test(start_paused = true)]
async fn a_healthy_stitch_feeds_the_old_generation_until_the_new_clock_acquires() {
	use std::task::Poll;
	let origin = crate::support::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let (old, mut old_catalog) = publish_live::<()>(&origin, route());
	let mut old_audio = aac_rendition(&mut old.broadcast().clone(), &mut old_catalog, "a.aac");
	let export = open_export(crate::support::resolved(&origin, "live").await, Duration::from_secs(3))
		.await
		.unwrap();
	let mut follower = moq_mux::container::ts::Follower::new(export)
		.unwrap()
		.with_stitch(true)
		.with_follow(Duration::from_secs(10));
	let mut replacement = None;
	let mut demoted = false;
	let mut frames = Vec::new();
	let step = Duration::from_millis(20);
	let start = kio::clock::now();
	for ms in (0..14_000).step_by(20) {
		write_aac(&mut old_audio, ms);
		if ms == 4000 {
			let (new, mut catalog) = publish_live::<()>(&origin, route());
			let audio = aac_rendition(&mut new.broadcast().clone(), &mut catalog, "a.aac");
			replacement = Some((new, catalog, audio));
		}
		if let Some((_, _, audio)) = replacement.as_mut() {
			write_aac(audio, 100_000 + ms - 4000);
		}
		tokio::task::yield_now().await;
		loop {
			match follower.poll_next(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(frame))) => {
					frames.push((start.elapsed(), follower.export().discontinuity(), frame))
				}
				Poll::Ready(end) => panic!("both publishers are healthy: {end:?}"),
				Poll::Pending => break,
			}
		}
		if let Some((_, _, audio)) = &replacement {
			if let Some(subscription) = old_audio.track().subscription() {
				demoted |= subscription.ranges[0].priority == -1;
			}
			if let Some(subscription) = audio.track().subscription() {
				assert_eq!(
					subscription.ranges[0].priority, 0,
					"the replacement keeps normal priority"
				);
			}
		}
		tokio::time::advance(step).await;
	}
	assert!(demoted, "the healthy old program yielded to the acquiring one");
	let switch = frames
		.iter()
		.position(|(_, epoch, _)| *epoch == 1)
		.expect("the replacement went out");
	let old_frames: Vec<_> = frames[..switch].iter().map(|(_, _, frame)| frame.clone()).collect();
	let old_pts = audio_pts(&old_frames);
	assert!(
		old_pts.last().is_some_and(|pts| *pts > 64_000 * 90),
		"the old subscription must feed past the route switch: {old_pts:?}"
	);
	let gap = frames[switch].0 - frames[switch - 1].0;
	assert!(gap <= PCR_INTERVAL + step, "healthy switch lost output slots: {gap:?}");
	let next: Vec<_> = frames[switch..].iter().map(|(_, _, frame)| frame.clone()).collect();
	assert!(
		audio_pts(&next).iter().all(|pts| *pts >= 160_000 * 90),
		"each identity has its own timestamps"
	);
	assert_eq!(unflagged(&next), Vec::<u16>::new());
	assert_eq!(follower.export().discontinuity(), 1);
}

/// A stitched replacement pads only to a rate its own catalog records. One that has recorded none,
/// as a restarted import has yet to, starts unpadded however much faster than the program before it
/// runs, and takes its rate up once recorded. One whose first catalog records it, as a republish
/// does, pads from its start.
#[tokio::test(start_paused = true)]
async fn a_stitched_replacement_pads_only_to_the_rate_it_records() {
	use std::task::Poll;
	const SWITCH: u64 = 3_000;
	const RECORDED: u64 = 6_000;
	const AGAIN: u64 = 12_000;
	const OLD: u64 = 400_000;
	const NEW: u64 = 2_000_000;
	/// 800 kb/s of audio, past what the old rate carries.
	static FAST: [u8; 2_000] = [0x21; 2_000];
	let origin = crate::support::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	let publish = |rate: Option<u64>| {
		let (route, mut catalog) = publish_live::<tscat::Ext>(&origin, route());
		catalog.modify(None).unwrap().ext.mpegts.mux_rate = rate;
		let audio = aac_rendition(&mut route.broadcast().clone(), &mut catalog, "a.aac");
		(route, catalog, audio)
	};
	let mut old = publish(Some(OLD));
	let mut fast = Vec::new();
	let source = crate::support::resolved(&origin, "live").await;
	let stream = source
		.catalog::<tscat::Ext>(moq_mux::catalog::CatalogFormat::Hang)
		.await
		.unwrap();
	let mut follower = moq_mux::container::ts::Follower::new(
		Export::new(source, stream)
			.with_delay(moq_mux::container::export::Delay::Fixed(Duration::from_millis(500)))
			.unwrap(),
	)
	.unwrap()
	.with_stitch(true)
	.with_follow(Duration::from_secs(10));
	let start = kio::clock::now();
	// Bytes out before the switch, before the replacement's rate, well past it, and after the next.
	let mut out = [const { Vec::new() }; 4];
	for ms in (0..15_000).step_by(20) {
		kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms))).await;
		match ms {
			SWITCH => fast.push(publish(None)),
			RECORDED => fast[0].1.modify(None).unwrap().ext.mpegts.mux_rate = Some(NEW),
			AGAIN => fast.push(publish(Some(NEW))),
			_ => {}
		}
		write_aac(&mut old.2, ms);
		for (_, _, audio) in &mut fast {
			audio
				.write({
					let mut value = Frame::new(Timestamp::from_millis(60_000 + ms).unwrap(), Bytes::from_static(&FAST));
					value.keyframe = true;
					value
				})
				.unwrap();
			audio.cut(None).unwrap();
		}
		tokio::task::yield_now().await;
		loop {
			match follower.poll_next(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(frame))) => {
					let stretch = match (follower.export().discontinuity(), ms) {
						(0, _) => 0,
						(1, ..RECORDED) => 1,
						(1, 9_000..) => 2,
						(2, _) => 3,
						_ => continue,
					};
					out[stretch].extend_from_slice(&frame.payload);
				}
				Poll::Ready(end) => panic!("every publisher is healthy at {ms} ms: {end:?}"),
				Poll::Pending => break,
			}
		}
	}
	let [old, unmeasured, recorded, next] = out.map(|ts| Clocked::of(&ts));
	let near = |rate: u64, of: u64| rate.abs_diff(of + 60_160) < of / 50;
	assert!(old.nulls > 0 && near(old.rate(), OLD), "{} b/s", old.rate());
	assert!(unmeasured.packets > 0);
	assert_eq!(unmeasured.nulls, 0, "the replacement has recorded no rate");
	assert!(near(recorded.rate(), NEW), "{} b/s", recorded.rate());
	assert!(near(next.rate(), NEW), "{} b/s", next.rate());
}

/// Every stitched switch drops the old program's tail rather than playing it first, so
/// each replacement goes out at the delay, latency does not build up switch after switch,
/// and the output stays in order with no hole at any switch.
#[tokio::test(start_paused = true)]
async fn repeated_stitches_keep_the_delay() {
	use std::task::Poll;
	let origin = crate::support::produce_origin();
	let route = || moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
	// Publisher `k` stamps its media `k * 100 s` on, so each one has its own timeline.
	const SPACING: u64 = 100_000;
	const SWITCH: u64 = 4_000;
	let mut publishers = Vec::new();
	let (first, mut catalog) = publish_live::<()>(&origin, route());
	let audio = aac_rendition(&mut first.broadcast().clone(), &mut catalog, "a.aac");
	publishers.push((first, catalog, audio));
	let export = open_export(crate::support::resolved(&origin, "live").await, Duration::from_secs(1))
		.await
		.unwrap();
	let mut follower = moq_mux::container::ts::Follower::new(export)
		.unwrap()
		.with_stitch(true)
		.with_follow(Duration::from_secs(10));
	let step = Duration::from_millis(20);
	let start = kio::clock::now();
	// Each frame out: when, and its epoch.
	let mut frames = Vec::new();
	for ms in (0..4 * SWITCH).step_by(20) {
		if ms > 0 && ms % SWITCH == 0 {
			let (new, mut catalog) = publish_live::<()>(&origin, route());
			let audio = aac_rendition(&mut new.broadcast().clone(), &mut catalog, "a.aac");
			publishers.push((new, catalog, audio));
		}
		for (k, (_, _, audio)) in publishers.iter_mut().enumerate() {
			write_aac(audio, k as u64 * SPACING + ms);
		}
		tokio::task::yield_now().await;
		loop {
			match follower.poll_next(&kio::Waiter::noop()) {
				Poll::Ready(Ok(Some(frame))) => {
					frames.push((start.elapsed(), follower.export().discontinuity(), frame))
				}
				Poll::Ready(end) => panic!("every publisher is healthy: {end:?}"),
				Poll::Pending => break,
			}
		}
		tokio::time::advance(step).await;
	}
	assert_eq!(follower.export().discontinuity(), 3, "every replacement went out");

	// How far each PTS went out behind the wall time its frame was written, per epoch.
	let mut latency: std::collections::BTreeMap<u64, Vec<Duration>> = Default::default();
	let mut last: Option<(u64, u64)> = None;
	let slices: Vec<Frame> = frames.iter().map(|(_, _, frame)| frame.clone()).collect();
	for ((elapsed, epoch, _), pts) in frames.iter().zip(audio_pts_by_slice(&slices)) {
		for pts in pts {
			assert!(
				last.is_none_or(|last| last < (*epoch, pts)),
				"out of order at {elapsed:?}: {last:?} then {:?}",
				(epoch, pts)
			);
			last = Some((*epoch, pts));
			let written = Duration::from_millis(pts / 90 - 60_000 - epoch * SPACING);
			latency.entry(*epoch).or_default().push(*elapsed - written);
		}
	}
	let settled: Vec<Duration> = latency
		.values()
		.map(|latency| latency[latency.len() / 2..].iter().copied().max().unwrap())
		.collect();
	for (epoch, latency) in settled.iter().enumerate() {
		assert!(
			latency.abs_diff(settled[0]) <= PCR_INTERVAL + step,
			"epoch {epoch} settled at {latency:?} against {:?} before any switch: {settled:?}",
			settled[0]
		);
	}
	for epoch in 1..=3 {
		let switch = frames.iter().position(|(_, e, _)| *e == epoch).unwrap();
		let gap = frames[switch].0 - frames[switch - 1].0;
		assert!(gap <= PCR_INTERVAL + step, "switch {epoch} left a hole: {gap:?}");
	}
}

/// A TS clip republished under its own identity, each stretch to a PCR on PID 0x100 arriving when
/// its clock says, with the multiplex rate its first catalog records.
struct ClipLeg {
	_route: moq_net::origin::Route,
	import: moq_mux::container::ts::Import<tscat::Ext>,
	data: Vec<u8>,
	/// The packets up to each PCR, and when they arrive in ms.
	chunks: std::iter::Peekable<std::vec::IntoIter<(usize, u64)>>,
	at: usize,
}

impl ClipLeg {
	/// Play `data` from `start` ms on.
	fn new(origin: &moq_net::origin::Producer, data: &[u8], rate: Option<u64>, start: u64) -> Self {
		let options = moq_net::origin::RouteOptions::default().with_identity(moq_net::Identity::random(), 0);
		let route = origin.route("live", options).unwrap();
		let mut broadcast = route.broadcast().clone();
		let mut initial = moq_mux::catalog::hang::Catalog::<tscat::Ext>::default();
		initial.ext.mpegts.mux_rate = rate;
		let config = moq_mux::catalog::Config::default().with_catalog(initial);
		let catalog = moq_mux::catalog::Producer::new(&mut broadcast, config).unwrap();
		let chunks = pcr_chunks(data, 0x100);
		let first = chunks[0].1;
		let chunks: Vec<_> = (chunks.into_iter())
			.map(|(end, pcr)| (end, start + (pcr - first) / 27_000))
			.collect();
		Self {
			_route: route,
			import: moq_mux::container::ts::Import::new(broadcast, catalog.reserve()),
			data: data.to_vec(),
			chunks: chunks.into_iter().peekable(),
			at: 0,
		}
	}

	/// Cut the next `gap` ms out of the clip, as an encoder splicing forward on its clock does,
	/// flagging the first PCR past them.
	fn splice(&mut self, gap: u64) {
		let resume = self.chunks.peek().expect("the clip plays on").1 + gap;
		while let Some((end, _)) = self.chunks.next_if(|&(_, due)| due < resume) {
			self.at = end;
		}
		let mut rest: Vec<_> = self.chunks.by_ref().collect();
		for (_, due) in &mut rest {
			*due -= gap;
		}
		// A chunk ends with its PCR: set the packet's discontinuity_indicator.
		self.data[(self.at - 1) * 188 + 5] |= 0x80;
		self.at -= 1;
		self.chunks = rest.into_iter().peekable();
	}

	/// Import what has arrived by `ms`.
	fn write(&mut self, ms: u64) {
		while let Some((end, _)) = self.chunks.next_if(|&(_, due)| due <= ms) {
			self.import
				.decode_at(&self.data[self.at * 188..end * 188], None)
				.unwrap();
			self.at = end;
		}
	}
}

/// FFmpeg clips whose audio must go out further ahead once padded to their rate than unpadded, by
/// more than a 100 ms delay spares. E-AC-3's larger buffer already reaches that far.
const LONG_PES: [(&str, &[u8]); 2] = [
	("ac3", include_bytes!("../../src/container/ts/test_data/ffmpeg_ac3.ts")),
	("mp2", include_bytes!("../../src/container/ts/test_data/ffmpeg_mp2.ts")),
];

/// An output left unpadded because the delay is too short for its audio stays so through a splice
/// restarting its clock, which proves no more spare than there was.
#[tokio::test(start_paused = true)]
async fn a_rewind_keeps_an_output_waiting_for_spare_unpadded() {
	// The import measures the rate two seconds in.
	const SPLICE: u64 = 2_500;
	for (name, data) in LONG_PES {
		let origin = crate::support::produce_origin();
		let mut leg = ClipLeg::new(&origin, data, None, 0);
		leg.write(0);
		let source = crate::support::resolved(&origin, "live").await;
		let stream = source
			.catalog::<tscat::Ext>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let mut export = Export::new(source, stream)
			.with_delay(moq_mux::container::export::Delay::Fixed(Duration::from_millis(100)))
			.unwrap();
		let start = kio::clock::now();
		let (mut before, mut after) = (Vec::new(), Vec::new());
		for ms in (0..4_000).step_by(5) {
			kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms))).await;
			if ms == SPLICE {
				leg.splice(500);
			}
			leg.write(ms);
			tokio::task::yield_now().await;
			let out = if export.discontinuity() == 0 {
				&mut before
			} else {
				&mut after
			};
			out.extend(poll_frames(&mut export).iter().flat_map(|frame| frame.payload.to_vec()));
		}
		assert!(Clocked::of(&after).packets > 0, "{name}: the output did not carry on");
		let nulls = [before, after].map(|ts| Clocked::of(&ts).nulls);
		assert_eq!(nulls, [0, 0], "{name}: before and after the rewind");
	}
}

/// A stitched replacement of an output left unpadded, whose first catalog already records a rate the
/// delay is too short for, as a republish does, goes out unpadded too rather than ending the export.
#[tokio::test(start_paused = true)]
async fn a_stitched_replacement_too_fast_for_the_delay_waits_for_spare() {
	use std::task::Poll;
	const SWITCH: u64 = 1_000;
	for (name, data) in LONG_PES {
		let origin = crate::support::produce_origin();
		let mut legs = vec![ClipLeg::new(&origin, data, None, 0)];
		legs[0].write(0);
		let source = crate::support::resolved(&origin, "live").await;
		let stream = source
			.catalog::<tscat::Ext>(moq_mux::catalog::CatalogFormat::Hang)
			.await
			.unwrap();
		let export = Export::new(source, stream)
			.with_delay(moq_mux::container::export::Delay::Fixed(Duration::from_millis(100)))
			.unwrap();
		let mut follower = moq_mux::container::ts::Follower::new(export)
			.unwrap()
			.with_stitch(true)
			.with_follow(Duration::from_secs(10));
		let start = kio::clock::now();
		let mut out = [const { Vec::new() }; 2];
		for ms in (0..SWITCH + 3_000).step_by(5) {
			kio::clock::sleep_until(start.saturating_add(Duration::from_millis(ms))).await;
			if ms == SWITCH {
				legs.push(ClipLeg::new(&origin, data, Some(Clocked::of(data).rate()), ms));
			}
			for leg in &mut legs {
				leg.write(ms);
			}
			tokio::task::yield_now().await;
			loop {
				match follower.poll_next(&kio::Waiter::noop()) {
					Poll::Ready(Ok(Some(frame))) => {
						let switched = usize::from(follower.export().discontinuity() > 0);
						out[switched].extend_from_slice(&frame.payload);
					}
					Poll::Ready(end) => panic!("{name}, at {ms} ms: {end:?}"),
					Poll::Pending => break,
				}
			}
		}
		let [old, new] = out.map(|ts| Clocked::of(&ts));
		assert!(new.packets > 0, "{name}: the replacement did not carry on");
		assert_eq!([old.nulls, new.nulls], [0, 0], "{name}: before and after the switch");
	}
}

#[tokio::test(start_paused = true)]
async fn selection_rejects_no_initial_match_even_with_si() {
	let origin = crate::support::produce_origin();
	let (_route, mut catalog) = publish_live::<tscat::Ext>(&origin, Default::default());
	{
		let mut snapshot = catalog.modify(None).unwrap();
		snapshot.ext.mpegts.si.entry(0x11).or_default().insert(0x42, {
			let mut value = tscat::SiEntry::default();
			value.track = "sdt".into();
			value
		});
		snapshot
			.ext
			.mpegts
			.tracks
			.insert("orphan".into(), tscat::Track::new(501));
	}
	let source = crate::support::resolved(&origin, "live").await;
	let stream = source.catalog::<tscat::Ext>(Default::default()).await.unwrap();
	let mut export = Export::new(source, stream).with_tracks([moq_mux::container::ts::TrackFilter::Pid(501)]);
	let err = export.next().await.unwrap_err();
	assert!(err.to_string().contains("no elementary stream"), "{err}");
}

#[test]
fn mpegts_catalog_decodes_only_valid_metadata() {
	use serde_json::json;
	for pid in [0, 1, 8190, 8191, 8192] {
		for section in [
			json!({"tracks":{"a":{"pid":pid}}}),
			json!({"program":{"programNumber":1,"transportStreamId":2,"pmtPid":pid}}),
			json!({"passthrough":{"track":"ts","pcrPid":pid}}),
			json!({"si":{pid.to_string():{"0":{"track":"si"}}}}),
		] {
			assert_eq!(
				serde_json::from_value::<tscat::Mpegts>(section.clone()).is_ok(),
				(1..=8190).contains(&pid),
				"{section}"
			);
		}
	}
}
